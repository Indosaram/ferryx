//! Route-composition regression source for the reference-chat routes (plan task 13).
//!
//! These tests drive the PRODUCTION router: every request below goes through
//! `create_remote_router`, the same bearer-token authentication, the same per-device permission
//! and the same target fences a real remote client meets. No transport is mocked, so a route that
//! is not registered, an authentication check that runs after the body is read, or a target fence
//! that is missing shows up here as a wrong status rather than as a passing unit test.
//!
//! Deferred execution: authored with the routes, run only at the complete-code merge barrier.

use std::net::SocketAddr;
use std::sync::Arc;

use crate::remote::auth::{DeviceAccessScope, DevicePermission};
use crate::remote::server::create_remote_router;
use crate::remote::state::RemoteGatewayState;

use super::files as reference_files;
use super::types::REFERENCE_CHAT_ROUTE_PREFIX;

/// The frozen route table, as the plan and the contract name it.
const REFERENCE_CHAT_ROUTES: [(&str, &str); 16] = [
    ("GET", "history"),
    ("GET", "payload"),
    ("GET", "image"),
    ("GET", "workspace-files"),
    ("GET", "screen"),
    ("POST", "acknowledge-outcome"),
    ("GET", "prompt"),
    ("POST", "prompt/resolve"),
    ("POST", "submit"),
    ("POST", "stop"),
    ("POST", "answer"),
    ("POST", "control"),
    ("POST", "files"),
    ("GET", "files"),
    ("GET", "files/00000000-0000-0000-0000-000000000000"),
    ("DELETE", "files/00000000-0000-0000-0000-000000000000"),
];

/// An owner id that is NOT this gateway's own. The gateway mints its owner identity itself
/// (\`RemoteGatewayState::reference_owner_id\`) and publishes it beside the host id, so a caller
/// cannot choose one; this value is what a caller choosing for itself would send, and the fence
/// must refuse it.
const ROUTE_TEST_FOREIGN_OWNER: &str = "owner-reference-route";

/// The cursor-position query a pane's terminal may ask before it starts, and the report that
/// answers it. Windows ConPTY asks; the answer is what lets the shell start at all.
const ROUTE_CURSOR_QUERY: &[u8] = b"\x1b[6n";
const ROUTE_CURSOR_REPORT: &[u8] = b"\x1b[1;1R";

/// How many create-path phases one fixture's hook retains. Bounded on purpose: the log is a
/// diagnostic, and the create path emits a fixed, small set of phases.
const ROUTE_PHASE_LIMIT: usize = 16;

/// How many of a pane's observed bytes a failure message renders before it stops.
const ROUTE_SEEN_DUMP_LIMIT: usize = 256;

/// The phases this fixture's daemon reported, with the ms since the hook was armed.
///
/// A plain shared leaf: the daemon's hook captures only this, never the fixture and never the
/// gateway, so arming it cannot form a reference cycle back into the state that owns it.
type RoutePhaseLog = Arc<std::sync::Mutex<Vec<(String, u128)>>>;

/// A bounded, escaped rendering of the bytes a pane produced.
///
/// Printable ASCII stands for itself and every other byte becomes `\xNN`, so a cursor query, a
/// fragment of one, a prompt or an echo of the typed line is readable in a failure message instead
/// of being summarised as a count.
fn escaped_bytes(bytes: &[u8], cap: usize) -> String {
    let shown = bytes.len().min(cap);
    let mut rendered = String::with_capacity(shown * 4);
    for byte in &bytes[..shown] {
        if byte.is_ascii_graphic() || *byte == b' ' {
            rendered.push(*byte as char);
        } else {
            rendered.push_str(&format!("\\x{byte:02x}"));
        }
    }
    if bytes.len() > shown {
        rendered.push_str(&format!("... ({} more bytes)", bytes.len() - shown));
    }
    rendered
}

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

/// One gateway with a live shell session and the tokens the route policy is asserted against.
struct ReferenceRouteFixture {
    _root: tempfile::TempDir,
    server: ReferenceRouteServer,
    state: Arc<RemoteGatewayState>,
    control: String,
    view: String,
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
    // A view-only device is a Mirror-scope device, and that is the only legitimate door: a
    // Machine-scope grant is refused for anything but Control ("Machine access requires Control
    // permission"), so a Machine-scope View pin cannot be minted at all. This fixture's session
    // is machine-created, so that Mirror device is refused as if the session were unknown.
    let view_pin = state
        .auth_manager
        .issue_mirror_test_grant(DevicePermission::View);
    let (view, device) = state
        .auth_manager
        .exchange_pairing_code(&view_pin, "reference-route-view")
        .expect("view token");
    state
        .approve_device_grant(&device.id, Vec::new(), Vec::new())
        .expect("grant the fixture device");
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
        control,
        view,
        session_id,
        daemon_epoch,
    }
}

impl ReferenceRouteFixture {
    fn route(&self, suffix: &str) -> String {
        self.route_for(&self.session_id, suffix)
    }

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

    /// The read query a reference-chat read binds its target with.
    fn read_query(
        &self,
        registry_id: &str,
        epoch: &str,
        host: &str,
        extras: &[(&str, String)],
    ) -> String {
        self.read_query_for(&self.session_id, registry_id, epoch, host, extras)
    }

    /// The same query, naming the session the caller claims it is reading.
    ///
    /// The route's own id and the query's backendSessionId are two separate claims about one
    /// read, and the gateway fences them separately: a query naming another session is refused
    /// before the target is looked up, which the ownership fence cannot stand in for.
    fn read_query_for(
        &self,
        backend_session_id: &str,
        registry_id: &str,
        epoch: &str,
        host: &str,
        extras: &[(&str, String)],
    ) -> String {
        self.read_query_naming_owner(
            backend_session_id,
            registry_id,
            epoch,
            host,
            &self.state.reference_owner_id,
            extras,
        )
    }

    /// The same query with the owner named by the caller, so a foreign owner can be sent.
    fn read_query_naming_owner(
        &self,
        backend_session_id: &str,
        registry_id: &str,
        epoch: &str,
        host: &str,
        owner: &str,
        extras: &[(&str, String)],
    ) -> String {
        let mut params = vec![
            ("hostId".to_string(), host.to_string()),
            ("ownerId".to_string(), owner.to_string()),
            ("epoch".to_string(), epoch.to_string()),
            (
                "backendSessionId".to_string(),
                backend_session_id.to_string(),
            ),
            ("registryId".to_string(), registry_id.to_string()),
        ];
        for (key, value) in extras {
            params.push(((*key).to_string(), value.clone()));
        }
        params
            .iter()
            .map(|(key, value)| format!("{key}={value}"))
            .collect::<Vec<_>>()
            .join("&")
    }

    /// The frozen mutation envelope: the target travels with the request id.
    fn mutation(&self, request_id: &str, params: serde_json::Value) -> String {
        self.mutation_naming_owner(request_id, &self.state.reference_owner_id, params)
    }

    /// A submit envelope naming an agent without a prompt detector (`droid`), for route tests
    /// that drive the real PTY through a shell fixture.
    fn submit_mutation(&self, request_id: &str, params: serde_json::Value) -> String {
        serde_json::json!({
            "requestId": request_id,
            "target": {
                "hostId": reference_files::reference_host_id(),
                "ownerId": self.state.reference_owner_id,
                "epoch": self.daemon_epoch.as_str(),
                "backendSessionId": self.session_id.as_str(),
            },
            "registryId": "droid",
            "params": params,
        })
        .to_string()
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

    /// Flat control body. The client does not wrap these fields in `params`.
    fn control_body(&self, request_id: &str, control_id: &str, value_id: &str) -> String {
        serde_json::json!({
            "requestId": request_id,
            "target": {
                "hostId": reference_files::reference_host_id(),
                "ownerId": self.state.reference_owner_id,
                "epoch": self.daemon_epoch.as_str(),
                "backendSessionId": self.session_id.as_str(),
            },
            "registryId": "claude",
            "controlId": control_id,
            "valueId": value_id,
        })
        .to_string()
    }

    /// The same envelope, aimed at another live pane of this gateway.
    fn retarget(&self, envelope: &str, session_id: &str) -> String {
        let mut value: serde_json::Value = serde_json::from_str(envelope).expect("envelope");
        value["target"]["backendSessionId"] = serde_json::Value::String(session_id.to_string());
        value.to_string()
    }

    /// Whether this gateway's own daemon already owns VT query replies for the pane.
    ///
    /// The daemon answers a pane's cursor query from its screen mirror whenever no native terminal
    /// surface has claimed the session, which is the case for a pane this harness attaches to
    /// without claiming ownership. A second answer from here is not a harmless duplicate: the
    /// surplus report stays in the shell's line editor and consumes the next character typed into
    /// the pane, so the submitted line arrives maimed and the shell never runs it. That is the
    /// same ownership question the machine boundary publishes as `host_answers_vt_queries`
    /// (`remote/server.rs`), read from the same accessor.
    fn daemon_answers_vt_queries(&self) -> bool {
        self.state
            .terminal_service
            .output_hub()
            .daemon_query_replies_enabled(&self.session_id)
    }

    /// Answer every cursor query the bytes seen so far contain, reporting the counts by reference.
    ///
    /// Returns the write error when dispatching a report failed. The pass is byte-driven and
    /// platform-neutral: a host whose pane never asks simply leaves the counts at zero, and a pane
    /// whose replies the daemon owns leaves the answer count at zero because the daemon answered.
    async fn answer_cursor_queries(
        &self,
        seen: &[u8],
        queries: &mut usize,
        answered: &mut usize,
    ) -> Option<String> {
        let detected = seen
            .windows(ROUTE_CURSOR_QUERY.len())
            .filter(|window| *window == ROUTE_CURSOR_QUERY)
            .count();
        if detected > *queries {
            *queries = detected;
        }
        if self.daemon_answers_vt_queries() {
            return None;
        }
        while *answered < *queries {
            if let Err(error) = self
                .state
                .session_backend
                .write_input(&self.session_id, ROUTE_CURSOR_REPORT)
                .await
            {
                return Some(error);
            }
            *answered += 1;
        }
        None
    }

    /// The pane's retained output sequence range: a write to the pane advances it.
    fn sequence_range(&self) -> Option<(Option<u64>, Option<u64>)> {
        self.state
            .terminal_service
            .output_hub()
            .session_sequence_range(&self.session_id)
    }

    /// The pane's geometry, as the owning daemon reports it.
    async fn geometry(&self) -> (u16, u16) {
        let details = self
            .state
            .session_backend
            .describe_session(&self.session_id)
            .await
            .expect("the session this fixture created is live");
        (details.cols, details.rows)
    }

    /// What this host can say about the pane when a bounded wait on its output did not complete.
    ///
    /// Cause-neutral on purpose: it reports what separates "the pane never produced a byte" from
    /// "the pane produced output the reader never carried" from "the pane is gone", and asserts
    /// none of them.
    async fn pane_diagnosis(&self) -> String {
        let details = self
            .state
            .session_backend
            .describe_session(&self.session_id)
            .await;
        let range = self
            .state
            .terminal_service
            .output_hub()
            .session_sequence_range(&self.session_id);
        let owned = self.state.terminal_service.list_sessions();
        format!(
            "session {id}: details {details:?}; output-hub sequence range {range:?}; this host's \
             terminal service owns {owned:?}; {phases}",
            id = self.session_id,
            phases = self.server.phase_timeline(),
        )
    }

    /// Type one line through the reference submit route and wait for the pane to run it.
    ///
    /// The subscription is taken BEFORE the trigger, and the wait is bounded by an event, never by
    /// a fixed sleep.
    ///
    /// Two properties of the real pane shape the command. First, the session was created with
    /// `startup.kind = "shell"`, and this host's shell resolver starts `pwsh` on Windows, not a
    /// POSIX shell: a `printf` there is not a command the pane runs, and its echoed input alone
    /// would satisfy an assertion that never proved execution. The command is therefore written in
    /// the shell the resolver picks, with the marker split across that shell's own literals so the
    /// contiguous string exists only in the output (the convention `terminal/pty.rs` records:
    /// "write a command whose OUTPUT marker is split so the echoed input never contains it").
    /// Second, this harness is the pane's terminal client: a shell that asks its terminal for the
    /// cursor position before it starts is answered here (Windows ConPTY does; no unix shell is
    /// known to - see `remote/relay_server.rs` and the ssh helper fixtures). That mechanism is NOT
    /// offered as the cause of a failure on another platform. The wait's failure instead reports
    /// the observations that discriminate - the first output seen, whether a cursor query was
    /// detected and answered, whether a write failed, and what the host says about the pane - and
    /// none of them is asserted to be the cause.
    async fn submit_and_await_marker(&self, marker: &str) {
        self.submit_and_await_marker_at(marker, &self.server, &self.route("submit"))
            .await;
    }

    async fn submit_and_await_marker_at(
        &self,
        marker: &str,
        server: &ReferenceRouteServer,
        path: &str,
    ) {
        let (prefix, suffix) = marker
            .split_once('_')
            .expect("the marker names a prefix and a suffix the shell joins");
        let command = if cfg!(windows) {
            format!("Write-Output ('{prefix}_' + '{suffix}')")
        } else {
            format!("printf '{prefix}_%s\\n' '{suffix}'\n")
        };
        self.submit_command_and_await_marker_at(marker, &command, server, path)
            .await;
    }

    /// Print the marker and then leave the shell in a long foreground sleep, so the marker is the
    /// last output the pane produces on its own: the shell prints no further prompt while its
    /// foreground job runs. The terminal is back in cooked mode with echo on for that job, so a
    /// write to the pane is still echoed and still advances its output sequence.
    ///
    /// The command carries no trailing newline: the submit route's own separately written Enter
    /// is its only terminator, so no second Enter is left to be echoed after the marker.
    ///
    /// PowerShell gets .NET calls: its first cmdlet loads a module, silently, which a loaded host
    /// takes long for.
    async fn park_pane_after_marker(&self, marker: &str) {
        let (prefix, suffix) = marker
            .split_once('_')
            .expect("the marker names a prefix and a suffix the shell joins");
        let command = if cfg!(windows) {
            format!("[Console]::WriteLine('{prefix}_' + '{suffix}'); [Threading.Thread]::Sleep(-1)")
        } else {
            format!("printf '{prefix}_%s\\n' '{suffix}'; sleep 100000")
        };
        self.submit_command_and_await_marker_at(
            marker,
            &command,
            &self.server,
            &self.route("submit"),
        )
        .await;
    }

    async fn submit_command_and_await_marker_at(
        &self,
        marker: &str,
        command: &str,
        server: &ReferenceRouteServer,
        path: &str,
    ) {
        crate::test_support::read_as_idle_agent(&self.state.agent_events, &self.session_id);
        let attachment = self
            .state
            .session_backend
            .attach_with_sequence(&self.session_id, None)
            .await
            .expect("attach the pane");
        // The attach's own replay is the pane's first word, and it is the only way to hear it:
        // this harness attaches after the fixture created the session, so anything the pane
        // emitted in between was published before any subscription existed, and a live-only
        // reader can never be told about it. `output_hub::subscribe_with_sequence` takes the
        // snapshot and the subscription in one critical section, so seeded from the snapshot the
        // window below covers the pane from its first byte onward, in either order of the reader
        // and this attach. That is why the window is seeded; it is not offered as the cause of a
        // failure on any particular platform. Startup cursor queries remain in this replay
        // because the terminal emulator must answer them.
        let mut queries = 0usize;
        let mut answered = 0usize;
        // The query window is scanned BEFORE the wait for live output. On Windows the pane's
        // cursor query may have arrived before this attach and the shell does not start until it
        // is answered, so a detector that watched only live chunks would wait on a pane that is
        // waiting on the answer. The live loop below repeats the same pass for anything later.
        let write_error = self
            .answer_cursor_queries(&attachment.snapshot.history, &mut queries, &mut answered)
            .await;
        let request_id = uuid::Uuid::new_v4().to_string();
        let (status, body) = server
            .request(
                "POST",
                path,
                Some(&self.control),
                Some(&self.submit_mutation(
                    &request_id,
                    serde_json::json!({ "text": command, "origin": "chat" }),
                )),
            )
            .await;
        assert_eq!(status, 200, "submit: {body}");
        self.expect_marker(marker, attachment, queries, answered, write_error)
            .await;
    }

    /// Waits for the submitted line's marker on `attachment`, taken before the submit. `queries`,
    /// `answered` and `last_write_error` are what the replay's cursor queries came to.
    async fn expect_marker(
        &self,
        marker: &str,
        attachment: crate::terminal::SessionAttachment,
        mut queries: usize,
        mut answered: usize,
        mut last_write_error: Option<String>,
    ) {
        let mut seen: Vec<u8> = attachment.snapshot.history;
        let seeded = seen.len();
        let gap = attachment.snapshot.gap.is_some();
        let mut watch = attachment.receiver;
        let mut query_window = seen.clone();
        // The bound is on the pane's silence, not on the whole start: a shell on a loaded host is
        // slow to draw its prompt and the typed line, but each piece it prints shows it runs.
        let observed = async {
            loop {
                let next = tokio::time::timeout(std::time::Duration::from_secs(20), watch.recv());
                let Ok(next) = next.await else {
                    return false;
                };
                match next {
                    Ok(chunk) => {
                        seen.extend_from_slice(&chunk.bytes);
                        query_window.extend_from_slice(&chunk.bytes);
                        if seen
                            .windows(marker.len())
                            .any(|window| window == marker.as_bytes())
                        {
                            return true;
                        }
                        // A shell that asks its terminal for the cursor before it starts is
                        // answered here, and the same pass already ran over the window above.
                        // Whether this host's pane asks is not assumed: the count and the
                        // dispatch are reported in the failure below.
                        if let Some(error) = self
                            .answer_cursor_queries(&query_window, &mut queries, &mut answered)
                            .await
                        {
                            last_write_error = Some(error);
                            return false;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return false,
                }
            }
        }
        .await;
        if !observed {
            let pane = self.pane_diagnosis().await;
            // The bytes are the one datum a count cannot carry: a query, a fragment of one, a
            // prompt and an echo of the typed line are all "some bytes and no marker".
            let dump = escaped_bytes(&seen, ROUTE_SEEN_DUMP_LIMIT);
            // Who owned the replies decides whether this harness was allowed to answer at all, so
            // a failure names it rather than leaving the next reader to re-derive it.
            let daemon_answers = self.daemon_answers_vt_queries();
            panic!(
                "the pane must run {marker} and print it within the deadline: {} bytes observed \
                 ({seeded} replayed at the attach, replay gap {gap}), observed bytes: {dump}; \
                 {queries} cursor query(ies) detected, {answered} answer(s) dispatched, last write \
                 error {last_write_error:?}, daemon answers VT queries {daemon_answers}; {pane}",
                seen.len()
            );
        }
    }
}

#[tokio::test]
async fn a_reference_chat_submit_through_the_relay_reaches_the_real_pane() {
    use crate::paired_host::{
        secure_http::SecureHttpSession, service::PairedHostService,
        test_e2e_relay::pair_running_host,
    };
    use crate::remote::relay_client::RelayClient;
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    use ferryx_relay::relay_server::{relay_router, RelayState};

    // Given an isolated gateway, real PTY, and production E2E-only relay/client with synthetic keys.
    let fixture = fixture().await;
    crate::test_support::read_as_idle_agent(&fixture.state.agent_events, &fixture.session_id);
    let relay_state = RelayState::new_with_key_store(
        vec!["reference-route-enrollment".to_string()],
        fixture._root.path().join("relay-keys.json"),
    )
    .expect("isolated relay key store");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("relay listener");
    let addr = listener.local_addr().expect("relay address");
    let mut tasks = tokio::task::JoinSet::new();
    tasks.spawn(async move {
        axum::serve(
            listener,
            relay_router(relay_state).into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .expect("serve isolated relay");
    });
    let key = ed25519_dalek::SigningKey::from_bytes(&[37; 32]);
    let identity = crate::remote::auth::MachineIdentity {
        machine_id: "reference-route-relay".to_string(),
        display_name: "reference route relay".to_string(),
        public_key: STANDARD.encode(key.verifying_key().to_bytes()),
        private_key: STANDARD.encode(key.to_bytes()),
    };
    let client = RelayClient::with_identity(
        format!("ws://{addr}"),
        identity,
        fixture.server.addr.to_string(),
    )
    .with_auth_manager((*fixture.state.auth_manager).clone())
    .with_enrollment_token("reference-route-enrollment");
    let running = client.clone();
    tasks.spawn(async move { running.run().await });
    let outcome = futures_util::FutureExt::catch_unwind(std::panic::AssertUnwindSafe(async {
        let service = PairedHostService::open_test_loopback(fixture._root.path().join("desktop"));
        let host = pair_running_host(
            &service,
            &client,
            &fixture.state.auth_manager,
            &format!("http://{addr}"),
            crate::remote::auth::DeviceAccessScope::Machine,
        )
        .await
        .expect("pair over the relay");
        let lease = service
            .test_capture(host.host_id, host.generation)
            .await
            .expect("paired credential");
        let token = lease.token().expect("live credential").to_owned();
        let attach = lease.attach().expect("attach identity").clone();
        let http = reqwest::Client::builder()
            .no_proxy()
            .timeout(std::time::Duration::from_secs(15))
            .build()
            .expect("http client");
        let marker = "RELAY_REFERENCE_ROUTE_MARKER";
        let attachment = fixture
            .state
            .session_backend
            .attach_with_sequence(&fixture.session_id, None)
            .await
            .expect("attach the pane");
        let request_id = uuid::Uuid::new_v4().to_string();
        let command = format!("printf '{marker}\\n'");
        let body = fixture.submit_mutation(
            &request_id,
            serde_json::json!({ "text": command, "origin": "chat" }),
        );
        let mut session = SecureHttpSession::establish(
            &http,
            None,
            &format!("http://{addr}"),
            &token,
            "reference-route-relay",
            &attach,
            &[],
        )
        .await
        .expect("establish E2E relay session");
        let (response, _) = session
            .request(
                "POST",
                &fixture.route("submit"),
                &[
                    ("Authorization", format!("Bearer {}", fixture.control)),
                    ("Content-Type", "application/json".to_owned()),
                ],
                Some(body.as_bytes()),
                64 * 1024,
            )
            .await
            .expect("E2E submit");
        assert_eq!(
            response.status,
            200,
            "submit: {}",
            String::from_utf8_lossy(&response.body)
        );
        fixture.expect_marker(marker, attachment, 0, 0, None).await;
    }))
    .await;
    tasks.abort_all();
    while tasks.join_next().await.is_some() {}
    fixture.server.stop().await;
    if let Err(panic) = outcome {
        std::panic::resume_unwind(panic);
    }
}

/// Every documented route is registered on the existing gateway, and authentication precedes
/// every path, query and body decision.
#[tokio::test]
async fn every_reference_chat_route_is_registered_behind_authentication() {
    let fixture = fixture().await;
    for (method, suffix) in REFERENCE_CHAT_ROUTES {
        let path = fixture.route(suffix);
        let (status, body) = fixture.server.request(method, &path, None, None).await;
        assert_eq!(
            status, 401,
            "{method} {path} must be a registered, authenticated route (a 404 means unregistered): {body}"
        );
        assert!(
            body.contains("UNAUTHORIZED"),
            "{method} {path} must answer the machine error envelope: {body}"
        );
    }
    fixture.server.stop().await;
}

#[tokio::test]
async fn outcome_acknowledgement_clears_only_the_authenticated_current_target() {
    use crate::daemon::protocol::AgentOutcome;
    let fixture = fixture().await;
    let hub = fixture.state.terminal_service.output_hub();
    let states = fixture
        .state
        .machine_services
        .as_ref()
        .unwrap()
        .sessions
        .agent_state_hub();
    assert!(hub.enable_program_status(&fixture.session_id));
    hub.publish(&fixture.session_id, b"\x1b]7501;state=done\x1b\\".to_vec())
        .unwrap();
    assert_eq!(
        states.current(&fixture.session_id).unwrap().outcome,
        Some(AgentOutcome::Done)
    );
    let path = fixture.route("acknowledge-outcome");
    let query = fixture.read_query(
        "",
        &fixture.daemon_epoch,
        &reference_files::reference_host_id(),
        &[],
    );
    let (status, _) = fixture
        .server
        .request("POST", &format!("{path}?{query}"), None, None)
        .await;
    assert_eq!(status, 401);
    let stale = fixture.read_query("", "0", &reference_files::reference_host_id(), &[]);
    let (status, _) = fixture
        .server
        .request(
            "POST",
            &format!("{path}?{stale}"),
            Some(&fixture.control),
            None,
        )
        .await;
    assert_eq!(status, 410);
    assert_eq!(
        states.current(&fixture.session_id).unwrap().outcome,
        Some(AgentOutcome::Done)
    );
    let foreign_host = fixture.read_query("", &fixture.daemon_epoch, "not-this-host", &[]);
    let foreign_owner = fixture.read_query_naming_owner(
        &fixture.session_id,
        "",
        &fixture.daemon_epoch,
        &reference_files::reference_host_id(),
        ROUTE_TEST_FOREIGN_OWNER,
        &[],
    );
    let foreign_session = fixture.read_query_for(
        &uuid::Uuid::new_v4().to_string(),
        "",
        &fixture.daemon_epoch,
        &reference_files::reference_host_id(),
        &[],
    );
    // A foreign owner is refused as a foreign incarnation (410), like every other route.
    for (foreign, expected) in [
        (foreign_host, 403),
        (foreign_owner, 410),
        (foreign_session, 403),
    ] {
        let (status, body) = fixture
            .server
            .request(
                "POST",
                &format!("{path}?{foreign}"),
                Some(&fixture.control),
                None,
            )
            .await;
        assert_eq!(status, expected, "{body}");
        assert_eq!(
            states.current(&fixture.session_id).unwrap().outcome,
            Some(AgentOutcome::Done)
        );
    }
    let (status, body) = fixture
        .server
        .request(
            "POST",
            &format!("{path}?{query}"),
            Some(&fixture.control),
            None,
        )
        .await;
    assert_eq!(status, 204, "{body}");
    assert_eq!(states.current(&fixture.session_id).unwrap().outcome, None);
    fixture
        .state
        .terminal_service
        .close_session(&fixture.session_id)
        .await
        .unwrap();
    fixture.server.stop().await;
}

#[tokio::test]
async fn a_view_only_device_cannot_acknowledge_an_outcome() {
    use crate::daemon::protocol::AgentOutcome;
    let fixture = fixture().await;
    let hub = fixture.state.terminal_service.output_hub();
    let states = fixture
        .state
        .machine_services
        .as_ref()
        .unwrap()
        .sessions
        .agent_state_hub();
    assert!(hub.enable_program_status(&fixture.session_id));
    hub.publish(&fixture.session_id, b"\x1b]7501;state=done\x1b\\".to_vec())
        .unwrap();
    let path = fixture.route("acknowledge-outcome");
    let query = fixture.read_query(
        "",
        &fixture.daemon_epoch,
        &reference_files::reference_host_id(),
        &[],
    );
    let (status, body) = fixture
        .server
        .request(
            "POST",
            &format!("{path}?{query}"),
            Some(&fixture.view),
            None,
        )
        .await;
    assert_eq!(
        status, 404,
        "a machine-only pane is hidden from a mirror view device: {body}"
    );
    assert!(body.contains("NOT_FOUND"), "{body}");
    assert_eq!(
        states.current(&fixture.session_id).unwrap().outcome,
        Some(AgentOutcome::Done)
    );
    fixture
        .state
        .terminal_service
        .close_session(&fixture.session_id)
        .await
        .unwrap();
    fixture.server.stop().await;
}

/// The target fences: the daemon incarnation, the owning host and the session itself.
#[tokio::test]
async fn a_reference_chat_read_refuses_a_foreign_target() {
    let fixture = fixture().await;
    let path = fixture.route("screen");

    let foreign_epoch =
        fixture.read_query("codex", "0", &reference_files::reference_host_id(), &[]);
    let (status, body) = fixture
        .server
        .request(
            "GET",
            &format!("{path}?{foreign_epoch}"),
            Some(&fixture.control),
            None,
        )
        .await;
    assert_eq!(status, 410, "a foreign daemon incarnation: {body}");
    assert!(body.contains("TARGET_EXPIRED"), "{body}");

    let foreign_host = fixture.read_query("codex", &fixture.daemon_epoch, "not-this-host", &[]);
    let (status, body) = fixture
        .server
        .request(
            "GET",
            &format!("{path}?{foreign_host}"),
            Some(&fixture.control),
            None,
        )
        .await;
    assert_eq!(status, 403, "a foreign owning host: {body}");
    assert!(body.contains("FORBIDDEN"), "{body}");

    let missing_registry = fixture.read_query(
        "",
        &fixture.daemon_epoch,
        &reference_files::reference_host_id(),
        &[],
    );
    let (status, body) = fixture
        .server
        .request(
            "GET",
            &format!("{}?{missing_registry}", fixture.route("history")),
            Some(&fixture.control),
            None,
        )
        .await;
    assert_eq!(status, 400, "a history read names its reader: {body}");
    assert!(body.contains("INVALID_REQUEST"), "{body}");

    // The query's own claim is fenced on its own: this read is addressed to this host's own live
    // session with this host's own incarnation, and names a session that is not the route's. The
    // mismatch is the only thing wrong with it, so a missing fence shows up here as a 200 rather
    // than as a refusal some other fence happened to produce.
    let mismatched = fixture.read_query_for(
        &uuid::Uuid::new_v4().to_string(),
        "codex",
        &fixture.daemon_epoch,
        &reference_files::reference_host_id(),
        &[],
    );
    let (status, body) = fixture
        .server
        .request(
            "GET",
            &format!("{path}?{mismatched}"),
            Some(&fixture.control),
            None,
        )
        .await;
    assert_eq!(status, 403, "a query naming another session: {body}");
    assert!(body.contains("FORBIDDEN"), "{body}");

    // A session this host does not own: the query names the route's own id, so the mismatch fence
    // above has nothing to refuse and the ownership fence is what answers.
    let unknown = uuid::Uuid::new_v4().to_string();
    let unknown_query = fixture.read_query_for(
        &unknown,
        "codex",
        &fixture.daemon_epoch,
        &reference_files::reference_host_id(),
        &[],
    );
    let (status, body) = fixture
        .server
        .request(
            "GET",
            &format!("{REFERENCE_CHAT_ROUTE_PREFIX}/{unknown}/screen?{unknown_query}"),
            Some(&fixture.control),
            None,
        )
        .await;
    assert_eq!(status, 404, "a session this host does not own: {body}");
    assert!(body.contains("NOT_FOUND"), "{body}");

    fixture.server.stop().await;
}

/// A target naming another owner is refused on every original-pane route - reads and mutations
/// alike - and the refusals write nothing and resize nothing.
///
/// This is the plan's screen negative (task 6: "segmented VT versus replay gap/wrong owner and
/// recorded zero writes/resizes"), and the fence that answers it is the shared target binding
/// rather than the screen reader: \`reference_chat::screen\` performs no authorization by design.
/// A valid control runs first, so a refusal produced by an unrelated guard cannot stand in.
#[tokio::test]
async fn a_target_naming_another_owner_is_refused_without_writing_or_resizing() {
    let fixture = fixture().await;
    assert!(
        !fixture.state.reference_owner_id.is_empty()
            && fixture.state.reference_owner_id != ROUTE_TEST_FOREIGN_OWNER,
        "the gateway's owner identity is its own value, never the caller's"
    );
    // The pane's own startup output (the login shell's first prompt) is asynchronous and may land
    // at any time after the session is created; on a loaded host it lands after the baseline
    // below. Park the pane first, so everything it will emit by itself has been emitted before
    // the baseline is taken, and any later output can only come from a write.
    fixture.park_pane_after_marker("REFUSAL_PARKED").await;

    // Valid control: this gateway's own owner is served, so the refusals below are the fence's.
    let control = fixture.read_query(
        "codex",
        &fixture.daemon_epoch,
        &reference_files::reference_host_id(),
        &[],
    );
    let (status, body) = fixture
        .server
        .request(
            "GET",
            &format!("{}?{control}", fixture.route("screen")),
            Some(&fixture.control),
            None,
        )
        .await;
    assert_eq!(
        status, 200,
        "the gateway's own owner must still be served: {body}"
    );
    let geometry_before = fixture.geometry().await;
    let sequences_before = fixture.sequence_range();

    // Every read, with a foreign owner and nothing else changed.
    for suffix in ["screen", "history", "prompt"] {
        let foreign = fixture.read_query_naming_owner(
            &fixture.session_id,
            "codex",
            &fixture.daemon_epoch,
            &reference_files::reference_host_id(),
            ROUTE_TEST_FOREIGN_OWNER,
            &[],
        );
        let (status, body) = fixture
            .server
            .request(
                "GET",
                &format!("{}?{foreign}", fixture.route(suffix)),
                Some(&fixture.control),
                None,
            )
            .await;
        assert_eq!(
            status, 410,
            "a foreign owner on {suffix} must be refused: {body}"
        );
        assert!(
            body.contains("TARGET_EXPIRED"),
            "typed refusal on {suffix}: {body}"
        );
    }

    // The mutation envelope carries the owner inside its target, and is fenced the same way.
    let request_id = uuid::Uuid::new_v4().to_string();
    let (status, body) = fixture
        .server
        .request(
            "POST",
            &fixture.route("submit"),
            Some(&fixture.control),
            Some(&fixture.mutation_naming_owner(
                &request_id,
                ROUTE_TEST_FOREIGN_OWNER,
                serde_json::json!({ "text": "never typed\n", "origin": "chat" }),
            )),
        )
        .await;
    assert_eq!(
        status, 410,
        "a foreign owner must not reach a mutation: {body}"
    );
    assert!(
        body.contains("TARGET_EXPIRED"),
        "typed refusal on submit: {body}"
    );

    // Zero writes and zero resizes: the parked pane emits nothing by itself, and echoes anything
    // written to it, so a refused target must leave both observables exactly as the control
    // left them.
    assert_eq!(
        fixture.geometry().await,
        geometry_before,
        "a refused target resized the pane"
    );
    assert_eq!(
        fixture.sequence_range(),
        sequences_before,
        "a refused target wrote to the pane"
    );

    // The parked job must not outlive the test. Its foreground `sleep` owns the terminal, so the
    // EOF the session's writer sends when it is dropped reaches the sleep rather than the shell,
    // the shell never exits, and the pane's reader stays blocked in its read: that blocking thread
    // belongs to this test's runtime, whose drop waits for it, so the test would never return.
    // Closing the session terminates the shell and its foreground job, reaps them, and ends the
    // reader before the runtime is dropped.
    let closed = fixture
        .state
        .terminal_service
        .close_session(&fixture.session_id)
        .await;
    assert!(closed.is_ok(), "the parked pane must close: {closed:?}");

    fixture.server.stop().await;
}

/// This fixture's pane is a machine-created session, so a Mirror device is refused as if the
/// session were unknown. A view device still cannot apply a control: that route checks
/// permission before it resolves the session. The Control requirement for a pane Mirror can
/// see is `a_view_device_is_forbidden_from_mutating_a_mirror_visible_pane`.
#[tokio::test]
async fn a_view_only_device_cannot_mutate_a_reference_chat_target() {
    let fixture = fixture().await;
    let query = fixture.read_query(
        "codex",
        &fixture.daemon_epoch,
        &reference_files::reference_host_id(),
        &[],
    );
    let (status, body) = fixture
        .server
        .request(
            "GET",
            &format!("{}?{query}", fixture.route("screen")),
            Some(&fixture.view),
            None,
        )
        .await;
    assert_eq!(
        status, 404,
        "a machine-only pane is hidden from a mirror view device: {body}"
    );
    assert!(body.contains("NOT_FOUND"), "{body}");

    let request_id = uuid::Uuid::new_v4().to_string();
    let (status, body) = fixture
        .server
        .request(
            "POST",
            &fixture.route("submit"),
            Some(&fixture.view),
            Some(&fixture.mutation(
                &request_id,
                serde_json::json!({ "text": "never typed\n", "origin": "chat" }),
            )),
        )
        .await;
    assert_eq!(
        status, 404,
        "a machine-only pane is hidden before a view device can type: {body}"
    );
    assert!(body.contains("NOT_FOUND"), "{body}");

    let (status, body) = fixture
        .server
        .request(
            "POST",
            &fixture.route("files"),
            Some(&fixture.view),
            Some(&fixture.mutation(
                &uuid::Uuid::new_v4().to_string(),
                serde_json::json!({
                    "name": "never-staged.txt",
                    "mediaType": "text/plain",
                    "sizeBytes": 0,
                    "contentBase64": "",
                }),
            )),
        )
        .await;
    assert_eq!(
        status, 404,
        "a machine-only pane is hidden before a view device can stage: {body}"
    );
    assert!(body.contains("NOT_FOUND"), "{body}");

    let (status, body) = fixture
        .server
        .request(
            "POST",
            &fixture.route("control"),
            Some(&fixture.view),
            Some(&fixture.control_body(&uuid::Uuid::new_v4().to_string(), "model", "sonnet")),
        )
        .await;
    assert_eq!(
        status, 403,
        "a view-only device must not apply a control: {body}"
    );
    assert!(body.contains("FORBIDDEN"), "{body}");

    fixture.server.stop().await;
}

/// A View-permission Mirror device may read a pane the journal does not own, and every mutation
/// route still answers that device 403. The machine-created fixture pane stays hidden (404).
#[tokio::test]
async fn a_view_device_is_forbidden_from_mutating_a_mirror_visible_pane() {
    let fixture = fixture().await;
    let desktop = fixture.spawn_desktop_pane();
    let services = fixture
        .state
        .machine_services
        .as_ref()
        .expect("machine services");
    assert_eq!(
        services.sessions.machine_only_async(&desktop).await,
        Ok(false),
        "a desktop pane is visible to Mirror"
    );
    assert_eq!(
        services
            .sessions
            .machine_only_async(&fixture.session_id)
            .await,
        Ok(true),
        "the fixture pane stays machine-only"
    );

    let provider = "deskpayload";
    let path = fixture._root.path().join(format!("{provider}.jsonl"));
    let path_text = path.display().to_string();
    let patch = "*** Begin Patch\n*** Update File: notes.txt\n@@\n-old\n+new\n*** End Patch";
    // Large enough that the tool part carries a fetchable output payload ref.
    let output = "l".repeat(4_100);
    let transcript = format!(
        "{}\n{}\n{}\n{}\n{}\n{}\n{}\n",
        serde_json::json!({"timestamp":"2026-10-06T09:00:00.000Z","type":"session_meta","payload":{"id":provider,"cwd":"project","cli_version":"0.1.0"}}),
        serde_json::json!({"timestamp":"2026-10-06T09:00:01.000Z","type":"event_msg","payload":{"type":"task_started","turn_id":"t1"}}),
        serde_json::json!({"timestamp":"2026-10-06T09:00:01.000Z","type":"event_msg","payload":{"type":"user_message","kind":"plain","message":"show the log"}}),
        serde_json::json!({"timestamp":"2026-10-06T09:00:01.100Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"show the log"}]}}),
        serde_json::json!({"timestamp":"2026-10-06T09:00:02.000Z","type":"response_item","payload":{"type":"function_call","name":"exec_command","arguments":"{\"cmd\":\"cat log\"}","call_id":"c-out"}}),
        serde_json::json!({"timestamp":"2026-10-06T09:00:03.000Z","type":"response_item","payload":{"type":"function_call_output","call_id":"c-out","output":output}}),
        serde_json::json!({"timestamp":"2026-10-06T09:00:04.000Z","type":"response_item","payload":{"type":"custom_tool_call","name":"apply_patch","call_id":"c-diff","input":patch}}),
    );
    std::fs::write(&path, transcript).expect("transcript");
    crate::daemon::session_service::daemon_sessions(services.sessions.as_ref())
        .publish_agent_state_for_test(crate::daemon::agent_state::AgentState {
            session_id: desktop.clone(),
            state: "idle".into(),
            agent: Some("codex".into()),
            provider_session: Some(crate::daemon::protocol::AgentProviderSession {
                launcher: None,
                key: crate::daemon::protocol::AgentProviderSessionKey::SessionId,
                id: provider.into(),
                transcript_path: Some(path_text.clone()),
            }),
            detail: None,
            origin: crate::daemon::protocol::AgentStateOrigin::Agent,
            outcome: None,
            kind: None,
        });
    let query = fixture.read_query_for(
        &desktop,
        "codex",
        &fixture.daemon_epoch,
        &reference_files::reference_host_id(),
        &[("providerSessionId", provider.to_string())],
    );
    let history = format!("{}?{query}", fixture.route_for(&desktop, "history"));
    let (status, body) = fixture
        .server
        .request("GET", &history, Some(&fixture.view), None)
        .await;
    assert_eq!(
        status, 200,
        "a view device may read a mirror-visible pane: {body}"
    );
    assert!(!body.contains(&path_text), "history leaked a path");
    let page: serde_json::Value = serde_json::from_str(&body).expect("history page");
    let output_ref = page["turns"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|turn| turn["parts"].as_array().into_iter().flatten())
        .find_map(|part| part["outputPayload"]["ref"].as_str().map(str::to_string))
        .expect("output payload ref");
    let payload = format!(
        "{}?{query}&ref={}",
        fixture.route_for(&desktop, "payload"),
        query_escape(&output_ref)
    );
    let (status, body) = fixture
        .server
        .request("GET", &payload, Some(&fixture.view), None)
        .await;
    assert_eq!(
        status, 200,
        "a view device may read a payload of a mirror-visible pane: {body}"
    );
    assert!(!body.contains(&path_text), "payload leaked a path");

    let submit = fixture.retarget(
        &fixture.mutation(
            &uuid::Uuid::new_v4().to_string(),
            serde_json::json!({ "text": "never typed\n", "origin": "chat" }),
        ),
        &desktop,
    );
    assert_view_forbidden(
        &fixture,
        "POST",
        &fixture.route_for(&desktop, "submit"),
        Some(&submit),
        "submit",
    )
    .await;
    let stage = fixture.retarget(
        &fixture.mutation(
            &uuid::Uuid::new_v4().to_string(),
            serde_json::json!({
                "name": "never-staged.txt",
                "mediaType": "text/plain",
                "sizeBytes": 0,
                "contentBase64": "",
            }),
        ),
        &desktop,
    );
    assert_view_forbidden(
        &fixture,
        "POST",
        &fixture.route_for(&desktop, "files"),
        Some(&stage),
        "stage",
    )
    .await;
    let stop = fixture.retarget(
        &fixture.mutation(
            &uuid::Uuid::new_v4().to_string(),
            serde_json::json!({ "capability": "providerInterrupt" }),
        ),
        &desktop,
    );
    assert_view_forbidden(
        &fixture,
        "POST",
        &fixture.route_for(&desktop, "stop"),
        Some(&stop),
        "stop",
    )
    .await;
    let answer = fixture.retarget(
        &fixture.mutation(
            &uuid::Uuid::new_v4().to_string(),
            serde_json::json!({
                "promptId": "p",
                "screenRevision": "1",
                "answer": { "optionIndex": 0 },
            }),
        ),
        &desktop,
    );
    assert_view_forbidden(
        &fixture,
        "POST",
        &fixture.route_for(&desktop, "answer"),
        Some(&answer),
        "answer",
    )
    .await;
    let control = fixture.retarget(
        &fixture.control_body(&uuid::Uuid::new_v4().to_string(), "model", "sonnet"),
        &desktop,
    );
    assert_view_forbidden(
        &fixture,
        "POST",
        &fixture.route_for(&desktop, "control"),
        Some(&control),
        "control",
    )
    .await;
    let delete = format!(
        "{}?{query}",
        fixture.route_for(&desktop, &format!("files/{}", uuid::Uuid::new_v4()))
    );
    assert_view_forbidden(&fixture, "DELETE", &delete, None, "delete").await;
    let acknowledge = format!(
        "{}?{query}",
        fixture.route_for(&desktop, "acknowledge-outcome")
    );
    assert_view_forbidden(&fixture, "POST", &acknowledge, None, "acknowledge").await;

    let _ = fixture.state.terminal_service.close_session(&desktop).await;
    fixture.server.stop().await;
}

async fn assert_view_forbidden(
    fixture: &ReferenceRouteFixture,
    method: &str,
    path: &str,
    body: Option<&str>,
    what: &str,
) {
    let (status, text) = fixture
        .server
        .request(method, path, Some(&fixture.view), body)
        .await;
    assert_eq!(status, 403, "{what} must require Control: {text}");
    assert!(text.contains("FORBIDDEN"), "{what}: {text}");
}

/// Posts one queue request for the fixture pane and answers its status and body.
async fn post_queue(
    fixture: &ReferenceRouteFixture,
    token: &str,
    session_id: &str,
    params: serde_json::Value,
) -> (u16, String) {
    let request_id = uuid::Uuid::new_v4().to_string();
    let envelope = fixture.retarget(&fixture.mutation(&request_id, params), session_id);
    fixture
        .server
        .request(
            "POST",
            &fixture.route_for(session_id, "queue"),
            Some(token),
            Some(&envelope),
        )
        .await
}

fn queue_rows(body: &str) -> Vec<serde_json::Value> {
    let reply: serde_json::Value = serde_json::from_str(body).expect("a ScopeResult");
    reply["data"]["rows"].as_array().expect("rows").clone()
}

#[tokio::test]
async fn a_view_only_device_cannot_queue_a_message() {
    let fixture = fixture().await;
    let desktop = fixture.spawn_desktop_pane();
    let enqueue = serde_json::json!({ "action": "enqueue", "text": "hello", "unconfirmed": true });
    let (status, body) = post_queue(&fixture, &fixture.view, &desktop, enqueue).await;
    assert_eq!(status, 403, "{body}");

    let list = serde_json::json!({ "action": "list" });
    let (status, body) = post_queue(&fixture, &fixture.control, &desktop, list).await;
    assert_eq!(status, 200, "{body}");
    assert!(queue_rows(&body).is_empty());
    fixture.server.stop().await;
}

#[tokio::test]
async fn a_queued_row_is_listed_and_removed_only_through_its_own_pane() {
    let fixture = fixture().await;
    let desktop = fixture.spawn_desktop_pane();
    let enqueue = serde_json::json!({ "action": "enqueue", "text": "hello", "unconfirmed": true });
    let (status, body) = post_queue(&fixture, &fixture.control, &fixture.session_id, enqueue).await;
    assert_eq!(status, 200, "{body}");
    let id = queue_rows(&body)[0]["id"].as_str().expect("id").to_string();

    let remove = serde_json::json!({ "action": "remove", "id": id });
    let (status, body) = post_queue(&fixture, &fixture.control, &desktop, remove).await;
    assert_ne!(status, 200, "{body}");

    let list = serde_json::json!({ "action": "list" });
    let (status, body) = post_queue(&fixture, &fixture.control, &fixture.session_id, list).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(queue_rows(&body).len(), 1);
    fixture.server.stop().await;
}

#[tokio::test]
async fn a_queued_attachment_is_held_from_the_age_sweep() {
    let fixture = fixture().await;
    let (status, body) = fixture.stage("shot.txt", b"held").await;
    assert_eq!(status, 200, "{body}");
    let staged: serde_json::Value = serde_json::from_str(&body).expect("stage result");
    let id = staged["data"]["receipt"]["attachmentId"]
        .as_str()
        .expect("id");
    let mention = staged["data"]["mentionText"].as_str().expect("mention");
    let enqueue = serde_json::json!({
        "action": "enqueue",
        "text": format!("read {mention}"),
        "unconfirmed": true,
    });
    let (status, body) = post_queue(&fixture, &fixture.control, &fixture.session_id, enqueue).await;
    assert_eq!(status, 200, "{body}");

    let base = reference_files::reference_staging_base_dir(&fixture.worktree().await);
    reference_files::reference_prune_staging_root(&base, 0);
    assert!(base.join(id).exists());
    fixture.server.stop().await;
}

/// One ordered submit: accepted, deduplicated by request id, conflicted on a changed payload —
/// and never a resize of the pane it typed into.
#[tokio::test]
async fn an_ordered_submit_is_deduplicated_and_never_resizes_the_pane() {
    let fixture = fixture().await;
    crate::test_support::read_as_idle_agent(&fixture.state.agent_events, &fixture.session_id);
    let before = fixture.geometry().await;
    assert_eq!(before, (100, 30), "the fixture created a 100x30 pane");

    let request_id = uuid::Uuid::new_v4().to_string();
    let payload = serde_json::json!({ "text": "echo reference-route\n", "origin": "chat" });
    let (status, body) = fixture
        .server
        .request(
            "POST",
            &fixture.route("submit"),
            Some(&fixture.control),
            Some(&fixture.submit_mutation(&request_id, payload.clone())),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    let result: serde_json::Value = serde_json::from_str(&body).expect("a ScopeResult");
    assert_eq!(result["ok"], true, "{body}");
    assert_eq!(result["requestId"], request_id, "{body}");
    assert_eq!(
        result["data"]["receipt"]["stage"], "accepted",
        "the writer took the bytes; that is accepted, never providerRead: {body}"
    );

    // The same request id with the same payload returns the recorded state.
    let (status, body) = fixture
        .server
        .request(
            "POST",
            &fixture.route("submit"),
            Some(&fixture.control),
            Some(&fixture.submit_mutation(&request_id, payload)),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    let duplicate: serde_json::Value = serde_json::from_str(&body).expect("a ScopeResult");
    assert_eq!(
        duplicate["ok"], true,
        "a duplicate must replay its recorded state: {body}"
    );

    // The same request id with a different payload is a conflict, not a second send.
    let (status, body) = fixture
        .server
        .request(
            "POST",
            &fixture.route("submit"),
            Some(&fixture.control),
            Some(&fixture.submit_mutation(
                &request_id,
                serde_json::json!({ "text": "echo something else\n", "origin": "chat" }),
            )),
        )
        .await;
    assert_eq!(status, 409, "a conflicting payload must fail: {body}");
    assert!(body.contains("REQUEST_CONFLICT"), "{body}");

    assert_eq!(
        fixture.geometry().await,
        before,
        "no reference-chat route may resize the pane"
    );
    fixture.server.stop().await;
}

/// The reads: the pane's own screen, and a history page that discloses same-pane output rather
/// than claiming a native reader it does not have.
#[tokio::test]
async fn reference_chat_reads_serve_the_pane_screen_and_an_honest_history_page() {
    let fixture = fixture().await;
    let marker = "REFERENCE_ROUTE_MARKER";
    fixture.submit_and_await_marker(marker).await;
    let before = fixture.geometry().await;

    let query = fixture.read_query(
        "codex",
        &fixture.daemon_epoch,
        &reference_files::reference_host_id(),
        &[],
    );
    let (status, body) = fixture
        .server
        .request(
            "GET",
            &format!("{}?{query}", fixture.route("screen")),
            Some(&fixture.control),
            None,
        )
        .await;
    assert_eq!(status, 200, "{body}");
    let screen: serde_json::Value = serde_json::from_str(&body).expect("a screen snapshot");
    assert_eq!(screen["cols"], 100, "{body}");
    assert_eq!(screen["rows"], 30, "{body}");
    assert_eq!(screen["gap"], false, "{body}");
    assert_eq!(screen["truncated"], false, "{body}");
    assert!(
        screen["text"]
            .as_str()
            .is_some_and(|text| text.contains(marker)),
        "the read must show the pane's own screen: {body}"
    );
    assert!(
        screen["revision"]
            .as_str()
            .is_some_and(|revision| !revision.is_empty()),
        "{body}"
    );

    // A plain shell screen holds no card: a successful read with no prompt.
    let (status, body) = fixture
        .server
        .request(
            "GET",
            &format!("{}?{query}", fixture.route("prompt")),
            Some(&fixture.control),
            None,
        )
        .await;
    assert_eq!(status, 200, "{body}");
    let card: serde_json::Value = serde_json::from_str(&body).expect("a prompt read");
    assert_eq!(card["prompt"], serde_json::Value::Null, "{body}");
    assert!(
        card["screenRevision"]
            .as_str()
            .is_some_and(|revision| !revision.is_empty()),
        "an answer is validated against the revision it saw: {body}"
    );

    // A registry entry the reference has no reader for is same-pane output, disclosed as such.
    let scrollback = fixture.read_query(
        "droid",
        &fixture.daemon_epoch,
        &reference_files::reference_host_id(),
        &[("limit", "50".to_string())],
    );
    let (status, body) = fixture
        .server
        .request(
            "GET",
            &format!("{}?{scrollback}", fixture.route("history")),
            Some(&fixture.control),
            None,
        )
        .await;
    assert_eq!(status, 200, "{body}");
    let page: serde_json::Value = serde_json::from_str(&body).expect("a history page");
    assert_eq!(page["availability"], "scrollback", "{body}");
    assert_eq!(page["source"], "scrollback", "{body}");
    assert!(
        page["unavailableReason"]
            .as_str()
            .is_some_and(|reason| !reason.is_empty()),
        "a non-native page must disclose why: {body}"
    );
    assert!(
        page["generation"]
            .as_str()
            .is_some_and(|generation| !generation.is_empty()),
        "{body}"
    );

    // A native reader with no exact store is NOT_FOUND, never another session's newest file.
    let native = fixture.read_query(
        "codex",
        &fixture.daemon_epoch,
        &reference_files::reference_host_id(),
        &[],
    );
    let (status, body) = fixture
        .server
        .request(
            "GET",
            &format!("{}?{native}", fixture.route("history")),
            Some(&fixture.control),
            None,
        )
        .await;
    assert_eq!(
        status, 404,
        "no store identifies this pane's codex conversation: {body}"
    );
    assert!(body.contains("NOT_FOUND"), "{body}");

    assert_eq!(
        fixture.geometry().await,
        before,
        "a read never resizes the pane"
    );
    fixture.server.stop().await;
}

// rs-history-r22-1
#[tokio::test]
async fn a_history_read_naming_a_rotated_provider_session_is_refused_target_expired() {
    let fixture = fixture().await;
    let services = fixture
        .state
        .machine_services
        .as_ref()
        .expect("machine services");
    // The pane's agent started a new conversation: the daemon now publishes the rotated id.
    crate::daemon::session_service::daemon_sessions(services.sessions.as_ref())
        .publish_agent_state_for_test(crate::daemon::agent_state::AgentState {
            session_id: fixture.session_id.clone(),
            state: "working".into(),
            agent: Some("omo".into()),
            provider_session: Some(crate::daemon::protocol::AgentProviderSession {
                launcher: None,
                key: crate::daemon::protocol::AgentProviderSessionKey::SessionId,
                id: "provider-rotated".into(),
                transcript_path: None,
            }),
            detail: None,
            origin: crate::daemon::protocol::AgentStateOrigin::Agent,
            outcome: None,
            kind: None,
        });
    let stale = fixture.read_query(
        "omo",
        &fixture.daemon_epoch,
        &reference_files::reference_host_id(),
        &[("providerSessionId", "provider-before".to_string())],
    );
    let (status, body) = fixture
        .server
        .request(
            "GET",
            &format!("{}?{stale}", fixture.route("history")),
            Some(&fixture.control),
            None,
        )
        .await;
    assert_eq!(
        status, 410,
        "a stale provider session is never served: {body}"
    );
    assert!(body.contains("TARGET_EXPIRED"), "{body}");
    fixture.server.stop().await;
}

/// After a daemon replacement the launch arguments may be all that names an idle agent's
/// conversation: the pane still shows it, and a client that knows a newer one is not refused.
#[tokio::test]
async fn a_conversation_known_from_the_launch_arguments_is_shown_and_refuses_nothing() {
    let fixture = fixture().await;
    let home = fixture._root.path().join("launch-home");
    let store = home.join(".claude/projects/-project");
    std::fs::create_dir_all(&store).expect("claude store dir");
    let started = "4f0a1c2e-9d3b-4a7c-8e11-2b6f7c0d9a10";
    let switched = "5f0a1c2e-9d3b-4a7c-8e11-2b6f7c0d9a10";
    for (id, text) in [(started, "started-turn"), (switched, "switched-turn")] {
        let row = serde_json::json!({
            "type": "user",
            "uuid": format!("u-{text}"),
            "message": { "role": "user", "content": text },
        });
        std::fs::write(store.join(format!("{id}.jsonl")), format!("{row}\n"))
            .expect("write claude fixture");
    }
    *fixture.state.agent_history_home.write() = Some(home);
    let services = fixture
        .state
        .machine_services
        .as_ref()
        .expect("machine services");
    let provider = crate::daemon::protocol::AgentProviderSession {
        launcher: None,
        key: crate::daemon::protocol::AgentProviderSessionKey::SessionId,
        id: started.into(),
        transcript_path: None,
    };
    let published = services.sessions.agent_state_hub().publish_launch_argv(
        crate::daemon::agent_state::AgentState {
            session_id: fixture.session_id.clone(),
            state: "idle".into(),
            agent: Some("claude".into()),
            provider_session: Some(provider),
            detail: None,
            origin: crate::daemon::protocol::AgentStateOrigin::ProcessDiscovered,
            outcome: None,
            kind: None,
        },
        None,
    );
    assert!(published);

    let newer = vec![("providerSessionId", switched.to_string())];
    for (extras, shown) in [(vec![], "started-turn"), (newer, "switched-turn")] {
        let query = fixture.read_query(
            "claude",
            &fixture.daemon_epoch,
            &reference_files::reference_host_id(),
            &extras,
        );
        let path = format!("{}?{query}", fixture.route("history"));
        let (status, body) = fixture
            .server
            .request("GET", &path, Some(&fixture.control), None)
            .await;
        assert_eq!(status, 200, "{body}");
        assert!(body.contains(shown), "{body}");
    }

    // The session row says what the id is, so a client can keep the one it learned.
    let (status, body) = fixture
        .server
        .request("GET", "/api/v1/sessions", Some(&fixture.control), None)
        .await;
    assert_eq!(status, 200, "{body}");
    let inventory: serde_json::Value = serde_json::from_str(&body).expect("sessions body");
    let row = inventory["sessions"]
        .as_array()
        .expect("session rows")
        .iter()
        .find(|row| row["target"]["sessionId"] == fixture.session_id.as_str())
        .expect("the pane's row");
    assert_eq!(row["providerSession"], serde_json::Value::Null);
    assert_eq!(row["launchProviderSession"]["id"], started);
    fixture.server.stop().await;
}

/// The file lane stages on the owning host, previews what it staged, and deletes only explicitly.
#[tokio::test]
async fn staged_reference_files_round_trip_on_the_owning_host() {
    let fixture = fixture().await;
    let bytes = b"reference chat staged fixture\n";
    use base64::Engine as _;
    let content = base64::engine::general_purpose::STANDARD.encode(bytes);
    let request_id = uuid::Uuid::new_v4().to_string();
    let (status, body) = fixture
        .server
        .request(
            "POST",
            &fixture.route("files"),
            Some(&fixture.control),
            Some(&fixture.mutation(
                &request_id,
                serde_json::json!({
                    "name": "reference-fixture.txt",
                    "mediaType": "text/plain",
                    "sizeBytes": bytes.len(),
                    "contentBase64": content,
                }),
            )),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    let staged: serde_json::Value = serde_json::from_str(&body).expect("a ScopeResult");
    assert_eq!(staged["ok"], true, "{body}");
    assert_eq!(
        staged["data"]["receipt"]["hostId"],
        reference_files::reference_host_id(),
        "the receipt names the owning host: {body}"
    );
    assert_eq!(
        staged["data"]["receipt"]["sizeBytes"],
        bytes.len(),
        "{body}"
    );
    let attachment_id = staged["data"]["receipt"]["attachmentId"]
        .as_str()
        .expect("attachmentId")
        .to_string();
    assert_eq!(
        staged["data"]["mentionText"],
        format!(
            "@{}/{attachment_id}/reference-fixture.txt ",
            reference_files::REFERENCE_STAGING_DIR_NAME
        ),
        "the mention is editable text naming the worktree-relative staged path: {body}"
    );

    let query = fixture.read_query(
        "codex",
        &fixture.daemon_epoch,
        &reference_files::reference_host_id(),
        &[],
    );
    let (status, body) = fixture
        .server
        .request(
            "GET",
            &format!(
                "{}?{query}",
                fixture.route(&format!("files/{attachment_id}"))
            ),
            Some(&fixture.control),
            None,
        )
        .await;
    assert_eq!(status, 200, "{body}");
    let preview: serde_json::Value = serde_json::from_str(&body).expect("a preview");
    assert_eq!(preview["contentBase64"], content, "{body}");

    let (status, body) = fixture
        .server
        .request(
            "GET",
            &format!(
                "{}?{query}",
                fixture.route(&format!("files/{attachment_id}"))
            ),
            Some(&fixture.control),
            None,
        )
        .await;
    assert_eq!(
        status, 200,
        "a second preview must rewind the retained handle: {body}"
    );
    let preview: serde_json::Value = serde_json::from_str(&body).expect("second preview");
    assert_eq!(preview["contentBase64"], content, "{body}");

    // A file id that is not this target's is not a preview of anything.
    let foreign = fixture.route(&format!("files/{}", uuid::Uuid::new_v4()));
    let (status, body) = fixture
        .server
        .request(
            "GET",
            &format!("{foreign}?{query}"),
            Some(&fixture.control),
            None,
        )
        .await;
    assert_eq!(status, 404, "a foreign file id: {body}");
    assert!(body.contains("NOT_FOUND"), "{body}");

    // Deletion is explicit, and a view-only device cannot perform it.
    let own = fixture.route(&format!("files/{attachment_id}"));
    let (status, body) = fixture
        .server
        .request(
            "DELETE",
            &format!("{own}?{query}"),
            Some(&fixture.view),
            None,
        )
        .await;
    assert_eq!(
        status, 404,
        "a machine-only pane is hidden before a view device can delete: {body}"
    );
    assert!(body.contains("NOT_FOUND"), "{body}");

    let (status, body) = fixture
        .server
        .request(
            "DELETE",
            &format!("{own}?{query}"),
            Some(&fixture.control),
            None,
        )
        .await;
    assert_eq!(status, 204, "an explicit delete: {body}");
    assert!(
        !reference_files::reference_staging_base_dir(&fixture.worktree().await)
            .join(&attachment_id)
            .join("reference-fixture.txt")
            .exists(),
        "the retained handle must not prevent physical deletion"
    );

    let (status, body) = fixture
        .server
        .request(
            "GET",
            &format!("{own}?{query}"),
            Some(&fixture.control),
            None,
        )
        .await;
    assert_eq!(status, 404, "the deleted file is gone: {body}");

    fixture.server.stop().await;
}

#[cfg(any(unix, windows))]
#[tokio::test]
async fn staged_preview_keeps_original_bytes_after_parent_replacement() {
    use base64::Engine as _;

    for replacement in ["uuid", "base", "leaf"] {
        let fixture = fixture().await;
        let (status, body) = fixture.stage("original.txt", b"original").await;
        assert_eq!(status, 200, "{body}");
        let staged: serde_json::Value = serde_json::from_str(&body).expect("stage result");
        let id = staged["data"]["receipt"]["attachmentId"]
            .as_str()
            .expect("id");
        let base = reference_files::reference_staging_base_dir(&fixture.worktree().await);
        let replaced = match replacement {
            "base" => base.clone(),
            "leaf" => base.join(id).join("original.txt"),
            _ => base.join(id),
        };
        let held = replaced.with_extension("held");
        let outside = tempfile::tempdir().expect("outside directory");
        let outside_dir = if replacement == "base" {
            outside.path().join(id)
        } else {
            outside.path().to_path_buf()
        };
        std::fs::create_dir_all(&outside_dir).expect("outside parent");
        std::fs::write(outside_dir.join("original.txt"), b"outsider")
            .expect("same-size outside bytes");
        let query = fixture.read_query(
            "codex",
            &fixture.daemon_epoch,
            &reference_files::reference_host_id(),
            &[],
        );
        // Windows refuses to rename a file, or a directory above it, while the gateway holds that
        // file open, so there the replacement this test guards against cannot happen at all. The
        // refusal is the OS enforcing the same property: the preview still serves the original.
        #[cfg(windows)]
        if let Err(error) = std::fs::rename(&replaced, &held) {
            assert_eq!(
                error.kind(),
                std::io::ErrorKind::PermissionDenied,
                "{error}"
            );
            let (status, body) = fixture
                .server
                .request(
                    "GET",
                    &format!("{}?{query}", fixture.route(&format!("files/{id}"))),
                    Some(&fixture.control),
                    None,
                )
                .await;
            assert_eq!(status, 200, "{body}");
            let preview: serde_json::Value = serde_json::from_str(&body).expect("preview");
            assert_eq!(
                preview["contentBase64"],
                base64::engine::general_purpose::STANDARD.encode(b"original"),
                "{body}"
            );
            fixture.server.stop().await;
            continue;
        }
        #[cfg(unix)]
        std::fs::rename(&replaced, &held).expect("rename parent while handle is retained");
        let link_target = if replacement == "leaf" {
            outside_dir.join("original.txt")
        } else {
            outside.path().to_path_buf()
        };
        #[cfg(unix)]
        std::os::unix::fs::symlink(&link_target, &replaced)
            .expect("replace staged path with symlink");
        #[cfg(windows)]
        if replacement == "leaf" {
            std::os::windows::fs::symlink_file(&link_target, &replaced)
                .expect("file symlink privilege");
        } else {
            std::os::windows::fs::symlink_dir(&link_target, &replaced).expect(
                "directory symlink fixture requires Windows Developer Mode or symlink privilege",
            );
        }
        for _ in 0..2 {
            let (status, body) = fixture
                .server
                .request(
                    "GET",
                    &format!("{}?{query}", fixture.route(&format!("files/{id}"))),
                    Some(&fixture.control),
                    None,
                )
                .await;
            assert_eq!(status, 200, "{body}");
            let preview: serde_json::Value = serde_json::from_str(&body).expect("preview");
            assert_eq!(
                preview["contentBase64"],
                base64::engine::general_purpose::STANDARD.encode(b"original"),
                "{body}"
            );
        }
        #[cfg(unix)]
        std::fs::remove_file(&replaced).expect("remove symlink");
        #[cfg(windows)]
        if replacement == "leaf" {
            std::fs::remove_file(&replaced).expect("remove file symlink");
        } else {
            std::fs::remove_dir(&replaced).expect("remove directory symlink");
        }
        std::fs::rename(&held, &replaced).expect("restore parent");
        let (status, body) = fixture
            .server
            .request(
                "DELETE",
                &format!("{}?{query}", fixture.route(&format!("files/{id}"))),
                Some(&fixture.control),
                None,
            )
            .await;
        assert_eq!(status, 204, "{body}");
        assert!(
            !base.join(id).join("original.txt").exists(),
            "physical cleanup"
        );
        assert_eq!(
            std::fs::read(outside_dir.join("original.txt")).expect("outside untouched"),
            b"outsider"
        );
        fixture.server.stop().await;
    }
}

#[tokio::test]
async fn staged_preview_refuses_same_size_in_place_content_changes() {
    let fixture = fixture().await;
    let (status, body) = fixture.stage("changed.txt", b"original").await;
    assert_eq!(status, 200, "{body}");
    let staged: serde_json::Value = serde_json::from_str(&body).expect("stage result");
    let id = staged["data"]["receipt"]["attachmentId"]
        .as_str()
        .expect("id");
    let path = reference_files::reference_staging_base_dir(&fixture.worktree().await)
        .join(id)
        .join("changed.txt");
    std::fs::write(&path, b"modified").expect("same-size in-place write");
    let query = fixture.read_query(
        "codex",
        &fixture.daemon_epoch,
        &reference_files::reference_host_id(),
        &[],
    );
    let (status, body) = fixture
        .server
        .request(
            "GET",
            &format!("{}?{query}", fixture.route(&format!("files/{id}"))),
            Some(&fixture.control),
            None,
        )
        .await;
    assert_eq!(status, 404, "receipt digest mismatch: {body}");
    assert!(body.contains("NOT_FOUND"), "{body}");
    let (status, body) = fixture
        .server
        .request(
            "DELETE",
            &format!("{}?{query}", fixture.route(&format!("files/{id}"))),
            Some(&fixture.control),
            None,
        )
        .await;
    assert_eq!(status, 204, "{body}");
    assert!(!path.exists(), "physical cleanup");
    fixture.server.stop().await;
}

#[tokio::test(start_paused = true)]
async fn r23_preview_runtime_budget_survives_repeated_turns_and_expires_without_staging() {
    let runtime = crate::remote::server::ReferenceChatRuntime::default();
    let root = tempfile::tempdir().expect("root");
    let mut retained = Vec::new();
    for _ in 0..reference_files::REFERENCE_PREVIEW_HANDLE_LIMIT {
        let permit = runtime
            .reserve_preview()
            .expect("admit within aggregate budget");
        let payload = super::types::ReferenceFileStagePayload {
            name: "turn.txt".to_string(),
            media_type: crate::scoped_contracts::AttachmentMediaType::Text,
            size_bytes: 4,
            content_base64: "dHVybg==".to_string(),
        };
        let (receipt, file) = reference_files::stage_reference_file_with_preview_in(
            "test-host",
            root.path(),
            &payload,
        )
        .expect("stage accepted turn");
        retained.push((
            receipt,
            reference_files::ReferencePreviewLease::new(file, permit),
        ));
    }
    assert_eq!(
        runtime.reserve_preview().err(),
        Some(crate::scoped_contracts::ScopeErrorCode::ControlConflict)
    );
    let released = runtime.await_preview_capacity();
    tokio::pin!(released);
    assert!(matches!(
        futures_util::poll!(&mut released),
        std::task::Poll::Pending
    ));
    tokio::time::advance(std::time::Duration::from_millis(
        reference_files::reference_unreferenced_ttl_ms() - 1,
    ))
    .await;
    assert!(matches!(
        futures_util::poll!(&mut released),
        std::task::Poll::Pending
    ));
    assert_eq!(
        retained[0]
            .1
            .read(&retained[0].0.receipt)
            .expect("live lease before deadline"),
        b"turn"
    );
    tokio::time::advance(std::time::Duration::from_millis(1)).await;
    let released = tokio::time::timeout(std::time::Duration::from_secs(5), released)
        .await
        .expect("expiry releases every permit without another stage");
    for (receipt, lease) in retained {
        assert_eq!(
            lease.read(&receipt.receipt),
            Err(crate::scoped_contracts::ScopeErrorCode::NotFound)
        );
    }
    drop(released);
}

#[tokio::test(start_paused = true)]
async fn r23_dropped_preview_lease_releases_admission_before_deadline() {
    let runtime = crate::remote::server::ReferenceChatRuntime::default();
    let root = tempfile::tempdir().expect("root");
    let payload = super::types::ReferenceFileStagePayload {
        name: "drop.txt".to_string(),
        media_type: crate::scoped_contracts::AttachmentMediaType::Text,
        size_bytes: 4,
        content_base64: "dHVybg==".to_string(),
    };
    let (_, file) =
        reference_files::stage_reference_file_with_preview_in("test-host", root.path(), &payload)
            .expect("stage");
    let lease = reference_files::ReferencePreviewLease::new(
        file,
        runtime.reserve_preview().expect("permit"),
    );
    let released = runtime.await_preview_capacity();
    tokio::pin!(released);
    assert!(matches!(
        futures_util::poll!(&mut released),
        std::task::Poll::Pending
    ));
    drop(lease);
    assert!(matches!(
        futures_util::poll!(&mut released),
        std::task::Poll::Ready(_)
    ));
}

#[tokio::test(start_paused = true)]
async fn r23_repeated_accepted_route_turns_obey_aggregate_preview_budget() {
    let runtime = Box::leak(Box::new(
        crate::remote::server::ReferenceChatRuntime::default(),
    ));
    let root = tempfile::tempdir().expect("root");
    let session_id = uuid::Uuid::new_v4().to_string();
    let backend = Arc::new(ScreenStubBackend {
        session_id: session_id.clone(),
        cols: 100,
        rows: 30,
        screen: b"ready\r\n".to_vec(),
        writes: std::sync::Mutex::new(Vec::new()),
        written: None,
        on_screen: None,
        on_write: None,
        worktree: Some(root.path().to_path_buf()),
        screen_gate: None,
        screen_seen: None,
        fail_write: false,
        moved: Vec::new(),
    });
    let state = Arc::new(RemoteGatewayState::new_with_backend(
        backend as Arc<dyn crate::remote::backend::RemoteSessionBackend>,
        crate::worktree::registry::WorkspaceRegistry::new(),
    ));
    *state.agent_history_home.write() = Some(root.path().join("history"));
    let pin = state
        .auth_manager
        .issue_mirror_test_grant(DevicePermission::Control);
    let (control, device) = state
        .auth_manager
        .exchange_pairing_code(&pin, "budget")
        .expect("token");
    state
        .approve_device_grant(&device.id, Vec::new(), Vec::new())
        .expect("grant the fixture device");
    let server = ReferenceRouteServer::start(Arc::clone(&state)).await;
    let fixture = ReferenceRouteFixture {
        _root: root,
        server,
        state: Arc::clone(&state),
        control,
        view: String::new(),
        session_id: session_id.clone(),
        daemon_epoch: state
            .daemon_epoch
            .load(std::sync::atomic::Ordering::Acquire)
            .to_string(),
    };
    for turn in 0..=reference_files::REFERENCE_PREVIEW_HANDLE_LIMIT {
        let request = axum::http::Request::builder().method("POST").uri(fixture.route("files"))
            .header("authorization", format!("Bearer {}", fixture.control))
            .header("content-type", "application/json")
            .body(axum::body::Body::from(fixture.mutation(&uuid::Uuid::new_v4().to_string(),
                serde_json::json!({"name":"turn.txt", "mediaType":"text/plain", "sizeBytes":4, "contentBase64":"dHVybg=="}))))
            .expect("stage request");
        let response = crate::remote::server::reference_chat_stage_file_with_runtime(
            Arc::clone(&state),
            session_id.clone(),
            request,
            runtime,
        )
        .await;
        let status = response.status().as_u16();
        let bytes = axum::body::to_bytes(response.into_body(), 65536)
            .await
            .expect("body");
        let body: serde_json::Value = serde_json::from_slice(&bytes).expect("result");
        if turn == reference_files::REFERENCE_PREVIEW_HANDLE_LIMIT {
            assert_eq!(status, 409, "{body}");
            assert_eq!(body["error"]["code"], "CONTROL_CONFLICT");
            break;
        }
        assert_eq!(status, 200, "{body}");
        let mut submit: serde_json::Value = serde_json::from_str(&fixture.mutation(
            &uuid::Uuid::new_v4().to_string(),
            serde_json::json!({"text":body["data"]["mentionText"], "origin":"chat"}),
        ))
        .expect("submit");
        submit["registryId"] = serde_json::json!("claude");
        let request = axum::http::Request::builder()
            .method("POST")
            .uri(fixture.route("submit"))
            .header("authorization", format!("Bearer {}", fixture.control))
            .header("content-type", "application/json")
            .body(axum::body::Body::from(submit.to_string()))
            .expect("submit request");
        let response = crate::remote::server::reference_chat_submit_with_runtime(
            Arc::clone(&state),
            session_id.clone(),
            request,
            runtime,
        )
        .await;
        assert_eq!(response.status().as_u16(), 200, "accepted turn {turn}");
    }
    let released = runtime.await_preview_capacity();
    tokio::pin!(released);
    assert!(matches!(
        futures_util::poll!(&mut released),
        std::task::Poll::Pending
    ));
    tokio::time::advance(std::time::Duration::from_millis(
        reference_files::reference_unreferenced_ttl_ms(),
    ))
    .await;
    let _released = tokio::time::timeout(std::time::Duration::from_secs(5), released)
        .await
        .expect("independent expiry after accepted turns");
    fixture.server.stop().await;
}

// rs-files-routes-r22-1
#[tokio::test]
async fn deleting_a_staged_file_this_target_no_longer_holds_succeeds_and_touches_nothing_else() {
    let fixture = fixture().await;
    let (status, body) = fixture.stage("kept.txt", b"kept").await;
    assert_eq!(status, 200, "{body}");
    let staged: serde_json::Value = serde_json::from_str(&body).expect("a ScopeResult");
    let kept_id = staged["data"]["receipt"]["attachmentId"]
        .as_str()
        .expect("attachmentId")
        .to_string();
    let kept_dir =
        reference_files::reference_staging_base_dir(&fixture.worktree().await).join(&kept_id);
    let query = fixture.read_query(
        "codex",
        &fixture.daemon_epoch,
        &reference_files::reference_host_id(),
        &[],
    );
    // An id this target does not hold, as after the TTL prune dropped it: already gone.
    let gone = fixture.route(&format!("files/{}", uuid::Uuid::new_v4()));
    let (status, body) = fixture
        .server
        .request(
            "DELETE",
            &format!("{gone}?{query}"),
            Some(&fixture.control),
            None,
        )
        .await;
    assert_eq!(
        status, 204,
        "a file the host no longer holds is already removed: {body}"
    );
    assert!(kept_dir.is_dir(), "the delete touched no other staged file");
    fixture.server.stop().await;
}

/// Plaintext relay requests for every reference-chat route are refused with 426 E2E_REQUIRED.
#[tokio::test]
async fn the_relay_refuses_plaintext_reference_chat_routes() {
    let state = ferryx_relay::relay_server::RelayState::new(vec![]);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, ferryx_relay::relay_server::relay_router(state)).await;
    });
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let session = "11111111-1111-1111-1111-111111111111";
    for (method, suffix) in REFERENCE_CHAT_ROUTES {
        let response = client
            .request(
                reqwest::Method::from_bytes(method.as_bytes()).expect("method"),
                format!("http://{addr}/host/m1/api/v1/reference-chat/{session}/{suffix}"),
            )
            .send()
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            reqwest::StatusCode::UPGRADE_REQUIRED,
            "{method} {suffix} must be refused in plaintext"
        );
    }
    server.abort();
}

/// A backend whose one pane shows a fixed screen and records every write it is handed.
struct ScreenStubBackend {
    session_id: String,
    cols: u16,
    rows: u16,
    screen: Vec<u8>,
    writes: std::sync::Mutex<Vec<Vec<u8>>>,
    /// Every write, as it is handed over, for a test that waits on a specific one.
    written: Option<tokio::sync::mpsc::UnboundedSender<Vec<u8>>>,
    on_screen: Option<Box<dyn Fn() + Send + Sync>>,
    on_write: Option<Box<dyn Fn() + Send + Sync>>,
    worktree: Option<std::path::PathBuf>,
    screen_gate: Option<Arc<tokio::sync::Semaphore>>,
    screen_seen: Option<tokio::sync::mpsc::UnboundedSender<()>>,
    fail_write: bool,
    /// The screen once the menu highlight is `k + 1` rows down, as a live agent redraws it while
    /// arrow keys land; empty for a pane whose screen never changes.
    moved: Vec<Vec<u8>>,
}

impl crate::remote::backend::RemoteSessionBackend for ScreenStubBackend {
    fn list_sessions(&self) -> futures_util::future::BoxFuture<'_, Vec<String>> {
        Box::pin(async move { vec![self.session_id.clone()] })
    }
    fn describe_session<'a>(
        &'a self,
        session_id: &'a str,
    ) -> futures_util::future::BoxFuture<
        'a,
        Result<crate::remote::backend::RemoteSessionDetails, String>,
    > {
        Box::pin(async move {
            if session_id != self.session_id {
                return Err("unknown session".to_string());
            }
            Ok(crate::remote::backend::RemoteSessionDetails {
                session_id: self.session_id.clone(),
                workspace_id: None,
                worktree_label: None,
                worktree_path: self.worktree.clone(),
                running: true,
                cols: self.cols,
                rows: self.rows,
                hub_owned: false,
            })
        })
    }
    fn attach_with_sequence<'a>(
        &'a self,
        _session_id: &'a str,
        _after_sequence: Option<u64>,
    ) -> futures_util::future::BoxFuture<'a, Result<crate::terminal::SessionAttachment, String>>
    {
        Box::pin(async move {
            if let Some(seen) = &self.screen_seen {
                seen.send(()).expect("screen observer");
            }
            if let Some(gate) = &self.screen_gate {
                gate.acquire().await.expect("screen gate").forget();
            }
            if let Some(on_screen) = &self.on_screen {
                on_screen();
            }
            let (sender, receiver) = tokio::sync::broadcast::channel(1);
            // A live pane's output stream stays open while it is attached: a closed one would end
            // a terminal socket before it reads the input it was sent.
            std::mem::forget(sender);
            let writes = self.writes.lock().expect("writes");
            let screen =
                crate::test_support::screen_after_moves(&self.screen, &self.moved, &writes);
            Ok(crate::terminal::SessionAttachment {
                snapshot: crate::terminal::AttachmentSnapshot {
                    session_id: self.session_id.clone(),
                    history_start_sequence: Some(1),
                    history_end_sequence: Some(crate::test_support::pane_end_sequence(&writes)),
                    history: screen.clone(),
                    history_segments: vec![crate::terminal::HistorySegment {
                        cols: Some(self.cols),
                        rows: Some(self.rows),
                        bytes: screen,
                    }],
                    gap: None,
                    history_incomplete: false,
                },
                receiver,
            })
        })
    }
    fn write_input<'a>(
        &'a self,
        _session_id: &'a str,
        data: &'a [u8],
    ) -> futures_util::future::BoxFuture<'a, Result<(), String>> {
        self.writes.lock().expect("writes").push(data.to_vec());
        if let Some(on_write) = &self.on_write {
            on_write();
        }
        if let Some(written) = self.written.as_ref() {
            let _ = written.send(data.to_vec());
        }
        Box::pin(async move {
            if self.fail_write {
                Err("writer outcome is unknown".into())
            } else {
                Ok(())
            }
        })
    }
    fn resize<'a>(
        &'a self,
        _session_id: &'a str,
        _cols: u16,
        _rows: u16,
    ) -> futures_util::future::BoxFuture<'a, Result<(), String>> {
        Box::pin(async { Err("this stub never resizes".to_string()) })
    }
    fn signal<'a>(
        &'a self,
        _session_id: &'a str,
        _signal: crate::terminal::TerminalSignal,
    ) -> futures_util::future::BoxFuture<'a, Result<(), String>> {
        Box::pin(async { Err("this stub never signals".to_string()) })
    }
}

fn publish_reference_provider(state: &RemoteGatewayState, session_id: &str, provider: &str) {
    crate::daemon::session_service::daemon_sessions(
        state
            .machine_services
            .as_ref()
            .expect("machine services")
            .sessions
            .as_ref(),
    )
    .publish_agent_state_for_test(crate::daemon::agent_state::AgentState {
        session_id: session_id.into(),
        state: "working".into(),
        agent: Some("omo".into()),
        provider_session: Some(crate::daemon::protocol::AgentProviderSession {
            launcher: None,
            key: crate::daemon::protocol::AgentProviderSessionKey::SessionId,
            id: provider.into(),
            transcript_path: None,
        }),
        detail: None,
        origin: crate::daemon::protocol::AgentStateOrigin::Agent,
        outcome: None,
        kind: None,
    });
}

async fn reference_provider_rotation_case(rotation: &str, named: Option<&str>) {
    let root = tempfile::tempdir().expect("tempdir");
    let daemon = crate::daemon::server::DaemonServer::new_with_paths(
        Some(root.path().join("config")),
        Some(root.path().join("auth")),
    );
    let services = Arc::clone(
        daemon
            .remote_state()
            .machine_services
            .as_ref()
            .expect("services"),
    );
    let session_id = format!("reference-provider-{}", uuid::Uuid::new_v4());
    let rotate_services = Arc::clone(&services);
    let rotate_session = session_id.clone();
    let rotate = move || {
        crate::daemon::session_service::daemon_sessions(rotate_services.sessions.as_ref())
            .publish_agent_state_for_test(crate::daemon::agent_state::AgentState {
                session_id: rotate_session.clone(),
                state: "working".into(),
                agent: Some("omo".into()),
                provider_session: Some(crate::daemon::protocol::AgentProviderSession {
                    launcher: None,
                    key: crate::daemon::protocol::AgentProviderSessionKey::SessionId,
                    id: "provider-b".into(),
                    transcript_path: None,
                }),
                detail: None,
                origin: crate::daemon::protocol::AgentStateOrigin::Agent,
                outcome: None,
                kind: None,
            });
    };
    let hook: Box<dyn Fn() + Send + Sync> = Box::new(rotate);
    let (on_screen, on_write) = match rotation {
        "screen" => (Some(hook), None),
        "write" => (None, Some(hook)),
        "admission" => (None, None),
        other => panic!("unknown rotation {other}"),
    };
    let backend = Arc::new(ScreenStubBackend {
        session_id: session_id.clone(),
        cols: 80,
        rows: 24,
        screen: b"ready\r\n".to_vec(),
        writes: std::sync::Mutex::new(Vec::new()),
        written: None,
        on_screen,
        on_write,
        worktree: None,
        screen_gate: None,
        screen_seen: None,
        fail_write: false,
        moved: Vec::new(),
    });
    let mut gateway = RemoteGatewayState::new_with_backend(
        Arc::clone(&backend) as Arc<dyn crate::remote::backend::RemoteSessionBackend>,
        crate::worktree::registry::WorkspaceRegistry::new(),
    );
    gateway.machine_services = Some(services);
    *gateway.agent_history_home.write() = Some(root.path().join("history"));
    let state = Arc::new(gateway);
    publish_reference_provider(&state, &session_id, "provider-a");
    let pin = state
        .auth_manager
        .issue_mirror_test_grant(DevicePermission::Control);
    let (control, device) = state
        .auth_manager
        .exchange_pairing_code(&pin, "provider-test")
        .expect("token");
    state
        .approve_device_grant(&device.id, Vec::new(), Vec::new())
        .expect("grant the fixture device");
    let server = ReferenceRouteServer::start(Arc::clone(&state)).await;
    let mut body: serde_json::Value =
        serde_json::from_str(&unhubbed_submit(&state, &session_id, "hello")).expect("submit");
    body["registryId"] = serde_json::json!("omo");
    if let Some(named) = named {
        body["providerSessionId"] = serde_json::json!(named);
    }
    if rotation == "admission" {
        publish_reference_provider(&state, &session_id, "provider-b");
    }
    let (status, response) = server
        .request(
            "POST",
            &format!("{REFERENCE_CHAT_ROUTE_PREFIX}/{session_id}/submit"),
            Some(&control),
            Some(&body.to_string()),
        )
        .await;
    let response: serde_json::Value = serde_json::from_str(&response).expect("result");
    let writes = backend.writes.lock().expect("writes").clone();
    if named.is_none() || named == Some("provider-b") && rotation == "admission" {
        assert_eq!(status, 200, "{response}");
        assert_eq!(writes, vec![b"hello".to_vec(), b"\r".to_vec()]);
    } else if rotation == "write" {
        assert_eq!(
            response["error"]["code"], "OPERATION_OUTCOME_UNKNOWN",
            "{response}"
        );
        assert_eq!(
            writes,
            vec![b"hello".to_vec()],
            "no Enter reaches the new conversation"
        );
    } else {
        assert_eq!(status, 410, "{response}");
        assert_eq!(response["error"]["code"], "TARGET_EXPIRED", "{response}");
        assert!(writes.is_empty(), "{writes:?}");
    }
    server.stop().await;
}

#[tokio::test]
async fn r23_provider_rotation_before_mutation_admission_types_nothing() {
    reference_provider_rotation_case("admission", Some("provider-a")).await;
}

#[tokio::test]
async fn r23_provider_rotation_during_prompt_probe_types_nothing() {
    reference_provider_rotation_case("screen", Some("provider-a")).await;
}

#[tokio::test]
async fn r23_provider_rotation_after_text_write_never_sends_enter() {
    reference_provider_rotation_case("write", Some("provider-a")).await;
}

#[tokio::test]
async fn r23_matching_provider_session_still_accepts_submit() {
    reference_provider_rotation_case("admission", Some("provider-b")).await;
}

#[tokio::test]
async fn r23_unnamed_provider_session_still_accepts_submit() {
    reference_provider_rotation_case("admission", None).await;
}

async fn reference_attachment_cleanup_case(outcome: &str, delete_first: bool) {
    let root = tempfile::tempdir().expect("root");
    let session_id = format!("reference-attachment-{}", uuid::Uuid::new_v4());
    let (seen_tx, mut seen) = tokio::sync::mpsc::unbounded_channel();
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let screen = if outcome == "refused" {
        include_str!("../../../../crates/ferryx-remote-chat/src/fixtures/claude/prompt/approval-command.screen")
            .as_bytes()
            .to_vec()
    } else {
        b"ready\r\n".to_vec()
    };
    let backend = Arc::new(ScreenStubBackend {
        session_id: session_id.clone(),
        cols: 100,
        rows: 30,
        screen,
        writes: std::sync::Mutex::new(Vec::new()),
        written: None,
        on_screen: None,
        on_write: None,
        worktree: Some(root.path().to_path_buf()),
        screen_gate: Some(Arc::clone(&gate)),
        screen_seen: Some(seen_tx),
        fail_write: outcome == "unknown",
        moved: Vec::new(),
    });
    let state = Arc::new(RemoteGatewayState::new_with_backend(
        Arc::clone(&backend) as Arc<dyn crate::remote::backend::RemoteSessionBackend>,
        crate::worktree::registry::WorkspaceRegistry::new(),
    ));
    *state.agent_history_home.write() = Some(root.path().join("history"));
    let pin = state
        .auth_manager
        .issue_mirror_test_grant(DevicePermission::Control);
    let (control, device) = state
        .auth_manager
        .exchange_pairing_code(&pin, "attachment-test")
        .expect("token");
    state
        .approve_device_grant(&device.id, Vec::new(), Vec::new())
        .expect("grant the fixture device");
    let server = ReferenceRouteServer::start(Arc::clone(&state)).await;
    let fixture = ReferenceRouteFixture {
        _root: root,
        server,
        state: Arc::clone(&state),
        control,
        view: String::new(),
        session_id: session_id.clone(),
        daemon_epoch: state
            .daemon_epoch
            .load(std::sync::atomic::Ordering::Acquire)
            .to_string(),
    };
    let (status, response) = fixture.stage("notes.txt", b"notes").await;
    assert_eq!(status, 200, "{response}");
    let staged: serde_json::Value = serde_json::from_str(&response).expect("stage");
    let id = staged["data"]["receipt"]["attachmentId"]
        .as_str()
        .expect("id");
    let mention = staged["data"]["mentionText"].as_str().expect("mention");
    let path = fixture
        ._root
        .path()
        .join(mention.trim().trim_start_matches('@'));
    let query = fixture.read_query(
        "claude",
        &fixture.daemon_epoch,
        &reference_files::reference_host_id(),
        &[],
    );
    let file_route = format!("{}?{query}", fixture.route(&format!("files/{id}")));
    if delete_first {
        assert_eq!(
            fixture
                .server
                .request("DELETE", &file_route, Some(&fixture.control), None)
                .await
                .0,
            204
        );
    }
    let mut body: serde_json::Value = serde_json::from_str(&fixture.mutation(
        &uuid::Uuid::new_v4().to_string(),
        serde_json::json!({"text": mention, "origin": "chat"}),
    ))
    .expect("submit");
    body["registryId"] = serde_json::json!("claude");
    let request = axum::http::Request::builder()
        .method("POST")
        .uri(fixture.route("submit"))
        .header("authorization", format!("Bearer {}", fixture.control))
        .header("content-type", "application/json")
        .body(axum::body::Body::from(body.to_string()))
        .expect("request");
    let mut tasks = tokio::task::JoinSet::new();
    let request_state = Arc::clone(&state);
    tasks.spawn(async move {
        crate::remote::server::reference_chat_submit(
            axum::extract::State(request_state),
            axum::extract::Path(session_id),
            request,
        )
        .await
    });
    if !delete_first {
        tokio::time::timeout(std::time::Duration::from_secs(5), seen.recv())
            .await
            .expect("submit reached screen read")
            .expect("screen event");
        let (status, response) = fixture
            .server
            .request("DELETE", &file_route, Some(&fixture.control), None)
            .await;
        assert_eq!(status, 409, "in-flight deletion: {response}");
        assert!(path.is_file());
        gate.add_permits(1);
    } else {
        gate.add_permits(1);
    }
    let response = tokio::time::timeout(std::time::Duration::from_secs(5), tasks.join_next())
        .await
        .expect("submit bounded")
        .expect("task")
        .expect("joined");
    let status = response.status().as_u16();
    if delete_first {
        assert_eq!(status, 404);
        assert!(backend.writes.lock().expect("writes").is_empty());
    } else {
        match outcome {
            "accepted" => assert_eq!(status, 200),
            "refused" => assert_eq!(status, 409),
            "unknown" => {
                assert_ne!(status, 200);
                let bytes = axum::body::to_bytes(response.into_body(), 65536)
                    .await
                    .expect("body");
                let body: serde_json::Value = serde_json::from_slice(&bytes).expect("result");
                assert_eq!(body["error"]["code"], "OPERATION_OUTCOME_UNKNOWN");
                assert_eq!(backend.writes.lock().expect("writes").len(), 1);
            }
            _ => panic!("outcome"),
        }
        let (status, response) = fixture
            .server
            .request("DELETE", &file_route, Some(&fixture.control), None)
            .await;
        if outcome == "refused" {
            assert_eq!(
                status, 204,
                "definitely unsent files are releasable: {response}"
            );
            assert!(!path.exists());
        } else {
            assert_eq!(
                status, 409,
                "submitted files survive stale cleanup: {response}"
            );
            assert!(path.is_file());
        }
    }
    fixture.server.stop().await;
}

#[tokio::test]
async fn r23_attachment_cleanup_cannot_delete_inflight_or_accepted_files() {
    reference_attachment_cleanup_case("accepted", false).await;
}

#[tokio::test]
async fn r23_attachment_cleanup_cannot_delete_uncertain_files() {
    reference_attachment_cleanup_case("unknown", false).await;
}

#[tokio::test]
async fn r23_attachment_cleanup_releases_definitely_unsent_files() {
    reference_attachment_cleanup_case("refused", false).await;
}

#[tokio::test]
async fn r23_attachment_deleted_before_submit_refuses_without_writing() {
    reference_attachment_cleanup_case("accepted", true).await;
}

/// A screen too large to answer from must not read as "no prompt": a chat message is not typed
/// into the Claude menu at its bottom.
#[tokio::test]
async fn a_chat_submit_is_refused_when_the_screen_cannot_be_read_whole() {
    let session_id = "reference-route-truncated".to_string();
    let (cols, rows) = (300u16, 70u16);
    let mut screen = Vec::new();
    for _ in 0..56 {
        screen.extend_from_slice("x".repeat(usize::from(cols) - 1).as_bytes());
        screen.extend_from_slice(b"\r\n");
    }
    let menu = include_str!(
        "../../../../crates/ferryx-remote-chat/src/fixtures/claude/prompt/approval-command.screen"
    );
    screen.extend_from_slice(menu.trim_end().replace('\n', "\r\n").as_bytes());
    let backend = Arc::new(ScreenStubBackend {
        session_id: session_id.clone(),
        cols,
        rows,
        screen,
        writes: std::sync::Mutex::new(Vec::new()),
        written: None,
        on_screen: None,
        on_write: None,
        worktree: None,
        screen_gate: None,
        screen_seen: None,
        fail_write: false,
        moved: Vec::new(),
    });
    let state = Arc::new(RemoteGatewayState::new_with_backend(
        Arc::clone(&backend) as Arc<dyn crate::remote::backend::RemoteSessionBackend>,
        crate::worktree::registry::WorkspaceRegistry::new(),
    ));
    let pin = state
        .auth_manager
        .issue_mirror_test_grant(DevicePermission::Control);
    let (control, device) = state
        .auth_manager
        .exchange_pairing_code(&pin, "reference-route-truncated")
        .expect("control token");
    state
        .approve_device_grant(&device.id, Vec::new(), Vec::new())
        .expect("grant the fixture device");
    let server = ReferenceRouteServer::start(Arc::clone(&state)).await;
    let epoch = state
        .daemon_epoch
        .load(std::sync::atomic::Ordering::Acquire)
        .to_string();
    let body = serde_json::json!({
        "requestId": uuid::Uuid::new_v4().to_string(),
        "target": {
            "hostId": reference_files::reference_host_id(),
            "ownerId": state.reference_owner_id,
            "epoch": epoch,
            "backendSessionId": session_id,
        },
        "registryId": "claude",
        "params": { "text": "1", "origin": "chat" },
    });
    let (status, response) = server
        .request(
            "POST",
            &format!("{REFERENCE_CHAT_ROUTE_PREFIX}/{session_id}/submit"),
            Some(&control),
            Some(&body.to_string()),
        )
        .await;

    assert_eq!(status, 409, "{response}");
    assert!(response.contains("CONTROL_CONFLICT"), "{response}");
    assert!(
        backend.writes.lock().expect("writes").is_empty(),
        "chat text was typed into a menu the gateway could not rule out"
    );
    server.stop().await;
}

/// A chat submit that names no registry id (the mobile client omits it when the pane's agent is
/// unknown) has no prompt detector to run, so it is still delivered.
#[tokio::test]
async fn a_chat_submit_without_a_registry_id_is_still_delivered() {
    let session_id = "reference-route-no-registry".to_string();
    let backend = Arc::new(ScreenStubBackend {
        session_id: session_id.clone(),
        cols: 80,
        rows: 24,
        screen: b"$ ".to_vec(),
        writes: std::sync::Mutex::new(Vec::new()),
        written: None,
        on_screen: None,
        on_write: None,
        worktree: None,
        screen_gate: None,
        screen_seen: None,
        fail_write: false,
        moved: Vec::new(),
    });
    let state = Arc::new(RemoteGatewayState::new_with_backend(
        Arc::clone(&backend) as Arc<dyn crate::remote::backend::RemoteSessionBackend>,
        crate::worktree::registry::WorkspaceRegistry::new(),
    ));
    let pin = state
        .auth_manager
        .issue_mirror_test_grant(DevicePermission::Control);
    let (control, device) = state
        .auth_manager
        .exchange_pairing_code(&pin, "reference-route-no-registry")
        .expect("control token");
    state
        .approve_device_grant(&device.id, Vec::new(), Vec::new())
        .expect("grant the fixture device");
    let server = ReferenceRouteServer::start(Arc::clone(&state)).await;
    let epoch = state
        .daemon_epoch
        .load(std::sync::atomic::Ordering::Acquire)
        .to_string();
    let body = serde_json::json!({
        "requestId": uuid::Uuid::new_v4().to_string(),
        "target": {
            "hostId": reference_files::reference_host_id(),
            "ownerId": state.reference_owner_id,
            "epoch": epoch,
            "backendSessionId": session_id,
        },
        "params": { "text": "hello", "origin": "chat" },
    });
    let (status, response) = server
        .request(
            "POST",
            &format!("{REFERENCE_CHAT_ROUTE_PREFIX}/{session_id}/submit"),
            Some(&control),
            Some(&body.to_string()),
        )
        .await;

    assert_eq!(status, 200, "{response}");
    assert!(response.contains("\"stage\":\"accepted\""), "{response}");
    let writes = backend.writes.lock().expect("writes").clone();
    assert_eq!(
        writes.first().map(Vec::as_slice),
        Some(b"hello".as_slice()),
        "{writes:?}"
    );
    assert_eq!(
        writes.last().map(Vec::as_slice),
        Some(b"\r".as_slice()),
        "{writes:?}"
    );
    server.stop().await;
}

/// A gateway whose one pane this host's output hub does not hold, as a session still served by a
/// legacy daemon after a handover is: the hub cannot say whether that pane has bracketed paste
/// on, and a control device on it.
fn unhubbed_pane(
    session_id: &str,
    written: Option<tokio::sync::mpsc::UnboundedSender<Vec<u8>>>,
) -> (Arc<ScreenStubBackend>, Arc<RemoteGatewayState>, String) {
    let backend = Arc::new(ScreenStubBackend {
        session_id: session_id.to_string(),
        cols: 80,
        rows: 24,
        screen: b"$ ".to_vec(),
        writes: std::sync::Mutex::new(Vec::new()),
        written,
        on_screen: None,
        on_write: None,
        worktree: None,
        screen_gate: None,
        screen_seen: None,
        fail_write: false,
        moved: Vec::new(),
    });
    let state = Arc::new(RemoteGatewayState::new_with_backend(
        Arc::clone(&backend) as Arc<dyn crate::remote::backend::RemoteSessionBackend>,
        crate::worktree::registry::WorkspaceRegistry::new(),
    ));
    let pin = state
        .auth_manager
        .issue_mirror_test_grant(DevicePermission::Control);
    let (control, device) = state
        .auth_manager
        .exchange_pairing_code(&pin, session_id)
        .expect("control token");
    state
        .approve_device_grant(&device.id, Vec::new(), Vec::new())
        .expect("grant fixture device");
    (backend, state, control)
}

/// The submit envelope for an unhubbed pane, naming no registry id so no screen probe runs.
fn unhubbed_submit(state: &RemoteGatewayState, session_id: &str, text: &str) -> String {
    let epoch = state
        .daemon_epoch
        .load(std::sync::atomic::Ordering::Acquire)
        .to_string();
    serde_json::json!({
        "requestId": uuid::Uuid::new_v4().to_string(),
        "target": {
            "hostId": reference_files::reference_host_id(),
            "ownerId": state.reference_owner_id,
            "epoch": epoch,
            "backendSessionId": session_id,
        },
        "params": { "text": text, "origin": "chat" },
    })
    .to_string()
}

/// rs-input-screen-r3-1: a pane whose bracketed-paste mode this host cannot read (a legacy-peer
/// session after a handover) must not have a multi-line message typed unbracketed, where its
/// inner CR would submit the first line as a turn of its own.
#[tokio::test]
async fn a_multi_line_submit_to_a_pane_whose_paste_mode_is_unknown_types_nothing() {
    let session_id = "reference-route-legacy-peer";
    let (backend, state, control) = unhubbed_pane(session_id, None);
    let server = ReferenceRouteServer::start(Arc::clone(&state)).await;
    let (status, response) = server
        .request(
            "POST",
            &format!("{REFERENCE_CHAT_ROUTE_PREFIX}/{session_id}/submit"),
            Some(&control),
            Some(&unhubbed_submit(&state, session_id, "fix A\nthen B")),
        )
        .await;
    let writes = backend.writes.lock().expect("writes").clone();
    assert!(
        writes.is_empty(),
        "a multi-line message was typed into a pane whose paste mode is unknown: {writes:?}"
    );
    assert_eq!(status, 422, "{response}");
    assert!(response.contains("UNSUPPORTED"), "{response}");
    server.stop().await;
}

struct R25RouteClock(std::sync::atomic::AtomicU64);

fn r25_history_identity(
    state: &RemoteGatewayState,
    session: &str,
) -> super::history::ReferenceHistoryIdentity {
    let body: serde_json::Value =
        serde_json::from_str(&unhubbed_submit(state, session, "hello")).expect("envelope");
    super::history::ReferenceHistoryIdentity::new(
        super::types::ReferenceTargetRef::without_provider_session(
            serde_json::from_value(body["target"].clone()).expect("target"),
        ),
        "omo",
    )
}

#[tokio::test(flavor = "current_thread")]
async fn r25_history_resolver_yields_worker_and_preserves_typed_refusal() {
    let root = tempfile::tempdir().expect("isolated root");
    let (_, state, _) = unhubbed_pane("r25-scheduling", None);
    let identity = r25_history_identity(&state, "r25-scheduling");
    let (entered_tx, entered) = tokio::sync::oneshot::channel();
    let gate = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
    let (finished_tx, finished) = std::sync::mpsc::channel();
    let watchdog_gate = Arc::clone(&gate);
    let watchdog = std::thread::spawn(move || {
        let timed_out = finished
            .recv_timeout(std::time::Duration::from_secs(5))
            .is_err();
        let (lock, ready) = &*watchdog_gate;
        *lock.lock().expect("watchdog gate") = true;
        ready.notify_all();
        timed_out
    });
    let worker_gate = Arc::clone(&gate);
    let controller = tokio::spawn(async move {
        let observed = entered.await;
        let (lock, ready) = &*gate;
        *lock.lock().expect("controller gate") = true;
        ready.notify_all();
        observed
    });
    let refusal = crate::remote::server::reference_chat_resolve_history(
        root.path().to_path_buf(),
        identity,
        Vec::new(),
        move |_, _, _| {
            entered_tx.send(()).expect("entry subscriber");
            let (lock, ready) = &*worker_gate;
            let mut released = lock.lock().expect("resolver gate");
            while !*released {
                released = ready.wait(released).expect("resolver release");
            }
            Err(crate::scoped_contracts::ScopeError {
                code: crate::scoped_contracts::ScopeErrorCode::ControlConflict,
                message: "r25-refusal".into(),
                retryable: true,
                details: serde_json::json!({"marker": 25}),
            })
        },
    )
    .await
    .expect_err("typed refusal");
    let controller_result = controller.await;
    let signal_result = finished_tx.send(());
    let timed_out = watchdog.join().expect("watchdog joined");
    assert!(
        !timed_out,
        "resolver occupied the current-thread async worker"
    );
    controller_result.expect("controller").expect("entry");
    signal_result.expect("watchdog completion");
    assert_eq!(
        refusal.code,
        crate::scoped_contracts::ScopeErrorCode::ControlConflict
    );
    assert_eq!(refusal.message, "r25-refusal");
    assert!(refusal.retryable);
    assert_eq!(refusal.details, serde_json::json!({"marker":25}));
}

#[tokio::test]
async fn r25_history_route_refusal_and_prompt_none_keep_structured_contract() {
    let root = tempfile::tempdir().expect("isolated history");
    let session = "r25-refusal";
    let (_, state, control) = unhubbed_pane(session, None);
    *state.agent_history_home.write() = Some(root.path().to_path_buf());
    let identity = r25_history_identity(&state, session);
    let query = serde_json::from_value(serde_json::json!({
        "hostId": identity.target.target.host_id,
        "ownerId": identity.target.target.owner_id,
        "epoch": identity.target.target.epoch.0.to_string(),
        "backendSessionId": session, "registryId": "omo",
    }))
    .expect("query");
    let mut headers = axum::http::HeaderMap::new();
    headers.insert(
        "authorization",
        format!("Bearer {control}").parse().expect("bearer"),
    );
    let refuse = |_: &std::path::Path,
                  _: &super::history::ReferenceHistoryIdentity,
                  _: &[super::history::ReferenceHistorySibling]| {
        Err(crate::scoped_contracts::ScopeError {
            code: crate::scoped_contracts::ScopeErrorCode::ControlConflict,
            message: "r25-refusal".into(),
            retryable: true,
            details: serde_json::json!({"marker":25}),
        })
    };
    let response = crate::remote::server::reference_chat_history_with_resolver(
        Arc::clone(&state),
        session.into(),
        Ok(axum::extract::Query(query)),
        headers,
        refuse,
    )
    .await;
    assert_eq!(response.status(), axum::http::StatusCode::CONFLICT);
    let bytes = axum::body::to_bytes(response.into_body(), 65_536)
        .await
        .expect("body");
    let envelope: serde_json::Value = serde_json::from_slice(&bytes).expect("refusal");
    let body = &envelope["error"];
    assert_eq!(body["code"], "CONTROL_CONFLICT", "{body}");
    assert_eq!(body["message"], "r25-refusal", "{body}");
    assert_eq!(body["retryable"], true, "{body}");
    assert_eq!(body["details"], serde_json::json!({"marker":25}), "{body}");
    assert!(
        crate::remote::server::reference_chat_session_jsonl_with_resolver(
            &state, &identity, refuse,
        )
        .await
        .is_none()
    );
}

impl super::input::ReferenceInputClock for R25RouteClock {
    fn now_ms(&self) -> u64 {
        self.0.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn sleep_ms(&self, _ms: u64) -> futures_util::future::BoxFuture<'static, ()> {
        Box::pin(async {})
    }
}

#[tokio::test]
async fn r25_history_and_prompt_preserve_real_resolver_selection_matrix() {
    for case in ["exact", "cwd", "ambiguous", "sibling", "missing", "remote"] {
        let root = tempfile::tempdir().expect("isolated home");
        let cwd = root.path().join("worktree");
        let session = format!("r25-history-{case}");
        let backend = Arc::new(ScreenStubBackend {
            session_id: session.clone(),
            cols: 80,
            rows: 24,
            screen: b"ready\r\n".to_vec(),
            writes: std::sync::Mutex::new(Vec::new()),
            written: None,
            on_screen: None,
            on_write: None,
            worktree: Some(cwd.clone()),
            screen_gate: None,
            screen_seen: None,
            fail_write: false,
            moved: Vec::new(),
        });
        let mut gateway = RemoteGatewayState::new_with_backend(
            backend as Arc<dyn crate::remote::backend::RemoteSessionBackend>,
            crate::worktree::registry::WorkspaceRegistry::new(),
        );
        let daemon = crate::daemon::server::DaemonServer::new_with_paths(
            Some(root.path().join("config")),
            Some(root.path().join("auth")),
        );
        if case == "remote" {
            let services = Arc::clone(
                daemon
                    .remote_state()
                    .machine_services
                    .as_ref()
                    .expect("services"),
            );
            let store = services.sessions.remote_sessions_store_path();
            std::fs::create_dir_all(store.parent().expect("store parent"))
                .expect("store directory");
            std::fs::write(
                store,
                serde_json::json!({"remoteSessions":[{"descriptor":{
                    "backendSessionId":session,
                    "config":{"host":{"hostname":"test.invalid"},
                        "environment":{"home":"/isolated", "platform":"posix"},
                        "projectPath":"/isolated/worktree"}
                }}]})
                .to_string(),
            )
            .expect("isolated remote store");
            gateway.machine_services = Some(services);
        }
        let state = Arc::new(gateway);
        *state.agent_history_home.write() = Some(root.path().to_path_buf());
        let mut identity = r25_history_identity(&state, &session).with_cwd(cwd.to_string_lossy());
        if case == "exact" {
            identity.target.provider_session_id = Some("native-r25".into());
        }
        let folder =
            root.path()
                .join(".omo/agent/sessions")
                .join(super::history_omo::omo_session_folder(
                    &cwd.to_string_lossy(),
                ));
        std::fs::create_dir_all(&folder).expect("transcript folder");
        let jsonl = format!(
            "{}\n{}\n",
            serde_json::json!({"type":"session","id":"native-r25","cwd":cwd.to_string_lossy()}),
            serde_json::json!({"type":"message","id":"turn-r25","message":{
                "role":"user","content":[{"type":"text","text":"hello"}]}})
        );
        if case != "missing" {
            std::fs::write(folder.join("native-r25.jsonl"), &jsonl).expect("transcript");
        }
        if case == "ambiguous" {
            std::fs::write(folder.join("other.jsonl"), &jsonl).expect("ambiguous transcript");
        }
        let pin = state
            .auth_manager
            .issue_mirror_test_grant(DevicePermission::Control);
        let (control, device) = state
            .auth_manager
            .exchange_pairing_code(&pin, case)
            .expect("token");
        state
            .approve_device_grant(&device.id, Vec::new(), Vec::new())
            .expect("grant the fixture device");
        let query = serde_json::from_value(serde_json::json!({
            "hostId":identity.target.target.host_id, "ownerId":identity.target.target.owner_id,
            "epoch":identity.target.target.epoch.0.to_string(), "backendSessionId":session,
            "providerSessionId":identity.target.provider_session_id, "registryId":"omo",
        }))
        .expect("query");
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            "authorization",
            format!("Bearer {control}").parse().expect("bearer"),
        );
        let resolve =
            move |home: &std::path::Path,
                  identity: &super::history::ReferenceHistoryIdentity,
                  siblings: &[super::history::ReferenceHistorySibling]| {
                assert_ne!(case, "remote", "remote session must never resolve locally");
                let mut siblings = siblings.to_vec();
                if case == "sibling" {
                    siblings.push(super::history::ReferenceHistorySibling::new(
                        "other-pane",
                        identity.cwd.clone(),
                    ));
                }
                super::history::resolve_reference_history_stream(home, identity, &siblings)
            };
        let response = crate::remote::server::reference_chat_history_with_resolver(
            Arc::clone(&state),
            session.clone(),
            Ok(axum::extract::Query(query)),
            headers,
            resolve,
        )
        .await;
        let status = response.status().as_u16();
        let bytes = axum::body::to_bytes(response.into_body(), 65_536)
            .await
            .expect("body");
        let body: serde_json::Value = serde_json::from_slice(&bytes).expect("page or refusal");
        let prompt = crate::remote::server::reference_chat_session_jsonl_with_resolver(
            &state, &identity, resolve,
        )
        .await;
        match case {
            "exact" | "cwd" => {
                assert_eq!(status, 200, "{case}: {body}");
                assert_eq!(body["availability"], "native", "{body}");
                assert_eq!(prompt.as_deref(), Some(jsonl.as_str()));
            }
            "ambiguous" | "sibling" => {
                assert_eq!(status, 409, "{case}: {body}");
                assert_eq!(body["error"]["code"], "CONTROL_CONFLICT");
                assert!(prompt.is_none());
            }
            "missing" => {
                assert_eq!(status, 404, "{body}");
                assert_eq!(body["error"]["code"], "NOT_FOUND");
                assert!(prompt.is_none());
            }
            "remote" => {
                // A paired-host session is read on that host, never locally. When the host
                // cannot be reached, the page falls back to this pane's own output and says why.
                assert_eq!(status, 200, "{body}");
                assert_eq!(body["availability"], "scrollback", "{body}");
                assert!(
                    body["unavailableReason"]
                        .as_str()
                        .is_some_and(|reason| !reason.is_empty()),
                    "{body}"
                );
                assert!(prompt.is_none());
            }
            _ => unreachable!("fixed matrix"),
        }
    }
}

#[tokio::test]
async fn r25_submit_http_admission_spends_arrival_budget() {
    for elapsed in [44_999, 45_000, 45_001] {
        let session_id = format!("r25-arrival-{elapsed}");
        let (backend, state, control) = unhubbed_pane(&session_id, None);
        let root = tempfile::tempdir().expect("isolated history");
        *state.agent_history_home.write() = Some(root.path().to_path_buf());
        let (entered_tx, mut entered) = tokio::sync::mpsc::unbounded_channel();
        let mut isolated_runtime = crate::remote::server::ReferenceChatRuntime::default();
        isolated_runtime.submit_staging_entered = Some(entered_tx);
        let runtime: &'static _ = Box::leak(Box::new(isolated_runtime));
        let staging = runtime.hold_staging_sweep().await;
        let clock = Arc::new(R25RouteClock(std::sync::atomic::AtomicU64::new(7_000)));
        let payload = unhubbed_submit(&state, &session_id, "hello");
        let request = axum::http::Request::builder()
            .method("POST")
            .header("authorization", format!("Bearer {control}"))
            .header("content-type", "application/json")
            .body(axum::body::Body::from(payload))
            .expect("request");
        let request_clock = Arc::clone(&clock);
        let mut handler = tokio::spawn(async move {
            crate::remote::server::reference_chat_submit_with_clock(
                state,
                session_id,
                request,
                runtime,
                request_clock,
            )
            .await
        });
        let admission =
            tokio::time::timeout(std::time::Duration::from_secs(5), entered.recv()).await;
        clock
            .0
            .store(7_000 + elapsed, std::sync::atomic::Ordering::SeqCst);
        drop(staging);
        let completed = tokio::time::timeout(std::time::Duration::from_secs(5), &mut handler).await;
        if completed.is_err() {
            handler.abort();
            assert!(handler.await.expect_err("aborted handler").is_cancelled());
        }
        assert!(
            admission.is_ok_and(|entry| entry.is_some()),
            "handler reached staging read"
        );
        let response = completed.expect("bounded handler").expect("handler");
        let bytes = axum::body::to_bytes(response.into_body(), 65_536)
            .await
            .expect("body");
        let result: serde_json::Value = serde_json::from_slice(&bytes).expect("result");
        let writes = backend.writes.lock().expect("writes").clone();
        if elapsed > 45_000 {
            assert_eq!(result["error"]["code"], "TIMEOUT", "{result}");
            assert_eq!(result["error"]["retryable"], true, "{result}");
            assert!(writes.is_empty(), "NotTyped: {writes:?}");
        } else {
            assert_eq!(result["data"]["receipt"]["stage"], "accepted", "{result}");
            assert_eq!(writes, vec![b"hello".to_vec(), b"\r".to_vec()]);
        }
    }
}

/// A phone chat message marks the pane's input ledger at each write, never before its
/// transaction types: a mark issued earlier would sit at or below the cursor of a supervisor
/// delivery taken while the message waits, and its turn would then pass for the delivery's.
#[tokio::test]
async fn a_phone_chat_message_marks_the_pane_only_as_its_bytes_are_written() {
    let session_id = "reference-route-input-marks";
    let (backend, state, control) = unhubbed_pane(session_id, None);
    let (entered_tx, mut entered) = tokio::sync::mpsc::unbounded_channel();
    let mut isolated_runtime = crate::remote::server::ReferenceChatRuntime::default();
    isolated_runtime.submit_staging_entered = Some(entered_tx);
    let runtime: &'static _ = Box::leak(Box::new(isolated_runtime));
    // The transaction parks at the staging read, after admission and before any byte.
    let staging = runtime.hold_staging_sweep().await;
    let bus = Arc::clone(&state.agent_events);
    let before = bus.input_cursor();
    let request = axum::http::Request::builder()
        .method("POST")
        .header("authorization", format!("Bearer {control}"))
        .header("content-type", "application/json")
        .body(axum::body::Body::from(unhubbed_submit(
            &state, session_id, "hello",
        )))
        .expect("request");
    let clock = Arc::new(R25RouteClock(std::sync::atomic::AtomicU64::new(7_000)));
    let handler_state = Arc::clone(&state);
    let mut handler = tokio::spawn(async move {
        crate::remote::server::reference_chat_submit_with_clock(
            handler_state,
            session_id.to_string(),
            request,
            runtime,
            clock,
        )
        .await
    });
    let admitted = tokio::time::timeout(std::time::Duration::from_secs(5), entered.recv()).await;
    assert!(
        admitted.is_ok_and(|entry| entry.is_some()),
        "the handler reached its transaction"
    );
    assert_eq!(
        bus.input_cursor(),
        before,
        "no mark before a byte is written"
    );
    assert!(backend.writes.lock().expect("writes").is_empty());

    drop(staging);
    let completed = tokio::time::timeout(std::time::Duration::from_secs(5), &mut handler).await;
    if completed.is_err() {
        handler.abort();
    }
    let response = completed.expect("bounded handler").expect("handler");
    let bytes = axum::body::to_bytes(response.into_body(), 65_536)
        .await
        .expect("body");
    let result: serde_json::Value = serde_json::from_slice(&bytes).expect("result");
    assert_eq!(result["data"]["receipt"]["stage"], "accepted", "{result}");
    assert_eq!(
        backend.writes.lock().expect("writes").clone(),
        vec![b"hello".to_vec(), b"\r".to_vec()]
    );
    assert_eq!(
        bus.input_cursor(),
        before + 2,
        "one mark per write: the paste and its Enter"
    );
    assert!(
        bus.foreign_input_since(session_id, before, "a-supervisor-delivery"),
        "the message is foreign to any delivery whose cursor was taken while it waited"
    );
}

/// rs-input-screen-r3-2: a caller that goes away between the paste and its Enter must not leave
/// the paste unsent in the pane. The handler future is dropped exactly as hyper drops it on a
/// disconnect, right after the paste is written.
#[tokio::test]
async fn a_submit_whose_caller_leaves_after_the_paste_still_writes_its_enter() {
    let session_id = "reference-route-caller-left";
    let (written_tx, mut written) = tokio::sync::mpsc::unbounded_channel();
    let (_backend, state, control) = unhubbed_pane(session_id, Some(written_tx));
    let request = axum::http::Request::builder()
        .method("POST")
        .uri(format!("{REFERENCE_CHAT_ROUTE_PREFIX}/{session_id}/submit"))
        .header("authorization", format!("Bearer {control}"))
        .header("content-type", "application/json")
        .body(axum::body::Body::from(unhubbed_submit(
            &state,
            session_id,
            "deploy now",
        )))
        .expect("request");
    let handler = crate::remote::server::reference_chat_submit(
        axum::extract::State(Arc::clone(&state)),
        axum::extract::Path(session_id.to_string()),
        request,
    );
    let paste = tokio::select! {
        response = handler => panic!("the submit finished before its caller left: {:?}", response.status()),
        paste = written.recv() => paste.expect("the paste was written"),
    };
    // The handler future is gone here: the caller left during the gap before the Enter.
    assert_eq!(paste, b"deploy now".to_vec());
    let enter = tokio::time::timeout(std::time::Duration::from_secs(5), written.recv())
        .await
        .ok()
        .flatten();
    assert_eq!(
        enter.as_deref(),
        Some(b"\r".as_slice()),
        "the paste was left unsent in the pane after its caller left"
    );
}

/// rs-input-screen-r3-2: dropping an answer handler after navigation must not cancel its
/// remaining navigation keys or the Enter that confirms the answer.
#[tokio::test(start_paused = true)]
async fn an_answer_whose_caller_leaves_after_navigation_still_finishes_its_keys() {
    // Given: a fixed approval menu and a subscribed writer, with an isolated transcript root.
    let session_id = "reference-route-answer-caller-left";
    let home = tempfile::tempdir().expect("isolated transcript root");
    let (written_tx, mut written) = tokio::sync::mpsc::unbounded_channel();
    let menu = include_str!(
        "../../../../crates/ferryx-remote-chat/src/fixtures/claude/prompt/approval-command.screen"
    );
    let screen = menu.trim_end().replace('\n', "\r\n").into_bytes();
    // The approval redraws its highlight as each Down lands, as Claude does.
    let moved = crate::test_support::highlight_moved_down(
        menu,
        '\u{276f}',
        &[
            "1. Yes",
            "2. Yes, and always",
            "3. Yes, and switch",
            "4. No",
        ],
    )
    .iter()
    .map(|frame| frame.trim_end().replace('\n', "\r\n").into_bytes())
    .collect();
    let backend = Arc::new(ScreenStubBackend {
        session_id: session_id.to_string(),
        cols: 160,
        rows: 30,
        screen: screen.clone(),
        writes: std::sync::Mutex::new(Vec::new()),
        written: Some(written_tx),
        on_screen: None,
        on_write: None,
        worktree: None,
        screen_gate: None,
        screen_seen: None,
        fail_write: false,
        moved,
    });
    let state = Arc::new(RemoteGatewayState::new_with_backend(
        Arc::clone(&backend) as Arc<dyn crate::remote::backend::RemoteSessionBackend>,
        crate::worktree::registry::WorkspaceRegistry::new(),
    ));
    *state.agent_history_home.write() = Some(home.path().to_path_buf());
    let pin = state
        .auth_manager
        .issue_mirror_test_grant(DevicePermission::Control);
    let (control, device) = state
        .auth_manager
        .exchange_pairing_code(&pin, session_id)
        .expect("control token");
    state
        .approve_device_grant(&device.id, Vec::new(), Vec::new())
        .expect("grant the fixture device");
    let mut mirror =
        crate::remote::mirror::RemoteTerminalMirror::new(160, 30).expect("fixture mirror");
    let snapshot = super::screen::snapshot_reference_screen(&mut mirror, Some(&[screen]))
        .expect("fixture snapshot");
    let prompt =
        super::prompts::detect_reference_prompt("claude", &snapshot.text).expect("approval card");
    let epoch = state
        .daemon_epoch
        .load(std::sync::atomic::Ordering::Acquire)
        .to_string();
    let body = serde_json::json!({
        "requestId": uuid::Uuid::new_v4().to_string(),
        "registryId": "claude",
        "target": {
            "hostId": reference_files::reference_host_id(),
            "ownerId": state.reference_owner_id,
            "epoch": epoch,
            "backendSessionId": session_id,
        },
        "params": {
            "promptId": prompt.id,
            "screenRevision": snapshot.revision,
            "answer": { "optionIndex": 3 },
        },
    });
    let request = axum::http::Request::builder()
        .method("POST")
        .uri(format!("{REFERENCE_CHAT_ROUTE_PREFIX}/{session_id}/answer"))
        .header("authorization", format!("Bearer {control}"))
        .header("content-type", "application/json")
        .body(axum::body::Body::from(body.to_string()))
        .expect("answer request");

    // When: the first down key is observed, drop the actual handler during its step gap.
    // Paused time keeps that gap from elapsing while the channel event is ready to be read.
    let handler = crate::remote::server::reference_chat_answer(
        axum::extract::State(Arc::clone(&state)),
        axum::extract::Path(session_id.to_string()),
        request,
    );
    let first = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        tokio::select! {
            biased;
            key = written.recv() => key.expect("first answer key"),
            response = handler => panic!("answer finished before cancellation: {:?}", response.status()),
        }
    })
    .await
    .expect("first answer key arrived");
    assert_eq!(first, b"\x1b[B");

    // Then: the detached transaction completes both remaining down keys and its Enter.
    let remaining = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        let mut keys = Vec::new();
        for _ in 0..3 {
            keys.push(written.recv().await.expect("remaining answer key"));
        }
        keys
    })
    .await
    .expect("the answer finishes after its caller leaves");
    assert_eq!(
        remaining,
        vec![b"\x1b[B".to_vec(), b"\x1b[B".to_vec(), b"\r".to_vec()]
    );
}

/// rs-input-screen-r15-1: raw keystrokes typed through the remote terminal socket must hold a chat
/// paste back for the typed-settle window, or the paste lands inside the program's own redraw of
/// those keys. The settle window is the behavior under test, so its lower bound is asserted:
/// without the guard the submit finishes after only the paste-to-Enter gap.
#[tokio::test]
async fn a_chat_submit_right_behind_raw_terminal_keystrokes_waits_for_them_to_settle() {
    use futures_util::SinkExt;
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;

    let session_id = "reference-route-typed-settle";
    let (written_tx, mut written) = tokio::sync::mpsc::unbounded_channel();
    let (backend, state, control) = unhubbed_pane(session_id, Some(written_tx));
    let server = ReferenceRouteServer::start(Arc::clone(&state)).await;
    let mut request = format!("ws://{}/api/v1/terminal/{session_id}", server.addr)
        .into_client_request()
        .expect("terminal socket request");
    request.headers_mut().insert(
        "authorization",
        format!("Bearer {control}")
            .parse()
            .expect("authorization header"),
    );
    let (mut socket, _) = tokio_tungstenite::connect_async(request)
        .await
        .expect("terminal socket upgrade");

    // A key typed and erased: raw keystrokes the submit must wait out, but no held draft, which
    // the human-draft gate would refuse outright (see `input::human_draft_*`).
    let typed_at = std::time::Instant::now();
    socket
        .send(tokio_tungstenite::tungstenite::Message::Binary(
            b"x\x7f".to_vec().into(),
        ))
        .await
        .expect("keystroke sent");
    let keystroke = tokio::time::timeout(std::time::Duration::from_secs(5), written.recv())
        .await
        .expect("the keystroke reached the pane")
        .expect("the keystroke was written");
    assert_eq!(keystroke, b"x\x7f".to_vec());

    let (status, response) = server
        .request(
            "POST",
            &format!("{REFERENCE_CHAT_ROUTE_PREFIX}/{session_id}/submit"),
            Some(&control),
            Some(&unhubbed_submit(&state, session_id, "hello")),
        )
        .await;
    let elapsed = typed_at.elapsed();

    assert_eq!(status, 200, "{response}");
    let writes = backend.writes.lock().expect("writes").clone();
    assert_eq!(
        writes,
        vec![b"x\x7f".to_vec(), b"hello".to_vec(), b"\r".to_vec()]
    );
    // The paste waits out the settle window measured from the keystroke, then the Enter gap.
    let floor = std::time::Duration::from_millis(
        super::input::REFERENCE_TYPED_SETTLE_MS + super::input::REFERENCE_SUBMIT_DELAY_MS - 20,
    );
    assert!(
        elapsed >= floor,
        "the paste did not wait for the raw keystroke to settle: {elapsed:?} < {floor:?}"
    );
    let _ = socket.close(None).await;
    server.stop().await;
}

/// A backend whose one pane is served by a real output hub, so a replay gap behaves as it does on
/// an SSH-remote pane whose read reconnected.
struct HubStubBackend {
    session_id: String,
    hub: crate::terminal::TerminalOutputHub,
    writes: std::sync::Mutex<Vec<Vec<u8>>>,
}

impl crate::remote::backend::RemoteSessionBackend for HubStubBackend {
    fn list_sessions(&self) -> futures_util::future::BoxFuture<'_, Vec<String>> {
        Box::pin(async move { vec![self.session_id.clone()] })
    }
    fn describe_session<'a>(
        &'a self,
        session_id: &'a str,
    ) -> futures_util::future::BoxFuture<
        'a,
        Result<crate::remote::backend::RemoteSessionDetails, String>,
    > {
        Box::pin(async move {
            if session_id != self.session_id {
                return Err("unknown session".to_string());
            }
            Ok(crate::remote::backend::RemoteSessionDetails {
                session_id: self.session_id.clone(),
                workspace_id: None,
                worktree_label: None,
                worktree_path: None,
                running: true,
                cols: 80,
                rows: 24,
                hub_owned: false,
            })
        })
    }
    fn attach_with_sequence<'a>(
        &'a self,
        session_id: &'a str,
        after_sequence: Option<u64>,
    ) -> futures_util::future::BoxFuture<'a, Result<crate::terminal::SessionAttachment, String>>
    {
        Box::pin(async move {
            self.hub
                .subscribe_with_sequence(session_id, after_sequence)
                .ok_or_else(|| "unknown session".to_string())
        })
    }
    fn write_input<'a>(
        &'a self,
        _session_id: &'a str,
        data: &'a [u8],
    ) -> futures_util::future::BoxFuture<'a, Result<(), String>> {
        self.writes.lock().expect("writes").push(data.to_vec());
        Box::pin(async { Ok(()) })
    }
    fn resize<'a>(
        &'a self,
        _session_id: &'a str,
        _cols: u16,
        _rows: u16,
    ) -> futures_util::future::BoxFuture<'a, Result<(), String>> {
        Box::pin(async { Err("this stub never resizes".to_string()) })
    }
    fn signal<'a>(
        &'a self,
        _session_id: &'a str,
        _signal: crate::terminal::TerminalSignal,
    ) -> futures_util::future::BoxFuture<'a, Result<(), String>> {
        Box::pin(async { Err("this stub never signals".to_string()) })
    }
}

/// After a replay gap the hub holds only what the pane drew since, which is not the whole screen:
/// a Claude menu drawn before the gap is still on the pane while the hub replays only a spinner
/// line. A chat submit must not read that partial screen as "no prompt" and type into the menu.
#[tokio::test]
async fn a_chat_submit_is_refused_when_the_screen_history_has_a_replay_gap() {
    let session_id = "reference-route-post-gap".to_string();
    let hub = crate::terminal::TerminalOutputHub::default();
    hub.register_session(&session_id);
    hub.record_initial_size(&session_id, 80, 24);
    let menu = include_str!(
        "../../../../crates/ferryx-remote-chat/src/fixtures/claude/prompt/approval-command.screen"
    );
    hub.publish(
        &session_id,
        menu.trim_end().replace('\n', "\r\n").into_bytes(),
    )
    .expect("menu published");
    hub.publish_gap(&session_id).expect("gap published");
    hub.publish(
        &session_id,
        "\r\u{273b} Thinking\u{2026} (esc to interrupt)"
            .as_bytes()
            .to_vec(),
    )
    .expect("spinner published");
    let backend = Arc::new(HubStubBackend {
        session_id: session_id.clone(),
        hub,
        writes: std::sync::Mutex::new(Vec::new()),
    });
    let state = Arc::new(RemoteGatewayState::new_with_backend(
        Arc::clone(&backend) as Arc<dyn crate::remote::backend::RemoteSessionBackend>,
        crate::worktree::registry::WorkspaceRegistry::new(),
    ));
    let pin = state
        .auth_manager
        .issue_mirror_test_grant(DevicePermission::Control);
    let (control, device) = state
        .auth_manager
        .exchange_pairing_code(&pin, "reference-route-post-gap")
        .expect("control token");
    state
        .approve_device_grant(&device.id, Vec::new(), Vec::new())
        .expect("grant the fixture device");
    let server = ReferenceRouteServer::start(Arc::clone(&state)).await;
    let epoch = state
        .daemon_epoch
        .load(std::sync::atomic::Ordering::Acquire)
        .to_string();
    let body = serde_json::json!({
        "requestId": uuid::Uuid::new_v4().to_string(),
        "target": {
            "hostId": reference_files::reference_host_id(),
            "ownerId": state.reference_owner_id,
            "epoch": epoch,
            "backendSessionId": session_id,
        },
        "registryId": "claude",
        "params": { "text": "1", "origin": "chat" },
    });
    let (status, response) = server
        .request(
            "POST",
            &format!("{REFERENCE_CHAT_ROUTE_PREFIX}/{session_id}/submit"),
            Some(&control),
            Some(&body.to_string()),
        )
        .await;

    assert_eq!(status, 409, "{response}");
    assert!(response.contains("CONTROL_CONFLICT"), "{response}");
    assert!(
        backend.writes.lock().expect("writes").is_empty(),
        "chat text was typed into a pane whose screen was read from post-gap bytes only"
    );
    server.stop().await;
}

/// An agent with no prompt detector can never be holding a prompt this route would detect, so a
/// gapped screen must not refuse its chat submit: refusing would lock chat out of the pane for
/// good, since nothing it draws later restores a whole-screen read.
#[tokio::test]
async fn a_chat_submit_to_an_agent_without_a_prompt_detector_ignores_a_replay_gap() {
    let session_id = "reference-route-post-gap-no-detector".to_string();
    assert!(super::prompts::ReferencePromptFamily::of_agent("droid").is_none());
    let hub = crate::terminal::TerminalOutputHub::default();
    hub.register_session(&session_id);
    hub.record_initial_size(&session_id, 80, 24);
    hub.publish(&session_id, b"droid ready\r\n".to_vec())
        .expect("output published");
    hub.publish_gap(&session_id).expect("gap published");
    hub.publish(&session_id, b"\rworking...".to_vec())
        .expect("post-gap output published");
    let backend = Arc::new(HubStubBackend {
        session_id: session_id.clone(),
        hub,
        writes: std::sync::Mutex::new(Vec::new()),
    });
    let state = Arc::new(RemoteGatewayState::new_with_backend(
        Arc::clone(&backend) as Arc<dyn crate::remote::backend::RemoteSessionBackend>,
        crate::worktree::registry::WorkspaceRegistry::new(),
    ));
    let pin = state
        .auth_manager
        .issue_mirror_test_grant(DevicePermission::Control);
    let (control, device) = state
        .auth_manager
        .exchange_pairing_code(&pin, "reference-route-post-gap-no-detector")
        .expect("control token");
    state
        .approve_device_grant(&device.id, Vec::new(), Vec::new())
        .expect("grant the fixture device");
    let server = ReferenceRouteServer::start(Arc::clone(&state)).await;
    let epoch = state
        .daemon_epoch
        .load(std::sync::atomic::Ordering::Acquire)
        .to_string();
    let body = serde_json::json!({
        "requestId": uuid::Uuid::new_v4().to_string(),
        "target": {
            "hostId": reference_files::reference_host_id(),
            "ownerId": state.reference_owner_id,
            "epoch": epoch,
            "backendSessionId": session_id,
        },
        "registryId": "droid",
        "params": { "text": "hello", "origin": "chat" },
    });
    let (status, response) = server
        .request(
            "POST",
            &format!("{REFERENCE_CHAT_ROUTE_PREFIX}/{session_id}/submit"),
            Some(&control),
            Some(&body.to_string()),
        )
        .await;

    assert_eq!(status, 200, "{response}");
    assert!(
        !backend.writes.lock().expect("writes").is_empty(),
        "chat text to an agent without a prompt detector was refused over a replay gap"
    );
    server.stop().await;
}

/// An unknown suffix is not a route. Composer control is a real route (T09,
/// `referenceComposerControlV1`) and is registered with the other suffixes above.
#[tokio::test]
async fn an_unknown_reference_chat_suffix_is_not_a_route() {
    let fixture = fixture().await;
    let before = fixture.geometry().await;
    for suffix in ["resize", "kill", "create"] {
        let (status, body) = fixture
            .server
            .request("POST", &fixture.route(suffix), Some(&fixture.control), None)
            .await;
        assert_eq!(
            status, 404,
            "reference-chat/{suffix} must not exist: {body}"
        );
    }
    assert_eq!(
        fixture.geometry().await,
        before,
        "the whole route table leaves the pane's geometry alone"
    );
    fixture.server.stop().await;
}

impl ReferenceRouteFixture {
    /// The pane's own working directory, as this gateway's backend reports it.
    async fn worktree(&self) -> std::path::PathBuf {
        self.state
            .session_backend
            .describe_session(&self.session_id)
            .await
            .expect("describe the fixture session")
            .worktree_path
            .expect("the fixture session has a working directory")
    }

    async fn stage(&self, name: &str, bytes: &[u8]) -> (u16, String) {
        self.stage_as(name, "text/plain", bytes).await
    }

    async fn stage_as(&self, name: &str, media_type: &str, bytes: &[u8]) -> (u16, String) {
        use base64::Engine as _;
        let content = base64::engine::general_purpose::STANDARD.encode(bytes);
        self.server
            .request(
                "POST",
                &self.route("files"),
                Some(&self.control),
                Some(&self.mutation(
                    &uuid::Uuid::new_v4().to_string(),
                    serde_json::json!({
                        "name": name,
                        "mediaType": media_type,
                        "sizeBytes": bytes.len(),
                        "contentBase64": content,
                    }),
                )),
            )
            .await
    }
}

/// mhc reads `@path` as plain text, so its images are typed as pasted absolute paths. The phone
/// names mhc by its history reader (`omo`); the agent the daemon detected decides.
#[cfg(unix)]
#[tokio::test]
async fn an_image_for_a_detected_maho_pane_is_pasted_as_an_absolute_path() {
    let fixture = fixture().await;
    let attachment = fixture
        .state
        .session_backend
        .attach_with_sequence(&fixture.session_id, None)
        .await
        .expect("attach the pane");
    let mut seen = attachment.snapshot.history;
    let mut watch = attachment.receiver;
    let mut wait_for = async |needle: &str, seen: &mut Vec<u8>| {
        tokio::time::timeout(std::time::Duration::from_secs(20), async {
            while !String::from_utf8_lossy(seen).contains(needle) {
                match watch.recv().await {
                    Ok(chunk) => seen.extend_from_slice(&chunk.bytes),
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("the pane never showed {needle}"));
    };
    // A program that accepts pastes and lets the terminal echo exactly what was typed.
    fixture
        .state
        .session_backend
        .write_input(
            &fixture.session_id,
            b"printf '\\033[?2004hPASTE_%s\\n' READY; exec cat\r",
        )
        .await
        .expect("start the reader");
    wait_for("PASTE_READY", &mut seen).await;
    crate::daemon::session_service::daemon_sessions(
        fixture
            .state
            .machine_services
            .as_ref()
            .expect("machine services")
            .sessions
            .as_ref(),
    )
    .publish_agent_state_for_test(crate::daemon::agent_state::AgentState {
        session_id: fixture.session_id.clone(),
        state: "idle".into(),
        agent: Some("maho".into()),
        provider_session: None,
        detail: None,
        origin: crate::daemon::protocol::AgentStateOrigin::Agent,
        outcome: None,
        kind: None,
    });
    let (status, body) = fixture
        .stage_as("square.png", "image/png", b"\x89PNG\r\n\x1a\nstaged")
        .await;
    assert_eq!(status, 200, "{body}");
    let staged: serde_json::Value = serde_json::from_str(&body).expect("a ScopeResult");
    let mention = staged["data"]["mentionText"]
        .as_str()
        .expect("mentionText")
        .trim_end()
        .to_string();
    let mut submit: serde_json::Value = serde_json::from_str(&fixture.mutation(
        &uuid::Uuid::new_v4().to_string(),
        serde_json::json!({ "text": format!("{mention} which color"), "origin": "chat" }),
    ))
    .expect("submit body");
    submit["registryId"] = serde_json::json!("omo");
    seen.clear();
    let (status, body) = fixture
        .server
        .request(
            "POST",
            &fixture.route("submit"),
            Some(&fixture.control),
            Some(&submit.to_string()),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    wait_for("square.png", &mut seen).await;
    let typed = String::from_utf8_lossy(&seen);
    let relative = mention.strip_prefix('@').expect("an @ mention");
    assert!(typed.contains("which color"), "{typed}");
    assert!(!typed.contains(&mention), "{typed}");
    assert!(typed.contains(&format!("/{relative}")), "{typed}");
    fixture.server.stop().await;
}

/// rs-files-routes-1: the mention the agent receives names a path it can open from the pane's
/// own working directory, and that path holds exactly the uploaded bytes.
#[tokio::test]
async fn a_staged_mention_resolves_to_the_uploaded_bytes_under_the_pane_worktree() {
    let fixture = fixture().await;
    let bytes = b"notes staged for the agent\n";
    let (status, body) = fixture.stage("notes.txt", bytes).await;
    assert_eq!(status, 200, "{body}");
    let staged: serde_json::Value = serde_json::from_str(&body).expect("a ScopeResult");
    let mention = staged["data"]["mentionText"]
        .as_str()
        .expect("mentionText")
        .to_string();
    let path = mention
        .strip_prefix('@')
        .expect("an @ mention")
        .trim_end()
        .to_string();
    assert!(
        reference_files::reference_mention_path_is_safe(&path),
        "the mention must be a safe relative path: {mention:?}"
    );
    let worktree = fixture.worktree().await;
    let resolved = worktree.join(&path);
    assert_eq!(
        std::fs::read(&resolved).ok().as_deref(),
        Some(&bytes[..]),
        "<worktree>/{path} must hold the uploaded bytes (worktree {})",
        worktree.display()
    );
    fixture.server.stop().await;
}

/// rs-files-routes-r7-1: a pane whose shell has moved since it was spawned stages into the
/// directory it is in NOW, so the relative mention resolves from the agent's live cwd.
#[tokio::test]
async fn a_staged_mention_resolves_from_the_panes_live_cwd_after_a_cd() {
    let fixture = fixture().await;
    // The shell is up (and, on Windows, its cursor query answered) before it is asked to move.
    fixture.submit_and_await_marker("CWDREADY_ONE").await;
    let worktree = fixture.worktree().await;
    let nested = worktree.join("nested");
    std::fs::create_dir_all(&nested).expect("nested dir");
    let marker = "CWDMOVED_TWO";
    let command = if cfg!(windows) {
        "Set-Location nested; [Environment]::CurrentDirectory = (Get-Location).ProviderPath; Write-Output ('CWDMOVED_' + 'TWO')\r".to_string()
    } else {
        "cd nested && printf 'CWDMOVED_%s\\n' 'TWO'\r".to_string()
    };
    let attachment = fixture
        .state
        .session_backend
        .attach_with_sequence(&fixture.session_id, None)
        .await
        .expect("attach the pane");
    let mut seen = attachment.snapshot.history;
    let mut watch = attachment.receiver;
    fixture
        .state
        .session_backend
        .write_input(&fixture.session_id, command.as_bytes())
        .await
        .expect("type the cd");
    let moved = tokio::time::timeout(std::time::Duration::from_secs(20), async {
        loop {
            match watch.recv().await {
                Ok(chunk) => {
                    seen.extend_from_slice(&chunk.bytes);
                    if seen
                        .windows(marker.len())
                        .any(|window| window == marker.as_bytes())
                    {
                        return true;
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return false,
            }
        }
    })
    .await;
    assert_eq!(
        moved.ok(),
        Some(true),
        "the pane must run the cd: {}",
        escaped_bytes(&seen, 4096)
    );

    let bytes = b"staged after a cd\n";
    let (status, body) = fixture.stage("moved.txt", bytes).await;
    assert_eq!(status, 200, "{body}");
    let staged: serde_json::Value = serde_json::from_str(&body).expect("a ScopeResult");
    let mention = staged["data"]["mentionText"]
        .as_str()
        .expect("mentionText")
        .to_string();
    let path = mention
        .strip_prefix('@')
        .expect("an @ mention")
        .trim_end()
        .to_string();
    assert!(
        reference_files::reference_mention_path_is_safe(&path),
        "{mention:?}"
    );
    assert_eq!(
        std::fs::read(nested.join(&path)).ok().as_deref(),
        Some(&bytes[..]),
        "<live cwd>/{path} must hold the uploaded bytes (live cwd {})",
        nested.display()
    );
    fixture.server.stop().await;
}

/// rs-files-routes-5: the per-target file cap holds under concurrent uploads.
#[tokio::test]
async fn concurrent_stages_for_one_target_respect_the_file_cap() {
    let fixture = fixture().await;
    let attempts = (0..crate::scoped_contracts::ATTACHMENT_MAX_FILES_PER_TURN * 2).map(|index| {
        let fixture = &fixture;
        async move {
            fixture
                .stage(&format!("parallel-{index}.txt"), b"parallel body")
                .await
        }
    });
    let results = futures_util::future::join_all(attempts).await;
    let ok = results.iter().filter(|(status, _)| *status == 200).count();
    assert!(
        ok <= crate::scoped_contracts::ATTACHMENT_MAX_FILES_PER_TURN,
        "at most {} concurrent stages may succeed, {ok} did: {results:?}",
        crate::scoped_contracts::ATTACHMENT_MAX_FILES_PER_TURN
    );
    assert!(ok >= 1, "at least one stage must succeed: {results:?}");
    fixture.server.stop().await;
}

/// rs-files-routes-r2-1: files a submitted turn already referenced no longer count against the
/// per-turn bounds, so the next turn can attach a full set again; their bytes stay on disk.
#[tokio::test]
async fn files_a_submitted_turn_referenced_free_the_per_turn_bounds() {
    let fixture = fixture().await;
    crate::test_support::read_as_idle_agent(&fixture.state.agent_events, &fixture.session_id);
    let max = crate::scoped_contracts::ATTACHMENT_MAX_FILES_PER_TURN;
    let mut mentions = String::new();
    let mut paths = Vec::new();
    for index in 0..max {
        let (status, body) = fixture
            .stage(&format!("turn-one-{index}.txt"), b"turn one body")
            .await;
        assert_eq!(status, 200, "{body}");
        let staged: serde_json::Value = serde_json::from_str(&body).expect("a ScopeResult");
        let mention = staged["data"]["mentionText"].as_str().expect("mentionText");
        paths.push(mention.trim_start_matches('@').trim_end().to_string());
        mentions.push_str(mention);
    }
    let (status, body) = fixture
        .server
        .request(
            "POST",
            &fixture.route("submit"),
            Some(&fixture.control),
            Some(&fixture.submit_mutation(
                &uuid::Uuid::new_v4().to_string(),
                serde_json::json!({ "text": format!("echo {mentions}"), "origin": "chat" }),
            )),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("\"stage\":\"accepted\""), "{body}");

    let (status, body) = fixture.stage("turn-two.txt", b"turn two body").await;
    assert_eq!(
        status, 200,
        "a new turn must not be refused for files the previous turn already sent: {body}"
    );
    let worktree = fixture.worktree().await;
    for path in &paths {
        assert!(
            worktree.join(path).exists(),
            "a referenced file stays on disk for its TTL: {path}"
        );
    }
    fixture.server.stop().await;
}

/// rs-files-routes-6: a DELETE whose removal fails is not reported as cleaned, and the entry
/// stays addressable so a retry can still remove it.
#[cfg(unix)]
#[tokio::test]
async fn a_failed_staged_file_delete_is_not_204_and_keeps_the_entry() {
    use std::os::unix::fs::PermissionsExt as _;

    let fixture = fixture().await;
    let (status, body) = fixture.stage("locked.txt", b"locked body").await;
    assert_eq!(status, 200, "{body}");
    let staged: serde_json::Value = serde_json::from_str(&body).expect("a ScopeResult");
    let attachment_id = staged["data"]["receipt"]["attachmentId"]
        .as_str()
        .expect("attachmentId")
        .to_string();
    let path = staged["data"]["mentionText"]
        .as_str()
        .expect("mentionText")
        .trim_start_matches('@')
        .trim_end()
        .to_string();
    let worktree = fixture.worktree().await;
    let staged_file = worktree.join(&path);
    // Make the attachment directory unremovable: its parent loses write permission.
    let attachment_dir = staged_file.parent().expect("attachment dir").to_path_buf();
    let base = attachment_dir.parent().expect("staging base").to_path_buf();
    let original = std::fs::metadata(&base)
        .expect("base metadata")
        .permissions();
    std::fs::set_permissions(&base, std::fs::Permissions::from_mode(0o500)).expect("lock base");

    let query = fixture.read_query(
        "codex",
        &fixture.daemon_epoch,
        &reference_files::reference_host_id(),
        &[],
    );
    let own = format!(
        "{}?{query}",
        fixture.route(&format!("files/{attachment_id}"))
    );
    let (first, first_body) = fixture
        .server
        .request("DELETE", &own, Some(&fixture.control), None)
        .await;
    let (second, second_body) = fixture
        .server
        .request("DELETE", &own, Some(&fixture.control), None)
        .await;
    std::fs::set_permissions(&base, original).expect("unlock base");
    if !crate::test_support::file_modes_are_enforced() {
        // A process that is not held to file modes (root) removes the directory despite the lock,
        // so the first delete really cleaned and dropped the entry. The route treats an id this
        // target no longer holds as already removed (rs-files-routes-r22-1), so the repeat is an
        // idempotent 204 rather than a 404.
        assert_eq!(first, 204, "a delete that removed the file: {first_body}");
        assert!(!attachment_dir.exists(), "the delete removed the bytes");
        assert_eq!(
            second, 204,
            "a repeated delete of a cleaned entry is idempotent: {second_body}"
        );
        let (status, body) = fixture
            .server
            .request(
                "GET",
                &format!("{}?{query}", fixture.route("files")),
                Some(&fixture.control),
                None,
            )
            .await;
        assert_eq!(
            status, 200,
            "the target's staged files must be listable: {body}"
        );
        let listed: serde_json::Value = serde_json::from_str(&body).expect("a file list");
        assert!(
            listed["files"]
                .as_array()
                .expect("files array")
                .iter()
                .all(|file| file["receipt"]["attachmentId"] != attachment_id.as_str()),
            "a cleaned entry is no longer listed: {body}"
        );
        fixture.server.stop().await;
        return;
    }
    assert_ne!(
        first, 204,
        "a delete that could not remove the file: {first_body}"
    );
    assert_ne!(
        second, 404,
        "the entry must survive a failed delete so a retry can remove it: {second_body}"
    );
    let (third, third_body) = fixture
        .server
        .request("DELETE", &own, Some(&fixture.control), None)
        .await;
    assert_eq!(
        third, 204,
        "a retried delete after the fault clears: {third_body}"
    );
    assert!(
        !attachment_dir.exists(),
        "the retried delete removed the bytes"
    );
    fixture.server.stop().await;
}

/// rs-files-routes-r3-2: a staged file whose stage response the client never saw (an aborted
/// upload, a page reload) is listed back to the client, so it can be deleted rather than
/// holding a per-turn slot for the whole TTL.
#[tokio::test]
async fn orphaned_staged_files_are_listed_and_can_be_released() {
    let fixture = fixture().await;
    let max = crate::scoped_contracts::ATTACHMENT_MAX_FILES_PER_TURN;
    for index in 0..max {
        let (status, body) = fixture
            .stage(&format!("orphan-{index}.txt"), b"orphan")
            .await;
        assert_eq!(status, 200, "{body}");
    }
    let (status, body) = fixture.stage("blocked.txt", b"blocked").await;
    assert_eq!(status, 413, "the per-turn cap holds: {body}");

    let query = fixture.read_query(
        "codex",
        &fixture.daemon_epoch,
        &reference_files::reference_host_id(),
        &[],
    );
    let (status, body) = fixture
        .server
        .request(
            "GET",
            &format!("{}?{query}", fixture.route("files")),
            Some(&fixture.control),
            None,
        )
        .await;
    assert_eq!(
        status, 200,
        "the target's staged files must be listable: {body}"
    );
    let listed: serde_json::Value = serde_json::from_str(&body).expect("a file list");
    let files = listed["files"].as_array().expect("files array");
    assert_eq!(files.len(), max, "{body}");
    for file in files {
        assert!(file["displayName"].is_string(), "{body}");
        assert!(
            file["mentionText"]
                .as_str()
                .is_some_and(|m| m.starts_with('@')),
            "{body}"
        );
        assert_eq!(
            file["receipt"]["hostId"],
            reference_files::reference_host_id(),
            "{body}"
        );
        let id = file["receipt"]["attachmentId"]
            .as_str()
            .expect("attachmentId");
        let own = format!("{}?{query}", fixture.route(&format!("files/{id}")));
        let (status, body) = fixture
            .server
            .request("DELETE", &own, Some(&fixture.control), None)
            .await;
        assert_eq!(status, 204, "a listed orphan can be released: {body}");
    }

    let (status, body) = fixture.stage("after-release.txt", b"after").await;
    assert_eq!(
        status, 200,
        "released orphans free the per-turn bounds: {body}"
    );
    fixture.server.stop().await;
}

/// The attachment directories under a pane's staging root, if the root exists yet.
fn staged_attachment_dirs(worktree: &std::path::Path) -> Vec<std::path::PathBuf> {
    std::fs::read_dir(reference_files::reference_staging_base_dir(worktree))
        .map(|entries| {
            entries
                .filter_map(|entry| entry.ok().map(|entry| entry.path()))
                .collect()
        })
        .unwrap_or_default()
}

/// rs-files-routes-r4-1: a stage whose caller leaves while its bytes are being written must not
/// leave a hidden reservation behind. The handler future is dropped exactly as hyper drops it on
/// a disconnect, while the write is in flight; afterwards every slot the target holds is either
/// listed (and so releasable) or free, so a full set can be staged again.
#[tokio::test]
async fn a_stage_whose_caller_leaves_mid_write_leaves_no_hidden_reservation() {
    use base64::Engine as _;

    let fixture = fixture().await;
    let worktree = fixture.worktree().await;
    let bytes = vec![b'x'; 4 * 1024 * 1024];
    let request = axum::http::Request::builder()
        .method("POST")
        .uri(fixture.route("files"))
        .header("authorization", format!("Bearer {}", fixture.control))
        .header("content-type", "application/json")
        .body(axum::body::Body::from(fixture.mutation(
            &uuid::Uuid::new_v4().to_string(),
            serde_json::json!({
                "name": "aborted.bin",
                "mediaType": "text/plain",
                "sizeBytes": bytes.len(),
                "contentBase64": base64::engine::general_purpose::STANDARD.encode(&bytes),
            }),
        )))
        .expect("request");
    let mut handler = Box::pin(crate::remote::server::reference_chat_stage_file(
        axum::extract::State(Arc::clone(&fixture.state)),
        axum::extract::Path(fixture.session_id.clone()),
        request,
    ));
    // Drive the handler only until its write has begun on disk; the disk is checked BEFORE each
    // poll, so the handler can never run past the write without this loop seeing it first.
    let mid_write = tokio::time::timeout(std::time::Duration::from_secs(30), async {
        loop {
            if !staged_attachment_dirs(&worktree).is_empty() {
                return;
            }
            if let std::task::Poll::Ready(response) = futures_util::poll!(handler.as_mut()) {
                panic!(
                    "the stage finished before its caller left: {:?}",
                    response.status()
                );
            }
            tokio::task::yield_now().await;
        }
    })
    .await;
    assert!(mid_write.is_ok(), "the stage never began writing its bytes");
    // The caller leaves while the write is in flight.
    drop(handler);

    let query = fixture.read_query(
        "codex",
        &fixture.daemon_epoch,
        &reference_files::reference_host_id(),
        &[],
    );
    // The stage the caller left must become visible (and so releasable): there is no event for
    // it, so the list is re-read until it shows the file, within a bound.
    let listed = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let (status, body) = fixture
                .server
                .request(
                    "GET",
                    &format!("{}?{query}", fixture.route("files")),
                    Some(&fixture.control),
                    None,
                )
                .await;
            assert_eq!(status, 200, "{body}");
            let listed: serde_json::Value = serde_json::from_str(&body).expect("a file list");
            if !listed["files"].as_array().expect("files array").is_empty() {
                return listed;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the stage whose caller left never became listable, so it cannot be released");
    for file in listed["files"].as_array().expect("files array") {
        let id = file["receipt"]["attachmentId"]
            .as_str()
            .expect("attachmentId");
        let own = format!("{}?{query}", fixture.route(&format!("files/{id}")));
        let (status, body) = fixture
            .server
            .request("DELETE", &own, Some(&fixture.control), None)
            .await;
        assert_eq!(status, 204, "a listed slot can be released: {body}");
    }
    for index in 0..crate::scoped_contracts::ATTACHMENT_MAX_FILES_PER_TURN {
        let (status, body) = fixture
            .stage(&format!("after-abort-{index}.txt"), b"after")
            .await;
        assert_eq!(
            status, 200,
            "an aborted stage left a reservation that is neither listed nor free: {body}"
        );
    }
    fixture.server.stop().await;
}

/// rs-files-routes-r4-2: a pane whose session runs on an SSH remote must not have its file staged
/// on this gateway's own disk at the remote's project path; the stage is refused, typed, and no
/// bytes land locally.
#[tokio::test]
async fn a_stage_for_an_ssh_remote_pane_is_refused_and_writes_nothing_locally() {
    let fixture = fixture().await;
    let worktree = fixture.worktree().await;
    let store_path = fixture
        .state
        .machine_services
        .as_ref()
        .expect("machine services")
        .sessions
        .remote_sessions_store_path()
        .to_path_buf();
    // The remote's project path exists on this host too, the case where a local write would
    // silently succeed at the wrong place.
    let store = serde_json::json!({
        "version": 3,
        "remoteSessions": [{
            "descriptor": {
                "backendSessionId": fixture.session_id,
                "config": {
                    "host": { "authMethod": "agent", "hostname": "203.0.113.7", "id": "ssh-test" },
                    "environment": { "home": "/home/remote", "platform": "posix" },
                    "projectPath": worktree.to_string_lossy(),
                },
            },
        }],
    });
    std::fs::create_dir_all(store_path.parent().expect("store dir")).expect("store dir");
    std::fs::write(&store_path, store.to_string()).expect("write remote session store");

    let (status, body) = fixture.stage("remote.txt", b"remote body").await;
    assert!(
        staged_attachment_dirs(&worktree).is_empty(),
        "an SSH-remote pane's file was staged on this gateway's disk: {body}"
    );
    assert_eq!(status, 422, "{body}");
    assert!(body.contains("UNSUPPORTED"), "{body}");
    fixture.server.stop().await;
}

/// rs-files-routes-r15-1: a staged file stays deletable after its session exited, so the client
/// rs-files-routes-r14-1: a staging directory left in a directory the pane has since moved away
/// from is swept once it outlives the TTL, even though no stage ever targets that directory again.
#[tokio::test]
async fn a_stale_staging_dir_in_a_cwd_the_pane_left_is_swept() {
    let fixture = fixture().await;
    fixture.submit_and_await_marker("LEFTREADY_ONE").await;
    let worktree = fixture.worktree().await;
    let (status, body) = fixture.stage("left-behind.txt", b"left behind").await;
    assert_eq!(status, 200, "{body}");
    let staged: serde_json::Value = serde_json::from_str(&body).expect("a ScopeResult");
    let attachment_id = staged["data"]["receipt"]["attachmentId"]
        .as_str()
        .expect("attachmentId")
        .to_string();
    let left_dir = reference_files::reference_staging_base_dir(&worktree).join(&attachment_id);
    assert!(
        left_dir.is_dir(),
        "the first stage wrote under the spawn worktree"
    );
    // Age the directory past the TTL, as a previous gateway process's leftovers would be.
    let old = std::time::SystemTime::now()
        - std::time::Duration::from_millis(
            reference_files::reference_unreferenced_ttl_ms() + 60_000,
        );
    // Setting a time needs a writable handle on the directory itself; Windows opens a directory
    // only with FILE_FLAG_BACKUP_SEMANTICS and grants the change with FILE_WRITE_ATTRIBUTES.
    let mut options = std::fs::OpenOptions::new();
    #[cfg(unix)]
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_WRITE_ATTRIBUTES: u32 = 0x0100;
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        options
            .access_mode(FILE_WRITE_ATTRIBUTES)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS);
    }
    options
        .open(&left_dir)
        .expect("open staged dir")
        .set_modified(old)
        .expect("age staged dir");

    let nested = worktree.join("elsewhere");
    std::fs::create_dir_all(&nested).expect("nested dir");
    let marker = "LEFTMOVED_TWO";
    let command = if cfg!(windows) {
        "Set-Location elsewhere; [Environment]::CurrentDirectory = (Get-Location).ProviderPath; Write-Output ('LEFTMOVED_' + 'TWO')\r".to_string()
    } else {
        "cd elsewhere && printf 'LEFTMOVED_%s\\n' 'TWO'\r".to_string()
    };
    let attachment = fixture
        .state
        .session_backend
        .attach_with_sequence(&fixture.session_id, None)
        .await
        .expect("attach the pane");
    let mut seen = attachment.snapshot.history;
    let mut watch = attachment.receiver;
    fixture
        .state
        .session_backend
        .write_input(&fixture.session_id, command.as_bytes())
        .await
        .expect("type the cd");
    let moved = tokio::time::timeout(std::time::Duration::from_secs(20), async {
        loop {
            match watch.recv().await {
                Ok(chunk) => {
                    seen.extend_from_slice(&chunk.bytes);
                    if seen
                        .windows(marker.len())
                        .any(|window| window == marker.as_bytes())
                    {
                        return true;
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return false,
            }
        }
    })
    .await;
    assert_eq!(
        moved.ok(),
        Some(true),
        "the pane must run the cd: {}",
        escaped_bytes(&seen, 4096)
    );

    let (status, body) = fixture.stage("new-cwd.txt", b"new cwd").await;
    assert_eq!(status, 200, "{body}");
    assert!(
        !left_dir.exists(),
        "a stale staging dir under a cwd the pane left must be swept: {}",
        left_dir.display()
    );
    fixture.server.stop().await;
}

/// rs-files-routes-r15-1: a staged file stays deletable after its session exited, so the client
/// can release the bytes instead of leaving them in the working directory until a TTL sweep.
#[tokio::test]
async fn a_staged_file_of_an_exited_session_can_still_be_deleted() {
    let fixture = fixture().await;
    let (status, body) = fixture.stage("exited.txt", b"staged before exit").await;
    assert_eq!(status, 200, "{body}");
    let staged: serde_json::Value = serde_json::from_str(&body).expect("a ScopeResult");
    let attachment_id = staged["data"]["receipt"]["attachmentId"]
        .as_str()
        .expect("attachmentId")
        .to_string();
    let attachment_dir =
        reference_files::reference_staging_base_dir(&fixture.worktree().await).join(&attachment_id);
    assert!(attachment_dir.is_dir(), "the stage wrote its directory");

    let close = serde_json::json!({
        "requestId": uuid::Uuid::new_v4().to_string(),
        "daemonEpoch": fixture.daemon_epoch.as_str(),
    })
    .to_string();
    let (status, body) = fixture
        .server
        .request(
            "DELETE",
            &format!("/api/v1/sessions/{}", fixture.session_id),
            Some(&fixture.control),
            Some(&close),
        )
        .await;
    assert_eq!(status, 204, "session close: {body}");
    assert!(
        !fixture
            .state
            .session_backend
            .list_sessions()
            .await
            .contains(&fixture.session_id),
        "the closed session is no longer live"
    );

    let query = fixture.read_query(
        "codex",
        &fixture.daemon_epoch,
        &reference_files::reference_host_id(),
        &[],
    );
    let own = format!(
        "{}?{query}",
        fixture.route(&format!("files/{attachment_id}"))
    );
    let (status, body) = fixture
        .server
        .request("DELETE", &own, Some(&fixture.view), None)
        .await;
    assert_eq!(
        status, 404,
        "a closed machine-only pane stays hidden from a view device: {body}"
    );
    assert!(body.contains("NOT_FOUND"), "{body}");
    let foreign = fixture.read_query_naming_owner(
        &fixture.session_id,
        "codex",
        &fixture.daemon_epoch,
        &reference_files::reference_host_id(),
        &uuid::Uuid::new_v4().to_string(),
        &[],
    );
    let (status, body) = fixture
        .server
        .request(
            "DELETE",
            &format!(
                "{}?{foreign}",
                fixture.route(&format!("files/{attachment_id}"))
            ),
            Some(&fixture.control),
            None,
        )
        .await;
    assert_eq!(status, 410, "a foreign owner is still fenced: {body}");
    let (status, body) = fixture
        .server
        .request("DELETE", &own, Some(&fixture.control), None)
        .await;
    assert_eq!(
        status, 204,
        "the exited session's staged file can be released: {body}"
    );
    assert!(!attachment_dir.exists(), "the release removed the bytes");
    fixture.server.stop().await;
}

/// The owner downgrades a typing device from the desktop; its next input is refused as View.

/// Control apply is machine-scoped, and an id that is not in the current cached capabilities
/// is rejected without typing. An empty discovery cache is absence, not a guessed model.
#[tokio::test]
async fn control_apply_rejects_unknown_ids_and_a_foreign_host() {
    let fixture = fixture().await;
    let (status, body) = fixture
        .server
        .request("POST", &fixture.route("control"), None, Some("{}"))
        .await;
    assert_eq!(
        status, 401,
        "control is authenticated before the body is trusted: {body}"
    );

    let request_id = uuid::Uuid::new_v4().to_string();
    let (status, body) = fixture
        .server
        .request(
            "POST",
            &fixture.route("control"),
            Some(&fixture.control),
            Some(&fixture.control_body(&request_id, "model", "not-a-model")),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    let result: serde_json::Value = serde_json::from_str(&body).expect("control result");
    assert_eq!(result["ok"], true, "{body}");
    assert_eq!(result["requestId"], request_id, "{body}");
    assert_eq!(result["data"]["outcome"], "rejected", "{body}");
    assert_eq!(result["data"]["code"], "UNSUPPORTED", "{body}");

    let mut foreign = serde_json::from_str::<serde_json::Value>(&fixture.control_body(
        &uuid::Uuid::new_v4().to_string(),
        "model",
        "sonnet",
    ))
    .unwrap();
    foreign["target"]["hostId"] = serde_json::json!("not-this-host");
    let (status, body) = fixture
        .server
        .request(
            "POST",
            &fixture.route("control"),
            Some(&fixture.control),
            Some(&foreign.to_string()),
        )
        .await;
    assert_eq!(status, 403, "a foreign host is rejected: {body}");
    fixture.server.stop().await;
}

fn query_escape(value: &str) -> String {
    let mut out = String::new();
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char);
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// `after` is optional. A malformed anchor, or cursor together with after, is refused before
/// a page is served.
#[tokio::test]
async fn history_after_rejects_malformed_anchors_and_cursor_together() {
    let fixture = fixture().await;
    let base = fixture.read_query(
        "droid",
        &fixture.daemon_epoch,
        &reference_files::reference_host_id(),
        &[],
    );
    let (status, body) = fixture
        .server
        .request(
            "GET",
            &format!(
                "{}?{base}&after={}",
                fixture.route("history"),
                query_escape("not-json")
            ),
            Some(&fixture.control),
            None,
        )
        .await;
    assert_eq!(status, 400, "{body}");
    assert!(body.contains("INVALID_REQUEST"), "{body}");
    assert!(body.contains("after anchor"), "{body}");

    let both = format!(
        "{}?{base}&cursor=1&cursorStream={}&after={}",
        fixture.route("history"),
        query_escape("stream-1"),
        query_escape(
            r#"{"streamId":"stream-1","generation":"g","anchorTurnId":"t","previousTurnFingerprint":null}"#
        ),
    );
    let (status, body) = fixture
        .server
        .request("GET", &both, Some(&fixture.control), None)
        .await;
    assert_eq!(status, 400, "{body}");
    assert!(
        body.contains(super::types::REFERENCE_HISTORY_CURSOR_AND_AFTER),
        "{body}"
    );
    assert!(body.contains("cursor and after"), "{body}");
    fixture.server.stop().await;
}

/// No `after` stays a rev2 page. A matching `after` is a delta; a stale generation resets.
#[tokio::test]
async fn history_after_negotiates_a_delta_and_leaves_rev2_bytes_unchanged() {
    let root = tempfile::tempdir().expect("isolated home");
    let cwd = root.path().join("worktree");
    std::fs::create_dir_all(&cwd).expect("cwd");
    let session = "delta-history";
    let backend = Arc::new(ScreenStubBackend {
        session_id: session.into(),
        cols: 80,
        rows: 24,
        screen: b"ready\r\n".to_vec(),
        writes: std::sync::Mutex::new(Vec::new()),
        written: None,
        on_screen: None,
        on_write: None,
        worktree: Some(cwd.clone()),
        screen_gate: None,
        screen_seen: None,
        fail_write: false,
        moved: Vec::new(),
    });
    let state = Arc::new(RemoteGatewayState::new_with_backend(
        backend as Arc<dyn crate::remote::backend::RemoteSessionBackend>,
        crate::worktree::registry::WorkspaceRegistry::new(),
    ));
    *state.agent_history_home.write() = Some(root.path().to_path_buf());
    let identity = r25_history_identity(&state, session).with_cwd(cwd.to_string_lossy());
    let folder =
        root.path()
            .join(".omo/agent/sessions")
            .join(super::history_omo::omo_session_folder(
                &cwd.to_string_lossy(),
            ));
    std::fs::create_dir_all(&folder).expect("transcript folder");
    let jsonl = format!(
        "{}\n{}\n",
        serde_json::json!({"type":"session","id":"native-delta","cwd":cwd.to_string_lossy()}),
        serde_json::json!({"type":"message","id":"turn-delta","message":{
            "role":"user","content":[{"type":"text","text":"hello"}]
        }}),
    );
    std::fs::write(folder.join("native-delta.jsonl"), &jsonl).expect("transcript");
    let pin = state
        .auth_manager
        .issue_mirror_test_grant(DevicePermission::Control);
    let (control, device) = state
        .auth_manager
        .exchange_pairing_code(&pin, session)
        .expect("token");
    state
        .approve_device_grant(&device.id, Vec::new(), Vec::new())
        .expect("grant the fixture device");
    let resolve = |home: &std::path::Path,
                   identity: &super::history::ReferenceHistoryIdentity,
                   siblings: &[super::history::ReferenceHistorySibling]| {
        super::history::resolve_reference_history_stream(home, identity, siblings)
    };
    let stream = resolve(root.path(), &identity, &[]).expect("stream");
    let query_value = serde_json::json!({
        "hostId": identity.target.target.host_id,
        "ownerId": identity.target.target.owner_id,
        "epoch": identity.target.target.epoch.0.to_string(),
        "backendSessionId": session,
        "registryId": "omo",
    });
    let headers = |token: &str| {
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            "authorization",
            format!("Bearer {token}").parse().expect("bearer"),
        );
        headers
    };
    let read = |query: serde_json::Value| {
        let state = Arc::clone(&state);
        let headers = headers(&control);
        async move {
            let parsed = serde_json::from_value(query).expect("query");
            let response = crate::remote::server::reference_chat_history_with_resolver(
                state,
                session.into(),
                Ok(axum::extract::Query(parsed)),
                headers,
                resolve,
            )
            .await;
            let status = response.status();
            let bytes = axum::body::to_bytes(response.into_body(), 65_536)
                .await
                .expect("body");
            (status, bytes)
        }
    };
    let (status, first) = read(query_value.clone()).await;
    assert_eq!(
        status,
        axum::http::StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&first)
    );
    let (status, second) = read(query_value.clone()).await;
    assert_eq!(status, axum::http::StatusCode::OK);
    assert_eq!(
        first, second,
        "a rev2 read is byte-identical when nothing changed"
    );
    let page: serde_json::Value = serde_json::from_slice(&first).expect("rev2 page");
    assert!(page.get("mode").is_none(), "rev2 page has no mode: {page}");
    let generation = page["generation"].as_str().expect("generation").to_string();
    let anchor = page["turns"][0]["id"]
        .as_str()
        .expect("aligned turn id")
        .to_string();
    let mut after_query = query_value.clone();
    after_query["after"] = serde_json::json!(serde_json::json!({
        "streamId": stream.stream_id,
        "generation": generation,
        "anchorTurnId": anchor,
        "previousTurnFingerprint": null,
    })
    .to_string());
    let (status, delta_bytes) = read(after_query).await;
    assert_eq!(
        status,
        axum::http::StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&delta_bytes)
    );
    let delta: serde_json::Value = serde_json::from_slice(&delta_bytes).expect("delta");
    assert_eq!(delta["mode"], "delta", "{delta}");
    assert_eq!(delta["generation"], generation, "{delta}");

    let mut stale = query_value.clone();
    stale["after"] = serde_json::json!(serde_json::json!({
        "streamId": stream.stream_id,
        "generation": "stale-generation",
        "anchorTurnId": anchor,
        "previousTurnFingerprint": null,
    })
    .to_string());
    let (status, reset_bytes) = read(stale).await;
    assert_eq!(
        status,
        axum::http::StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&reset_bytes)
    );
    let reset: serde_json::Value = serde_json::from_slice(&reset_bytes).expect("reset");
    assert_eq!(reset["mode"], "reset", "{reset}");
    assert_eq!(reset["reason"], "generationChanged", "{reset}");
    assert!(reset.get("page").is_some(), "{reset}");
}

/// T14: a payload ref re-reads the native transcript. Stale generation, a missing part, an
/// oversize body, and a caller outside the history read's scope are typed refusals. No response
/// carries the transcript path.
#[tokio::test]
async fn a_payload_route_returns_the_body_and_types_stale_missing_and_oversize() {
    let fixture = fixture().await;
    let provider = "payloadsess";
    let path = fixture._root.path().join(format!("{provider}.jsonl"));
    let path_text = path.display().to_string();
    let huge = "z".repeat(super::payload::REFERENCE_PAYLOAD_MAX_BYTES + 32);
    let patch = "*** Begin Patch\n*** Update File: notes.txt\n@@\n-old\n+new\n*** End Patch";
    let user = "show the log";
    let transcript = format!(
        "{}\n{}\n{}\n{}\n{}\n{}\n{}\n",
        serde_json::json!({"timestamp":"2026-10-06T09:00:00.000Z","type":"session_meta","payload":{"id":provider,"cwd":"project","cli_version":"0.1.0"}}),
        serde_json::json!({"timestamp":"2026-10-06T09:00:01.000Z","type":"event_msg","payload":{"type":"task_started","turn_id":"t1"}}),
        serde_json::json!({"timestamp":"2026-10-06T09:00:01.100Z","type":"event_msg","payload":{"type":"user_message","kind":"plain","message":user}}),
        serde_json::json!({"timestamp":"2026-10-06T09:00:01.100Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":user}]}}),
        serde_json::json!({"timestamp":"2026-10-06T09:00:02.000Z","type":"response_item","payload":{"type":"function_call","name":"exec_command","arguments":"{\"cmd\":\"cat log\"}","call_id":"c-out"}}),
        serde_json::json!({"timestamp":"2026-10-06T09:00:03.000Z","type":"response_item","payload":{"type":"function_call_output","call_id":"c-out","output":huge}}),
        serde_json::json!({"timestamp":"2026-10-06T09:00:04.000Z","type":"response_item","payload":{"type":"custom_tool_call","name":"apply_patch","call_id":"c-diff","input":patch}}),
    );
    std::fs::write(&path, &transcript).expect("transcript");
    crate::daemon::session_service::daemon_sessions(
        fixture
            .state
            .machine_services
            .as_ref()
            .expect("services")
            .sessions
            .as_ref(),
    )
    .publish_agent_state_for_test(crate::daemon::agent_state::AgentState {
        session_id: fixture.session_id.clone(),
        state: "idle".into(),
        agent: Some("codex".into()),
        provider_session: Some(crate::daemon::protocol::AgentProviderSession {
            launcher: None,
            key: crate::daemon::protocol::AgentProviderSessionKey::SessionId,
            id: provider.into(),
            transcript_path: Some(path_text.clone()),
        }),
        detail: None,
        origin: crate::daemon::protocol::AgentStateOrigin::Agent,
        outcome: None,
        kind: None,
    });
    let query = fixture.read_query(
        "codex",
        &fixture.daemon_epoch,
        &reference_files::reference_host_id(),
        &[("providerSessionId", provider.to_string())],
    );
    let (status, body) = fixture
        .server
        .request(
            "GET",
            &format!("{}?{query}", fixture.route("history")),
            Some(&fixture.control),
            None,
        )
        .await;
    assert_eq!(status, 200, "{body}");
    assert!(!body.contains(&path_text), "history leaked a path");
    let page: serde_json::Value = serde_json::from_str(&body).expect("history page");
    let mut output_ref = None;
    let turns = page["turns"].as_array().expect("turns");
    for turn in turns {
        for part in turn["parts"].as_array().unwrap_or(&Vec::new()) {
            assert_ne!(part["kind"], "diff", "diff parts are retired");
            if part["kind"] == "tool" {
                if let Some(refer) = part["outputPayload"]["ref"].as_str() {
                    output_ref = Some(refer.to_string());
                }
            }
        }
    }
    let output_ref = output_ref.expect("oversized output ref");
    assert!(output_ref.starts_with("fp1."), "{output_ref}");

    let payload = |refer: &str| {
        format!(
            "{}?{query}&ref={}",
            fixture.route("payload"),
            query_escape(refer)
        )
    };
    // A diff ref an older page issued is retired: 404 PAYLOAD_RETIRED, not a transcript read.
    let retired = super::payload::reference_payload_ref_as_retired_diff(&output_ref);
    let (status, body) = fixture
        .server
        .request("GET", &payload(&retired), Some(&fixture.control), None)
        .await;
    assert_eq!(status, 404, "a diff payload is retired: {body}");
    let refused: serde_json::Value = serde_json::from_str(&body).expect("refusal");
    assert_eq!(
        refused["error"]["code"],
        super::payload::REFERENCE_PAYLOAD_RETIRED_CODE,
        "{body}"
    );
    assert!(!body.contains(&path_text), "payload leaked a path");

    let (status, body) = fixture
        .server
        .request("GET", &payload(&output_ref), Some(&fixture.control), None)
        .await;
    assert_eq!(status, 200, "an oversized payload is truncated: {body}");
    let truncated: serde_json::Value = serde_json::from_str(&body).expect("truncated");
    assert_eq!(truncated["status"], "truncated");
    assert_eq!(truncated["truncated"], true);
    assert_eq!(
        truncated["cap"],
        serde_json::json!(super::payload::REFERENCE_PAYLOAD_MAX_BYTES)
    );
    assert_eq!(truncated["byteLength"], serde_json::json!(huge.len()));
    assert_eq!(
        truncated["body"].as_str().map(str::len),
        Some(super::payload::REFERENCE_PAYLOAD_MAX_BYTES)
    );
    assert!(!body.contains(&path_text));

    let forged = super::payload::reference_payload_ref_for_missing_part(&output_ref);
    let (status, body) = fixture
        .server
        .request("GET", &payload(&forged), Some(&fixture.control), None)
        .await;
    assert_eq!(status, 404, "a missing part is not found: {body}");
    assert!(body.contains("NOT_FOUND"), "{body}");
    assert!(!body.contains(&path_text));

    let rewritten = transcript.replace(user, "show the log now");
    std::fs::write(&path, rewritten).expect("rewrite");
    let (status, body) = fixture
        .server
        .request("GET", &payload(&output_ref), Some(&fixture.control), None)
        .await;
    assert_eq!(status, 410, "a stale generation is expired: {body}");
    assert!(body.contains("TARGET_EXPIRED"), "{body}");
    assert!(!body.contains(&path_text));

    let (status, missing_body) = fixture
        .server
        .request(
            "GET",
            &payload("fp1.not-a-ref"),
            Some(&fixture.control),
            None,
        )
        .await;
    assert_eq!(
        status, 400,
        "an unbound ref is not a path lookup: {missing_body}"
    );
    assert!(missing_body.contains("INVALID_REQUEST"), "{missing_body}");

    let (status, body) = fixture
        .server
        .request("GET", &payload("/etc/passwd"), Some(&fixture.control), None)
        .await;
    assert_eq!(status, 400, "a path is not a ref: {body}");
    assert!(body.contains("INVALID_REQUEST"), "{body}");
    assert!(!body.contains("root:"));

    let (status, body) = fixture
        .server
        .request("GET", &payload(&output_ref), None, None)
        .await;
    assert_eq!(status, 401, "{body}");
    assert!(body.contains("UNAUTHORIZED"), "{body}");

    let foreign = fixture.read_query(
        "codex",
        &fixture.daemon_epoch,
        "not-this-host",
        &[
            ("providerSessionId", provider.to_string()),
            ("ref", output_ref.clone()),
        ],
    );
    let (status, body) = fixture
        .server
        .request(
            "GET",
            &format!("{}?{foreign}", fixture.route("payload")),
            Some(&fixture.control),
            None,
        )
        .await;
    assert_eq!(status, 403, "a foreign host is out of scope: {body}");
    assert!(body.contains("FORBIDDEN"), "{body}");
    fixture.server.stop().await;
}

/// A machine-created session is hidden from Mirror the same way an unknown session is, and a
/// Machine device still reads and controls it.
#[tokio::test]
async fn a_mirror_device_cannot_see_a_machine_only_session() {
    let fixture = fixture().await;
    let services = fixture
        .state
        .machine_services
        .as_ref()
        .expect("machine services");
    assert_eq!(
        services
            .sessions
            .machine_only_async(&fixture.session_id)
            .await,
        Ok(true),
        "the fixture session is the machine-created one"
    );
    let mirror_pin = fixture
        .state
        .auth_manager
        .issue_mirror_test_grant(DevicePermission::Control);
    let (mirror, mirror_device) = fixture
        .state
        .auth_manager
        .exchange_pairing_code(&mirror_pin, "reference-route-mirror")
        .expect("mirror control token");
    assert_eq!(mirror_device.access_scope, DeviceAccessScope::Mirror);
    // Granted every local pane, so only the machine-only rule stands between it and the session.
    fixture
        .state
        .approve_device_grant(&mirror_device.id, Vec::new(), Vec::new())
        .expect("grant the fixture device");

    let query = fixture.read_query(
        "droid",
        &fixture.daemon_epoch,
        &reference_files::reference_host_id(),
        &[],
    );
    let unknown = uuid::Uuid::new_v4().to_string();
    let unknown_query = fixture.read_query_for(
        &unknown,
        "droid",
        &fixture.daemon_epoch,
        &reference_files::reference_host_id(),
        &[],
    );
    let hidden_history = format!("{}?{query}", fixture.route("history"));
    let unknown_history =
        format!("{REFERENCE_CHAT_ROUTE_PREFIX}/{unknown}/history?{unknown_query}");
    let (hidden_status, hidden_body) = fixture
        .server
        .request("GET", &hidden_history, Some(&mirror), None)
        .await;
    let (unknown_status, unknown_body) = fixture
        .server
        .request("GET", &unknown_history, Some(&mirror), None)
        .await;
    assert_eq!(hidden_status, 404, "{hidden_body}");
    assert_eq!(hidden_status, unknown_status, "{unknown_body}");
    assert_eq!(error_code(&hidden_body), error_code(&unknown_body));
    assert_eq!(error_code(&hidden_body), "NOT_FOUND");
    assert_eq!(error_message(&hidden_body), error_message(&unknown_body));

    let hidden_payload = format!("{}?{query}&ref=fp1.not-a-ref", fixture.route("payload"));
    let unknown_payload = format!(
        "{REFERENCE_CHAT_ROUTE_PREFIX}/{unknown}/payload?{unknown_query}&ref=fp1.not-a-ref"
    );
    let (hidden_status, hidden_body) = fixture
        .server
        .request("GET", &hidden_payload, Some(&mirror), None)
        .await;
    let (unknown_status, unknown_body) = fixture
        .server
        .request("GET", &unknown_payload, Some(&mirror), None)
        .await;
    assert_eq!(
        hidden_status, unknown_status,
        "{hidden_body} vs {unknown_body}"
    );
    assert_eq!(error_code(&hidden_body), error_code(&unknown_body));
    assert_eq!(error_message(&hidden_body), error_message(&unknown_body));

    let hidden_control = fixture.control_body(&uuid::Uuid::new_v4().to_string(), "model", "sonnet");
    let unknown_control = hidden_control.replace(&fixture.session_id, &unknown);
    let (hidden_status, hidden_body) = fixture
        .server
        .request(
            "POST",
            &fixture.route("control"),
            Some(&mirror),
            Some(&hidden_control),
        )
        .await;
    let (unknown_status, unknown_body) = fixture
        .server
        .request(
            "POST",
            &format!("{REFERENCE_CHAT_ROUTE_PREFIX}/{unknown}/control"),
            Some(&mirror),
            Some(&unknown_control),
        )
        .await;
    assert_eq!(
        hidden_status, unknown_status,
        "{hidden_body} vs {unknown_body}"
    );
    assert_eq!(error_code(&hidden_body), error_code(&unknown_body));
    assert_eq!(error_message(&hidden_body), error_message(&unknown_body));
    assert_eq!(error_code(&hidden_body), "NOT_FOUND");

    let (status, body) = fixture
        .server
        .request("GET", &hidden_history, Some(&fixture.control), None)
        .await;
    assert_eq!(status, 200, "a machine device still reads the pane: {body}");
    let (_status, body) = fixture
        .server
        .request("GET", &hidden_payload, Some(&fixture.control), None)
        .await;
    assert!(!body.contains("no live session has that id"), "{body}");
    let (_status, body) = fixture
        .server
        .request(
            "POST",
            &fixture.route("control"),
            Some(&fixture.control),
            Some(&hidden_control),
        )
        .await;
    assert!(!body.contains("no live session has that id"), "{body}");
    fixture.server.stop().await;
}

fn error_code(body: &str) -> String {
    serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|value| value["error"]["code"].as_str().map(str::to_string))
        .unwrap_or_default()
}

fn error_message(body: &str) -> String {
    serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|value| value["error"]["message"].as_str().map(str::to_string))
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------------------------
// The phone answers on the daemon's durable answer journal
// ---------------------------------------------------------------------------------------------

/// One gateway whose answer journal IS the daemon journal of `root`, over a stub pane showing
/// `screen`.
///
/// The journal is the daemon's own (`MachineOperationJournal` under the config root), so two calls
/// with one `root` are two incarnations of one journal — the same restart the desktop's answer
/// path is held to. Nothing here registers the pane with the session service: the stub backend is
/// the pane, exactly as the durable-prompt tests in `agent_control_service` do it.
async fn durable_phone_pane(
    root: &std::path::Path,
    history_home: &std::path::Path,
    session_id: &str,
    screen: &str,
) -> (Arc<ScreenStubBackend>, Arc<RemoteGatewayState>, String) {
    let root = root.to_path_buf();
    let services = ferryx_foundation::blocking::run_blocking(move || {
        let server = crate::daemon::server::DaemonServer::new_with_paths(
            Some(root.join("config")),
            Some(root.join("auth")),
        );
        Ok(server
            .remote_state()
            .machine_services
            .clone()
            .expect("daemon services"))
    })
    .await
    .expect("daemon journal");
    let backend = Arc::new(ScreenStubBackend {
        session_id: session_id.to_string(),
        // The geometry the durable prompt tests in `agent_control_service` read this fixture at:
        // wide enough that no line of the card wraps, so both paths read the same card.
        cols: 100,
        rows: 30,
        screen: screen.trim_end().replace('\n', "\r\n").into_bytes(),
        writes: std::sync::Mutex::new(Vec::new()),
        written: None,
        on_screen: None,
        on_write: None,
        worktree: None,
        screen_gate: None,
        screen_seen: None,
        fail_write: false,
        moved: Vec::new(),
    });
    let mut gateway = RemoteGatewayState::new_with_backend(
        Arc::clone(&backend) as Arc<dyn crate::remote::backend::RemoteSessionBackend>,
        crate::worktree::registry::WorkspaceRegistry::new(),
    );
    gateway.machine_services = Some(services);
    // An isolated transcript root: the prompt detectors must never read this machine's own stores.
    *gateway.agent_history_home.write() = Some(history_home.to_path_buf());
    let state = Arc::new(gateway);
    let pin = state
        .auth_manager
        .issue_test_grant(DevicePermission::Control, DeviceAccessScope::Machine)
        .expect("control pin");
    let (control, _) = state
        .auth_manager
        .exchange_pairing_code(&pin, session_id)
        .expect("control token");
    (backend, state, control)
}

/// The read query the phone sends for its pane's card.
fn durable_prompt_query(state: &RemoteGatewayState, session_id: &str) -> String {
    let epoch = state
        .daemon_epoch
        .load(std::sync::atomic::Ordering::Acquire)
        .to_string();
    format!(
        "hostId={}&ownerId={}&epoch={}&backendSessionId={}&registryId=claude",
        reference_files::reference_host_id(),
        state.reference_owner_id,
        epoch,
        session_id
    )
}

/// The phone's answer envelope: the frozen target, and the card it answers.
fn durable_answer_body(
    state: &RemoteGatewayState,
    session_id: &str,
    request_id: &str,
    prompt_id: &str,
    revision: &str,
) -> String {
    durable_answer_body_for(
        state,
        session_id,
        Some("claude"),
        request_id,
        prompt_id,
        revision,
    )
}

/// The phone's answer envelope, naming the reader the phone answers as only when it names one.
/// `None` omits the `registryId` key and every provider-session hint, as an unaware client does.
fn durable_answer_body_for(
    state: &RemoteGatewayState,
    session_id: &str,
    registry_id: Option<&str>,
    request_id: &str,
    prompt_id: &str,
    revision: &str,
) -> String {
    let epoch = state
        .daemon_epoch
        .load(std::sync::atomic::Ordering::Acquire)
        .to_string();
    let mut envelope = serde_json::Map::new();
    envelope.insert("requestId".into(), serde_json::json!(request_id));
    envelope.insert(
        "target".into(),
        serde_json::json!({
            "hostId": reference_files::reference_host_id(),
            "ownerId": state.reference_owner_id,
            "epoch": epoch,
            "backendSessionId": session_id,
        }),
    );
    envelope.insert(
        "params".into(),
        serde_json::json!({
            "promptId": prompt_id,
            "screenRevision": revision,
            "answer": { "optionIndex": 0 },
        }),
    );
    if let Some(registry_id) = registry_id {
        envelope.insert("registryId".into(), serde_json::json!(registry_id));
    }
    serde_json::Value::Object(envelope).to_string()
}

/// The card this daemon's journal holds for `prompt_id`.
fn journal_card(
    state: &RemoteGatewayState,
    prompt_id: &str,
) -> crate::agent_control::pending_input::PendingInput {
    crate::agent_control::pending_input::get(
        &state
            .machine_services
            .as_ref()
            .expect("daemon journal")
            .workspaces
            .journal,
        prompt_id,
    )
    .expect("the journal is readable")
    .expect("the card is recorded")
}

/// The phone reads a card and answers it through the route; the daemon is then restarted on the
/// same private disk root, and the identical retry is answered from the journal: the FIRST
/// receipt comes back, and not one key is typed into the pane.
#[tokio::test]
async fn a_phone_answer_replays_its_receipt_after_a_restart_and_types_nothing() {
    let root = tempfile::tempdir().expect("root");
    let home = tempfile::tempdir().expect("isolated transcript root");
    let session_id = "reference_route_durable_phone_retry";
    let screen = include_str!(
        "../../../../crates/ferryx-remote-chat/src/fixtures/claude/prompt/approval-command.screen"
    );
    let prompt_path = format!("{REFERENCE_CHAT_ROUTE_PREFIX}/{session_id}/prompt");
    let answer_path = format!("{REFERENCE_CHAT_ROUTE_PREFIX}/{session_id}/answer");

    // Given: one gateway on `root`, reading the card its pane is showing.
    let (typed, state, control) =
        durable_phone_pane(root.path(), home.path(), session_id, screen).await;
    let server = ReferenceRouteServer::start(Arc::clone(&state)).await;
    let (status, body) = server
        .request(
            "GET",
            &format!("{prompt_path}?{}", durable_prompt_query(&state, session_id)),
            Some(&control),
            None,
        )
        .await;
    assert_eq!(status, 200, "the card read: {body}");
    let read: serde_json::Value = serde_json::from_str(&body).expect("prompt body");
    let prompt_id = read["prompt"]["id"]
        .as_str()
        .unwrap_or_else(|| panic!("the approval card is on the pane: {read}"))
        .to_string();
    let revision = read["screenRevision"]
        .as_str()
        .expect("a screen revision")
        .to_string();

    // The read itself is what makes the answer durable: the card is on the journal, open, bound to
    // the screen the read reported, and with no attempt stamped by a read.
    let recorded = journal_card(&state, &prompt_id);
    assert!(recorded.is_open(), "a read leaves the card answerable");
    assert_eq!(recorded.session_id, session_id);
    assert_eq!(
        recorded.screen_revision, revision,
        "bound to the screen the read returned"
    );
    assert!(recorded.attempt.is_none(), "a read only records the card");

    // When: the phone answers it.
    let answer = durable_answer_body(&state, session_id, "phone-r1", &prompt_id, &revision);
    let (status, answered) = server
        .request("POST", &answer_path, Some(&control), Some(answer.as_str()))
        .await;
    assert_eq!(status, 200, "the answer is typed: {answered}");
    let first: serde_json::Value = serde_json::from_str(&answered).expect("answer body");
    assert_eq!(first["data"]["receipt"]["requestId"], "phone-r1", "{first}");
    assert_eq!(first["data"]["receipt"]["stage"], "accepted", "{first}");
    assert!(
        !typed.writes.lock().expect("writes").is_empty(),
        "the first answer types into the pane"
    );

    // Then: the daemon is restarted on the same root, and the same answer retried under a new id.
    server.stop().await;
    drop(state);
    let (restarted, next, next_control) =
        durable_phone_pane(root.path(), home.path(), session_id, screen).await;
    let server = ReferenceRouteServer::start(Arc::clone(&next)).await;
    let retry = durable_answer_body(&next, session_id, "phone-r2", &prompt_id, &revision);
    let (status, retried) = server
        .request(
            "POST",
            &answer_path,
            Some(&next_control),
            Some(retry.as_str()),
        )
        .await;
    assert_eq!(
        status, 200,
        "an identical retry is answered from the journal: {retried}"
    );
    let retried: serde_json::Value = serde_json::from_str(&retried).expect("answer body");

    assert_eq!(
        retried["data"]["receipt"]["requestId"], "phone-r1",
        "the first attempt's id, not the retry's: {retried}"
    );
    assert_eq!(
        retried["data"], first["data"],
        "a retry replays the receipt the delivery produced"
    );
    assert!(
        restarted.writes.lock().expect("writes").is_empty(),
        "a replayed answer types nothing"
    );
    let settled = journal_card(&next, &prompt_id);
    assert_eq!(
        settled
            .resolution
            .and_then(|resolution| resolution.receipt)
            .map(|receipt| receipt.request_id),
        Some("phone-r1".to_string()),
        "the journal still holds the receipt of the one delivery"
    );
    server.stop().await;
}

/// The phone's answer and the generic agent-control answer are one journal: the card the phone
/// answered is replayed to the desktop's answer op with the phone's receipt, and nothing is typed
/// a second time.
#[tokio::test]
async fn a_generic_answer_replays_the_phones_receipt_and_types_nothing() {
    let root = tempfile::tempdir().expect("root");
    let home = tempfile::tempdir().expect("isolated transcript root");
    let session_id = "reference_route_durable_phone_cross_surface";
    let screen = include_str!(
        "../../../../crates/ferryx-remote-chat/src/fixtures/claude/prompt/approval-command.screen"
    );

    let (typed, state, control) =
        durable_phone_pane(root.path(), home.path(), session_id, screen).await;
    // No provider report here: the approval fixture is a screen-only card, and the detectors name
    // `claude` from the screen alone, exactly as the durable-prompt tests in `agent_control_service`
    // read it. Both surfaces therefore identify the pane by the same evidence.
    let server = ReferenceRouteServer::start(Arc::clone(&state)).await;
    let (status, body) = server
        .request(
            "GET",
            &format!(
                "{REFERENCE_CHAT_ROUTE_PREFIX}/{session_id}/prompt?{}",
                durable_prompt_query(&state, session_id)
            ),
            Some(&control),
            None,
        )
        .await;
    assert_eq!(status, 200, "the card read: {body}");
    let read: serde_json::Value = serde_json::from_str(&body).expect("prompt body");
    let prompt_id = read["prompt"]["id"]
        .as_str()
        .unwrap_or_else(|| panic!("the approval card is on the pane: {read}"))
        .to_string();
    let revision = read["screenRevision"]
        .as_str()
        .expect("a screen revision")
        .to_string();

    let answer = durable_answer_body(&state, session_id, "phone-r1", &prompt_id, &revision);
    let (status, answered) = server
        .request(
            "POST",
            &format!("{REFERENCE_CHAT_ROUTE_PREFIX}/{session_id}/answer"),
            Some(&control),
            Some(answer.as_str()),
        )
        .await;
    assert_eq!(status, 200, "the phone's answer is typed: {answered}");
    let first: serde_json::Value = serde_json::from_str(&answered).expect("answer body");
    let typed_by_phone = typed.writes.lock().expect("writes").len();
    assert!(typed_by_phone > 0, "the phone's answer types into the pane");

    // When: the desktop's generic answer op answers the same card, under its own request id.
    let replayed = crate::remote::server::agent_control_service::handle(
        &state,
        ferryx_agent_control_proto::AgentControlOp::Answer {
            session_id: session_id.to_string(),
            prompt_id: prompt_id.clone(),
            screen_revision: revision.clone(),
            answer: super::types::ReferencePromptAnswer {
                option_index: Some(0),
                option_indices: None,
                custom_text: None,
            },
            request_id: Some("desktop-r1".into()),
        },
    )
    .await
    .expect("the desktop's answer is answered from the journal");

    // Then: it gets the phone's receipt, and the pane is untouched.
    assert_eq!(
        replayed["receipt"]["requestId"], "phone-r1",
        "the journal's receipt, not this caller's id: {replayed}"
    );
    assert_eq!(replayed["receipt"], first["data"]["receipt"], "{replayed}");
    assert_eq!(
        typed.writes.lock().expect("writes").len(),
        typed_by_phone,
        "a replayed answer types nothing"
    );
    server.stop().await;
}

/// Two open occurrences that both claim the same pane, card and revision are not something the
/// read may guess between: the phone's GET refuses with a typed conflict before it records
/// anything, and the answer that follows refuses too - no receipt, no key typed, and neither
/// durable row created, closed or renumbered.
#[tokio::test]
async fn a_phone_read_and_answer_refuse_two_open_occurrences_of_one_card() {
    let root = tempfile::tempdir().expect("root");
    let home = tempfile::tempdir().expect("isolated transcript root");
    let session_id = "reference_route_two_open_occurrences";
    let screen = include_str!(
        "../../../../crates/ferryx-remote-chat/src/fixtures/claude/prompt/approval-command.screen"
    );
    let prompt_path = format!("{REFERENCE_CHAT_ROUTE_PREFIX}/{session_id}/prompt");
    let answer_path = format!("{REFERENCE_CHAT_ROUTE_PREFIX}/{session_id}/answer");

    // Given: one pane whose screen the detector reads, and the revision that screen has.
    let (typed, state, control) =
        durable_phone_pane(root.path(), home.path(), session_id, screen).await;
    let query = durable_prompt_query(&state, session_id);
    let server = ReferenceRouteServer::start(Arc::clone(&state)).await;

    // The pane's own first read is what names the card and the screen revision the route binds to;
    // asking it any other way would be a fixture guessing the digest the route computes.
    let (status, body) = server
        .request(
            "GET",
            &format!("{prompt_path}?{query}"),
            Some(&control),
            None,
        )
        .await;
    assert_eq!(status, 200, "one card reads cleanly: {body}");
    let read: serde_json::Value = serde_json::from_str(&body).expect("prompt body");
    let content = read["prompt"]["id"]
        .as_str()
        .unwrap_or_else(|| panic!("the approval card is on the pane: {read}"))
        .to_string();
    let revision = read["screenRevision"]
        .as_str()
        .expect("a screen revision")
        .to_string();

    // A second occurrence of that same card, on that same pane and revision, is already durable and
    // open: the next asking of it. Two rows now claim one pane, one content and one revision.
    //
    // The journal's transitions are blocking file I/O under a file lock, and this test runs on a
    // tokio worker: the seed goes through `run_blocking`, the same way every production transition
    // reaches the journal, instead of writing on the runtime thread.
    let services = std::sync::Arc::clone(state.machine_services.as_ref().expect("daemon journal"));
    let second = format!("{content}~1");
    let seeded = {
        let seeded_services = std::sync::Arc::clone(&services);
        let second = second.clone();
        let session = session_id.to_string();
        let question = read["prompt"]["question"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let revision = revision.clone();
        ferryx_foundation::blocking::run_blocking(move || {
            crate::agent_control::pending_input::open_observed(
                &seeded_services.workspaces.journal,
                crate::agent_control::pending_input::NewPendingInput {
                    prompt_id: second,
                    session_id: session,
                    screen_revision: revision,
                    question,
                    options: Vec::new(),
                    kind: "approval".into(),
                    needs_confirmation: false,
                },
                1_700_000_000,
            )
            .map_err(ferryx_foundation::ipc_error::IpcError::internal)
        })
        .await
    };
    seeded.expect("the second open occurrence is seeded");
    let journal = &services.workspaces.journal;
    let occurrences = [content.clone(), second.clone()];
    let before: Vec<_> = occurrences
        .iter()
        .map(|prompt_id| journal_card(&state, prompt_id))
        .collect();
    assert!(
        before.iter().all(|row| row.is_open()),
        "both occurrences are open before the ambiguous read"
    );
    assert_eq!(before[0].screen_revision, revision, "{before:?}");
    assert_eq!(before[1].screen_revision, revision, "{before:?}");

    let typed_before = typed.writes.lock().expect("writes").len();

    // When: the authenticated phone reads the card.
    let (status, body) = server
        .request(
            "GET",
            &format!("{prompt_path}?{query}"),
            Some(&control),
            None,
        )
        .await;

    // Then: the read refuses with a typed conflict instead of choosing an occurrence.
    assert_eq!(
        status, 409,
        "an ambiguous card is a conflict, not a card: {body}"
    );
    assert_eq!(error_code(&body), "REQUEST_CONFLICT", "{body}");
    assert_eq!(
        typed.writes.lock().expect("writes").len(),
        typed_before,
        "a refused read types nothing into the pane"
    );

    // And: neither durable row was created, closed or renumbered by the refused read - the exact
    // rows that were open before it are the rows that are open after it.
    for (prompt_id, previous) in occurrences.iter().zip(&before) {
        assert_eq!(
            &journal_card(&state, prompt_id),
            previous,
            "{prompt_id} is untouched by the read"
        );
    }

    // When: the phone answers one of them anyway.
    let answer = durable_answer_body(
        &state,
        session_id,
        "phone-ambiguous-r1",
        &content,
        &revision,
    );
    let (status, answered) = server
        .request("POST", &answer_path, Some(&control), Some(answer.as_str()))
        .await;

    // Then: the answer refuses with the same typed conflict, and nothing reaches the pane.
    assert_eq!(
        status, 409,
        "the answer to an ambiguous card is a conflict: {answered}"
    );
    assert_eq!(error_code(&answered), "REQUEST_CONFLICT", "{answered}");
    assert_eq!(
        typed.writes.lock().expect("writes").len(),
        typed_before,
        "a refused answer types nothing into the pane"
    );

    // And: both rows are still the rows that were open before the read - not merely open again,
    // but unchanged field for field, so no attempt, receipt, revision or owner moved. The claim
    // refused before it wrote anything, which is what leaves the rows byte-identical.
    for (prompt_id, previous) in occurrences.iter().zip(&before) {
        let row = journal_card(&state, prompt_id);
        assert!(row.is_open(), "the refused answer leaves {prompt_id} open");
        assert_eq!(
            &row, previous,
            "the refused answer leaves {prompt_id} exactly as it was"
        );
    }
    let open =
        crate::agent_control::pending_input::unresolved_ambiguous_for_session(journal, session_id)
            .expect("the journal is readable");
    assert!(
        open.is_none(),
        "neither row is left in a crash window or as an unknown outcome: {open:?}"
    );
    server.stop().await;
}

/// The phone's FIRST answer to a card nothing has read yet: the reader is the one the phone named,
/// on the pane's own OmO screen, and the answer is admitted from that same reader's reading of it.
///
/// This is the regression the reader identity was fixed for. Admission used to read the pane
/// through the generic observer, which guesses the reader from the pane's reported agent: with no
/// agent report published there is nothing to guess from, so a card the phone's own reader sees
/// perfectly well was never recorded, and the strict claim then refused a valid answer as
/// `Unrecorded` with nothing typed. The pane is a whole OmO form, which only a reader that supports
/// OmO's arms can read (`detect_card`'s `omo` and `""` arms), so an unrelated detected family
/// cannot stand in for the reader the phone named. No durable row exists when the answer arrives:
/// the id and revision are the route's own snapshot of the screen, built here so that admission
/// alone has to make the row.
#[tokio::test]
async fn a_phone_first_answer_is_admitted_by_the_reader_the_phone_named() {
    let root = tempfile::tempdir().expect("root");
    let home = tempfile::tempdir().expect("isolated transcript root");
    let session_id = "reference_route_reader_identity";
    // A whole OmO form: its question box names both questions of the call, the submit line says
    // where they stand, and OmO's own footer sits under the hint. Nothing here is a Claude card,
    // a Codex menu or any other family's screen, so only an OmO reader reads it.
    let screen = include_str!(
        "../../../../crates/ferryx-remote-chat/src/fixtures/prompt-omo/form-tabbed.screen"
    );
    let answer_path = format!("{REFERENCE_CHAT_ROUTE_PREFIX}/{session_id}/answer");

    // Given: one pane showing that form, and the daemon's own journal behind it. No agent state
    // is published for the pane, so nothing reports an agent to guess a reader from.
    let (typed, state, control) =
        durable_phone_pane(root.path(), home.path(), session_id, screen).await;
    let server = ReferenceRouteServer::start(Arc::clone(&state)).await;

    // And: the screen the route itself reconstructs from these same bytes, at the pane's geometry,
    // is one its own detector reads as an OmO card under the reader the phone names.
    let mut mirror =
        crate::remote::mirror::RemoteTerminalMirror::new(100, 30).expect("fixture mirror");
    let segment = crate::terminal::HistorySegment {
        cols: Some(100),
        rows: Some(30),
        bytes: screen.trim_end().replace('\n', "\r\n").into_bytes(),
    };
    let snapshot = super::screen::snapshot_reference_screen_segments(&mut mirror, Some(&[segment]))
        .expect("the route's own screen snapshot");
    assert!(
        snapshot.is_answerable(),
        "the fixture screen can carry an answer: {snapshot:?}"
    );
    let omo_card =
        super::prompts::detect_reference_prompt("omo", &snapshot.text).unwrap_or_else(|| {
            panic!(
                "the OmO form is a card for its own reader: {:?}",
                snapshot.text
            )
        });
    assert_eq!(omo_card.agent, "omo", "{omo_card:?}");
    assert_eq!(
        omo_card.options.len(),
        2,
        "the form shows both rows: {omo_card:?}"
    );
    // And: no other family's own reader claims this screen either. A family that nests OmO's arm
    // still yields an OmO card, which is the phone's reader and not a substitute for it.
    for other in ["claude", "codex", "omp", "pi"] {
        let card = super::prompts::detect_reference_prompt(other, &snapshot.text);
        assert!(
            card.as_ref().is_none_or(|card| card.agent == "omo"),
            "{other} reads no card of its own here: {card:?}"
        );
    }

    // And: nothing is durable for it yet - this is the first answer, not a retry of a read, so
    // admission alone has to make the row the claim then decides on.
    let services = std::sync::Arc::clone(state.machine_services.as_ref().expect("daemon journal"));
    assert!(
        crate::agent_control::pending_input::get(&services.workspaces.journal, &omo_card.id)
            .expect("the journal is readable")
            .is_none(),
        "the card is not recorded before its first answer"
    );

    // When: the phone answers the first visible option - Enter on the row the cursor is already on.
    let answer = durable_answer_body_for(
        &state,
        session_id,
        Some("omo"),
        "phone-reader-r1",
        &omo_card.id,
        &snapshot.revision,
    );
    let (status, answered) = server
        .request("POST", &answer_path, Some(&control), Some(answer.as_str()))
        .await;

    // Then: it is a real accepted answer, not a refusal that happened to type nothing.
    assert_eq!(
        status, 200,
        "the phone's reader can answer the card it read: {answered}"
    );
    let answered: serde_json::Value = serde_json::from_str(&answered).expect("answer body");
    assert_eq!(
        answered["data"]["receipt"]["requestId"], "phone-reader-r1",
        "{answered}"
    );
    assert_eq!(
        answered["data"]["receipt"]["stage"], "accepted",
        "{answered}"
    );

    // And: exactly one physical delivery - one Enter, the form's own plan for that option - so the
    // answer typed once and was not a retry replaying an older receipt.
    let writes = typed.writes.lock().expect("writes").clone();
    assert_eq!(
        writes,
        vec![b"\r".to_vec()],
        "the option's one key reached the pane once"
    );

    // And: the row the answer made is bound to this pane and screen, and holds the receipt of that
    // one delivery.
    let settled = journal_card(&state, &omo_card.id);
    assert_eq!(settled.session_id, session_id);
    assert_eq!(
        settled.screen_revision, snapshot.revision,
        "bound to the screen that was read"
    );
    assert_eq!(
        settled
            .resolution
            .and_then(|resolution| resolution.receipt)
            .map(|receipt| receipt.request_id),
        Some("phone-reader-r1".to_string()),
        "the journal keeps the receipt of the delivery the reader's answer produced"
    );
    server.stop().await;
}

/// The phone reads a multiple choice and answers it with two picks: the card is recorded like any
/// other, so the claim finds it and the picks and the submit key reach the pane.
#[tokio::test]
async fn a_phone_answers_a_multiple_choice_card() {
    let root = tempfile::tempdir().expect("root");
    let home = tempfile::tempdir().expect("isolated transcript root");
    let session_id = "reference_route_multiple_choice";
    let screen = "Question\n\
        ────────────────────────────────────────\n\
        Question 2/2: Which toppings?\n\
        > 1. [ ] Nuts\n  2. [ ] Honey\n  3. [ ] Milk\n  4. Write-in...\n\n  \
        ↑/↓ Navigate · ← Back · space Toggle · enter Submit All · esc Skip\n\
        esc to cancel          Gemini Neon · xhigh · ⚑ 1 needs you\n";
    let (typed, state, control) =
        durable_phone_pane(root.path(), home.path(), session_id, screen).await;
    let server = ReferenceRouteServer::start(Arc::clone(&state)).await;

    let query = durable_prompt_query(&state, session_id)
        .replace("registryId=claude", "registryId=antigravity");
    let (status, read) = server
        .request(
            "GET",
            &format!("{REFERENCE_CHAT_ROUTE_PREFIX}/{session_id}/prompt?{query}"),
            Some(&control),
            None,
        )
        .await;
    assert_eq!(status, 200, "{read}");
    let read: serde_json::Value = serde_json::from_str(&read).expect("prompt body");
    assert_eq!(read["prompt"]["multiSelect"], true, "{read}");

    let body = durable_answer_body_for(
        &state,
        session_id,
        Some("antigravity"),
        "phone-multi-r1",
        read["prompt"]["id"].as_str().expect("card id"),
        read["screenRevision"].as_str().expect("revision"),
    )
    .replace("\"optionIndex\":0", "\"optionIndices\":[0,2]");
    let (status, answered) = server
        .request(
            "POST",
            &format!("{REFERENCE_CHAT_ROUTE_PREFIX}/{session_id}/answer"),
            Some(&control),
            Some(body.as_str()),
        )
        .await;
    assert_eq!(status, 200, "{answered}");
    assert_eq!(
        typed.writes.lock().expect("writes").clone(),
        vec![b"1".to_vec(), b"3".to_vec(), b"\r".to_vec()]
    );
    server.stop().await;
}

/// The phone's first POST to a pane herdr reads as `claude` - or as nothing at all, the same rule:
/// what makes the form OmO's is the provider's own wait, not the form's text.
///
/// `omo_form_is_trusted` reads such a pane's form only while that pane is `blocked`, and the
/// session service words a provider `blocked`/`waiting` as `waiting`, so the prompt-session adapter
/// owes the detector that translation. Without it the same screen is nobody's card, admission
/// records nothing, and the claim refuses the answer as `Unrecorded` with nothing typed. The
/// refusal half proves a printed form is not enough; the acceptance half proves a real provider
/// wait is, and that it carries through the route's own screen read, its own admission and its own
/// one-Enter writer.
#[tokio::test]
async fn a_phone_first_answer_on_a_claude_pane_needs_the_provider_wait_not_the_printed_form() {
    let root = tempfile::tempdir().expect("root");
    let home = tempfile::tempdir().expect("isolated transcript root");
    let session_id = "reference_route_provider_wait";
    let screen = include_str!(
        "../../../../crates/ferryx-remote-chat/src/fixtures/prompt-omo/form-tabbed.screen"
    );
    let answer_path = format!("{REFERENCE_CHAT_ROUTE_PREFIX}/{session_id}/answer");

    let (typed, state, control) =
        durable_phone_pane(root.path(), home.path(), session_id, screen).await;
    let server = ReferenceRouteServer::start(Arc::clone(&state)).await;

    // And: the card is read at the pane's own 100x30 geometry, from the bytes the stub holds.
    let mut mirror =
        crate::remote::mirror::RemoteTerminalMirror::new(100, 30).expect("fixture mirror");
    let segment = crate::terminal::HistorySegment {
        cols: Some(100),
        rows: Some(30),
        bytes: screen.trim_end().replace('\n', "\r\n").into_bytes(),
    };
    let snapshot = super::screen::snapshot_reference_screen_segments(&mut mirror, Some(&[segment]))
        .expect("the route's own screen snapshot");
    assert!(
        snapshot.is_answerable(),
        "the fixture screen can carry an answer: {snapshot:?}"
    );
    assert!(
        crate::remote::reference_chat::prompt_omo::omo_form_on_screen(&snapshot.text),
        "the fixture carries OmO's form marker: {:?}",
        snapshot.text
    );
    for reader in ["claude", ""] {
        let printed = super::prompts::detect_reference_prompt(reader, &snapshot.text);
        assert!(
            printed.is_none(),
            "{reader:?} reads a printed form only once the provider waits: {printed:?}"
        );
    }
    // And: the id the phone answers under is the one OmO's own reader computes for this screen, so
    // both halves below answer one card rather than two.
    let omo_card = super::prompts::detect_reference_prompt("omo", &snapshot.text)
        .expect("OmO's own reader sees the form");
    assert_eq!(omo_card.options.len(), 2, "{omo_card:?}");
    // And: nothing durable exists for it. This is the first POST, not a retry of a read, so only
    // admission can write the row the claim then decides on.
    assert!(
        crate::agent_control::pending_input::get(
            &state
                .machine_services
                .as_ref()
                .expect("daemon journal")
                .workspaces
                .journal,
            &omo_card.id,
        )
        .expect("the journal is readable")
        .is_none(),
        "the card is not recorded before its first answer"
    );

    // When: the phone sends that answer - the real envelope of a client that does not know the
    // pane's agent, carrying no reader and no provider session at all - first while the pane
    // publishes no state, then while it publishes a wait no program produced. Both words are the
    // daemon's to classify, and neither is the program's own wait.
    let observed = crate::daemon::protocol::AgentStateOrigin::ProcessObserved;
    for (request_id, published) in [
        ("phone-wait-r1", None),
        ("phone-wait-daemon", Some(("waiting", observed))),
    ] {
        if let Some((word, origin)) = published {
            crate::daemon::session_service::daemon_sessions(
                state
                    .machine_services
                    .as_ref()
                    .expect("daemon journal")
                    .sessions
                    .as_ref(),
            )
            .publish_agent_state_for_test(crate::daemon::agent_state::AgentState {
                session_id: session_id.to_string(),
                state: word.into(),
                agent: None,
                provider_session: None,
                detail: None,
                origin,
                outcome: None,
                kind: None,
            });
        }
        let answer = durable_answer_body_for(
            &state,
            session_id,
            None,
            request_id,
            &omo_card.id,
            &snapshot.revision,
        );
        let sent: serde_json::Value = serde_json::from_str(&answer).expect("the phone's envelope");
        let mut keys: Vec<&str> = sent
            .as_object()
            .expect("an envelope object")
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            ["params", "requestId", "target"],
            "no reader and no provider hint: {sent}"
        );
        let (status, refused) = server
            .request("POST", &answer_path, Some(&control), Some(answer.as_str()))
            .await;

        // Then: with no trusted status and no ask of the session's own, the claim refuses it, and
        // the refusal is the claim's own: nothing was ever admitted to write against.
        assert_eq!(
            status, 409,
            "{request_id} answers an untrusted form: {refused}"
        );
        assert_eq!(error_code(&refused), "REQUEST_CONFLICT", "{refused}");
        assert!(
            typed.writes.lock().expect("writes").is_empty(),
            "{request_id} typed nothing into the pane"
        );
        assert!(
            crate::agent_control::pending_input::get(
                &state
                    .machine_services
                    .as_ref()
                    .expect("daemon journal")
                    .workspaces
                    .journal,
                &omo_card.id,
            )
            .expect("the journal is readable")
            .is_none(),
            "{request_id} wrote no durable row"
        );
    }

    // When: the program in that pane reports its own wait, scoped to this session - the provider
    // origin, the only evidence `omo_form_is_trusted` takes.
    crate::daemon::session_service::daemon_sessions(
        state
            .machine_services
            .as_ref()
            .expect("daemon journal")
            .sessions
            .as_ref(),
    )
    .publish_agent_state_for_test(crate::daemon::agent_state::AgentState {
        session_id: session_id.to_string(),
        state: "blocked".into(),
        agent: None,
        provider_session: None,
        detail: None,
        origin: crate::daemon::protocol::AgentStateOrigin::Agent,
        outcome: None,
        kind: None,
    });

    // And: the same answer, under its own request id.
    let answer = durable_answer_body_for(
        &state,
        session_id,
        None,
        "phone-wait-r2",
        &omo_card.id,
        &snapshot.revision,
    );
    let (status, answered) = server
        .request("POST", &answer_path, Some(&control), Some(answer.as_str()))
        .await;

    // Then: it is a real accepted answer, and the provider's wait is what admitted it.
    assert_eq!(
        status, 200,
        "the provider's own wait makes the form OmO's: {answered}"
    );
    let answered: serde_json::Value = serde_json::from_str(&answered).expect("answer body");
    assert_eq!(
        answered["data"]["receipt"]["requestId"], "phone-wait-r2",
        "{answered}"
    );
    assert_eq!(
        answered["data"]["receipt"]["stage"], "accepted",
        "{answered}"
    );

    // And: exactly one physical delivery - the cursor row's own Enter, typed once.
    let writes = typed.writes.lock().expect("writes").clone();
    assert_eq!(
        writes,
        vec![b"\r".to_vec()],
        "the option's one key reached the pane once"
    );

    // And: the row the answer made is this pane's, bound to the screen that was read, and holds
    // that one delivery's receipt.
    let settled = journal_card(&state, &omo_card.id);
    assert_eq!(settled.session_id, session_id);
    assert_eq!(
        settled.screen_revision, snapshot.revision,
        "bound to the screen that was read"
    );
    assert_eq!(
        settled
            .resolution
            .and_then(|resolution| resolution.receipt)
            .map(|receipt| receipt.request_id),
        Some("phone-wait-r2".to_string()),
        "the journal keeps the receipt of the delivery the provider's wait admitted"
    );
    server.stop().await;
}

#[tokio::test]
async fn reference_chat_image_route_decodes_claude_image_and_caps_at_10mib() {
    use base64::Engine as _;

    let fixture = fixture().await;
    let home = fixture._root.path().join("image-home");
    let provider_session_id = "4f0a1c2e-9d3b-4a7c-8e11-2b6f7c0d9a10";
    let store_path = home
        .join(".claude/projects/-project")
        .join(format!("{provider_session_id}.jsonl"));
    std::fs::create_dir_all(store_path.parent().unwrap()).expect("claude store dir");

    let small_png = b"\x89PNG\r\n\x1a\n";
    let small_b64 = base64::engine::general_purpose::STANDARD.encode(small_png);
    let oversized_bytes =
        vec![0x42u8; crate::scoped_contracts::ATTACHMENT_MAX_FILE_BYTES as usize + 16];
    let oversized_b64 = base64::engine::general_purpose::STANDARD.encode(&oversized_bytes);
    let jsonl = format!(
        concat!(
            r#"{{"type":"user","uuid":"u-small","message":{{"role":"user","content":[{{"type":"image","source":{{"type":"base64","media_type":"image/png","data":"{small}"}}}}]}}}}"#,
            "\n",
            r#"{{"type":"user","uuid":"u-huge","message":{{"role":"user","content":[{{"type":"image","source":{{"type":"base64","media_type":"image/png","data":"{huge}"}}}}]}}}}"#,
            "\n"
        ),
        small = small_b64,
        huge = oversized_b64
    );
    std::fs::write(&store_path, jsonl).expect("write claude fixture");
    *fixture.state.agent_history_home.write() = Some(home);

    let ok_query = fixture.read_query(
        "claude",
        &fixture.daemon_epoch,
        &reference_files::reference_host_id(),
        &[
            ("providerSessionId", provider_session_id.to_string()),
            ("ref", "u-small:0".to_string()),
        ],
    );
    let (status, body) = fixture
        .server
        .request(
            "GET",
            &format!("{}?{ok_query}", fixture.route("image")),
            Some(&fixture.control),
            None,
        )
        .await;
    assert_eq!(status, 200, "{body}");
    let decoded: serde_json::Value = serde_json::from_str(&body).expect("image json");
    assert_eq!(decoded["mediaType"], "image/png");
    assert_eq!(decoded["contentBase64"], small_b64);
    assert_eq!(decoded["byteLength"], small_png.len());

    let huge_query = fixture.read_query(
        "claude",
        &fixture.daemon_epoch,
        &reference_files::reference_host_id(),
        &[
            ("providerSessionId", provider_session_id.to_string()),
            ("ref", "u-huge:0".to_string()),
        ],
    );
    let (status, body) = fixture
        .server
        .request(
            "GET",
            &format!("{}?{huge_query}", fixture.route("image")),
            Some(&fixture.control),
            None,
        )
        .await;
    assert_eq!(status, 413, "{body}");
    assert!(body.contains("PAYLOAD_TOO_LARGE"), "{body}");

    let missing_query = fixture.read_query(
        "claude",
        &fixture.daemon_epoch,
        &reference_files::reference_host_id(),
        &[
            ("providerSessionId", provider_session_id.to_string()),
            ("ref", "u-small:9".to_string()),
        ],
    );
    let (status, body) = fixture
        .server
        .request(
            "GET",
            &format!("{}?{missing_query}", fixture.route("image")),
            Some(&fixture.control),
            None,
        )
        .await;
    assert_eq!(status, 404, "{body}");
    assert!(body.contains("NOT_FOUND"), "{body}");

    fixture.server.stop().await;
}

#[tokio::test]
async fn reference_chat_workspace_files_route_searches_and_bounds_results() {
    let fixture = fixture().await;
    let worktree = fixture.worktree().await;
    std::fs::create_dir_all(worktree.join("src")).expect("src");
    std::fs::create_dir_all(worktree.join("domain")).expect("domain");
    std::fs::create_dir_all(worktree.join("node_modules/pkg")).expect("node_modules");
    std::fs::create_dir_all(worktree.join(".ferryx-worktrees/w1")).expect("worktrees");
    std::fs::create_dir_all(worktree.join("target/debug")).expect("target");
    std::fs::write(worktree.join("src/main.rs"), b"fn main() {}").expect("main.rs");
    std::fs::write(worktree.join("src/lib.rs"), b"").expect("lib.rs");
    std::fs::write(worktree.join("domain/main_test.rs"), b"").expect("main_test.rs");
    std::fs::write(worktree.join("domain/foo_main.rs"), b"").expect("foo_main.rs");
    std::fs::write(worktree.join("node_modules/pkg/main.js"), b"").expect("ignored nm");
    std::fs::write(worktree.join(".ferryx-worktrees/w1/main.rs"), b"").expect("ignored wt");
    std::fs::write(worktree.join("target/debug/main.bin"), b"").expect("ignored target");

    let query = format!(
        "hostId={}&ownerId={}&epoch={}&backendSessionId={}&q=MAIN&limit=2",
        reference_files::reference_host_id(),
        fixture.state.reference_owner_id,
        fixture.daemon_epoch,
        fixture.session_id,
    );
    let (status, body) = fixture
        .server
        .request(
            "GET",
            &format!("{}?{query}", fixture.route("workspace-files")),
            Some(&fixture.control),
            None,
        )
        .await;
    assert_eq!(status, 200, "{body}");
    let parsed: serde_json::Value = serde_json::from_str(&body).expect("files json");
    assert_eq!(
        parsed["files"],
        serde_json::json!(["src/main.rs", "domain/main_test.rs"])
    );

    // Limit is capped at 40 even when a larger value is requested.
    for index in 0..50 {
        std::fs::write(worktree.join(format!("src/item_{index:02}.rs")), b"").expect("item");
    }
    let capped = crate::remote::server::search_workspace_files(&worktree, "", 200);
    assert_eq!(capped.len(), 40);
    assert!(capped.iter().all(|path| !path.contains("node_modules")));
    assert!(capped
        .iter()
        .all(|path| !path.contains(".ferryx-worktrees")));
    assert!(capped.iter().all(|path| !path.contains("target/")));

    fixture.server.stop().await;
}

#[tokio::test]
async fn reference_chat_prompt_resolve_route_dismisses_ambiguous_prompt() {
    let fixture = fixture().await;
    let journal = &fixture
        .state
        .machine_services
        .as_ref()
        .expect("machine services")
        .workspaces
        .journal;
    let prompt_id = "ambiguous-prompt-1";
    let screen_revision = "rev-42";
    crate::agent_control::pending_input::open_observed(
        journal,
        crate::agent_control::pending_input::NewPendingInput {
            prompt_id: prompt_id.into(),
            session_id: fixture.session_id.clone(),
            screen_revision: screen_revision.into(),
            question: "Proceed?".into(),
            options: vec![crate::agent_control::pending_input::PendingInputOption {
                key: "1".into(),
                label: "Yes".into(),
            }],
            kind: "approval".into(),
            needs_confirmation: false,
        },
        1_000,
    )
    .expect("open observed prompt");
    crate::agent_control::pending_input::claim(
        journal,
        prompt_id,
        &fixture.session_id,
        "req-claim-1",
        &serde_json::json!({ "optionIndex": 0 }),
        1_001,
    )
    .expect("claim prompt into crash window");

    let (status, body) = fixture
        .server
        .request(
            "POST",
            &fixture.route("prompt/resolve"),
            Some(&fixture.control),
            Some(&fixture.mutation(
                &uuid::Uuid::new_v4().to_string(),
                serde_json::json!({
                    "promptId": prompt_id,
                    "screenRevision": screen_revision,
                }),
            )),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    let parsed: serde_json::Value = serde_json::from_str(&body).expect("resolve json");
    assert_eq!(parsed, serde_json::json!({ "ok": true }));

    // Repeating the dismiss against the same screenRevision is idempotent (200 ok).
    let (status, body) = fixture
        .server
        .request(
            "POST",
            &fixture.route("prompt/resolve"),
            Some(&fixture.control),
            Some(&fixture.mutation(
                &uuid::Uuid::new_v4().to_string(),
                serde_json::json!({
                    "promptId": prompt_id,
                    "screenRevision": screen_revision,
                }),
            )),
        )
        .await;
    assert_eq!(status, 200, "{body}");

    // A resolve with a mismatched screenRevision returns 409 REQUEST_CONFLICT.
    let (status, body) = fixture
        .server
        .request(
            "POST",
            &fixture.route("prompt/resolve"),
            Some(&fixture.control),
            Some(&fixture.mutation(
                &uuid::Uuid::new_v4().to_string(),
                serde_json::json!({
                    "promptId": prompt_id,
                    "screenRevision": "rev-stale",
                }),
            )),
        )
        .await;
    assert_eq!(status, 409, "{body}");
    assert!(body.contains("REQUEST_CONFLICT"), "{body}");

    fixture.server.stop().await;
}

#[tokio::test]
async fn plain_shell_submit_guard_refuses_shell_and_allows_detected_agent() {
    let fixture = fixture().await;

    // Plain shell with no registryId and no detected agent is refused.
    let (status, body) = fixture
        .server
        .request(
            "POST",
            &fixture.route("submit"),
            Some(&fixture.control),
            Some(&fixture.mutation(
                &uuid::Uuid::new_v4().to_string(),
                serde_json::json!({ "text": "hello", "origin": "chat" }),
            )),
        )
        .await;
    assert_eq!(status, 422, "{body}");
    assert!(body.contains("UNSUPPORTED"), "{body}");

    // Once the daemon detects an agent on the session, submit without explicit registryId succeeds.
    crate::daemon::session_service::daemon_sessions(
        fixture
            .state
            .machine_services
            .as_ref()
            .expect("machine services")
            .sessions
            .as_ref(),
    )
    .publish_agent_state_for_test(crate::daemon::agent_state::AgentState {
        session_id: fixture.session_id.clone(),
        state: "idle".into(),
        agent: Some("droid".into()),
        provider_session: None,
        detail: None,
        origin: crate::daemon::protocol::AgentStateOrigin::Agent,
        outcome: None,
        kind: None,
    });
    let (status, body) = fixture
        .server
        .request(
            "POST",
            &fixture.route("submit"),
            Some(&fixture.control),
            Some(&fixture.mutation(
                &uuid::Uuid::new_v4().to_string(),
                serde_json::json!({ "text": "hello", "origin": "chat" }),
            )),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("\"stage\":\"accepted\""), "{body}");

    // Once the agent leaves the pane back to a plain shell, submit is refused again.
    crate::daemon::session_service::daemon_sessions(
        fixture
            .state
            .machine_services
            .as_ref()
            .expect("machine services")
            .sessions
            .as_ref(),
    )
    .publish_agent_state_for_test(crate::daemon::agent_state::AgentState {
        session_id: fixture.session_id.clone(),
        state: "idle".into(),
        agent: None,
        provider_session: None,
        detail: None,
        origin: crate::daemon::protocol::AgentStateOrigin::ProcessReleased,
        outcome: None,
        kind: None,
    });
    let (status, body) = fixture
        .server
        .request(
            "POST",
            &fixture.route("submit"),
            Some(&fixture.control),
            Some(&fixture.submit_mutation(
                &uuid::Uuid::new_v4().to_string(),
                serde_json::json!({ "text": "hello", "origin": "chat" }),
            )),
        )
        .await;
    assert_eq!(status, 422, "{body}");
    assert!(body.contains("UNSUPPORTED"), "{body}");

    fixture.server.stop().await;
}
