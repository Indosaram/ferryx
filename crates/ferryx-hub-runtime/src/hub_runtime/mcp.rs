use super::*;

/// How often `ferryx-cli mcp` re-reads the daemon's supervisor role after startup. The hub
/// crate's MCP server has no per-call hook, so the role is followed on this interval: a
/// takeover elsewhere refuses this process's supervisor reads within one interval.
pub const MCP_ROLE_RECHECK: std::time::Duration = std::time::Duration::from_secs(5);

/// Slower role recheck interval when no supervisor lease is configured on this machine,
/// avoiding 5s IPC chatter against the daemon on single-machine hubs.
pub const MCP_ROLE_RECHECK_UNLEASED: std::time::Duration = std::time::Duration::from_secs(30);

/// The daemon's `role` answer, `None` when the daemon cannot be asked (absent, older, or slow).
pub async fn ask_daemon_role() -> Option<Value> {
    use crate::daemon::protocol::SupervisorReadAction;
    let request = DaemonRequest::SupervisorReadV1 {
        request: SupervisorReadAction::Role,
        supervisor_id: opened_bot(),
    };
    let exchange =
        crate::cli::supervisor_goal::exchange_once(SUPERVISOR_READ_CAPABILITY, request, false);
    let answer = tokio::time::timeout(std::time::Duration::from_secs(15), exchange)
        .await
        .ok()?;
    role_of_answer(answer.ok()?)
}

/// The bot this process serves: `--bot`, else the hosted one (read once from
/// `supervisors.json`). Every request names it, `default` included, so a daemon that switched or
/// unhosted since refuses; an older daemon ignores the field.
pub fn opened_bot() -> Option<String> {
    crate::cli::supervisor_bots::named_bot()
        .or_else(|| super::hosted_state().bot().cloned())
        .map(|bot| bot.to_string())
}

/// A `role` reply as a role value. "Not hosted" is a refusal, not an unanswered question.
pub fn role_of_answer(answer: DaemonResponse) -> Option<Value> {
    match answer {
        DaemonResponse::SupervisorReadV1Ok { value } => Some(value),
        DaemonResponse::Error { code, message, .. }
            if code.as_deref() == Some(SUPERVISOR_NOT_HOSTED) =>
        {
            Some(json!({
                "standby": true,
                "hostedBotChecked": true,
                "refusal": { "code": SUPERVISOR_NOT_HOSTED, "message": message },
            }))
        }
        _ => None,
    }
}

/// Whether this machine runs a supervisor lease client for its hosted bot. Only `default`
/// depends on a persisted lease file (`supervisor-lease.json`); any other hosted bot always
/// counts as lease-configured, and an unhosted or unreadable `supervisors.json` fails closed.
pub fn mcp_lease_configured() -> bool {
    let home = ferryx_hub::hub_env::home_dir();
    let remote_dir = crate::remote::auth::canonical_remote_dir();
    mcp_lease_configured_for(home.as_deref(), remote_dir.as_deref())
}

pub fn mcp_lease_configured_for(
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
pub fn trusted_role(answer: Option<Value>, hosts_default: bool) -> Option<Value> {
    answer.filter(|role| {
        hosts_default
            || role["hostedBotChecked"].as_bool() == Some(true)
            || role["standby"].as_bool() == Some(true)
    })
}

/// Marks a serving `answer` whose hosted bot is not `opened`, the bot whose database this
/// process opened. An older daemon names no bot, which only `default` may accept.
pub fn bound_role(
    answer: Option<Value>,
    opened: &ferryx_hub::supervisor_home::SupervisorId,
) -> Option<Value> {
    answer.map(|mut role| {
        let same = match role.get("hostedBot") {
            Some(hosted) => hosted.as_str() == Some(opened.as_str()),
            None => opened.is_default(),
        };
        if !same && role["standby"].as_bool() != Some(true) {
            role["botChanged"] = Value::Bool(true);
            role["hostedBotChecked"] = Value::Bool(true);
        }
        role
    })
}

/// The refusal `ferryx-cli mcp` answers supervisor state with, from the daemon's `answer`.
/// Fails closed: with a lease client configured, a daemon that cannot answer may be a
/// standby, so supervisor state is refused (SUPERVISOR_UNAVAILABLE). Without one (an
/// unleased hub, or an install from before the lease) an unanswered role serves as before.
pub fn mcp_refusal(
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
pub async fn follow_mcp_role<A, Fut, S>(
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
pub fn mcp_role_refusal(role: &Value) -> Option<ferryx_hub::supervisor::request::RequestFailure> {
    if let Some(code) = role["refusal"]["code"].as_str() {
        return Some(ferryx_hub::supervisor::request::RequestFailure::new(
            code,
            role["refusal"]["message"]
                .as_str()
                .unwrap_or("the daemon refuses supervisor state on this machine"),
        ));
    }
    if role["botChanged"].as_bool() == Some(true) {
        return Some(ferryx_hub::supervisor::request::RequestFailure::new(
            SUPERVISOR_NOT_HOSTED,
            "this machine no longer hosts the bot ferryx-cli mcp opened; restart it",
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

/// Longer than the daemon decides a delivery, so its answer (a timeout included) arrives here.
const CRON_DELIVER_TIMEOUT: std::time::Duration =
    std::time::Duration::from_secs(ferryx_hub::schedule::CRON_DELIVERY_LIMIT.as_secs() + 30);

/// Forwards explicit cron `deliver_output` tool calls from `ferryx-cli mcp` to the running
/// hub daemon's loopback `POST /api/cron/runs/{run_id}/deliver` endpoint.
pub struct DaemonCronDeliverRoute {
    tracker_addr: String,
    client: reqwest::Client,
}

impl DaemonCronDeliverRoute {
    pub fn new(tracker_addr: String) -> Self {
        let client = reqwest::Client::builder()
            .timeout(CRON_DELIVER_TIMEOUT)
            .no_proxy()
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            tracker_addr,
            client,
        }
    }
}

/// Normalizes a configured `tracker_addr` (e.g. `127.0.0.1:9119`, `0.0.0.0:9119`,
/// `http://127.0.0.1:9220/`) into an `http://...` loopback base URL accepted by
/// `dashboard_api::validate_host_and_origin`.
pub fn normalize_tracker_base_url(tracker_addr: &str) -> String {
    let trimmed = tracker_addr.trim().trim_end_matches('/');
    let with_scheme = if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        trimmed.to_owned()
    } else if trimmed.is_empty() {
        "http://127.0.0.1:9119".to_owned()
    } else {
        format!("http://{trimmed}")
    };
    if let Ok(mut parsed) = url::Url::parse(&with_scheme) {
        match parsed.host_str() {
            Some("0.0.0.0") => {
                let _ = parsed.set_host(Some("127.0.0.1"));
            }
            Some("::") | Some("[::]") => {
                let _ = parsed.set_host(Some("[::1]"));
            }
            _ => {}
        }
        return parsed.as_str().trim_end_matches('/').to_owned();
    }
    with_scheme
}

/// Calls the running hub daemon's loopback `POST /api/cron/runs/{run_id}/deliver` endpoint.
pub async fn deliver_cron_run_http_with_client(
    client: &reqwest::Client,
    tracker_addr: &str,
    run_id: &str,
    message: &str,
    channels: Option<Vec<String>>,
) -> Result<Value, String> {
    let base = normalize_tracker_base_url(tracker_addr);
    let mut endpoint = url::Url::parse(&base).map_err(|error| {
        format!("INVALID_REQUEST: invalid tracker_addr `{tracker_addr}`: {error}")
    })?;
    {
        let mut segments = endpoint.path_segments_mut().map_err(|()| {
            format!("INVALID_REQUEST: tracker_addr `{tracker_addr}` cannot be a base URL")
        })?;
        segments.pop_if_empty();
        segments.extend(["api", "cron", "runs", run_id, "deliver"]);
    }
    let mut payload = json!({ "message": message });
    if let Some(channels) = channels.filter(|items| !items.is_empty()) {
        payload["channels"] = json!(channels);
    }
    let response = client
        .post(endpoint)
        .json(&payload)
        .send()
        .await
        .map_err(|error| {
            format!("DAEMON_ROUTE_UNAVAILABLE: failed to reach hub daemon: {error}")
        })?;
    let status = response.status();
    let body_text = response
        .text()
        .await
        .map_err(|error| format!("DAEMON_ROUTE_UNAVAILABLE: unreadable hub response: {error}"))?;
    let parsed: Option<Value> = serde_json::from_str(&body_text).ok();
    if status.is_success() {
        return Ok(
            parsed.unwrap_or_else(|| json!({ "ok": true, "delivered": true, "runId": run_id }))
        );
    }
    if let Some(value) = parsed {
        let code = value["code"].as_str().unwrap_or("DELIVERY_FAILED");
        let err = value["error"]
            .as_str()
            .or_else(|| value["message"].as_str())
            .unwrap_or("cron delivery failed");
        return Err(format!("{code}: {err}"));
    }
    Err(format!(
        "DELIVERY_FAILED: hub returned HTTP {}: {}",
        status.as_u16(),
        body_text.trim()
    ))
}

/// Calls the running hub daemon's loopback `POST /api/cron/runs/{run_id}/deliver` endpoint using
/// a loopback-direct (`no_proxy`) client.
pub async fn deliver_cron_run_http(
    tracker_addr: &str,
    run_id: &str,
    message: &str,
    channels: Option<Vec<String>>,
) -> Result<Value, String> {
    let client = reqwest::Client::builder()
        .timeout(CRON_DELIVER_TIMEOUT)
        .no_proxy()
        .build()
        .unwrap_or_else(|_| reqwest::Client::new());
    deliver_cron_run_http_with_client(&client, tracker_addr, run_id, message, channels).await
}

#[async_trait]
impl ferryx_hub::mcp::CronDeliverRoute for DaemonCronDeliverRoute {
    async fn deliver_output(
        &self,
        run_id: &str,
        message: &str,
        channels: Option<Vec<String>>,
    ) -> Result<Value, String> {
        deliver_cron_run_http_with_client(
            &self.client,
            &self.tracker_addr,
            run_id,
            message,
            channels,
        )
        .await
    }
}

/// Forwards every writing `supervisor.request` (submit, adopt, a message with work, goal
/// control, memory) from `ferryx-cli mcp` to the daemon's `SupervisorRequestV1`, where the
/// peer check sees this MCP process: run from inside a Ferryx pane it is refused `FORBIDDEN`,
/// exactly like the CLI. Bounded by the CLI's goal timeout; a daemon that does not answer in
/// time is `SUPERVISOR_UNAVAILABLE` (the request may still commit; a replay with the same
/// `requestId` returns its result).
pub struct DaemonOwnerRoute;

pub struct DaemonAccountQuotaRoute;

#[async_trait::async_trait]
impl ferryx_hub::mcp::AccountQuotaRoute for DaemonAccountQuotaRoute {
    async fn read_quota(
        &self,
        host: Option<&str>,
        provider: Option<&str>,
    ) -> std::result::Result<serde_json::Value, String> {
        let provider_filter = match provider {
            None => None,
            Some("claude") => Some(crate::agent_accounts::AccountProvider::Claude),
            Some("codex") => Some(crate::agent_accounts::AccountProvider::Codex),
            Some(other) => {
                return Err(format!(
                    "INVALID_PARAMS: unsupported provider `{other}` (expected `claude` or `codex`)"
                ));
            }
        };
        let now_ms = crate::agent_accounts::now_ms();
        match host {
            None | Some("local") => {
                let quota = ferryx_foundation::blocking::run_blocking(move || {
                    let store = crate::agent_accounts::AgentAccountStore::from_env()?;
                    let file = store.load()?;
                    let view = crate::agent_accounts::accounts_view(file, now_ms);
                    Ok(crate::agent_accounts::project_accounts_quota(
                        view,
                        "local",
                        provider_filter,
                        now_ms,
                    ))
                })
                .await
                .map_err(|e| format!("ACCOUNT_QUOTA_ERROR: {}", e.message))?;
                serde_json::to_value(&quota).map_err(|e| format!("SERIALIZE_ERROR: {e}"))
            }
            Some(host_ref_name) => {
                let wait = ferryx_daemon_client::daemon::client::daemon_restart_wait_from_env();
                let client = crate::daemon::client::DaemonClient::existing_only(wait);
                let hosts = client
                    .paired_host_list()
                    .await
                    .map_err(|e| format!("{}: {}", e.code, e.message))?;
                let resolved =
                    ferryx_paired_host_runtime::host_ref::resolve_host(&hosts, host_ref_name)
                        .map_err(|miss| format!("{}: {}", miss.code, miss.message))?;
                let response = client
                    .paired_host_operation(
                        ferryx_daemon_client::paired_host::client::OperationRequest {
                            host_id: resolved.host_id.clone(),
                            generation: resolved.generation,
                            operation:
                                ferryx_daemon_client::paired_host::client::Operation::AgentAccounts,
                        },
                    )
                    .await
                    .map_err(|e| {
                        format!(
                            "REMOTE_QUOTA_FAILED: remote host `{}` returned {}",
                            resolved.host_id, e.code
                        )
                    })?;
                let raw_view = match response.result {
                    ferryx_daemon_client::paired_host::client::OperationResult::AgentAccounts(
                        v,
                    ) => v,
                    _ => {
                        return Err(
                            "INTERNAL: unexpected paired-host result for agent-accounts".to_owned()
                        );
                    }
                };
                let view: crate::agent_accounts::AgentAccountsView =
                    serde_json::from_value(raw_view).map_err(|_| {
                        "INVALID_REMOTE_RESPONSE: remote host returned an invalid agent-accounts payload"
                            .to_owned()
                    })?;
                let quota = crate::agent_accounts::project_accounts_quota(
                    view,
                    resolved.host_id,
                    provider_filter,
                    now_ms,
                );
                serde_json::to_value(&quota).map_err(|e| format!("SERIALIZE_ERROR: {e}"))
            }
        }
    }
}

#[async_trait]
impl ferryx_hub::mcp::OwnerRoute for DaemonOwnerRoute {
    async fn forward(
        &self,
        envelope: Value,
    ) -> Result<Value, ferryx_hub::supervisor::request::RequestFailure> {
        forward_to_daemon(envelope, true).await
    }
}

/// Sends one core tool call ([`ferryx_hub::supervisor::core_tools::envelope`]) to the running
/// hub over the same daemon route as the other forwarded supervisor requests.
pub async fn forward_core_call(
    envelope: Value,
) -> Result<Value, ferryx_hub::supervisor::request::RequestFailure> {
    forward_to_daemon(envelope, true).await
}

/// The stdio MCP server of one core turn: only the supervisor tools its credential grants.
pub fn run_core_mcp(credential: crate::cli::core_tools::CredentialSource) -> i32 {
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
    match runtime.block_on(ferryx_hub::mcp::serve_core(
        Arc::new(DaemonOwnerRoute),
        Arc::new(credential),
    )) {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("ferryx mcp: {error}");
            1
        }
    }
}

/// Sends one supervisor request envelope to this machine's daemon (`SupervisorRequestV1` as
/// the owner's CLI, `mcp` when `ferryx-cli mcp` forwards it), under the daemon's pane peer
/// check. On standby the daemon forwards it to the holder.
pub async fn forward_to_daemon(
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
            supervisor_id: None,
        };
        let bot = crate::cli::supervisor_bots::named_bot()
            .or_else(|| mcp.then(|| super::hosted_state().bot().cloned()).flatten());
        let exchange = crate::cli::supervisor_bots::exchange_for(
            bot,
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

/// `ferryx-cli mcp [--bot <id>]` — a stdio MCP server over this machine's daemon, for the bot
/// this machine hosts. For any other bot only `supervisor.request` works: the daemon sends it to
/// the bot's holder, and every other supervisor tool answers `SUPERVISOR_NOT_HOSTED`.
pub fn run_mcp(args: &[String]) -> i32 {
    let extra = match crate::cli::supervisor_bots::take_bot(args) {
        Ok(rest) => rest.get(2).map(|arg| format!("unexpected argument {arg}")),
        Err(crate::agent_control::UsageError(message)) => Some(message),
    };
    if let Some(message) = extra {
        eprintln!("ferryx mcp: {message}\nusage: ferryx-cli mcp [--bot <id>]");
        return 2;
    }
    if let Some(credential) = crate::cli::core_tools::credential() {
        return run_core_mcp(crate::cli::core_tools::CredentialSource::Environment(
            credential,
        ));
    }
    let requested = crate::cli::supervisor_bots::named_bot();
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
    chat_tokens::install_enrollment();
    runtime.block_on(async {
        let bridge = Arc::new(DaemonBridge::new(DaemonClient::new(), None));
        let hosted = read_hosted_bot().await;
        // On standby (or when this machine hosts no bot), the hub database is not this
        // machine's to serve: supervisor reads and writes are refused, and the file is never
        // opened (an empty in-memory store backs the agent tools only).
        let (lease_configured, hosts_default) = ferryx_foundation::task::spawn_blocking(|| {
            (mcp_lease_configured(), mcp_hosts_default())
        })
        .await
        .unwrap_or((true, false));
        // The bot whose database this process opens; the daemon must still host it.
        let served = hosted
            .bot()
            .filter(|bot| requested.as_ref().is_none_or(|named| named == *bot));
        let opened_bot = requested.as_ref().or(served).cloned().unwrap_or_default();
        let ask = move || {
            let opened_bot = opened_bot.clone();
            async move {
                let role = bound_role(ask_daemon_role().await, &opened_bot);
                trusted_role(role, hosts_default)
            }
        };
        let config = match served {
            Some(bot) => load_hub_config_for(bot).unwrap_or_default(),
            None => HubConfig::default(),
        };
        let (opened, standby) = match served {
            Some(bot) => {
                // The same database the daemon's hub opened: the config file path wins, then
                // FERRYX_HUB_DB, then the hosted bot's default.
                let path = config
                    .database_path
                    .clone()
                    .unwrap_or_else(|| ferryx_hub::hub::database_path_for(bot));
                if let Some(parent) = path.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                let role = ask().await;
                open_mcp_pool_for(&path, lease_configured, role.as_ref()).await
            }
            None => (
                ferryx_hub::storage::memory().await,
                Some(not_hosted_failure(&requested.unwrap_or_default(), &hosted)),
            ),
        };
        let started_on_standby = standby.is_some();
        ferryx_hub::holder::set_standby(standby);
        let pool = match opened {
            Ok(pool) => pool,
            Err(error) => {
                eprintln!("ferryx mcp: {error}");
                return 1;
            }
        };
        let tracker_addr = config
            .tracker_addr
            .clone()
            .unwrap_or_else(|| "127.0.0.1:9119".into());
        let context = Arc::new(ferryx_hub::mcp::McpContext {
            control: bridge.clone(),
            launcher: bridge,
            pool,
            meta_session_id: config.meta_session_id.unwrap_or_else(|| "meta".into()),
            tracker_token: config.tracker_owner_token.unwrap_or_default(),
            owner_route: Some(Arc::new(DaemonOwnerRoute)),
            cron_deliver: Some(Arc::new(DaemonCronDeliverRoute::new(tracker_addr))),
            account_quota: Some(Arc::new(DaemonAccountQuotaRoute)),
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
pub async fn open_mcp_pool_for(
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
pub async fn open_mcp_pool(
    path: &std::path::Path,
) -> Result<ferryx_hub::goals::SqlitePool, HubError> {
    ferryx_hub::storage::connect(path).await
}

#[cfg(test)]
mod cron_deliver_route_tests {
    use super::*;

    #[test]
    fn normalize_tracker_base_url_preserves_custom_port_and_maps_wildcard_hosts() {
        assert_eq!(
            normalize_tracker_base_url("127.0.0.1:9220"),
            "http://127.0.0.1:9220"
        );
        assert_eq!(
            normalize_tracker_base_url("0.0.0.0:9333/"),
            "http://127.0.0.1:9333"
        );
        assert_eq!(
            normalize_tracker_base_url("http://localhost:9444/"),
            "http://localhost:9444"
        );
        assert_eq!(normalize_tracker_base_url(""), "http://127.0.0.1:9119");
    }
}
