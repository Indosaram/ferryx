//! A hub restart over role panes a previous hub left running (E2E-9): in a process that has not
//! served its control socket yet, as a freshly started daemon, taking over the panes' guards
//! serves it first, so a live pane's guard is renewed, and a pane whose guard cannot be renewed
//! is restarted under a new guard instead of running unguarded. Its own process: the control
//! socket is served once per process.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use ferryx_hub_supervisor::supervisor::command_guard::pane;
use ferryx_hub_supervisor::supervisor::core_tools::Registry;
use ferryx_hub_supervisor::supervisor::pane_host::tests::{plain_launch, FakeHost};
use ferryx_hub_supervisor::supervisor::pane_host::{GuardContext, PaneHost as _, PaneLauncher};
use ferryx_hub_supervisor::supervisor::pane_session::{
    NewSession, PaneSessions, SessionChoice, SessionKind, DEFAULT_AGENT,
};
use ferryx_hub_supervisor::supervisor::pane_tools::{self, PaneTools, PaneWorkTools};
use ferryx_hub_supervisor::supervisor::work_router::{WorkScopeKind, WorkToolRouter};
use ferryx_hub_supervisor::supervisor::SupervisorRuntime;

const NAME: &str = "a_restarted_hub_leaves_no_role_pane_without_a_renewed_guard";

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // What `cargo test` and nextest ask of a test program.
    if args.iter().any(|arg| arg == "--list") {
        if !args.iter().any(|arg| arg == "--ignored") {
            println!("{NAME}: test");
        }
        return;
    }
    // Short, so that the socket's path fits a unix address.
    let root = if cfg!(unix) {
        PathBuf::from("/tmp")
    } else {
        std::env::temp_dir()
    };
    let home = root.join(format!(
        "pr-{}",
        &uuid::Uuid::new_v4().simple().to_string()[..8]
    ));
    std::fs::create_dir_all(&home).unwrap();
    // Set while this is the only thread.
    std::env::set_var("HOME", &home);
    std::env::set_var("USERPROFILE", &home);
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(scenario(&home));
    std::fs::remove_dir_all(&home).unwrap();
    println!("test {NAME} ... ok");
}

async fn scenario(home: &Path) {
    let pool = ferryx_hub::storage::memory().await.unwrap();
    let runtime = SupervisorRuntime::new();
    let registry: &'static Registry = Box::leak(Box::default());
    let mut router = WorkToolRouter::default();
    router.register(
        WorkScopeKind::PaneSession,
        Arc::new(PaneWorkTools::new(pool.clone(), Arc::clone(&runtime))),
    );
    registry.install(Arc::new(router));
    let tools = PaneTools::new(
        pool.clone(),
        Arc::clone(&runtime),
        registry,
        home.join("tools"),
    );
    let (tools, _) = pane_tools::install(tools).await.unwrap();
    let host = Arc::new(FakeHost::default());
    // The daemon's launcher, not the test fixture's: nothing here serves a control socket.
    let launcher = Arc::new(PaneLauncher::new(
        Arc::clone(&host) as Arc<dyn ferryx_hub_supervisor::supervisor::pane_host::PaneHost>,
        GuardContext {
            pool: pool.clone(),
            state_dir: home.join("command-guard"),
            search_path: std::env::var_os("PATH").unwrap_or_default(),
        },
    ));
    let sessions = Arc::new(PaneSessions::new(
        pool.clone(),
        runtime,
        Arc::clone(&launcher),
        tools,
        home.join("data"),
        "desktop:owner:default".to_owned(),
    ));
    let cwd = home.to_string_lossy().into_owned();
    let open = |session: &str| NewSession {
        session: session.to_owned(),
        kind: SessionKind::Channel,
        address: Some(format!("address:{session}")),
        title: session.to_owned(),
        cwd: cwd.clone(),
        choice: SessionChoice::agent(DEFAULT_AGENT),
    };
    // The previous hub's panes: one whose guard is still registered, one whose guard ended.
    let previous = |request: &str| {
        let host = Arc::clone(&host);
        let launch = plain_launch(request);
        async move { host.launch(&launch).await.unwrap().session_id }
    };
    let kept_pane = previous("previous-kept").await;
    let ended_pane = previous("previous-ended").await;
    let ended_guard = "pane-previous-ended";
    pane::drop_pane(ended_guard);
    for (session, pane_id, guard) in [
        ("channel:kept", &kept_pane, "pane-previous-kept"),
        ("channel:ended", &ended_pane, ended_guard),
    ] {
        sessions.open(open(session)).await.unwrap();
        sqlx::query(
            "UPDATE supervisor_pane_sessions SET pane = ?, guard = ?, state = 'live' WHERE session = ?",
        )
        .bind(pane_id)
        .bind(guard)
        .bind(session)
        .execute(&pool)
        .await
        .unwrap();
    }

    ferryx_hub_runtime::hub_runtime::guard_role_panes(&sessions).await;

    let rows = sessions.list().await.unwrap();
    let row = |session: &str| rows.iter().find(|row| row.session == session).unwrap();
    assert_eq!(
        row("channel:kept").pane.as_deref(),
        Some(kept_pane.as_str()),
        "a live pane whose guard was renewed keeps running"
    );
    let restarted = row("channel:ended")
        .pane
        .clone()
        .expect("the pane runs again");
    assert_ne!(
        restarted, ended_pane,
        "a pane without a renewed guard is restarted"
    );
    assert!(
        host.state().closed.contains(&ended_pane),
        "{:?}",
        host.state().closed
    );
    assert!(!host.state().closed.contains(&kept_pane));
    let relaunched = host
        .state()
        .launches
        .last()
        .cloned()
        .expect("the restart launched a pane");
    assert!(
        relaunched.env.contains_key("FERRYX_GUARD_RUN"),
        "the restarted pane runs under a new guard"
    );
    assert!(
        launcher.renew_all().await.is_empty(),
        "every pane this hub holds has a guard it can renew"
    );
}
