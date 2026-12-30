//! Pure, Tauri-free orchestration, request builders, response decoders, cron proxy, and
//! transcript export helpers for the desktop Supervisor and Supervisor Chat IPC commands.

use crate::agent_control::AgentControlOp;
use crate::daemon::protocol::{
    DaemonRequest, DaemonResponse, SupervisorBotsAction, SupervisorDispatchAction,
    SupervisorGoalAction, SupervisorReadAction, SupervisorSetupAction,
};
use crate::ipc::error::{IpcError, IpcErrorCode};
use crate::ipc::run_blocking;
use crate::remote::reference_chat::types::ReferencePromptAnswer;
use ferryx_daemon_client::daemon::client::{DaemonClient, DaemonLifecycle};
use ferryx_hub::supervisor_chat::ops::ChatOp;

/// Sends a desktop request to the daemon. One naming a bot this machine does not host is sent on
/// to the machine that holds it (D18): the daemon refused it before doing anything.
pub async fn send<L: DaemonLifecycle>(
    client: &DaemonClient<L>,
    request: DaemonRequest,
) -> Result<DaemonResponse, IpcError> {
    let Some(Some(bot)) = request.supervisor_bot_scope() else {
        return client.send_request(request).await;
    };
    let bot = bot.to_owned();
    let refused = client.send_request(request.clone()).await?;
    let elsewhere = matches!(&refused, DaemonResponse::Error { code: Some(code), .. }
        if code == ferryx_hub::holder::SUPERVISOR_NOT_HOSTED);
    if !elsewhere {
        return Ok(refused);
    }
    Ok(forward(client, bot, request).await?.unwrap_or(refused))
}

/// The holder of `bot`'s answer to a desktop request; `None` when it is not one the holder
/// answers for this machine.
async fn forward<L: DaemonLifecycle>(
    client: &DaemonClient<L>,
    bot: String,
    request: DaemonRequest,
) -> Result<Option<DaemonResponse>, IpcError> {
    let forwarded = DaemonRequest::SupervisorBots {
        request: SupervisorBotsAction::Forward {
            supervisor_id: bot,
            request: Box::new(request),
        },
    };
    match client.send_request(forwarded).await? {
        DaemonResponse::SupervisorControlOk { result } => {
            serde_json::from_value(result).map_err(|error| IpcError::internal(error.to_string()))
        }
        failed => Ok(Some(failed)),
    }
}

/// A daemon that knows these requests types every failure, so an untyped error is an older daemon.
fn failure(message: String, code: Option<String>) -> IpcError {
    failure_opt_details(message, code, None)
}

fn failure_opt_details(
    message: String,
    code: Option<String>,
    details: Option<serde_json::Value>,
) -> IpcError {
    let mut err = match code {
        None => IpcError::new(
            IpcErrorCode::DaemonUpgradeRequired,
            "The running Ferryx daemon predates the Supervisor view; it appears after the daemon restarts",
        ),
        Some(code) => IpcError::new(IpcErrorCode::from_code_str(&code), message),
    };
    if details.is_some() {
        err.details = details;
    }
    err
}

fn failure_with_details(message: String, code: String, details: serde_json::Value) -> IpcError {
    let mut error = failure(message, Some(code));
    error.details = Some(details);
    error
}

fn request_failure_to_ipc(failure: ferryx_hub::supervisor::request::RequestFailure) -> IpcError {
    let details = failure.to_json();
    failure_opt_details(failure.message, Some(failure.code), Some(details))
}

fn snapshot_from(response: DaemonResponse) -> Result<serde_json::Value, IpcError> {
    match response {
        DaemonResponse::SupervisorSnapshotOk { snapshot } => Ok(snapshot),
        DaemonResponse::Error {
            message,
            code,
            details,
        } => Err(failure_opt_details(message, code, details)),
        _ => Err(IpcError::internal(
            "Unexpected daemon supervisor snapshot response",
        )),
    }
}

fn paused_from(response: DaemonResponse) -> Result<bool, IpcError> {
    match response {
        DaemonResponse::SupervisorSetPausedOk { paused } => Ok(paused),
        DaemonResponse::Error {
            message,
            code,
            details,
        } => Err(failure_opt_details(message, code, details)),
        _ => Err(IpcError::internal(
            "Unexpected daemon supervisor pause response",
        )),
    }
}

fn goal_from(response: DaemonResponse) -> Result<serde_json::Value, IpcError> {
    match response {
        DaemonResponse::SupervisorGoalOk { snapshot } => Ok(snapshot),
        DaemonResponse::Error {
            message,
            code,
            details,
        } => Err(failure_opt_details(message, code, details)),
        _ => Err(IpcError::internal(
            "Unexpected daemon supervisor goal response",
        )),
    }
}

fn hand_over_goal_from(response: DaemonResponse) -> Result<String, IpcError> {
    match response {
        DaemonResponse::SupervisorHandOverOk { goal_id } => Ok(goal_id),
        DaemonResponse::Error {
            message,
            code,
            details,
        } => Err(failure_opt_details(message, code, details)),
        _ => Err(IpcError::internal(
            "Unexpected daemon supervisor hand-over response",
        )),
    }
}

fn receipt_from(response: DaemonResponse) -> Result<serde_json::Value, IpcError> {
    match response {
        DaemonResponse::SupervisorRequestV1Ok { receipt } => Ok(receipt),
        DaemonResponse::Error {
            message,
            code,
            details,
        } => {
            let mut error = failure(message, code);
            if details.is_some() {
                error.details = details;
            }
            Err(error)
        }
        _ => Err(IpcError::internal(
            "Unexpected daemon supervisor request response",
        )),
    }
}

fn read_from(response: DaemonResponse) -> Result<serde_json::Value, IpcError> {
    match response {
        DaemonResponse::SupervisorReadV1Ok { value } => Ok(value),
        DaemonResponse::Error {
            message,
            code,
            details,
        } => {
            let mut error = failure(message, code);
            if details.is_some() {
                error.details = details;
            }
            Err(error)
        }
        _ => Err(IpcError::internal(
            "Unexpected daemon supervisor read response",
        )),
    }
}

fn converse_from(response: DaemonResponse) -> Result<serde_json::Value, IpcError> {
    match response {
        DaemonResponse::SupervisorConverseV1Ok { value } => Ok(value),
        DaemonResponse::Error {
            message,
            code,
            details,
        } => {
            let mut error = failure(message, code);
            if details.is_some() {
                error.details = details;
            }
            Err(error)
        }
        _ => Err(IpcError::internal(
            "Unexpected daemon supervisor converse response",
        )),
    }
}

fn setup_from(response: DaemonResponse) -> Result<serde_json::Value, IpcError> {
    match response {
        DaemonResponse::SupervisorSetupOk { value } => Ok(value),
        DaemonResponse::Error {
            message,
            code,
            details,
        } => Err(failure_opt_details(message, code, details)),
        _ => Err(IpcError::internal(
            "Unexpected daemon supervisor setup response",
        )),
    }
}

fn control_result(response: DaemonResponse) -> Result<serde_json::Value, IpcError> {
    match response {
        DaemonResponse::AgentControlOk { result }
        | DaemonResponse::SupervisorControlOk { result } => Ok(result),
        DaemonResponse::Error {
            message,
            code,
            details,
        } => {
            let mut error = failure(message, code);
            if details.is_some() {
                error.details = details;
            }
            Err(error)
        }
        _ => Err(IpcError::internal(
            "Unexpected daemon supervisor control response",
        )),
    }
}

/// The daemon's answer to `SupervisorHubStart`: whether this call started the hub, or `None`
/// from an older daemon that does not know the request (an untyped error).
fn hub_start_from(response: DaemonResponse) -> Result<Option<bool>, IpcError> {
    match response {
        DaemonResponse::SupervisorControlOk { result } => {
            Ok(Some(result["started"].as_bool().unwrap_or(false)))
        }
        DaemonResponse::Error { code: None, .. } => Ok(None),
        DaemonResponse::Error {
            message,
            code,
            details,
        } => {
            let mut error = failure(message, code);
            if details.is_some() {
                error.details = details;
            }
            Err(error)
        }
        _ => Err(IpcError::internal("Unexpected daemon hub start response")),
    }
}

pub fn chat_from(response: DaemonResponse) -> Result<serde_json::Value, IpcError> {
    match response {
        DaemonResponse::SupervisorChatOk { value } => Ok(value),
        // A daemon that predates the op answers without a code: it needs a restart.
        DaemonResponse::Error { code: None, .. } => Err(IpcError::new(
            IpcErrorCode::DaemonUpgradeRequired,
            "The running Ferryx daemon predates supervisor chat; it appears after the daemon restarts",
        )),
        DaemonResponse::Error {
            message,
            code: Some(code),
            details,
        } => {
            let mut error = IpcError::new(IpcErrorCode::from_code_str(&code), message);
            error.details = details;
            Err(error)
        }
        _ => Err(IpcError::internal(
            "Unexpected daemon supervisor chat response",
        )),
    }
}

/// Runs one supervisor chat op through the daemon (forwarded or queued there on a standby).
pub async fn supervisor_chat<L: DaemonLifecycle>(
    daemon_client: &DaemonClient<L>,
    op: ChatOp,
    supervisor_id: Option<String>,
) -> Result<serde_json::Value, IpcError> {
    chat_from(
        send(
            daemon_client,
            DaemonRequest::SupervisorChatV1 { op, supervisor_id },
        )
        .await?,
    )
}

pub async fn supervisor_snapshot<L: DaemonLifecycle>(
    daemon_client: &DaemonClient<L>,
    supervisor_id: Option<String>,
) -> Result<serde_json::Value, IpcError> {
    snapshot_from(
        send(
            daemon_client,
            DaemonRequest::SupervisorSnapshot { supervisor_id },
        )
        .await?,
    )
}

pub async fn supervisor_set_paused<L: DaemonLifecycle>(
    daemon_client: &DaemonClient<L>,
    lane_key: String,
    paused: bool,
    supervisor_id: Option<String>,
) -> Result<bool, IpcError> {
    paused_from(
        send(
            daemon_client,
            DaemonRequest::SupervisorSetPaused {
                lane_key,
                paused,
                supervisor_id,
            },
        )
        .await?,
    )
}

/// Hand a running pane to the supervisor as one observed goal; answers the goal's id.
pub async fn supervisor_hand_over<L: DaemonLifecycle>(
    daemon_client: &DaemonClient<L>,
    host_id: String,
    session_id: String,
    instruction: String,
    supervisor_id: Option<String>,
) -> Result<String, IpcError> {
    hand_over_goal_from(
        send(
            daemon_client,
            DaemonRequest::SupervisorHandOver {
                host_id,
                session_id,
                instruction,
                supervisor_id,
            },
        )
        .await?,
    )
}

/// Show or steer one lane's goal contract; returns the supervisor snapshot afterwards.
pub async fn supervisor_goal<L: DaemonLifecycle>(
    daemon_client: &DaemonClient<L>,
    request: SupervisorGoalAction,
    supervisor_id: Option<String>,
) -> Result<serde_json::Value, IpcError> {
    goal_from(
        send(
            daemon_client,
            DaemonRequest::SupervisorGoal {
                request,
                supervisor_id,
            },
        )
        .await?,
    )
}

/// One unified supervisor request envelope; the daemon derives the actor.
pub async fn supervisor_request<L: DaemonLifecycle>(
    daemon_client: &DaemonClient<L>,
    envelope: serde_json::Value,
    supervisor_id: Option<String>,
) -> Result<serde_json::Value, IpcError> {
    receipt_from(
        send(
            daemon_client,
            DaemonRequest::SupervisorRequestV1 {
                envelope,
                cli: false,
                mcp: false,
                supervisor_id,
            },
        )
        .await?,
    )
}

/// The owner's Adopt action on this machine's archived goals (plan todo 13): `goalId` adopts
/// one, none adopts every goal not adopted yet. Each goal goes to the lease holder as a
/// `submit` keyed `archived:<supervisor>:<goal>`, so a repeated Adopt is idempotent.
pub async fn supervisor_adopt_archived(
    goal_id: Option<String>,
    supervisor_id: Option<String>,
) -> Result<serde_json::Value, IpcError> {
    let hosted = crate::hub_runtime::read_hosted_bot().await;
    crate::hub_runtime::require_hosted_bot_against(
        &hosted,
        supervisor_id.as_deref(),
        crate::hub_runtime::AbsentBot::Hosted,
    )
    .map_err(request_failure_to_ipc)?;
    crate::hub_runtime::adopt_archived(goal_id)
        .await
        .map(|reports| serde_json::json!({ "adopted": reports }))
        .map_err(|failure| {
            failure_with_details(
                failure.message.clone(),
                failure.code.clone(),
                failure.to_json(),
            )
        })
}

/// The open goals of this machine's archived hub that the owner can adopt.
pub async fn supervisor_adoptable(
    supervisor_id: Option<String>,
) -> Result<serde_json::Value, IpcError> {
    let hosted = crate::hub_runtime::read_hosted_bot().await;
    crate::hub_runtime::require_hosted_bot_against(
        &hosted,
        supervisor_id.as_deref(),
        crate::hub_runtime::AbsentBot::Hosted,
    )
    .map_err(request_failure_to_ipc)?;
    Ok(serde_json::json!({ "adoptable": crate::hub_runtime::adoptable_goals().await }))
}

/// A read-only unified supervisor view: one project's conversation page or the memory
/// receipts. Refusals keep their wire code (`SUPERVISOR_UNAVAILABLE`, `MEMORY_*`, ...).
pub async fn supervisor_read<L: DaemonLifecycle>(
    daemon_client: &DaemonClient<L>,
    request: SupervisorReadAction,
    supervisor_id: Option<String>,
) -> Result<serde_json::Value, IpcError> {
    read_from(
        send(
            daemon_client,
            DaemonRequest::SupervisorReadV1 {
                request,
                supervisor_id,
            },
        )
        .await?,
    )
}

/// Reach the daemon-owned hub over the same IPC channel as the Supervisor panel.
pub async fn lane_lifecycle<L: DaemonLifecycle>(
    daemon_client: &DaemonClient<L>,
    operation: String,
    body: serde_json::Value,
    supervisor_id: Option<String>,
) -> Result<Option<serde_json::Value>, IpcError> {
    let Some(response) = daemon_client
        .lane_lifecycle_for(operation, body, supervisor_id)
        .await?
    else {
        // Normal rolling handover: the webview uses its predecessor HTTP transport.
        return Ok(None);
    };
    match response {
        DaemonResponse::LaneLifecycleOk { status, value } => Ok(Some(
            serde_json::json!({ "status": status, "value": value }),
        )),
        DaemonResponse::Error {
            message,
            code,
            details,
        } => {
            let mut error = failure(message, code);
            error.details = details;
            Err(error)
        }
        _ => Err(IpcError::internal("Unexpected daemon lifecycle response")),
    }
}

fn is_valid_cron_segment(segment: &str) -> bool {
    !segment.is_empty()
        && segment.len() <= 128
        && segment != "."
        && segment != ".."
        && segment
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | ':' | '.'))
}

fn validate_hub_cron_route(
    method: &str,
    path: &str,
) -> Result<(reqwest::Method, String), IpcError> {
    let trimmed_method = method.trim().to_ascii_uppercase();
    let trimmed_path = path.trim();
    if trimmed_path.is_empty()
        || !trimmed_path.starts_with("/api/cron/")
        || trimmed_path.contains("..")
        || trimmed_path.contains('\\')
        || trimmed_path.contains('#')
        || trimmed_path
            .chars()
            .any(|c| c.is_control() || c.is_whitespace())
    {
        return Err(IpcError::new(
            IpcErrorCode::InvalidRequest,
            format!("invalid hub cron path: {trimmed_path}"),
        ));
    }

    let (route_path, query) = match trimmed_path.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (trimmed_path, None),
    };
    let segments: Vec<&str> = route_path.split('/').filter(|s| !s.is_empty()).collect();

    let allowed = match (trimmed_method.as_str(), segments.as_slice()) {
        ("GET", ["api", "cron", "presets"]) => true,
        ("POST", ["api", "cron", "presets", preset_id, "install"]) => {
            is_valid_cron_segment(preset_id)
        }
        ("GET" | "POST", ["api", "cron", "jobs"]) => true,
        ("POST", ["api", "cron", "jobs", job_id, "trigger" | "pause" | "resume"]) => {
            is_valid_cron_segment(job_id)
        }
        ("DELETE", ["api", "cron", "jobs", job_id]) => is_valid_cron_segment(job_id),
        ("GET", ["api", "cron", "runs"]) => true,
        _ => false,
    };

    if !allowed {
        return Err(IpcError::new(
            IpcErrorCode::InvalidRequest,
            format!("unsupported hub cron route: {trimmed_method} {route_path}"),
        ));
    }

    let http_method = reqwest::Method::from_bytes(trimmed_method.as_bytes()).map_err(|_| {
        IpcError::new(
            IpcErrorCode::InvalidRequest,
            format!("invalid HTTP method: {trimmed_method}"),
        )
    })?;

    let normalized_path = match query {
        Some(q) if !q.is_empty() => format!("{route_path}?{q}"),
        _ => route_path.to_owned(),
    };
    Ok((http_method, normalized_path))
}

fn normalize_hub_base_url(addr: &str) -> String {
    let trimmed = addr.trim().trim_end_matches('/');
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        trimmed.to_owned()
    } else {
        format!("http://{trimmed}")
    }
}

fn hub_cron_base_url_for(bot: &ferryx_hub::supervisor_home::SupervisorId) -> String {
    let addr = crate::hub_runtime::load_hub_config_for(bot)
        .ok()
        .and_then(|cfg| cfg.tracker_addr)
        .or_else(|| ferryx_hub::hub_env::var("FERRYX_HUB_TRACKER_ADDR").ok())
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "127.0.0.1:9119".to_owned());
    normalize_hub_base_url(&addr)
}

fn hub_cron_http_client() -> Result<&'static reqwest::Client, IpcError> {
    static CLIENT: std::sync::OnceLock<Result<reqwest::Client, String>> =
        std::sync::OnceLock::new();
    CLIENT
        .get_or_init(|| {
            reqwest::Client::builder()
                .no_proxy()
                .timeout(std::time::Duration::from_secs(15))
                .build()
                .map_err(|error| format!("failed to build hub cron HTTP client: {error}"))
        })
        .as_ref()
        .map_err(|error| IpcError::internal(error.clone()))
}

async fn proxy_hub_cron_to(
    base_url: &str,
    method: &str,
    path: &str,
    body: Option<serde_json::Value>,
) -> Result<serde_json::Value, IpcError> {
    let (http_method, validated_path) = validate_hub_cron_route(method, path)?;
    let url = format!("{}{}", base_url.trim_end_matches('/'), validated_path);
    let client = hub_cron_http_client()?;
    let mut request = client.request(http_method, &url);
    if let Some(payload) = body {
        if !payload.is_null() {
            request = request.json(&payload);
        }
    }
    let response = request.send().await.map_err(|error| {
        IpcError::new(
            IpcErrorCode::HostUnavailable,
            format!("ferryx hub cron request failed: {error}"),
        )
    })?;
    let status = response.status().as_u16();
    let bytes = response.bytes().await.map_err(|error| {
        IpcError::new(
            IpcErrorCode::IoError,
            format!("failed to read ferryx hub cron response: {error}"),
        )
    })?;
    let value = if bytes.is_empty() {
        serde_json::Value::Null
    } else {
        serde_json::from_slice::<serde_json::Value>(&bytes).unwrap_or_else(|_| {
            serde_json::Value::String(String::from_utf8_lossy(&bytes).into_owned())
        })
    };
    Ok(serde_json::json!({
        "status": status,
        "value": value,
    }))
}

/// Proxy allow-listed cron preset, job, and run requests to the local Ferryx hub HTTP API.
pub async fn hub_cron(
    method: String,
    path: String,
    body: Option<serde_json::Value>,
    supervisor_id: Option<String>,
) -> Result<serde_json::Value, IpcError> {
    let hosted = crate::hub_runtime::read_hosted_bot().await;
    let bot = crate::hub_runtime::require_hosted_bot_against(
        &hosted,
        supervisor_id.as_deref(),
        crate::hub_runtime::AbsentBot::Hosted,
    )
    .map_err(request_failure_to_ipc)?;
    if hosted.bot().is_none() {
        return Err(request_failure_to_ipc(
            crate::hub_runtime::not_hosted_failure(&bot, &hosted),
        ));
    }
    let base_url = run_blocking(move || Ok(hub_cron_base_url_for(&bot))).await?;
    proxy_hub_cron_to(&base_url, &method, &path, body).await
}

/// Saves transcript text as a new file in the user's Downloads folder and returns its path. The
/// desktop webview has no download handler, so the panel's "Export transcript" lands here. The
/// name is a plain file name (no path parts), an existing file is never overwritten, and a write
/// that fails leaves no partial file behind.
fn write_download(
    downloads: &std::path::Path,
    file_name: &str,
    text: &str,
) -> Result<std::path::PathBuf, IpcError> {
    write_download_with(downloads, file_name, text, |file, bytes| {
        use std::io::Write;
        file.write_all(bytes)
    })
}

fn write_download_with(
    downloads: &std::path::Path,
    file_name: &str,
    text: &str,
    write: impl Fn(&mut std::fs::File, &[u8]) -> std::io::Result<()>,
) -> Result<std::path::PathBuf, IpcError> {
    let plain = !file_name.is_empty()
        && file_name.len() <= 128
        && file_name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        && !file_name.starts_with('.');
    if !plain {
        return Err(IpcError::new(
            IpcErrorCode::InvalidRequest,
            "the export file name must be a plain file name",
        ));
    }
    let io = |error: std::io::Error| {
        IpcError::new(
            IpcErrorCode::IoError,
            format!("the transcript was not saved: {error}"),
        )
    };
    std::fs::create_dir_all(downloads).map_err(io)?;
    let (stem, extension) = file_name
        .rsplit_once('.')
        .map_or((file_name, String::new()), |(s, e)| (s, format!(".{e}")));
    for attempt in 0..100 {
        let name = if attempt == 0 {
            file_name.to_owned()
        } else {
            format!("{stem} ({attempt}){extension}")
        };
        let path = downloads.join(name);
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(mut file) => {
                if let Err(error) = write(&mut file, text.as_bytes()) {
                    drop(file);
                    let _ = std::fs::remove_file(&path);
                    return Err(io(error));
                }
                return Ok(path);
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(io(error)),
        }
    }
    Err(IpcError::new(
        IpcErrorCode::IoError,
        "the transcript was not saved: too many files with that name",
    ))
}

/// The isolated QA profile's home (`HOME`/`USERPROFILE` point into it), only in a
/// `local-split-qa` build launched with `FERRYX_QA_ISOLATED=1`.
fn qa_isolated_home(
    isolated: Option<&str>,
    home: Option<std::path::PathBuf>,
) -> Option<std::path::PathBuf> {
    (cfg!(feature = "local-split-qa") && isolated == Some("1"))
        .then_some(home)
        .flatten()
}

/// Where an export is saved: an isolated QA profile's `home/Downloads` first (Windows resolves
/// Downloads through the Known Folder API, which ignores `USERPROFILE`, so a QA run would
/// otherwise write into the real user's Downloads); else the platform's Downloads folder (Known
/// Folder redirection on Windows, XDG on Linux); a home-relative `Downloads` only when the
/// platform names none.
fn export_dir(
    qa_home: Option<std::path::PathBuf>,
    platform_downloads: Option<std::path::PathBuf>,
    home: Option<std::path::PathBuf>,
) -> Option<std::path::PathBuf> {
    qa_home
        .map(|home| home.join("Downloads"))
        .or(platform_downloads)
        .or_else(|| home.map(|home| home.join("Downloads")))
}

/// The panel's "Export transcript" on the desktop: the transcript text the panel read from the
/// app transcript is saved to the Downloads folder; the reply is the saved path.
pub async fn supervisor_transcript_export(
    file_name: String,
    text: String,
    platform_downloads: Option<std::path::PathBuf>,
) -> Result<String, IpcError> {
    run_blocking(move || {
        let downloads = export_dir(
            qa_isolated_home(
                std::env::var("FERRYX_QA_ISOLATED").ok().as_deref(),
                ferryx_hub::hub_env::home(),
            ),
            platform_downloads,
            ferryx_hub::hub_env::home(),
        )
        .ok_or_else(|| {
            IpcError::new(
                IpcErrorCode::IoError,
                "the transcript was not saved: this account has no Downloads folder",
            )
        })?;
        let path = write_download(&downloads, &file_name, &text)?;
        Ok(path.to_string_lossy().into_owned())
    })
    .await
}

/// How often the app asks again with the same request id after its wait for the reply ended at
/// a daemon handover. Each ask reaches whichever daemon serves the socket then; the stored
/// request joins its running turn there, so it is never typed twice. While the commit is still
/// being decided the daemon refuses it `HANDOVER_BUSY`, and for about a second after it the
/// successor answers `MHC_NOT_RUNNING` until its hub is up, so the app backs off and asks again.
const REPLY_REATTACH_ATTEMPTS: u32 = 8;

/// Whether the app asks again after an answer with `code`, once an earlier answer of the same
/// request was handed over (`handed_over`) or not.
fn reattaches(code: Option<&str>, handed_over: bool) -> bool {
    match code {
        Some(code) if code == ferryx_hub::supervisor::transcript::REPLY_HANDED_OVER => true,
        Some(code) => {
            handed_over
                && (code == ferryx_daemon_client::daemon::handover::HANDOVER_BUSY
                    || code == "MHC_NOT_RUNNING")
        }
        None => false,
    }
}
const REPLY_REATTACH_BACKOFF: std::time::Duration = std::time::Duration::from_millis(250);

/// One owner message from the panel composer: the supervisor answers on the `app` channel and
/// both are stored in the app transcript. Returns `{owner, reply, replayed}`.
pub async fn supervisor_converse<L: DaemonLifecycle>(
    daemon_client: &DaemonClient<L>,
    text: String,
    mentions: Vec<String>,
    request_id: String,
    question_id: Option<String>,
    supervisor_id: Option<String>,
) -> Result<serde_json::Value, IpcError> {
    let mut attempt = 0;
    // The last answer that said the message is stored and its turn goes on.
    let mut handed: Option<IpcError> = None;
    loop {
        let answer = converse_from(
            send(
                daemon_client,
                DaemonRequest::SupervisorConverseV1 {
                    text: text.clone(),
                    mentions: mentions.clone(),
                    request_id: request_id.clone(),
                    question_id: question_id.clone(),
                    supervisor_id: supervisor_id.clone(),
                },
            )
            .await?,
        );
        let code = match &answer {
            Err(IpcError {
                code: IpcErrorCode::Custom(code),
                ..
            }) => Some(code.clone()),
            _ => None,
        };
        let again = reattaches(code.as_deref(), handed.is_some());
        if !again || attempt == REPLY_REATTACH_ATTEMPTS {
            // Out of tries while the successor still starts: the message is stored and its turn
            // goes on, so the caller hears that, never the start-up refusal (which reads as a
            // failure and invites a resend under a new request id, a second turn).
            return match handed {
                Some(handed)
                    if again
                        && code.as_deref()
                            != Some(ferryx_hub::supervisor::transcript::REPLY_HANDED_OVER) =>
                {
                    Err(handed)
                }
                _ => answer,
            };
        }
        if code.as_deref() == Some(ferryx_hub::supervisor::transcript::REPLY_HANDED_OVER) {
            handed = answer.err();
        }
        attempt += 1;
        tokio::time::sleep(REPLY_REATTACH_BACKOFF * attempt).await;
    }
}

/// The shared supervisor SetupStatus.
pub async fn supervisor_setup_status<L: DaemonLifecycle>(
    daemon_client: &DaemonClient<L>,
    supervisor_id: Option<String>,
) -> Result<serde_json::Value, IpcError> {
    setup_from(
        send(
            daemon_client,
            DaemonRequest::SupervisorSetup {
                request: SupervisorSetupAction::Status,
                supervisor_id,
            },
        )
        .await?,
    )
}

/// The Supervisor panel snapshot (`PanelSnapshot`, camelCase): sessions, handling, log, rules,
/// decisions, the pause flag and `setupRequired` when no hub runs.
pub async fn supervisor_panel<L: DaemonLifecycle>(
    daemon_client: &DaemonClient<L>,
    supervisor_id: Option<String>,
) -> Result<serde_json::Value, IpcError> {
    read_from(
        send(
            daemon_client,
            DaemonRequest::SupervisorReadV1 {
                request: SupervisorReadAction::Panel,
                supervisor_id,
            },
        )
        .await?,
    )
}

/// The pull-request lane (`PrLane`, camelCase): PRs ordered by who acts next, and the outage
/// cause when `gh` failed. Read the same way the panel reads it, from the daemon's hub.
pub async fn supervisor_prs<L: DaemonLifecycle>(
    daemon_client: &DaemonClient<L>,
    supervisor_id: Option<String>,
) -> Result<serde_json::Value, IpcError> {
    read_from(
        send(
            daemon_client,
            DaemonRequest::SupervisorReadV1 {
                request: SupervisorReadAction::Prs,
                supervisor_id,
            },
        )
        .await?,
    )
}

/// What the desktop asks a spawn for. The fields stay flat on the wire: the desktop passes them
/// as one object, so the command takes one argument and every caller's shape is unchanged.
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpawnRequestArgs {
    pub agent: String,
    pub cwd: String,
    pub workspace_id: Option<String>,
    pub parent_session_id: Option<String>,
    pub name: Option<String>,
    pub prompt: Option<String>,
    pub request_id: String,
}

/// Open an agent pane (agent control `Spawn`), optionally as a child of a session and with a
/// prompt delivered once it first reads idle. `request_id` makes a retry deduplicate.
pub async fn agent_spawn<L: DaemonLifecycle>(
    daemon_client: &DaemonClient<L>,
    args: SpawnRequestArgs,
) -> Result<serde_json::Value, IpcError> {
    let request = DaemonRequest::AgentControl {
        request: AgentControlOp::Spawn {
            agent: args.agent,
            cwd: args.cwd,
            workspace_id: args.workspace_id,
            parent_session_id: args.parent_session_id,
            name: args.name,
            prompt: args.prompt,
            command: None,
            args: Vec::new(),
            request_id: args.request_id,
            profile: None,
        },
        host_id: None,
        // The owner's own hand-off: never a supervisor request, so it carries no lease fence.
        supervisor_fence: None,
        supervisor_account: None,
        supervisor_id: None,
    };
    control_result(send(daemon_client, request).await?)
}

/// Deliver text to a live agent pane on this machine (agent control `Deliver`). `request_id`
/// makes a retry deduplicate, so the same send is never typed into the pane twice. The reply is
/// `{ delivery }` with its stage; `observe_ms: 0` waits the default turn-start deadline.
pub async fn agent_deliver<L: DaemonLifecycle>(
    daemon_client: &DaemonClient<L>,
    session_id: String,
    text: String,
    request_id: String,
) -> Result<serde_json::Value, IpcError> {
    control_result(send(daemon_client, deliver_request(session_id, text, request_id)).await?)
}

/// One team-machine operation on this machine's daemon (`triage`, `inboxAnswer`,
/// `clearUnknownDraft`, ...), its camelCase body exactly what
/// `POST /api/v1/agent-control/team/{op}` takes. The reply is the daemon's result as is.
/// `supervisor_id` names a bot held elsewhere whose panel showed the ask: an inbox answer or
/// cancel this machine's inbox does not hold goes to that bot's holder.
pub async fn agent_control_team<L: DaemonLifecycle>(
    daemon_client: &DaemonClient<L>,
    op: String,
    body: serde_json::Value,
    supervisor_id: Option<String>,
) -> Result<serde_json::Value, IpcError> {
    let request = team_request(&op, body, &local_host_id())?;
    if let Some(bot) = supervisor_id.filter(|_| belongs_to_bot_machine(&request)) {
        if let Some(answer) = forward(daemon_client, bot, request.clone()).await? {
            return control_result(answer);
        }
    }
    control_result(daemon_client.send_request(request).await?)
}

/// Whether a team operation from the panel of a bot held elsewhere goes to that bot's machine: an
/// inbox answer, and any row on another computer (the ids in such a panel are the holder's, which
/// may be the only one that reaches the pane). A pane of this computer is operated here.
fn belongs_to_bot_machine(request: &DaemonRequest) -> bool {
    matches!(
        request,
        DaemonRequest::AgentControl {
            request: AgentControlOp::InboxAnswer(_) | AgentControlOp::InboxCancel(_),
            host_id: None,
            ..
        } | DaemonRequest::AgentControl {
            host_id: Some(_),
            ..
        }
    )
}

/// The `AgentControl` request for one named team operation. The name must be a team operation
/// and the body must parse as that operation, the same check the remote route makes. A top-level
/// `hostId` (the host part of the panel row's session ref) is the routing envelope: it is lifted
/// out of the body and names the pane's machine by the [`agent_target`] rule, so `local` or this
/// machine's own id runs here and any other host is reached through its paired route (on a
/// standby, through the lease holder).
fn team_request(
    op_name: &str,
    mut body: serde_json::Value,
    local_host_id: &str,
) -> Result<DaemonRequest, IpcError> {
    let fields = body.as_object_mut().ok_or_else(|| {
        IpcError::new(
            IpcErrorCode::InvalidArgument,
            "the team operation body is not an object",
        )
    })?;
    let host_id = match fields.remove("hostId") {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::String(host)) if !host.is_empty() => {
            (host != ferryx_hub::agent_control::LOCAL_HOST_ID && host != local_host_id)
                .then_some(host)
        }
        Some(_) => {
            return Err(IpcError::new(
                IpcErrorCode::InvalidArgument,
                "the team operation hostId is not a host id",
            ))
        }
    };
    let supervisor_fence = fields
        .remove("supervisorFence")
        .and_then(|value| value.as_u64());
    let supervisor_account = fields
        .remove("supervisorAccount")
        .and_then(|value| value.as_str().map(str::to_string));
    let supervisor_id = match fields.remove("supervisorId") {
        None => None,
        Some(value) => ferryx_agent_control_proto::fence::deserialize_optional_supervisor_id(value)
            .map_err(|error| {
                IpcError::new(
                    IpcErrorCode::InvalidArgument,
                    format!("invalid supervisorId: {error}"),
                )
            })?,
    };
    fields.insert("op".into(), serde_json::json!(op_name));
    let request = match serde_json::from_value::<AgentControlOp>(body) {
        Ok(request)
            if request
                .team_machine_op()
                .is_some_and(|team| team.op_name() == op_name) =>
        {
            request
        }
        _ => {
            return Err(IpcError::new(
                IpcErrorCode::InvalidArgument,
                format!("no team operation `{op_name}` matches this body"),
            ))
        }
    };
    Ok(DaemonRequest::AgentControl {
        request,
        host_id,
        supervisor_fence,
        supervisor_account,
        supervisor_id,
    })
}

fn deliver_request(session_id: String, text: String, request_id: String) -> DaemonRequest {
    DaemonRequest::AgentControl {
        request: AgentControlOp::Deliver {
            session_id,
            text,
            request_id,
            observe_ms: 0,
            expected_conversation_id: None,
        },
        host_id: None,
        // The owner's own send: never a supervisor request, so it carries no lease fence.
        supervisor_fence: None,
        supervisor_account: None,
        supervisor_id: None,
    }
}

/// Runs automatic supervisor setup in the daemon-hosted hub; returns the fresh SetupStatus.
pub async fn supervisor_setup_run<L: DaemonLifecycle>(
    daemon_client: &DaemonClient<L>,
    import_memory: bool,
    projects: Vec<crate::hub_runtime::SetupProject>,
    supervisor_id: Option<String>,
) -> Result<serde_json::Value, IpcError> {
    setup_from(
        send(
            daemon_client,
            DaemonRequest::SupervisorSetup {
                request: SupervisorSetupAction::Run {
                    import_memory,
                    projects,
                },
                supervisor_id,
            },
        )
        .await?,
    )
}

/// Every supervised project with its "give my project decisions to agents" switch:
/// `{projects: [{projectId, name, repoIdentity, enabled, items}]}`.
pub async fn supervisor_project_memory<L: DaemonLifecycle>(
    daemon_client: &DaemonClient<L>,
    supervisor_id: Option<String>,
) -> Result<serde_json::Value, IpcError> {
    setup_from(
        send(
            daemon_client,
            DaemonRequest::SupervisorSetup {
                request: SupervisorSetupAction::ProjectMemory,
                supervisor_id,
            },
        )
        .await?,
    )
}

/// Turns one project's switch on or off; answers the fresh list.
pub async fn supervisor_set_project_memory<L: DaemonLifecycle>(
    daemon_client: &DaemonClient<L>,
    repo_identity: String,
    enabled: bool,
    supervisor_id: Option<String>,
) -> Result<serde_json::Value, IpcError> {
    setup_from(
        send(
            daemon_client,
            DaemonRequest::SupervisorSetup {
                request: SupervisorSetupAction::SetProjectMemory {
                    repo_identity,
                    enabled,
                },
                supervisor_id,
            },
        )
        .await?,
    )
}

/// Adopts every adoptable legacy lane as the owner: {adopted: [lane], refused: [{lane, code, message}]}.
pub async fn supervisor_adopt_all<L: DaemonLifecycle>(
    daemon_client: &DaemonClient<L>,
    supervisor_id: Option<String>,
) -> Result<serde_json::Value, IpcError> {
    setup_from(
        send(
            daemon_client,
            DaemonRequest::SupervisorSetup {
                request: SupervisorSetupAction::AdoptAll,
                supervisor_id,
            },
        )
        .await?,
    )
}

/// A `<hostId>:<backendSessionId>` handle split for agent control: the host is `None` (this
/// daemon) when it names this machine, else the paired host that owns the pane.
fn agent_target(
    session_ref: &str,
    local_host_id: &str,
) -> Result<(Option<String>, String), IpcError> {
    let parsed = ferryx_hub::supervisor::panel_contract::SessionRef::parse(session_ref)
        .map_err(|error| IpcError::new(IpcErrorCode::InvalidArgument, error.to_string()))?;
    let host = parsed.host_id();
    let host_id = (host != ferryx_hub::agent_control::LOCAL_HOST_ID && host != local_host_id)
        .then(|| host.to_owned());
    Ok((host_id, parsed.backend_session_id().to_owned()))
}

/// The agent-control request that stops one session: the provider's interrupt key, straight to
/// the daemon. No hub and no engine are on this path, so it works when either is down.
fn stop_request(
    session_ref: &str,
    local_host_id: &str,
    request_id: String,
) -> Result<DaemonRequest, IpcError> {
    let (host_id, session_id) = agent_target(session_ref, local_host_id)?;
    Ok(DaemonRequest::AgentControl {
        request: AgentControlOp::Stop {
            session_id,
            request_id: Some(request_id),
        },
        host_id,
        // The owner's own stop: never a supervisor request, so it carries no lease fence.
        supervisor_fence: None,
        supervisor_account: None,
        supervisor_id: None,
    })
}

/// The request that marks one session's current attention episode read on the computer that
/// owns it. A pane of this computer takes the same `AcknowledgeAgentOutcome` a focused pane
/// sends; a paired computer's pane is forwarded there as agent control, because this daemon's
/// own read store does not judge that pane and a local mark would be lost on the next read.
fn acknowledge_request(
    session_ref: &str,
    local_host_id: &str,
    expected_episode: Option<String>,
) -> Result<DaemonRequest, IpcError> {
    let (host_id, session_id) = agent_target(session_ref, local_host_id)?;
    Ok(match host_id {
        None => DaemonRequest::AcknowledgeAgentOutcome {
            session_id,
            expected_episode,
        },
        Some(host_id) => DaemonRequest::AgentControl {
            request: AgentControlOp::Acknowledge {
                session_id,
                expected_episode,
            },
            host_id: Some(host_id),
            // The owner's own read: never a supervisor request, so it carries no lease fence.
            supervisor_fence: None,
            supervisor_account: None,
            supervisor_id: None,
        },
    })
}

/// The agent-control request for an owner's tap on a decision card. The screen revision is the
/// stale guard: an answer for a screen that moved on types nothing.
fn answer_request(
    session_ref: &str,
    local_host_id: &str,
    prompt_id: String,
    screen_revision: String,
    answer: ReferencePromptAnswer,
    request_id: String,
) -> Result<DaemonRequest, IpcError> {
    let (host_id, session_id) = agent_target(session_ref, local_host_id)?;
    Ok(DaemonRequest::AgentControl {
        request: AgentControlOp::Answer {
            session_id,
            prompt_id,
            screen_revision,
            answer,
            request_id: Some(request_id),
        },
        host_id,
        // The owner's own tap: never a supervisor request, so it carries no lease fence.
        supervisor_fence: None,
        supervisor_account: None,
        supervisor_id: None,
    })
}

fn local_host_id() -> String {
    crate::remote::reference_chat::files::reference_host_id()
}

/// Names the bot whose panel the owner acted in, so its machine runs the operation. A pane of
/// this computer is operated here; a recovery card always belongs to the bot.
fn name_bot(request: &mut DaemonRequest, supervisor_id: Option<String>) {
    let DaemonRequest::AgentControl {
        request: operation,
        host_id,
        ..
    } = request
    else {
        return;
    };
    if host_id.is_some()
        || crate::remote::server::agent_control_service::is_recovery_card_answer(operation)
    {
        request.set_supervisor_id(supervisor_id);
    }
}

/// Stop one session. Straight to agent control (the provider's interrupt key), never through
/// the hub or the engine.
pub async fn session_stop<L: DaemonLifecycle>(
    daemon_client: &DaemonClient<L>,
    session_ref: String,
    supervisor_id: Option<String>,
) -> Result<serde_json::Value, IpcError> {
    let mut request = stop_request(
        &session_ref,
        &local_host_id(),
        uuid::Uuid::new_v4().to_string(),
    )?;
    name_bot(&mut request, supervisor_id);
    control_result(send(daemon_client, request).await?)
}

/// The owner dismissed one session's attention (an Inbox row): its current episode is marked
/// read on the computer that owns the session, so it stays read after a reload or restart and
/// on every other client.
pub async fn session_acknowledge<L: DaemonLifecycle>(
    daemon_client: &DaemonClient<L>,
    session_ref: String,
    expected_episode: Option<String>,
) -> Result<(), IpcError> {
    let request = acknowledge_request(&session_ref, &local_host_id(), expected_episode)?;
    match send(daemon_client, request).await? {
        DaemonResponse::AcknowledgeAgentOutcomeOk | DaemonResponse::AgentControlOk { .. } => Ok(()),
        DaemonResponse::Error { message, code, .. } => Err(failure(message, code)),
        _ => Err(IpcError::internal("Unexpected daemon acknowledge response")),
    }
}

/// The owner answers a decision card: an option, or typed text where the prompt takes it. No
/// answer gate: it is the owner's own answer.
pub async fn supervisor_answer<L: DaemonLifecycle>(
    daemon_client: &DaemonClient<L>,
    session_ref: String,
    prompt_id: String,
    screen_revision: String,
    option_index: Option<u32>,
    custom_text: Option<String>,
    supervisor_id: Option<String>,
) -> Result<serde_json::Value, IpcError> {
    let answer = ReferencePromptAnswer {
        option_index,
        custom_text,
        ..Default::default()
    };
    if !answer.is_single_choice() {
        return Err(IpcError::new(
            IpcErrorCode::InvalidArgument,
            "an answer is one option or one typed text",
        ));
    }
    let mut request = answer_request(
        &session_ref,
        &local_host_id(),
        prompt_id,
        screen_revision,
        answer,
        uuid::Uuid::new_v4().to_string(),
    )?;
    name_bot(&mut request, supervisor_id);
    control_result(send(daemon_client, request).await?)
}

/// Pause (`true`) or resume (`false`) every supervisor action at once.
pub async fn supervisor_pause<L: DaemonLifecycle>(
    daemon_client: &DaemonClient<L>,
    paused: bool,
    supervisor_id: Option<String>,
) -> Result<serde_json::Value, IpcError> {
    control_result(
        send(
            daemon_client,
            DaemonRequest::SupervisorGlobalPause {
                paused,
                supervisor_id,
            },
        )
        .await?,
    )
}

/// The persisted supervisor settings; with `enabled` set, the owner turns the supervisor on or
/// off first. The reply's `enabled` is true only for the owner home that turned it on.
pub async fn supervisor_settings<L: DaemonLifecycle>(
    daemon_client: &DaemonClient<L>,
    enabled: Option<bool>,
    supervisor_id: Option<String>,
) -> Result<serde_json::Value, IpcError> {
    control_result(
        send(
            daemon_client,
            DaemonRequest::SupervisorSettings {
                enabled,
                supervisor_id,
            },
        )
        .await?,
    )
}

/// Undo one action-log entry through its undo handle.
pub async fn supervisor_action_undo<L: DaemonLifecycle>(
    daemon_client: &DaemonClient<L>,
    id: i64,
    supervisor_id: Option<String>,
) -> Result<serde_json::Value, IpcError> {
    control_result(
        send(
            daemon_client,
            DaemonRequest::SupervisorActionUndo { id, supervisor_id },
        )
        .await?,
    )
}

/// The account's supervisor bots, their holders and the bot this machine hosts, or one change to
/// them: `action` is a `SupervisorBotsAction` (`{"action": "host", "supervisorId": "work"}`).
/// The daemon runs it, so a switch goes on when the window that asked is closed.
pub async fn supervisor_bots<L: DaemonLifecycle>(
    daemon_client: &DaemonClient<L>,
    request: SupervisorBotsAction,
) -> Result<serde_json::Value, IpcError> {
    // Peer operations have their own typed commands; the webview never names one here.
    if matches!(
        request,
        SupervisorBotsAction::Call { .. } | SupervisorBotsAction::Forward { .. }
    ) {
        return Err(IpcError::new(
            IpcErrorCode::InvalidArgument,
            "a peer operation is not a supervisor bot action",
        ));
    }
    control_result(
        daemon_client
            .send_request(DaemonRequest::SupervisorBots { request })
            .await?,
    )
}

/// The setup card's "start the supervisor", as `ferryx hub start` does; the daemon is never
/// restarted, so live PTY sessions stay up. Returns whether this call started the hub (`false`
/// when it already ran). Unix sends `start` on the local hub control socket. Without one
/// (Windows) the daemon starts it in process (`SupervisorHubStart`); an older daemon that does
/// not know that request falls back to the control socket, which refuses as `UNSUPPORTED`.
pub async fn supervisor_start<L: DaemonLifecycle>(
    daemon_client: &DaemonClient<L>,
    supervisor_id: Option<String>,
) -> Result<bool, IpcError> {
    if cfg!(not(unix)) {
        if let Some(started) = hub_start_from(
            send(
                daemon_client,
                DaemonRequest::SupervisorHubStart {
                    supervisor_id: supervisor_id.clone(),
                },
            )
            .await?,
        )? {
            return Ok(started);
        }
    }
    if supervisor_id.is_some() {
        let hosted = crate::hub_runtime::read_hosted_bot().await;
        crate::hub_runtime::require_hosted_bot_against(
            &hosted,
            supervisor_id.as_deref(),
            crate::hub_runtime::AbsentBot::Hosted,
        )
        .map_err(request_failure_to_ipc)?;
    }
    run_blocking(|| {
        crate::hub_runtime::start_hub_over_control_socket().map_err(|error| {
            IpcError::new(IpcErrorCode::from_code_str(error.code()), error.to_string())
        })
    })
    .await
}

/// "Start a session": submit owner work to an explicit project. A request without a project
/// is refused here, before the daemon is asked: the panel never guesses one.
fn dispatch_request(
    project_id: &str,
    title: String,
    instruction: String,
    requirements: Vec<ferryx_hub::goals::contract::RequirementSpec>,
    host_id: Option<String>,
    session_id: Option<String>,
    message_id: String,
) -> Result<DaemonRequest, IpcError> {
    let invalid = |message: &str| IpcError::new(IpcErrorCode::InvalidArgument, message);
    if project_id.trim().is_empty() {
        return Err(invalid("a dispatch needs an explicit project"));
    }
    if title.trim().is_empty() || instruction.trim().is_empty() {
        return Err(invalid("a dispatch needs a title and an instruction"));
    }
    if requirements.is_empty() {
        return Err(invalid("a dispatch needs at least one requirement"));
    }
    if session_id.is_some() && host_id.is_none() {
        return Err(invalid("binding a session needs its host"));
    }
    let work = ferryx_hub::supervisor::admission::SubmitWork {
        project_id: Some(project_id.trim().to_owned()),
        host_id: host_id.clone(),
        kind: None,
        title,
        instruction: instruction.clone(),
        requirements,
        cwd: None,
        operations: Vec::new(),
        turn_limit: None,
    };
    Ok(DaemonRequest::SupervisorDispatch {
        request: SupervisorDispatchAction::Submit {
            message_id,
            body: instruction,
            host_id,
            session_id,
            work: Box::new(work),
        },
        supervisor_id: None,
    })
}

/// Start work in a project from the panel's "+" or composer. Admitted as the owner through the
/// existing dispatch path; the work narrows to what the owner chose, never widens.
#[allow(clippy::too_many_arguments)]
pub async fn supervisor_dispatch<L: DaemonLifecycle>(
    daemon_client: &DaemonClient<L>,
    project_id: String,
    title: String,
    instruction: String,
    requirements: Vec<ferryx_hub::goals::contract::RequirementSpec>,
    host_id: Option<String>,
    session_id: Option<String>,
    supervisor_id: Option<String>,
) -> Result<serde_json::Value, IpcError> {
    let mut request = dispatch_request(
        &project_id,
        title,
        instruction,
        requirements,
        host_id,
        session_id,
        uuid::Uuid::new_v4().to_string(),
    )?;
    if supervisor_id.is_some() {
        request.set_supervisor_id(supervisor_id);
    }
    match send(daemon_client, request).await? {
        DaemonResponse::SupervisorDispatchOk { result } => Ok(result),
        DaemonResponse::Error {
            message,
            code,
            details,
        } => {
            let mut error = failure(message, code);
            if details.is_some() {
                error.details = details;
            }
            Err(error)
        }
        _ => Err(IpcError::internal(
            "Unexpected daemon supervisor dispatch response",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_webview_names_no_peer_operation_as_a_bot_action() {
        let call = serde_json::from_value(serde_json::json!({
            "action": "call", "supervisorId": "work",
            "operation": {"kind": "supervisorControl", "action": {}, "supervisorId": "work"},
        }))
        .unwrap();
        // Refused before the daemon is contacted.
        let refused = supervisor_bots(&crate::daemon::client::DaemonClient::new(), call).await;
        assert_eq!(refused.unwrap_err().code, IpcErrorCode::InvalidArgument);
    }

    /// The routing envelope: a row on this machine runs here, a row on another host names it, and
    /// the envelope never reaches the operation body.
    #[test]
    fn a_team_operation_routes_by_its_host_id_envelope() {
        let triage = |host: serde_json::Value| serde_json::json!({ "requestId": "r1", "sessionId": "s9", "state": "done", "hostId": host });
        let host_of = |request: DaemonRequest| match request {
            DaemonRequest::AgentControl {
                request, host_id, ..
            } => {
                assert!(
                    matches!(request, AgentControlOp::Triage(ref payload) if payload.session_id == "s9"),
                    "{request:?}"
                );
                host_id
            }
            other => panic!("{other:?}"),
        };
        assert_eq!(
            host_of(team_request("triage", triage(serde_json::json!("local")), "studio").unwrap()),
            None
        );
        assert_eq!(
            host_of(team_request("triage", triage(serde_json::json!("studio")), "studio").unwrap()),
            None
        );
        assert_eq!(
            host_of(team_request("triage", triage(serde_json::Value::Null), "studio").unwrap()),
            None
        );
        let pro = "https://relay.example.test/host/mach-pro";
        assert_eq!(
            host_of(team_request("triage", triage(serde_json::json!(pro)), "studio").unwrap()),
            Some(pro.to_owned())
        );
        let draft = serde_json::json!({ "requestId": "r2", "sessionId": "s9", "draftRequestId": "d1", "hostId": pro });
        let DaemonRequest::AgentControl {
            request, host_id, ..
        } = team_request("clearUnknownDraft", draft, "studio").unwrap()
        else {
            panic!("not agent control");
        };
        assert!(
            matches!(request, AgentControlOp::ClearUnknownDraft(_)),
            "{request:?}"
        );
        assert_eq!(host_id.as_deref(), Some(pro));
        for bad in [serde_json::json!(7), serde_json::json!("")] {
            let error = team_request("triage", triage(bad), "studio").unwrap_err();
            assert_eq!(error.code, IpcErrorCode::InvalidArgument);
        }
        let overlong = "a".repeat(33);
        for bad in [
            serde_json::json!(null),
            serde_json::json!(123),
            serde_json::json!(true),
            serde_json::json!([]),
            serde_json::json!({}),
            serde_json::json!(""),
            serde_json::json!("Work"),
            serde_json::json!("../x"),
            serde_json::json!("1abc"),
            serde_json::json!(overlong),
        ] {
            let body = serde_json::json!({
                "requestId": "r-bad-bot",
                "sessionId": "s9",
                "state": "done",
                "supervisorId": bad,
            });
            let error = team_request("triage", body, "studio").unwrap_err();
            assert_eq!(error.code, IpcErrorCode::InvalidArgument, "{bad}");
        }
        let with_bot = serde_json::json!({
            "requestId": "r-work-bot",
            "sessionId": "s9",
            "state": "done",
            "supervisorId": "work",
        });
        let DaemonRequest::AgentControl { supervisor_id, .. } =
            team_request("triage", with_bot, "studio").unwrap()
        else {
            panic!("not agent control");
        };
        assert_eq!(supervisor_id.as_deref(), Some("work"));
    }

    #[test]
    fn a_setup_answer_is_its_value_and_an_untyped_error_is_an_older_daemon() {
        let value = serde_json::json!({"nextAction": "map_projects"});
        assert_eq!(
            setup_from(DaemonResponse::SupervisorSetupOk {
                value: value.clone()
            })
            .unwrap(),
            value
        );
        let older = setup_from(DaemonResponse::Error {
            message: "unknown".into(),
            code: None,
            details: None,
        })
        .unwrap_err();
        assert_eq!(older.code, IpcErrorCode::DaemonUpgradeRequired);
    }

    #[test]
    fn a_hub_start_answer_is_whether_it_started_and_an_untyped_error_is_an_older_daemon() {
        let ok = |started| DaemonResponse::SupervisorControlOk {
            result: serde_json::json!({ "started": started }),
        };
        assert_eq!(hub_start_from(ok(true)).unwrap(), Some(true));
        assert_eq!(hub_start_from(ok(false)).unwrap(), Some(false));
        let older = DaemonResponse::Error {
            message: "Malformed request: unknown variant".into(),
            code: None,
            details: None,
        };
        assert_eq!(
            hub_start_from(older).unwrap(),
            None,
            "an older daemon keeps the control-socket path"
        );
        let standby = DaemonResponse::Error {
            message: "another machine runs the supervisor".into(),
            code: Some("SUPERVISOR_STANDBY".into()),
            details: Some(
                serde_json::json!({"holderMachineId": "mach-b", "holderLabel": "Laptop B"}),
            ),
        };
        let error = hub_start_from(standby).unwrap_err();
        assert_eq!(
            error.code,
            IpcErrorCode::Custom("SUPERVISOR_STANDBY".into())
        );
        assert_eq!(
            error.details,
            Some(serde_json::json!({"holderMachineId": "mach-b", "holderLabel": "Laptop B"}))
        );
    }

    #[test]
    fn a_deliver_is_a_local_unfenced_agent_control_deliver_with_the_default_turn_start_wait() {
        let request = deliver_request("pane-1".into(), "Review notes".into(), "r1".into());
        let DaemonRequest::AgentControl {
            request,
            host_id,
            supervisor_fence,
            supervisor_account,
            supervisor_id,
        } = request
        else {
            panic!("a deliver is an agent control request");
        };
        assert_eq!(
            request,
            AgentControlOp::Deliver {
                session_id: "pane-1".into(),
                text: "Review notes".into(),
                request_id: "r1".into(),
                observe_ms: 0,
                expected_conversation_id: None,
            }
        );
        assert_eq!(host_id, None);
        assert!(supervisor_fence.is_none());
        assert!(supervisor_account.is_none());
        assert!(supervisor_id.is_none());
    }

    #[test]
    fn a_local_session_ref_stops_on_this_daemon_and_a_paired_one_forwards_to_its_host() {
        let local = stop_request("local:pane-1", "local", "r1".into()).unwrap();
        assert!(matches!(
            local,
            DaemonRequest::AgentControl { host_id: None, request: AgentControlOp::Stop { ref session_id, request_id: Some(ref id) }, .. }
                if session_id == "pane-1" && id == "r1"
        ));
        // A host id that is this machine's own configured id is local too.
        let own = stop_request("studio:pane-1", "studio", "r1".into()).unwrap();
        assert!(matches!(
            own,
            DaemonRequest::AgentControl { host_id: None, .. }
        ));
        let remote = stop_request("omarchy:pane:7", "studio", "r2".into()).unwrap();
        assert!(matches!(
            remote,
            DaemonRequest::AgentControl { host_id: Some(ref host), request: AgentControlOp::Stop { ref session_id, .. }, .. }
                if host == "omarchy" && session_id == "pane:7"
        ));
    }

    #[test]
    fn a_local_acknowledgement_stays_on_this_daemon_and_a_paired_one_forwards_to_its_host() {
        let local = acknowledge_request("local:pane-1", "studio", Some("done:1".into())).unwrap();
        assert!(matches!(
            local,
            DaemonRequest::AcknowledgeAgentOutcome { ref session_id, expected_episode: Some(ref episode) }
                if session_id == "pane-1" && episode == "done:1"
        ));
        let own = acknowledge_request("studio:pane-1", "studio", None).unwrap();
        assert!(matches!(
            own,
            DaemonRequest::AcknowledgeAgentOutcome {
                expected_episode: None,
                ..
            }
        ));
        let host = "https://relay.ferryx.dev/host/36b219b4-88e1-4612-9ac2-d41bd4830064";
        let remote =
            acknowledge_request(&format!("{host}:aba9777f"), "studio", Some("done:7".into()))
                .unwrap();
        assert!(matches!(
            remote,
            DaemonRequest::AgentControl {
                host_id: Some(ref target),
                request: AgentControlOp::Acknowledge { ref session_id, expected_episode: Some(ref episode) },
                supervisor_fence: None,
                ..
            } if target == host && session_id == "aba9777f" && episode == "done:7"
        ));
        assert_eq!(
            acknowledge_request("nohost", "studio", None)
                .unwrap_err()
                .code,
            IpcErrorCode::InvalidArgument
        );
    }

    #[test]
    fn a_malformed_session_ref_is_refused_before_the_daemon_is_asked() {
        for bad in ["nohost", ":pane", "host:", ""] {
            assert_eq!(
                stop_request(bad, "local", "r".into()).unwrap_err().code,
                IpcErrorCode::InvalidArgument,
                "{bad}"
            );
        }
    }

    #[test]
    fn an_owner_tap_carries_the_stale_guard_and_the_chosen_option_only() {
        let request = answer_request(
            "local:pane-1",
            "local",
            "p1".into(),
            "rev-9".into(),
            ReferencePromptAnswer {
                option_index: Some(2),
                ..Default::default()
            },
            "r".into(),
        )
        .unwrap();
        let DaemonRequest::AgentControl {
            request:
                AgentControlOp::Answer {
                    prompt_id,
                    screen_revision,
                    answer,
                    session_id,
                    ..
                },
            host_id,
            ..
        } = request
        else {
            panic!("an answer is an agent-control answer");
        };
        assert_eq!(
            (
                prompt_id.as_str(),
                screen_revision.as_str(),
                session_id.as_str()
            ),
            ("p1", "rev-9", "pane-1")
        );
        assert_eq!(host_id, None);
        assert_eq!(answer.option_index, Some(2));
        assert!(answer.is_single_choice(), "exactly one answer shape");
    }

    fn requirement() -> ferryx_hub::goals::contract::RequirementSpec {
        ferryx_hub::goals::contract::RequirementSpec {
            id: "r1".into(),
            text: "result.txt contains READY".into(),
            verifier: "verify.sh exits 0".into(),
        }
    }

    #[test]
    fn a_dispatch_names_its_project_and_is_refused_without_one() {
        let request = dispatch_request(
            " proj-1 ",
            "Fix relay".into(),
            "Fix the reconnect".into(),
            vec![requirement()],
            Some("omarchy".into()),
            None,
            "m1".into(),
        )
        .unwrap();
        let DaemonRequest::SupervisorDispatch {
            request:
                SupervisorDispatchAction::Submit {
                    message_id,
                    host_id,
                    session_id,
                    work,
                    ..
                },
            ..
        } = request
        else {
            panic!("a dispatch is a submit");
        };
        assert_eq!(message_id, "m1");
        assert_eq!(host_id.as_deref(), Some("omarchy"));
        assert_eq!(session_id, None);
        assert_eq!(
            work.project_id.as_deref(),
            Some("proj-1"),
            "the explicit project, trimmed"
        );
        assert!(
            work.operations.is_empty(),
            "a dispatch asks for no extra operations"
        );

        let refused = |project: &str| {
            dispatch_request(
                project,
                "t".into(),
                "i".into(),
                vec![requirement()],
                None,
                None,
                "m".into(),
            )
            .unwrap_err()
            .code
        };
        assert_eq!(refused(""), IpcErrorCode::InvalidArgument);
        assert_eq!(refused("   "), IpcErrorCode::InvalidArgument);
    }

    #[test]
    fn a_dispatch_needs_a_title_an_instruction_a_requirement_and_a_host_for_a_bound_session() {
        let build = |title: &str,
                     instruction: &str,
                     requirements: Vec<_>,
                     host: Option<&str>,
                     session: Option<&str>| {
            dispatch_request(
                "p",
                title.into(),
                instruction.into(),
                requirements,
                host.map(str::to_owned),
                session.map(str::to_owned),
                "m".into(),
            )
        };
        assert!(build("", "i", vec![requirement()], None, None).is_err());
        assert!(build("t", " ", vec![requirement()], None, None).is_err());
        assert!(build("t", "i", Vec::new(), None, None).is_err());
        assert!(build("t", "i", vec![requirement()], None, Some("pane-1")).is_err());
        assert!(build("t", "i", vec![requirement()], Some("h"), Some("pane-1")).is_ok());
    }

    #[test]
    fn control_replies_carry_their_result_and_a_refusal_keeps_its_code_and_details() {
        let ok = DaemonResponse::SupervisorControlOk {
            result: serde_json::json!({"paused": true}),
        };
        assert_eq!(control_result(ok).unwrap()["paused"], true);
        let agent = DaemonResponse::AgentControlOk {
            result: serde_json::json!({"receipt": {"stage": "accepted"}}),
        };
        assert_eq!(
            control_result(agent).unwrap()["receipt"]["stage"],
            "accepted"
        );
        let stale = DaemonResponse::Error {
            message: "the screen moved on".into(),
            code: Some("REQUEST_CONFLICT".into()),
            details: Some(serde_json::json!({"status": 409})),
        };
        let error = control_result(stale).unwrap_err();
        assert_eq!(error.code, IpcErrorCode::RequestConflict);
        assert_eq!(error.details.unwrap()["status"], 409);
        let old = DaemonResponse::Error {
            message: "unknown variant".into(),
            code: None,
            details: None,
        };
        assert_eq!(
            control_result(old).unwrap_err().code,
            IpcErrorCode::DaemonUpgradeRequired
        );
    }

    #[test]
    fn an_untyped_error_means_the_daemon_is_older() {
        let old = DaemonResponse::Error {
            message: "unknown variant".into(),
            code: None,
            details: None,
        };
        assert_eq!(
            snapshot_from(old).unwrap_err().code,
            IpcErrorCode::DaemonUpgradeRequired
        );
        let typed = DaemonResponse::Error {
            message: "the supervisor hub is not open in this daemon".into(),
            code: Some("SUPERVISOR_UNAVAILABLE".into()),
            details: None,
        };
        assert_ne!(
            paused_from(typed).unwrap_err().code,
            IpcErrorCode::DaemonUpgradeRequired
        );
        assert!(paused_from(DaemonResponse::SupervisorSetPausedOk { paused: true }).unwrap());
    }

    #[test]
    fn a_goal_reply_carries_the_snapshot_and_a_conflict_stays_typed() {
        let ok = DaemonResponse::SupervisorGoalOk {
            snapshot: serde_json::json!({"lanes": []}),
        };
        assert_eq!(goal_from(ok).unwrap(), serde_json::json!({"lanes": []}));
        let conflict = DaemonResponse::Error {
            message: "lane ledger has no proposal awaiting approval".into(),
            code: Some("REQUEST_CONFLICT".into()),
            details: None,
        };
        assert_eq!(
            goal_from(conflict).unwrap_err().code,
            IpcErrorCode::RequestConflict
        );
        let request: SupervisorGoalAction =
            serde_json::from_value(serde_json::json!({"action": "approve", "laneKey": "ledger"}))
                .unwrap();
        assert_eq!(
            request,
            SupervisorGoalAction::Approve {
                lane_key: "ledger".into()
            }
        );
    }

    #[test]
    fn a_supervisor_request_reply_carries_the_receipt_and_a_refusal_keeps_its_details() {
        let ok = DaemonResponse::SupervisorRequestV1Ok {
            receipt: serde_json::json!({"goalId": "g", "revision": 2}),
        };
        assert_eq!(receipt_from(ok).unwrap()["revision"], 2);
        let stale = DaemonResponse::Error {
            message: "goal g revision changed".into(),
            code: Some("REVISION_CONFLICT".into()),
            details: Some(serde_json::json!({"code": "REVISION_CONFLICT", "status": 409})),
        };
        let error = receipt_from(stale).unwrap_err();
        assert_ne!(error.code, IpcErrorCode::DaemonUpgradeRequired);
        assert_eq!(error.details.unwrap()["status"], 409);
    }

    #[test]
    fn a_supervisor_read_reply_carries_the_view_and_a_refusal_keeps_its_code() {
        let ok = DaemonResponse::SupervisorReadV1Ok {
            value: serde_json::json!({"next": 3, "messages": []}),
        };
        assert_eq!(read_from(ok).unwrap()["next"], 3);
        let memory = DaemonResponse::Error {
            message: "the hub has no native memory receipt listing yet".into(),
            code: Some("MEMORY_RECEIPTS_UNAVAILABLE".into()),
            details: Some(
                serde_json::json!({"code": "MEMORY_RECEIPTS_UNAVAILABLE", "status": 503}),
            ),
        };
        let error = read_from(memory).unwrap_err();
        assert_eq!(
            error.code,
            IpcErrorCode::Custom("MEMORY_RECEIPTS_UNAVAILABLE".into())
        );
        assert_eq!(error.details.unwrap()["status"], 503);
        let old = DaemonResponse::Error {
            message: "unknown variant".into(),
            code: None,
            details: None,
        };
        assert_eq!(
            read_from(old).unwrap_err().code,
            IpcErrorCode::DaemonUpgradeRequired
        );
        let request: SupervisorReadAction = serde_json::from_value(
            serde_json::json!({"view": "conversation", "projectId": "p", "after": 2}),
        )
        .unwrap();
        assert_eq!(
            request,
            SupervisorReadAction::Conversation {
                project_id: "p".into(),
                after: Some(2)
            }
        );
    }

    // sps b-m2: for about a second after a handover commit the successor answers MHC_NOT_RUNNING
    // until its hub is up. On 44433dd01 the app stopped there and showed the refusal.
    #[test]
    fn a_reattach_rides_out_the_successor_start_only_after_a_hand_over() {
        let handed = ferryx_hub::supervisor::transcript::REPLY_HANDED_OVER;
        let busy = ferryx_daemon_client::daemon::handover::HANDOVER_BUSY;
        assert!(reattaches(Some(handed), false));
        assert!(reattaches(Some("MHC_NOT_RUNNING"), true));
        assert!(reattaches(Some(busy), true));
        // A supervisor that is simply not running, or a first busy refusal, is answered as is.
        assert!(!reattaches(Some("MHC_NOT_RUNNING"), false));
        assert!(!reattaches(Some(busy), false));
        assert!(!reattaches(None, true));
    }

    #[test]
    fn a_converse_reply_carries_the_rows_and_a_refusal_keeps_its_code() {
        let ok = DaemonResponse::SupervisorConverseV1Ok {
            value: serde_json::json!({"replayed": false}),
        };
        assert_eq!(converse_from(ok).unwrap()["replayed"], false);
        let refused = DaemonResponse::Error {
            message: "no mhc supervisor engine is installed in this daemon".into(),
            code: Some("MHC_NOT_RUNNING".into()),
            details: Some(serde_json::json!({"code": "MHC_NOT_RUNNING", "status": 503})),
        };
        let error = converse_from(refused).unwrap_err();
        assert_eq!(error.code, IpcErrorCode::Custom("MHC_NOT_RUNNING".into()));
        assert_eq!(error.details.unwrap()["status"], 503);
        let old = DaemonResponse::Error {
            message: "unknown variant".into(),
            code: None,
            details: None,
        };
        assert_eq!(
            converse_from(old).unwrap_err().code,
            IpcErrorCode::DaemonUpgradeRequired
        );
    }

    #[test]
    fn an_export_is_a_new_plain_named_file_that_never_overwrites() {
        let dir = tempfile::tempdir().expect("tempdir");
        let downloads = dir.path().join("Downloads");
        let first = write_download(
            &downloads,
            "supervisor-transcript-1.txt",
            "Owner prompt\nSupervisor reply\n",
        )
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(&first).unwrap(),
            "Owner prompt\nSupervisor reply\n"
        );
        let second = write_download(&downloads, "supervisor-transcript-1.txt", "later").unwrap();
        assert_ne!(first, second);
        assert_eq!(
            std::fs::read_to_string(&first).unwrap(),
            "Owner prompt\nSupervisor reply\n"
        );
        for bad in ["", "../escape.txt", "a/b.txt", ".hidden", "a b.txt"] {
            let refused = write_download(&downloads, bad, "x").unwrap_err();
            assert_eq!(refused.code, IpcErrorCode::InvalidRequest, "{bad:?}");
        }
    }

    #[test]
    fn a_failed_write_removes_the_partial_file_and_a_retry_can_reuse_the_name() {
        let dir = tempfile::tempdir().expect("tempdir");
        let failing = write_download_with(dir.path(), "t.txt", "text", |file, _| {
            use std::io::Write;
            file.write_all(b"par")?;
            Err(std::io::Error::other("disk full"))
        })
        .unwrap_err();
        assert_eq!(failing.code, IpcErrorCode::IoError);
        assert!(failing.message.contains("disk full"));
        assert!(
            !dir.path().join("t.txt").exists(),
            "no partial file is left"
        );
        let again = write_download(dir.path(), "t.txt", "text").unwrap();
        assert_eq!(again, dir.path().join("t.txt"));
    }

    #[test]
    fn an_isolated_qa_profile_exports_into_its_own_home_never_the_users_downloads() {
        use std::path::PathBuf;
        let profile_home = PathBuf::from("/qa/profile/home");
        let user = Some(PathBuf::from("/Users/real/Downloads"));
        let qa = qa_isolated_home(Some("1"), Some(profile_home.clone()));
        if cfg!(feature = "local-split-qa") {
            assert_eq!(
                export_dir(qa, user.clone(), None),
                Some(profile_home.join("Downloads"))
            );
        } else {
            assert_eq!(qa, None, "a release build never reads the QA marker");
        }
        assert_eq!(qa_isolated_home(None, Some(profile_home.clone())), None);
        assert_eq!(
            qa_isolated_home(Some("0"), Some(profile_home.clone())),
            None
        );
        assert_eq!(
            export_dir(None, user.clone(), Some(profile_home.clone())),
            user
        );
        assert_eq!(
            export_dir(None, None, Some(profile_home.clone())),
            Some(profile_home.join("Downloads"))
        );
        assert_eq!(export_dir(None, None, None), None);
    }

    #[test]
    fn hub_cron_route_validator_allows_only_expected_cron_endpoints() {
        for (method, path) in [
            ("GET", "/api/cron/presets"),
            ("POST", "/api/cron/presets/pr-triage/install"),
            ("GET", "/api/cron/jobs"),
            ("POST", "/api/cron/jobs"),
            ("POST", "/api/cron/jobs/preset:pr-triage/trigger"),
            ("POST", "/api/cron/jobs/job-1/pause"),
            ("POST", "/api/cron/jobs/job-1/resume"),
            ("DELETE", "/api/cron/jobs/preset:pr-triage"),
            ("GET", "/api/cron/runs"),
            ("GET", "/api/cron/runs?limit=25"),
        ] {
            assert!(
                validate_hub_cron_route(method, path).is_ok(),
                "expected {method} {path} to be allowed"
            );
        }

        for (method, path) in [
            ("DELETE", "/api/cron/presets"),
            ("GET", "/api/cron/presets/pr-triage/install"),
            ("POST", "/api/cron/runs"),
            ("GET", "/api/status"),
            ("GET", "/api/cron/jobs/../status"),
            ("POST", "/api/cron/jobs/job-1/delete"),
            ("POST", "/api/cron/presets/../install"),
            ("GET", "/api/cron/runs#frag"),
            ("GET", ""),
        ] {
            let err = validate_hub_cron_route(method, path)
                .expect_err(&format!("expected {method} {path} to be rejected"));
            assert_eq!(err.code, IpcErrorCode::InvalidRequest);
        }

        assert_eq!(
            normalize_hub_base_url("127.0.0.1:9119"),
            "http://127.0.0.1:9119"
        );
        assert_eq!(
            normalize_hub_base_url("http://127.0.0.1:9119/"),
            "http://127.0.0.1:9119"
        );
    }

    #[tokio::test]
    async fn hub_cron_proxy_forwards_presets_and_install_to_local_hub() {
        let pool = ferryx_hub::storage::memory().await.unwrap();
        let memory = ferryx_hub::sync::MemoryStore::from_hub_pool(pool.clone());
        let router = ferryx_hub::http::router(pool, memory, std::env::temp_dir());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });

        let base = format!("http://{addr}");
        let presets = proxy_hub_cron_to(&base, "GET", "/api/cron/presets", None)
            .await
            .unwrap();
        assert_eq!(presets["status"], 200);
        assert!(presets["value"]["presets"].as_array().unwrap().len() >= 10);

        let installed = proxy_hub_cron_to(
            &base,
            "POST",
            "/api/cron/presets/pr-triage/install",
            Some(serde_json::json!({"dedupe": true})),
        )
        .await
        .unwrap();
        assert_eq!(installed["status"], 201);
        assert_eq!(installed["value"]["job"]["id"], "preset:pr-triage");

        let jobs = proxy_hub_cron_to(&base, "GET", "/api/cron/jobs", None)
            .await
            .unwrap();
        assert_eq!(jobs["status"], 200);
        assert_eq!(jobs["value"]["jobs"].as_array().unwrap().len(), 1);

        server.abort();
    }
}

#[cfg(test)]
mod bot_machine_tests {
    use super::*;

    #[test]
    fn a_row_on_another_computer_goes_to_the_bots_machine_and_a_local_pane_stays() {
        let row = |host_id: Option<&str>| DaemonRequest::AgentControl {
            request: AgentControlOp::List,
            host_id: host_id.map(str::to_owned),
            supervisor_fence: None,
            supervisor_account: None,
            supervisor_id: None,
        };
        assert!(belongs_to_bot_machine(&row(Some("third-computer"))));
        assert!(!belongs_to_bot_machine(&row(None)));
    }
}

#[cfg(test)]
mod supervisor_chat_tests {
    use super::*;

    #[test]
    fn an_answer_passes_through_and_a_refusal_keeps_its_hub_code() {
        let value = serde_json::json!({"status": "queued", "requestId": "r-1"});
        assert_eq!(
            chat_from(DaemonResponse::SupervisorChatOk {
                value: value.clone()
            })
            .expect("answer"),
            value
        );

        let failure = ferryx_hub::supervisor::request::RequestFailure {
            holder: Some((Some("mach-a".into()), Some("Desk A".into()))),
            ..ferryx_hub::supervisor::request::RequestFailure::new(
                ferryx_hub::supervisor_chat::ops::SUPERVISOR_STANDBY,
                "Desk A runs the supervisor; this machine is on standby",
            )
        };
        let refused = chat_from(DaemonResponse::Error {
            message: failure.message.clone(),
            code: Some(failure.code.clone()),
            details: Some(failure.to_json()),
        })
        .expect_err("refused");
        let details = refused.details.expect("structured details");
        assert_eq!(details["code"], "SUPERVISOR_STANDBY");
        assert_eq!(details["status"], 409);
        assert_eq!(details["holderMachineId"], "mach-a");
        assert_eq!(details["holderLabel"], "Desk A");
    }

    #[test]
    fn a_daemon_that_predates_supervisor_chat_asks_for_its_restart() {
        let refused = chat_from(DaemonResponse::Error {
            message: "unknown request".into(),
            code: None,
            details: None,
        })
        .expect_err("refused");
        assert_eq!(refused.code, IpcErrorCode::DaemonUpgradeRequired);
    }
}
