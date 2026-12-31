//! Supervisor bot management (plan per-supervisor-lease todo 7): one service behind the owner
//! socket (`DaemonRequest::SupervisorBots`: the CLI and the desktop) and the device routes
//! (`/api/v1/supervisor/bots*`). The registry lives on the account relay (D2); which bot this
//! machine hosts lives in `~/.ferryx/supervisors.json` and changes only through
//! [`super::lifecycle::switch_hosted_bot`].
//!
//! A switch or move runs in its own task ([`detached`]): the caller's admission stays bound to
//! the old bot, and a caller that hangs up must not leave the machine between two bots.
use std::sync::Arc;

use ferryx_hub::supervisor::request::RequestFailure;
use ferryx_hub::supervisor_home::SupervisorId;
use ferryx_hub::HubConfig;
use serde_json::{json, Value};

use super::{HostedBot, HUB_SERVER};
use crate::daemon::protocol::{DaemonRequest, SupervisorBotsAction};
use crate::daemon::supervisor_lease_client::LeaseTransport;
use crate::daemon::supervisor_lease_role::{
    SUPERVISOR_ACCOUNT_REQUIRED, SUPERVISOR_RELAY_TOO_OLD, SUPERVISOR_RELAY_TOO_OLD_HINT,
};
use crate::daemon_host::HubDaemonHost;
use crate::paired_host::client::Operation;
use crate::remote::protocol::{
    SupervisorBotAck, SupervisorBotCreate, SupervisorBotDelete, SupervisorBotEntry,
    SupervisorBotList, SupervisorBotOutcome, SupervisorBotRename, SupervisorBotRequest,
    SupervisorHolderLookup,
};
use crate::remote::relay_client::LeaseCallError;
use crate::remote::state::RemoteGatewayState;

/// A bot some machine hosts or holds cannot be deleted (D3); the relay's own code for a held one.
pub const SUPERVISOR_HOSTED: &str = "SUPERVISOR_HOSTED";
/// The relay could not be asked; nothing changed.
pub const SUPERVISOR_RELAY_UNREACHABLE: &str = "SUPERVISOR_RELAY_UNREACHABLE";
/// The bot's own config on this machine cannot be read; nothing changed.
pub const SUPERVISOR_CONFIG_INVALID: &str = "SUPERVISOR_CONFIG_INVALID";
/// The bot's hub did not open here; the previous bot is hosted again.
pub const SUPERVISOR_SWITCH_FAILED: &str = "SUPERVISOR_SWITCH_FAILED";
/// A hosting machine's memory group is its hosted bot (D9).
pub const SUPERVISOR_GROUP_IS_HOSTED: &str = "SUPERVISOR_GROUP_IS_HOSTED";

/// The final state of the bot this machine left waits for the relay.
pub const HANDOVER_PENDING: &str = "HANDOVER_PENDING";
pub const HANDOVER_FAILED: &str = "HANDOVER_FAILED";

/// How long a move waits for the lease client of the bot it just hosted.
#[cfg(not(any(test, feature = "test-support")))]
const LEASE_CLIENT_WAIT: std::time::Duration = std::time::Duration::from_secs(15);
/// The unit tests that reach the wait have no lease client at all.
#[cfg(any(test, feature = "test-support"))]
const LEASE_CLIENT_WAIT: std::time::Duration = std::time::Duration::from_millis(50);

/// How long `host` waits for the relay's first answer to the new bot's lease client.
const LEASE_SETTLE_WAIT: std::time::Duration = std::time::Duration::from_secs(15);

/// Runs one action. `by` names who asked, for the log.
pub async fn run(
    state: &Arc<RemoteGatewayState>,
    action: SupervisorBotsAction,
    by: &str,
) -> Result<Value, RequestFailure> {
    run_action(state, action, by).await.map_err(|mut failure| {
        failure.status = http_status(&failure);
        failure
    })
}

/// The HTTP status of the codes only bot management answers; any other code keeps its own.
fn http_status(failure: &RequestFailure) -> u16 {
    match failure.code.as_str() {
        "SUPERVISOR_NAME_INVALID" => 400,
        "SUPERVISOR_UNKNOWN" => 404,
        "SUPERVISOR_NAME_TAKEN"
        | SUPERVISOR_HOSTED
        | "SUPERVISOR_MOVE_PENDING"
        | "SUPERVISOR_DEFAULT_PROTECTED"
        | "SUPERVISOR_LIMIT_REACHED"
        | SUPERVISOR_CONFIG_INVALID
        | SUPERVISOR_GROUP_IS_HOSTED
        | SUPERVISOR_ACCOUNT_REQUIRED
        | SUPERVISOR_RELAY_TOO_OLD => 409,
        SUPERVISOR_RELAY_UNREACHABLE | SUPERVISOR_SWITCH_FAILED | "SUPERVISOR_UNAVAILABLE" => 503,
        _ => failure.status,
    }
}

async fn run_action(
    state: &Arc<RemoteGatewayState>,
    action: SupervisorBotsAction,
    by: &str,
) -> Result<Value, RequestFailure> {
    match action {
        SupervisorBotsAction::List => list(state).await,
        SupervisorBotsAction::Create { name } => {
            let ack = registry(state, true, |request_id| {
                SupervisorBotRequest::SupervisorBotCreate(SupervisorBotCreate { request_id, name })
            })
            .await?;
            changed_entry(state, ack)
        }
        SupervisorBotsAction::Rename {
            supervisor_id,
            name,
        } => {
            let bot = parse(&supervisor_id)?;
            let ack = registry(state, true, |request_id| {
                SupervisorBotRequest::SupervisorBotRename(SupervisorBotRename {
                    request_id,
                    supervisor_id: bot.to_string(),
                    name,
                })
            })
            .await?;
            changed_entry(state, ack)
        }
        SupervisorBotsAction::Delete { supervisor_id } => {
            let bot = parse(&supervisor_id)?;
            // Known without the relay, and true even before it heard what this machine hosts.
            if super::is_bot_hosted(&bot) {
                return Err(RequestFailure::new(
                    SUPERVISOR_HOSTED,
                    format!("this machine hosts supervisor bot '{bot}'; host another bot or run `ferryx-cli supervisor bots unhost` first"),
                ));
            }
            registry(state, true, |request_id| {
                SupervisorBotRequest::SupervisorBotDelete(SupervisorBotDelete {
                    request_id,
                    supervisor_id: bot.to_string(),
                })
            })
            .await?;
            publish(state);
            Ok(json!({ "deleted": bot.as_str() }))
        }
        SupervisorBotsAction::Host { supervisor_id } => {
            let bot = parse(&supervisor_id)?;
            let server = switching_daemon()?;
            claim_hosting(state, &bot).await?;
            let (hosted, reporting) = (bot.clone(), Arc::clone(state));
            let (changed, mut answer) = detached(async move {
                let switched = super::switch_hosted_bot(server, None, Some(bot.clone())).await;
                if !matches!(switched, Ok(None))
                    && !crate::supervisor_checkpoint::shared().hub_stopped()
                {
                    lease_settled().await;
                }
                // Also after a failed switch, which hosts the previous bot again.
                let mut answer = standing(&reporting, &bot).await;
                let replaced = switched?;
                answer["handover"] = handover_of(replaced.as_ref()).await;
                Ok((replaced.is_some(), answer))
            })
            .await?;
            tracing::info!(by, bot = %hosted, changed, reason = %answer["reason"]["code"], "supervisor bot hosted");
            publish(state);
            answer["changed"] = json!(changed);
            Ok(answer)
        }
        SupervisorBotsAction::Unhost { supervisor_id } => {
            // The bot the owner confirmed: the switch refuses when another one is hosted by then.
            let confirmed = supervisor_id.as_deref().map(parse).transpose()?;
            let server = switching_daemon()?;
            let reporting = Arc::clone(state);
            let (changed, handover) = detached(async move {
                let switched = super::switch_hosted_bot(server, confirmed, None).await;
                // Unreachable now: [`follow_hosting`] reports it once the relay is back.
                let _ = report_or_retry(&reporting).await;
                let left = switched?;
                Ok((left.is_some(), handover_of(left.as_ref()).await))
            })
            .await?;
            tracing::info!(by, changed, "supervisor bot unhosted");
            publish(state);
            Ok(json!({ "hostedBot": null, "changed": changed, "handover": handover }))
        }
        SupervisorBotsAction::Move { supervisor_id, to } => {
            move_bot(state, parse(&supervisor_id)?, &to, by).await
        }
        SupervisorBotsAction::StopSession { supervisor_id } => {
            owner_session(supervisor_id.as_deref(), true, by).await
        }
        SupervisorBotsAction::StartSession { supervisor_id } => {
            owner_session(supervisor_id.as_deref(), false, by).await
        }
        SupervisorBotsAction::SyncGroup { supervisor_id } => {
            let group = supervisor_id.as_deref().map(parse).transpose()?;
            if let Some(bot) = &group {
                known_holder(state, bot).await?;
            }
            super::set_memory_sync_group(group.clone()).await?;
            Ok(json!({ "memorySyncGroup": group.as_ref().map(SupervisorId::as_str) }))
        }
        SupervisorBotsAction::Call {
            supervisor_id,
            operation,
        } => call(state, parse(&supervisor_id)?, *operation).await,
        SupervisorBotsAction::Forward {
            supervisor_id,
            request,
        } => forward(state, parse(&supervisor_id)?, *request).await,
    }
}

/// The bot's supervisor session is not running on this machine: it hosts another bot, holds no
/// lease, or no hub generation runs.
pub const SUPERVISOR_NOT_RUNNING: &str = "SUPERVISOR_UNAVAILABLE";

/// Stops (`stop`) or starts the supervisor's own pane session for the owner, through the message
/// route of the running hub generation (`Messages::stop_session` / `start_session`), which keeps a
/// stopped session stopped until the owner starts it or writes to it. The caller was admitted as
/// the owner: the owner socket, or a Control device of this machine. Answers the session's status.
async fn owner_session(
    supervisor_id: Option<&str>,
    stop: bool,
    by: &str,
) -> Result<Value, RequestFailure> {
    use ferryx_hub::supervisor::messages::{self, SenderIn};
    use ferryx_hub::supervisor::pane_session::DEFAULT_SESSION;
    let not_running = || {
        RequestFailure::new(
            SUPERVISOR_NOT_RUNNING,
            "the supervisor is not running on this computer",
        )
    };
    if let Some(bot) = supervisor_id.map(parse).transpose()? {
        if !super::is_bot_hosted(&bot) {
            return Err(not_running());
        }
    }
    let (Some(route), Some((hub, _))) = (messages::installed(), super::supervisor_view()) else {
        return Err(not_running());
    };
    let owner = ferryx_hub::supervisor::admission::installation_owner(&hub.pool)
        .await
        .map_err(|error| RequestFailure::new(error.code(), error.to_string()))?;
    let owner = SenderIn::Person(owner);
    let done = if stop {
        route.stop_session(DEFAULT_SESSION, &owner).await
    } else {
        route
            .start_session(DEFAULT_SESSION, &owner)
            .await
            .map(|_| ())
    };
    done.map_err(|error| RequestFailure::new(&error.code, error.message))?;
    tracing::info!(
        by,
        stop,
        "supervisor session stopped or started by the owner"
    );
    let status = route
        .sessions()
        .status(DEFAULT_SESSION)
        .await
        .map_err(|error| RequestFailure::new(&error.code, error.message))?;
    Ok(json!({ "session": status }))
}

/// What a switch still owes the relay for the bot it `left`: `null` once the relay recorded the
/// bot's final state (or there was none to record), else what the next machine to take it gets.
pub async fn handover_of(left: Option<&super::LeftBot>) -> Value {
    let Some((left, bot)) = left.and_then(|left| Some((left, left.hosted.bot()?))) else {
        return Value::Null;
    };
    let lost = match crate::supervisor_final_release::kept(bot).await {
        Ok(Some(_)) => {
            send_kept_releases();
            return json!({
                "supervisorId": bot.as_str(),
                "code": HANDOVER_PENDING,
                "message": format!("the account relay has not recorded the final state of '{bot}' yet; until it does, a machine that takes the bot can only continue from the state recorded before, which misses what ran here since. This machine sends it by itself when the relay answers, so keep Ferryx running and connected here"),
            });
        }
        Ok(None) => left.lost.clone(),
        Err(error) => Some(format!(
            "this machine cannot read what it kept to tell the account relay ({error})"
        )),
    };
    let Some(lost) = lost else {
        return Value::Null;
    };
    json!({
        "supervisorId": bot.as_str(),
        "code": HANDOVER_FAILED,
        "message": format!("the final state of '{bot}' may not have reached the account relay: {lost}. The bot's hub database is still on this machine: host '{bot}' here again and unhost it to hand it over before another machine takes it"),
    })
}

/// Has [`follow_hosting`] send the kept final releases now.
pub fn send_kept_releases() {
    report_now().notify_one();
}

/// Waits until the relay answered the lease client of the bot just hosted and, when it gave this
/// machine the lease, until the hub imported the recorded state and started: the answer of
/// `host` and a list right after it then say what is true. A relay that does not answer in time
/// only leaves the holder unknown for now.
async fn lease_settled() {
    let Some(handle) = super::lease_handle() else {
        return;
    };
    let settled = async {
        let mut answered = handle.state().subscribe_first_answer();
        let _ = answered.wait_for(|answered| *answered).await;
        if handle.current_fence() != 0 && handle.is_holder_now() {
            let target = handle.current_fence();
            let mut followed = super::lease_followed().subscribe();
            let _ = followed
                .wait_for(|done| done.is_some_and(|fence| fence >= target))
                .await;
        }
    };
    let _ = tokio::time::timeout(LEASE_SETTLE_WAIT, settled).await;
}

/// Whether the lease follower still works on a lease this machine holds: the hub runs only after it
/// imported the recorded state.
fn hub_starting() -> bool {
    let Some(fence) = super::lease_handle()
        .filter(|handle| handle.current_fence() != 0 && handle.is_holder_now())
        .map(|handle| handle.current_fence())
    else {
        return false;
    };
    let Some((_, running)) = super::supervisor_view() else {
        return false;
    };
    // The slot is locked while a generation starts.
    let started = running.try_lock().is_ok_and(|slot| slot.is_some());
    !started
        && !super::lease_followed()
            .borrow()
            .is_some_and(|done| done >= fence)
}

/// Reports what this machine hosts and tells how `bot`, which it was just asked to run, stands:
/// its holder, whether this machine's hub is stopped, and in `reason` why the bot does not run
/// here, or runs here without the state its last holder reported (`null` otherwise).
async fn standing(state: &Arc<RemoteGatewayState>, bot: &SupervisorId) -> Value {
    let reported = report_or_retry(state).await;
    let holder = match &reported {
        Ok(Some(bots)) => find(bots, bot).and_then(|bot| bot.holder.clone()),
        _ => None,
    };
    let checkpoints = crate::supervisor_checkpoint::shared();
    let stopped = checkpoints.hub_stopped();
    let runs_here = !stopped && super::lease_gate().is_none_or(|gate| gate.allows_hub());
    let reason = if stopped {
        Some((
            "HUB_STOPPED".to_owned(),
            format!("the supervisor hub is stopped on this machine, so '{bot}' does not run here; run `ferryx hub start` on this machine"),
        ))
    } else if let Some((trouble, _)) = checkpoints.upgrade_refused() {
        Some((trouble.code, trouble.message))
    } else if let (true, Some(trouble)) = (runs_here, checkpoints.takeover_problem()) {
        Some((trouble.code, trouble.message))
    } else if runs_here && hub_starting() {
        Some((
            "SUPERVISOR_HUB_STARTING".to_owned(),
            format!("this machine holds '{bot}' and is still taking over its state; `ferryx-cli supervisor bots list` shows when something is wrong with it"),
        ))
    } else if let (false, Some(block)) = (runs_here, checkpoints.explained_block()) {
        Some((block.block.code().to_owned(), block.to_string()))
    } else if holder.is_some() {
        None
    } else if let Err(failure) = reported {
        let message = if runs_here {
            format!(
                "'{bot}' runs on this machine; no account relay records its holder: {}",
                failure.message
            )
        } else {
            failure.message
        };
        Some((failure.code, message))
    } else {
        Some((
            "LEASE_PENDING".to_owned(),
            format!("the relay has not given '{bot}' to this machine yet; it keeps asking, and `ferryx-cli supervisor bots list` shows the holder"),
        ))
    };
    json!({
        "hostedBot": bot.as_str(),
        "holder": holder,
        "stopped": stopped,
        "reason": reason.map(|(code, message)| json!({ "code": code, "message": message })),
    })
}

fn parse(raw: &str) -> Result<SupervisorId, RequestFailure> {
    SupervisorId::parse(raw).map_err(|error| {
        RequestFailure::new(
            ferryx_hub::supervisor_home::InvalidSupervisorId::CODE,
            error.to_string(),
        )
    })
}

/// The daemon whose hub a switch replaces. A daemon that runs no hub (`FERRYX_HUB=off`, or
/// another daemon of this home owns it) never set [`HUB_SERVER`]: a switch there would open a
/// second hub beside the one that runs.
fn switching_daemon() -> Result<Arc<dyn HubDaemonHost>, RequestFailure> {
    super::slot_get(&HUB_SERVER).ok_or_else(|| {
        RequestFailure::new(
            "SUPERVISOR_UNAVAILABLE",
            "this daemon does not run the supervisor hub, so it cannot change the hosted bot",
        )
    })
}

/// Runs `work` to its end in a task of its own: outside the request's admission and safe from
/// a caller that hangs up.
async fn detached<T: Send + 'static>(
    work: impl std::future::Future<Output = Result<T, RequestFailure>> + Send + 'static,
) -> Result<T, RequestFailure> {
    match ferryx_foundation::task::spawn(work).await {
        Ok(done) => done,
        Err(error) => Err(RequestFailure::new(
            "INTERNAL",
            format!("the supervisor bot change did not finish: {error}"),
        )),
    }
}

/// Every open view refetches the bot list and the hub state.
fn publish(state: &RemoteGatewayState) {
    crate::remote::server::agent_control_service::publish_supervisor_changed(
        state,
        json!({ "hub": "bots" }),
    );
}

fn changed_entry(
    state: &RemoteGatewayState,
    ack: SupervisorBotAck,
) -> Result<Value, RequestFailure> {
    publish(state);
    let bot = ack.bot.ok_or_else(|| {
        RequestFailure::new("INTERNAL", "the relay's answer names no supervisor bot")
    })?;
    Ok(json!({ "bot": entry_json(&bot, &super::hosted_state()) }))
}

/// One bot of the list. `state` is `held` while a machine holds its lease, `hosted` when a
/// machine (this one, or one of `hostedBy`) hosts it without a lease, else `free`.
fn entry_json(bot: &SupervisorBotEntry, hosted: &HostedBot) -> Value {
    let hosted_here = hosted
        .bot()
        .is_some_and(|here| here.as_str() == bot.supervisor_id)
        || super::hosted_bots()
            .iter()
            .any(|here| here.as_str() == bot.supervisor_id);
    let state = match &bot.holder {
        Some(_) => "held",
        None if hosted_here || !bot.hosted_by.is_empty() => "hosted",
        None => "free",
    };
    json!({
        "supervisorId": bot.supervisor_id,
        "name": bot.name,
        "createdAt": bot.created_at,
        "holder": bot.holder,
        "hostedBy": bot.hosted_by,
        "hostedHere": hosted_here,
        "state": state,
    })
}

/// The account's bots. Without a relay that serves the registry the list is what this machine
/// knows (`default` and the bot it hosts), and `registryError` says why.
async fn list(state: &Arc<RemoteGatewayState>) -> Result<Value, RequestFailure> {
    let asked = registry(state, false, |request_id| {
        SupervisorBotRequest::SupervisorBotList(SupervisorBotList {
            request_id,
            hosting: None,
            hosting_bots: None,
        })
    })
    .await;
    let hosted = super::hosted_state();
    let (mut bots, error) = match asked {
        Ok(ack) => (ack.bots.unwrap_or_default(), None),
        Err(failure) => (Vec::new(), Some(failure)),
    };
    // The relay answered and does not know the bot hosted here: the account no longer has it.
    let gone = hosted
        .bot()
        .filter(|here| error.is_none() && !here.is_default())
        .filter(|here| !bots.iter().any(|bot| bot.supervisor_id == here.as_str()))
        .map(ToString::to_string);
    let default = SupervisorId::default();
    for known in [Some(&default), hosted.bot()].into_iter().flatten() {
        if !bots.iter().any(|bot| bot.supervisor_id == known.as_str()) {
            bots.push(SupervisorBotEntry {
                supervisor_id: known.to_string(),
                name: known.to_string(),
                created_at: None,
                holder: None,
                hosted_by: Vec::new(),
            });
        }
    }
    let home = home()?;
    let settings = ferryx_foundation::blocking::run_blocking(move || {
        Ok(ferryx_hub::supervisor_home::load_supervisors_in(&home))
    })
    .await
    .map_err(|error| RequestFailure::new("INTERNAL", error.message))?;
    let group = settings
        .as_ref()
        .ok()
        .and_then(|settings| settings.effective_memory_sync_group())
        .map(ToString::to_string);
    let entries = bots.iter().map(|bot| {
        let mut entry = entry_json(bot, &hosted);
        if gone.as_deref() == Some(&bot.supervisor_id) {
            entry["state"] = json!("deleted");
        }
        if hosted
            .bot()
            .is_some_and(|here| here.as_str() == bot.supervisor_id)
        {
            if let Some(trouble) = crate::supervisor_checkpoint::shared().takeover_problem() {
                entry["warning"] = json!({ "code": trouble.code, "message": trouble.message });
            }
        }
        entry
    });
    let hosted_bots_strings: Vec<String> = super::hosted_bots()
        .into_iter()
        .map(|id| id.to_string())
        .collect();
    let mut value = json!({
        "machineId": super::lease_machine_id().await,
        "hostedBot": hosted.bot().map(SupervisorId::as_str),
        "hostedBots": hosted_bots_strings,
        "memorySyncGroup": group,
        "bots": entries.collect::<Vec<_>>(),
    });
    if let Err(error) = settings {
        value["settingsError"] = json!({ "code": error.code(), "message": error.to_string() });
    }
    if let Some(failure) = error {
        value["registryError"] = json!({ "code": failure.code, "message": failure.message });
    }
    Ok(value)
}

/// Orders this machine's hosting reports: the last one sent carries the newest state.
static HOSTING_REPORT: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Tells the relay what bots this machine hosts (`[]`: no bot), so no other machine deletes any
/// hosted bot (D3), and returns the account's bots. Populates both `hosting` (v2) and
/// `hosting_bots` (v3).
async fn send_hosting_bots(
    state: &Arc<RemoteGatewayState>,
    bots: &[SupervisorId],
) -> Result<Vec<SupervisorBotEntry>, RequestFailure> {
    let hosting = bots.first().map(ToString::to_string).unwrap_or_default();
    let hosting_bots: Vec<String> = bots.iter().map(ToString::to_string).collect();
    let ack = registry(state, false, |request_id| {
        SupervisorBotRequest::SupervisorBotList(SupervisorBotList {
            request_id,
            hosting: Some(hosting),
            hosting_bots: Some(hosting_bots),
        })
    })
    .await?;
    Ok(ack.bots.unwrap_or_default())
}

/// Tells the relay what this machine hosts (`None`: no bot), so no other machine deletes the bot
/// (D3), and returns the account's bots.
async fn send_hosting(
    state: &Arc<RemoteGatewayState>,
    bot: Option<&SupervisorId>,
) -> Result<Vec<SupervisorBotEntry>, RequestFailure> {
    let bots: Vec<SupervisorId> = bot.cloned().into_iter().collect();
    send_hosting_bots(state, &bots).await
}

fn find<'a>(bots: &'a [SupervisorBotEntry], id: &SupervisorId) -> Option<&'a SupervisorBotEntry> {
    bots.iter().find(|bot| bot.supervisor_id == id.as_str())
}

/// Reports `bot` as hosted here before the switch to it, so it cannot be deleted meanwhile, and
/// refuses a bot the account does not have. `default` exists on every account and needs no relay.
async fn claim_hosting(
    state: &Arc<RemoteGatewayState>,
    bot: &SupervisorId,
) -> Result<(), RequestFailure> {
    let claimed = {
        let _order = HOSTING_REPORT.lock().await;
        send_hosting(state, Some(bot)).await
    };
    match claimed {
        Ok(bots) if find(&bots, bot).is_some() => Ok(()),
        Ok(_) => {
            // The refused claim replaced the record of the bot that stays hosted here.
            let _ = report_or_retry(state).await;
            Err(RequestFailure::new(
                "SUPERVISOR_UNKNOWN",
                format!("the account has no supervisor bot '{bot}'"),
            ))
        }
        Err(_) if bot.is_default() => Ok(()),
        Err(failure) => {
            // The relay may have recorded the claim before its answer was lost.
            report_now().notify_one();
            Err(failure)
        }
    }
}

/// Wakes [`follow_hosting`]: the relay's record may name another bot than the one hosted here.
#[cfg(not(any(test, feature = "test-support")))]
static REPORT_NOW: std::sync::LazyLock<Arc<tokio::sync::Notify>> =
    std::sync::LazyLock::new(Arc::default);
#[cfg(any(test, feature = "test-support"))]
thread_local! {
    /// One daemon per test thread, so no test wakes another's follower or takes its wake.
    static REPORT_NOW: Arc<tokio::sync::Notify> = Arc::default();
}

fn report_now() -> Arc<tokio::sync::Notify> {
    #[cfg(not(any(test, feature = "test-support")))]
    return Arc::clone(&REPORT_NOW);
    #[cfg(any(test, feature = "test-support"))]
    return REPORT_NOW.with(Arc::clone);
}

/// [`report_hosting`], which [`follow_hosting`] repeats at once when the relay did not answer.
async fn report_or_retry(
    state: &Arc<RemoteGatewayState>,
) -> Result<Option<Vec<SupervisorBotEntry>>, RequestFailure> {
    let reported = report_hosting(state).await;
    if reported.is_err() {
        report_now().notify_one();
    }
    reported
}

/// Reports what this machine hosts now and returns the account's bots; `None` while a switch is
/// under way or supervisors.json cannot be read (the switch reports its own outcome).
async fn report_hosting(
    state: &Arc<RemoteGatewayState>,
) -> Result<Option<Vec<SupervisorBotEntry>>, RequestFailure> {
    let _order = HOSTING_REPORT.lock().await;
    let hosted = super::hosted_state();
    if matches!(hosted, HostedBot::Unreadable(_)) {
        return Ok(None);
    }
    let hosted_list = super::hosted_bots();
    let bots = send_hosting_bots(state, &hosted_list).await?;
    for bot in &hosted_list {
        if find(&bots, bot).is_none() {
            // Its lease is refused, so its hub does not run; its files stay for the owner.
            tracing::warn!(%bot, "the hosted supervisor bot no longer exists in the account; host another bot or run `ferryx-cli supervisor bots unhost`");
        }
    }
    Ok(Some(bots))
}

/// How long a report the relay did not answer waits before it is sent again.
const REPORT_RETRY: std::time::Duration = std::time::Duration::from_secs(60);

/// Sends the kept final releases ([`crate::supervisor_final_release`]) and reports what this
/// machine hosts at every relay session: at start, after an unhost made offline, after the relay
/// lost the record, and after an answer that was lost. Runs until the daemon hands the hub over.
pub async fn follow_hosting(state: Arc<RemoteGatewayState>) {
    let mut published = super::RELAY_PUBLISHED.subscribe();
    let report_now = report_now();
    loop {
        published.borrow_and_update();
        let Some(relay) = transport(&state) else {
            if published.changed().await.is_err() {
                return;
            }
            continue;
        };
        let mut session = relay.subscribe_capability();
        loop {
            let connected = *session.borrow_and_update() == Some(true);
            let retry = connected && {
                let released = crate::supervisor_final_release::send_kept(relay.as_ref()).await;
                let reported = report_hosting(&state).await;
                !released
                    || reported.is_err_and(|failure| failure.code == SUPERVISOR_RELAY_UNREACHABLE)
            };
            tokio::select! {
                changed = session.changed() => if changed.is_err() {
                    if published.changed().await.is_err() {
                        return;
                    }
                    break;
                },
                changed = published.changed() => {
                    if changed.is_err() {
                        return;
                    }
                    break;
                }
                () = report_now.notified() => {}
                () = tokio::time::sleep(REPORT_RETRY), if retry => {}
            }
        }
    }
}

/// Checks on the relay that `bot` exists and returns its live holder. `default` exists on every
/// account and needs no relay, so hosting it always works (its holder is then unknown).
async fn known_holder(
    state: &Arc<RemoteGatewayState>,
    bot: &SupervisorId,
) -> Result<Value, RequestFailure> {
    let asked = registry(state, false, |request_id| {
        SupervisorBotRequest::SupervisorHolderLookup(SupervisorHolderLookup {
            request_id,
            supervisor_id: bot.to_string(),
        })
    })
    .await;
    match asked {
        Ok(ack) => Ok(json!(ack.bot.and_then(|bot| bot.holder))),
        Err(_) if bot.is_default() => Ok(Value::Null),
        Err(failure) => Err(failure),
    }
}

/// Checks on the relay that the account still has `bot` (see [`known_holder`]), with the status a
/// device route answers.
pub async fn confirm_exists(
    state: &Arc<RemoteGatewayState>,
    bot: &SupervisorId,
) -> Result<(), RequestFailure> {
    known_holder(state, bot)
        .await
        .map(|_| ())
        .map_err(|mut failure| {
            failure.status = http_status(&failure);
            failure
        })
}

/// One registry request over the live relay control session. A refusal keeps the relay's code; a
/// change whose answer was lost is `OPERATION_OUTCOME_UNKNOWN`.
async fn registry(
    state: &Arc<RemoteGatewayState>,
    changes: bool,
    request: impl FnOnce(String) -> SupervisorBotRequest,
) -> Result<SupervisorBotAck, RequestFailure> {
    let Some(relay) = transport(state) else {
        return Err(if super::account_machine_id().await.is_some() {
            RequestFailure::new(
                SUPERVISOR_RELAY_UNREACHABLE,
                "this machine is not connected to its account relay",
            )
        } else {
            RequestFailure::new(
                SUPERVISOR_ACCOUNT_REQUIRED,
                "supervisor bots other than default need this machine enrolled in an account",
            )
        });
    };
    let request_id = uuid::Uuid::new_v4().to_string();
    let ack = match relay.bot_call(request(request_id.clone())).await {
        Ok(ack) if ack.request_id == request_id => ack,
        Ok(_) => {
            return Err(RequestFailure::new(
                SUPERVISOR_RELAY_UNREACHABLE,
                "the relay answered another request",
            ))
        }
        Err(LeaseCallError::Unsupported) => {
            return Err(RequestFailure::new(
                SUPERVISOR_RELAY_TOO_OLD,
                SUPERVISOR_RELAY_TOO_OLD_HINT,
            ))
        }
        Err(error @ (LeaseCallError::Dropped | LeaseCallError::Timeout)) if changes => {
            return Err(RequestFailure::new(
                "OPERATION_OUTCOME_UNKNOWN",
                format!("{error}; list the bots to learn the outcome"),
            ))
        }
        Err(error) => {
            return Err(RequestFailure::new(
                SUPERVISOR_RELAY_UNREACHABLE,
                error.to_string(),
            ))
        }
    };
    if ack.outcome == SupervisorBotOutcome::Ok {
        return Ok(ack);
    }
    let code = ack
        .reason_code
        .unwrap_or_else(|| SUPERVISOR_RELAY_UNREACHABLE.to_owned());
    let message = match &ack.conflict {
        _ if code == SUPERVISOR_HOSTED => "a machine still hosts this supervisor bot; `ferryx-cli supervisor bots list` names it, and hosting another bot or `supervisor bots unhost` there frees it".to_owned(),
        Some(conflict) => format!("the relay refused the supervisor bot request: {conflict:?}"),
        None => format!("the relay refused the supervisor bot request ({code})"),
    };
    let mut failure = RequestFailure::new(&code, message);
    if let Some(holder) = ack.bot.and_then(|bot| bot.holder) {
        failure.holder = Some((Some(holder.machine_id), holder.label));
    }
    Err(failure)
}

/// `bot` runs on machine `to`: this machine hosts it and takes its lease from the holder, and
/// any other machine is asked to do the same over the paired encrypted channel.
async fn move_bot(
    state: &Arc<RemoteGatewayState>,
    bot: SupervisorId,
    to: &str,
    by: &str,
) -> Result<Value, RequestFailure> {
    let server = switching_daemon()?;
    let here = super::lease_machine_id().await;
    if to != here && to != ferryx_hub::agent_control::LOCAL_HOST_ID {
        let moved =
            crate::supervisor_move::ask_machine_to_take(server.paired_hosts(), &bot, to).await;
        publish(state);
        return moved.map_err(move_failure);
    }
    claim_hosting(state, &bot).await?;
    let (state, by) = (Arc::clone(state), by.to_owned());
    let moved_bot = bot.clone();
    let moved = detached(async move {
        let mut left = None;
        let moved = host_and_take(&state, server, bot, &by, &mut left).await;
        if moved.is_ok() {
            lease_settled().await;
        }
        let mut answer = standing(&state, &moved_bot).await;
        answer["handover"] = handover_of(left.as_ref()).await;
        Ok((moved?, answer))
    })
    .await?;
    let (moved, mut answer) = moved;
    answer["machineId"] = json!(here);
    answer["moved"] = json!(moved);
    Ok(answer)
}

/// Hosts `bot` here and takes its lease, or hosts what ran before again. `left` is the bot that
/// gave way.
async fn host_and_take(
    state: &Arc<RemoteGatewayState>,
    server: Arc<dyn HubDaemonHost>,
    bot: SupervisorId,
    by: &str,
    left: &mut Option<super::LeftBot>,
) -> Result<bool, RequestFailure> {
    let checkpoints = crate::supervisor_checkpoint::shared();
    let under_way = checkpoints.begin_move();
    *left = super::switch_hosted_bot(Arc::clone(&server), None, Some(bot.clone())).await?;
    // The bot is asked to run here (D14), so an earlier `hub stop` on this machine ends with the
    // move; it stands again when the move fails.
    let stopped = super::supervisor_launch().filter(|_| checkpoints.hub_stopped());
    let started = match &stopped {
        Some(launch) => ferryx_hub::control::clear_stopped(&launch.hub.pool)
            .await
            .map(|()| checkpoints.set_hub_stopped(false))
            .map_err(|error| RequestFailure::new("INTERNAL", error.to_string())),
        None => Ok(()),
    };
    let taken = match started {
        Ok(()) => take_lease(state, &server, &bot, by).await,
        Err(failure) => Err(failure),
    };
    if let (Err(_), Some(launch)) = (&taken, &stopped) {
        checkpoints.set_hub_stopped(true);
        if let Err(error) = ferryx_hub::control::mark_stopped(&launch.hub.pool).await {
            tracing::warn!(%error, "this machine's hub stop was not put back after a failed move");
        }
    }
    drop(under_way);
    // Back to the bot this machine ran, unless another switch replaced this one meanwhile.
    if let (Err(failure), Some(previous)) = (&taken, left.as_ref()) {
        let before = previous.hosted.bot().cloned();
        match super::switch_hosted_bot(server, Some(bot.clone()), before).await {
            Err(error) if error.code != super::SUPERVISOR_NOT_HOSTED => {
                tracing::warn!(code = %error.code, "the previous supervisor bot did not come back: {}", error.message);
            }
            _ => {}
        }
        tracing::warn!(%bot, code = %failure.code, "supervisor bot move failed: {}", failure.message);
    }
    taken
}

/// Takes `bot`'s lease once its lease client runs, bound to `bot` so a concurrent switch refuses
/// the move instead of moving the other bot.
async fn take_lease(
    state: &Arc<RemoteGatewayState>,
    server: &Arc<dyn HubDaemonHost>,
    bot: &SupervisorId,
    by: &str,
) -> Result<bool, RequestFailure> {
    let installed = async {
        loop {
            // Armed before the handle is read, so a client installed from here on wakes it.
            let installed = super::LEASE_INSTALLED.notified();
            tokio::pin!(installed);
            installed.as_mut().enable();
            if super::lease_handle().is_some() {
                break;
            }
            installed.await;
        }
    };
    if tokio::time::timeout(LEASE_CLIENT_WAIT, installed)
        .await
        .is_err()
    {
        return Err(RequestFailure::new(
            "SUPERVISOR_UNAVAILABLE",
            "the supervisor lease client did not start; is this machine connected to its account relay?",
        ));
    }
    let (moved, switched) = super::with_admitted(
        Some(bot.clone()),
        crate::supervisor_move::move_supervisor_here(
            state,
            server.paired_hosts(),
            false,
            false,
            by,
        ),
    )
    .await;
    match switched {
        Some(failure) => Err(failure),
        None => moved.map_err(|error| {
            let mut failure = move_failure(error);
            if failure.code == crate::supervisor_checkpoint::SUPERVISOR_FORCE_REQUIRED {
                failure.message.push_str(". A bot move has no force: run `ferryx-cli supervisor bots host <id>` on the machine that should run the bot, and its answer says how to get the newest state or go on without it");
            }
            failure
        }),
    }
}

fn move_failure(error: crate::supervisor_checkpoint::MoveError) -> RequestFailure {
    let mut failure = RequestFailure::new(&error.code, error.message);
    failure.status = error.status;
    let text = |key: &str| {
        error
            .details
            .get(key)
            .and_then(Value::as_str)
            .map(str::to_owned)
    };
    let holder = (text("holderMachineId"), text("holderLabel"));
    if holder != (None, None) {
        failure.holder = Some(holder);
    }
    failure
}

/// The owner's operation for a bot another machine holds, over the existing peer routes (D18).
/// Only the supervisor operations are sent, and only when they name `bot` themselves.
async fn call(
    state: &Arc<RemoteGatewayState>,
    bot: SupervisorId,
    operation: Operation,
) -> Result<Value, RequestFailure> {
    let named = match &operation {
        Operation::SupervisorRead { supervisor_id, .. }
        | Operation::SupervisorConverse { supervisor_id, .. }
        | Operation::SupervisorControl { supervisor_id, .. }
        | Operation::SupervisorPeerChat { supervisor_id, .. } => supervisor_id.as_deref(),
        Operation::SupervisorRequest { envelope } => envelope["supervisorId"].as_str(),
        _ => None,
    };
    if named != Some(bot.as_str()) {
        return Err(RequestFailure::new(
            "INVALID_REQUEST",
            "a call to another machine's bot must be a supervisor operation naming that bot",
        ));
    }
    let (relay, hosts) = foreign_channel(state)?;
    super::foreign_bot::call_foreign_bot(relay.as_ref(), &hosts, &bot, operation).await
}

/// The desktop's own request for a bot another machine holds (D18), answered by that machine.
async fn forward(
    state: &Arc<RemoteGatewayState>,
    bot: SupervisorId,
    request: DaemonRequest,
) -> Result<Value, RequestFailure> {
    let (relay, hosts) = foreign_channel(state)?;
    // Boxed: the daemon's request-dispatch stack.
    let answer = Box::pin(super::foreign_bot::forward_over(
        &super::HOLDER_LOOKUP,
        &super::foreign_bot::foreign_link(&bot),
        relay.as_ref(),
        &hosts,
        &super::holder_link::AccountService,
        state,
        &bot,
        &request,
    ))
    .await?;
    serde_json::to_value(answer).map_err(|error| RequestFailure::new("INTERNAL", error.to_string()))
}

/// The relay and the paired machines another machine's bot is reached through.
fn foreign_channel(
    state: &Arc<RemoteGatewayState>,
) -> Result<
    (
        Arc<dyn LeaseTransport>,
        super::holder_link::ServicePairedHosts,
    ),
    RequestFailure,
> {
    let relay = transport(state).ok_or_else(|| {
        RequestFailure::new(
            SUPERVISOR_RELAY_UNREACHABLE,
            "this machine is not connected to its account relay",
        )
    })?;
    let hosts = state.paired_hosts().ok_or_else(|| {
        RequestFailure::new(
            "SUPERVISOR_UNAVAILABLE",
            "this daemon has no paired machines service",
        )
    })?;
    Ok((relay, super::holder_link::ServicePairedHosts(hosts)))
}

/// The live relay control session.
fn transport(state: &RemoteGatewayState) -> Option<Arc<dyn LeaseTransport>> {
    #[cfg(any(test, feature = "test-support"))]
    if let Some(env) = test_env() {
        return env.relay;
    }
    let relay = state.relay_client.read().clone()?;
    Some(Arc::new(relay))
}

/// The home whose `.ferryx/supervisors.json` names what this machine hosts.
pub fn home() -> Result<std::path::PathBuf, RequestFailure> {
    #[cfg(any(test, feature = "test-support"))]
    if let Some(env) = test_env() {
        return Ok(env.home);
    }
    ferryx_hub::hub_env::home_dir().ok_or_else(|| {
        RequestFailure::new(
            "SUPERVISOR_UNAVAILABLE",
            "cannot resolve the home directory of supervisors.json",
        )
    })
}

/// Opens the hub of the bot a switch names.
pub async fn open(server: Arc<dyn HubDaemonHost>, config: HubConfig) -> Result<(), String> {
    #[cfg(any(test, feature = "test-support"))]
    if let Some(env) = test_env() {
        return (env.open)(config).await;
    }
    super::open_hub(server, config).await
}

/// What a unit test puts in place of the owner's home, the relay and the hub open.
#[cfg(any(test, feature = "test-support"))]
#[derive(Clone)]
pub struct TestEnv {
    pub home: std::path::PathBuf,
    pub relay: Option<Arc<dyn LeaseTransport>>,
    pub open: Arc<
        dyn Fn(HubConfig) -> futures_util::future::BoxFuture<'static, Result<(), String>>
            + Send
            + Sync,
    >,
    /// The other machines of the account a move or a pull reaches, instead of the paired channel.
    pub peer: Option<Arc<dyn crate::supervisor_checkpoint::MovePeer>>,
}

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    static TEST_ENV: std::cell::RefCell<Option<TestEnv>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(any(test, feature = "test-support"))]
pub fn set_test_env(env: Option<TestEnv>) {
    TEST_ENV.with(|slot| *slot.borrow_mut() = env);
}

#[cfg(any(test, feature = "test-support"))]
fn test_env() -> Option<TestEnv> {
    TEST_ENV.with(|slot| slot.borrow().clone())
}

#[cfg(any(test, feature = "test-support"))]
pub fn test_peer() -> Option<Arc<dyn crate::supervisor_checkpoint::MovePeer>> {
    test_env()?.peer
}

/// An account relay's bot registry with the refusals of `account/supervisor_bots.rs`.
#[cfg(any(test, feature = "test-support"))]
pub struct TestRegistry {
    pub bots: parking_lot::Mutex<Vec<SupervisorBotEntry>>,
    /// While set, no request reaches the relay.
    pub down: std::sync::atomic::AtomicBool,
    capability: tokio::sync::watch::Sender<Option<bool>>,
}

#[cfg(any(test, feature = "test-support"))]
impl TestRegistry {
    /// `(id, holding machine)` of each bot, named as its id.
    pub fn new(bots: &[(&str, Option<&str>)]) -> Arc<Self> {
        let entry = |(id, holder): &(&str, Option<&str>)| SupervisorBotEntry {
            supervisor_id: (*id).to_owned(),
            name: (*id).to_owned(),
            created_at: None,
            holder: holder.map(|machine| crate::remote::protocol::SupervisorBotHolder {
                machine_id: machine.to_owned(),
                label: None,
                fence: 1,
                expires_in_secs: 60,
            }),
            hosted_by: Vec::new(),
        };
        Arc::new(Self {
            bots: parking_lot::Mutex::new(bots.iter().map(entry).collect()),
            down: std::sync::atomic::AtomicBool::new(false),
            capability: tokio::sync::watch::channel(Some(true)).0,
        })
    }
}

#[cfg(any(test, feature = "test-support"))]
#[async_trait::async_trait]
impl LeaseTransport for TestRegistry {
    fn subscribe_capability(&self) -> tokio::sync::watch::Receiver<Option<bool>> {
        self.capability.subscribe()
    }

    async fn call(
        &self,
        _request: crate::remote::protocol::SupervisorLeaseRequest,
    ) -> Result<crate::remote::protocol::SupervisorLeaseAck, LeaseCallError> {
        Err(LeaseCallError::NotConnected)
    }

    async fn bot_call(
        &self,
        request: SupervisorBotRequest,
    ) -> Result<SupervisorBotAck, LeaseCallError> {
        use SupervisorBotRequest as R;
        if self.down.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(LeaseCallError::NotConnected);
        }
        let mut bots = self.bots.lock();
        let taken = |bots: &[SupervisorBotEntry], name: &str| bots.iter().any(|b| b.name == name);
        let find = |bots: &[SupervisorBotEntry], id: &str| {
            bots.iter().position(|bot| bot.supervisor_id == id)
        };
        let (request_id, answer) = match request {
            R::SupervisorBotList(list) => (list.request_id, Ok((Some(bots.clone()), None))),
            R::SupervisorBotCreate(create) => {
                let answer = if taken(&bots, &create.name) {
                    Err("SUPERVISOR_NAME_TAKEN")
                } else {
                    let bot = SupervisorBotEntry {
                        supervisor_id: format!("b-{}", bots.len()),
                        name: create.name,
                        created_at: None,
                        holder: None,
                        hosted_by: Vec::new(),
                    };
                    bots.push(bot.clone());
                    Ok((None, Some(bot)))
                };
                (create.request_id, answer)
            }
            R::SupervisorBotRename(rename) => {
                let answer = match find(&bots, &rename.supervisor_id) {
                    None => Err("SUPERVISOR_UNKNOWN"),
                    Some(_) if taken(&bots, &rename.name) => Err("SUPERVISOR_NAME_TAKEN"),
                    Some(at) => {
                        bots[at].name = rename.name;
                        Ok((None, Some(bots[at].clone())))
                    }
                };
                (rename.request_id, answer)
            }
            R::SupervisorBotDelete(delete) => {
                let answer = match find(&bots, &delete.supervisor_id) {
                    None => Err("SUPERVISOR_UNKNOWN"),
                    Some(at) if bots[at].holder.is_some() => Err("SUPERVISOR_HOSTED"),
                    Some(at) => {
                        bots.remove(at);
                        Ok((None, None))
                    }
                };
                (delete.request_id, answer)
            }
            R::SupervisorHolderLookup(lookup) => {
                let answer = match find(&bots, &lookup.supervisor_id) {
                    None => Err("SUPERVISOR_UNKNOWN"),
                    Some(at) => Ok((None, Some(bots[at].clone()))),
                };
                (lookup.request_id, answer)
            }
            R::SupervisorTokenClaim(claim) => panic!("bot management claims no token: {claim:?}"),
        };
        let (outcome, (bots, bot), reason_code) = match answer {
            Ok(answer) => (SupervisorBotOutcome::Ok, answer, None),
            Err(code) => (
                SupervisorBotOutcome::Refused,
                (None, None),
                Some(code.to_owned()),
            ),
        };
        Ok(SupervisorBotAck {
            request_id,
            outcome,
            bots,
            bot,
            reason_code,
            conflict: None,
            claim_revision: None,
        })
    }
}
