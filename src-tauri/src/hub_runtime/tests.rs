use super::*;

/// A bridge whose gateway is a test daemon's state, with machine services over a catalog
/// in `root`.
async fn machine_bridge() -> (tempfile::TempDir, DaemonBridge) {
    ferryx_foundation::blocking::run_blocking(|| {
        let root = tempfile::tempdir().expect("temporary daemon root");
        let server = Arc::new(crate::daemon::server::DaemonServer::new_with_paths(
            Some(root.path().join("config")),
            Some(root.path().join("auth")),
        ));
        let gateway = Arc::clone(server.remote_state());
        assert!(
            gateway.machine_services.is_some(),
            "the daemon state carries machine services"
        );
        Ok((
            root,
            DaemonBridge::new(DaemonClient::new(), Some(gateway)).with_host(server),
        ))
    })
    .await
    .expect("machine bridge")
}

fn machine_catalog(bridge: &DaemonBridge) -> crate::remote::workspace_catalog::Catalog {
    let gateway = bridge.gateway.as_ref().expect("gateway");
    gateway
        .machine_services
        .as_ref()
        .expect("services")
        .workspaces
        .catalog()
        .expect("catalog")
}

/// A temp repo with one commit and a linked worktree `<repo>-lanes/lane` outside its root,
/// the layout the hub's lanes use.
fn repo_with_lane() -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().expect("temp dir");
    let repo = dir.path().join("repo");
    std::fs::create_dir(&repo).expect("repo dir");
    let git = |args: &[&str]| {
        crate::worktree::git::run_git(&repo, args).expect("git command");
    };
    git(&["init"]);
    git(&["config", "user.name", "Ferryx Test"]);
    git(&["config", "user.email", "test@ferryx.dev"]);
    std::fs::write(repo.join("README.md"), "# Test\n").expect("write README");
    git(&["add", "README.md"]);
    git(&["commit", "-m", "Initial commit"]);
    let lane = dir.path().join("repo-lanes").join("lane");
    let lane_arg = lane.to_str().expect("utf-8 lane path").to_owned();
    git(&["worktree", "add", "-b", "lane", &lane_arg]);
    (dir, lane)
}

/// Which agents a fake host has installed.
fn installed_on(host: &'static [&'static str]) -> impl Fn(&str) -> bool {
    move |command| host.contains(&command)
}

fn standby_under(holder: &str) -> crate::daemon::supervisor_lease_role::Role {
    crate::daemon::supervisor_lease_role::Role::Standby {
        holder_machine_id: Some(holder.to_owned()),
        holder_label: None,
        fence: Some(1),
    }
}

/// Pull outcomes a test scripts: the instant of every pull, answered from `stored`.
fn scripted_pulls(
    stored: impl Fn(usize) -> bool + Send + 'static,
) -> (
    impl FnMut() -> std::future::Ready<bool>,
    tokio::sync::mpsc::UnboundedReceiver<tokio::time::Instant>,
) {
    let (pulled_tx, pulled) = tokio::sync::mpsc::unbounded_channel();
    let mut count = 0;
    let pull = move || {
        let _ = pulled_tx.send(tokio::time::Instant::now());
        count += 1;
        std::future::ready(stored(count))
    };
    (pull, pulled)
}

fn drained(
    pulled: &mut tokio::sync::mpsc::UnboundedReceiver<tokio::time::Instant>,
) -> Vec<tokio::time::Instant> {
    std::iter::from_fn(|| pulled.try_recv().ok()).collect()
}

/// A stub hub on a real run-now socket: it records the request line and answers `receipt`.
#[cfg(unix)]
fn stub_run_now_socket(
    receipt: &'static str,
) -> (
    tempfile::TempDir,
    std::path::PathBuf,
    std::thread::JoinHandle<String>,
) {
    use std::io::{BufRead, Write};
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("cron-run-now.sock");
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    let served = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut reader = std::io::BufReader::new(stream);
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        reader
            .get_mut()
            .write_all(format!("{receipt}\n").as_bytes())
            .unwrap();
        line
    });
    (dir, socket, served)
}

async fn lane_pool() -> ferryx_hub::goals::SqlitePool {
    let pool = ferryx_hub::storage::memory().await.unwrap();
    ferryx_hub::lanes::state::insert_lane(&pool, "ledger", "Ledger", "lead", "/tmp", "file marker")
        .await
        .unwrap();
    ferryx_hub::lanes::state::set_pane(&pool, "ledger", "pane-1")
        .await
        .unwrap();
    pool
}

async fn turn_rows(pool: &ferryx_hub::goals::SqlitePool) -> Vec<(String, Option<String>)> {
    ferryx_hub::goals::turns::turns_of(pool, "ledger")
        .await
        .unwrap()
        .into_iter()
        .map(|turn| (turn.origin.as_str().to_owned(), turn.text_excerpt))
        .collect()
}

fn paired_host(machine_id: &str) -> crate::paired_host::inventory::HostView {
    use crate::paired_host::inventory::{host_key, AuthStatus, GrantScope};
    crate::paired_host::inventory::HostView {
        host_id: host_key("https://relay.test", machine_id).unwrap(),
        relay_origin: "https://relay.test".into(),
        machine_id: machine_id.into(),
        display_label: "Laptop A".into(),
        grant_scope: GrantScope::Machine,
        generation: crate::scoped_contracts::Epoch(1),
        auth_status: AuthStatus::Paired,
        online: true,
        ssh_host_id: None,
        device_id: None,
        unavailable_reason: None,
        published_origins: Vec::new(),
    }
}

use crate::daemon::supervisor_lease_role::Role;

/// A lease client stub: whether the hub may run now, and what an acquire turns it into.
struct FakeLease {
    allows: std::sync::atomic::AtomicBool,
    acquire_grants: bool,
    acquires: std::sync::atomic::AtomicUsize,
}

impl FakeLease {
    fn new(allows: bool, acquire_grants: bool) -> Self {
        Self {
            allows: std::sync::atomic::AtomicBool::new(allows),
            acquire_grants,
            acquires: std::sync::atomic::AtomicUsize::new(0),
        }
    }
}

fn held_by_b() -> Role {
    Role::Standby {
        holder_machine_id: Some("mach-b".into()),
        holder_label: Some("Laptop B".into()),
        fence: Some(7),
    }
}

#[async_trait]
impl LeaseGate for FakeLease {
    fn allows_hub(&self) -> bool {
        self.allows.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn current_role(&self) -> Role {
        if self.allows_hub() {
            Role::Holder { fence: 7 }
        } else {
            held_by_b()
        }
    }

    async fn try_acquire(&self) -> Option<Role> {
        self.acquires
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if self.acquire_grants {
            self.allows.store(true, std::sync::atomic::Ordering::SeqCst);
        }
        Some(self.current_role())
    }
}

/// One generation task that never ends on its own; the receiver errors once it is aborted.
fn pending_generation() -> (Generation, tokio::sync::oneshot::Receiver<()>) {
    let (alive, ended) = tokio::sync::oneshot::channel::<()>();
    let task = tokio::spawn(async move {
        let _alive = alive;
        std::future::pending::<()>().await;
    });
    (
        Generation {
            tasks: vec![task],
            mhc_supervisor: None,
            supervisor: ferryx_hub::supervisor::SupervisorRuntime::new(),
            installed: Default::default(),
        },
        ended,
    )
}

/// Stands in for `open_generation` (stored replies, supervisor pane, then the tasks):
/// counts how often a start reached it.
async fn counting_spawn(calls: &std::sync::atomic::AtomicUsize) -> Generation {
    calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    Generation {
        tasks: Vec::new(),
        mhc_supervisor: None,
        supervisor: ferryx_hub::supervisor::SupervisorRuntime::new(),
        installed: Default::default(),
    }
}

/// An opener that counts its calls and publishes `launch` as the open hub.
fn counting_open(
    launch: &HubLaunch,
    opens: &Arc<std::sync::atomic::AtomicUsize>,
    result: Result<(), String>,
) -> impl FnOnce(Arc<dyn HubDaemonHost>, HubConfig) -> std::future::Ready<Result<(), String>> {
    let (launch, opens) = (launch.clone(), Arc::clone(opens));
    move |_server, _config| {
        opens.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if result.is_ok() {
            publish_hub(&launch, &Arc::new(tokio::sync::Mutex::new(None)));
        }
        std::future::ready(result)
    }
}

fn inputs_of(launch: &HubLaunch) -> HubInputs {
    HubInputs {
        server: Arc::clone(&launch.server),
        config: launch.config.clone(),
    }
}

/// A standby that has known no holder for `unknown_for`.
struct NoHolder {
    unknown_for: std::time::Duration,
}

#[async_trait]
impl LeaseGate for NoHolder {
    fn allows_hub(&self) -> bool {
        false
    }

    fn current_role(&self) -> Role {
        Role::standby_unknown()
    }

    async fn try_acquire(&self) -> Option<Role> {
        Some(Role::standby_unknown())
    }

    fn no_holder_for(&self) -> Option<std::time::Duration> {
        Some(self.unknown_for)
    }
}

async fn a_staged_database_case() {
    use ferryx_hub::supervisor as sv;
    let dir = tempfile::tempdir().unwrap();
    let database = dir.path().join("hub.sqlite");
    let local = ferryx_hub::storage::connect(&database).await.unwrap();
    assert!(sv::identities(&local).await.unwrap().is_empty());
    let incoming = staged_database(&database).unwrap();
    let imported = ferryx_hub::storage::connect(&incoming).await.unwrap();
    sv::provision_owner(
        &imported,
        "slack:T1:U-owner",
        "ferryx",
        "github.com/example/ferryx",
        "host-b",
        "/repo/.git",
    )
    .await
    .unwrap();
    ferryx_hub::storage::close_fully(&imported).await;

    assert!(close_for_staged_swap(&local, &database).await.unwrap());
    assert!(local.is_closed(), "the old pool is closed before the swap");
    assert!(
        !dir.path().join("hub.sqlite.incoming-wal").exists(),
        "the staged WAL was folded in"
    );
    // The promotion reopens through the import's swap, as Hub::open does.
    let reopened = ferryx_hub::checkpoint_import::open_with_staged_swap(&database, 1_800_000_000)
        .await
        .unwrap();
    assert!(!incoming.exists());
    assert_eq!(
        sv::identities(&reopened).await.unwrap().len(),
        1,
        "the imported supervisor is there"
    );
    let backup = dir.path().join("hub.sqlite.pre-move-1800000000");
    assert!(
        backup.exists(),
        "the replaced database is kept as a pre-move backup"
    );
    let kept = ferryx_hub::storage::connect(&backup).await.unwrap();
    assert!(
        sv::identities(&kept).await.unwrap().is_empty(),
        "the backup is the old database"
    );
    kept.close().await;
    assert!(
        !close_for_staged_swap(&reopened, &database).await.unwrap(),
        "nothing staged: nothing swapped"
    );
    assert!(!reopened.is_closed());
}

/// Counts what opening a generation did: stored replies flushed, panes launched,
/// generations spawned (with the pool each one ran on).
struct CountingEffects {
    flushes: std::sync::atomic::AtomicUsize,
    panes: std::sync::atomic::AtomicUsize,
    spawned: tokio::sync::watch::Sender<usize>,
    pools: std::sync::Mutex<Vec<ferryx_hub::goals::SqlitePool>>,
    /// The pools the cron scheduler was started on.
    crons: std::sync::Mutex<Vec<ferryx_hub::goals::SqlitePool>>,
}

impl CountingEffects {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            flushes: std::sync::atomic::AtomicUsize::new(0),
            panes: std::sync::atomic::AtomicUsize::new(0),
            spawned: tokio::sync::watch::channel(0).0,
            pools: std::sync::Mutex::new(Vec::new()),
            crons: std::sync::Mutex::new(Vec::new()),
        })
    }

    fn counts(&self) -> (usize, usize, usize) {
        (
            self.flushes.load(std::sync::atomic::Ordering::SeqCst),
            self.panes.load(std::sync::atomic::Ordering::SeqCst),
            *self.spawned.borrow(),
        )
    }
}

#[async_trait]
impl GenerationEffects for CountingEffects {
    async fn flush_pending(&self, _pool: &ferryx_hub::goals::SqlitePool) {
        self.flushes
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }

    async fn launch_pane(&self, _launch: &HubLaunch, _cwd: &str, _command: &[String]) {
        self.panes.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }

    async fn spawn(&self, launch: &HubLaunch) -> Generation {
        self.pools.lock().unwrap().push(launch.hub.pool.clone());
        self.spawned.send_modify(|spawned| *spawned += 1);
        Generation {
            tasks: Vec::new(),
            mhc_supervisor: None,
            supervisor: ferryx_hub::supervisor::SupervisorRuntime::new(),
            installed: Default::default(),
        }
    }

    async fn start_cron(&self, launch: &HubLaunch) {
        self.crons.lock().unwrap().push(launch.hub.pool.clone());
    }
}

/// A launch over `pool` whose effects are counted and whose agent control records sends.
fn test_launch(
    pool: ferryx_hub::goals::SqlitePool,
    config: HubConfig,
    effects: &Arc<CountingEffects>,
) -> (HubLaunch, Arc<ferryx_hub::agent_control::RecordingControl>) {
    let control = Arc::new(ferryx_hub::agent_control::RecordingControl::default());
    let hub = Hub::with_policy(
        pool,
        control.clone(),
        config.clone(),
        ferryx_hub::sessions::watch::NotifyPolicy::default(),
    );
    let launch = HubLaunch {
        server: Arc::new(DaemonServer::new()),
        config,
        hub,
        bridge: Arc::new(DaemonBridge::new(DaemonClient::new(), None)),
        #[cfg(any(feature = "hub-slack", feature = "hub-discord"))]
        profiles: ferryx_hub::chat::router::ProfileRouter::new(Vec::new()),
        #[cfg(any(feature = "hub-slack", feature = "hub-discord"))]
        meta_session_id: "meta".into(),
        effects: effects.clone(),
    };
    (launch, control)
}

/// A config that arms the supervisor pane, so a start that got past the gate would launch it.
fn pane_config() -> HubConfig {
    HubConfig {
        supervisor_pane: true,
        supervisor_cwd: Some(std::env::temp_dir()),
        ..HubConfig::default()
    }
}

/// [`start_opened`] with a relay whose lease client answers `holder`: the gate it bound and
/// the running slot control.sock was served with.
async fn start_opened_with(
    launch: HubLaunch,
    holder: bool,
) -> (Arc<dyn LeaseGate>, SupervisorView) {
    set_lease_gate(None);
    let (_published, published) = tokio::sync::watch::channel(0u64);
    let bound = Arc::new(std::sync::Mutex::new(Vec::<Arc<dyn LeaseGate>>::new()));
    let served = Arc::new(std::sync::Mutex::new(
        None::<Arc<tokio::sync::Mutex<Option<Generation>>>>,
    ));
    let binds = Arc::clone(&bound);
    let serves = Arc::clone(&served);
    let followers = start_opened(
        launch,
        false,
        published,
        move || Some(holder),
        move |holder: bool, _wanted: tokio::sync::watch::Sender<bool>, _carried| {
            let gate: Arc<dyn LeaseGate> = Arc::new(FakeLease::new(holder, false));
            binds.lock().unwrap().push(Arc::clone(&gate));
            let (generation, _ended) = pending_generation();
            let task = generation.tasks.into_iter().next().unwrap();
            async move { (gate, task) }
        },
        None,
        move |running, _launch| *serves.lock().unwrap() = Some(running),
    )
    .await;
    for task in followers {
        task.abort();
    }
    let gate = bound
        .lock()
        .unwrap()
        .pop()
        .expect("the relay's lease client was bound");
    let running = served
        .lock()
        .unwrap()
        .take()
        .expect("control.sock was served");
    let (hub, published) = supervisor_view().expect("the hub is published for the view");
    assert!(
        Arc::ptr_eq(&published, &running),
        "control.sock serves the published slot"
    );
    (gate, (hub, running))
}

/// A chat transport that counts what reached it.
#[derive(Default)]
struct CountingChat(std::sync::atomic::AtomicUsize);

#[async_trait]
impl ferryx_hub::chat::router::Outbound for CountingChat {
    async fn send(
        &self,
        _session: &ferryx_hub::chat::session::SessionKey,
        _text: &str,
    ) -> ferryx_hub::error::Result<()> {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }
}

/// Effects whose flush is the daemon's real one ([`DaemonEffects`]), counted.
#[derive(Default)]
struct FlushingEffects(std::sync::atomic::AtomicUsize);

#[async_trait]
impl GenerationEffects for FlushingEffects {
    async fn flush_pending(&self, pool: &ferryx_hub::goals::SqlitePool) {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        DaemonEffects.flush_pending(pool).await;
    }

    async fn launch_pane(&self, _launch: &HubLaunch, _cwd: &str, _command: &[String]) {}

    async fn spawn(&self, _launch: &HubLaunch) -> Generation {
        Generation {
            tasks: Vec::new(),
            mhc_supervisor: None,
            supervisor: ferryx_hub::supervisor::SupervisorRuntime::new(),
            installed: Default::default(),
        }
    }
}

/// A standby lease for the thread that created it only. The holder gate it backs is
/// process-wide, so tests running beside this one on other threads still see a holder.
struct StandbyOnThisThread(std::thread::ThreadId);

#[async_trait]
impl LeaseGate for StandbyOnThisThread {
    fn allows_hub(&self) -> bool {
        std::thread::current().id() != self.0
    }

    fn current_role(&self) -> Role {
        if self.allows_hub() {
            Role::Holder { fence: 7 }
        } else {
            held_by_b()
        }
    }

    async fn try_acquire(&self) -> Option<Role> {
        Some(self.current_role())
    }
}

/// A persisted lease snapshot with the capability latched.
fn latched_lease(
    last_role: crate::daemon::supervisor_lease_role::LastRole,
    machines: u32,
) -> crate::daemon::supervisor_lease_role::PersistedLease {
    crate::daemon::supervisor_lease_role::PersistedLease {
        last_role,
        last_fence: 5,
        account_machine_count: Some(machines),
        holder_machine_id: None,
        lease_capable: true,
    }
}

/// A holder gate that reports a live grant.
struct Granted(crate::daemon::supervisor_lease_client::LiveGrant);

#[async_trait]
impl LeaseGate for Granted {
    fn allows_hub(&self) -> bool {
        true
    }

    fn current_role(&self) -> Role {
        Role::Holder {
            fence: self.0.fence,
        }
    }

    async fn try_acquire(&self) -> Option<Role> {
        Some(self.current_role())
    }

    fn live_grant(&self) -> Option<crate::daemon::supervisor_lease_client::LiveGrant> {
        Some(self.0)
    }
}

/// This test process as the daemon identifies a peer: the kernel's process table on unix,
/// the owner of a real loopback connection on Windows.
async fn own_process_origin() -> crate::daemon::supervisor_peer::PeerOrigin {
    #[cfg(unix)]
    {
        crate::daemon::supervisor_peer::identify(Some(std::process::id()))
    }
    #[cfg(windows)]
    {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (client, accepted) =
            tokio::join!(tokio::net::TcpStream::connect(address), listener.accept());
        let _client = client.unwrap();
        let stream = accepted.unwrap().0;
        let (peer, local) = (stream.peer_addr().unwrap(), stream.local_addr().unwrap());
        tokio::task::spawn_blocking(move || {
            crate::daemon::supervisor_peer_win::sys::identify(peer, local)
        })
        .await
        .unwrap()
    }
}

mod bots;
mod bridge;
#[cfg(unix)]
mod chat_wiring;
mod cli;
mod cron;
#[cfg(unix)]
mod cross_machine;
mod generation;
mod lease;
mod observer;
mod panel;
mod standby_forward;
mod telegram;
