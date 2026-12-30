//! The hub's asks of an agent's own launch flags, on the real path: the hub's launch profile
//! (`pane_profile`, as `DaemonBridge::launch` sends it) translated by the daemon's own
//! `translate_launch_profile` with maho's observed capability record.
//!
//! LV-1: a pane the hub starts in a folder it made itself (the owner session's memory folder, a
//! channel's private folder) must not stop on the agent's first-run question about that folder,
//! which no phone or messenger can answer. D-2: nor may a worker in the worktree the hub made for
//! its goal or a scheduled job in the folder the owner gave it. A pane like one the owner opens
//! himself keeps the agent's own question.
//!
//! B2-2: a pane run for someone other than the owner starts with none of the owner's own agent
//! configuration beyond the login (his global MCP servers, extensions, skills): maho on the hub's
//! private agent folder, with the hub's own MCP servers and its conversations where the owner's
//! are kept.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use ferryx_hub::supervisor::orchestration::McpServer;
use ferryx_hub::supervisor::pane_host::{
    self, AgentMemory, GuardContext, PaneLaunch, PaneLauncher, PaneRole,
};
use ferryx_hub_runtime::hub_runtime::agent_home::AGENT_HOME_DIR;
use ferryx_hub_runtime::hub_runtime::pane_profile;
use ferryx_hub_supervisor::supervisor::pane_host::tests::FakeHost;
use ferryx_terminal_runtime::launch_startup::{
    launch_capability_for_agent, translate_launch_profile,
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

/// What the daemon starts maho with for `launch`: its arguments and its variables.
fn maho_launch(launch: &PaneLaunch) -> (Vec<String>, BTreeMap<String, String>) {
    let profile = pane_profile(launch).expect("a role pane has a launch profile");
    let record = launch_capability_for_agent("maho").expect("maho was probed");
    let args = translate_launch_profile(
        "maho",
        &profile,
        Some(&record),
        Some(Path::new("/hub/mcp.json")),
    )
    .expect("maho starts with this profile");
    // What the daemon sets as it is: the hub variables (a profile variable arrives as a file).
    let mut env: BTreeMap<String, String> = profile.hub_env.variables().into_iter().collect();
    for server in &profile.mcp_servers {
        if let Some((_, home)) = server.env.iter().find(|(name, _)| *name == "HOME") {
            env.insert(format!("mcp:{}:HOME", server.name), home.clone());
        }
    }
    (args, env)
}

fn maho_args(launch: &PaneLaunch) -> Vec<String> {
    maho_launch(launch).0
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
    let job = maho_args(&launch(
        &root.path().join("repo"),
        PaneRole::Job,
        AgentMemory::Folder,
    ));
    let mut resumed = launch(
        &root.path().join("repo-lanes").join("sv-1"),
        PaneRole::Worker,
        AgentMemory::Folder,
    );
    resumed.resume = Some("conversation-1".to_owned());
    let resumed_worker = maho_args(&resumed);
    let stray = maho_args(&launch(
        &root.path().join("repo"),
        PaneRole::Supervisor,
        AgentMemory::Owner,
    ));
    let ordinary_profile = pane_profile(&launch(
        &root.path().join("repo"),
        PaneRole::Ordinary,
        AgentMemory::Folder,
    ));
    // B2-2: a channel session with the hub's tools, and the owner's own work beside it.
    let channel_folder = role_root.join("channels").join("c1");
    let mut channel = launch(
        &channel_folder,
        PaneRole::Channel,
        AgentMemory::Session("channel:C1".to_owned()),
    );
    channel.mcp_servers = vec![McpServer {
        name: "ferryx-supervisor".to_owned(),
        command: "/hub/ferryx".to_owned(),
        args: Vec::new(),
        env: Vec::new(),
    }];
    let (channel_args, channel_env) = maho_launch(&channel);
    let mut owner_work = launch(
        &root.path().join("repo"),
        PaneRole::Worker,
        AgentMemory::Folder,
    );
    owner_work.mcp_servers = channel.mcp_servers.clone();
    let (owner_args, owner_env) = maho_launch(&owner_work);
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
    // D-2: a worker in the worktree the hub made for its goal (or the lane folder the owner
    // registered) and a scheduled job in its folder start without the question too, fresh or
    // resumed; a role pane outside the hub's folder does not.
    assert!(
        worker.iter().any(|arg| arg == "--approve"),
        "a worker pane starts without the folder question: {worker:?}"
    );
    assert!(
        job.iter().any(|arg| arg == "--approve"),
        "a job pane starts without the folder question: {job:?}"
    );
    assert!(
        resumed_worker.iter().any(|arg| arg == "--approve"),
        "a resumed worker pane starts without the folder question: {resumed_worker:?}"
    );
    assert!(
        !stray.iter().any(|arg| arg == "--approve"),
        "a supervisor pane outside the hub's folder keeps the agent's question: {stray:?}"
    );
    assert!(
        ordinary_profile.is_none(),
        "a pane like one the owner opens himself gets no launch profile and no trust"
    );

    // The channel pane starts with the hub's tools on the private agent folder, where the
    // owner's global MCP servers, extensions and skills do not exist, and keeps its conversations
    // where the owner's are, so every transcript reader finds them.
    let owner_agent = ferryx_hub::meta::supervisor::agent_dir().expect("the owner's agent folder");
    let folder = |name: &str| channel_env.get(name).map(PathBuf::from);
    // Versioned by the content this build writes there, so a running pane keeps the files it
    // loaded when a later build writes others.
    let private = folder("MAHO_CODING_AGENT_DIR").expect("a private agent folder");
    assert_eq!(
        private.parent(),
        Some(role_root.join(AGENT_HOME_DIR).as_path())
    );
    assert!(
        private
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.strip_prefix("maho-"))
            .is_some_and(|hash| !hash.is_empty() && hash.chars().all(|c| c.is_ascii_hexdigit())),
        "{private:?}"
    );
    for name in [
        "MAHO_CODING_AGENT_DIR",
        "SENPI_CODING_AGENT_DIR",
        "PI_CODING_AGENT_DIR",
    ] {
        assert_eq!(
            folder(name),
            Some(private.clone()),
            "{name}: {channel_env:?}"
        );
    }
    assert_eq!(
        folder("MAHO_CODING_AGENT_SESSION_DIR"),
        Some(ferryx_scope::agent_discovery::pi_session_dir(
            &owner_agent,
            &channel_folder.to_string_lossy()
        ))
    );
    // M3: the owner's home (skills, CLAUDE.md, git and ssh identity) is not the pane's.
    assert_eq!(
        folder("HOME"),
        Some(role_root.join(AGENT_HOME_DIR).join("home")),
        "{channel_env:?}"
    );
    assert_ne!(folder("HOME"), ferryx_hub::hub_env::home());
    // The hub's own tool servers still run as the owner.
    for (name, value) in channel_env
        .iter()
        .filter(|(name, _)| name.starts_with("mcp:"))
    {
        assert_eq!(
            Some(PathBuf::from(value)),
            ferryx_hub::hub_env::home(),
            "{name}"
        );
    }
    assert!(
        channel_args.iter().any(|arg| arg == "--no-approve")
            && channel_args.iter().any(|arg| arg == "--mcp-config"),
        "{channel_args:?}"
    );
    // The owner's own work keeps his configuration.
    assert!(
        !owner_env.contains_key("MAHO_CODING_AGENT_DIR") && !owner_env.contains_key("HOME"),
        "{owner_env:?}"
    );
    assert!(
        !owner_args.iter().any(|arg| arg == "--no-approve"),
        "{owner_args:?}"
    );
}
