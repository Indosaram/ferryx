// Extracted from route_tests.rs: requires crate::ipc::remote::{RemoteGatewayManager, set_device_permission}.
use std::net::SocketAddr;
use std::sync::Arc;

use crate::remote::auth::{DeviceAccessScope, DevicePermission};
use crate::remote::server::create_remote_router;
use crate::remote::state::RemoteGatewayState;

use super::files as reference_files;
use super::types::REFERENCE_CHAT_ROUTE_PREFIX;

/// How many create-path phases one fixture's hook retains. Bounded on purpose: the log is a
/// diagnostic, and the create path emits a fixed, small set of phases.
const ROUTE_PHASE_LIMIT: usize = 16;

/// The phases this fixture's daemon reported, with the ms since the hook was armed.
///
/// A plain shared leaf: the daemon's hook captures only this, never the fixture and never the
/// gateway, so arming it cannot form a reference cycle back into the state that owns it.
type RoutePhaseLog = Arc<std::sync::Mutex<Vec<(String, u128)>>>;

/// One bound gateway, serving the production router on a loopback port.
struct ReferenceRouteServer {
    addr: SocketAddr,
    /// The gateway this server serves, retained so the fixture's own failure path can report what
    /// that same process still observes. `start` hands the router its reference; this is the
    /// second one it keeps.
    state: Arc<RemoteGatewayState>,
    /// The create-path phases this fixture's daemon reported, in order (see [RoutePhaseLog]).
    phases: RoutePhaseLog,
    tasks: tokio::task::JoinSet<()>,
}

impl ReferenceRouteServer {
    async fn start(state: Arc<RemoteGatewayState>) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let mut tasks = tokio::task::JoinSet::new();
        // The router keeps exactly the reference it was handed; this struct retains a second one,
        // so a request that fails to complete can still be diagnosed against that same gateway.
        let router_state = Arc::clone(&state);
        // The create path already reports its phases through the daemon's own test hook
        // (`DaemonWorkspaceService::transaction_probe`, `#[cfg(test)]`, `None` until armed).
        // Arming it here is what turns "the create did not complete" into a located stage: the
        // hook captures only the log below - never the fixture, never the gateway - so nothing
        // here points back at the state that owns the hook.
        let phases: RoutePhaseLog = Arc::new(std::sync::Mutex::new(Vec::new()));
        let armed_at = std::time::Instant::now();
        let sink = Arc::clone(&phases);
        let hook: Arc<dyn Fn(&str) + Send + Sync> = Arc::new(move |phase: &str| {
            if let Ok(mut log) = sink.lock() {
                if log.len() < ROUTE_PHASE_LIMIT {
                    log.push((phase.to_string(), armed_at.elapsed().as_millis()));
                }
            }
        });
        if let Some(services) = state.machine_services.as_ref() {
            *services.workspaces.transaction_probe.write() = Some(hook);
        }
        tasks.spawn(async move {
            axum::serve(listener, create_remote_router(router_state))
                .await
                .expect("serve");
        });
        Self {
            addr,
            state,
            phases,
            tasks,
        }
    }

    async fn request(
        &self,
        method: &str,
        path: &str,
        token: Option<&str>,
        body: Option<&str>,
    ) -> (u16, String) {
        match self.request_observed(method, path, token, body).await {
            Ok(response) => response,
            // A bare transport error cannot say whether the router was still serving, so the
            // failure carries the diagnosis instead of only the reqwest error.
            Err(diagnosis) => panic!("{diagnosis}"),
        }
    }

    /// Send one request, and on transport failure report what this fixture could still observe.
    ///
    /// The request, its bound and every caller's assertions are unchanged; only the text of the
    /// failure is. What it adds is the discrimination a bare `TimedOut` cannot make: whether the
    /// bound router was still answering, and what the owning daemon had published meanwhile.
    async fn request_observed(
        &self,
        method: &str,
        path: &str,
        token: Option<&str>,
        body: Option<&str>,
    ) -> Result<(u16, String), String> {
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(std::time::Duration::from_secs(15))
            .build()
            .expect("client");
        let url = format!("http://{}{path}", self.addr);
        let mut builder = match method {
            "GET" => client.get(&url),
            "POST" => client.post(&url),
            "DELETE" => client.delete(&url),
            other => panic!("unsupported method {other}"),
        };
        if let Some(token) = token {
            builder = builder.bearer_auth(token);
        }
        if let Some(body) = body {
            builder = builder
                .header("content-type", "application/json")
                .body(body.to_string());
        }
        let started = std::time::Instant::now();
        let response = match builder.send().await {
            Ok(response) => response,
            Err(error) => {
                return Err(self
                    .transport_diagnosis(method, path, started, &error)
                    .await);
            }
        };
        let status = response.status().as_u16();
        let text = response.text().await.unwrap_or_default();
        Ok((status, text))
    }

    /// What is still observable after this fixture's own request failed to complete.
    ///
    /// One fresh, independently bounded probe of the same bound router is the discriminator: an
    /// accept loop that answers it is still serving, so a request that did not complete is a
    /// handler that has not finished rather than a router that is gone. The sessions the gateway
    /// can see and the sessions this host's terminal service owns (with each pane's output-hub
    /// sequence range) are reported alongside, so a spawn that happened without a response is
    /// visible too. This is a report, not an assertion: nothing here changes a test's verdict.
    async fn transport_diagnosis(
        &self,
        method: &str,
        path: &str,
        started: std::time::Instant,
        error: &reqwest::Error,
    ) -> String {
        let liveness = match reqwest::Client::builder()
            .no_proxy()
            .timeout(std::time::Duration::from_secs(2))
            .build()
        {
            Ok(probe) => {
                match probe
                    .get(format!("http://{}/api/v1/capabilities", self.addr))
                    .send()
                    .await
                {
                    Ok(response) => format!(
                        "a fresh probe of the same router answered {}",
                        response.status().as_u16()
                    ),
                    Err(probe_error) => format!(
                        "a fresh probe of the same router did not answer either: {probe_error}"
                    ),
                }
            }
            Err(build_error) => format!("the probe client could not be built: {build_error}"),
        };
        let backend_sessions = self.state.session_backend.list_sessions().await;
        let hub = self.state.terminal_service.output_hub();
        type SessionSequenceRange = (String, Option<(Option<u64>, Option<u64>)>);
        let owned_sessions: Vec<SessionSequenceRange> = self
            .state
            .terminal_service
            .list_sessions()
            .into_iter()
            .map(|id| {
                let range = hub.session_sequence_range(&id);
                (id, range)
            })
            .collect();
        format!(
            "{method} http://{addr}{path} did not complete after {elapsed} ms ({error}); {liveness}; \
             sessions this gateway can see: {backend_sessions:?}; sessions this host's terminal \
             service owns, with their output-hub sequence ranges: {owned_sessions:?}; {timeline}",
            addr = self.addr,
            elapsed = started.elapsed().as_millis(),
            timeline = self.phase_timeline(),
        )
    }

    /// The create-path phases this fixture's daemon reported, in order, bounded by the hook.
    ///
    /// Read on failure only. An empty log means the create path never reached its first phase,
    /// which is itself the answer for a request that never completed.
    fn phase_timeline(&self) -> String {
        match self.phases.lock() {
            Ok(log) if log.is_empty() => {
                "create-path phases: none reported (the hook was never reached)".to_string()
            }
            Ok(log) => {
                let rendered: Vec<String> = log
                    .iter()
                    .map(|(phase, ms)| format!("{phase}@{ms}ms"))
                    .collect();
                format!(
                    "create-path phases (ms since the hook was armed): {}",
                    rendered.join(", ")
                )
            }
            Err(_) => "create-path phases: the log could not be read".to_string(),
        }
    }

    async fn stop(mut self) {
        self.tasks.shutdown().await;
    }
}

/// One gateway with a live shell session; the slice of the route fixture this test drives.
struct ReferenceRouteFixture {
    _root: tempfile::TempDir,
    server: ReferenceRouteServer,
    state: Arc<RemoteGatewayState>,
    session_id: String,
    daemon_epoch: String,
}

async fn fixture() -> ReferenceRouteFixture {
    let root = tempfile::tempdir().expect("tempdir");
    let daemon = crate::daemon::server::DaemonServer::new_with_paths(
        Some(root.path().join("data/config")),
        Some(root.path().join("data/auth")),
    );
    let state = daemon.remote_state().clone();
    let workspace = {
        let services = state.machine_services.as_ref().expect("machine services");
        let project = root.path().join("project");
        std::fs::create_dir_all(&project).expect("project");
        services
            .workspaces
            .register_machine(project.to_str().expect("utf8 path"))
            .expect("register machine workspace")
    };
    let control_pin = state
        .auth_manager
        .issue_test_grant(DevicePermission::Control, DeviceAccessScope::Machine)
        .expect("control pin");
    let (control, _) = state
        .auth_manager
        .exchange_pairing_code(&control_pin, "reference-route-control")
        .expect("control token");
    let server = ReferenceRouteServer::start(Arc::clone(&state)).await;
    let create = serde_json::json!({
        "requestId": uuid::Uuid::new_v4().to_string(),
        "workspaceId": workspace,
        "worktree": null,
        "inheritFromSessionId": null,
        "cwdRelative": null,
        "cols": 100,
        "rows": 30,
        "startup": { "kind": "shell" }
    });
    let (status, body) = server
        .request(
            "POST",
            "/api/v1/sessions",
            Some(&control),
            Some(&create.to_string()),
        )
        .await;
    assert_eq!(status, 201, "session create: {body}");
    let created: serde_json::Value = serde_json::from_str(&body).expect("session body");
    let session_id = created["target"]["sessionId"]
        .as_str()
        .expect("sessionId")
        .to_string();
    let daemon_epoch = created["target"]["daemonEpoch"]
        .as_str()
        .expect("daemonEpoch")
        .to_string();
    ReferenceRouteFixture {
        _root: root,
        server,
        state,
        session_id,
        daemon_epoch,
    }
}

impl ReferenceRouteFixture {
    fn route_for(&self, session_id: &str, suffix: &str) -> String {
        format!("{REFERENCE_CHAT_ROUTE_PREFIX}/{session_id}/{suffix}")
    }

    /// A live pane the journal does not own, so Mirror may see it.
    fn spawn_desktop_pane(&self) -> String {
        let (session_id, _exit) = self
            .state
            .terminal_service
            .spawn_shell(80, 24)
            .expect("a desktop pane");
        session_id
    }

    /// The frozen mutation envelope: the target travels with the request id.
    fn mutation(&self, request_id: &str, params: serde_json::Value) -> String {
        self.mutation_naming_owner(request_id, &self.state.reference_owner_id, params)
    }

    /// The same envelope with the owner named by the caller, so a foreign owner can be sent.
    fn mutation_naming_owner(
        &self,
        request_id: &str,
        owner: &str,
        params: serde_json::Value,
    ) -> String {
        serde_json::json!({
            "requestId": request_id,
            "target": {
                "hostId": reference_files::reference_host_id(),
                "ownerId": owner,
                "epoch": self.daemon_epoch.as_str(),
                "backendSessionId": self.session_id.as_str(),
            },
            "params": params,
        })
        .to_string()
    }

    /// The same envelope, aimed at another live pane of this gateway.
    fn retarget(&self, envelope: &str, session_id: &str) -> String {
        let mut value: serde_json::Value = serde_json::from_str(envelope).expect("envelope");
        value["target"]["backendSessionId"] = serde_json::Value::String(session_id.to_string());
        value.to_string()
    }
}

#[tokio::test]
async fn a_device_downgraded_from_the_desktop_can_no_longer_type() {
    let fixture = fixture().await;
    // A Mirror device on a pane Mirror can see: the fixture pane is machine-only (NOT_FOUND for
    // Mirror), and Machine scope cannot be lowered to View.
    let desktop = fixture.spawn_desktop_pane();
    let pin = fixture
        .state
        .auth_manager
        .issue_mirror_test_grant(DevicePermission::Control);
    let (phone, device) = fixture
        .state
        .auth_manager
        .exchange_pairing_code(&pin, "reference-route-phone")
        .expect("phone token");
    // The pre-change role is read from the token rather than by typing: a typed turn waits on the
    // pane's own writer, which is the platform's PTY and not what this test is about.
    assert_eq!(
        fixture
            .state
            .auth_manager
            .validate_token(&phone)
            .expect("phone")
            .permission,
        DevicePermission::Control
    );

    let manager = crate::ipc::remote::RemoteGatewayManager::new(Arc::clone(&fixture.state));
    let changed = crate::ipc::remote::set_device_permission(
        &manager,
        device.id.clone(),
        DevicePermission::View,
    )
    .await
    .expect("desktop role change");
    assert_eq!(changed.permission, DevicePermission::View);

    let (status, body) = fixture
        .server
        .request(
            "POST",
            &fixture.route_for(&desktop, "submit"),
            Some(&phone),
            Some(&fixture.retarget(
                &fixture.mutation(
                    &uuid::Uuid::new_v4().to_string(),
                    serde_json::json!({ "text": "never typed\n", "origin": "chat" }),
                ),
                &desktop,
            )),
        )
        .await;
    assert_eq!(status, 403, "a downgraded device must not type: {body}");
    assert!(body.contains("FORBIDDEN"), "{body}");
    fixture.server.stop().await;
}
