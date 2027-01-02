//! Desktop Tauri IPC commands for Maho Browser Aside-parity features:
//! - Native Adblock (`cmd_browser_adblock_status`, `cmd_browser_adblock_set_enabled`,
//!   `cmd_browser_adblock_set_site_exception`)
//! - Ephemeral Sub-Profiles (`cmd_browser_sub_profiles_list`, `cmd_browser_sub_profiles_create`,
//!   `cmd_browser_sub_profiles_update_note`, `cmd_browser_sub_profiles_remove`,
//!   `cmd_browser_open_sub_profile_tab`)
//! - Context Awareness (`cmd_browser_context_awareness_status`,
//!   `cmd_browser_context_awareness_set_enabled`, `cmd_browser_context_awareness_search`)
//! - Channels (`cmd_browser_channels_list`, `cmd_browser_channel_set_routing`)
//!
//! All synchronous disk and SQLite operations run on blocking threads via
//! `ferryx_foundation::blocking::run_blocking`.

use std::collections::{BTreeMap, HashMap};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, OnceLock};

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Manager, State};

use crate::browser::adblock::{AdblockEngine, AdblockError};
use crate::browser::library::context_awareness::{
    redact_capture_text, ContextAwarenessError, ContextAwarenessSettings, ContextAwarenessStore,
};
use crate::browser::sub_profiles::{
    is_valid_partition_token, sanitize_slug, SubProfile, SubProfileError, SubProfileManager,
    SUB_PROFILE_IDLE_TTL,
};
use crate::browser::{BrowserManager, BrowserProfileId, BrowserState, CreateBrowserRequest};
use ferryx_foundation::blocking::run_blocking;
use ferryx_foundation::ipc_error::{IpcError, IpcErrorCode};

const DEFAULT_PROFILE_ID: &str = "default";
const MAX_SEARCH_LIMIT: usize = 100;
const CHANNEL_ROUTING_FILE: &str = "channel-routing.json";

/// Strict channel allowlist: `(channel_id, provider, display_name)`.
const ALLOWED_CHANNELS: &[(&str, &str, &str)] = &[
    ("hub:slack", "slack", "Slack"),
    ("hub:telegram", "telegram", "Telegram"),
    ("hub:discord", "discord", "Discord"),
];

static ADBLOCK_ENGINE: OnceLock<Arc<AdblockEngine>> = OnceLock::new();
static SUB_PROFILES: LazyLock<SubProfileManager> = LazyLock::new(SubProfileManager::new);
static SUB_PROFILE_TABS: LazyLock<Mutex<HashMap<String, String>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static CHANNEL_ROUTING_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

fn parity_data_dir<R: tauri::Runtime>(app: &AppHandle<R>) -> Result<PathBuf, IpcError> {
    crate::browser::data_paths::app_data_root(app)
        .map_err(|error| IpcError::new(IpcErrorCode::IoError, error))
}

fn adblock_engine<R: tauri::Runtime>(app: &AppHandle<R>) -> Result<Arc<AdblockEngine>, IpcError> {
    if let Some(engine) = ADBLOCK_ENGINE.get() {
        return Ok(Arc::clone(engine));
    }
    let data_dir = parity_data_dir(app)?;
    let opened = AdblockEngine::open_in_data_dir(&data_dir).map_err(adblock_error_to_ipc)?;
    Ok(Arc::clone(ADBLOCK_ENGINE.get_or_init(|| Arc::new(opened))))
}

fn adblock_error_to_ipc(error: AdblockError) -> IpcError {
    match error {
        AdblockError::InvalidHost(msg) => IpcError::new(IpcErrorCode::InvalidArgument, msg),
        AdblockError::Corrupted(msg) => IpcError::internal(msg),
        AdblockError::Io(err) => IpcError::new(IpcErrorCode::IoError, err.to_string()),
    }
}

fn sub_profile_error_to_ipc(error: SubProfileError) -> IpcError {
    match error {
        SubProfileError::InvalidParentProfile
        | SubProfileError::InvalidName
        | SubProfileError::NoteTooLong { .. } => {
            IpcError::new(IpcErrorCode::InvalidArgument, error.to_string())
        }
        SubProfileError::NotFound { .. } => {
            IpcError::new(IpcErrorCode::Custom("NOT_FOUND".into()), error.to_string())
        }
        SubProfileError::LimitReached { .. } => IpcError::new(
            IpcErrorCode::Custom("LIMIT_REACHED".into()),
            error.to_string(),
        ),
    }
}

fn context_error_to_ipc(error: ContextAwarenessError) -> IpcError {
    IpcError::from(error)
}

fn push_adblock_to_cef(engine: &AdblockEngine, profile: &str) {
    #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
    {
        let snap = engine.engine_snapshot(profile);
        let _ = crate::browser::cef_engine::send_adblock_config_with_exceptions(
            profile,
            snap.enabled,
            snap.blocked_domains,
            snap.allowed_hosts,
            snap.exception_domains,
        );
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
    {
        let _ = (engine, profile);
    }
}

/// Pushes persisted Adblock rules for `profile` into the CEF engine (e.g. on engine start).
pub fn sync_adblock_profile<R: tauri::Runtime>(app: &AppHandle<R>, profile: &str) {
    if let Ok(engine) = adblock_engine(app) {
        push_adblock_to_cef(&engine, profile);
    }
}

/// Exposes the process-wide ephemeral sub-profile registry.
pub fn sub_profile_manager() -> &'static SubProfileManager {
    &SUB_PROFILES
}

/// Records that `browser_id` runs inside the ephemeral sub-profile partition `token`.
pub fn bind_tab_sub_profile(browser_id: &str, token: String) {
    SUB_PROFILE_TABS
        .lock()
        .insert(browser_id.to_string(), token);
}

/// Returns the validated ephemeral sub-profile partition token bound to `browser_id`, if any.
pub fn sub_profile_for_tab(browser_id: &str) -> Option<String> {
    SUB_PROFILE_TABS.lock().get(browser_id).cloned()
}

/// Clears any ephemeral sub-profile binding for `browser_id`.
pub fn unbind_tab_sub_profile(browser_id: &str) {
    SUB_PROFILE_TABS.lock().remove(browser_id);
}

fn active_tab_count_for_sub_profile(token: &str) -> usize {
    SUB_PROFILE_TABS
        .lock()
        .values()
        .filter(|bound| bound.as_str() == token)
        .count()
}

fn normalize_profile_id(profile_id: &str) -> String {
    let trimmed = profile_id.trim();
    if trimmed.is_empty() {
        DEFAULT_PROFILE_ID.to_string()
    } else {
        trimmed.to_string()
    }
}

// ============================================================================
// Adblock DTOs & commands
// ============================================================================

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserAdblockBlockedDomainDto {
    pub domain: String,
    pub count: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserAdblockStatusDto {
    pub enabled: bool,
    pub browser_id: Option<String>,
    pub host: Option<String>,
    pub site_allowed: bool,
    pub blocked_count: u64,
    pub total_blocked_count: u64,
    pub blocked_domains: Vec<BrowserAdblockBlockedDomainDto>,
    pub allowed_sites: Vec<String>,
}

fn build_adblock_status(
    engine: &AdblockEngine,
    profile: &str,
    browser_id: Option<String>,
    host: Option<String>,
) -> BrowserAdblockStatusDto {
    let enabled = engine.is_enabled(profile);
    let allowed_sites = engine.site_exceptions(profile);
    let site_allowed = host
        .as_deref()
        .is_some_and(|h| engine.is_site_allowed(profile, h));

    #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
    let (blocked_count, total_blocked_count, blocked_domains) = {
        let stats = browser_id
            .as_deref()
            .map(crate::browser::cef_engine::tab_adblock_stats)
            .unwrap_or_default();
        let mut domains: Vec<BrowserAdblockBlockedDomainDto> = stats
            .blocked_domains
            .into_iter()
            .map(|(domain, count)| BrowserAdblockBlockedDomainDto { domain, count })
            .collect();
        domains.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.domain.cmp(&b.domain)));
        let total = crate::browser::cef_engine::total_adblock_blocked_count()
            .max(stats.blocked_count);
        (stats.blocked_count, total, domains)
    };
    #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
    let (blocked_count, total_blocked_count, blocked_domains) = (0, 0, Vec::new());

    BrowserAdblockStatusDto {
        enabled,
        browser_id,
        host,
        site_allowed,
        blocked_count,
        total_blocked_count,
        blocked_domains,
        allowed_sites,
    }
}

fn tab_profile_and_host<R: tauri::Runtime>(
    app: &AppHandle<R>,
    browser_id: Option<&str>,
) -> (String, Option<String>) {
    let Some(id) = browser_id.map(str::trim).filter(|id| !id.is_empty()) else {
        return (DEFAULT_PROFILE_ID.to_string(), None);
    };
    let Some(manager) = app.try_state::<Arc<BrowserManager>>() else {
        return (DEFAULT_PROFILE_ID.to_string(), None);
    };
    let Ok(state) = manager.get_state(id) else {
        return (DEFAULT_PROFILE_ID.to_string(), None);
    };
    let profile = state.profile_id.as_str().to_string();
    let host = url::Url::parse(&state.url)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()));
    (profile, host)
}

pub async fn cmd_browser_adblock_status<R: tauri::Runtime>(
    app: AppHandle<R>,
    browser_id: Option<String>,
) -> Result<BrowserAdblockStatusDto, IpcError> {
    let (profile, host) = tab_profile_and_host(&app, browser_id.as_deref());
    let engine = run_blocking(move || adblock_engine(&app)).await?;
    Ok(build_adblock_status(&engine, &profile, browser_id, host))
}

pub async fn cmd_browser_adblock_set_enabled<R: tauri::Runtime>(
    app: AppHandle<R>,
    enabled: bool,
    browser_id: Option<String>,
) -> Result<BrowserAdblockStatusDto, IpcError> {
    let (profile, host) = tab_profile_and_host(&app, browser_id.as_deref());
    let profile_for_write = profile.clone();
    let engine = run_blocking(move || {
        let engine = adblock_engine(&app)?;
        engine
            .set_enabled(&profile_for_write, enabled)
            .map_err(adblock_error_to_ipc)?;
        Ok(engine)
    })
    .await?;
    push_adblock_to_cef(&engine, &profile);
    Ok(build_adblock_status(&engine, &profile, browser_id, host))
}

pub async fn cmd_browser_adblock_set_site_exception<R: tauri::Runtime>(
    app: AppHandle<R>,
    host: String,
    allowed: bool,
    browser_id: Option<String>,
) -> Result<BrowserAdblockStatusDto, IpcError> {
    let (profile, tab_host) = tab_profile_and_host(&app, browser_id.as_deref());
    let profile_for_write = profile.clone();
    let (engine, normalized) = run_blocking(move || {
        let engine = adblock_engine(&app)?;
        let normalized = if allowed {
            engine
                .allow_site(&profile_for_write, &host)
                .map_err(adblock_error_to_ipc)?
        } else {
            let norm = crate::browser::adblock::normalize_host(&host)
                .map_err(adblock_error_to_ipc)?;
            let _ = engine
                .remove_site_exception(&profile_for_write, &norm)
                .map_err(adblock_error_to_ipc)?;
            norm
        };
        Ok((engine, normalized))
    })
    .await?;
    push_adblock_to_cef(&engine, &profile);
    Ok(build_adblock_status(
        &engine,
        &profile,
        browser_id,
        tab_host.or(Some(normalized)),
    ))
}

// ============================================================================
// Ephemeral Sub-Profile DTOs & commands
// ============================================================================

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserSubProfileDto {
    pub id: String,
    pub profile_id: String,
    pub name: String,
    pub note: Option<String>,
    pub created_at_ms: i64,
    pub expires_at_ms: i64,
    pub ttl_remaining_ms: i64,
    pub active_tab_count: usize,
}

fn sub_profile_to_dto(item: SubProfile) -> BrowserSubProfileDto {
    let ttl_ms = i64::try_from(SUB_PROFILE_IDLE_TTL.as_millis()).unwrap_or(3_600_000);
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(item.last_used_at_ms);
    let expires_at_ms = item.last_used_at_ms.saturating_add(ttl_ms);
    let ttl_remaining_ms = expires_at_ms.saturating_sub(now_ms).max(0);
    let active_tab_count = active_tab_count_for_sub_profile(&item.id);
    BrowserSubProfileDto {
        id: item.id,
        profile_id: item.parent_profile,
        name: item.name,
        note: item.note,
        created_at_ms: item.created_at_ms,
        expires_at_ms,
        ttl_remaining_ms,
        active_tab_count,
    }
}

pub async fn cmd_browser_sub_profiles_list(
    profile_id: String,
) -> Result<Vec<BrowserSubProfileDto>, IpcError> {
    let profile = normalize_profile_id(&profile_id);
    let items = SUB_PROFILES.list(&profile);
    Ok(items.into_iter().map(sub_profile_to_dto).collect())
}

pub async fn cmd_browser_sub_profiles_create(
    profile_id: String,
    name: String,
    note: Option<String>,
) -> Result<BrowserSubProfileDto, IpcError> {
    let profile = normalize_profile_id(&profile_id);
    let cleaned_note = note.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let created = SUB_PROFILES
        .create_with_note(&profile, &name, cleaned_note)
        .map_err(sub_profile_error_to_ipc)?;
    Ok(sub_profile_to_dto(created))
}

pub async fn cmd_browser_sub_profiles_update_note(
    profile_id: String,
    name: String,
    note: Option<String>,
) -> Result<BrowserSubProfileDto, IpcError> {
    let profile = normalize_profile_id(&profile_id);
    let cleaned = note.as_deref().map(str::trim).unwrap_or("");
    let updated = SUB_PROFILES
        .note(&profile, &name, cleaned)
        .map_err(sub_profile_error_to_ipc)?;
    Ok(sub_profile_to_dto(updated))
}

pub async fn cmd_browser_sub_profiles_remove(
    profile_id: String,
    name: String,
) -> Result<(), IpcError> {
    let profile = normalize_profile_id(&profile_id);
    SUB_PROFILES
        .remove(&profile, &name)
        .map_err(sub_profile_error_to_ipc)?;
    Ok(())
}

fn resolve_sub_profile_for_open(
    profile: &str,
    sub_profile_name: &str,
) -> Result<SubProfile, IpcError> {
    let trimmed = sub_profile_name.trim();
    if trimmed.is_empty() {
        return Err(sub_profile_error_to_ipc(SubProfileError::InvalidName));
    }
    let expected_parent = normalize_profile_id(profile);
    let entry = if is_valid_partition_token(trimmed) {
        let found = SUB_PROFILES.get(trimmed).ok_or_else(|| {
            sub_profile_error_to_ipc(SubProfileError::NotFound {
                parent_profile: expected_parent.clone(),
                name: trimmed.to_string(),
            })
        })?;
        if found.parent_profile != expected_parent {
            return Err(sub_profile_error_to_ipc(SubProfileError::NotFound {
                parent_profile: expected_parent,
                name: trimmed.to_string(),
            }));
        }
        found
    } else {
        let requested_slug = sanitize_slug(trimmed);
        SUB_PROFILES
            .list(&expected_parent)
            .into_iter()
            .find(|item| {
                item.name.eq_ignore_ascii_case(trimmed)
                    || requested_slug
                        .as_deref()
                        .is_some_and(|slug| item.slug == slug)
            })
            .ok_or_else(|| {
                sub_profile_error_to_ipc(SubProfileError::NotFound {
                    parent_profile: expected_parent,
                    name: trimmed.to_string(),
                })
            })?
    };

    if !is_valid_partition_token(&entry.id) {
        return Err(IpcError::new(
            IpcErrorCode::InvalidArgument,
            "invalid sub-profile partition token",
        ));
    }
    SUB_PROFILES.touch(&entry.id);
    Ok(entry)
}

#[allow(clippy::too_many_arguments)]
pub async fn cmd_browser_open_sub_profile_tab<R: tauri::Runtime>(
    app: AppHandle<R>,
    window: tauri::Window<R>,
    manager: State<'_, Arc<BrowserManager>>,
    profile_id: String,
    sub_profile_name: String,
    url: String,
    browser_id: Option<String>,
    visible: Option<bool>,
) -> Result<BrowserState, IpcError> {
    let profile = normalize_profile_id(&profile_id);
    let parsed_profile = BrowserProfileId::from_id(&profile).ok_or_else(|| {
        IpcError::new(
            IpcErrorCode::InvalidArgument,
            format!("invalid browser profile id: {profile}"),
        )
    })?;
    if parsed_profile.is_private() {
        return Err(IpcError::new(
            IpcErrorCode::InvalidArgument,
            "ephemeral sub-profiles are not supported under the private profile",
        ));
    }

    let sub_profile = resolve_sub_profile_for_open(&profile, &sub_profile_name)?;

    let resolved_browser_id = browser_id
        .map(|id| id.trim().to_string())
        .filter(|id| !id.is_empty())
        .unwrap_or_else(|| format!("browser-{}", uuid::Uuid::new_v4()));

    bind_tab_sub_profile(&resolved_browser_id, sub_profile.id.clone());

    let request = CreateBrowserRequest {
        browser_id: Some(resolved_browser_id.clone()),
        workspace_id: None,
        worktree_path: None,
        url,
        profile: Some(parsed_profile),
        zoom_factor: None,
        bounds: None,
        visible: Some(visible.unwrap_or(false)),
    };

    match crate::ipc_browser::create_browser_session_in_window(
        &app,
        manager.inner(),
        request,
        None,
        Some(window),
    )
    .await
    {
        Ok(state) => {
            if state.browser_id != resolved_browser_id {
                unbind_tab_sub_profile(&resolved_browser_id);
                bind_tab_sub_profile(&state.browser_id, sub_profile.id);
            }
            Ok(state)
        }
        Err(error) => {
            unbind_tab_sub_profile(&resolved_browser_id);
            Err(error)
        }
    }
}

// ============================================================================
// Context Awareness DTOs & commands
// ============================================================================

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserContextAwarenessStatusDto {
    pub enabled: bool,
    pub indexed_pages: usize,
    pub last_indexed_at_ms: Option<i64>,
    pub excludes_private_tabs: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserContextHistoryHitDto {
    pub id: String,
    pub url: String,
    pub title: String,
    pub snippet: String,
    pub visited_at_ms: i64,
    pub score: f64,
}

fn load_context_status(data_dir: &std::path::Path) -> Result<BrowserContextAwarenessStatusDto, IpcError> {
    let settings_path = ContextAwarenessSettings::default_path(data_dir);
    let settings = ContextAwarenessSettings::load(&settings_path).map_err(context_error_to_ipc)?;
    let db_path = ContextAwarenessStore::default_path(data_dir);
    let (indexed_pages, last_indexed_at_ms) = if db_path.exists() {
        let store = ContextAwarenessStore::open(&db_path).map_err(context_error_to_ipc)?;
        let count = store.count().map_err(context_error_to_ipc)?;
        let latest = store.latest_captured_at_ms().map_err(context_error_to_ipc)?;
        (count, latest)
    } else {
        (0, None)
    };
    Ok(BrowserContextAwarenessStatusDto {
        enabled: settings.enabled,
        indexed_pages,
        last_indexed_at_ms,
        excludes_private_tabs: true,
    })
}

pub async fn cmd_browser_context_awareness_status<R: tauri::Runtime>(
    app: AppHandle<R>,
) -> Result<BrowserContextAwarenessStatusDto, IpcError> {
    run_blocking(move || {
        let data_dir = parity_data_dir(&app)?;
        load_context_status(&data_dir)
    })
    .await
}

pub async fn cmd_browser_context_awareness_set_enabled<R: tauri::Runtime>(
    app: AppHandle<R>,
    enabled: bool,
) -> Result<BrowserContextAwarenessStatusDto, IpcError> {
    run_blocking(move || {
        let data_dir = parity_data_dir(&app)?;
        let settings_path = ContextAwarenessSettings::default_path(&data_dir);
        let mut settings =
            ContextAwarenessSettings::load(&settings_path).map_err(context_error_to_ipc)?;
        settings.enabled = enabled;
        settings.save(&settings_path).map_err(context_error_to_ipc)?;
        load_context_status(&data_dir)
    })
    .await
}

fn filter_and_redact_context_hits(
    hits: Vec<crate::browser::library::context_awareness::ContextSearchHit>,
    settings: &ContextAwarenessSettings,
    limit: usize,
) -> Vec<BrowserContextHistoryHitDto> {
    hits.into_iter()
        .filter_map(|hit| {
            if hit
                .app_name
                .as_deref()
                .is_some_and(|app| settings.is_app_excluded(app))
            {
                return None;
            }
            let raw_url = hit.url?;
            let parsed = url::Url::parse(raw_url.trim()).ok()?;
            if !matches!(parsed.scheme(), "http" | "https") {
                return None;
            }
            let host = parsed.host_str()?;
            if settings.is_domain_excluded(host) {
                return None;
            }
            let raw_snippet = if !hit.snippet.is_empty() {
                hit.snippet
            } else {
                hit.summary
            };
            Some(BrowserContextHistoryHitDto {
                id: hit.id,
                url: crate::browser::agent::redact::redact_url(&raw_url),
                title: redact_capture_text(&hit.title),
                snippet: redact_capture_text(&raw_snippet),
                visited_at_ms: hit.captured_at_ms,
                score: -hit.rank,
            })
        })
        .take(limit)
        .collect()
}

pub async fn cmd_browser_context_awareness_search<R: tauri::Runtime>(
    app: AppHandle<R>,
    query: String,
    limit: Option<usize>,
) -> Result<Vec<BrowserContextHistoryHitDto>, IpcError> {
    let limit = limit.unwrap_or(20).clamp(1, MAX_SEARCH_LIMIT);
    run_blocking(move || {
        let data_dir = parity_data_dir(&app)?;
        let db_path = ContextAwarenessStore::default_path(&data_dir);
        if !db_path.exists() {
            return Ok(Vec::new());
        }
        let settings_path = ContextAwarenessSettings::default_path(&data_dir);
        let settings =
            ContextAwarenessSettings::load(&settings_path).map_err(context_error_to_ipc)?;
        let store = ContextAwarenessStore::open(&db_path).map_err(context_error_to_ipc)?;
        let cleaned = query.trim();
        let fetch_limit = limit.saturating_mul(4).min(MAX_SEARCH_LIMIT * 4);
        let hits = store
            .search(
                (!cleaned.is_empty()).then_some(cleaned),
                fetch_limit,
                None,
                None,
            )
            .map_err(context_error_to_ipc)?;
        Ok(filter_and_redact_context_hits(hits, &settings, limit))
    })
    .await
}

// ============================================================================
// Channels DTOs & commands (strictly allowlisted, token-free)
// ============================================================================

/// Token-free channel descriptor returned to the browser UI.
/// Strict field allowlist guarantees bot tokens or credentials can never be serialized.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserChannelDto {
    pub id: String,
    pub provider: String,
    pub name: String,
    pub status: String,
    pub status_detail: Option<String>,
    pub workspace_label: Option<String>,
    pub project_label: Option<String>,
    pub browser_routing_enabled: bool,
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ChannelRoutingFile {
    #[serde(default)]
    routing: BTreeMap<String, bool>,
}

fn channel_routing_path(data_dir: &Path) -> PathBuf {
    data_dir.join("browser").join(CHANNEL_ROUTING_FILE)
}

fn is_allowed_channel_id(id: &str) -> bool {
    ALLOWED_CHANNELS
        .iter()
        .any(|(allowed_id, _, _)| *allowed_id == id)
}

fn load_channel_routing(data_dir: &Path) -> Result<BTreeMap<String, bool>, IpcError> {
    let path = channel_routing_path(data_dir);
    match std::fs::read(&path) {
        Ok(bytes) => {
            let parsed: ChannelRoutingFile = serde_json::from_slice(&bytes).map_err(|err| {
                IpcError::internal(format!("{} cannot be read: {err}", path.display()))
            })?;
            Ok(parsed
                .routing
                .into_iter()
                .filter(|(key, _)| is_allowed_channel_id(key))
                .collect())
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(err) => Err(IpcError::new(IpcErrorCode::IoError, err.to_string())),
    }
}

fn save_channel_routing(
    data_dir: &Path,
    routing: &BTreeMap<String, bool>,
) -> Result<(), IpcError> {
    let path = channel_routing_path(data_dir);
    let dir = path
        .parent()
        .ok_or_else(|| IpcError::internal("invalid channel routing path"))?;
    std::fs::create_dir_all(dir)
        .map_err(|err| IpcError::new(IpcErrorCode::IoError, err.to_string()))?;
    let filtered: BTreeMap<String, bool> = routing
        .iter()
        .filter(|(key, _)| is_allowed_channel_id(key))
        .map(|(key, value)| (key.clone(), *value))
        .collect();
    let bytes = serde_json::to_vec_pretty(&ChannelRoutingFile { routing: filtered })
        .map_err(|err| IpcError::internal(err.to_string()))?;
    let mut temp = tempfile::NamedTempFile::new_in(dir)
        .map_err(|err| IpcError::new(IpcErrorCode::IoError, err.to_string()))?;
    temp.write_all(&bytes)
        .and_then(|()| temp.as_file().sync_all())
        .map_err(|err| IpcError::new(IpcErrorCode::IoError, err.to_string()))?;
    temp.persist(&path)
        .map_err(|err| IpcError::new(IpcErrorCode::IoError, err.error.to_string()))?;
    Ok(())
}

fn non_empty_json_str(value: Option<&serde_json::Value>) -> Option<String> {
    value
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
}

fn build_channels_from_snapshot(
    routing: &BTreeMap<String, bool>,
    snapshot: Option<&serde_json::Value>,
) -> Vec<BrowserChannelDto> {
    let Some(hub) = snapshot.and_then(|root| root.get("hub")).and_then(|v| v.as_object()) else {
        return ALLOWED_CHANNELS
            .iter()
            .map(|(id, provider, name)| BrowserChannelDto {
                id: (*id).to_string(),
                provider: (*provider).to_string(),
                name: (*name).to_string(),
                status: "disconnected".to_string(),
                status_detail: Some("Connect in Settings".to_string()),
                workspace_label: None,
                project_label: None,
                browser_routing_enabled: routing.get(*id).copied().unwrap_or(false),
            })
            .collect();
    };

    let hub_available = hub
        .get("available")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let hub_running = hub_available
        && hub
            .get("running")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
    let holder_label = non_empty_json_str(hub.get("holderLabel"));
    let first_project = non_empty_json_str(
        snapshot
            .and_then(|root| root.get("supervisor"))
            .and_then(|sup| sup.get("projects"))
            .and_then(|projects| projects.as_array())
            .and_then(|arr| arr.first())
            .and_then(|first| first.get("name")),
    );
    let chat_problems: Vec<(String, String)> = hub
        .get("chatProblems")
        .and_then(|v| v.as_array())
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    let code = non_empty_json_str(item.get("code"))?;
                    let message = non_empty_json_str(item.get("message"))?;
                    Some((code, message))
                })
                .collect()
        })
        .unwrap_or_default();

    ALLOWED_CHANNELS
        .iter()
        .map(|(id, provider, name)| {
            let browser_routing_enabled = routing.get(*id).copied().unwrap_or(false);
            if *provider == "telegram" {
                if let Some(tg) = hub.get("telegram").and_then(|v| v.as_object()) {
                    let running = tg
                        .get("running")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    let polling = tg
                        .get("polling")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    let owner = tg.get("owner").and_then(|v| v.as_bool()).unwrap_or(false);
                    let conflict = non_empty_json_str(tg.get("conflict"));
                    let last_error = non_empty_json_str(tg.get("lastError"));
                    let has_issue = conflict.is_some() || last_error.is_some() || !owner;
                    let status = if running && !has_issue {
                        "online"
                    } else if has_issue {
                        "attention"
                    } else {
                        "disconnected"
                    };
                    let status_detail = if let Some(msg) = conflict {
                        Some(msg)
                    } else if !owner {
                        Some("Owner ID not set".to_string())
                    } else if let Some(msg) = last_error {
                        Some(msg)
                    } else if polling {
                        Some("Connected via Hub".to_string())
                    } else {
                        Some("Configured".to_string())
                    };
                    return BrowserChannelDto {
                        id: (*id).to_string(),
                        provider: (*provider).to_string(),
                        name: (*name).to_string(),
                        status: status.to_string(),
                        status_detail,
                        workspace_label: holder_label
                            .clone()
                            .or_else(|| Some("Local Hub".to_string())),
                        project_label: first_project.clone(),
                        browser_routing_enabled,
                    };
                }
            }

            // `hub.messengers` only lists compile-time built-in adapters; never infer that
            // Slack or Discord is connected unless Hub reports an explicit configured channel
            // health object for the provider.
            let channel_state = hub
                .get(*provider)
                .and_then(|v| v.as_object())
                .or_else(|| {
                    hub.get("channels")
                        .and_then(|c| c.get(*provider))
                        .and_then(|v| v.as_object())
                });
            let problem = chat_problems
                .iter()
                .find(|(code, _)| code.to_ascii_lowercase().contains(*provider));

            if let Some(ch) = channel_state {
                let configured = ch
                    .get("configured")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let running = ch
                    .get("running")
                    .and_then(|v| v.as_bool())
                    .or_else(|| ch.get("connected").and_then(|v| v.as_bool()))
                    .unwrap_or(false);
                let issue = non_empty_json_str(ch.get("conflict"))
                    .or_else(|| non_empty_json_str(ch.get("lastError")))
                    .or_else(|| non_empty_json_str(ch.get("error")))
                    .or_else(|| problem.map(|(_, msg)| msg.clone()));
                let (status, status_detail, active_context) = if !configured {
                    ("disconnected", Some("Not configured".to_string()), false)
                } else if let Some(msg) = issue {
                    ("attention", Some(msg), true)
                } else if running && hub_running {
                    ("online", Some("Connected via Hub".to_string()), true)
                } else {
                    ("disconnected", Some("Configured".to_string()), false)
                };
                return BrowserChannelDto {
                    id: (*id).to_string(),
                    provider: (*provider).to_string(),
                    name: (*name).to_string(),
                    status: status.to_string(),
                    status_detail,
                    workspace_label: if active_context {
                        holder_label
                            .clone()
                            .or_else(|| Some("Local Hub".to_string()))
                    } else {
                        None
                    },
                    project_label: if active_context {
                        first_project.clone()
                    } else {
                        None
                    },
                    browser_routing_enabled,
                };
            }

            let (status, status_detail) = if let Some((_, message)) = problem {
                ("attention", Some(message.clone()))
            } else {
                ("disconnected", Some("Not configured".to_string()))
            };
            BrowserChannelDto {
                id: (*id).to_string(),
                provider: (*provider).to_string(),
                name: (*name).to_string(),
                status: status.to_string(),
                status_detail,
                workspace_label: None,
                project_label: None,
                browser_routing_enabled,
            }
        })
        .collect()
}

pub async fn cmd_browser_channels_list<R: tauri::Runtime>(
    app: AppHandle<R>,
) -> Result<Vec<BrowserChannelDto>, IpcError> {
    cmd_browser_channels_list_with_snapshot(app, None).await
}

pub async fn cmd_browser_channels_list_with_snapshot<R: tauri::Runtime>(
    app: AppHandle<R>,
    snapshot: Option<serde_json::Value>,
) -> Result<Vec<BrowserChannelDto>, IpcError> {
    let routing = run_blocking(move || {
        let data_dir = parity_data_dir(&app)?;
        let _guard = CHANNEL_ROUTING_LOCK.lock();
        load_channel_routing(&data_dir)
    })
    .await?;
    Ok(build_channels_from_snapshot(&routing, snapshot.as_ref()))
}

pub async fn cmd_browser_channel_set_routing<R: tauri::Runtime>(
    app: AppHandle<R>,
    channel_id: String,
    enabled: bool,
) -> Result<BrowserChannelDto, IpcError> {
    cmd_browser_channel_set_routing_with_snapshot(app, channel_id, enabled, None).await
}

pub async fn cmd_browser_channel_set_routing_with_snapshot<R: tauri::Runtime>(
    app: AppHandle<R>,
    channel_id: String,
    enabled: bool,
    snapshot: Option<serde_json::Value>,
) -> Result<BrowserChannelDto, IpcError> {
    let cleaned = channel_id.trim().to_string();
    if !is_allowed_channel_id(&cleaned) {
        return Err(IpcError::new(
            IpcErrorCode::InvalidArgument,
            format!("unsupported browser channel id: {cleaned}"),
        ));
    }
    let id_for_write = cleaned.clone();
    let routing = run_blocking(move || {
        let data_dir = parity_data_dir(&app)?;
        let _guard = CHANNEL_ROUTING_LOCK.lock();
        let mut routing = load_channel_routing(&data_dir)?;
        routing.insert(id_for_write, enabled);
        save_channel_routing(&data_dir, &routing)?;
        Ok(routing)
    })
    .await?;
    build_channels_from_snapshot(&routing, snapshot.as_ref())
        .into_iter()
        .find(|entry| entry.id == cleaned)
        .ok_or_else(|| IpcError::internal("channel allowlist lookup failed"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn channel_routing_persists_only_allowlisted_ids_and_never_exposes_tokens() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut map = BTreeMap::new();
        map.insert("hub:slack".to_string(), true);
        map.insert("hub:unknown".to_string(), true);
        map.insert("botToken".to_string(), true);
        save_channel_routing(dir.path(), &map).expect("save routing");

        let loaded = load_channel_routing(dir.path()).expect("load routing");
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded.get("hub:slack"), Some(&true));

        let snapshot = serde_json::json!({
            "hub": {
                "available": true,
                "running": true,
                "holderLabel": "Studio Mac",
                "messengers": [
                    { "id": "slack", "buttons": true },
                    { "id": "discord", "buttons": true }
                ],
                "slack": {
                    "configured": true,
                    "running": true
                },
                "telegram": {
                    "owner": false,
                    "running": false,
                    "polling": false,
                    "botToken": "123456:SECRET_SHOULD_NEVER_SERIALIZE"
                }
            },
            "supervisor": {
                "projects": [{ "name": "ferryx" }]
            }
        });
        let channels = build_channels_from_snapshot(&loaded, Some(&snapshot));
        assert_eq!(channels.len(), 3);
        assert_eq!(channels[0].id, "hub:slack");
        assert_eq!(channels[0].status, "online");
        assert!(channels[0].browser_routing_enabled);
        assert_eq!(channels[1].id, "hub:telegram");
        assert_eq!(channels[1].status, "attention");
        // Discord is listed in built-in `messengers` only, not configured -> stays disconnected.
        assert_eq!(channels[2].id, "hub:discord");
        assert_eq!(channels[2].status, "disconnected");
        assert_eq!(channels[2].status_detail.as_deref(), Some("Not configured"));

        let serialized = serde_json::to_string(&channels).expect("serialize");
        assert!(!serialized.contains("SECRET_SHOULD_NEVER_SERIALIZE"));
        assert!(!serialized.contains("botToken"));
    }

    #[test]
    fn context_awareness_search_filters_excluded_domains_and_apps_and_redacts() {
        use crate::browser::library::context_awareness::{CaptureSource, ContextSearchHit};

        let mut settings = ContextAwarenessSettings::default();
        settings.add_excluded_domain("secret.internal").unwrap();
        settings.add_excluded_app("1Password").unwrap();

        let hits = vec![
            ContextSearchHit {
                id: "1".into(),
                source: CaptureSource::Browser,
                url: Some("https://secret.internal/admin".into()),
                app_name: None,
                title: "Secret".into(),
                summary: "hidden".into(),
                snippet: "hidden".into(),
                captured_at_ms: 10,
                profile_id: "default".into(),
                rank: -1.0,
            },
            ContextSearchHit {
                id: "2".into(),
                source: CaptureSource::App,
                url: Some("https://docs.example.com/page".into()),
                app_name: Some("1Password".into()),
                title: "Vault".into(),
                summary: "blocked app".into(),
                snippet: "blocked app".into(),
                captured_at_ms: 20,
                profile_id: "default".into(),
                rank: -1.0,
            },
            ContextSearchHit {
                id: "3".into(),
                source: CaptureSource::Browser,
                url: Some("https://docs.example.com/view?token=ghp_1234567890abcdefghij".into()),
                app_name: None,
                title: "Docs".into(),
                summary: "Authorization: Bearer super_secret_token_value".into(),
                snippet: "Authorization: Bearer super_secret_token_value".into(),
                captured_at_ms: 30,
                profile_id: "default".into(),
                rank: -2.0,
            },
        ];

        let filtered = filter_and_redact_context_hits(hits, &settings, 10);
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].id, "3");
        assert!(!filtered[0].url.contains("ghp_1234567890abcdefghij"));
        assert!(!filtered[0].snippet.contains("super_secret_token_value"));
    }

    #[test]
    fn sub_profile_tab_bindings_track_active_counts_and_unbind_cleanly() {
        let token = format!("subprofile:default:test-{}", uuid::Uuid::new_v4().simple());
        let tab_a = format!("tab-a-{}", uuid::Uuid::new_v4().simple());
        let tab_b = format!("tab-b-{}", uuid::Uuid::new_v4().simple());

        assert_eq!(active_tab_count_for_sub_profile(&token), 0);
        bind_tab_sub_profile(&tab_a, token.clone());
        bind_tab_sub_profile(&tab_b, token.clone());
        assert_eq!(sub_profile_for_tab(&tab_a).as_deref(), Some(token.as_str()));
        assert_eq!(active_tab_count_for_sub_profile(&token), 2);

        unbind_tab_sub_profile(&tab_a);
        assert_eq!(sub_profile_for_tab(&tab_a), None);
        assert_eq!(active_tab_count_for_sub_profile(&token), 1);

        unbind_tab_sub_profile(&tab_b);
        assert_eq!(active_tab_count_for_sub_profile(&token), 0);
    }
}
