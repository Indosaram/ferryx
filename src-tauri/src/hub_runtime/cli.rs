use super::*;

/// `ferryx hub migrate [--from-omo <db>] [--dry-run]` copies live gateway state.
/// `ferryx hub stop` and `ferryx hub start` talk to the hub control socket.
/// They do not restart the daemon, so live PTY sessions stay up.
/// The report is row counts only.
pub fn run_hub_cli(args: &[String]) -> i32 {
    // Every hub command works on the hub of the bot this machine hosts, or asks its daemon to.
    let args = match crate::cli::supervisor_bots::take_hosted_bot(args) {
        Ok(args) => args,
        Err(code) => return code,
    };
    let args = args.as_slice();
    let mut source = None;
    let mut cwd = None;
    let mut record_as = None;
    let mut dry = false;
    let mut rest = args.iter().skip(2);
    match rest.next().map(String::as_str) {
        Some("stop") => return hub_control(ferryx_hub::control::ControlOp::Stop, false),
        Some("start") => return hub_control(ferryx_hub::control::ControlOp::Start, false),
        Some("status") => {
            return match rest.next().map(String::as_str) {
                None => hub_control(ferryx_hub::control::ControlOp::Status, false),
                Some("--check") => hub_control(ferryx_hub::control::ControlOp::Status, true),
                Some(other) => {
                    eprintln!("unknown argument {other}");
                    2
                }
            };
        }
        Some("env") => return hub_env_cli(&args[3.min(args.len())..]),
        Some("telegram") => return hub_telegram_cli(&args[3.min(args.len())..]),
        Some("setup") => return setup::hub_setup_cli(&args[3.min(args.len())..]),
        Some("doctor") => return setup::hub_doctor_cli(&args[3.min(args.len())..]),
        Some("cron") => return hub_cron_cli(&args[3.min(args.len())..]),
        Some("lease") => return hub_lease_cli(&args[3.min(args.len())..]),
        Some("move-here") => return hub_move_here_cli(&args[3.min(args.len())..]),
        Some("adopt-archived") => return hub_adopt_archived_cli(&args[3.min(args.len())..]),
        Some("migrate") => {}
        _ => {
            eprintln!("usage: ferryx hub migrate [--from-omo <db>] [--cwd <dir>] [--imported-from <db>] [--dry-run]");
            eprintln!("       ferryx hub stop | start | status [--check]");
            eprintln!("       {HUB_TELEGRAM_USAGE}");
            eprintln!("       {}", setup::HUB_SETUP_USAGE);
            eprintln!("       {}", setup::HUB_DOCTOR_USAGE);
            eprintln!(
                "       ferryx hub env import [--from-plist <omo plist>] | ferryx hub env keys"
            );
            eprintln!("       ferryx hub cron list | ferryx hub cron model <job-id> <provider/model | --clear> | ferryx hub cron approve-rerun <problem-id> | ferryx hub cron run-now <job-id> [--json] [--started-by <caller>] | ferryx hub cron deliver [--run-id <id>] --message <text> [--channel <ch>]... [--json]");
            eprintln!("       ferryx hub lease reset-capability");
            eprintln!("       ferryx hub move-here [--force [--confirm]] [--replace-local]");
            eprintln!("       ferryx hub adopt-archived [--goal <id> | --all]");
            eprintln!(
                "       every command takes --bot <id>, which must be the bot this machine hosts"
            );
            return 2;
        }
    }
    while let Some(arg) = rest.next() {
        match arg.as_str() {
            "--dry-run" => dry = true,
            "--from-omo" => source = rest.next().map(std::path::PathBuf::from),
            "--cwd" => cwd = rest.next().map(std::path::PathBuf::from),
            "--imported-from" => record_as = rest.next().map(std::path::PathBuf::from),
            other if !other.starts_with('-') && source.is_none() => {
                source = Some(std::path::PathBuf::from(other));
            }
            other => {
                eprintln!("unknown argument {other}");
                return 2;
            }
        }
    }
    let source = match source {
        Some(path) => path,
        None => {
            let home = std::env::var_os("HOME")
                .map(std::path::PathBuf::from)
                .unwrap_or_default();
            match ferryx_hub::import::discover_omo_database(&home) {
                Some(path) => path,
                None => {
                    eprintln!("omo database not found. Pass --from-omo PATH.");
                    eprintln!("Looked at the gateway plist WorkingDirectory, ~/code/project/omon-gateway/omon_gateway.db, then ~/.omon/gateway.db.");
                    return 1;
                }
            }
        }
    };
    println!("source {}", source.display());
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("runtime: {error}");
            return 1;
        }
    };
    runtime.block_on(async move {
        let hosted = read_hosted_bot().await;
        let Some(bot) = hosted.bot().cloned() else {
            let refusal = not_hosted_failure(
                &ferryx_hub::supervisor_home::SupervisorId::default(),
                &hosted,
            );
            eprintln!("migrate: {}", refusal.message);
            return 1;
        };
        let config = match load_hub_config_for(&bot) {
            Ok(config) => config,
            Err(error) => {
                eprintln!("config: {error}");
                return 1;
            }
        };
        let path = config
            .database_path
            .clone()
            .unwrap_or_else(|| ferryx_hub::hub::database_path_for(&bot));
        match ferryx_hub::import::open_and_migrate(
            &path,
            &source,
            dry,
            cwd.as_deref(),
            record_as.as_deref(),
        )
        .await
        {
            Ok(report) => {
                println!("dry_run {dry}");
                println!("cron_jobs {}", report.cron_jobs);
                println!("inbox_items {}", report.inbox_items);
                println!("proposals {}", report.proposals);
                println!("allowlist {}", report.allowlist);
                println!("bot_profiles {}", report.bot_profiles);
                println!("lanes {}", report.lanes);
                println!("lane_threads {}", report.lane_threads);
                println!("cron_jobs_enabled {}", report.cron_jobs_enabled);
                if let Some(channel) = report.slack_home_channel.as_deref() {
                    println!("slack_home_channel {channel}");
                }
                for (name, count) in &report.tables {
                    println!("table {name} {count}");
                }
                let plist = omo_plist_path();
                if !dry && plist.exists() {
                    match import_omo_env(&plist) {
                        Ok(keys) => println!("env_keys_imported {}", keys.len()),
                        Err(error) => eprintln!("omo env was not imported: {error}"),
                    }
                }
                0
            }
            Err(error) => {
                eprintln!("migrate: {error}");
                1
            }
        }
    })
}

/// `ferryx hub cron list` prints each job with the model it runs on; `ferryx hub cron model
/// <id> <provider/model>` pins one job to a model and `--clear` returns it to the background
/// model. The daemon writes the edit over the owner-only hub control socket, because only it
/// knows whether this machine may write job definitions (the confirmed lease holder); the
/// scheduler reads the payload at every run. `ferryx hub cron approve-rerun <problem-id>`
/// approves one more verified rerun of a cron problem waiting on the owner, over the owner-only
/// hub control socket. `ferryx hub cron run-now <job-id> [--json] [--started-by <caller>]` runs
/// one job now and waits for its receipt ([`hub_cron_run_now`]).
pub(super) fn hub_cron_cli(args: &[String]) -> i32 {
    const USAGE: &str =
        "usage: ferryx hub cron list | ferryx hub cron model <job-id> <provider/model | --clear> | ferryx hub cron approve-rerun <problem-id> | ferryx hub cron run-now <job-id> [--json] [--started-by <caller>] | ferryx hub cron deliver [--run-id <id>] --message <text> [--channel <ch>]... [--json]";
    if args.first().map(String::as_str) == Some("run-now") {
        return match RunNow::parse(&args[1..]) {
            Some(request) => hub_cron_run_now(&request),
            None => {
                eprintln!("{USAGE}");
                2
            }
        };
    }
    if args.first().map(String::as_str) == Some("deliver") {
        return match CronDeliverArgs::parse(&args[1..]) {
            Ok(request) => hub_cron_deliver(&request),
            Err(message) => {
                eprintln!("cron deliver: {message}\n{USAGE}");
                2
            }
        };
    }
    enum Op {
        List,
        Model(String, Option<String>),
    }
    let op = match args
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .as_slice()
    {
        ["list"] => Op::List,
        ["approve-rerun", id] => {
            return match id.parse::<i64>() {
                Ok(problem) => {
                    hub_control(ferryx_hub::control::ControlOp::ApproveRerun(problem), false)
                }
                Err(_) => {
                    eprintln!("{USAGE}");
                    2
                }
            };
        }
        ["model", id, "--clear"] => Op::Model((*id).to_owned(), None),
        ["model", id, model] if !model.starts_with('-') => {
            Op::Model((*id).to_owned(), Some((*model).to_owned()))
        }
        _ => {
            eprintln!("{USAGE}");
            return 2;
        }
    };
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("runtime: {error}");
            return 1;
        }
    };
    let op = match op {
        Op::Model(id, model) => return cron_model_over_control_socket(&runtime, id, model),
        op => op,
    };
    runtime.block_on(async move {
        let hosted = read_hosted_bot().await;
        let Some(bot) = hosted.bot().cloned() else {
            let refusal = not_hosted_failure(
                &ferryx_hub::supervisor_home::SupervisorId::default(),
                &hosted,
            );
            eprintln!("cron list: {}", refusal.message);
            return 1;
        };
        let config = load_hub_config_for(&bot).unwrap_or_default();
        let path = config
            .database_path
            .clone()
            .unwrap_or_else(|| ferryx_hub::hub::database_path_for(&bot));
        if !path.exists() {
            eprintln!("hub database not found at {}", path.display());
            return 1;
        }
        let pool = match ferryx_hub::storage::connect(&path).await {
            Ok(pool) => pool,
            Err(error) => {
                eprintln!("hub database: {error}");
                return 1;
            }
        };
        match op {
            Op::List => {
                let jobs = match ferryx_hub::cron_exec::job_models(&pool).await {
                    Ok(jobs) => jobs,
                    Err(error) => {
                        eprintln!("cron list: {error}");
                        return 1;
                    }
                };
                for job in jobs {
                    let state = if job.enabled { "enabled" } else { "disabled" };
                    let source = if job.overridden { "job" } else { "default" };
                    println!("{}\t{state}\t{}\t{source}", job.id, job.model);
                }
                0
            }
            // Sent to the daemon above.
            Op::Model(..) => 2,
        }
    })
}

/// `ferryx hub cron model`: the `cron_model` control op, written by the daemon. Exit 0 with
/// `<id> <model>`, 1 when the job or the daemon is missing, 2 when the edit is refused.
fn cron_model_over_control_socket(
    runtime: &tokio::runtime::Runtime,
    job: String,
    model: Option<String>,
) -> i32 {
    // Never the holder by default: nothing here knows the lease.
    ferryx_hub::holder::set_enrolled(true);
    #[cfg(unix)]
    {
        let path = ferryx_hub::control::control_socket(&home_dir());
        let op = ferryx_hub::control::ControlOp::CronModel {
            job: job.clone(),
            model,
        };
        let reply = match runtime.block_on(ferryx_hub::control::send_control(&path, op)) {
            Ok(reply) => reply,
            Err(error) => {
                eprintln!("cron model: the hub daemon is not reachable on its control socket ({error}); the daemon writes cron job edits");
                return 1;
            }
        };
        let reply: Value = serde_json::from_str(reply.trim()).unwrap_or(Value::Null);
        match reply["status"].as_str() {
            Some("ok") => {
                println!("{job} {}", reply["model"].as_str().unwrap_or_default());
                0
            }
            _ if reply["code"] == "not_found" => {
                eprintln!("cron job {job} not found");
                1
            }
            _ => {
                eprintln!(
                    "cron model: {}",
                    reply["error"]
                        .as_str()
                        .unwrap_or("the daemon refused the edit")
                );
                2
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (runtime, job, model);
        eprintln!("cron model: this platform has no hub control socket; edit the job's model in the hub dashboard on the lease holder");
        2
    }
}

impl RunNow {
    pub(super) fn parse(args: &[String]) -> Option<Self> {
        let mut job = None;
        let mut json = false;
        let mut started_by = None;
        let mut rest = args.iter();
        while let Some(arg) = rest.next() {
            match arg.as_str() {
                "--json" => json = true,
                "--started-by" => {
                    let caller = rest.next()?;
                    if caller.trim().is_empty() || caller.trim() != caller || started_by.is_some() {
                        return None;
                    }
                    started_by = Some(caller.clone());
                }
                other if !other.starts_with('-') && job.is_none() && !other.is_empty() => {
                    job = Some(other.to_owned());
                }
                _ => return None,
            }
        }
        Some(Self {
            job: job?,
            json,
            started_by: started_by
                .unwrap_or_else(|| ferryx_hub::schedule::STARTED_BY_RUN_NOW.to_owned()),
        })
    }

    /// The `cron-run-now.sock` line: `{"id":"<job>","startedBy":"<caller>"}`.
    pub(super) fn line(&self) -> String {
        format!(
            "{}\n",
            json!({ "id": self.job, "startedBy": self.started_by })
        )
    }
}

/// Longest wait for a run-now receipt. A cron goal's verifier is itself bounded at 120 s.
#[cfg(unix)]
pub(super) const RUN_NOW_RECEIPT_WAIT: std::time::Duration =
    std::time::Duration::from_secs(30 * 60);

/// Prints the outcome of one run-now receipt line and returns the exit code: 0 only when the
/// run succeeded (and delivered, when it delivers), 1 otherwise. `--json` prints
/// `{"runId", "status"}` (plus `error` when there is one).
pub(super) fn report_run_now(request: &RunNow, receipt: &str) -> i32 {
    let receipt: Value = match serde_json::from_str(receipt.trim()) {
        Ok(receipt) => receipt,
        Err(error) => {
            eprintln!("cron run-now: unreadable receipt: {error}");
            return 1;
        }
    };
    let status = receipt["status"].as_str().unwrap_or("failed");
    let error = receipt["error"]
        .as_str()
        .or_else(|| receipt["last_delivery_error"].as_str());
    let succeeded = status == "succeeded" && receipt["last_delivery_error"].is_null();
    let run_id = receipt["run_id"].as_str().unwrap_or("");
    if request.json {
        let mut out = json!({ "runId": run_id, "status": status });
        if let Some(error) = error {
            out["error"] = json!(error);
        }
        println!("{out}");
    } else {
        println!("{} {run_id} {status}", request.job);
        if let Some(error) = error {
            eprintln!("{error}");
        }
    }
    i32::from(!succeeded)
}

/// `ferryx hub cron run-now`: on unix over the hub's `cron-run-now.sock`, so the run happens in
/// the hub that owns the schedule; elsewhere (no socket) in this process on the hub database.
pub(super) fn hub_cron_run_now(request: &RunNow) -> i32 {
    #[cfg(unix)]
    let receipt = {
        let (_, socket) = ferryx_hub::schedule::socket_paths(&home_dir());
        run_now_over_socket(&socket, request)
    };
    #[cfg(not(unix))]
    let receipt = {
        let hosted = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .ok()
            .map(|rt| rt.block_on(read_hosted_bot()))
            .unwrap_or_else(hosted_state);
        match hosted.bot().cloned() {
            Some(bot) => {
                let config = load_hub_config_for(&bot).unwrap_or_default();
                let path = config
                    .database_path
                    .clone()
                    .unwrap_or_else(|| ferryx_hub::hub::database_path_for(&bot));
                run_now_in_process(&path, request)
            }
            None => Err(not_hosted_failure(
                &ferryx_hub::supervisor_home::SupervisorId::default(),
                &hosted,
            )
            .message),
        }
    };
    match receipt {
        Ok(receipt) => report_run_now(request, &receipt),
        Err(error) => {
            eprintln!("cron run-now: {error}");
            1
        }
    }
}

/// Sends `request` to the run-now socket at `socket` and reads the one receipt line the hub
/// writes once the run finished.
#[cfg(unix)]
pub(super) fn run_now_over_socket(
    socket: &std::path::Path,
    request: &RunNow,
) -> Result<String, String> {
    use std::io::{BufRead, Write};
    let mut stream = std::os::unix::net::UnixStream::connect(socket)
        .map_err(|error| format!("the hub is not reachable at {}: {error}", socket.display()))?;
    stream
        .set_read_timeout(Some(RUN_NOW_RECEIPT_WAIT))
        .map_err(|error| error.to_string())?;
    stream
        .write_all(request.line().as_bytes())
        .map_err(|error| error.to_string())?;
    let mut line = String::new();
    std::io::BufReader::new(stream)
        .read_line(&mut line)
        .map_err(|error| format!("no receipt: {error}"))?;
    if line.trim().is_empty() {
        return Err("the hub closed the socket without a receipt".into());
    }
    Ok(line)
}

/// Runs the job in this process on the hub database at `database` (targets without the unix
/// socket), recording `started_by` like the socket does, and returns the receipt line.
#[cfg_attr(unix, allow(dead_code))]
pub(super) fn run_now_in_process(
    database: &std::path::Path,
    request: &RunNow,
) -> Result<String, String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| error.to_string())?;
    let receipt = runtime
        .block_on(async {
            // The job runs here only when it is pinned to this machine.
            install_pinning().await;
            ferryx_hub::schedule::run_now_in_process(database, &request.job, &request.started_by)
                .await
        })
        .map_err(|error| error.to_string())?;
    serde_json::to_string(&receipt).map_err(|error| error.to_string())
}

pub(super) fn omo_plist_path() -> std::path::PathBuf {
    home_dir().join("Library/LaunchAgents/ai.omon.gateway.plist")
}

/// Imports omo's launchd `EnvironmentVariables` into the hub env file so the hub does not
/// depend on the daemon's launchd environment. Prints key names only, never values.
///
/// `DISCORD_*` keys are skipped (their names go to stderr): Discord stays off unless
/// `FERRYX_HUB_DISCORD=1` is set by hand. Telegram keys are skipped the same way: Telegram runs
/// only after the owner stores a token with `ferryx hub telegram set-token`. Retired model keys
/// ([`ferryx_hub::model_policy::RETIRED_MODEL_KEYS`]) are skipped too: models come from mhc.
pub(super) fn import_omo_env(plist: &std::path::Path) -> Result<Vec<String>, String> {
    let dest = ferryx_hub::hub_env::env_file_path().ok_or("HOME is not set")?;
    let mut incoming =
        ferryx_hub::hub_env::plist_environment(plist).map_err(|error| error.to_string())?;
    for key in ferryx_hub::hub_env::drop_discord_keys(&mut incoming) {
        eprintln!("skipped {key} (Discord is enabled only by FERRYX_HUB_DISCORD=1)");
    }
    for key in ferryx_hub::hub_env::drop_telegram_keys(&mut incoming) {
        eprintln!("skipped {key} (Telegram is enabled only by ferryx hub telegram set-token and set-owner)");
    }
    for key in ferryx_hub::model_policy::retired_keys_in(&incoming) {
        incoming.remove(&key);
        eprintln!("skipped {key} (models come from mhc's own configuration)");
    }
    ferryx_hub::hub_env::write_merged(&dest, &incoming).map_err(|error| error.to_string())?;
    Ok(incoming.keys().cloned().collect())
}

pub(super) fn hosted_lease_file_for_cli(
    home: Option<&std::path::Path>,
    remote_dir: Option<&std::path::Path>,
) -> Result<std::path::PathBuf, String> {
    match read_hosted_bot_in(home) {
        HostedBot::Bot(bot) => remote_dir
            .map(|dir| dir.join(crate::daemon::supervisor_lease_client::lease_file_name(&bot)))
            .ok_or_else(|| "cannot resolve the Ferryx data directory".to_owned()),
        HostedBot::Unhosted => {
            Err("this machine hosts no supervisor bot (SUPERVISOR_NOT_HOSTED)".to_owned())
        }
        HostedBot::Unreadable(code) => Err(format!(
            "cannot read ~/.ferryx/supervisors.json ({code}); refusing to reset a supervisor lease latch"
        )),
    }
}

/// `ferryx hub lease reset-capability` forgets that this daemon's relay once served the
/// supervisor lease, for a deliberate downgrade to a relay without it. Without the reset such a
/// relay leaves the hub `RELAY_LEASE_UNSUPPORTED` (standby), never holder.
pub(super) fn hub_lease_cli(args: &[String]) -> i32 {
    use crate::daemon::supervisor_lease_client::reset_capability_latch;
    match args.first().map(String::as_str) {
        Some("reset-capability") if args.len() == 1 => {
            let home = ferryx_hub::hub_env::home_dir();
            let remote_dir = crate::remote::auth::canonical_remote_dir();
            let path = match hosted_lease_file_for_cli(home.as_deref(), remote_dir.as_deref()) {
                Ok(path) => path,
                Err(message) => {
                    eprintln!("{message}");
                    return 1;
                }
            };
            match reset_capability_latch(&path) {
                Ok(()) => {
                    println!(
                        "supervisor lease capability latch cleared ({})",
                        path.display()
                    );
                    0
                }
                Err(error) => {
                    eprintln!("could not clear the lease capability latch: {error}");
                    1
                }
            }
        }
        _ => {
            eprintln!("usage: ferryx hub lease reset-capability");
            2
        }
    }
}

/// Parses `move-here` flags: `--force` alone is refused; it needs `--confirm` (the person
/// read what a forced takeover loses). `--replace-local` is the owner's explicit consent to
/// archive and replace a local supervisor with another identity. Returns
/// `(force, confirm, replace_local)`; `Err` is the usage exit.
pub(super) fn move_here_flags(args: &[String]) -> Result<(bool, bool, bool), String> {
    let (mut force, mut confirm, mut replace_local) = (false, false, false);
    for arg in args {
        match arg.as_str() {
            "--force" => force = true,
            "--confirm" => confirm = true,
            "--replace-local" => replace_local = true,
            other => return Err(format!("unknown argument {other}")),
        }
    }
    if confirm && !force {
        return Err("--confirm only confirms --force".to_owned());
    }
    Ok((force, confirm, replace_local))
}

/// `ferryx hub move-here [--force [--confirm]] [--replace-local]`: moves the supervisor to
/// this machine. A forced takeover is only sent after `--confirm`; without it the daemon is
/// asked unforced and its `SUPERVISOR_FORCE_REQUIRED` warning (what will be lost) is printed.
/// A hub holding another supervisor refuses `SUPERVISOR_IDENTITY_MISMATCH` unless
/// `--replace-local` is given (that local supervisor is then archived first).
pub(super) fn hub_move_here_cli(args: &[String]) -> i32 {
    let (force, confirm, replace_local) = match move_here_flags(args) {
        Ok(flags) => flags,
        Err(message) => {
            eprintln!("{message}");
            eprintln!("usage: ferryx hub move-here [--force [--confirm]] [--replace-local]");
            return 2;
        }
    };
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("runtime: {error}");
            return 1;
        }
    };
    let request = DaemonRequest::SupervisorMoveHere {
        force: force && confirm,
        replace_local,
        supervisor_id: crate::cli::supervisor_bots::named_bot().map(|bot| bot.to_string()),
    };
    match runtime.block_on(DaemonClient::new().send_request(request)) {
        Ok(DaemonResponse::SupervisorMoveHereOk { moved: true }) => {
            println!("the supervisor runs on this machine now");
            0
        }
        Ok(DaemonResponse::SupervisorMoveHereOk { moved: false }) => {
            println!("the supervisor already runs on this machine");
            0
        }
        Ok(DaemonResponse::Error { message, code, .. }) => {
            eprintln!("{}: {message}", code.as_deref().unwrap_or("ERROR"));
            if code.as_deref() == Some(crate::supervisor_checkpoint::SUPERVISOR_FORCE_REQUIRED) {
                eprintln!("run 'ferryx hub move-here --force --confirm' to take over anyway");
            }
            if code.as_deref() == Some(ferryx_hub::checkpoint::SUPERVISOR_IDENTITY_MISMATCH) {
                eprintln!("this machine runs another supervisor; add --replace-local to archive and replace it");
            }
            1
        }
        Ok(other) => {
            eprintln!("unexpected daemon response: {other:?}");
            1
        }
        Err(error) => {
            eprintln!("daemon: {}", error.message);
            1
        }
    }
}

pub(super) fn hub_env_cli(args: &[String]) -> i32 {
    match args.first().map(String::as_str) {
        Some("import") => {
            let mut plist = omo_plist_path();
            let mut rest = args.iter().skip(1);
            while let Some(arg) = rest.next() {
                match arg.as_str() {
                    "--from-plist" => match rest.next() {
                        Some(path) => plist = std::path::PathBuf::from(path),
                        None => {
                            eprintln!("--from-plist needs a path");
                            return 2;
                        }
                    },
                    other => {
                        eprintln!("unknown argument {other}");
                        return 2;
                    }
                }
            }
            match import_omo_env(&plist) {
                Ok(keys) => {
                    if let Some(dest) = ferryx_hub::hub_env::env_file_path() {
                        println!("env_file {}", dest.display());
                    }
                    println!("imported_keys {}", keys.len());
                    for key in keys {
                        println!("key {key}");
                    }
                    println!("the running hub reads the file at its next start (handover or hub restart)");
                    0
                }
                Err(error) => {
                    eprintln!("hub env import: {error}");
                    1
                }
            }
        }
        Some("keys") => {
            let Some(path) = ferryx_hub::hub_env::env_file_path() else {
                eprintln!("HOME is not set");
                return 1;
            };
            match std::fs::read_to_string(&path) {
                Ok(text) => {
                    println!("env_file {}", path.display());
                    for key in ferryx_hub::hub_env::parse_env_file(&text).keys() {
                        println!("key {key}");
                    }
                    0
                }
                Err(error) => {
                    eprintln!("{}: {error}", path.display());
                    1
                }
            }
        }
        _ => {
            eprintln!(
                "usage: ferryx hub env import [--from-plist <omo plist>] | ferryx hub env keys"
            );
            2
        }
    }
}

pub(super) const HUB_TELEGRAM_USAGE: &str = "ferryx hub telegram set-token (reads the bot token from stdin) | clear-token | set-owner <numeric user id> [--home]";

/// `ferryx hub telegram ...`: the owner's Telegram setup. The bot token goes to the hub secret
/// file (`secrets/telegram-bot-token` in the default bot's home, mode 0600), read from stdin so it never
/// reaches the argument list, shell history or a log; it is never printed back. The owner id
/// (and `--home`, which makes Telegram the home platform) go to the hub env file. Refused
/// inside a Ferryx pane: an agent never sets up the owner's chat.
pub(super) fn hub_telegram_cli(args: &[String]) -> i32 {
    if std::env::var_os("FERRYX_SESSION_ID").is_some_and(|session| !session.is_empty()) {
        eprintln!("hub telegram setup is the owner's act and is refused inside a Ferryx pane (FERRYX_SESSION_ID is set)");
        return crate::agent_control::EXIT_REFUSED;
    }
    // The token and the owner settings belong to the bot this machine hosts.
    let bot = match read_hosted_bot_in(ferryx_hub::hub_env::home_dir().as_deref()) {
        HostedBot::Bot(bot) => bot,
        HostedBot::Unhosted => {
            eprintln!("this machine hosts no supervisor bot (SUPERVISOR_NOT_HOSTED)");
            return 1;
        }
        HostedBot::Unreadable(code) => {
            eprintln!("cannot read ~/.ferryx/supervisors.json ({code})");
            return 1;
        }
    };
    ferryx_hub::hub_env::set_active_bot(bot.clone());
    let Some(home) = ferryx_hub::config::secret_home_for(&bot) else {
        eprintln!("neither HOME nor USERPROFILE is set");
        return 1;
    };
    chat_tokens::install_enrollment();
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    match words.as_slice() {
        ["set-token"] => {
            use std::io::{BufRead as _, IsTerminal as _};
            if std::io::stdin().is_terminal() {
                eprintln!("paste the bot token from @BotFather and press Enter (or pipe it in: ferryx hub telegram set-token < token-file)");
            }
            let mut line = String::new();
            if let Err(error) = std::io::stdin().lock().read_line(&mut line) {
                eprintln!("stdin: {error}");
                return 1;
            }
            let token = match check_telegram_token(&line) {
                Ok(token) => token,
                Err(message) => {
                    eprintln!("{message}");
                    return 2;
                }
            };
            let checked = ferryx_hub::chat_gate::needs_check(&bot);
            match save_checked_token(token, &home, &bot, checked, send_to_daemon) {
                Ok(saved) => {
                    let path = match &saved {
                        chat_tokens::Saved::Active(path) | chat_tokens::Saved::Inactive(path) => {
                            path
                        }
                    };
                    println!("stored the Telegram bot token in {}", path.display());
                    if matches!(saved, chat_tokens::Saved::Inactive(_)) {
                        eprintln!(
                            "warning {}: the token is inactive; the hub uses it by itself once the relay confirms that no other bot does",
                            ferryx_hub::chat_gate::CHAT_TOKEN_UNCONFIRMED
                        );
                    }
                    println!("{TELEGRAM_RESTART_NOTE}");
                    0
                }
                Err(message) => {
                    eprintln!("{message}");
                    2
                }
            }
        }
        ["clear-token"] => {
            match ferryx_hub::config::remove_secret_for(
                ferryx_hub::chat::telegram::TOKEN_KEY,
                &home,
                &bot,
            ) {
                Ok(removed) => {
                    // The holder frees the removed token for another bot.
                    send_to_daemon(DaemonRequest::SupervisorChatToken {
                        sha256: None,
                        supervisor_id: Some(bot.to_string()),
                    });
                    println!(
                        "{}",
                        if removed {
                            "removed the Telegram bot token"
                        } else {
                            "no stored Telegram bot token"
                        }
                    );
                    if ferryx_hub::hub_env::var(ferryx_hub::chat::telegram::TOKEN_KEY).is_ok()
                        || ferryx_hub::hub_env::var(&format!(
                            "{}_FILE",
                            ferryx_hub::chat::telegram::TOKEN_KEY
                        ))
                        .is_ok()
                    {
                        println!(
                            "{} is still set in the environment or the hub env file",
                            ferryx_hub::chat::telegram::TOKEN_KEY
                        );
                    }
                    println!("{TELEGRAM_RESTART_NOTE}");
                    0
                }
                Err(error) => {
                    eprintln!("{error}");
                    1
                }
            }
        }
        ["set-owner", id, rest @ ..] if rest.is_empty() || rest == ["--home"] => {
            let entries = match telegram_owner_entries(id, rest == ["--home"]) {
                Ok(entries) => entries,
                Err(message) => {
                    eprintln!("{message}");
                    return 2;
                }
            };
            match ferryx_hub::hub_env::set_file_entries(&entries) {
                Ok(_) => {
                    for key in entries.keys() {
                        println!("set {key}");
                    }
                    println!("{TELEGRAM_RESTART_NOTE}");
                    0
                }
                Err(error) => {
                    eprintln!("hub env file: {error}");
                    1
                }
            }
        }
        _ => {
            eprintln!("usage: {HUB_TELEGRAM_USAGE}");
            2
        }
    }
}

pub(super) const TELEGRAM_RESTART_NOTE: &str = "apply it with `ferryx hub stop` and `ferryx hub start` (terminals keep running), then check `ferryx hub status`; a home platform change (--home) applies when the Ferryx daemon next starts";

/// `set-token`'s save: the daemon is asked to claim the token's hash before it is stored.
pub(super) fn save_checked_token(
    token: &str,
    home: &std::path::Path,
    bot: &ferryx_hub::supervisor_home::SupervisorId,
    checked: bool,
    send: impl FnOnce(DaemonRequest) -> Option<DaemonResponse>,
) -> Result<chat_tokens::Saved, String> {
    let ask = |sha256| {
        let request = DaemonRequest::SupervisorChatToken {
            sha256: Some(sha256),
            supervisor_id: Some(bot.to_string()),
        };
        match send(request) {
            Some(DaemonResponse::SupervisorChatTokenOk { value }) => {
                chat_tokens::read_answer(&value)
            }
            // The daemon hosts another bot by now, so the token is not saved for this one.
            Some(DaemonResponse::Error {
                message,
                code: Some(code),
                ..
            }) if code == SUPERVISOR_NOT_HOSTED => {
                chat_tokens::Asked::Refused(format!("{code}: {message}"))
            }
            _ => chat_tokens::Asked::Unanswered,
        }
    };
    chat_tokens::save_telegram(token, home, bot, checked, ask)
}

/// `None` when no daemon answered. The daemon request channel exists on every platform.
fn send_to_daemon(request: DaemonRequest) -> Option<DaemonResponse> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .ok()?;
    runtime
        .block_on(DaemonClient::new().send_request(request))
        .ok()
}

/// The trimmed token when it has a bot token's shape. The error never quotes the value.
pub(super) fn check_telegram_token(raw: &str) -> Result<&str, String> {
    let token = raw.trim();
    if token.is_empty() {
        return Err("no token on stdin; nothing was stored".to_owned());
    }
    if !ferryx_hub::chat::telegram::plausible_token(token) {
        return Err("that is not a Telegram bot token (<bot id>:<secret> from @BotFather); nothing was stored".to_owned());
    }
    Ok(token)
}

/// The hub env entries `set-owner` writes: the owner's numeric id, and with `home` the home
/// platform.
pub(super) fn telegram_owner_entries(
    id: &str,
    home: bool,
) -> Result<std::collections::BTreeMap<String, String>, String> {
    let Some(id) = ferryx_hub::config::telegram_owner_from(id) else {
        return Err(
            "the owner is a numeric Telegram user id (ask @userinfobot); nothing was set"
                .to_owned(),
        );
    };
    let mut entries =
        std::collections::BTreeMap::from([("FERRYX_HUB_TELEGRAM_OWNER".to_owned(), id)]);
    if home {
        entries.insert("OMON_HOME_PLATFORM".to_owned(), "telegram".to_owned());
    }
    Ok(entries)
}

/// Exit code for a control reply. A `"status":"failed"` reply is a failure, so the cutover
/// script never boots omo out after a start that was not persisted, and rollback never loads
/// omo after a stop that did not take. `--check` also needs `"healthy":true`.
#[cfg(any(unix, test))]
pub(super) fn control_exit_code(reply: &str, check: bool) -> i32 {
    let ok = if check {
        ferryx_hub::control::reply_healthy(reply)
    } else {
        ferryx_hub::control::reply_ok(reply)
    };
    if ok {
        0
    } else {
        1
    }
}

pub(super) fn hub_control(op: ferryx_hub::control::ControlOp, check: bool) -> i32 {
    let home = std::env::var_os("HOME")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from("."));
    let path = ferryx_hub::control::control_socket(&home);
    #[cfg(unix)]
    {
        let runtime = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(runtime) => runtime,
            Err(error) => {
                eprintln!("runtime: {error}");
                return 1;
            }
        };
        runtime.block_on(async move {
            match ferryx_hub::control::send_control(&path, op.clone()).await {
                Ok(reply) => {
                    println!("{}", reply.trim());
                    // stdout stays one JSON line for scripts; the standby hint goes beside it.
                    if let Some(line) = status_hint_line(op, &reply) {
                        eprintln!("{line}");
                    }
                    // Informational only: a warning never changes the exit code.
                    for warning in ferryx_hub::control::reply_warnings(&reply) {
                        eprintln!("warning {warning}");
                    }
                    control_exit_code(&reply, check)
                }
                Err(error) => {
                    eprintln!("hub control: {error}");
                    eprintln!(
                        "the daemon was not restarted, so live PTY sessions were left running"
                    );
                    1
                }
            }
        })
    }
    #[cfg(not(unix))]
    {
        let _ = (op, path, check);
        eprintln!("hub control uses a unix socket");
        1
    }
}

/// Why the desktop's hub start over the control socket did not start the hub.
#[derive(Debug, thiserror::Error)]
pub enum HubControlStartError {
    /// No hub answers on the control socket (the daemon has not opened it).
    #[error("the supervisor hub is not reachable on its control socket: {0}")]
    Unreachable(String),
    /// The hub answered and refused (handed over, or the stop flag was not cleared).
    #[error("{0}")]
    Refused(String),
    /// This platform has no unix control socket.
    #[error("hub control uses a unix socket, which this platform does not have")]
    Unsupported,
}

impl HubControlStartError {
    /// The stable wire code a refusal carries.
    pub fn code(&self) -> &'static str {
        match self {
            Self::Unreachable(_) => "SUPERVISOR_UNAVAILABLE",
            Self::Refused(_) => "INVALID_STATE",
            Self::Unsupported => "UNSUPPORTED",
        }
    }
}

/// `ferryx hub start` for the desktop's setup card: the same `start` line on the hub control
/// socket, never a daemon restart. Returns whether this call started the hub, as
/// [`start_supervisor`] does: `false` when the `status` read first already saw it running.
/// Blocking (it runs its own runtime); call it through `ferryx_foundation::blocking::run_blocking`.
pub fn start_hub_over_control_socket() -> Result<bool, HubControlStartError> {
    let path = ferryx_hub::control::control_socket(&home_dir());
    #[cfg(unix)]
    {
        use ferryx_hub::control::{reply_ok, send_control, ControlOp};
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| HubControlStartError::Unreachable(error.to_string()))?;
        runtime.block_on(async move {
            let unreachable =
                |error: HubError| HubControlStartError::Unreachable(error.to_string());
            let status = send_control(&path, ControlOp::Status)
                .await
                .map_err(unreachable)?;
            let was_running = serde_json::from_str::<Value>(status.trim())
                .ok()
                .and_then(|value| value.get("running").and_then(Value::as_bool))
                .unwrap_or(false);
            let reply = send_control(&path, ControlOp::Start)
                .await
                .map_err(unreachable)?;
            if !reply_ok(&reply) {
                let message = serde_json::from_str::<Value>(reply.trim())
                    .ok()
                    .and_then(|value| {
                        value
                            .get("error")
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                    })
                    .unwrap_or_else(|| "the hub refused to start".to_owned());
                return Err(HubControlStartError::Refused(message));
            }
            tracing::info!(
                started = !was_running,
                "supervisor hub start requested by the desktop"
            );
            Ok(!was_running)
        })
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Err(HubControlStartError::Unsupported)
    }
}

/// The plain-text `status_hint` line `hub status` prints on standby, naming the holder and this
/// machine's pairing to it (`supervisor_lease.holderPairing`, e.g. "not paired to holder").
#[cfg(any(unix, test))]
pub(super) fn status_hint_line(op: ferryx_hub::control::ControlOp, reply: &str) -> Option<String> {
    if op != ferryx_hub::control::ControlOp::Status {
        return None;
    }
    let hint = ferryx_hub::control::reply_status_hint(reply)?;
    let value = serde_json::from_str::<Value>(reply.trim()).ok();
    let field = |key: &str| {
        value
            .as_ref()
            .and_then(|value| value["supervisor_lease"][key].as_str().map(str::to_owned))
    };
    Some(
        match (field("holderPairing"), field("holderPairingReason")) {
            (Some(pairing), Some(reason)) => {
                format!("status_hint {hint}; holder pairing: {pairing} ({reason})")
            }
            (Some(pairing), None) => format!("status_hint {hint}; holder pairing: {pairing}"),
            _ => format!("status_hint {hint}"),
        },
    )
}

/// The `status` reply with `pairing` (see [`holder_pairing_state`]) next to
/// `supervisor_lease.holderPaired`, and `holderPairingReason` when the owner has a fix to make
/// (see [`holder_pairing_reason`]).
#[cfg(any(unix, test))]
pub(super) fn with_holder_pairing(mut report: Value, pairing: &str, reason: Option<&str>) -> Value {
    if let Some(lease) = report
        .get_mut("supervisor_lease")
        .and_then(Value::as_object_mut)
    {
        lease.insert("holderPairing".into(), json!(pairing));
        if let Some(reason) = reason {
            lease.insert("holderPairingReason".into(), json!(reason));
        }
    }
    report
}

/// One `ferryx hub cron deliver` request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct CronDeliverArgs {
    pub run_id: Option<String>,
    pub message: String,
    pub channels: Vec<String>,
    pub json: bool,
}

impl CronDeliverArgs {
    pub(super) fn parse(args: &[String]) -> Result<Self, String> {
        let mut run_id = None;
        let mut message = None;
        let mut channels = Vec::new();
        let mut json = false;
        let mut rest = args.iter();
        while let Some(arg) = rest.next() {
            match arg.as_str() {
                "--run-id" => {
                    let value = rest
                        .next()
                        .map(|s| s.trim())
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| "--run-id requires a non-empty value".to_owned())?;
                    run_id = Some(value.to_owned());
                }
                "--message" => {
                    let value = rest
                        .next()
                        .filter(|s| !s.trim().is_empty())
                        .ok_or_else(|| "--message requires a non-empty value".to_owned())?;
                    message = Some(value.clone());
                }
                "--channel" => {
                    let value = rest
                        .next()
                        .map(|s| s.trim())
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| "--channel requires a non-empty value".to_owned())?;
                    channels.push(value.to_owned());
                }
                "--json" => json = true,
                other => return Err(format!("unknown argument {other}")),
            }
        }
        let message = message.ok_or_else(|| "--message is required".to_owned())?;
        Ok(Self {
            run_id,
            message,
            channels,
            json,
        })
    }
}

/// `ferryx hub cron deliver [--run-id <id>] --message <text> [--channel <ch>]... [--json]`:
/// posts explicit once-only cron output to the running daemon's loopback delivery endpoint.
fn hub_cron_deliver(request: &CronDeliverArgs) -> i32 {
    let run_id = request.run_id.clone().or_else(|| {
        std::env::var(ferryx_hub::cron_exec::CRON_RUN_ENV)
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
    });
    let Some(run_id) = run_id else {
        eprintln!(
            "cron deliver: --run-id is required when {} is unset",
            ferryx_hub::cron_exec::CRON_RUN_ENV
        );
        return 2;
    };
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("runtime: {error}");
            return 1;
        }
    };
    runtime.block_on(async move {
        let hosted = read_hosted_bot().await;
        let Some(bot) = hosted.bot().cloned() else {
            let refusal = not_hosted_failure(
                &ferryx_hub::supervisor_home::SupervisorId::default(),
                &hosted,
            );
            eprintln!("cron deliver: {}", refusal.message);
            return 1;
        };
        let config = load_hub_config_for(&bot).unwrap_or_default();
        let tracker_addr = config
            .tracker_addr
            .clone()
            .unwrap_or_else(|| "127.0.0.1:9119".into());
        let channels = (!request.channels.is_empty()).then(|| request.channels.clone());
        match super::mcp::deliver_cron_run_http(&tracker_addr, &run_id, &request.message, channels)
            .await
        {
            Ok(value) => {
                if request.json {
                    println!("{value}");
                } else {
                    println!("delivered {run_id}");
                }
                0
            }
            Err(error) => {
                if request.json {
                    println!("{}", json!({ "ok": false, "error": error }));
                } else {
                    eprintln!("cron deliver: {error}");
                }
                1
            }
        }
    })
}

/// `ferryx hub adopt-archived [--goal <id> | --all]`.
pub(super) fn hub_adopt_archived_cli(args: &[String]) -> i32 {
    let goal_id = match args {
        [] => None,
        [flag] if flag == "--all" => None,
        [flag, goal] if flag == "--goal" => Some(goal.clone()),
        _ => {
            eprintln!("usage: ferryx hub adopt-archived [--goal <id> | --all]");
            return 2;
        }
    };
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("runtime: {error}");
            return 1;
        }
    };
    runtime.block_on(async move {
        match adopt_archived(goal_id).await {
            Ok(reports) => {
                let failed = reports.iter().any(|report| !report.adopted);
                println!("{}", json!({ "adopted": reports }));
                i32::from(failed)
            }
            Err(failure) => {
                eprintln!("{}", failure.to_json());
                1
            }
        }
    })
}
