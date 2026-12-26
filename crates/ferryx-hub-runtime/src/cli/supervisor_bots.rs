//! `ferryx-cli supervisor bots ...` (the account's supervisor bots and which one this machine
//! hosts), and the `--bot <id>` argument every other supervisor command takes (plan
//! per-supervisor-lease D6): `FERRYX_SUPERVISOR_BOT` when absent, else the bot this machine
//! hosts. A command served by the daemon reaches another machine's bot through its holder; one
//! that works on this machine's hub is refused `SUPERVISOR_NOT_HOSTED`.

use ferryx_hub::supervisor::request::RequestFailure;
use ferryx_hub::supervisor_home::SupervisorId;
use serde_json::Value;

use super::supervisor_goal::{exchange_once, GOAL_CLI_TIMEOUT};
use crate::agent_control::{failure, UsageError, EXIT_INVALID, EXIT_OK};
use crate::daemon::protocol::{
    DaemonRequest, DaemonResponse, SupervisorBotsAction, SupervisorDispatchAction,
};
use crate::paired_host::client::Operation;
use crate::remote::server::supervisor_api::peer::SupervisorPeerControl;
use ferryx_agent_control_proto::fence::SUPERVISOR_BOTS_CAPABILITY;

pub const BOTS_USAGE: &str = "usage: ferryx-cli supervisor bots list [--json]\n       ferryx-cli supervisor bots create <name> [--json]\n       ferryx-cli supervisor bots rename <id> <name> [--json]\n       ferryx-cli supervisor bots host <id> [--json]\n       ferryx-cli supervisor bots unhost [--json]\n       ferryx-cli supervisor bots move <id> --to <machine> [--json]\n       ferryx-cli supervisor bots delete <id> [--json]\n       ferryx-cli supervisor bots sync-group <id>|none [--json]\n  move: <machine> is a machine id, a paired host's id or label, or local\n  sync-group: the bot whose agent memory this machine syncs while it hosts none";

/// Names the bot of a supervisor command run without `--bot`.
pub const BOT_ENV: &str = "FERRYX_SUPERVISOR_BOT";

#[cfg(not(any(test, feature = "test-support")))]
static NAMED_BOT: std::sync::OnceLock<SupervisorId> = std::sync::OnceLock::new();
#[cfg(any(test, feature = "test-support"))]
thread_local! {
    static NAMED_BOT: std::cell::RefCell<Option<SupervisorId>> =
        const { std::cell::RefCell::new(None) };
}

/// The bot this command names with `--bot` or the environment; `None` means the hosted one.
pub fn named_bot() -> Option<SupervisorId> {
    #[cfg(not(any(test, feature = "test-support")))]
    return NAMED_BOT.get().cloned();
    #[cfg(any(test, feature = "test-support"))]
    NAMED_BOT.with(|bot| bot.borrow().clone())
}

#[cfg(any(test, feature = "test-support"))]
pub fn set_named_bot(bot: Option<SupervisorId>) {
    NAMED_BOT.with(|slot| *slot.borrow_mut() = bot);
}

/// Splits `--bot <id>` off `args`; `env` is the id used when the flag is absent.
fn split_bot(
    args: &[String],
    env: Option<&str>,
) -> Result<(Vec<String>, Option<SupervisorId>), UsageError> {
    let mut rest = args.to_vec();
    let mut named = env.map(str::to_owned).filter(|id| !id.is_empty());
    if let Some(index) = rest.iter().position(|arg| arg == "--bot") {
        if index + 1 >= rest.len() {
            return Err(UsageError("--bot needs a supervisor bot id".into()));
        }
        named = rest.drain(index..=index + 1).nth(1);
        if rest.iter().any(|arg| arg == "--bot") {
            return Err(UsageError("--bot may be given once".into()));
        }
    }
    let bot = named
        .map(|id| SupervisorId::parse(&id).map_err(|error| UsageError(format!("--bot: {error}"))))
        .transpose()?;
    Ok((rest, bot))
}

/// Takes the process's `--bot` off `args` and remembers it for [`named_bot`]. Called once, where
/// a supervisor command starts.
pub fn take_bot(args: &[String]) -> Result<Vec<String>, UsageError> {
    let env = std::env::var(BOT_ENV).ok();
    let (rest, bot) = split_bot(args, env.as_deref())?;
    #[cfg(not(any(test, feature = "test-support")))]
    if let Some(bot) = bot {
        NAMED_BOT.get_or_init(|| bot);
    }
    #[cfg(any(test, feature = "test-support"))]
    set_named_bot(bot);
    Ok(rest)
}

/// [`take_bot`] for a command that works on this machine's own hub (its files or its control
/// socket): naming a bot this machine does not host is refused. `Err` is the exit code.
pub fn take_hosted_bot(args: &[String]) -> Result<Vec<String>, i32> {
    let rest = take_bot(args).map_err(|UsageError(message)| {
        eprintln!("{message}");
        EXIT_INVALID
    })?;
    if let Some(bot) = named_bot() {
        let hosted = crate::hub_runtime::read_hosted_bot_in(home_dir().as_deref());
        if hosted.bot() != Some(&bot) {
            let refusal = crate::hub_runtime::not_hosted_failure(&bot, &hosted);
            eprintln!("{}: {}", refusal.code, refusal.message);
            return Err(crate::agent_control::EXIT_REFUSED);
        }
    }
    Ok(rest)
}

fn home_dir() -> Option<std::path::PathBuf> {
    #[cfg(any(test, feature = "test-support"))]
    if let Some(home) = TEST_HOME.with(|home| home.borrow().clone()) {
        return Some(home);
    }
    ferryx_hub::hub_env::home_dir()
}

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    static TEST_HOME: std::cell::RefCell<Option<std::path::PathBuf>> =
        const { std::cell::RefCell::new(None) };
    static TEST_SOCKET: std::cell::RefCell<Option<std::path::PathBuf>> =
        const { std::cell::RefCell::new(None) };
}

/// The socket a test's fake daemon listens on, in place of the running daemon's.
#[cfg(all(any(test, feature = "test-support"), unix))]
pub fn test_daemon_socket() -> Option<std::path::PathBuf> {
    TEST_SOCKET.with(|socket| socket.borrow().clone())
}

/// The config and database of the bot this command works on, which this machine must host.
pub async fn hosted_database(
) -> Result<(ferryx_hub::HubConfig, std::path::PathBuf), RequestFailure> {
    let hosted = crate::hub_runtime::read_hosted_bot_in(home_dir().as_deref());
    let bot = crate::hub_runtime::require_hosted_bot_against(
        &hosted,
        named_bot().as_ref().map(SupervisorId::as_str),
        crate::hub_runtime::AbsentBot::Hosted,
    )?;
    let config = crate::hub_runtime::load_hub_config_for(&bot)
        .map_err(|error| RequestFailure::new("INVALID_REQUEST", format!("hub config: {error}")))?;
    let path = config
        .database_path
        .clone()
        .unwrap_or_else(|| ferryx_hub::hub::database_path_for(&bot));
    Ok((config, path))
}

/// How the holder serves `request` for `bot`: the existing peer operation (D18) and the daemon
/// answer its result is. `None` for a request with no peer operation.
type HolderServed = (Operation, fn(Value) -> DaemonResponse);

fn holder_operation(
    request: &DaemonRequest,
    bot: &SupervisorId,
) -> Result<Option<HolderServed>, (Value, i32)> {
    use SupervisorPeerControl as Control;
    let (action, answer): (Control, fn(Value) -> DaemonResponse) = match request {
        DaemonRequest::SupervisorGoal { request, .. } => (
            Control::Goal {
                request: request.clone(),
            },
            |snapshot| DaemonResponse::SupervisorGoalOk { snapshot },
        ),
        DaemonRequest::SupervisorEngine { request, .. } => (
            Control::Engine {
                request: request.clone(),
            },
            |snapshot| DaemonResponse::SupervisorEngineOk { snapshot },
        ),
        DaemonRequest::SupervisorDispatch {
            request:
                SupervisorDispatchAction::Submit {
                    host_id: Some(_), ..
                },
            ..
        } => {
            return Err(failure(
                "INVALID_REQUEST",
                "--host names a machine as this machine knows it; submit into a chosen pane on the machine that holds the bot",
            ))
        }
        DaemonRequest::SupervisorDispatch { request, .. } => (
            Control::Dispatch {
                request: request.clone(),
            },
            |result| DaemonResponse::SupervisorDispatchOk { result },
        ),
        DaemonRequest::SupervisorRequestV1 { envelope, .. } => {
            let mut envelope = envelope.clone();
            if let Some(fields) = envelope.as_object_mut() {
                fields.insert("supervisorId".into(), bot.as_str().into());
            }
            return Ok(Some((Operation::SupervisorRequest { envelope }, |receipt| {
                DaemonResponse::SupervisorRequestV1Ok { receipt }
            })));
        }
        _ => return Ok(None),
    };
    let action =
        serde_json::to_value(&action).map_err(|error| failure("INTERNAL", &error.to_string()))?;
    Ok(Some((
        Operation::SupervisorControl {
            action,
            supervisor_id: Some(bot.to_string()),
        },
        answer,
    )))
}

/// [`exchange_once`] for `bot`. When this machine does not host it, the daemon sends the same
/// request (its request id unchanged) to the machine that holds it.
pub async fn exchange_for(
    bot: Option<SupervisorId>,
    capability: &str,
    mut request: DaemonRequest,
    mutates: bool,
) -> Result<DaemonResponse, (Value, i32)> {
    request.set_supervisor_id(bot.as_ref().map(ToString::to_string));
    let held_elsewhere = bot.as_ref().map(|bot| holder_operation(&request, bot));
    let answer = exchange_once(capability, request, mutates).await?;
    let (Some(bot), Some(held_elsewhere)) = (bot, held_elsewhere) else {
        return Ok(answer);
    };
    if !matches!(&answer, DaemonResponse::Error { code, .. }
        if code.as_deref() == Some(ferryx_hub::holder::SUPERVISOR_NOT_HOSTED))
    {
        return Ok(answer);
    }
    let Some((operation, served)) = held_elsewhere? else {
        return Ok(answer);
    };
    let call = DaemonRequest::SupervisorBots {
        request: SupervisorBotsAction::Call {
            supervisor_id: bot.to_string(),
            operation: Box::new(operation),
        },
    };
    Ok(
        match exchange_once(SUPERVISOR_BOTS_CAPABILITY, call, mutates).await? {
            DaemonResponse::SupervisorControlOk { result } => served(result),
            other => other,
        },
    )
}

/// Parse `ferryx-cli supervisor bots ...` (`args[0]` is the binary).
pub fn parse_bots_cli(args: &[String]) -> Result<SupervisorBotsAction, UsageError> {
    let words: Vec<&str> = args
        .iter()
        .skip(3)
        .map(String::as_str)
        .filter(|word| *word != "--json")
        .collect();
    if words.iter().skip(1).any(|word| word.trim().is_empty()) {
        return Err(UsageError(BOTS_USAGE.into()));
    }
    let id = |raw: &str| {
        SupervisorId::parse(raw)
            .map(|bot| bot.to_string())
            .map_err(|error| UsageError(format!("{error}\n{BOTS_USAGE}")))
    };
    Ok(match words.as_slice() {
        ["list"] => SupervisorBotsAction::List,
        ["create", name] if !name.starts_with("--") => SupervisorBotsAction::Create {
            name: (*name).to_owned(),
        },
        ["rename", bot, name] if !name.starts_with("--") => SupervisorBotsAction::Rename {
            supervisor_id: id(bot)?,
            name: (*name).to_owned(),
        },
        ["host", bot] => SupervisorBotsAction::Host {
            supervisor_id: id(bot)?,
        },
        ["unhost"] => SupervisorBotsAction::Unhost {
            supervisor_id: None,
        },
        ["move", bot, "--to", to] | ["move", "--to", to, bot] => SupervisorBotsAction::Move {
            supervisor_id: id(bot)?,
            to: (*to).to_owned(),
        },
        ["delete", bot] => SupervisorBotsAction::Delete {
            supervisor_id: id(bot)?,
        },
        ["sync-group", "none"] => SupervisorBotsAction::SyncGroup {
            supervisor_id: None,
        },
        ["sync-group", bot] => SupervisorBotsAction::SyncGroup {
            supervisor_id: Some(id(bot)?),
        },
        _ => return Err(UsageError(BOTS_USAGE.into())),
    })
}

/// The JSON and exit code a daemon reply maps to; a refusal keeps its code and HTTP status.
fn bots_outcome_of(response: DaemonResponse) -> (Value, i32) {
    match response {
        DaemonResponse::SupervisorControlOk { result } => {
            let mut value = serde_json::json!({ "ok": true });
            if let (Some(out), Value::Object(fields)) = (value.as_object_mut(), result) {
                out.extend(fields);
            }
            (value, EXIT_OK)
        }
        other => super::supervisor_request::outcome_of(other),
    }
}

/// Run `ferryx-cli supervisor bots ...`: the JSON value it prints and its exit code.
pub fn bots_cli(args: &[String]) -> (Value, i32) {
    let action = match parse_bots_cli(args) {
        Ok(action) => action,
        Err(UsageError(message)) => {
            let (value, _) = failure("INVALID_REQUEST", &message);
            return (value, EXIT_INVALID);
        }
    };
    let mutates = action.mutates();
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => return failure("INTERNAL", &error.to_string()),
    };
    runtime.block_on(async {
        let request = DaemonRequest::SupervisorBots { request: action };
        let exchange = exchange_once(SUPERVISOR_BOTS_CAPABILITY, request, mutates);
        match tokio::time::timeout(GOAL_CLI_TIMEOUT, exchange).await {
            Ok(Ok(response)) => bots_outcome_of(response),
            Ok(Err(failed)) => failed,
            Err(_) if mutates => failure(
                "OPERATION_OUTCOME_UNKNOWN",
                "the daemon did not answer before the wait budget elapsed; list the bots to learn the outcome",
            ),
            Err(_) => failure(
                "TIMEOUT",
                "the daemon did not answer before the wait budget elapsed",
            ),
        }
    })
}

#[cfg(all(any(test, feature = "test-support"), unix))]
#[path = "supervisor_bots_tests.rs"]
pub mod tests;
