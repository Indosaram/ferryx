//! Thin `src-tauri` re-export over [`ferryx_cli::browser_mcp::mcp`], keeping only the
//! Tauri-mock `through_policy` integration test suite.

pub use ferryx_cli::browser_mcp::mcp::*;

/// The MCP adapter against the real browser CLI server: calls are admitted by the same
/// controller authority as `ferryx browser <cmd>`, and a revoked controller is refused.
#[cfg(all(
    test,
    feature = "desktop",
    any(target_os = "windows", target_os = "macos", target_os = "linux")
))]
mod through_policy {
    use super::handle;
    use crate::browser::agent::authority::AuthorityState;
    use crate::browser::agent::pipe::Transport;
    use crate::browser::agent::service::with_state_for_test;
    use crate::browser::agent::wire::{AgentRequest, AgentResponse};
    use crate::browser::agent::{ApprovalResolution, ControllerId, GrantScope};
    use crate::browser::{BrowserManager, BrowserProfileId, CreateBrowserRequest};
    use crate::ipc::browser_cli::{BrowserCliRequest, BrowserCliResponse, ControllerAuth};
    use serde_json::{json, Value};
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::time::Instant;

    const SECRET: &str = "0123456789abcdef0123456789abcdef0123456789abcdef";
    const ORIGIN: &str = "https://mcp-policy.test";

    async fn exchange(transport: &impl Transport, message: Value) -> Value {
        handle(transport, Ok(message))
            .await
            .expect("a request gets a response")
    }

    fn call(id: u64, name: &str, arguments: Value) -> Value {
        json!({ "jsonrpc": "2.0", "id": id, "method": "tools/call", "params": { "name": name, "arguments": arguments } })
    }

    struct ServerTransport {
        endpoint: PathBuf,
        auth: Option<ControllerAuth>,
    }

    impl Transport for ServerTransport {
        async fn browser(&self, request: BrowserCliRequest) -> Result<BrowserCliResponse, String> {
            crate::ipc::browser_cli::send_browser_cli_request_for_test(
                request,
                &self.endpoint,
                self.auth.clone(),
            )
            .await
            .map_err(|error| error.to_string())
        }

        async fn agent(&self, _request: AgentRequest) -> Result<AgentResponse, String> {
            Err("the controller sub-protocol is not exercised here".into())
        }

        fn screenshot_path(&self) -> Result<String, String> {
            Err("screenshots are not exercised here".into())
        }
    }

    fn pair(state: &mut AuthorityState) -> ControllerId {
        let now = Instant::now();
        let id = ControllerId::generate();
        let pairing = state
            .request_pairing(id, "mcp-policy", SECRET, now)
            .expect("pairing request");
        state
            .resolve(pairing, ApprovalResolution::ApproveOnce, now)
            .expect("pairing approved");
        id
    }

    fn grant(state: &mut AuthorityState, id: ControllerId, scopes: &[GrantScope]) {
        let now = Instant::now();
        let pending = state
            .request_origin_grant(id, ORIGIN, scopes, now)
            .expect("grant request");
        state
            .resolve(pending, ApprovalResolution::ApproveOnce, now)
            .expect("grant approved");
    }

    fn tool_code(response: &Value) -> Option<&str> {
        response["result"]["structuredContent"]["code"].as_str()
    }

    /// Eval and read are refused with the typed code until the origin grants them, a read
    /// grant does not cover eval, and an explicit lease is claimed, fenced and released
    /// through the same CLI authority.
    #[tokio::test]
    async fn mcp_eval_and_read_need_their_origin_grant_and_a_lease_round_trips() {
        let app = tauri::test::mock_builder()
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .expect("mock app");
        let manager = Arc::new(BrowserManager::new());
        let session = manager
            .register_session(CreateBrowserRequest {
                browser_id: None,
                workspace_id: Some("mcp-read-lease".into()),
                worktree_path: None,
                url: format!("{ORIGIN}/article"),
                profile: Some(BrowserProfileId::Default),
                zoom_factor: None,
                bounds: None,
                visible: Some(true),
            })
            .expect("register session");
        let temp_dir = tempfile::tempdir().expect("tempdir");
        let endpoint = temp_dir.path().join("browser.sock");
        crate::ipc::browser_cli::start_browser_cli_server_for_test(
            app.handle().clone(),
            Arc::clone(&manager),
            &endpoint,
        )
        .expect("start browser CLI server");
        let id = with_state_for_test(pair);
        let controller = ServerTransport {
            endpoint,
            auth: Some(ControllerAuth {
                id: id.to_string(),
                secret: SECRET.into(),
            }),
        };
        let tab = session.browser_id;
        let eval = || call(1, "browser_eval", json!({ "tab_id": tab, "script": "1" }));
        let read = || call(2, "browser_read", json!({ "tab_id": tab }));
        let forbidden = Some("BROWSER_FORBIDDEN");

        // Ungranted: eval and read are refused by the authority, not reported as success.
        for request in [eval(), read()] {
            let refused = exchange(&controller, request).await;
            assert_eq!(refused["result"]["isError"], true, "{refused}");
            assert_eq!(tool_code(&refused), forbidden, "{refused}");
        }

        // A read grant admits read (it then runs at the page) but never eval.
        with_state_for_test(|state| grant(state, id, &[GrantScope::Read]));
        let admitted = exchange(&controller, read()).await;
        for refusal in ["BROWSER_FORBIDDEN", "BROWSER_CONTROLLER_REVOKED"] {
            assert_ne!(tool_code(&admitted), Some(refusal), "{admitted}");
        }
        let still_refused = exchange(&controller, eval()).await;
        assert_eq!(tool_code(&still_refused), forbidden, "{still_refused}");

        // The explicit lease: claim answers the epoch, release with it ends the lease, and
        // a second release is the typed stale-lease refusal rather than a fabricated success.
        let lease = call(3, "browser_lease", json!({ "tab_id": tab }));
        let leased = exchange(&controller, lease).await;
        assert_eq!(leased["result"]["isError"], false, "{leased}");
        let content = &leased["result"]["structuredContent"];
        assert_eq!(content["type"], "tabLeaseAcquired", "{leased}");
        assert_eq!(content["browserId"], json!(tab), "{leased}");
        let epoch = content["leaseEpoch"].as_u64().expect("lease epoch");
        let arguments = json!({ "tab_id": tab, "lease_epoch": epoch });
        let release = || call(4, "browser_lease_release", arguments.clone());
        let released = exchange(&controller, release()).await;
        let content = &released["result"]["structuredContent"];
        assert_eq!(released["result"]["isError"], false, "{released}");
        assert_eq!(content["type"], "tabLeaseReleased", "{released}");
        let again = exchange(&controller, release()).await;
        assert_eq!(again["result"]["isError"], true, "{again}");
        let stale = Some("BROWSER_STALE_LEASE");
        assert_eq!(tool_code(&again), stale, "{again}");
    }

    fn suspended_tab(browser_id: &str) -> crate::browser::SuspendedBrowser {
        crate::browser::SuspendedBrowser {
            browser_id: browser_id.into(),
            url: format!("{ORIGIN}/restored"),
            title: Some("Restored".into()),
            workspace_id: Some("mcp-restored".into()),
            worktree_path: None,
            profile: Some(BrowserProfileId::Default),
            zoom_factor: None,
        }
    }

    fn listed_tab(response: &Value, browser_id: &str) -> Vec<Value> {
        response["result"]["structuredContent"]["sessions"]
            .as_array()
            .expect("sessions")
            .iter()
            .filter(|session| session["browserId"] == browser_id)
            .cloned()
            .collect()
    }

    /// A tab the app restored without a session (off screen at launch, or unloaded) is
    /// listed with `suspended`, and a lease on it goes to restoring its session rather than
    /// answering that the tab does not exist. This mock app has no host window, so the
    /// create fails: the lease is given back and the tab stays listed as suspended.
    #[tokio::test]
    async fn mcp_lists_a_suspended_tab_and_a_lease_tries_to_restore_it() {
        let app = tauri::test::mock_builder()
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .expect("mock app");
        let manager = Arc::new(BrowserManager::new());
        let tab = "restored-tab-45";
        manager.set_suspended(vec![suspended_tab(tab)]);
        let temp_dir = tempfile::tempdir().expect("tempdir");
        let endpoint = temp_dir.path().join("browser.sock");
        crate::ipc::browser_cli::start_browser_cli_server_for_test(
            app.handle().clone(),
            Arc::clone(&manager),
            &endpoint,
        )
        .expect("start browser CLI server");
        let controller = |id: ControllerId| ServerTransport {
            endpoint: endpoint.clone(),
            auth: Some(ControllerAuth {
                id: id.to_string(),
                secret: SECRET.into(),
            }),
        };
        let first = with_state_for_test(pair);
        let second = with_state_for_test(pair);
        with_state_for_test(|state| {
            grant(state, first, &[GrantScope::Read]);
            grant(state, second, &[GrantScope::Read]);
        });

        let listed = exchange(&controller(first), call(1, "browser_list", json!({}))).await;
        let entries = listed_tab(&listed, tab);
        assert_eq!(entries.len(), 1, "{listed}");
        assert_eq!(entries[0]["suspended"], true, "{listed}");
        assert_eq!(entries[0]["url"], json!(format!("{ORIGIN}/restored")));

        for id in [first, second] {
            let lease = call(2, "browser_lease", json!({ "tab_id": tab }));
            let leased = exchange(&controller(id), lease).await;
            assert_eq!(leased["result"]["isError"], true, "{leased}");
            // Not BROWSER_DRIVER_BUSY for the second controller: the first gave it back.
            assert_eq!(
                tool_code(&leased),
                Some("BROWSER_CREATE_FAILED"),
                "{leased}"
            );
        }
        assert!(manager.get_state(tab).is_err(), "no session was left");
        let relisted = exchange(&controller(first), call(3, "browser_list", json!({}))).await;
        assert_eq!(
            listed_tab(&relisted, tab)[0]["suspended"],
            true,
            "{relisted}"
        );
    }

    /// The lease claims the tab first, creates its session hidden on its own id with its
    /// URL and workspace, and answers the claimed lease; the tab is then listed as live.
    #[tokio::test]
    async fn a_lease_restores_a_suspended_tab_on_its_own_id() {
        use crate::browser::agent::service::ADMITTED_CONTROLLER;
        use crate::ipc::browser_cli::lease_suspended_tab;

        let app = tauri::test::mock_builder()
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .expect("mock app");
        let manager = Arc::new(BrowserManager::new());
        let tab = "restored-tab-45-live";
        manager.set_suspended(vec![suspended_tab(tab)]);
        let id = with_state_for_test(pair);
        let created = std::sync::Mutex::new(None);
        let create = |request: CreateBrowserRequest| {
            *created.lock().expect("created") = Some(request.clone());
            let registered = manager.register_session(request).map_err(Into::into);
            std::future::ready(registered)
        };

        let leased = ADMITTED_CONTROLLER
            .scope(
                id,
                lease_suspended_tab(app.handle(), &manager, tab, None, create),
            )
            .await;

        let BrowserCliResponse::TabLeaseAcquired { browser_id, .. } = leased else {
            panic!("lease not acquired: {leased:?}");
        };
        assert_eq!(browser_id, tab);
        let request = created.lock().expect("created").take().expect("created");
        assert_eq!(request.browser_id.as_deref(), Some(tab));
        assert_eq!(request.url, format!("{ORIGIN}/restored"));
        assert_eq!(
            request.visible,
            Some(false),
            "restored hidden, as the UI does"
        );
        assert_eq!(request.workspace_id.as_deref(), Some("mcp-restored"));
        let state = manager
            .get_state(tab)
            .expect("the lease restored the session");
        assert_eq!(state.browser_id, tab);
        let listed = manager.list_sessions_with_suspended();
        let entry = listed.iter().find(|summary| summary.browser_id == tab);
        assert!(
            !entry.expect("listed").suspended,
            "listed live once restored"
        );
    }

    #[tokio::test]
    async fn mcp_calls_are_admitted_by_controller_policy_and_refused_after_revoke() {
        let app = tauri::test::mock_builder()
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .expect("mock app");
        let manager = Arc::new(BrowserManager::new());
        let session = manager
            .register_session(CreateBrowserRequest {
                browser_id: None,
                workspace_id: Some("mcp-policy".into()),
                worktree_path: None,
                url: format!("{ORIGIN}/form"),
                profile: Some(BrowserProfileId::Default),
                zoom_factor: None,
                bounds: None,
                visible: Some(true),
            })
            .expect("register session");
        let temp_dir = tempfile::tempdir().expect("tempdir");
        let endpoint = temp_dir.path().join("browser.sock");
        crate::ipc::browser_cli::start_browser_cli_server_for_test(
            app.handle().clone(),
            Arc::clone(&manager),
            &endpoint,
        )
        .expect("start browser CLI server");

        let id = with_state_for_test(pair);
        let controller = ServerTransport {
            endpoint,
            auth: Some(ControllerAuth {
                id: id.to_string(),
                secret: SECRET.into(),
            }),
        };
        let tab = session.browser_id;

        // Policy runs: a paired controller without a grant sees no tabs and may not observe.
        let listed = exchange(&controller, call(1, "browser_list", json!({}))).await;
        assert_eq!(listed["result"]["isError"], false, "{listed}");
        let sessions = listed["result"]["structuredContent"]["sessions"]
            .as_array()
            .expect("sessions");
        assert!(
            sessions
                .iter()
                .all(|summary| summary["browserId"] != json!(tab)),
            "{listed}"
        );
        let observed = exchange(
            &controller,
            call(2, "browser_snapshot", json!({ "tab_id": tab })),
        )
        .await;
        assert_eq!(observed["result"]["isError"], true, "{observed}");
        assert_eq!(
            tool_code(&observed),
            Some("BROWSER_FORBIDDEN"),
            "{observed}"
        );

        // With an interact grant the act is admitted; it then fails at the page (the ref
        // was never observed), not at the authority.
        with_state_for_test(|state| grant(state, id, &[GrantScope::Interact]));
        let generation = manager.get_state(&tab).expect("session state").generation;
        let act = json!({ "tab_id": tab, "generation": generation, "action": { "kind": "click", "ref": "d1.1" } });
        let admitted = exchange(&controller, call(3, "browser_act", act.clone())).await;
        let admitted_code = tool_code(&admitted);
        for refusal in [
            "BROWSER_CONTROLLER_REVOKED",
            "BROWSER_FORBIDDEN",
            "BROWSER_CONTROLLER_PAIRING_REQUIRED",
        ] {
            assert_ne!(admitted_code, Some(refusal), "{admitted}");
        }

        // Revoked: every call, act included, is refused by the authority.
        assert!(with_state_for_test(
            |state| state.revoke(&id, Instant::now())
        ));
        let revoked = exchange(&controller, call(4, "browser_act", act)).await;
        assert_eq!(revoked["result"]["isError"], true, "{revoked}");
        assert_eq!(
            tool_code(&revoked),
            Some("BROWSER_CONTROLLER_REVOKED"),
            "{revoked}"
        );
        let revoked_list = exchange(&controller, call(5, "browser_list", json!({}))).await;
        assert_eq!(
            tool_code(&revoked_list),
            Some("BROWSER_CONTROLLER_REVOKED"),
            "{revoked_list}"
        );
    }
}
