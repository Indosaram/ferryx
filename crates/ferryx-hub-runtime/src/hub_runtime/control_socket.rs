use super::*;
use std::path::Path;
use std::path::PathBuf;

/// One parsed control.sock request with an optional `supervisorId` targeting a specific hosted
/// bot (defaulting to the machine's primary hosted bot when omitted).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ControlRequestEnvelope {
    #[serde(
        default,
        alias = "supervisor_id",
        skip_serializing_if = "Option::is_none"
    )]
    pub supervisor_id: Option<ferryx_hub::supervisor_home::SupervisorId>,
}

/// Parses one JSON control line into `(ControlOp, Option<SupervisorId>)`, extracting optional
/// `supervisorId` / `supervisor_id` before delegating strict op parsing to
/// [`ferryx_hub::control::parse_control`].
pub fn parse_control_request(
    line: &str,
) -> Result<
    (
        ferryx_hub::control::ControlOp,
        Option<ferryx_hub::supervisor_home::SupervisorId>,
    ),
    ferryx_hub::error::HubError,
> {
    let mut raw: Value = serde_json::from_str(line.trim())
        .map_err(|error| ferryx_hub::error::HubError::message(format!("hub control: {error}")))?;
    let envelope: ControlRequestEnvelope = serde_json::from_value(raw.clone())
        .map_err(|error| ferryx_hub::error::HubError::message(format!("hub control: {error}")))?;
    if let Some(obj) = raw.as_object_mut() {
        obj.remove("supervisorId");
        obj.remove("supervisor_id");
    }
    let op = ferryx_hub::control::parse_control(&raw.to_string())?;
    Ok((op, envelope.supervisor_id))
}

/// Why this daemon cannot serve its hub control socket at all, once that is known.
static CONTROL_UNSERVABLE: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// Whether this daemon's hub control listener was started; it runs once and outlives a parked hub.
pub static CONTROL_SERVED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Serves `control.sock` for the hub, open or parked: `hub start` opens a parked hub first.
/// On Windows the socket is a named pipe that only the current user can open. Started once per
/// daemon; a handover commit aborts it with the other hub tasks.
pub fn serve_control() {
    if CONTROL_SERVED.swap(true, std::sync::atomic::Ordering::SeqCst) {
        return;
    }
    let path = ferryx_hub::control::control_socket(&home_dir());
    // A path no socket address can hold never binds: say so once, instead of retrying for ever.
    #[cfg(unix)]
    if let Some(why) = ferryx_hub::lifecycle::control_socket_too_long(&path) {
        let reason = format!(
            "the hub control socket cannot be served: {why}. No supervisor, worker or job pane can start until Ferryx's home folder has a shorter path"
        );
        tracing::error!("{reason}");
        ferryx_hub::supervisor::command_guard::control_unservable(&reason);
        let _ = CONTROL_UNSERVABLE.set(reason);
        return;
    }
    // Agent command shims run this executable against this socket.
    ferryx_hub::supervisor::command_guard::set_control(path.clone(), std::env::current_exe());
    let control = ferryx_foundation::task::spawn(accept_connections(path));
    HUB_TASKS.track(&control);
}

#[cfg(unix)]
async fn accept_connections(path: PathBuf) {
    let mut backoff = ferryx_hub::lifecycle::BindBackoff::default();
    let predecessor = ferryx_foundation::logging::handover_predecessor();
    let mut held_by: Option<Option<u32>> = None;
    let listener = loop {
        // Another daemon sharing this HOME keeps its socket: this one waits until it is gone
        // (or is its own predecessor) and never cuts it off.
        if let Err(held) = ferryx_hub::lifecycle::control_socket_takeover(&path, predecessor).await
        {
            if held_by != Some(held.pid) {
                held_by = Some(held.pid);
                tracing::warn!(path = %path.display(), holder_pid = ?held.pid, ?predecessor, "{held}");
                ferryx_hub::supervisor::command_guard::control_unservable(&held);
            }
            tokio::time::sleep(backoff.step()).await;
            continue;
        }
        match ferryx_hub::lifecycle::bind_control_socket(&path).await {
            Ok(listener) => break listener,
            Err(error) => {
                tracing::warn!(%error, "hub control socket was not bound; retrying");
                tokio::time::sleep(backoff.step()).await;
            }
        }
    };
    if held_by.is_some() {
        // The other daemon's socket is gone: this daemon's guards work again.
        ferryx_hub::supervisor::command_guard::set_control(path.clone(), std::env::current_exe());
        ferryx_hub::supervisor::command_guard::clear_gap(
            ferryx_hub::lifecycle::CONTROL_SOCKET_HELD,
        );
    }
    listening(&path);
    loop {
        let (stream, _) = match listener.accept().await {
            Ok(accepted) => accepted,
            Err(error) => {
                tracing::warn!(%error, "hub control accept failed");
                continue;
            }
        };
        ferryx_foundation::task::spawn(serve_connection(stream));
    }
}

#[cfg(windows)]
async fn accept_connections(path: PathBuf) {
    let mut backoff = ferryx_hub::lifecycle::BindBackoff::default();
    // Holding the name: a draining predecessor, or another process, keeps it until it exits.
    let (pipe, mut server) = loop {
        let bound = ferryx_hub::supervisor::command_guard::windows::ControlPipe::new(&path)
            .and_then(|pipe| pipe.instance(true).map(|server| (pipe, server)));
        match bound {
            Ok(bound) => break bound,
            Err(error) => {
                tracing::warn!(%error, "hub control pipe was not created; retrying");
                tokio::time::sleep(backoff.step()).await;
            }
        }
    };
    listening(&path);
    loop {
        if let Err(error) = server.connect().await {
            tracing::warn!(%error, "hub control accept failed");
        }
        // The next instance exists before this one is served, so the name never goes free.
        let next = loop {
            match pipe.instance(false) {
                Ok(next) => break next,
                Err(error) => {
                    tracing::warn!(%error, "hub control pipe instance was not created; retrying");
                    tokio::time::sleep(backoff.step()).await;
                }
            }
        };
        ferryx_foundation::task::spawn(serve_connection(std::mem::replace(&mut server, next)));
    }
}

fn listening(path: &Path) {
    tracing::info!(path = %path.display(), "hub control socket listening");
    CONTROL_LISTENING.send_replace(true);
}

static CONTROL_LISTENING: std::sync::LazyLock<tokio::sync::watch::Sender<bool>> =
    std::sync::LazyLock::new(|| tokio::sync::watch::Sender::new(false));

/// Turns true once [`serve_control`] takes connections. A pane's guard can be armed or renewed
/// only after that: its shims ask this socket.
pub fn control_listening() -> tokio::sync::watch::Receiver<bool> {
    CONTROL_LISTENING.subscribe()
}

/// How long a hub start waits for its control socket before it arms or renews any pane guard.
pub const CONTROL_BIND_BOUND: std::time::Duration = std::time::Duration::from_secs(30);

/// Serves the control socket and waits, at most `bound`, until it takes connections. False when
/// it was not bound in time, or at once when it never can be; guards armed before then are
/// refused, with the reason `hub status` shows.
pub async fn control_ready(bound: std::time::Duration) -> bool {
    let mut listening = control_listening();
    serve_control();
    if CONTROL_UNSERVABLE.get().is_some() {
        return false;
    }
    let ready = tokio::time::timeout(bound, listening.wait_for(|listening| *listening)).await;
    matches!(ready, Ok(Ok(_)))
}

/// Answers the one control line of `stream`.
async fn serve_connection<S>(stream: S)
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    use tokio::io::{AsyncBufReadExt, AsyncReadExt};
    let mut reader = tokio::io::BufReader::new(stream);
    let mut line = String::new();
    // Nothing at all is a shim or the guard only looking whether the socket answers.
    if !matches!(reader.read_line(&mut line).await, Ok(1..)) {
        return;
    }
    let reply = match parse_control_request(&line) {
        // The run's token names its bot, and the answer may wait for the owner, so it holds
        // no bot admission.
        Ok((
            ferryx_hub::control::ControlOp::GuardCheck {
                token,
                program,
                argv,
                cwd,
            },
            _,
        )) => {
            let mut rest = [0_u8; 1];
            tokio::select! {
                reply = ferryx_hub::supervisor::command_guard::reply(
                    &token, &program, &argv, cwd.as_deref(),
                ) => reply,
                // The command's process is gone: stop asking.
                _ = reader.read(&mut rest) => return,
            }
        }
        Ok((op, supervisor_id)) => {
            let target_bot = match resolve_control_bot(supervisor_id.as_ref()) {
                Ok(bot) => bot,
                Err(err_reply) => return send_reply(reader.into_inner(), &err_reply).await,
            };
            let work = async move {
                // Holder-only ops are refused on a standby before anything runs.
                match standby_control_refusal(&op) {
                    Some(refusal) => format!("{refusal}\n"),
                    None => control_reply(Ok(op)).await,
                }
            };
            match target_bot {
                Some(bot) => super::with_admitted(Some(bot), work).await.0,
                None => work.await,
            }
        }
        Err(err) => control_reply(Err(err)).await,
    };
    send_reply(reader.into_inner(), &reply).await;
}

/// Writes the reply. A caller that left first is not an error of the hub.
async fn send_reply<S>(mut stream: S, reply: &str)
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    use tokio::io::AsyncWriteExt;
    match stream.write_all(reply.as_bytes()).await {
        // A pipe closed at once can lose what was just written: wait for the caller to read and
        // go.
        #[cfg(windows)]
        Ok(()) => {
            use tokio::io::AsyncReadExt;
            let mut rest = [0_u8; 1];
            let gone = tokio::time::timeout(REPLY_READ_WAIT, stream.read(&mut rest));
            if gone.await.is_err() {
                tracing::debug!("a hub control caller did not read its reply in time");
            }
        }
        #[cfg(not(windows))]
        Ok(()) => {}
        Err(error) => tracing::debug!(%error, "a hub control caller left before its reply"),
    }
}

#[cfg(windows)]
const REPLY_READ_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

fn resolve_control_bot(
    requested: Option<&ferryx_hub::supervisor_home::SupervisorId>,
) -> Result<Option<ferryx_hub::supervisor_home::SupervisorId>, String> {
    let Some(bot) = requested else {
        return Ok(hosted_bot());
    };
    if is_bot_served(bot) {
        Ok(Some(bot.clone()))
    } else {
        let refusal = not_hosted_failure(bot, &hosted_state());
        let reply = json!({
            "status": "failed",
            "code": refusal.code,
            "error": refusal.message,
        });
        Err(format!("{reply}\n"))
    }
}

/// The reply to a control line that names no known op.
pub const CONTROL_USAGE: &str =
    "{\"status\":\"failed\",\"error\":\"expected stop, start, status, approve_rerun, cron_model, report, report_status, report_mutate, or report_adopt\"}\n";

/// The answer to one control line. A parked hub answers `stop` (it is stopped) and `status`
/// without opening; every other op opens it first.
pub async fn control_reply(
    parsed: Result<ferryx_hub::control::ControlOp, ferryx_hub::error::HubError>,
) -> String {
    // A model edit needs no running hub: a parked one is edited on a short-lived connection.
    if let Ok(ferryx_hub::control::ControlOp::CronModel { job, model }) = &parsed {
        let reply = match operator_hub_pool().await {
            Ok(pool) => cron_model_reply(&pool, job, model.as_deref()).await,
            Err(error) => json!({"status": "failed", "op": "cron_model", "error": error}),
        };
        return format!("{reply}\n");
    }
    if hub_parked() {
        match &parsed {
            Ok(ferryx_hub::control::ControlOp::Stop) => {
                return "{\"status\":\"ok\",\"op\":\"stop\"}\n".to_owned()
            }
            Ok(ferryx_hub::control::ControlOp::Status) => {
                return format!("{}\n", parked_status().await)
            }
            Ok(_) => ensure_open_now().await,
            Err(_) => return CONTROL_USAGE.to_owned(),
        }
    }
    // A promotion may have reopened the hub on an imported database since the last line.
    let (Some((_, running)), Some(launch)) = (supervisor_view(), supervisor_launch()) else {
        return "{\"status\":\"failed\",\"error\":\"the hub is not open in this daemon\"}\n"
            .to_owned();
    };
    let reply = match parsed {
        Ok(ferryx_hub::control::ControlOp::Stop) => {
            let persisted = ferryx_hub::control::mark_stopped(&launch.hub.pool).await;
            if persisted.is_ok() {
                let state = crate::supervisor_checkpoint::shared();
                state.set_hub_stopped(true);
                // A takeover that is still owed stays stopped over a restart too.
                if let Err(error) = state.save_takeover().await {
                    tracing::warn!(%error, "the hub stop was not recorded with its takeover");
                }
                // The cron scheduler reads the stop on its next pass; wake it now.
                ferryx_hub::schedule::poke_scheduler();
            }
            let previous = running.lock().await.take();
            if let Some(generation) = previous {
                generation.end().await;
            }
            // A holder's clean stop hands the supervisor on: the final
            // checkpoint first (the release records it), then the lease.
            let held = lease_handle().and_then(|handle| Some((handle.state().held_fence()?, handle)));
            if let (Ok(()), Some((fence, handle))) = (&persisted, held) {
                let bot = handle.state().supervisor().clone();
                let unkept = parking_lot::Mutex::new(None);
                crate::supervisor_checkpoint::publish_then_release(
                    || publish_final(&launch, &bot, fence, &unkept),
                    || async move { handle.release().await.is_some_and(|role| !role.runs_hub()) },
                )
                .await;
                super::bots::send_kept_releases();
            }
            match persisted {
                Ok(()) => {
                    // A stopped hub parks again: nothing but this listener stays open.
                    park().await;
                    "{\"status\":\"ok\",\"op\":\"stop\"}\n"
                }
                Err(error) => {
                    tracing::warn!(%error, "hub stop was not persisted");
                    "{\"status\":\"failed\",\"error\":\"hub stop was not persisted\"}\n"
                }
            }
        }
        Ok(ferryx_hub::control::ControlOp::Start) if HUB_TASKS.is_retired() => {
            "{\"status\":\"failed\",\"error\":\"this daemon handed the hub over to its successor\"}\n"
        }
        Ok(ferryx_hub::control::ControlOp::Start) => match start_generation(&running, &launch).await {
            Ok(_) => {
                let warnings = chat_tokens::start_warnings().await;
                let mut reply = json!({"status": "ok", "op": "start"});
                if !warnings.is_empty() {
                    reply["warnings"] = json!(warnings);
                }
                return format!("{reply}\n");
            }
            Err(HubStartError::HandedOver) => {
                "{\"status\":\"failed\",\"error\":\"this daemon handed the hub over to its successor\"}\n"
            }
            Err(error @ HubStartError::Standby { .. }) => {
                return format!("{}\n", standby_reply(&error));
            }
            Err(_) => "{\"status\":\"failed\",\"error\":\"hub start was not persisted\"}\n",
        },
        Ok(ferryx_hub::control::ControlOp::Status) => {
            let running_now = running.lock().await.is_some();
            let lease = live_lease(Some(&launch.hub.pool)).await;
            let live = live_hub(running_now, &launch.config, lease, &launch.hub.pool).await;
            let report = ferryx_hub::control::status_report(&launch.hub.pool, &live).await;
            let report = with_holder_pairing(report, holder_pairing_state(), holder_pairing_reason());
            return format!("{report}\n");
        }
        Ok(ferryx_hub::control::ControlOp::ApproveRerun(problem)) => {
            return ferryx_hub::control::approve_rerun_reply(problem).await;
        }
        Ok(ferryx_hub::control::ControlOp::ReportStatus(id)) => {
            let reply = ferryx_hub::control::report_status_reply(&launch.hub.pool, id).await;
            return format!("{reply}\n");
        }
        // Answered before the parked check above, and by `serve_connection`.
        Ok(
            ferryx_hub::control::ControlOp::CronModel { .. }
            | ferryx_hub::control::ControlOp::GuardCheck { .. },
        ) => CONTROL_USAGE,
        Ok(op @ (ferryx_hub::control::ControlOp::ReportAdopt(_)
        | ferryx_hub::control::ControlOp::ReportMutate(_)
        | ferryx_hub::control::ControlOp::Report(_))) => {
            let reply = report_control_reply(&launch, &op).await.unwrap_or(Value::Null);
            return format!("{reply}\n");
        }
        Err(_) => CONTROL_USAGE,
    };
    reply.to_owned()
}

/// `hub status` of a parked hub: the persisted state read on a connection closed again at
/// once (a fresh install's empty state when there is no database), with no hub tasks running.
pub async fn parked_status() -> Value {
    let config = slot_get(&HUB_INPUTS)
        .map(|inputs| inputs.config)
        .unwrap_or_default();
    let pool = match existing_pool(&hub_database(&config)).await {
        Some(pool) => pool,
        None => match ferryx_hub::storage::memory().await {
            Ok(pool) => pool,
            Err(error) => {
                return json!({ "status": "failed", "error": format!("hub status was not read: {error}") })
            }
        },
    };
    let lease = live_lease(Some(&pool)).await;
    let live = live_hub(false, &config, lease, &pool).await;
    let mut report = ferryx_hub::control::status_report(&pool, &live).await;
    ferryx_hub::storage::close_fully(&pool).await;
    if let Some((refused, overdue)) = crate::supervisor_checkpoint::shared().upgrade_refused() {
        let line = format!("{}: {}", refused.code, refused.message);
        report["upgradePending"] = json!({ "code": refused.code, "message": refused.message });
        let list = if overdue { "problems" } else { "warnings" };
        if let Some(lines) = report[list].as_array_mut() {
            lines.push(json!(line));
        }
        if overdue {
            report["healthy"] = json!(false);
        }
    }
    with_holder_pairing(report, holder_pairing_state(), holder_pairing_reason())
}

#[cfg(all(test, unix))]
mod guard_connection_tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

    async fn ask(token: &str, argv: &[&str]) -> Value {
        let (client, server) = tokio::net::UnixStream::pair().unwrap();
        let served = tokio::spawn(serve_connection(server));
        let mut client = tokio::io::BufReader::new(client);
        let line = ferryx_hub::control::control_line(ferryx_hub::control::ControlOp::GuardCheck {
            token: token.to_owned(),
            program: "git".to_owned(),
            argv: argv.iter().map(|arg| (*arg).to_owned()).collect(),
            cwd: None,
        });
        client.write_all(line.as_bytes()).await.unwrap();
        let mut reply = String::new();
        let bound = std::time::Duration::from_secs(10);
        tokio::time::timeout(bound, client.read_line(&mut reply))
            .await
            .unwrap()
            .unwrap();
        served.await.unwrap();
        serde_json::from_str(&reply).unwrap()
    }

    #[tokio::test]
    async fn the_control_connection_rules_a_guarded_command_by_its_run_token() {
        let pool = ferryx_hub::storage::memory().await.unwrap();
        let guard = ferryx_hub::supervisor::command_guard::register(pool, "run", "/nowhere");
        let token = guard.env().1;
        assert_eq!(ask(&token, &["status"]).await["verdict"], "allow");
        assert_eq!(
            ask(&token, &["push", "origin", "x"]).await["verdict"],
            "deny"
        );
        assert_eq!(ask("forged", &["status"]).await["verdict"], "deny");
    }
}

#[cfg(test)]
mod control_request_tests {
    use super::*;
    use ferryx_hub::control::ControlOp;
    use ferryx_hub::supervisor_home::SupervisorId;

    #[test]
    fn parse_control_request_handles_absent_and_explicit_supervisor_id() {
        let (op, bot) = parse_control_request(r#"{"op":"status"}"#).unwrap();
        assert_eq!(op, ControlOp::Status);
        assert_eq!(bot, None);

        let (op, bot) = parse_control_request(r#"{"op":"start","supervisorId":"work"}"#).unwrap();
        assert_eq!(op, ControlOp::Start);
        assert_eq!(bot, Some(SupervisorId::parse("work").unwrap()));

        let (op, bot) = parse_control_request(r#"{"op":"stop","supervisor_id":"ops"}"#).unwrap();
        assert_eq!(op, ControlOp::Stop);
        assert_eq!(bot, Some(SupervisorId::parse("ops").unwrap()));

        assert!(parse_control_request(r#"{"op":"status","supervisorId":"bad id"}"#).is_err());
    }
}
