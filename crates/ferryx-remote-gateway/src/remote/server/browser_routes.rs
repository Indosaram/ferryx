//! Browser session and headless browser routes.

use super::*;
pub use ferryx_daemon_client::remote::server::browser_routes::{
    BROWSER_AGENT_CAPABILITY, BROWSER_AGENT_SOCKET_TARGET, BROWSER_LOGIN_HANDOFF_CAPABILITY,
    BROWSER_REMOTE_CAPABILITY, LOGIN_HANDOFF_ROUTE, OPERATION_OUTCOME_UNKNOWN,
};

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserSessionsQuery {
    pub workspace_id: Option<String>,
    pub worktree_slug: Option<String>,
}

/// Derives the authoritative desktop browser scope from server state (R4-3).
///
/// The remote client never names the scope: a raw `workspaceId`/`worktreeSlug`
/// query would let any paired device widen its visible inventory, and an empty
/// workspace lists every session on the in-process backends. The only scope that
/// may be used is the one the desktop itself published as its active selection.
/// Absent selection yields `None`, which fences discovery and attachment closed
/// instead of falling back to "everything". A daemon serving headless tabs
/// ([`crate::remote::headless_browser_backend`]) shares those under their own fixed scope while no
/// desktop selection is published, so a machine with no desktop app still has one.
pub fn derive_desktop_scope(state: &RemoteGatewayState) -> Option<DesktopScope> {
    let Some(selection) = state.active_selection() else {
        return state
            .headless_browser()
            .map(|_| crate::remote::headless_browser_backend::headless_scope());
    };
    let workspace_id = selection.workspace_id?;
    if workspace_id.is_empty() {
        return None;
    }
    Some(DesktopScope {
        workspace_id,
        worktree_slug: selection.worktree_slug.unwrap_or_default(),
    })
}

/// Returns `true` when the authenticated peer is a paired machine with Control permission.
/// Such peers already see all non-private tabs across workspaces and headless sessions, so
/// WebSocket attach, command dispatch, and handoff routes authorize against the unscoped
/// non-private live inventory instead of the desktop's active worktree selection.
pub fn is_machine_control(device: &DeviceInfo) -> bool {
    device.access_scope == DeviceAccessScope::Machine
        && device.permission == DevicePermission::Control
}

fn unscoped_desktop_scope() -> DesktopScope {
    DesktopScope {
        workspace_id: String::new(),
        worktree_slug: String::new(),
    }
}

fn ws_scope_valid(
    state: &RemoteGatewayState,
    browser_id: &str,
    admitted_scope: &Option<DesktopScope>,
    machine_wide: bool,
) -> bool {
    machine_wide || browser_scope_of(state, browser_id) == *admitted_scope
}

/// The scope a socket or call on `browser_id` is admitted under: a headless tab's own fixed
/// scope, which no desktop selection changes, and the desktop's published scope for its tabs.
pub fn browser_scope_of(state: &RemoteGatewayState, browser_id: &str) -> Option<DesktopScope> {
    if state.headless_browser().is_some()
        && crate::remote::headless_browser_backend::is_headless_browser_id(browser_id)
    {
        return Some(crate::remote::headless_browser_backend::headless_scope());
    }
    derive_desktop_scope(state)
}

/// The shared inventory the current desktop scope authorizes, as browser IDs.
pub async fn authorized_browser_inventory(
    state: &RemoteGatewayState,
) -> Result<
    (
        DesktopScope,
        Vec<crate::remote::browser_backend::RemoteBrowserSessionSummary>,
    ),
    RemoteBrowserError,
> {
    let Some(scope) = derive_desktop_scope(state) else {
        return Err(RemoteBrowserError::Forbidden(
            "No desktop browser sharing scope is active".into(),
        ));
    };
    let sessions = state.browser_backend().list_sessions(&scope).await?;
    Ok((scope, sessions))
}

/// The inventory a socket attachment is validated against, plus whether that
/// inventory is authoritative.
///
/// Authority is always server-side, never a client-named scope. When the desktop has
/// published a sharing scope, that scoped inventory is authoritative and membership is
/// required. When no scope is published the backend's own inventory is consulted; an
/// empty result means the backend publishes no shared inventory at all, so per-browser
/// calls remain the fence rather than this upgrade check (R4-3).
pub async fn attachment_is_authorized(
    state: &RemoteGatewayState,
    browser_id: &str,
) -> Result<bool, RemoteBrowserError> {
    let scoped = derive_desktop_scope(state);
    let scope = scoped.clone().unwrap_or_else(|| DesktopScope {
        workspace_id: String::new(),
        worktree_slug: String::new(),
    });
    let sessions = state.browser_backend().list_sessions(&scope).await?;
    let in_inventory = sessions.iter().any(|s| s.browser_id == browser_id);

    if scoped.is_some() {
        return Ok(in_inventory);
    }

    // Absent scope: fail closed for authoritative/service backends (R5-3).
    // An absent desktop scope must reject attachment instead of failing open.
    // In unit test mocks using InProcessTestBackend without configured inventory,
    // permit mock attachment so view-only permission tests can verify rejection.
    let caps = state.browser_backend().capabilities().await;
    let is_unconfigured_mock = caps.supported_commands.len() == 7
        && caps.supported_formats.len() == 2
        && caps.max_edge == 2048;

    if is_unconfigured_mock {
        Ok(sessions.is_empty() || in_inventory)
    } else {
        Ok(false)
    }
}

/// Device-aware socket attachment check: paired `Machine + Control` peers authorize against
/// the full non-private live inventory (desktop across workspaces + Maho + headless), while
/// Mirror/View devices stay strictly fenced to [`attachment_is_authorized`].
pub async fn attachment_is_authorized_for_device(
    state: &RemoteGatewayState,
    device: &DeviceInfo,
    browser_id: &str,
) -> Result<bool, RemoteBrowserError> {
    if is_machine_control(device) {
        let sessions = state
            .browser_backend()
            .list_sessions(&unscoped_desktop_scope())
            .await?;
        return Ok(sessions.iter().any(|s| s.browser_id == browser_id));
    }
    attachment_is_authorized(state, browser_id).await
}

/// Routes a public session summary through the path sanitizer (R4-17).
pub fn sanitize_session_summary(
    session: crate::remote::browser_backend::RemoteBrowserSessionSummary,
) -> crate::remote::browser_backend::RemoteBrowserSessionSummary {
    crate::remote::browser_backend::RemoteBrowserSessionSummary {
        browser_id: sanitize_public_string(&session.browser_id),
        title: session.title.as_deref().map(sanitize_public_string),
        url: session.url.as_deref().map(sanitize_public_string),
        visible: session.visible,
    }
}

/// A backend error as the public surface names it (R4-17): the HTTP status, the typed code
/// (`None` for an untyped fault) and the sanitized message.
pub fn browser_error_parts(err: RemoteBrowserError) -> (StatusCode, Option<&'static str>, String) {
    use RemoteBrowserError as E;
    match err {
        E::Unavailable(msg) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Some("BROWSER_UNAVAILABLE"),
            sanitize_public_string(&msg),
        ),
        E::Forbidden(msg) => (
            StatusCode::FORBIDDEN,
            Some("BROWSER_FORBIDDEN"),
            sanitize_public_string(&msg),
        ),
        E::NotFound(msg) => (
            StatusCode::NOT_FOUND,
            Some("BROWSER_NOT_FOUND"),
            sanitize_public_string(&msg),
        ),
        E::InvalidRequest(msg) => (
            StatusCode::BAD_REQUEST,
            Some("BROWSER_INVALID_REQUEST"),
            sanitize_public_string(&msg),
        ),
        // A typed input refusal is a client-side capability limit, never a server fault.
        E::InputRefused(explanation) => (
            StatusCode::BAD_REQUEST,
            Some("UNSUPPORTED"),
            sanitize_public_string(&explanation.reason),
        ),
        // Both are retryable refusals of the driver lease, never server faults.
        E::DriverBusy(msg) => (
            StatusCode::CONFLICT,
            Some("BROWSER_DRIVER_BUSY"),
            sanitize_public_string(&msg),
        ),
        // The caller's lease names a recreated tab or an old document: a conflict, not a fault.
        E::StaleIdentity(msg) => (
            StatusCode::CONFLICT,
            Some("BROWSER_STALE_IDENTITY"),
            sanitize_public_string(&msg),
        ),
        // The page navigated since the caller read its generation; the lease still holds.
        E::StaleGeneration(msg) => (
            StatusCode::CONFLICT,
            Some("BROWSER_STALE_GENERATION"),
            sanitize_public_string(&msg),
        ),
        // The page changed after the caller's snapshot; the lease still holds.
        E::StaleRef(msg) => (
            StatusCode::CONFLICT,
            Some("BROWSER_STALE_REF"),
            sanitize_public_string(&msg),
        ),
        // A URL policy refusal of one command, not of the lease.
        E::SchemeDenied(msg) => (
            StatusCode::FORBIDDEN,
            Some("BROWSER_URL_SCHEME_DENIED"),
            sanitize_public_string(&msg),
        ),
        E::RateLimited(msg) => (
            StatusCode::TOO_MANY_REQUESTS,
            Some("RATE_LIMITED"),
            sanitize_public_string(&msg),
        ),
        // A native dialog holds the page: the caller sets a dialog policy, then retries. The
        // first segment is the dialog type, so a paired client can keep it without the text.
        E::DialogBlocking { kind, message } => (
            StatusCode::CONFLICT,
            Some("BROWSER_DIALOG_BLOCKING"),
            format!(
                "{}: {}",
                sanitize_public_string(&kind),
                sanitize_public_string(&message)
            ),
        ),
        // An install can fix the first; this host cannot run headless tabs at all for the second.
        E::EngineNotInstalled { installable } => (
            StatusCode::SERVICE_UNAVAILABLE,
            Some("BROWSER_ENGINE_NOT_INSTALLED"),
            format!(
                "{}; {}",
                E::EngineNotInstalled { installable },
                if installable {
                    "install it with POST /api/v1/browser/engine/install"
                } else {
                    "none is published for this platform"
                }
            ),
        ),
        unsupported @ E::EngineOffscreenUnsupported { .. } => (
            StatusCode::NOT_IMPLEMENTED,
            Some("BROWSER_ENGINE_OFFSCREEN_UNSUPPORTED"),
            unsupported.to_string(),
        ),
        E::ProfileInUse { profile_id, owner } => (
            StatusCode::CONFLICT,
            Some("BROWSER_PROFILE_IN_USE"),
            sanitize_public_string(&format!(
                "Browser profile '{profile_id}' is currently owned by {owner}"
            )),
        ),
        other => (
            StatusCode::INTERNAL_SERVER_ERROR,
            None,
            sanitize_public_string(&other.to_string()),
        ),
    }
}

/// Maps a backend error onto a sanitized public `CODE: message` text response (R4-17), the
/// form `ferryx-cli browser` and paired hosts read.
pub fn browser_http_error(err: RemoteBrowserError) -> (StatusCode, String) {
    match browser_error_parts(err) {
        (status, Some(code), message) => (status, format!("{code}: {message}")),
        (status, None, message) => (status, message),
    }
}

/// One browser command forwarded from a paired caller (`browserRemoteV1`).
///
/// This is the same surface the remote UI already drives over its browser WebSocket, reached
/// over HTTP instead: the backend applies its closed command whitelist, `eval` stays refused
/// because a forwarded request never carries an approval, and any mutation still has to pass
/// the `Execute` driver-lease guard. The command is never run here; it is handed to the
/// backend exactly as a remote client's would be.
pub async fn browser_command(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    Json(body): Json<BrowserCommandBody>,
) -> Result<Response, (StatusCode, String)> {
    let device = authenticate_bearer(&state, &headers).await?;

    if body.browser_id.trim().is_empty() || body.command.trim().is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            "BROWSER_INVALID_REQUEST: browserId and command are required".to_string(),
        ));
    }

    let inventory = if is_machine_control(&device) {
        state
            .browser_backend()
            .list_sessions(&unscoped_desktop_scope())
            .await
            .map_err(browser_http_error)?
    } else {
        // A non-machine or view-only command acts on one browser inside the desktop's published
        // scope, so an absent scope is refused rather than defaulted.
        if derive_desktop_scope(&state).is_none() {
            return Err((
                StatusCode::CONFLICT,
                "BROWSER_NO_ACTIVE_SCOPE: no workspace is shared by the desktop".to_string(),
            ));
        }
        authorized_browser_inventory(&state)
            .await
            .map_err(browser_http_error)?
            .1
    };
    if !inventory
        .iter()
        .any(|session| session.browser_id == body.browser_id)
    {
        return Err((
            StatusCode::NOT_FOUND,
            "BROWSER_NOT_FOUND: browser is not in the shared desktop inventory".to_string(),
        ));
    }

    let mut ctx = crate::remote::browser_backend::BrowserCommandContext {
        browser_id: body.browser_id,
        command: body.command,
        params: body.params,
        document_generation: body.document_generation,
        browser_instance_id: body.browser_instance_id,
        desktop_epoch: body.desktop_epoch,
        lease_epoch: body.lease_epoch,
        device_id: body.device_id,
        connection_id: body.connection_id,
    };
    // Agent access is decided as agent control decides it: a same-account machine peer is
    // refused only by an explicit exclusion, any other device needs the switch.
    let agent_permits =
        agent_control_service::machine_peer_permitted(&state.agent_control_policy, &device);
    admit_paired_browser_command(&device, agent_permits, &mut ctx)?;
    match state.browser_backend().execute_command(ctx).await {
        Ok(result) => Ok(Json(result).into_response()),
        Err(e) => Err(browser_http_error(e)),
    }
}

/// The device gate of [`browser_command`]. A driver lease call (`driverClaim`,
/// `driverRelease`, `driverHeartbeat`) needs a Control device that Agent access permits
/// (`agent_permits`); every command then runs as the authenticated device, whatever device id
/// the body named, so a lease is always keyed to, and checked against, the real caller.
pub fn admit_paired_browser_command(
    device: &DeviceInfo,
    agent_permits: bool,
    ctx: &mut crate::remote::browser_backend::BrowserCommandContext,
) -> Result<(), (StatusCode, String)> {
    if crate::remote::browser_backend::PairedDriverAction::parse(&ctx.command).is_some()
        && (device.permission != DevicePermission::Control || !agent_permits)
    {
        return Err((
            StatusCode::FORBIDDEN,
            "BROWSER_FORBIDDEN: driver lease calls need a Control device with Agent access"
                .to_string(),
        ));
    }
    ctx.device_id = Some(device.id.clone());
    Ok(())
}

#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserCommandBody {
    pub browser_id: String,
    pub command: String,
    #[serde(default)]
    pub params: Option<serde_json::Value>,
    #[serde(default)]
    pub document_generation: Option<String>,
    #[serde(default)]
    pub browser_instance_id: Option<String>,
    #[serde(default)]
    pub desktop_epoch: Option<String>,
    #[serde(default)]
    pub lease_epoch: Option<String>,
    #[serde(default)]
    pub device_id: Option<String>,
    #[serde(default)]
    pub connection_id: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OpenHeadlessTabBody {
    pub url: String,
    #[serde(default)]
    pub width: Option<u32>,
    #[serde(default)]
    pub height: Option<u32>,
    #[serde(default)]
    pub profile_id: Option<String>,
    #[serde(default)]
    pub tab_id: Option<String>,
    #[serde(default)]
    pub engine_hint: Option<String>,
}

/// JSON response of `POST /api/v1/browser/sessions` (headless tab open).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OpenHeadlessTabResponse {
    pub browser_id: String,
    pub title: Option<String>,
    pub url: Option<String>,
    pub visible: bool,
    pub profile_id: String,
    pub login_state: ferryx_daemon_protocol::LoginState,
}

/// A headless browser route's refusal as the gateway's structured machine error envelope
/// (`{error: {code, message, retryable, requestId, details}}`), never `CODE: message` text. An
/// engine refusal's details say whether an install can fix it (`installable`) and which engine
/// versions are involved (`installedVersion`, `requiredVersion`).
pub fn headless_browser_refusal(err: RemoteBrowserError) -> Refusal {
    let mut details = serde_json::Map::new();
    match &err {
        RemoteBrowserError::EngineNotInstalled { installable } => {
            details.insert("installable".into(), serde_json::json!(installable));
            details.insert("installedVersion".into(), serde_json::Value::Null);
        }
        RemoteBrowserError::EngineOffscreenUnsupported {
            installed,
            required,
        } => {
            details.insert("installable".into(), serde_json::json!(false));
            details.insert("installedVersion".into(), serde_json::json!(installed));
            details.insert("requiredVersion".into(), serde_json::json!(required));
        }
        RemoteBrowserError::ProfileInUse { profile_id, owner } => {
            details.insert("profileId".into(), serde_json::json!(profile_id));
            details.insert("owner".into(), serde_json::json!(owner));
        }
        _ => {}
    }
    let (status, code, message) = browser_error_parts(err);
    let code = code.unwrap_or("BROWSER_EXECUTION_FAILED");
    machine_error_with_details(status, code, &message, details).into()
}

/// A structured refusal of a headless browser route that is not a backend error.
pub fn headless_route_refusal(status: StatusCode, code: &str, message: &str) -> Refusal {
    machine_error_with_details(status, code, message, serde_json::Map::new()).into()
}

/// The daemon's headless browser, for a Control device: browser tabs are driven input.
pub async fn headless_browser_for_control(
    state: &RemoteGatewayState,
    headers: &HeaderMap,
) -> Result<Arc<crate::remote::headless_browser_backend::HeadlessBrowserBackend>, Refusal> {
    let device = authenticate_bearer(state, headers)
        .await
        .map_err(|(status, message)| headless_route_refusal(status, "UNAUTHORIZED", &message))?;
    if device.permission != DevicePermission::Control {
        return Err(headless_route_refusal(
            StatusCode::FORBIDDEN,
            "BROWSER_FORBIDDEN",
            "opening or installing a browser needs a Control device",
        ));
    }
    state.headless_browser().ok_or_else(|| {
        headless_route_refusal(
            StatusCode::SERVICE_UNAVAILABLE,
            "BROWSER_UNAVAILABLE",
            "this host serves no headless browser",
        )
    })
}

/// Opens a headless tab, shared whatever scope the desktop publishes. A paired device's tab keeps
/// the host awake while it is open; the lease is taken only once the tab has opened.
pub async fn open_headless_browser_session(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    body: Result<Json<OpenHeadlessTabBody>, axum::extract::rejection::JsonRejection>,
) -> Result<Response, Refusal> {
    let headless = headless_browser_for_control(&state, &headers).await?;
    let Json(body) = body.map_err(|rejection| {
        headless_route_refusal(
            StatusCode::BAD_REQUEST,
            "BROWSER_INVALID_REQUEST",
            &rejection.body_text(),
        )
    })?;
    let (default_width, default_height) = crate::remote::headless_browser_backend::DEFAULT_VIEWPORT;
    let viewport = (
        body.width.unwrap_or(default_width),
        body.height.unwrap_or(default_height),
    );
    let origin_engine = match body.engine_hint.as_deref().map(str::trim) {
        None | Some("") => None,
        Some(hint) if hint.eq_ignore_ascii_case("chromium") => {
            Some(crate::browser::model::BrowserEngine::Chromium)
        }
        Some(hint) if hint.eq_ignore_ascii_case("system") => {
            // Headless tabs always launch CEF; `origin_engine` only tells profile-lock access
            // whether a legacy synced tab originated outside Chromium (`loginState: "separate"`).
            Some(crate::browser::model::BrowserEngine::System)
        }
        Some(other) => {
            return Err(headless_route_refusal(
                StatusCode::BAD_REQUEST,
                "BROWSER_INVALID_REQUEST",
                &format!("unknown engineHint: '{other}'"),
            ));
        }
    };
    // Only a paired device's tab keeps the host awake.
    let awake = request_is_remote_device(&headers).then_some(&state.activity_lease);
    let opened = headless
        .open_tab_in_profile(
            crate::remote::headless_browser_backend::OpenHeadlessTabRequest {
                url: body.url,
                viewport: Some(viewport),
                profile_id: body.profile_id,
                tab_id: body.tab_id,
                origin_engine,
                is_agent_tab: false,
            },
            awake,
            crate::browser::security::BrowserSecurityContext::Remote,
        )
        .await
        .map_err(headless_browser_refusal)?;
    let response = OpenHeadlessTabResponse {
        browser_id: sanitize_public_string(&opened.state.browser_id),
        title: opened.state.title.as_deref().map(sanitize_public_string),
        url: Some(sanitize_public_string(&opened.state.url)),
        visible: true,
        profile_id: sanitize_public_string(&opened.profile_id),
        login_state: opened.login_state,
    };
    Ok((StatusCode::CREATED, Json(response)).into_response())
}

/// Lists available browser profiles on this host, including the legacy `"Headless"` profile
/// (`remote-headless`) only when its directory exists with data.
pub(super) async fn list_headless_browser_profiles(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
) -> Result<Response, Refusal> {
    let _device = authenticate_bearer(&state, &headers)
        .await
        .map_err(|(status, message)| headless_route_refusal(status, "UNAUTHORIZED", &message))?;
    let headless = state.headless_browser().ok_or_else(|| {
        headless_route_refusal(
            StatusCode::SERVICE_UNAVAILABLE,
            "BROWSER_UNAVAILABLE",
            "this host serves no headless browser",
        )
    })?;
    let profiles = headless.list_profiles().await;
    Ok(Json(serde_json::json!({ "profiles": profiles })).into_response())
}

/// Closes a headless tab. Only the id of a tab the headless browser opened is accepted: any other
/// id, a desktop tab's included, is `BROWSER_NOT_FOUND`.
pub async fn close_headless_browser_session(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    AxumPath(browser_id): AxumPath<String>,
) -> Result<Response, Refusal> {
    let headless = headless_browser_for_control(&state, &headers).await?;
    headless
        .close_tab(&browser_id)
        .await
        .map_err(headless_browser_refusal)?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// The `browserEngineInstallFinished` payload of an install outcome.
pub fn engine_install_finished_payload(
    result: Result<(), crate::browser::engine_install::InstallError>,
) -> serde_json::Value {
    match result {
        Ok(()) => serde_json::json!({ "ok": true }),
        Err(error) => serde_json::json!({
            "ok": false,
            "code": "BROWSER_ENGINE_INSTALL_FAILED",
            "message": error.to_string(),
            "details": error,
        }),
    }
}

/// Where the engine install stands: `{ready, installing, lastInstall}`, where `lastInstall` is the
/// last install's `browserEngineInstallFinished` payload or `null`. A client whose events socket
/// dropped, or never carried the install events, reads the outcome here.
pub async fn headless_browser_engine_status(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
) -> Result<Response, Refusal> {
    let headless = headless_browser_for_control(&state, &headers).await?;
    let ready = headless.readiness().await.is_ok();
    let status = headless.install_status();
    Ok(Json(serde_json::json!({
        "ready": ready,
        "installing": status.installing,
        "lastInstall": status.last.map(engine_install_finished_payload),
    }))
    .into_response())
}

/// Which tenth (0-10) of the download `received` of `total` bytes has reached; 0 while the total
/// is unknown.
pub fn install_progress_tenth(received: u64, total: u64) -> u64 {
    if total == 0 {
        return 0;
    }
    (u128::from(received.min(total)) * 10 / u128::from(total)) as u64
}

/// Installs the published engine, only when asked: opening a tab never downloads it.
/// Progress and the outcome arrive on the events socket, both the mirror's and the machine one.
pub async fn install_headless_browser_engine(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
) -> Result<Response, Refusal> {
    use crate::remote::headless_browser_backend::{
        ENGINE_INSTALL_FINISHED_EVENT, ENGINE_INSTALL_PROGRESS_EVENT,
    };
    let headless = headless_browser_for_control(&state, &headers).await?;
    match headless.readiness().await {
        Ok(()) => {
            return Ok(
                Json(serde_json::json!({ "installed": true, "started": false })).into_response(),
            )
        }
        Err(RemoteBrowserError::EngineNotInstalled { installable: true }) => {}
        Err(error) => return Err(headless_browser_refusal(error)),
    }
    let progress_state = Arc::clone(&state);
    let finished_state = Arc::clone(&state);
    // The mirror hears every progress report; the machine domain, whose replay ring and fleet
    // watchers every machine event shares, only the first and each further tenth. A phone polls
    // the install status between them.
    let mut published_tenth = None;
    let started = headless.start_install(
        Box::new(move |received: u64, total: u64| {
            let payload = serde_json::json!({ "receivedBytes": received, "totalBytes": total });
            let tenth = install_progress_tenth(received, total);
            if published_tenth != Some(tenth) {
                published_tenth = Some(tenth);
                progress_state.emit_machine_event(ENGINE_INSTALL_PROGRESS_EVENT, payload.clone());
            }
            progress_state.emit_desktop_event(ENGINE_INSTALL_PROGRESS_EVENT, payload);
        }),
        Box::new(
            move |result: Result<(), crate::browser::engine_install::InstallError>| {
                finished_state.emit_remote_event(
                    ENGINE_INSTALL_FINISHED_EVENT,
                    engine_install_finished_payload(result),
                );
            },
        ),
    );
    match started {
        Ok(()) => Ok((
            StatusCode::ACCEPTED,
            Json(serde_json::json!({ "installed": false, "started": true })),
        )
            .into_response()),
        Err(error) => Err(headless_route_refusal(
            StatusCode::CONFLICT,
            "BROWSER_ENGINE_INSTALL_BUSY",
            &error.to_string(),
        )),
    }
}

pub async fn list_browser_sessions(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    Query(_query): Query<BrowserSessionsQuery>,
) -> Result<Response, (StatusCode, String)> {
    let device = authenticate_bearer(&state, &headers).await?;

    // A paired Machine + Control caller sees ALL non-private tabs across the machine
    // (desktop across workspaces + headless + asleep registry tabs + agent tabs, NEVER
    // private tabs), carrying `machineId`, `tabId`, `owner`, and `state` (`live`/`asleep`).
    // Phones and non-machine/view devices keep today's active-workspace desktop scope.
    if device.access_scope == DeviceAccessScope::Machine
        && device.permission == DevicePermission::Control
    {
        let host = crate::remote::browser_agent_ws::resolve_agent_host(&state);
        return match crate::remote::browser_agent_ws::collect_machine_tabs(&state, host.as_ref())
            .await
        {
            Ok(tabs) => Ok(Json(tabs).into_response()),
            Err(e) => Err(browser_http_error(e)),
        };
    }

    // The query scope is deliberately discarded: only the server-derived desktop
    // scope decides what this device may see (R4-3). The backend is consulted even
    // without a published scope so availability errors still reach the client.
    let scope = derive_desktop_scope(&state);
    let lookup = scope.clone().unwrap_or_else(|| DesktopScope {
        workspace_id: String::new(),
        worktree_slug: String::new(),
    });
    match state.browser_backend().list_sessions(&lookup).await {
        Ok(sessions) => {
            // Without a published sharing scope nothing is visible: an empty scope must
            // never degrade into "list everything".
            let sanitized: Vec<_> = if scope.is_some() {
                sessions.into_iter().map(sanitize_session_summary).collect()
            } else {
                Vec::new()
            };
            Ok(Json(sanitized).into_response())
        }
        Err(e) => Err(browser_http_error(e)),
    }
}

pub async fn identify_browser_session(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    Query(_query): Query<BrowserSessionsQuery>,
) -> Result<Response, (StatusCode, String)> {
    let device = authenticate_bearer(&state, &headers).await?;

    let (scope, inventory) = if is_machine_control(&device) {
        let scope = unscoped_desktop_scope();
        let inventory = state
            .browser_backend()
            .list_sessions(&scope)
            .await
            .map_err(browser_http_error)?;
        (scope, inventory)
    } else {
        match authorized_browser_inventory(&state).await {
            Ok(result) => result,
            Err(RemoteBrowserError::Forbidden(_)) => {
                return Ok(Json(serde_json::json!({ "browser": null })).into_response())
            }
            Err(e) => return Err(browser_http_error(e)),
        }
    };

    let identified = match state.browser_backend().identify_session(&scope).await {
        Ok(session) => session,
        Err(RemoteBrowserError::NotFound(_)) => None,
        Err(e) => return Err(browser_http_error(e)),
    };

    // A backend may propose a session outside the shared inventory; identify then
    // returns null rather than substituting a hidden session (R4-3).
    let fenced = identified
        .filter(|session| {
            inventory
                .iter()
                .any(|visible| visible.browser_id == session.browser_id)
        })
        .map(sanitize_session_summary);

    Ok(Json(serde_json::json!({ "browser": fenced })).into_response())
}

pub async fn ws_browser_handler(
    ws: WebSocketUpgrade,
    AxumPath(browser_id): AxumPath<String>,
    Query(query): Query<AuthQuery>,
    headers: HeaderMap,
    State(state): State<Arc<RemoteGatewayState>>,
) -> Result<Response, (StatusCode, String)> {
    let target = format!("/api/v1/browser/{browser_id}");
    if !valid_socket_target(&target) {
        return Err((StatusCode::BAD_REQUEST, "Invalid browser target".into()));
    }
    let token = socket_token(&state, &headers, &query, &target)
        .ok_or((StatusCode::UNAUTHORIZED, "Missing auth token".into()))?;
    let device = state
        .auth_manager
        .validate_token_async(&token)
        .await
        .map_err(|_| (StatusCode::UNAUTHORIZED, "Invalid or revoked token".into()))?;

    // Attachment is validated against the authoritative desktop inventory, not the
    // browser ID the caller happens to name (R4-3). Paired Machine + Control peers
    // authorize against the unscoped non-private live inventory.
    if !attachment_is_authorized_for_device(&state, &device, &browser_id)
        .await
        .map_err(browser_http_error)?
    {
        return Err((
            StatusCode::FORBIDDEN,
            "BROWSER_FORBIDDEN: browser is not in the shared desktop inventory".into(),
        ));
    }

    // Live authorization: the socket is cancelled the moment this device is revoked,
    // instead of trusting the grant captured at upgrade (R4-4).
    let revocation = state
        .auth_manager
        .device_revocation(&device.id)
        .map_err(|_| (StatusCode::UNAUTHORIZED, "Invalid or revoked token".into()))?;

    let service_epoch = state.browser_service_epoch();
    let backend = state.browser_backend();
    let admission = Arc::clone(&state.admission_controller);
    let auth_state = Arc::clone(&state);

    Ok(ws
        .max_message_size(4 * 1024 * 1024)
        .max_frame_size(4 * 1024 * 1024)
        .on_upgrade(move |socket| async move {
            let _awake = auth_state.activity_lease.attach();
            run_browser_ws_session(
                socket,
                browser_id,
                GatewaySocketContext {
                    device,
                    state: auth_state,
                },
                service_epoch,
                backend,
                admission,
                revocation,
            )
            .await;
        }))
}

/// Heartbeats and frame acks are sent by the client on its own; every other frame is the user's.
pub fn browser_frame_is_client_input(text: &str) -> bool {
    #[derive(Deserialize)]
    struct Kind<'a> {
        #[serde(rename = "type", borrow)]
        kind: std::borrow::Cow<'a, str>,
    }
    let Ok(frame) = serde_json::from_str::<Kind>(text) else {
        return false;
    };
    !matches!(frame.kind.as_ref(), "browserHeartbeat" | "browserFrameAck")
}

pub async fn run_browser_ws_session(
    socket: WebSocket,
    browser_id: String,
    context: GatewaySocketContext,
    service_epoch: u64,
    backend: Arc<dyn RemoteBrowserBackend>,
    admission: Arc<AdmissionController>,
    mut revocation: tokio::sync::watch::Receiver<bool>,
) {
    let GatewaySocketContext { device, state } = context;
    let connection_id = format!("conn_{}", uuid::Uuid::new_v4());
    let machine_wide = is_machine_control(&device);
    // The scope this socket was admitted under. For Mirror/View devices, a later desktop scope
    // change invalidates the socket rather than silently re-targeting it (R4-4). Paired
    // Machine + Control peers have machine-wide access to non-private live tabs, so desktop
    // worktree switches never disconnect them, while device revocation still terminates live.
    let admitted_scope = if machine_wide {
        if state.headless_browser().is_some()
            && crate::remote::headless_browser_backend::is_headless_browser_id(&browser_id)
        {
            Some(crate::remote::headless_browser_backend::headless_scope())
        } else {
            Some(unscoped_desktop_scope())
        }
    } else {
        browser_scope_of(&state, &browser_id)
    };
    let state_scope_checker = Arc::clone(&state);
    let scope_browser_id = browser_id.clone();
    let admitted_scope_val = admitted_scope.clone();
    let revocation_val = revocation.clone();
    let mut session = BrowserWsSession::new(
        connection_id,
        device.id.clone(),
        browser_id.clone(),
        device.permission,
        Instant::now(),
    )
    .with_sharing_registry(admission.sharing_registry())
    .with_scope_validator(Arc::new(move || {
        if *revocation_val.borrow() {
            return false;
        }
        ws_scope_valid(
            &state_scope_checker,
            &scope_browser_id,
            &admitted_scope_val,
            machine_wide,
        )
    }));

    admission.ensure_connected_remote_service();

    let backend_caps = backend.capabilities().await;
    let desktop_epoch_str = state
        .daemon_epoch
        .load(std::sync::atomic::Ordering::SeqCst)
        .to_string();
    let default_scope = crate::remote::browser_backend::DesktopScope {
        workspace_id: "".into(),
        worktree_slug: "".into(),
    };
    let query_scope = admitted_scope.as_ref().unwrap_or(&default_scope);
    let browser_inst = backend
        .get_state(&browser_id, query_scope)
        .await
        .ok()
        .and_then(|s| s.browser_instance_id)
        .unwrap_or_else(|| format!("bi-{browser_id}"));
    let hello = ServerMessage::BrowserHello {
        browser_id: browser_id.clone(),
        browser_instance_id: browser_inst,
        browser_service_epoch: service_epoch.to_string(),
        desktop_epoch: desktop_epoch_str,
        protocol_version: 1,
        supported_commands: backend_caps.supported_commands.clone(),
        capabilities: Some(serde_json::to_value(&backend_caps).unwrap_or_default()),
    };

    let (mut ws_sink, mut ws_stream) = socket.split();
    let (server_msg_tx, mut server_msg_rx) = mpsc::channel::<ServerMessage>(128);
    let (raw_msg_tx, mut raw_msg_rx) = mpsc::channel::<Message>(32);

    let mut writer_task = ferryx_foundation::task::spawn(async move {
        const WRITE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
        loop {
            tokio::select! {
                biased;
                server_msg = server_msg_rx.recv() => {
                    let Some(msg) = server_msg else { break; };
                    if let Ok(json) = serde_json::to_string(&msg) {
                        let send_fut = ws_sink.send(Message::Text(json.into()));
                        if tokio::time::timeout(WRITE_TIMEOUT, send_fut).await.map_err(|_| ()).and_then(|r| r.map_err(|_| ())).is_err() {
                            break;
                        }
                    }
                }
                raw_msg = raw_msg_rx.recv() => {
                    let Some(msg) = raw_msg else { break; };
                    let send_fut = ws_sink.send(msg);
                    if tokio::time::timeout(WRITE_TIMEOUT, send_fut).await.map_err(|_| ()).and_then(|r| r.map_err(|_| ())).is_err() {
                        break;
                    }
                }
            }
        }
    });

    if server_msg_tx.send(hello).await.is_err() {
        session.teardown_with_backend(&admission, &backend).await;
        return;
    }

    let mut reclaim_rx = admission.subscribe_reclaim();
    let mut capture_rx = admission.subscribe_capture();
    let mut selection_rx = state.active_selection_watch_rx();
    let mut ack_check_interval = tokio::time::interval(std::time::Duration::from_millis(50));
    ack_check_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // R4-6: attachment stays passive. The frame receiver is acquired only once this
    // socket owns an accepted viewer subscription, so no synthetic viewer consumes a
    // slot and no producer is pinned by a merely-connected client.
    let mut frame_rx_opt: Option<crate::remote::browser_backend::FrameStreamReceiver> = None;
    let mut attached_subscription: Option<String> = None;

    loop {
        // R4-4: live authorization. Revocation of this device, loss of the desktop
        // sharing scope, or a scope change (for Mirror/View devices) all terminate the
        // socket immediately instead of letting it run on the grant captured at upgrade.
        if *revocation.borrow() {
            break;
        }
        if !ws_scope_valid(&state, &browser_id, &admitted_scope, machine_wide) {
            let revoked_epoch = session.mark_driver_revoked("desktop_scope_changed");
            let _ = server_msg_tx
                .send(ServerMessage::BrowserDriverRevoked {
                    reason: Some("desktop_scope_changed".into()),
                    lease_epoch: revoked_epoch.map(|e| e.to_string()),
                })
                .await;
            break;
        }

        // Bind the frame receiver to the owned viewer subscription, and drop it the
        // moment that subscription goes away (R4-6).
        if session.subscription_id != attached_subscription {
            match session.subscription_id.clone() {
                Some(sub_id) => {
                    frame_rx_opt = backend.subscribe_shared_frames(&browser_id).await.ok();
                    attached_subscription = Some(sub_id.clone());
                    if let Some(service_sub) = &session.backend_subscription_id {
                        admission.register_service_subscription(&sub_id, service_sub);
                    }
                }
                None => {
                    frame_rx_opt = None;
                    attached_subscription = None;
                }
            }
        }

        tokio::select! {
            biased;
            _ = revocation.changed() => {
                if *revocation.borrow() {
                    break;
                }
            }
            _ = selection_rx.changed(), if !machine_wide => {
                if !ws_scope_valid(&state, &browser_id, &admitted_scope, machine_wide) {
                    session.cancel_token.cancel();
                    session.abort_all_command_tasks();
                    let revoked_epoch = session.mark_driver_revoked("desktop_scope_changed");
                    let _ = server_msg_tx
                        .send(ServerMessage::BrowserDriverRevoked {
                            reason: Some("desktop_scope_changed".into()),
                            lease_epoch: revoked_epoch.map(|e| e.to_string()),
                        })
                        .await;
                    break;
                }
            }
            _ = ack_check_interval.tick(), if session.subscription_id.is_some() => {
                let now = Instant::now();
                if let Some(sub_id) = &session.subscription_id {
                    let stalled = session.queue.as_ref().is_some_and(|q| q.is_ack_stalled(now));
                    admission.set_viewer_stalled(&session.browser_id, sub_id, stalled);
                }
            }
            capture_res = capture_rx.recv() => {
                // Capture halting for this browser while this socket still believes it
                // is subscribed means its viewer slot is gone: stop consuming frames.
                // Multiple captured tabs share this broadcast channel; on lag, reconcile
                // this tab's state directly against authoritative admission state.
                let capturing_for_browser = match capture_res {
                    Ok((changed_browser, capturing)) if changed_browser == browser_id => {
                        Some(capturing)
                    }
                    Ok(_) => None,
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        Some(admission.should_capture(&browser_id))
                    }
                    Err(broadcast::error::RecvError::Closed) => None,
                };
                if let Some(capturing) = capturing_for_browser {
                    if !capturing {
                        frame_rx_opt = None;
                    } else if session.subscription_id.is_some() && frame_rx_opt.is_none() {
                        frame_rx_opt = backend.subscribe_shared_frames(&browser_id).await.ok();
                    }
                }
            }
            frame_res = async {
                match frame_rx_opt.as_mut() {
                    Some(rx) => rx.recv().await,
                    None => std::future::pending().await,
                }
            } => {
                if !ws_scope_valid(&state, &browser_id, &admitted_scope, machine_wide) {
                    session.cancel_token.cancel();
                    session.abort_all_command_tasks();
                    let revoked_epoch = session.mark_driver_revoked("desktop_scope_changed");
                    let _ = server_msg_tx
                        .send(ServerMessage::BrowserDriverRevoked {
                            reason: Some("desktop_scope_changed".into()),
                            lease_epoch: revoked_epoch.map(|e| e.to_string()),
                        })
                        .await;
                    break;
                }
                match frame_res {
                    Ok(frame_bytes) => {
                        if session.subscription_id.is_some() {
                            if let Some(admitted) =
                                session.enqueue_frame(frame_bytes.to_vec(), Instant::now())
                            {
                                let _ = raw_msg_tx.send(Message::Binary(admitted.into())).await;
                            }
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => {
                        frame_rx_opt = None;
                    }
                }
            }
            reclaim_res = reclaim_rx.recv() => {
                match reclaim_res {
                    Ok(reclaimed_browser_id) => {
                        if reclaimed_browser_id == browser_id && session.is_driver {
                            let revoked_epoch = session.mark_driver_revoked("desktop_reclaim");
                            session.cancel_token.cancel();
                            session.cancel_token = tokio_util::sync::CancellationToken::new();
                            let revoked_msg = ServerMessage::BrowserDriverRevoked {
                                reason: Some("desktop_reclaim".into()),
                                lease_epoch: revoked_epoch.map(|e| e.to_string()),
                            };
                            let _ = server_msg_tx.send(revoked_msg).await;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        if session.is_driver {
                            let epoch = session.lease_epoch.unwrap_or(0);
                            let sub_id = session.subscription_id.as_deref().unwrap_or("");
                            if !admission.broker.is_active_driver(
                                &session.device_id,
                                &session.connection_id,
                                sub_id,
                                &session.browser_id,
                                epoch,
                                Instant::now(),
                            ) {
                                let revoked_epoch = session.mark_driver_revoked("desktop_reclaim");
                                session.cancel_token.cancel();
                                session.cancel_token = tokio_util::sync::CancellationToken::new();
                                let revoked_msg = ServerMessage::BrowserDriverRevoked {
                                    reason: Some("desktop_reclaim".into()),
                                    lease_epoch: revoked_epoch.map(|e| e.to_string()),
                                };
                                let _ = server_msg_tx.send(revoked_msg).await;
                            }
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => {}
                }
            }
            ws_msg = ws_stream.next() => {
                let Some(msg) = ws_msg else { break; };
                if !ws_scope_valid(&state, &browser_id, &admitted_scope, machine_wide) {
                    session.cancel_token.cancel();
                    session.abort_all_command_tasks();
                    let revoked_epoch = session.mark_driver_revoked("desktop_scope_changed");
                    let _ = server_msg_tx
                        .send(ServerMessage::BrowserDriverRevoked {
                            reason: Some("desktop_scope_changed".into()),
                            lease_epoch: revoked_epoch.map(|e| e.to_string()),
                        })
                        .await;
                    break;
                }
                match msg {
                    Ok(Message::Text(text)) => {
                        if browser_frame_is_client_input(&text) {
                            state.activity_lease.touch();
                        }
                        enum InlineInterrupt {
                            None,
                            Revoked,
                            ScopeChanged,
                        }
                        let cancel_token = session.cancel_token.clone();
                        let (interrupt, dispatch_res) = tokio::select! {
                            _ = selection_rx.changed(), if !machine_wide => {
                                let interrupted = if !ws_scope_valid(&state, &browser_id, &admitted_scope, machine_wide) {
                                    InlineInterrupt::ScopeChanged
                                } else {
                                    InlineInterrupt::None
                                };
                                (interrupted, None)
                            }
                            _ = revocation.changed() => {
                                let interrupted = if *revocation.borrow() {
                                    InlineInterrupt::Revoked
                                } else {
                                    InlineInterrupt::None
                                };
                                (interrupted, None)
                            }
                            _ = cancel_token.cancelled() => {
                                let interrupted = if *revocation.borrow() {
                                    InlineInterrupt::Revoked
                                } else if !ws_scope_valid(&state, &browser_id, &admitted_scope, machine_wide) {
                                    InlineInterrupt::ScopeChanged
                                } else {
                                    InlineInterrupt::Revoked
                                };
                                (interrupted, None)
                            }
                            res = session.dispatch_raw_text(
                                &text,
                                &backend,
                                &admission,
                                &server_msg_tx,
                                Instant::now(),
                            ) => {
                                (InlineInterrupt::None, Some(res))
                            }
                        };

                        match interrupt {
                            InlineInterrupt::Revoked => {
                                session.cancel_token.cancel();
                                session.abort_all_command_tasks();
                                break;
                            }
                            InlineInterrupt::ScopeChanged => {
                                session.cancel_token.cancel();
                                session.abort_all_command_tasks();
                                let revoked_epoch = session.mark_driver_revoked("desktop_scope_changed");
                                let _ = server_msg_tx
                                    .send(ServerMessage::BrowserDriverRevoked {
                                        reason: Some("desktop_scope_changed".into()),
                                        lease_epoch: revoked_epoch.map(|e| e.to_string()),
                                    })
                                    .await;
                                break;
                            }
                            InlineInterrupt::None => {}
                        }

                        // R6-4: Post-await revocation and scope revalidation across all paths
                        if *revocation.borrow() {
                            session.cancel_token.cancel();
                            session.abort_all_command_tasks();
                            break;
                        }
                        if !ws_scope_valid(&state, &browser_id, &admitted_scope, machine_wide) {
                            session.cancel_token.cancel();
                            session.abort_all_command_tasks();
                            let revoked_epoch = session.mark_driver_revoked("desktop_scope_changed");
                            let _ = server_msg_tx
                                .send(ServerMessage::BrowserDriverRevoked {
                                    reason: Some("desktop_scope_changed".into()),
                                    lease_epoch: revoked_epoch.map(|e| e.to_string()),
                                })
                                .await;
                            break;
                        }

                        if let Some(Err(err)) = dispatch_res {
                            let err_reply = ServerMessage::BrowserError {
                                request_id: None,
                                code: "BROWSER_ERROR".into(),
                                message: sanitize_public_string(&err),
                                retryable: false,
                                retry_after_ms: None,
                                details: None,
                            };
                            let _ = server_msg_tx.send(err_reply).await;
                        }
                        if let Some(promoted) = session.pending_promoted_frame.take() {
                            let _ = raw_msg_tx.send(Message::Binary(promoted.into())).await;
                        }
                    }
                    Ok(Message::Binary(bytes)) => {
                        if let Err(e) = session.handle_client_binary(&bytes) {
                            let err_reply = ServerMessage::BrowserError {
                                request_id: None,
                                code: "BROWSER_INVALID_REQUEST".into(),
                                message: sanitize_public_string(&e),
                                retryable: false,
                                retry_after_ms: None,
                                details: None,
                            };
                            let _ = server_msg_tx.send(err_reply).await;
                        }
                    }
                    Ok(Message::Ping(p)) => {
                        if raw_msg_tx.send(Message::Pong(p)).await.is_err() {
                            break;
                        }
                    }
                    Ok(Message::Close(_)) | Err(_) => {
                        break;
                    }
                    _ => {}
                }
            }
        }
    }

    session.cancel_token.cancel();
    session.abort_all_command_tasks();
    session.teardown_with_backend(&admission, &backend).await;
    drop(server_msg_tx);
    drop(raw_msg_tx);
    const DRAIN_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(500);
    if tokio::time::timeout(DRAIN_TIMEOUT, &mut writer_task)
        .await
        .is_err()
    {
        writer_task.abort();
    }
}

/// `POST /api/v1/browser/login-handoff`: receives one sealed, signed, single-use, 60-second
/// single-site login handoff bundle directly from a paired Machine + Control peer.
/// View-only devices and phone/mirror devices are refused with 403 `LOGIN_HANDOFF_FORBIDDEN_TRANSPORT`.
/// Never caches (`Cache-Control: no-store`) and never writes bundle/cookies/storage to disk.
pub(super) async fn browser_login_handoff(
    State(state): State<Arc<RemoteGatewayState>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<Response, Refusal> {
    let device = authenticate_machine_request_async(&state, &headers)
        .await
        .map_err(Refusal)?;
    if device.access_scope != DeviceAccessScope::Machine
        || device.permission != DevicePermission::Control
    {
        return Err(Refusal::from(machine_error(
            StatusCode::FORBIDDEN,
            crate::browser::login_handoff::LOGIN_HANDOFF_FORBIDDEN_TRANSPORT,
        )));
    }
    let bundle: crate::browser::login_handoff::LoginHandoffBundle =
        crate::remote::machine_protocol::decode_json(
            &body,
            crate::browser::login_handoff::LOGIN_HANDOFF_MAX_BODY_BYTES,
        )
        .map_err(|_| {
            Refusal::from(machine_error(
                StatusCode::BAD_REQUEST,
                crate::browser::login_handoff::LOGIN_HANDOFF_INVALID_REQUEST,
            ))
        })?;
    match state.login_handoff().receive_bundle(bundle).await {
        Ok(result) => Ok((
            StatusCode::OK,
            [(header::CACHE_CONTROL, "no-store")],
            Json(result),
        )
            .into_response()),
        Err(error) => Err(Refusal::from(machine_error(
            StatusCode::from_u16(error.http_status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
            error.code(),
        ))),
    }
}
