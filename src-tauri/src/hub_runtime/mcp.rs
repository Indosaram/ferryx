use super::*;

/// How often `ferryx-cli mcp` re-reads the daemon's supervisor role after startup. The hub
/// crate's MCP server has no per-call hook, so the role is followed on this interval: a
/// takeover elsewhere refuses this process's supervisor reads within one interval.
pub(super) const MCP_ROLE_RECHECK: std::time::Duration = std::time::Duration::from_secs(5);

/// Slower role recheck interval when no supervisor lease is configured on this machine,
/// avoiding 5s IPC chatter against the daemon on single-machine hubs.
pub(super) const MCP_ROLE_RECHECK_UNLEASED: std::time::Duration =
    std::time::Duration::from_secs(30);

/// The daemon's `role` answer, `None` when the daemon cannot be asked (absent, older, or slow).
pub(super) async fn ask_daemon_role() -> Option<Value> {
    use crate::daemon::protocol::SupervisorReadAction;
    let request = DaemonRequest::SupervisorReadV1 {
        request: SupervisorReadAction::Role,
    };
    let exchange =
        crate::cli::supervisor_goal::exchange_once(SUPERVISOR_READ_CAPABILITY, request, false);
    let answer = tokio::time::timeout(std::time::Duration::from_secs(15), exchange)
        .await
        .ok()?;
    match answer {
        Ok(DaemonResponse::SupervisorReadV1Ok { value }) => Some(value),
        _ => None,
    }
}

/// Whether this machine runs a supervisor lease client for its hosted bot. Only `default`
/// depends on a persisted lease file (`supervisor-lease.json`); any other hosted bot always
/// counts as lease-configured, and an unhosted or unreadable `supervisors.json` fails closed.
pub(super) fn mcp_lease_configured() -> bool {
    let home = ferryx_hub::hub_env::home_dir();
    let remote_dir = crate::remote::auth::canonical_remote_dir();
    mcp_lease_configured_for(home.as_deref(), remote_dir.as_deref())
}

pub(super) fn mcp_lease_configured_for(
    home: Option<&std::path::Path>,
    remote_dir: Option<&std::path::Path>,
) -> bool {
    match read_hosted_bot_in(home) {
        HostedBot::Bot(bot) if bot.is_default() => remote_dir
            .map(|dir| {
                dir.join(crate::daemon::supervisor_lease_client::lease_file_name(
                    &bot,
                ))
            })
            .and_then(|path| crate::daemon::supervisor_lease_client::read_persisted(&path))
            .is_some(),
        HostedBot::Bot(_) | HostedBot::Unhosted | HostedBot::Unreadable(_) => true,
    }
}

/// Whether this machine hosts `default`, the one bot an unleased daemon may serve.
fn mcp_hosts_default() -> bool {
    let home = ferryx_hub::hub_env::home_dir();
    matches!(read_hosted_bot_in(home.as_deref()), HostedBot::Bot(bot) if bot.is_default())
}

/// The daemon's `role` `answer` as far as this process may rely on it. For any bot but
/// `default`, an older daemon's "serving" answer never checked the hosted bot, so it counts as
/// no answer; a standby answer still names its holder.
pub(super) fn trusted_role(answer: Option<Value>, hosts_default: bool) -> Option<Value> {
    answer.filter(|role| {
        hosts_default
            || role["hostedBotChecked"].as_bool() == Some(true)
            || role["standby"].as_bool() == Some(true)
    })
}

/// The refusal `ferryx-cli mcp` answers supervisor state with, from the daemon's `answer`.
/// Fails closed: with a lease client configured, a daemon that cannot answer may be a
/// standby, so supervisor state is refused (SUPERVISOR_UNAVAILABLE). Without one (an
/// unleased hub, or an install from before the lease) an unanswered role serves as before.
pub(super) fn mcp_refusal(
    answer: Option<&Value>,
    lease_configured: bool,
) -> Option<ferryx_hub::supervisor::request::RequestFailure> {
    match answer {
        Some(role) => mcp_role_refusal(role),
        None if lease_configured => Some(ferryx_hub::supervisor::request::RequestFailure::new(
            "SUPERVISOR_UNAVAILABLE",
            "the daemon did not report whether this machine holds the supervisor lease",
        )),
        None => None,
    }
}

/// Re-reads the role every [`MCP_ROLE_RECHECK`] (or [`MCP_ROLE_RECHECK_UNLEASED`] when no
/// supervisor lease is configured) and hands changed refusals to `set` (the hub crate's
/// standby state in production). A process that started on standby has no hub database open,
/// so once this machine serves it refuses until restarted instead of answering from its empty
/// store. Never returns.
pub(super) async fn follow_mcp_role<A, Fut, S>(
    started_on_standby: bool,
    lease_configured: bool,
    mut ask: A,
    set: S,
) where
    A: FnMut() -> Fut,
    Fut: std::future::Future<Output = Option<Value>>,
    S: Fn(Option<ferryx_hub::supervisor::request::RequestFailure>),
{
    let interval = if lease_configured {
        MCP_ROLE_RECHECK
    } else {
        MCP_ROLE_RECHECK_UNLEASED
    };
    let mut ticks = tokio::time::interval(interval);
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    ticks.tick().await;
    let mut last_refusal: Option<Option<ferryx_hub::supervisor::request::RequestFailure>> = None;
    loop {
        ticks.tick().await;
        let answer = ask().await;
        let mut refusal = mcp_refusal(answer.as_ref(), lease_configured);
        if started_on_standby && refusal.is_none() {
            refusal = Some(ferryx_hub::supervisor::request::RequestFailure::new(
                "SUPERVISOR_UNAVAILABLE",
                "ferryx-cli mcp started without the hub database; restart it to serve supervisor state",
            ));
        }
        if last_refusal.as_ref() != Some(&refusal) {
            last_refusal = Some(refusal.clone());
            set(refusal);
        }
    }
}

/// The refusal a `role` answer means for the MCP process.
pub(super) fn mcp_role_refusal(
    role: &Value,
) -> Option<ferryx_hub::supervisor::request::RequestFailure> {
    if let Some(code) = role["refusal"]["code"].as_str() {
        return Some(ferryx_hub::supervisor::request::RequestFailure::new(
            code,
            role["refusal"]["message"]
                .as_str()
                .unwrap_or("the daemon refuses supervisor state on this machine"),
        ));
    }
    if role["standby"].as_bool() != Some(true) {
        return None;
    }
    Some(ferryx_hub::holder::standby_failure(
        role["holderMachineId"].as_str(),
        role["holderLabel"].as_str(),
    ))
}

/// Forwards every writing `supervisor.request` (submit, adopt, a message with work, goal
/// control, memory) from `ferryx-cli mcp` to the daemon's `SupervisorRequestV1`, where the
/// peer check sees this MCP process: run from inside a Ferryx pane it is refused `FORBIDDEN`,
/// exactly like the CLI. Bounded by the CLI's goal timeout; a daemon that does not answer in
/// time is `SUPERVISOR_UNAVAILABLE` (the request may still commit; a replay with the same
/// `requestId` returns its result).
pub(super) struct DaemonOwnerRoute;

#[async_trait]
impl ferryx_hub::mcp::OwnerRoute for DaemonOwnerRoute {
    async fn forward(
        &self,
        envelope: Value,
    ) -> Result<Value, ferryx_hub::supervisor::request::RequestFailure> {
        forward_to_daemon(envelope, true).await
    }
}

/// Sends one supervisor request envelope to this machine's daemon (`SupervisorRequestV1` as
/// the owner's CLI, `mcp` when `ferryx-cli mcp` forwards it), under the daemon's pane peer
/// check. On standby the daemon forwards it to the holder.
pub(super) async fn forward_to_daemon(
    envelope: Value,
    mcp: bool,
) -> Result<Value, ferryx_hub::supervisor::request::RequestFailure> {
    {
        use crate::daemon::protocol::{DaemonRequest, DaemonResponse};
        use ferryx_hub::supervisor::request::RequestFailure;
        let request = DaemonRequest::SupervisorRequestV1 {
            envelope,
            cli: true,
            mcp,
        };
        let exchange = crate::cli::supervisor_goal::exchange_once(
            SUPERVISOR_REQUEST_CAPABILITY,
            request,
            true,
        );
        let Ok(answer) =
            tokio::time::timeout(crate::cli::supervisor_goal::GOAL_CLI_TIMEOUT, exchange).await
        else {
            return Err(RequestFailure::new(
                "SUPERVISOR_UNAVAILABLE",
                "the daemon did not answer the supervisor request in time",
            ));
        };
        match answer {
            Ok(DaemonResponse::SupervisorRequestV1Ok { receipt }) => Ok(receipt),
            Ok(DaemonResponse::Error { code, message, .. }) => Err(RequestFailure::new(
                code.as_deref().unwrap_or("INTERNAL"),
                message,
            )),
            Ok(other) => Err(RequestFailure::new(
                "INTERNAL",
                format!("unexpected daemon response: {other:?}"),
            )),
            Err((value, _)) => Err(RequestFailure::new(
                value["code"].as_str().unwrap_or("SUPERVISOR_UNAVAILABLE"),
                value["message"]
                    .as_str()
                    .unwrap_or("the daemon could not be reached")
                    .to_owned(),
            )),
        }
    }
}

/// `ferryx-cli mcp` — a stdio MCP server over this machine's daemon.
pub fn run_mcp() -> i32 {
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("ferryx mcp: {error}");
            return 1;
        }
    };
    runtime.block_on(async {
        let bridge = Arc::new(DaemonBridge::new(DaemonClient::new(), None));
        let config = HubConfig::load().unwrap_or_default();
        // The same database the daemon's hub opened: the config file path wins, then
        // FERRYX_HUB_DB, then the default.
        let path = config
            .database_path
            .clone()
            .unwrap_or_else(ferryx_hub::hub::default_database_path);
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        // On standby the hub database is not this machine's to serve: supervisor reads and
        // writes are refused with the holder, and the file is never opened (an empty
        // in-memory store backs the agent tools only). The role is re-read while serving.
        // The lease file read is blocking: off the runtime thread; a failed read fails closed.
        let (lease_configured, hosts_default) =
            tokio::task::spawn_blocking(|| (mcp_lease_configured(), mcp_hosts_default()))
                .await
                .unwrap_or((true, false));
        let ask = move || async move { trusted_role(ask_daemon_role().await, hosts_default) };
        let role = ask().await;
        let (opened, standby) = open_mcp_pool_for(&path, lease_configured, role.as_ref()).await;
        let started_on_standby = standby.is_some();
        ferryx_hub::holder::set_standby(standby);
        let pool = match opened {
            Ok(pool) => pool,
            Err(error) => {
                eprintln!("ferryx mcp: {error}");
                return 1;
            }
        };
        let context = Arc::new(ferryx_hub::mcp::McpContext {
            control: bridge.clone(),
            launcher: bridge,
            pool,
            meta_session_id: config.meta_session_id.unwrap_or_else(|| "meta".into()),
            tracker_token: config.tracker_owner_token.unwrap_or_default(),
            owner_route: Some(Arc::new(DaemonOwnerRoute)),
            // This process runs no hub generation: its writes wake nothing here, and the
            // daemon's dispatcher and scheduler pick them up on their rescans.
            runtime: ferryx_hub::supervisor::SupervisorRuntime::new(),
        });
        let follower = follow_mcp_role(
            started_on_standby,
            lease_configured,
            ask,
            ferryx_hub::holder::set_standby,
        );
        tokio::select! {
            served = ferryx_hub::mcp::serve(context) => match served {
                Ok(()) => 0,
                Err(error) => {
                    eprintln!("ferryx mcp: {error}");
                    1
                }
            },
            () = follower => 0,
        }
    })
}

/// Resolves the MCP store given `lease_configured` and the daemon's `role` reply (`None` when
/// the daemon is stopped/unreachable). When refused (standby/unavailable), opens an empty
/// in-memory store instead of touching the on-disk hub database.
pub(super) async fn open_mcp_pool_for(
    path: &std::path::Path,
    lease_configured: bool,
    daemon_role: Option<&Value>,
) -> (
    Result<ferryx_hub::goals::SqlitePool, HubError>,
    Option<ferryx_hub::supervisor::request::RequestFailure>,
) {
    let standby = mcp_refusal(daemon_role, lease_configured);
    let opened = if standby.is_some() {
        ferryx_hub::storage::memory().await
    } else {
        // A plain open: only the daemon's hub open swaps in a staged checkpoint import.
        // This process runs beside the daemon, whose pool may hold the database.
        open_mcp_pool(path).await
    };
    (opened, standby)
}

/// The `ferryx-cli mcp` database open: a plain open that leaves a staged checkpoint import
/// (`hub.sqlite.incoming`) for the daemon's hub open to swap in.
pub(super) async fn open_mcp_pool(
    path: &std::path::Path,
) -> Result<ferryx_hub::goals::SqlitePool, HubError> {
    ferryx_hub::storage::connect(path).await
}
