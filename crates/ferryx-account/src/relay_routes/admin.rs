//! Token-protected admin endpoints for the node registry and route table, served by the running
//! control process so the CLI never opens a second writer on the account store.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Path as AxumPath, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::*;
use crate::service::{bearer, parse_json, run_account_blocking, AccountState};
use crate::store::now_secs;

const ADMIN_BODY_LIMIT_BYTES: usize = 16 * 1024;
/// The generated token has 64 bytes; this bounds one an operator sets.
const MIN_ADMIN_TOKEN_BYTES: usize = 32;

/// SHA-256 of the admin token, or nothing on a standby that has no token yet.
#[derive(Clone)]
pub struct AdminAuth(Option<String>);

impl AdminAuth {
    pub fn from_plaintext_token(token: &str) -> Result<Self, String> {
        let trimmed = token.trim();
        if trimmed.len() < MIN_ADMIN_TOKEN_BYTES {
            return Err(format!(
                "admin token is too short; it needs at least {MIN_ADMIN_TOKEN_BYTES} bytes"
            ));
        }
        Ok(Self(Some(token_hash(trimmed))))
    }

    /// Refuses every request.
    pub fn unconfigured() -> Self {
        Self(None)
    }

    pub fn verify(&self, headers: &HeaderMap) -> Result<(), ApiError> {
        let presented = bearer(headers).map(|token| token_hash(&token));
        match (&self.0, presented) {
            (Some(expected), Some(presented))
                if constant_time_eq(presented.as_bytes(), expected.as_bytes()) =>
            {
                Ok(())
            }
            _ => Err(ApiError::new(
                StatusCode::UNAUTHORIZED,
                "UNAUTHORIZED",
                "a valid bearer admin token is required",
            )),
        }
    }
}

#[derive(Clone)]
pub struct AdminState {
    data_dir: PathBuf,
    /// Where machines and account clients reach this control relay.
    control_origins: [String; 2],
    auth: AdminAuth,
    capability_probe: MachineCapabilityProbe,
    load_probe: NodeLoadProbe,
    extra_metrics: Option<Arc<dyn Fn() -> String + Send + Sync>>,
}

impl AdminState {
    /// Administers the nodes and routes of `account`'s store. `route assign` asks
    /// `capability_probe` about the machine for every node other than `node-0`.
    pub fn new(
        account: &AccountState,
        auth: AdminAuth,
        capability_probe: MachineCapabilityProbe,
    ) -> Self {
        Self {
            data_dir: account.data_dir.clone(),
            control_origins: [account.relay_origin.clone(), account.origin.clone()],
            auth,
            capability_probe,
            load_probe: Arc::new(|_| HashMap::new()),
            extra_metrics: None,
        }
    }

    /// Appends another subsystem's samples to the metrics. They must hold no identifier.
    pub fn with_extra_metrics(mut self, extra: Arc<dyn Fn() -> String + Send + Sync>) -> Self {
        self.extra_metrics = Some(extra);
        self
    }

    /// Reports what the nodes serve in `node list` and in the metrics.
    pub fn with_load_probe(mut self, load_probe: NodeLoadProbe) -> Self {
        self.load_probe = load_probe;
        self
    }

    /// Every node of the store, `node-0` first.
    async fn node_reports(&self) -> Result<Vec<NodeReport>, ApiError> {
        let (nodes, routes) = store_op(self, |dir| {
            lease_read(dir, |conn| Ok((list_nodes(conn)?, list_routes(conn)?)))
        })
        .await?;
        let now = now_secs();
        let loads = (self.load_probe)(&routes);
        let control = RelayNodeRecord {
            node_id: CONTROL_NODE_ID.to_string(),
            origin: self.control_origins[0].clone(),
            state: NodeState::Active,
            revoked: false,
            last_heartbeat: now,
            drain: None,
        };
        let report = |node: RelayNodeRecord| {
            let load = loads.get(&node.node_id);
            let assigned = routes
                .iter()
                .filter(|route| route.node_id == node.node_id)
                .count() as u64;
            let served = load.map(|load| load.machines + load.sessions.unwrap_or(0));
            let is_empty = assigned == 0 && served == Some(0);
            // The order outlives a silence, but a node that is down drains nothing.
            let drain = node
                .drain
                .as_ref()
                .filter(|_| node.state == NodeState::Draining);
            NodeReport {
                heartbeat_age_secs: (node.last_heartbeat > 0)
                    .then(|| now.saturating_sub(node.last_heartbeat)),
                assigned_machines: (node.node_id != CONTROL_NODE_ID).then_some(assigned),
                machines: load.map(|load| load.machines),
                sessions: load.and_then(|load| load.sessions),
                draining_secs: drain.map(|drain| now.saturating_sub(drain.started_at)),
                drain_overdue: drain.is_some_and(|drain| drain.is_overdue(now) && !is_empty),
                node,
            }
        };
        Ok(std::iter::once(control).chain(nodes).map(report).collect())
    }
}

/// A node with what it serves right now. The counts of a node that does not talk to control are
/// absent, not zero.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct NodeReport {
    #[serde(flatten)]
    node: RelayNodeRecord,
    /// Absent before the first heartbeat.
    #[serde(skip_serializing_if = "Option::is_none")]
    heartbeat_age_secs: Option<u64>,
    /// Machines the route table sends to the node. Absent for `node-0`, which also serves every
    /// machine without a stored route.
    #[serde(skip_serializing_if = "Option::is_none")]
    assigned_machines: Option<u64>,
    machines: Option<u64>,
    sessions: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    draining_secs: Option<u64>,
    /// The drain had its ten minutes and the counts show what remains.
    drain_overdue: bool,
}

struct Gauge {
    name: &'static str,
    help: &'static str,
    value: fn(&NodeReport) -> Option<u64>,
}

const NODE_GAUGES: [Gauge; 6] = [
    Gauge {
        name: "heartbeat_age_seconds",
        help: "Seconds since control heard the last heartbeat of the node.",
        value: |report| report.heartbeat_age_secs,
    },
    Gauge {
        name: "assigned_machines",
        help: "Machines the route table sends to the node.",
        value: |report| report.assigned_machines,
    },
    Gauge {
        name: "machines",
        help: "Machines the node serves right now.",
        value: |report| report.machines,
    },
    Gauge {
        name: "sessions",
        help: "Open relay sessions on the node.",
        value: |report| report.sessions,
    },
    Gauge {
        name: "draining_seconds",
        help: "Seconds since the operator ordered the drain.",
        value: |report| report.draining_secs,
    },
    Gauge {
        name: "drain_overdue",
        help: "1 when machines or sessions remain ten minutes after the drain began.",
        value: |report| Some(report.drain_overdue.into()),
    },
];

/// The reports in the Prometheus text format. Node ids are the only identities in it, and their
/// alphabet needs no escaping. A revoked node is gone for good and has no samples.
fn metrics_text(reports: &[NodeReport]) -> String {
    let live: Vec<_> = reports.iter().filter(|r| !r.node.revoked).collect();
    let mut lines = vec![
        "# HELP ferryx_relay_node_state 1 for the state the relay node is in.".to_string(),
        "# TYPE ferryx_relay_node_state gauge".to_string(),
    ];
    for report in &live {
        for state in [NodeState::Active, NodeState::Draining, NodeState::Down] {
            let (node, name) = (&report.node.node_id, state.as_str());
            let value = u8::from(report.node.state == state);
            lines.push(format!(
                "ferryx_relay_node_state{{node=\"{node}\",state=\"{name}\"}} {value}"
            ));
        }
    }
    for Gauge { name, help, value } in NODE_GAUGES {
        lines.push(format!("# HELP ferryx_relay_node_{name} {help}"));
        lines.push(format!("# TYPE ferryx_relay_node_{name} gauge"));
        for report in &live {
            if let Some(value) = value(report) {
                let node = &report.node.node_id;
                lines.push(format!(
                    "ferryx_relay_node_{name}{{node=\"{node}\"}} {value}"
                ));
            }
        }
    }
    lines.join("\n") + "\n"
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct AddNodeBody {
    node_id: String,
    origin: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct DrainNodeBody {
    target_node_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct AssignRouteBody {
    machine_id: String,
    node_id: String,
}

async fn store_op<T: Send + 'static>(
    state: &AdminState,
    operation: impl FnOnce(&Path) -> Result<T, RouteError> + Send + 'static,
) -> Result<T, ApiError> {
    let dir = state.data_dir.clone();
    run_account_blocking(move || operation(&dir).map_err(RouteError::into_api_error)).await
}

async fn list_nodes_handler(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    state.auth.verify(&headers)?;
    Ok(Json(json!({ "nodes": state.node_reports().await? })))
}

async fn metrics_handler(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
) -> Result<impl IntoResponse, ApiError> {
    state.auth.verify(&headers)?;
    let mut text = metrics_text(&state.node_reports().await?);
    if let Some(extra) = &state.extra_metrics {
        text.push_str(&extra());
    }
    let content_type = "text/plain; version=0.0.4; charset=utf-8";
    Ok(([(header::CONTENT_TYPE, content_type)], text))
}

async fn add_node_handler(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<(StatusCode, Json<RegisteredNode>), ApiError> {
    state.auth.verify(&headers)?;
    let body: AddNodeBody = parse_json(body).await?;
    let origin = validate_node_origin(&body.origin)
        .and_then(|origin| {
            check_origin_against_control(&origin, &state.control_origins).map(|()| origin)
        })
        .map_err(RouteError::into_api_error)?;
    let registered = store_op(&state, move |dir| {
        register_node_in(dir, &body.node_id, &origin)
    })
    .await?;
    tracing::info!(node_id = %registered.node.node_id, "relay node added");
    Ok((StatusCode::CREATED, Json(registered)))
}

async fn change_node(
    state: &AdminState,
    headers: &HeaderMap,
    operation: impl FnOnce(&Path) -> Result<RelayNodeRecord, RouteError> + Send + 'static,
) -> Result<Json<Value>, ApiError> {
    state.auth.verify(headers)?;
    let node = store_op(state, operation).await?;
    tracing::info!(
        node_id = %node.node_id,
        state = ?node.state,
        revoked = node.revoked,
        "relay node changed"
    );
    Ok(Json(json!({ "node": node })))
}

async fn drain_node_handler(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
    AxumPath(node_id): AxumPath<String>,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    state.auth.verify(&headers)?;
    let target_node_id = match body.is_empty() {
        true => CONTROL_NODE_ID.to_string(),
        false => parse_json::<DrainNodeBody>(body).await?.target_node_id,
    };
    change_node(&state, &headers, move |dir| {
        drain_node_in(dir, &node_id, &target_node_id, now_secs())
    })
    .await
}

async fn activate_node_handler(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
    AxumPath(node_id): AxumPath<String>,
) -> Result<Json<Value>, ApiError> {
    change_node(&state, &headers, move |dir| {
        set_node_state_in(dir, &node_id, NodeState::Active)
    })
    .await
}

async fn revoke_node_handler(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
    AxumPath(node_id): AxumPath<String>,
) -> Result<Json<Value>, ApiError> {
    change_node(&state, &headers, move |dir| revoke_node_in(dir, &node_id)).await
}

async fn list_routes_handler(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    state.auth.verify(&headers)?;
    let routes = store_op(&state, list_routes_in).await?;
    Ok(Json(json!({ "routes": routes })))
}

/// A machine with no stored route is on `node-0`, shown without an epoch.
async fn show_route_handler(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
    AxumPath(machine_id): AxumPath<String>,
) -> Result<Json<Value>, ApiError> {
    state.auth.verify(&headers)?;
    let id = machine_id.clone();
    let route = store_op(&state, move |dir| get_route_in(dir, &id)).await?;
    Ok(Json(match route {
        Some(route) => json!({ "route": route }),
        None => json!({ "route": { "machineId": machine_id, "nodeId": CONTROL_NODE_ID } }),
    }))
}

async fn assign_route_handler(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    state.auth.verify(&headers)?;
    let body: AssignRouteBody = parse_json(body).await?;
    validate_machine_id(&body.machine_id).map_err(RouteError::into_api_error)?;
    validate_assign_node_id(&body.node_id).map_err(RouteError::into_api_error)?;

    if body.node_id != CONTROL_NODE_ID {
        let refusal = match (state.capability_probe)(&body.machine_id) {
            MachineCapabilityStatus::Supported => None,
            MachineCapabilityStatus::Unsupported => {
                Some(RouteError::HomeRelayUnsupported(body.machine_id.clone()))
            }
            MachineCapabilityStatus::Offline => {
                Some(RouteError::MachineOffline(body.machine_id.clone()))
            }
        };
        if let Some(refusal) = refusal {
            return Err(refusal.into_api_error());
        }
    }

    let route = store_op(&state, move |dir| {
        assign_machine_in(dir, &body.machine_id, &body.node_id, now_secs())
    })
    .await?;
    tracing::info!(
        machine_id = %route.machine_id,
        node_id = %route.node_id,
        route_epoch = route.route_epoch,
        "machine route assigned"
    );
    Ok(Json(json!({ "route": route })))
}

/// Mounts the node, route and metrics admin endpoints under `/internal/admin/v1/*`.
pub fn admin_router(state: Arc<AdminState>) -> Router {
    Router::new()
        .route(
            "/internal/admin/v1/nodes",
            get(list_nodes_handler).post(add_node_handler),
        )
        .route(
            "/internal/admin/v1/nodes/{node_id}/drain",
            post(drain_node_handler),
        )
        .route(
            "/internal/admin/v1/nodes/{node_id}/activate",
            post(activate_node_handler),
        )
        .route(
            "/internal/admin/v1/nodes/{node_id}/revoke",
            post(revoke_node_handler),
        )
        .route("/internal/admin/v1/metrics", get(metrics_handler))
        .route("/internal/admin/v1/routes", get(list_routes_handler))
        .route(
            "/internal/admin/v1/routes/assign",
            post(assign_route_handler),
        )
        .route(
            "/internal/admin/v1/routes/{machine_id}",
            get(show_route_handler),
        )
        .layer(DefaultBodyLimit::max(ADMIN_BODY_LIMIT_BYTES))
        .with_state(state)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::store_sqlite::STANDBY_MARKER_FILENAME;
    use crate::store::{MachineRecord, UserRecord};
    use std::time::Duration;

    fn seeded_dir() -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("tempdir");
        drop(crate::store::store_sqlite::open_sqlite_connection(dir.path()).expect("init sqlite"));
        dir
    }

    async fn spawn_admin_server(state: Arc<AdminState>) -> (String, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let app = admin_router(state);
        let handle = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (url, handle)
    }

    #[tokio::test]
    async fn admin_endpoint_auth_capability_hook_and_malformed_input() {
        let dir = seeded_dir();
        let token = "admin-secret-token-of-32-bytes-or-more";
        let mailer = Arc::new(crate::mailer::FileMailer::with_dir(dir.path().join("mail")));
        let account = AccountState::new(dir.path(), "https://account.example.com", mailer)
            .with_relay_origin("https://relay.example.com");
        let state = Arc::new(AdminState::new(
            &account,
            AdminAuth::from_plaintext_token(token).unwrap(),
            Arc::new(|machine_id| match machine_id {
                "m-legacy" => MachineCapabilityStatus::Unsupported,
                "m-offline" => MachineCapabilityStatus::Offline,
                _ => MachineCapabilityStatus::Supported,
            }),
        ));
        let (base, server) = spawn_admin_server(Arc::clone(&state)).await;
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(10))
            .build()
            .unwrap();

        let res = client
            .get(format!("{base}/internal/admin/v1/nodes"))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);

        let res = client
            .get(format!("{base}/internal/admin/v1/nodes"))
            .bearer_auth("wrong")
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);

        for (path, bad_body, code) in [
            ("nodes", "{not-json", "BAD_REQUEST"),
            (
                "nodes",
                r#"{"nodeId":"node-1","origin":"https://node-1.example.com","extra":1}"#,
                "BAD_REQUEST",
            ),
            ("nodes", r#"{"nodeId":"node-1"}"#, "BAD_REQUEST"),
            (
                "nodes",
                r#"{"nodeId":"Node_1","origin":"https://node-1.example.com"}"#,
                "INVALID_NODE_ID",
            ),
            (
                "nodes",
                r#"{"nodeId":"node-1","origin":"http://node-1.example.com"}"#,
                "INVALID_NODE_ORIGIN",
            ),
            (
                "nodes",
                r#"{"nodeId":"node-1","origin":"http://127.0.0.1:9001"}"#,
                "INVALID_NODE_ORIGIN",
            ),
            (
                "nodes",
                r#"{"nodeId":"node-1","origin":"https://relay.example.com."}"#,
                "INVALID_NODE_ORIGIN",
            ),
            (
                "nodes",
                r#"{"nodeId":"node-1","origin":"https://account.example.com"}"#,
                "INVALID_NODE_ORIGIN",
            ),
            (
                "routes/assign",
                r#"{"machineId":"a/b","nodeId":"node-0"}"#,
                "INVALID_MACHINE_ID",
            ),
        ] {
            let res = client
                .post(format!("{base}/internal/admin/v1/{path}"))
                .bearer_auth(token)
                .body(bad_body)
                .send()
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::BAD_REQUEST, "{bad_body}");
            assert_eq!(
                res.json::<Value>().await.unwrap()["code"],
                code,
                "{bad_body}"
            );
        }

        let oversized = format!(
            r#"{{"nodeId":"node-1","origin":"https://{}.example.com"}}"#,
            "a".repeat(ADMIN_BODY_LIMIT_BYTES + 128)
        );
        let res = client
            .post(format!("{base}/internal/admin/v1/nodes"))
            .bearer_auth(token)
            .body(oversized)
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::PAYLOAD_TOO_LARGE);

        let res = client
            .post(format!("{base}/internal/admin/v1/nodes"))
            .bearer_auth(token)
            .json(&json!({ "nodeId": "node-0", "origin": "https://node-0.example.com" }))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            res.json::<Value>().await.unwrap()["code"],
            "INVALID_NODE_ID"
        );

        let res = client
            .post(format!("{base}/internal/admin/v1/nodes"))
            .bearer_auth(token)
            .json(&json!({
                "nodeId": "node-1",
                "origin": "https://node-1.example.com",
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::CREATED);

        let res = client
            .post(format!("{base}/internal/admin/v1/nodes/node-1/drain"))
            .bearer_auth(token)
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);

        let res = client
            .post(format!("{base}/internal/admin/v1/routes/assign"))
            .bearer_auth(token)
            .json(&json!({
                "machineId": "m1",
                "nodeId": "node-1",
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::CONFLICT);
        let err_json: Value = res.json().await.unwrap();
        assert_eq!(err_json["code"], "NODE_DRAINING");

        let res = client
            .post(format!("{base}/internal/admin/v1/nodes/node-1/activate"))
            .bearer_auth(token)
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);

        let res = client
            .post(format!("{base}/internal/admin/v1/routes/assign"))
            .bearer_auth(token)
            .json(&json!({
                "machineId": "m-legacy",
                "nodeId": "node-1",
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::CONFLICT);
        assert_eq!(
            res.json::<Value>().await.unwrap()["code"],
            "HOME_RELAY_UNSUPPORTED"
        );

        let res = client
            .post(format!("{base}/internal/admin/v1/routes/assign"))
            .bearer_auth(token)
            .json(&json!({
                "machineId": "m-offline",
                "nodeId": "node-1",
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::CONFLICT);
        assert_eq!(
            res.json::<Value>().await.unwrap()["code"],
            "MACHINE_OFFLINE"
        );

        let res = client
            .post(format!("{base}/internal/admin/v1/routes/assign"))
            .bearer_auth(token)
            .json(&json!({
                "machineId": "m-offline",
                "nodeId": "node-0",
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);

        std::fs::write(dir.path().join(STANDBY_MARKER_FILENAME), b"").unwrap();
        let res = client
            .post(format!("{base}/internal/admin/v1/routes/assign"))
            .bearer_auth(token)
            .json(&json!({
                "machineId": "m-ok",
                "nodeId": "node-1",
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            res.json::<Value>().await.unwrap()["code"],
            "ACCOUNT_STORE_READ_ONLY"
        );
        let res = client
            .post(format!("{base}/internal/admin/v1/nodes"))
            .bearer_auth(token)
            .json(&json!({
                "nodeId": "node-2",
                "origin": "https://node-2.example.com",
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            res.json::<Value>().await.unwrap()["code"],
            "ACCOUNT_STORE_READ_ONLY"
        );
        let res = client
            .get(format!("{base}/internal/admin/v1/routes"))
            .bearer_auth(token)
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let routes_json: Value = res.json().await.unwrap();
        assert_eq!(routes_json["routes"][0]["machineId"], "m-offline");

        server.abort();
    }

    #[tokio::test]
    async fn node_list_and_metrics_show_the_drain_and_the_load_but_no_identity() {
        let dir = seeded_dir();
        let admin_token = "admin-secret-token-of-32-bytes-or-more";
        let mailer = Arc::new(crate::mailer::FileMailer::with_dir(dir.path().join("mail")));
        let account = AccountState::new(dir.path(), "https://relay.example.com", mailer);
        let now = now_secs();
        account
            .mutate(|store| {
                store.users.insert(
                    "u1".into(),
                    UserRecord {
                        user_id: "u1".into(),
                        email: "owner@secret.example".into(),
                        created_at: now,
                    },
                );
                store.machines.insert(
                    "rec-1".into(),
                    MachineRecord {
                        machine_record_id: "rec-1".into(),
                        owner_user_id: "u1".into(),
                        machine_id: "secret-machine".into(),
                        display_name: "Secret Laptop".into(),
                        public_key: "pk".into(),
                        attach_public_key: "apk".into(),
                        relay_origin: "https://relay.example.com".into(),
                        platform: "linux".into(),
                        enrollment_epoch: 1,
                        enrolled_at: now,
                        last_seen_at: now,
                        device_key: None,
                    },
                );
                Ok(())
            })
            .unwrap();
        let mut secrets = vec![
            admin_token.to_string(),
            "owner@".to_string(),
            "secret-machine".to_string(),
            "Secret Laptop".to_string(),
        ];
        for id in ["node-1", "node-2", "node-3"] {
            let origin = format!("https://{id}.example.com");
            let token = register_node_in(dir.path(), id, &origin).unwrap().token;
            secrets.extend([token_hash(&token), token]);
        }
        assign_machine_in(dir.path(), "secret-machine", "node-1", now).unwrap();
        heartbeat_in(dir.path(), "node-1", now - 7).unwrap();
        revoke_node_in(dir.path(), "node-3").unwrap();

        let state = AdminState::new(
            &account,
            AdminAuth::from_plaintext_token(admin_token).unwrap(),
            Arc::new(|_| MachineCapabilityStatus::Supported),
        )
        .with_load_probe(Arc::new(|routes| {
            assert_eq!(routes[0].machine_id, "secret-machine");
            let load = |machines, sessions| NodeLoad { machines, sessions };
            HashMap::from([
                ("node-0".to_string(), load(4, Some(2))),
                ("node-1".to_string(), load(1, Some(3))),
            ])
        }));
        let (base, server) = spawn_admin_server(Arc::new(state)).await;
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(10))
            .build()
            .unwrap();
        let url = |path: &str| format!("{base}/internal/admin/v1/{path}");
        let read = async |path: &str| {
            let response = client.get(url(path)).bearer_auth(admin_token).send().await;
            let response = response.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            response.text().await.unwrap()
        };
        for body in ["{}", r#"{"targetNodeId":"node-2","extra":1}"#, "node-2"] {
            let drain = client.post(url("nodes/node-1/drain"));
            let refused = drain.bearer_auth(admin_token).body(body).send().await;
            assert_eq!(refused.unwrap().status(), StatusCode::BAD_REQUEST, "{body}");
        }
        let refused = client.get(url("metrics")).send().await.unwrap();
        assert_eq!(refused.status(), StatusCode::UNAUTHORIZED);

        let ordered = client
            .post(url("nodes/node-1/drain"))
            .bearer_auth(admin_token)
            .json(&json!({ "targetNodeId": "node-2" }))
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap();
        assert_eq!(ordered["node"]["drain"]["targetNodeId"], "node-2");
        let list: Value = serde_json::from_str(&read("nodes").await).unwrap();
        let nodes = list["nodes"].as_array().unwrap();
        let ids: Vec<_> = nodes.iter().map(|node| &node["nodeId"]).collect();
        assert_eq!(ids, ["node-0", "node-1", "node-2", "node-3"]);
        assert_eq!(nodes[0]["machines"], 4);
        assert_eq!(nodes[0]["sessions"], 2);
        assert_eq!(nodes[1]["state"], "draining");
        assert_eq!(nodes[1]["assignedMachines"], 1);
        assert_eq!(nodes[1]["machines"], 1);
        assert_eq!(nodes[1]["sessions"], 3);
        assert_eq!(nodes[1]["drainOverdue"], false);
        assert!(nodes[1]["heartbeatAgeSecs"].as_u64().unwrap() >= 7);
        assert_eq!(nodes[2].get("heartbeatAgeSecs"), None);
        assert_eq!(nodes[2]["machines"], Value::Null, "unknown is not zero");

        let ten_minutes_ago = now - DRAIN_REPORT_AFTER_SECS;
        drain_node_in(dir.path(), "node-1", "node-2", ten_minutes_ago).unwrap();
        drain_node_in(dir.path(), "node-2", "node-0", now).unwrap();
        let metrics = read("metrics").await;
        for line in [
            "ferryx_relay_node_state{node=\"node-0\",state=\"active\"} 1",
            "ferryx_relay_node_state{node=\"node-1\",state=\"active\"} 0",
            "ferryx_relay_node_state{node=\"node-1\",state=\"draining\"} 1",
            "ferryx_relay_node_assigned_machines{node=\"node-1\"} 1",
            "ferryx_relay_node_machines{node=\"node-0\"} 4",
            "ferryx_relay_node_sessions{node=\"node-1\"} 3",
            "ferryx_relay_node_drain_overdue{node=\"node-1\"} 1",
            "ferryx_relay_node_drain_overdue{node=\"node-2\"} 0",
        ] {
            assert!(metrics.lines().any(|l| l == line), "{line}\n{metrics}");
        }
        assert!(!metrics.contains("node-3"), "a revoked node is gone");
        assert!(!metrics.contains("ferryx_relay_node_sessions{node=\"node-2\"}"));
        let shown = metrics + &read("nodes").await;
        for secret in &secrets {
            assert!(!shown.contains(secret), "{secret:?} in {shown}");
        }

        failover_node_in(dir.path(), "node-1", now).unwrap();
        let metrics = read("metrics").await;
        let line = "ferryx_relay_node_drain_overdue{node=\"node-1\"} 0";
        assert!(metrics.lines().any(|l| l == line), "{metrics}");

        server.abort();
    }

    #[test]
    fn a_short_admin_token_is_refused_without_repeating_it() {
        for short in ["", "   ", "0123456789012345678901234567890 "] {
            let Err(refusal) = AdminAuth::from_plaintext_token(short) else {
                panic!("{short:?} must be refused");
            };
            assert!(refusal.contains("32 bytes"), "{refusal}");
            assert!(!refusal.contains("0123456789"), "{refusal}");
        }
        assert!(AdminAuth::from_plaintext_token("01234567890123456789012345678901").is_ok());
    }
}
