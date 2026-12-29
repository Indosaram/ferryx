//! The hub's asks of an agent's own launch flags, on the real path: the hub's launch profile
//! (`pane_profile`, as `DaemonBridge::launch` sends it) translated by the daemon's own
//! `translate_launch_profile` with maho's observed capability record.
//!
//! LV-1: a pane the hub starts in a folder it made itself (the owner session's memory folder, a
//! channel's private folder) must not stop on the agent's first-run question about that folder,
//! which no phone or messenger can answer. A pane in any other folder (a worker in the owner's
//! repository) keeps the agent's own question.
//!
//! B2-2: a pane run for someone other than the owner starts with none of the owner's own agent
//! configuration beyond the login (his global MCP servers, extensions, skills); an agent that
//! cannot keep the hub's own MCP servers that way is refused, never started with his.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use ferryx_hub::supervisor::pane_host::{
    self, AgentMemory, GuardContext, PaneLaunch, PaneLauncher, PaneRole,
};
use ferryx_hub_runtime::hub_runtime::pane_profile;
use ferryx_hub_supervisor::supervisor::pane_host::tests::FakeHost;
use ferryx_hub::supervisor::orchestration::McpServer;
use ferryx_terminal_runtime::launch_startup::{
    launch_capability_for_agent, translate_launch_profile, AGENT_LAUNCH_UNSUPPORTED,
};

fn launch(cwd: &Path, role: PaneRole, memory: AgentMemory) -> PaneLaunch {
    PaneLaunch {
        launch_request: format!("trust-{}", uuid::Uuid::new_v4().simple()),
        agent: "maho".to_owned(),
        cwd: cwd.to_string_lossy().into_owned(),
        role,
        title: "trust".to_owned(),
        instructions_file: None,
        mcp_servers: Vec::new(),
        permission: None,
        env: BTreeMap::new(),
        vault: false,
        memory,
        args: Vec::new(),
        model: None,
        effort: None,
        resume: None,
        prompt: None,
    }
}

/// What the daemon starts maho with for `launch`.
fn maho_launch(launch: &PaneLaunch) -> Result<Vec<String>, &'static str> {
    let profile = pane_profile(launch).expect("a role pane has a launch profile");
    let record = launch_capability_for_agent("maho").expect("maho was probed");
    translate_launch_profile(
        "maho",
        &profile,
        Some(&record),
        Some(Path::new("/hub/mcp.json")),
    )
}

fn maho_args(launch: &PaneLaunch) -> Vec<String> {
    maho_launch(launch).expect("maho starts with this profile")
}

#[tokio::test]
async fn a_pane_in_a_folder_the_hub_made_starts_without_the_folder_question() {
    let root = tempfile::tempdir().unwrap();
    let pool = ferryx_hub::storage::memory().await.unwrap();
    let launcher = Arc::new(PaneLauncher::new(
        Arc::new(FakeHost::default()),
        GuardContext {
            pool,
            state_dir: root.path().join("command-guard"),
            search_path: std::env::var_os("PATH").unwrap_or_default(),
        },
    ));
    let role_root = launcher.role_root();
    pane_host::install(Some(launcher));

    let owner = maho_args(&launch(
        &role_root.join("owner"),
        PaneRole::Supervisor,
        AgentMemory::Owner,
    ));
    let webhook = maho_args(&launch(
        &role_root.join("channels").join("w1"),
        PaneRole::Channel,
        AgentMemory::Off,
    ));
    let worker = maho_args(&launch(
        &root.path().join("repo"),
        PaneRole::Worker,
        AgentMemory::Folder,
    ));
    pane_host::install(None);

    // `--approve`: maho's per-run trust, observed to start it in such a folder without the
    // question and to record nothing in its trust store (launch_capabilities.json, trustFolder).
    assert!(
        owner.iter().any(|arg| arg == "--approve"),
        "the owner pane in the hub's own folder starts without the folder question: {owner:?}"
    );
    // A pane for someone else starts isolated; `--no-approve` was observed to ignore the folder's
    // project files and to show no question either.
    assert!(
        webhook.iter().any(|arg| arg == "--no-approve"),
        "a webhook pane in its private folder starts without the folder question: {webhook:?}"
    );
    assert!(
        !worker.iter().any(|arg| arg == "--approve"),
        "a pane in the owner's own folder keeps the agent's question: {worker:?}"
    );
}

#[test]
fn a_pane_for_someone_else_starts_without_the_owners_own_agent_configuration() {
    let root = tempfile::tempdir().unwrap();
    // A webhook session: no tools, no memory that outlives the pane.
    let webhook = maho_args(&launch(root.path(), PaneRole::Channel, AgentMemory::Off));
    for flag in ["--no-mcp", "--no-extensions", "--no-skills"] {
        assert!(
            webhook.iter().any(|arg| arg == flag),
            "the owner's global {flag} stays out of a webhook pane: {webhook:?}"
        );
    }
    // A channel session with the hub's tools: maho cannot keep them while leaving out the owner's
    // global MCP servers, so it is refused rather than started with his.
    let mut channel = launch(
        root.path(),
        PaneRole::Channel,
        AgentMemory::Session("channel:C1".to_owned()),
    );
    channel.mcp_servers = vec![McpServer {
        name: "ferryx-supervisor".to_owned(),
        command: "/hub/ferryx".to_owned(),
        args: Vec::new(),
        env: Vec::new(),
    }];
    assert_eq!(maho_launch(&channel), Err(AGENT_LAUNCH_UNSUPPORTED));
    // The owner's own work keeps his configuration.
    let mut owner = launch(root.path(), PaneRole::Worker, AgentMemory::Folder);
    owner.mcp_servers = channel.mcp_servers.clone();
    let args = maho_args(&owner);
    assert!(!args.iter().any(|arg| arg == "--no-mcp"), "{args:?}");
}
