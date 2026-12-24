//! Token-protected admin endpoints for the node registry and route table, served by the running
//! control process so the CLI never opens a second writer on the account store.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Path as AxumPath, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};

use super::*;
use crate::account::service::{bearer, parse_json, run_account_blocking, AccountState};
use crate::account::store::now_secs;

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
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct AddNodeBody {
    node_id: String,
    origin: String,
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
    let nodes = store_op(&state, list_nodes_in).await?;
    Ok(Json(json!({ "nodes": nodes })))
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
) -> Result<Json<Value>, ApiError> {
    change_node(&state, &headers, move |dir| {
        set_node_state_in(dir, &node_id, NodeState::Draining)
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

/// Mounts the node and route admin endpoints under `/internal/admin/v1/*`.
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
    use crate::account::store::store_sqlite::STANDBY_MARKER_FILENAME;
    use std::time::Duration;

    fn seeded_dir() -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("tempdir");
        drop(
            crate::account::store::store_sqlite::open_sqlite_connection(dir.path())
                .expect("init sqlite"),
        );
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
        let mailer = Arc::new(crate::account::mailer::FileMailer::with_dir(
            dir.path().join("mail"),
        ));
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
