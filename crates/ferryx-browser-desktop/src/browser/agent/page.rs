//! One page-access seam for both engines: a Chromium (CEF) engine tab is reached over the
//! engine's in-process DevTools API, a system webview tab through its webview. The observe/act
//! entry points in `ipc::browser` call these instead of picking an engine themselves.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

use base64::Engine as _;
use parking_lot::Mutex;
use sha2::{Digest, Sha256};
use tauri::{AppHandle, Manager};

use crate::browser::model::BrowserAutomationAction;
use crate::browser::snapshot_source::{BrowserSnapshot, SnapshotOptions};
use crate::browser::{BrowserError, BrowserManager};
use ferryx_browser_host::browser_cli::{
    BrowserCliResponse, BrowserNativeInputAction, BrowserReadFormat,
};
use ferryx_foundation::ipc_error::IpcError;

/// Maximum size for a single agent file upload (plan C2: 32 MiB).
pub const MAX_UPLOAD_BYTES: u64 = 32 * 1024 * 1024;

type StagedUploadsMap = HashMap<String, Vec<(PathBuf, u64)>>;

static STAGED_UPLOADS: LazyLock<Mutex<StagedUploadsMap>> = LazyLock::new(Default::default);

/// Removes owned upload staging files created for `browser_id` (called on tab close,
/// reclaim/handoff, or controller revocation).
pub fn cleanup_upload_staging(browser_id: &str) {
    let paths = STAGED_UPLOADS.lock().remove(browser_id).unwrap_or_default();
    for (path, _) in paths {
        let _ = std::fs::remove_file(&path);
    }
}

/// Most staged files kept per tab. An engine tab's file must outlive `DOM.setFileInputFiles`
/// (Chromium reads it lazily on read or submit), so older ones are evicted instead of deleted
/// right after the upload.
///
/// The cap is a leak bound, not a form limit: a page may carry a multi-input form whose inputs
/// are filled by several `upload` calls before one submit, so the count is high enough that a
/// real form survives and the byte budget below is what actually bounds the disk.
const MAX_STAGED_PER_TAB: usize = 16;

/// Bytes one tab may keep staged. Bounds the leak at 128 MiB per tab however many uploads run.
const MAX_STAGED_BYTES_PER_TAB: u64 = 128 * 1024 * 1024;

/// Records `(path, len)` for `browser_id`, deleting the oldest staged files beyond either budget.
fn register_staged(
    map: &mut HashMap<String, Vec<(PathBuf, u64)>>,
    browser_id: &str,
    path: PathBuf,
    len: u64,
) {
    let staged = map.entry(browser_id.to_string()).or_default();
    staged.push((path, len));
    // Evict oldest first until both budgets hold. A single oversized entry is kept: it was
    // already accepted by `MAX_UPLOAD_BYTES`, and dropping it would break the upload in flight.
    while staged.len() > MAX_STAGED_PER_TAB
        || (staged.len() > 1
            && staged.iter().map(|(_, len)| len).sum::<u64>() > MAX_STAGED_BYTES_PER_TAB)
    {
        let (evicted, _) = staged.remove(0);
        let _ = std::fs::remove_file(evicted);
    }
}

#[derive(Debug)]
enum BoundedReadError {
    TooLarge,
    Io(std::io::Error),
}

/// Reads at most `max` bytes; a source that yields more (a file that grew after it was
/// checked) is refused without ever buffering more than `max + 1` bytes.
fn read_bounded(reader: &mut impl std::io::Read, max: u64) -> Result<Vec<u8>, BoundedReadError> {
    use std::io::Read as _;
    let mut bytes = Vec::new();
    reader
        .take(max + 1)
        .read_to_end(&mut bytes)
        .map_err(BoundedReadError::Io)?;
    if bytes.len() as u64 > max {
        return Err(BoundedReadError::TooLarge);
    }
    Ok(bytes)
}

#[derive(Debug)]
pub(crate) struct StagedUpload {
    pub(crate) staged_path: PathBuf,
    pub(crate) file_name: String,
    pub(crate) mime: String,
    pub(crate) bytes: Vec<u8>,
    pub(crate) sha256: String,
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn guess_mime(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| ext.to_ascii_lowercase())
        .as_deref()
    {
        Some("txt") => "text/plain",
        Some("json") => "application/json",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("svg") => "image/svg+xml",
        Some("pdf") => "application/pdf",
        Some("html" | "htm") => "text/html",
        Some("csv") => "text/csv",
        _ => "application/octet-stream",
    }
}

#[cfg(any(test, feature = "test-support"))]
pub fn register_staged_for_test(browser_id: &str, path: PathBuf, len: u64) {
    register_staged(&mut STAGED_UPLOADS.lock(), browser_id, path, len);
}

#[cfg(any(test, feature = "test-support"))]
pub fn staged_count_for_test(browser_id: &str) -> usize {
    STAGED_UPLOADS.lock().get(browser_id).map_or(0, Vec::len)
}

pub(crate) fn stage_upload_blocking(
    browser_id: &str,
    raw_path: &str,
) -> Result<StagedUpload, BrowserError> {
    let trimmed = raw_path.trim();
    if trimmed.is_empty() {
        return Err(BrowserError::AutomationFailed(
            "upload path cannot be empty".into(),
        ));
    }
    let canonical = std::fs::canonicalize(trimmed).map_err(|error| {
        BrowserError::AutomationFailed(format!("cannot open upload file `{trimmed}`: {error}"))
    })?;
    // Refuse a non-regular file *before* opening it: `open(2)` on a FIFO with no writer blocks
    // until one appears, which would park this blocking-pool thread forever. The handle check
    // below still runs, because the path can be swapped between the stat and the open.
    let meta = std::fs::metadata(&canonical).map_err(|error| {
        BrowserError::AutomationFailed(format!("cannot stat upload file `{trimmed}`: {error}"))
    })?;
    if !meta.is_file() {
        return Err(BrowserError::AutomationFailed(format!(
            "upload target `{trimmed}` is not a regular file"
        )));
    }
    let mut file = std::fs::File::open(&canonical).map_err(|error| {
        BrowserError::AutomationFailed(format!("cannot open upload file `{trimmed}`: {error}"))
    })?;
    let meta = file.metadata().map_err(|error| {
        BrowserError::AutomationFailed(format!("cannot stat upload file `{trimmed}`: {error}"))
    })?;
    if !meta.is_file() {
        return Err(BrowserError::AutomationFailed(format!(
            "upload target `{trimmed}` is not a regular file"
        )));
    }
    let bytes = read_bounded(&mut file, MAX_UPLOAD_BYTES).map_err(|error| match error {
        BoundedReadError::TooLarge => {
            BrowserError::AutomationFailed("upload file exceeds 32 MiB limit".into())
        }
        BoundedReadError::Io(error) => {
            BrowserError::AutomationFailed(format!("cannot read upload file `{trimmed}`: {error}"))
        }
    })?;
    let sha256 = sha256_hex(&bytes);
    let file_name = canonical
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| !n.is_empty())
        .unwrap_or("upload.bin")
        .to_string();
    let mime = guess_mime(&canonical).to_string();

    let stage_dir =
        std::env::temp_dir().join(format!("ferryx-upload-stage-{}", std::process::id()));
    std::fs::create_dir_all(&stage_dir).map_err(|error| {
        BrowserError::AutomationFailed(format!("cannot create upload staging dir: {error}"))
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&stage_dir, std::fs::Permissions::from_mode(0o700));
    }
    let safe_name: String = file_name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let staged_path = stage_dir.join(format!("{}-{safe_name}", uuid::Uuid::new_v4()));
    {
        use std::io::Write;
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&staged_path).map_err(|error| {
            BrowserError::AutomationFailed(format!("cannot create upload staging file: {error}"))
        })?;
        file.write_all(&bytes).map_err(|error| {
            let _ = std::fs::remove_file(&staged_path);
            BrowserError::AutomationFailed(format!("cannot write upload staging file: {error}"))
        })?;
    }
    register_staged(
        &mut STAGED_UPLOADS.lock(),
        browser_id,
        staged_path.clone(),
        bytes.len() as u64,
    );
    Ok(StagedUpload {
        staged_path,
        file_name,
        mime,
        bytes,
        sha256,
    })
}

/// Whether the tab is served by the Chromium engine.
pub fn is_engine_tab(browser_id: &str) -> bool {
    #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
    {
        crate::browser::cef_engine::is_cef_tab(browser_id)
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
    {
        let _ = browser_id;
        false
    }
}

/// Evaluates a page script in the tab and returns the JSON text of its value.
pub async fn eval<R: tauri::Runtime>(
    app: &AppHandle<R>,
    manager: &BrowserManager,
    browser_id: &str,
    script: String,
) -> Result<String, BrowserError> {
    #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
    if is_engine_tab(browser_id) {
        return super::cef_backend::eval(browser_id, &script).await;
    }
    let label = manager.get_webview_label(browser_id)?;
    let webview = app
        .get_webview(&label)
        .ok_or(BrowserError::WebviewNotFound(label))?;
    crate::hooks::eval_webview(webview, script).await
}

fn has_agent_controller() -> bool {
    super::runtime::ADMITTED_CONTROLLER.try_with(|_| ()).is_ok()
        || super::runtime::ACT_FENCE.try_with(|_| ()).is_ok()
}

fn parse_live_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "null" || trimmed == "undefined" {
        return None;
    }
    let decoded =
        serde_json::from_str::<String>(trimmed).unwrap_or_else(|_| trimmed.to_string());
    let url = decoded.trim();
    if url.is_empty() || url == "null" || url == "undefined" {
        None
    } else {
        Some(url.to_string())
    }
}

async fn query_live_url<R: tauri::Runtime>(
    app: &AppHandle<R>,
    manager: &BrowserManager,
    browser_id: &str,
    fallback: &str,
) -> String {
    match eval_agent(app, manager, browser_id, "location.href".into()).await {
        Ok(raw) => parse_live_url(&raw).unwrap_or_else(|| fallback.to_string()),
        Err(_) => fallback.to_string(),
    }
}

/// An element-mode observe with optional subtree scoping (`selector`/`reference`),
/// `show_hidden`, and compact `diff` against the controller's previous snapshot of the tab.
#[allow(clippy::too_many_arguments)]
pub async fn browser_elements_snapshot_with_options<R: tauri::Runtime>(
    app: &AppHandle<R>,
    manager: &Arc<BrowserManager>,
    browser_id: String,
    diff: bool,
    selector: Option<String>,
    reference: Option<String>,
    show_hidden: bool,
) -> Result<BrowserCliResponse, IpcError> {
    use super::{observe, redact};
    let state = manager.get_state(&browser_id)?;
    let isolated = agent_world_isolated(&browser_id);
    let expect = reference
        .as_deref()
        .map(|r| manager.observed_ref(&browser_id, state.generation, r))
        .transpose()?;
    let scoped = selector.is_some() || reference.is_some();
    let opts = observe::ObserveOptions {
        selector,
        reference,
        expect,
        show_hidden,
    };
    let script = observe::observe_script_with_options(isolated, &opts);
    let raw = eval_agent(app, manager, &browser_id, script).await?;
    let mut observation = observe::parse_observation(&raw)?;
    super::runtime::recheck_read_grant(&observation.url)?;
    let frames = if scoped {
        observation
            .frames
            .drain(..)
            .map(observe::PageFrame::into_frame)
            .collect()
    } else {
        complete_frames(&browser_id, &mut observation, None).await
    };
    manager.record_observed_refs(
        &browser_id,
        state.generation,
        observation
            .elements
            .iter()
            .map(|element| (element.reference.clone(), element.fingerprint()))
            .collect(),
    )?;
    let url = redact::redact_url(&observation.url);
    let title = redact::redact_text(&observation.title).into_owned();
    let elements: Vec<_> = observation
        .elements
        .into_iter()
        .map(|element| {
            let mut element = element.into_element();
            element.name = redact::redact_text(&element.name).into_owned();
            element
        })
        .collect();
    if diff {
        let delta = super::runtime::record_snapshot_and_diff(
            &browser_id,
            state.generation,
            &url,
            &title,
            &elements,
            None,
        );
        return Ok(BrowserCliResponse::SnapshotDiff {
            browser_id,
            generation: state.generation,
            url,
            title,
            truncated: observation.truncated,
            diff: delta,
        });
    }
    super::runtime::record_snapshot_baseline(
        &browser_id,
        state.generation,
        &url,
        &title,
        &elements,
        None,
    );
    Ok(BrowserCliResponse::Snapshot {
        snapshot: crate::browser::model::BrowserAutomationSnapshot {
            browser_id,
            generation: state.generation,
            url,
            title,
            elements,
            truncated: observation.truncated,
            frames: frames
                .into_iter()
                .map(|mut frame| {
                    frame.title = redact::redact_text(&frame.title).into_owned();
                    frame.src = redact::redact_url(&frame.src);
                    frame
                })
                .collect(),
            isolated,
        },
    })
}

/// A text-mode observe. The refs it names are recorded exactly like an element observe's, so
/// `act` accepts them at the returned generation; text and names are redacted the same way.
pub async fn browser_text_snapshot<R: tauri::Runtime>(
    app: &AppHandle<R>,
    manager: &Arc<BrowserManager>,
    browser_id: String,
    max_chars: Option<u32>,
) -> Result<BrowserCliResponse, IpcError> {
    browser_text_snapshot_with_options(app, manager, browser_id, max_chars, false, None, None, false)
        .await
}

/// A text-mode observe with optional subtree scoping, `show_hidden`, and `diff`.
#[allow(clippy::too_many_arguments)]
pub async fn browser_text_snapshot_with_options<R: tauri::Runtime>(
    app: &AppHandle<R>,
    manager: &Arc<BrowserManager>,
    browser_id: String,
    max_chars: Option<u32>,
    diff: bool,
    selector: Option<String>,
    reference: Option<String>,
    show_hidden: bool,
) -> Result<BrowserCliResponse, IpcError> {
    use super::{observe, redact};
    let state = manager.get_state(&browser_id)?;
    let isolated = agent_world_isolated(&browser_id);
    let expect = reference
        .as_deref()
        .map(|r| manager.observed_ref(&browser_id, state.generation, r))
        .transpose()?;
    let scoped = selector.is_some() || reference.is_some();
    let opts = observe::ObserveOptions {
        selector,
        reference,
        expect,
        show_hidden,
    };
    let script = observe::observe_text_script_with_options(isolated, max_chars, &opts);
    let raw = eval_agent(app, manager, &browser_id, script).await?;
    let mut observation = observe::parse_observation(&raw)?;
    super::runtime::recheck_read_grant(&observation.url)?;
    if !scoped {
        complete_frames(
            &browser_id,
            &mut observation,
            Some(max_chars.unwrap_or(observe::DEFAULT_TEXT_CHARS)),
        )
        .await;
    }
    manager.record_observed_refs(
        &browser_id,
        state.generation,
        observation
            .elements
            .iter()
            .map(|element| (element.reference.clone(), element.fingerprint()))
            .collect(),
    )?;
    let url = redact::redact_url(&observation.url);
    let title = redact::redact_text(&observation.title).into_owned();
    let text = redact::redact_text(&observation.text).into_owned();
    let elements: Vec<_> = observation
        .elements
        .into_iter()
        .map(|element| {
            let mut element = element.into_element();
            element.name = redact::redact_text(&element.name).into_owned();
            element
        })
        .collect();
    if diff {
        let delta = super::runtime::record_snapshot_and_diff(
            &browser_id,
            state.generation,
            &url,
            &title,
            &elements,
            Some(&text),
        );
        return Ok(BrowserCliResponse::SnapshotDiff {
            browser_id,
            generation: state.generation,
            url,
            title,
            truncated: observation.truncated,
            diff: delta,
        });
    }
    super::runtime::record_snapshot_baseline(
        &browser_id,
        state.generation,
        &url,
        &title,
        &elements,
        Some(&text),
    );
    Ok(BrowserCliResponse::SnapshotText {
        browser_id,
        generation: state.generation,
        url,
        title,
        text,
        truncated: observation.truncated,
    })
}

/// `browser read`: extracts the page's content in the requested format. Text and markdown are
/// the distilled main content (observe.js `read`), DOM is the serialized document. Runs
/// on-device in the agent's isolated world on engine tabs and in its own clean realm on webview
/// tabs, without focusing or showing the tab; admission already required a read grant on the
/// tab's origin, so this only shapes and bounds the result.
pub async fn browser_read_content<R: tauri::Runtime>(
    app: &AppHandle<R>,
    manager: &BrowserManager,
    browser_id: &str,
    format: Option<BrowserReadFormat>,
    max_chars: Option<u32>,
) -> Result<BrowserCliResponse, IpcError> {
    use super::observe;
    let format = format.unwrap_or(BrowserReadFormat::Text);
    let isolated = agent_world_isolated(browser_id);
    let script = match format {
        BrowserReadFormat::Text => {
            observe::read_script(isolated, observe::DistillFormat::Text, max_chars)
        }
        BrowserReadFormat::Markdown => {
            observe::read_script(isolated, observe::DistillFormat::Markdown, max_chars)
        }
        BrowserReadFormat::Dom => observe::read_dom_script(max_chars),
    };
    let parsed = read_page(app, manager, browser_id, script).await?;
    Ok(BrowserCliResponse::ReadContent {
        browser_id: browser_id.to_string(),
        url: parsed.url,
        title: parsed.title,
        format,
        content: parsed.content,
        truncated: parsed.truncated,
        byline: parsed.byline,
        distilled: parsed.distilled,
        note: parsed.note,
    })
}

/// Runs a read script on the tab and redacts what it returns: credentials the page shows or the
/// URL holds never leave this function.
pub async fn read_page<R: tauri::Runtime>(
    app: &AppHandle<R>,
    manager: &BrowserManager,
    browser_id: &str,
    script: String,
) -> Result<super::observe::ReadResult, IpcError> {
    use super::{observe, redact};
    let raw = eval_agent(app, manager, browser_id, script).await?;
    let parsed = observe::parse_read_result(&raw)?;
    super::runtime::recheck_read_grant(&parsed.url)?;
    Ok(observe::ReadResult {
        url: redact::redact_url(&parsed.url),
        title: redact::redact_text(&parsed.title).into_owned(),
        content: redact::redact_text(&parsed.content).into_owned(),
        truncated: parsed.truncated,
        byline: parsed
            .byline
            .map(|byline| redact::redact_text(&byline).into_owned()),
        distilled: parsed.distilled,
        note: parsed.note,
    })
}

/// Evaluates an agent script (`observe.js`): in an engine tab inside its isolated world, in a
/// webview tab in the page's world (the script builds its own clean realm there).
pub async fn eval_agent<R: tauri::Runtime>(
    app: &AppHandle<R>,
    manager: &BrowserManager,
    browser_id: &str,
    script: String,
) -> Result<String, BrowserError> {
    #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
    if is_engine_tab(browser_id) {
        return super::cef_backend::eval_isolated(browser_id, &script).await;
    }
    eval(app, manager, browser_id, script).await
}

/// Whether agent scripts in this tab run in an isolated world.
pub fn agent_world_isolated(browser_id: &str) -> bool {
    is_engine_tab(browser_id)
}

/// Completes an observe with its frames and returns the frame list (unredacted).
///
/// The page script entered every same-origin frame itself. On a Chromium engine tab whose engine
/// runs child sessions, the host then enters each frame of another origin in its own world
/// (`cdp_automation::observe_frames`), adding its elements (refs `f<n>:`), its text section and
/// its frame entry, which replaces the page's unentered entry for it. An engine that predates
/// child sessions keeps the page's list, those frames marked `engine_update_required`. A system
/// webview keeps the page's list as is: a frame of another origin is `frame_unsupported`.
pub async fn complete_frames(
    browser_id: &str,
    observation: &mut super::observe::Observation,
    text_chars: Option<u32>,
) -> Vec<crate::browser::model::BrowserAutomationFrame> {
    use super::limits::AutomationLimit;
    let page_frames: Vec<_> = observation
        .frames
        .drain(..)
        .map(super::observe::PageFrame::into_frame)
        .collect();
    if !is_engine_tab(browser_id) {
        return page_frames;
    }
    #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
    {
        let is_frame = |kind: &str| matches!(kind, "iframe" | "frame");
        if !super::cdp_automation::frames_supported(browser_id) {
            return page_frames
                .into_iter()
                .map(|mut frame| {
                    if !frame.entered && is_frame(&frame.kind) {
                        frame.reason = Some(AutomationLimit::EngineUpdateRequired);
                    }
                    frame
                })
                .collect();
        }
        let max =
            super::observe::MAX_OBSERVED_ELEMENTS.saturating_sub(observation.elements.len() as u32);
        let chars =
            text_chars.map(|chars| chars.saturating_sub(observation.text.len() as u32).max(1));
        match super::cdp_automation::observe_frames(browser_id, max, chars).await {
            Ok(entered) => {
                observation.elements.extend(entered.elements);
                observation.truncated |= entered.truncated;
                for section in entered.text {
                    if !observation.text.is_empty() {
                        observation.text.push('\n');
                    }
                    observation.text.push_str(&section);
                }
                // The host's inventory names every frame of another origin; the page's own
                // unentered entries for them would list each twice.
                page_frames
                    .into_iter()
                    .filter(|frame| frame.entered || !is_frame(&frame.kind))
                    .chain(entered.frames)
                    .collect()
            }
            Err(error) => {
                tracing::warn!(%browser_id, %error, "the cross-origin frames of the page were not observed");
                page_frames
            }
        }
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
    {
        let _ = (text_chars, AutomationLimit::FrameUnsupported);
        page_frames
    }
}

/// Runs an element action addressed by ref, bound to the fingerprint its observe recorded.
pub async fn act_element<R: tauri::Runtime>(
    app: &AppHandle<R>,
    manager: &BrowserManager,
    browser_id: &str,
    action: &BrowserAutomationAction,
    expect: &str,
) -> Result<(), BrowserError> {
    #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
    if is_engine_tab(browser_id) {
        return super::cef_backend::act_element(browser_id, action, expect).await;
    }
    // A system webview tab clicks and types with the platform's trusted input where its act
    // uses it, as an engine tab does over CDP; otherwise (or for a covered element) the
    // page-side action runs.
    let page = WebviewPage {
        app,
        manager,
        browser_id,
    };
    let recheck = || super::service::recheck_act(browser_id);
    if super::trusted_input::act_element(
        &page,
        action,
        expect,
        &recheck,
        &super::trusted_input::act_uses_trusted,
    )
    .await?
    {
        return Ok(());
    }
    let script = super::observe::act_script(action, expect, false)
        .ok_or_else(|| BrowserError::AutomationFailed("the action addresses no element".into()))?;
    super::service::recheck_act(browser_id)?;
    super::observe::parse_act(&eval(app, manager, browser_id, script).await?)
}

/// A system webview tab as the trusted element act sees it.
struct WebviewPage<'a, R: tauri::Runtime> {
    app: &'a AppHandle<R>,
    manager: &'a BrowserManager,
    browser_id: &'a str,
}

impl<R: tauri::Runtime> super::trusted_input::TrustedPage for WebviewPage<'_, R> {
    async fn eval(&self, script: String) -> Result<String, BrowserError> {
        eval(self.app, self.manager, self.browser_id, script).await
    }

    async fn dispatch(&self, step: super::trusted_input::Step) -> Result<(), BrowserError> {
        dispatch_trusted(self.app, self.manager, self.browser_id, step).await
    }
}

/// Dispatches one trusted input step to a system webview tab, after the act fence.
pub async fn dispatch_trusted<R: tauri::Runtime>(
    app: &AppHandle<R>,
    manager: &BrowserManager,
    browser_id: &str,
    step: super::trusted_input::Step,
) -> Result<(), BrowserError> {
    let label = manager.get_webview_label(browser_id)?;
    let webview = app
        .get_webview(&label)
        .ok_or(BrowserError::WebviewNotFound(label))?;
    super::service::recheck_act(browser_id)?;
    super::trusted_input::dispatch(&webview, step).await
}

/// Runs the trusted-input form of an action that addresses no element, in an engine tab.
/// `Ok(false)` means the caller runs its DOM script instead (always for webview tabs).
pub async fn trusted_act(
    browser_id: &str,
    action: &BrowserAutomationAction,
) -> Result<bool, BrowserError> {
    #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
    if is_engine_tab(browser_id) {
        return super::cef_backend::act(browser_id, action).await;
    }
    let _ = (browser_id, action);
    Ok(false)
}

/// Captures the tab's visible page: CDP for an engine tab, native webview capture otherwise.
pub async fn capture<R: tauri::Runtime>(
    app: &AppHandle<R>,
    manager: &Arc<BrowserManager>,
    browser_id: &str,
    options: SnapshotOptions,
) -> Result<BrowserSnapshot, IpcError> {
    #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
    if is_engine_tab(browser_id) {
        return Ok(super::cef_backend::capture(browser_id).await?);
    }
    let state = manager.get_state(browser_id)?;
    crate::browser::capture_browser_snapshot(app, &state.webview_label, options).await
}

/// Validates and snapshots a local file (<= 32 MiB) into an owned staging file, then attaches it
/// to the observed `<input type="file">` element: `DOM.setFileInputFiles` on Chromium engine tabs,
/// `DataTransfer` fallback on system webview tabs.
pub async fn upload_file<R: tauri::Runtime>(
    app: &AppHandle<R>,
    manager: &BrowserManager,
    browser_id: &str,
    reference: &str,
    expect: &str,
    raw_path: &str,
) -> Result<(String, u64, String), BrowserError> {
    let bid = browser_id.to_string();
    let path_owned = raw_path.to_string();
    let staged = ferryx_foundation::blocking::run_blocking(move || {
        Ok(stage_upload_blocking(&bid, &path_owned))
    })
    .await
    .map_err(|error| BrowserError::AutomationFailed(error.message))??;
    let byte_len = staged.bytes.len() as u64;

    #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
    if is_engine_tab(browser_id) {
        let staged_str = staged.staged_path.to_string_lossy().to_string();
        if let Err(error) =
            super::cef_backend::upload_file(browser_id, reference, expect, &staged_str).await
        {
            let _ = std::fs::remove_file(&staged.staged_path);
            return Err(error);
        }
        return Ok((staged.file_name, byte_len, staged.sha256));
    }

    let b64 = base64::engine::general_purpose::STANDARD.encode(&staged.bytes);
    let script = super::observe::upload_webview_script(
        reference,
        expect,
        &staged.file_name,
        &staged.mime,
        &b64,
    );
    let _ = std::fs::remove_file(&staged.staged_path);
    super::service::recheck_act(browser_id)?;
    super::observe::parse_act(&eval(app, manager, browser_id, script).await?)?;
    Ok((staged.file_name, byte_len, staged.sha256))
}

/// Dispatches trusted native input (`isTrusted === true`): over CDP on a Chromium engine tab,
/// through the platform's own input path on a system webview tab (`trusted_input`). A path a
/// platform cannot serve is refused with a typed `PlatformUnsupported`, never faked with DOM
/// events.
pub async fn native_input<R: tauri::Runtime>(
    app: &AppHandle<R>,
    manager: &BrowserManager,
    browser_id: &str,
    action: &BrowserNativeInputAction,
) -> Result<&'static str, BrowserError> {
    use super::trusted_input::{click_step, Step};
    #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
    if is_engine_tab(browser_id) {
        super::cef_backend::native_input(browser_id, action).await?;
        return Ok("trusted");
    }
    if !cfg!(any(
        target_os = "windows",
        target_os = "macos",
        target_os = "linux"
    )) {
        return Err(BrowserError::PlatformUnsupported(format!(
            "{}; use request_help to hand off to the user",
            super::trusted_input::UNSUPPORTED_REASON
        )));
    }
    let step = match action {
        BrowserNativeInputAction::Key { key } => {
            Step::Key(ferryx_browser_host::browser_input::parse_keypress(key)?)
        }
        BrowserNativeInputAction::Type { text } => {
            // Typing goes wherever the focus is: never into a password field.
            super::service::recheck_act(browser_id)?;
            super::observe::parse_act(
                &eval(
                    app,
                    manager,
                    browser_id,
                    super::observe::focused_credential_check_script().to_string(),
                )
                .await?,
            )?;
            Step::InsertText(text.clone())
        }
        BrowserNativeInputAction::Click { x, y, click_count } => {
            click_step(x.as_f64(), y.as_f64(), *click_count)?
        }
    };
    dispatch_trusted(app, manager, browser_id, step).await?;
    Ok("trusted")
}

pub use super::runtime::DragEnd;

/// The typed refusal of a tool a system webview tab has no equivalent for.
fn system_webview_refusal() -> BrowserError {
    BrowserError::AutomationUnsupported(super::limits::AutomationLimit::SystemWebview)
}

/// Drags from `from` to `to` with trusted pointer input on a Chromium engine tab, HTML5
/// drag-and-drop included. A system webview has no trusted pointer input an agent may drive
/// (synthetic DOM drag events are untrusted and most drop targets ignore them), so it is
/// refused with the typed `system_webview` limit rather than faked.
pub async fn drag(browser_id: &str, from: &DragEnd, to: &DragEnd) -> Result<(), BrowserError> {
    #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
    if is_engine_tab(browser_id) {
        let html5 = super::cdp_automation::drag(browser_id, from, to).await?;
        tracing::debug!(%browser_id, html5, "agent drag dispatched");
        return Ok(());
    }
    let _ = (browser_id, from, to);
    Err(system_webview_refusal())
}

/// The tab's recent requests (`browser.network.list`), redacted; Chromium engine tabs only. A
/// system webview exposes no request log: WKWebView and WebKitGTK have no network observer API
/// for page loads, and WebView2's `WebResourceResponseReceived` is not wired here.
pub async fn network_list(
    browser_id: &str,
    limit: Option<u32>,
    clear: bool,
) -> Result<serde_json::Value, BrowserError> {
    #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
    if is_engine_tab(browser_id) {
        let listing = super::cdp_automation::network_list(
            browser_id,
            limit.map(|limit| limit as usize),
            clear,
        )
        .await?;
        return serde_json::to_value(listing)
            .map_err(|error| BrowserError::Internal(error.to_string()));
    }
    let _ = (browser_id, limit, clear);
    Err(system_webview_refusal())
}

/// One logged response body (`browser.network.body`), capped and redacted; Chromium engine tabs
/// only.
pub async fn network_body(
    browser_id: &str,
    request_id: &str,
    max_bytes: Option<u32>,
) -> Result<serde_json::Value, BrowserError> {
    #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
    if is_engine_tab(browser_id) {
        let body = super::cdp_automation::network_body(
            browser_id,
            request_id,
            max_bytes.map(|max| max as usize),
        )
        .await?;
        return serde_json::to_value(body)
            .map_err(|error| BrowserError::Internal(error.to_string()));
    }
    let _ = (browser_id, request_id, max_bytes);
    Err(system_webview_refusal())
}

pub use super::runtime::ViewportOverride;

/// Emulates a device in a Chromium engine tab. A system webview cannot override its layout
/// viewport or pixel ratio without resizing the pane, so it is refused.
pub async fn viewport_set(
    browser_id: &str,
    viewport: &ViewportOverride,
) -> Result<(), BrowserError> {
    #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
    if is_engine_tab(browser_id) {
        return super::cdp_automation::viewport_set(browser_id, viewport).await;
    }
    let _ = (browser_id, viewport);
    Err(system_webview_refusal())
}

/// Ends a Chromium engine tab's device emulation.
pub async fn viewport_reset(browser_id: &str) -> Result<(), BrowserError> {
    #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
    if is_engine_tab(browser_id) {
        return super::cdp_automation::viewport_reset(browser_id).await;
    }
    let _ = browser_id;
    Err(system_webview_refusal())
}

/// Captures a PNG screenshot to `out_path` with optional `full_page`, element `reference` clip,
/// and temporary `annotated` ref badge overlays.
pub async fn screenshot_with_options<R: tauri::Runtime>(
    app: &AppHandle<R>,
    manager: &Arc<BrowserManager>,
    browser_id: &str,
    out_path: &str,
    full_page: bool,
    reference: Option<String>,
    annotated: bool,
) -> Result<String, IpcError> {
    let state = manager.get_state(browser_id)?;
    super::runtime::recheck_read_grant(&state.url)?;
    if has_agent_controller() {
        let live = query_live_url(app, manager, browser_id, &state.url).await;
        super::runtime::recheck_read_grant(&live)?;
    }
    if !full_page && reference.is_none() && !annotated {
        let saved =
            crate::ipc_browser::screenshot_browser_session(app, manager, browser_id, out_path)
                .await?;
        if has_agent_controller() {
            let post_url = manager
                .get_state(browser_id)
                .map(|s| s.url)
                .unwrap_or_else(|_| state.url.clone());
            let live = query_live_url(app, manager, browser_id, &post_url).await;
            if let Err(err) = super::runtime::recheck_read_grant(&live) {
                let _ = std::fs::remove_file(&saved);
                return Err(err);
            }
        }
        return Ok(saved);
    }
    let target = crate::browser::screenshot::resolve_screenshot_path(out_path)?;
    if let Some(root) = super::authority::agent_screenshot_root() {
        let checked = target.clone();
        ferryx_foundation::blocking::run_blocking(move || {
            ferryx_browser_host::ipc_browser_pure::confine_agent_screenshot(&root, &checked)
        })
        .await?;
    }
    #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
    if is_engine_tab(browser_id) {
        let expect = reference
            .as_deref()
            .map(|r| manager.observed_ref(browser_id, state.generation, r))
            .transpose()?;
        let snapshot = super::cef_backend::capture_with_options(
            browser_id,
            super::cef_backend::CaptureOptions {
                full_page,
                reference,
                expect,
                expected_origin: Some(state.url.clone()),
                annotated,
            },
        )
        .await?;
        if has_agent_controller() {
            let post_url = manager
                .get_state(browser_id)
                .map(|s| s.url)
                .unwrap_or_else(|_| state.url.clone());
            let live = query_live_url(app, manager, browser_id, &post_url).await;
            super::runtime::recheck_read_grant(&live)?;
        }
        let write_target = target.clone();
        ferryx_foundation::blocking::run_blocking(move || {
            super::runtime::write_atomic_output_file(&write_target, &snapshot.bytes)
        })
        .await?;
        return Ok(target.to_string_lossy().to_string());
    }
    let _ = (state, target);
    Err(system_webview_refusal().into())
}

/// Prints a Chromium engine tab to a PDF file (atomically written to `<data>/agent-pdfs/...`
/// when `out_path` is `None`, or to an approved `out_path`).
pub async fn print_to_pdf_file(
    manager: &BrowserManager,
    browser_id: &str,
    out_path: Option<&str>,
    format: Option<&str>,
    landscape: bool,
    print_background: bool,
) -> Result<(String, u64), IpcError> {
    let state = manager.get_state(browser_id)?;
    super::runtime::recheck_read_grant(&state.url)?;
    let out_owned = out_path.map(str::to_string);
    let controller = super::runtime::ADMITTED_CONTROLLER
        .try_with(|id| id.to_string())
        .ok()
        .or_else(|| {
            super::runtime::ACT_FENCE
                .try_with(|fence| fence.controller.to_string())
                .ok()
        });
    let target = ferryx_foundation::blocking::run_blocking(move || {
        super::runtime::resolve_pdf_target_path(out_owned.as_deref(), controller.as_deref())
    })
    .await?;
    #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
    if is_engine_tab(browser_id) {
        if has_agent_controller() {
            let live = super::cef_backend::eval_isolated(browser_id, "location.href")
                .await
                .ok()
                .and_then(|raw| parse_live_url(&raw))
                .unwrap_or_else(|| state.url.clone());
            super::runtime::recheck_read_grant(&live)?;
        }
        let bytes =
            super::cef_backend::print_to_pdf(browser_id, format, landscape, print_background)
                .await?;
        if has_agent_controller() {
            let post_url = manager
                .get_state(browser_id)
                .map(|s| s.url)
                .unwrap_or_else(|_| state.url.clone());
            let live = super::cef_backend::eval_isolated(browser_id, "location.href")
                .await
                .ok()
                .and_then(|raw| parse_live_url(&raw))
                .unwrap_or(post_url);
            super::runtime::recheck_read_grant(&live)?;
        }
        let len = bytes.len() as u64;
        let write_target = target.clone();
        ferryx_foundation::blocking::run_blocking(move || {
            super::runtime::write_atomic_output_file(&write_target, &bytes)
        })
        .await?;
        return Ok((target.to_string_lossy().to_string(), len));
    }
    let _ = (target, format, landscape, print_background);
    Err(system_webview_refusal().into())
}

/// Emulates CSS media type and media features on a Chromium engine tab.
pub async fn emulate_media(
    browser_id: &str,
    media: Option<&str>,
    color_scheme: Option<&str>,
    reduced_motion: Option<&str>,
    reset: bool,
) -> Result<(), BrowserError> {
    #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
    if is_engine_tab(browser_id) {
        return super::cdp_automation::emulate_media(
            browser_id,
            media,
            color_scheme,
            reduced_motion,
            reset,
        )
        .await;
    }
    let _ = (browser_id, media, color_scheme, reduced_motion, reset);
    Err(system_webview_refusal())
}

/// Runs the bounded layout check (`checkLayout`) inside `browser_id` and redacts selectors.
pub async fn check_layout<R: tauri::Runtime>(
    app: &AppHandle<R>,
    manager: &BrowserManager,
    browser_id: &str,
) -> Result<super::protocol::LayoutCheckReport, IpcError> {
    let state = manager.get_state(browser_id)?;
    let isolated = agent_world_isolated(browser_id);
    let raw = eval_agent(
        app,
        manager,
        browser_id,
        super::observe::check_layout_script(isolated),
    )
    .await?;
    let (live_url, mut report) = super::observe::parse_layout_check_with_url(&raw)?;
    super::runtime::recheck_read_grant(live_url.as_deref().unwrap_or(&state.url))?;
    for c in &mut report.overflowing_containers {
        c.selector = super::redact::redact_text(&c.selector).into_owned();
    }
    for s in &mut report.empty_svgs {
        s.selector = super::redact::redact_text(&s.selector).into_owned();
    }
    Ok(report)
}

/// Fills or types a RAM-only controller secret strictly inside an isolated world, enforcing
/// `eval_blocks_vault` and scrubbing any error so the secret never leaks.
#[allow(clippy::too_many_arguments)]
pub async fn secret_fill<R: tauri::Runtime>(
    app: &AppHandle<R>,
    manager: &BrowserManager,
    browser_id: &str,
    generation: u64,
    reference: Option<String>,
    secret_name: &str,
    mode: ferryx_browser_host::browser_cli::SecretFillMode,
    postcondition: Option<crate::browser::model::BrowserWaitCondition>,
) -> Result<crate::browser::model::BrowserActOutcome, IpcError> {
    use ferryx_foundation::ipc_error::IpcErrorCode;

    super::service::recheck_act(browser_id)?;
    let state = manager.get_state(browser_id)?;
    if state.profile_id.is_private() {
        return Err(IpcError::new(
            IpcErrorCode::Custom("BROWSER_CREDENTIAL_BLOCKED".into()),
            "secret fill is disabled on private tabs",
        ));
    }
    super::runtime::check_eval_blocks_secret(&state.url)?;
    if has_agent_controller() {
        let live = if is_engine_tab(browser_id) {
            query_live_url(app, manager, browser_id, &state.url).await
        } else if state.trusted_bridge == crate::browser::TrustedBridgeKind::Isolated {
            if let Some(webview) = app.get_webview(&state.webview_label) {
                match crate::browser::bridge::eval_in_world(webview, "location.href".into()).await {
                    Ok(raw) => parse_live_url(&raw).unwrap_or_else(|| state.url.clone()),
                    Err(_) => state.url.clone(),
                }
            } else {
                state.url.clone()
            }
        } else {
            state.url.clone()
        };
        super::runtime::check_eval_blocks_secret(&live)?;
        super::runtime::recheck_origin_grant(
            &live,
            super::GrantScope::Interact,
            super::ToolId::Act,
        )?;
    }
    let isolated = agent_world_isolated(browser_id);
    let postcondition = postcondition
        .as_ref()
        .map(|condition| super::observe::postcondition_script(condition, isolated))
        .transpose()?;
    let expect = match reference.as_deref() {
        Some(r) => Some(manager.observed_ref(browser_id, generation, r)?),
        None => {
            manager.assert_automation_generation(browser_id, generation)?;
            None
        }
    };
    let controller = super::runtime::secret_controller_key()?;
    let secret = ferryx_browser_host::browser::agent::secrets::SECRET_STORE
        .resolve(&controller, secret_name)
        .ok_or_else(|| {
            IpcError::new(
                IpcErrorCode::Custom("BROWSER_SECRET_NOT_FOUND".into()),
                format!("secret `{secret_name}` not found or expired"),
            )
        })?;
    let already = match &postcondition {
        Some((script, _)) => {
            let raw = eval_agent(app, manager, browser_id, script.clone()).await?;
            super::observe::parse_check(&raw)?
        }
        None => false,
    };

    #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
    let dispatch: Result<(), IpcError> = if is_engine_tab(browser_id) {
        super::cef_backend::secret_fill(
            browser_id,
            reference.as_deref(),
            expect.as_deref(),
            mode,
            secret.as_str(),
        )
        .await
        .map_err(Into::into)
    } else if state.trusted_bridge != crate::browser::TrustedBridgeKind::Isolated {
        Err(IpcError::new(
            IpcErrorCode::UnsupportedCapability,
            "this tab has no isolated script world, so a secret cannot be filled safely",
        ))
    } else if reference.is_some() {
        // On system webview tabs, `observe` refs live in the page world while secrets may only
        // run inside the isolated bridge world; ref-addressed secret fill requires a Chromium tab.
        Err(system_webview_refusal().into())
    } else if mode != ferryx_browser_host::browser_cli::SecretFillMode::Type {
        Err(IpcError::new(
            IpcErrorCode::InvalidArgument,
            "secret fill requires an observed element ref",
        ))
    } else {
        let script = super::observe::secret_type_focused_script(secret.as_str());
        let webview = app
            .get_webview(&state.webview_label)
            .ok_or_else(|| BrowserError::WebviewNotFound(state.webview_label.clone()))?;
        super::service::recheck_act(browser_id)?;
        let raw = crate::browser::bridge::eval_in_world(webview, script.to_string())
            .await
            .map_err(|err| {
                IpcError::new(
                    IpcErrorCode::BrowserAutomationFailed,
                    ferryx_browser_host::browser::agent::secrets::scrub_secret(
                        &err.to_string(),
                        secret.as_str(),
                    ),
                )
            })?;
        super::observe::parse_act(&raw).map_err(|err| {
            IpcError::new(
                IpcErrorCode::BrowserAutomationFailed,
                ferryx_browser_host::browser::agent::secrets::scrub_secret(
                    &err.to_string(),
                    secret.as_str(),
                ),
            )
        })
    };
    #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
    let dispatch: Result<(), IpcError> = {
        let _ = (reference, expect, mode, secret);
        Err(IpcError::new(
            IpcErrorCode::UnsupportedCapability,
            "secret fill requires a desktop isolated script world",
        ))
    };
    dispatch?;

    let applied = match postcondition {
        Some(_) if already => None,
        Some((script, timeout_ms)) => {
            let deadline = ferryx_browser_host::ipc_browser_pure::wait_deadline(
                tokio::time::Instant::now(),
                timeout_ms.map(std::time::Duration::from_millis),
            );
            let interval = std::time::Duration::from_millis(250);
            let mut matched = false;
            loop {
                match eval_agent(app, manager, browser_id, script.clone()).await {
                    Ok(raw) => match super::observe::parse_check(&raw) {
                        Ok(true) => {
                            matched = true;
                            break;
                        }
                        Ok(false) => {}
                        Err(error) => return Err(error.into()),
                    },
                    Err(BrowserError::NotFound(id)) => return Err(BrowserError::NotFound(id).into()),
                    Err(_) => {
                        manager.get_state(browser_id)?;
                    }
                }
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                if remaining.is_zero() {
                    break;
                }
                tokio::time::sleep(interval.min(remaining)).await;
            }
            Some(matched)
        }
        None => None,
    };
    Ok(crate::browser::model::BrowserActOutcome {
        dispatched: true,
        applied,
    })
}

#[cfg(test)]
mod staging_tests {
    use super::*;

    #[test]
    fn bounded_read_refuses_a_source_larger_than_the_cap_without_buffering_it_all() {
        struct Endless(u64);
        impl std::io::Read for Endless {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                self.0 += buf.len() as u64;
                buf.fill(7);
                Ok(buf.len())
            }
        }
        let mut endless = Endless(0);
        assert!(matches!(
            read_bounded(&mut endless, 1024),
            Err(BoundedReadError::TooLarge)
        ));
        assert!(endless.0 <= 1024 + 1 + 8 * 1024, "read {} bytes", endless.0);
        assert_eq!(read_bounded(&mut &b"abc"[..], 3).unwrap(), b"abc");
        assert!(matches!(
            read_bounded(&mut &b"abcd"[..], 3),
            Err(BoundedReadError::TooLarge)
        ));
    }

    #[test]
    fn staging_is_capped_per_tab_and_evicts_the_oldest_file() {
        let dir =
            std::env::temp_dir().join(format!("ferryx-staging-cap-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut map = HashMap::new();
        let paths: Vec<PathBuf> = (0..MAX_STAGED_PER_TAB + 2)
            .map(|i| {
                let path = dir.join(format!("f{i}"));
                std::fs::write(&path, b"x").unwrap();
                register_staged(&mut map, "tab", path.clone(), 1);
                path
            })
            .collect();
        assert_eq!(map["tab"].len(), MAX_STAGED_PER_TAB);
        assert!(
            !paths[0].exists() && !paths[1].exists(),
            "evicted files are removed"
        );
        assert!(
            paths[2..].iter().all(|path| path.exists()),
            "recent files stay for lazy reads"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_multi_input_form_survives_because_the_cap_is_not_a_form_limit() {
        // Five file inputs on one page are five uploads before one submit: none may be evicted.
        let dir =
            std::env::temp_dir().join(format!("ferryx-staging-form-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut map = HashMap::new();
        let paths: Vec<PathBuf> = (0..5)
            .map(|i| {
                let path = dir.join(format!("input{i}"));
                std::fs::write(&path, b"x").unwrap();
                register_staged(&mut map, "tab", path.clone(), 1);
                path
            })
            .collect();
        assert_eq!(map["tab"].len(), 5);
        assert!(
            paths.iter().all(|path| path.exists()),
            "every input of the form is still staged"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn staging_evicts_the_oldest_file_when_the_byte_budget_is_exceeded() {
        let dir = std::env::temp_dir().join(format!(
            "ferryx-staging-bytes-test-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let mut map = HashMap::new();
        let budget = MAX_STAGED_BYTES_PER_TAB;
        let first = dir.join("old");
        std::fs::write(&first, b"x").unwrap();
        register_staged(&mut map, "tab", first.clone(), budget / 2);
        let second = dir.join("kept");
        std::fs::write(&second, b"x").unwrap();
        register_staged(&mut map, "tab", second.clone(), budget / 2 + 1);
        assert!(
            !first.exists(),
            "the oldest entry is evicted to hold the byte budget"
        );
        assert!(second.exists());
        assert_eq!(map["tab"].len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn stage_upload_rejects_non_regular_files() {
        let dir = std::env::temp_dir();
        let error = stage_upload_blocking("tab-not-file", &dir.to_string_lossy()).unwrap_err();
        assert!(error.to_string().contains("not a regular file"), "{error}");
    }
}

#[cfg(all(
    test,
    any(target_os = "windows", target_os = "macos", target_os = "linux")
))]
mod tests {
    use serde_json::json;

    use super::super::fake_cdp::{evaluated, world, FakeCdp, Reply};
    use super::*;
    use crate::browser::model::CreateBrowserRequest;
    use ferryx_foundation::ipc_error::IpcErrorCode;

    /// A system webview tab (WKWebView, WebView2, WebKitGTK) is driven by JS eval only: it has no
    /// DevTools pipe, so each CDP-only tool is refused with the typed `system_webview` limit on
    /// the first poll (no engine call, no timeout to wait out) and never shimmed.
    #[test]
    fn system_webview_tabs_refuse_cdp_only_tools_without_waiting() {
        use futures_util::FutureExt;
        let tab = "system-webview-tab";
        assert!(!is_engine_tab(tab));
        let refusal = Some(Err(system_webview_refusal()));
        let point = |x| DragEnd::Point { x, y: 1.0 };
        assert_eq!(drag(tab, &point(1.0), &point(2.0)).now_or_never(), refusal);
        let viewport = ViewportOverride {
            width: 390,
            height: 844,
            device_scale_factor: None,
            mobile: true,
            touch: true,
            user_agent: None,
        };
        assert_eq!(viewport_set(tab, &viewport).now_or_never(), refusal);
        assert_eq!(viewport_reset(tab).now_or_never(), refusal);
        let listed = network_list(tab, None, false).now_or_never();
        assert_eq!(listed.map(|r| r.map(|_| ())), refusal);
        let body = network_body(tab, "r1", None).now_or_never();
        assert_eq!(body.map(|r| r.map(|_| ())), refusal);

        let ipc = IpcError::from(system_webview_refusal());
        assert_eq!(ipc.code, IpcErrorCode::Unsupported);
        assert_eq!(ipc.details, Some(json!({ "reason": "system_webview" })));
    }

    const SAVE: &str = "button\nbutton\nSave";

    fn mock_app() -> tauri::App<tauri::test::MockRuntime> {
        tauri::test::mock_builder()
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .expect("mock app")
    }

    /// A browser session whose id is `browser_id` (the stand-in engine's tab when it serves one).
    fn session(manager: &BrowserManager, browser_id: &str) -> crate::browser::BrowserState {
        manager
            .register_session(CreateBrowserRequest {
                browser_id: Some(browser_id.into()),
                workspace_id: None,
                worktree_path: None,
                url: "https://fixture.test/form".into(),
                profile: None,
                zoom_factor: None,
                bounds: None,
                visible: Some(true),
            })
            .expect("register session")
    }

    #[tokio::test]
    async fn engine_tabs_take_the_cdp_path_and_webview_tabs_their_webview() {
        let app = mock_app();
        let manager = Arc::new(BrowserManager::new());
        let cdp = FakeCdp::start("page-seam", |method, params| {
            world(method, 11).unwrap_or_else(|| match params.get("contextId") {
                Some(_) => evaluated(json!({ "ok": true })),
                None => Reply::Ok(json!({ "result": { "type": "number", "value": 2 } })),
            })
        });
        assert!(crate::browser::cef_engine::set_visible(&cdp.tab, true));
        session(&manager, &cdp.tab);
        let webview_tab = session(&manager, "page-seam-webview");

        assert!(is_engine_tab(&cdp.tab));
        assert!(agent_world_isolated(&cdp.tab));
        assert!(!is_engine_tab(&webview_tab.browser_id));
        assert!(!agent_world_isolated(&webview_tab.browser_id));

        assert_eq!(
            eval(app.handle(), &manager, &cdp.tab, "1 + 1".into())
                .await
                .unwrap(),
            "2"
        );
        assert_eq!(
            eval_agent(app.handle(), &manager, &cdp.tab, "x".into())
                .await
                .unwrap(),
            r#"{"ok":true}"#
        );
        assert_eq!(
            cdp.methods(),
            [
                "Runtime.evaluate",
                "Page.getFrameTree",
                "Page.createIsolatedWorld",
                "Runtime.evaluate"
            ]
        );
        assert!(cdp.calls()[0].1.get("contextId").is_none());
        assert_eq!(cdp.calls()[3].1["contextId"], 11);

        // The webview tab never reaches the engine; with no webview it says so.
        let label = webview_tab.webview_label.clone();
        for result in [
            eval(app.handle(), &manager, &webview_tab.browser_id, "1".into()).await,
            eval_agent(app.handle(), &manager, &webview_tab.browser_id, "1".into()).await,
            act_element(
                app.handle(),
                &manager,
                &webview_tab.browser_id,
                &BrowserAutomationAction::Click {
                    reference: "d1.1".into(),
                },
                SAVE,
            )
            .await
            .map(|()| String::new()),
        ] {
            assert_eq!(result, Err(BrowserError::WebviewNotFound(label.clone())));
        }
        let keypress = BrowserAutomationAction::Keypress {
            key: "Enter".into(),
        };
        assert!(!trusted_act(&webview_tab.browser_id, &keypress)
            .await
            .unwrap());
        assert!(trusted_act(&cdp.tab, &keypress).await.unwrap());
        assert_eq!(
            cdp.methods()
                .iter()
                .filter(|method| *method == "Input.dispatchKeyEvent")
                .count(),
            2
        );
        assert_eq!(cdp.expressions().len(), 2);

        // A tab neither engine knows.
        assert_eq!(
            eval(app.handle(), &manager, "page-seam-missing", "1".into()).await,
            Err(BrowserError::NotFound("page-seam-missing".into()))
        );
    }

    #[tokio::test]
    async fn capture_of_an_engine_tab_is_a_cdp_screenshot() {
        use base64::Engine as _;
        let app = mock_app();
        let manager = Arc::new(BrowserManager::new());
        let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
        png.extend_from_slice(&320u32.to_be_bytes());
        png.extend_from_slice(&200u32.to_be_bytes());
        let data = base64::engine::general_purpose::STANDARD.encode(&png);
        let cdp = FakeCdp::start("page-capture", move |_, _| {
            Reply::Ok(json!({ "data": data }))
        });
        session(&manager, &cdp.tab);
        assert!(crate::browser::cef_engine::set_visible(&cdp.tab, true));
        let snapshot = capture(app.handle(), &manager, &cdp.tab, SnapshotOptions::png())
            .await
            .unwrap();
        assert_eq!(
            (snapshot.width, snapshot.height, snapshot.bytes),
            (320, 200, png)
        );
        assert_eq!(cdp.methods(), ["Page.captureScreenshot"]);

        let missing = capture(
            app.handle(),
            &manager,
            "page-capture-missing",
            SnapshotOptions::png(),
        )
        .await
        .expect_err("unknown tab");
        assert_eq!(missing.code, IpcErrorCode::BrowserNotFound);
    }

    #[tokio::test]
    async fn upload_staging_snapshots_file_hash_and_cleans_up_on_tab_close() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file_path = dir.path().join("sample.txt");
        let payload = b"ferryx-upload-verification-bytes";
        std::fs::write(&file_path, payload).expect("write fixture");

        let staged = stage_upload_blocking("tab-stage-test", file_path.to_str().unwrap())
            .expect("valid file stages");
        assert_eq!(staged.file_name, "sample.txt");
        assert_eq!(staged.mime, "text/plain");
        assert_eq!(staged.bytes, payload);
        assert_eq!(staged.sha256, sha256_hex(payload));
        assert!(staged.staged_path.exists());

        cleanup_upload_staging("tab-stage-test");
        assert!(
            !staged.staged_path.exists(),
            "owned staging file must be deleted on cleanup"
        );

        let dir_err = stage_upload_blocking("tab-stage-test", dir.path().to_str().unwrap())
            .expect_err("directory must be refused");
        assert!(matches!(dir_err, BrowserError::AutomationFailed(_)));
    }

    #[tokio::test]
    async fn native_input_on_a_webview_tab_takes_the_platform_path_and_validates_first() {
        let app = mock_app();
        let manager = Arc::new(BrowserManager::new());
        // An unknown tab is refused before anything is dispatched.
        let err = native_input(
            app.handle(),
            &manager,
            "no-such-tab",
            &BrowserNativeInputAction::Key { key: "Tab".into() },
        )
        .await
        .expect_err("an unknown tab");
        assert!(matches!(err, BrowserError::NotFound(_)), "{err:?}");
        // A bad click or key is refused before the webview is looked up.
        session(&manager, "webview-tab");
        let bad_click = BrowserNativeInputAction::Click {
            x: serde_json::Number::from(-1),
            y: serde_json::Number::from(1),
            click_count: None,
        };
        let err = native_input(app.handle(), &manager, "webview-tab", &bad_click)
            .await
            .expect_err("negative x");
        assert!(matches!(err, BrowserError::AutomationFailed(_)), "{err:?}");
        let err = native_input(
            app.handle(),
            &manager,
            "webview-tab",
            &BrowserNativeInputAction::Key {
                key: "Ctrl+".into(),
            },
        )
        .await
        .expect_err("no base key");
        assert!(matches!(err, BrowserError::AutomationFailed(_)), "{err:?}");
        // A valid step reaches the webview lookup (the mock app has no native webview).
        let err = native_input(
            app.handle(),
            &manager,
            "webview-tab",
            &BrowserNativeInputAction::Key { key: "Tab".into() },
        )
        .await
        .expect_err("the mock app has no webview");
        assert!(matches!(err, BrowserError::WebviewNotFound(_)), "{err:?}");
    }

    /// System-webview column: a tab the engine does not serve has no DevTools pipe, so each
    /// CDP-only row answers the typed `system_webview` refusal on the first poll
    /// (`now_or_never` - no engine call, no timeout to wait out).
    #[test]
    fn a_system_webview_answers_its_gap_rows_with_system_webview_without_waiting() {
        use super::super::limits::AutomationLimit;
        use futures_util::FutureExt;

        let assert_system_webview_refusal = |result: Result<(), BrowserError>| {
            let Err(BrowserError::AutomationUnsupported(actual)) = result else {
                panic!("expected AutomationUnsupported(system_webview), got {result:?}");
            };
            assert_eq!(actual, AutomationLimit::SystemWebview);
            let ipc = IpcError::from(BrowserError::AutomationUnsupported(actual));
            assert_eq!(ipc.code, IpcErrorCode::Unsupported);
            assert_eq!(
                ipc.details,
                Some(serde_json::json!({ "reason": AutomationLimit::SystemWebview.as_token() }))
            );
        };

        let tab = "matrix-system-webview-tab";
        assert!(!is_engine_tab(tab));
        let point = |x| DragEnd::Point { x, y: 1.0 };

        assert_eq!(
            drag(tab, &point(1.0), &point(2.0))
                .now_or_never()
                .map(|result| result.map_err(|_| ())),
            Some(Err(()))
        );
        assert_system_webview_refusal(
            drag(tab, &point(1.0), &point(2.0))
                .now_or_never()
                .expect("drag resolves on the first poll"),
        );
        let viewport = ViewportOverride {
            width: 390,
            height: 844,
            device_scale_factor: None,
            mobile: true,
            touch: true,
            user_agent: None,
        };
        assert_system_webview_refusal(
            viewport_set(tab, &viewport)
                .now_or_never()
                .expect("viewport_set resolves on the first poll"),
        );
        assert_system_webview_refusal(
            viewport_reset(tab)
                .now_or_never()
                .expect("viewport_reset resolves on the first poll"),
        );
        for result in [
            network_list(tab, None, false)
                .now_or_never()
                .expect("network_list resolves on the first poll")
                .map(|_| ()),
            network_body(tab, "r1", None)
                .now_or_never()
                .expect("network_body resolves on the first poll")
                .map(|_| ()),
        ] {
            assert_system_webview_refusal(result);
        }
    }

    #[tokio::test]
    async fn secret_fill_refuses_private_tab_and_returns_typed_secret_not_found() {
        let app = mock_app();
        let manager = Arc::new(BrowserManager::new());

        let priv_state = manager
            .register_session(CreateBrowserRequest {
                browser_id: Some("page-secret-priv".into()),
                workspace_id: None,
                worktree_path: None,
                url: "https://fixture.test/login".into(),
                profile: Some(crate::browser::BrowserProfileId::Private),
                zoom_factor: None,
                bounds: None,
                visible: Some(true),
            })
            .expect("register private session");
        let priv_err = secret_fill(
            app.handle(),
            &manager,
            &priv_state.browser_id,
            priv_state.generation,
            None,
            "api_key",
            ferryx_browser_host::browser_cli::SecretFillMode::Type,
            None,
        )
        .await
        .expect_err("private tab must refuse secret_fill");
        assert_eq!(
            priv_err.code,
            IpcErrorCode::Custom("BROWSER_CREDENTIAL_BLOCKED".into())
        );

        let pub_state = session(&manager, "page-secret-pub");
        let missing_err = secret_fill(
            app.handle(),
            &manager,
            &pub_state.browser_id,
            pub_state.generation,
            None,
            "missing_secret_xyz",
            ferryx_browser_host::browser_cli::SecretFillMode::Type,
            None,
        )
        .await
        .expect_err("missing secret must return BROWSER_SECRET_NOT_FOUND");
        assert_eq!(
            missing_err.code,
            IpcErrorCode::Custom("BROWSER_SECRET_NOT_FOUND".into())
        );
    }

    #[tokio::test]
    async fn observe_and_check_layout_recheck_live_origin_grant() {
        use super::super::runtime::{with_state_for_test, ADMITTED_CONTROLLER};
        use super::super::{ApprovalResolution, ControllerId, GrantScope};
        use std::time::Instant;

        const SECRET: &str = "0123456789abcdef0123456789abcdef0123456789abcdef";
        let app = mock_app();
        let manager = Arc::new(BrowserManager::new());
        let cdp = FakeCdp::start("page-live-origin", |method, params| {
            world(method, 42).unwrap_or_else(|| {
                let expr = params["expression"].as_str().unwrap_or_default();
                if expr.contains(r#""op":"checkLayout""#) {
                    evaluated(json!({
                        "ok": true,
                        "url": "https://ungranted.test/secret",
                        "overflowX": false,
                        "overflowingContainers": [],
                        "emptySvgs": [],
                        "truncated": false,
                    }))
                } else {
                    evaluated(json!({
                        "ok": true,
                        "url": "https://ungranted.test/secret",
                        "title": "Redirected",
                        "elements": [],
                        "truncated": false,
                        "frames": [],
                    }))
                }
            })
        });
        session(&manager, &cdp.tab);

        let controller = with_state_for_test(|state| {
            let now = Instant::now();
            let id = ControllerId::generate();
            let p = state
                .request_pairing(id, "page-origin-qa", SECRET, now)
                .unwrap();
            state
                .resolve(p, ApprovalResolution::ApproveOnce, now)
                .unwrap();
            let g = state
                .request_origin_grant(id, "https://fixture.test", &[GrantScope::Read], now)
                .unwrap();
            state
                .resolve(g, ApprovalResolution::ApproveOnce, now)
                .unwrap();
            id
        });

        let obs_err = ADMITTED_CONTROLLER
            .scope(
                controller,
                browser_elements_snapshot_with_options(
                    app.handle(),
                    &manager,
                    cdp.tab.clone(),
                    false,
                    None,
                    None,
                    false,
                ),
            )
            .await
            .expect_err("redirected observe must fail recheck_read_grant");
        assert_eq!(
            obs_err.code,
            IpcErrorCode::from_code_str(super::super::BROWSER_FORBIDDEN)
        );

        let layout_err = ADMITTED_CONTROLLER
            .scope(
                controller,
                check_layout(app.handle(), &manager, &cdp.tab),
            )
            .await
            .expect_err("redirected check_layout must fail recheck_read_grant");
        assert_eq!(
            layout_err.code,
            IpcErrorCode::from_code_str(super::super::BROWSER_FORBIDDEN)
        );
    }

    #[tokio::test]
    async fn secret_fill_rechecks_live_origin_grant_and_eval_block() {
        use super::super::runtime::{with_state_for_test, ADMITTED_CONTROLLER};
        use super::super::{ApprovalResolution, ControllerId, GrantScope};
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::Instant;

        const SECRET: &str = "0123456789abcdef0123456789abcdef0123456789abcdef";
        let app = mock_app();
        let manager = Arc::new(BrowserManager::new());
        let live_url = Arc::new(parking_lot::Mutex::new(
            "https://ungranted-secret.test/form".to_string(),
        ));
        let injected = Arc::new(AtomicBool::new(false));
        let live_url_ref = Arc::clone(&live_url);
        let injected_ref = Arc::clone(&injected);

        let cdp = FakeCdp::start("page-secret-live-url", move |method, params| {
            world(method, 53).unwrap_or_else(|| {
                let expr = params["expression"].as_str().unwrap_or_default();
                if expr == "location.href" {
                    let url = live_url_ref.lock().clone();
                    Reply::Ok(json!({ "result": { "type": "string", "value": url } }))
                } else {
                    injected_ref.store(true, Ordering::SeqCst);
                    evaluated(json!({ "ok": true }))
                }
            })
        });
        let tab = session(&manager, &cdp.tab);

        let controller = with_state_for_test(|state| {
            let now = Instant::now();
            let id = ControllerId::generate();
            let p = state
                .request_pairing(id, "page-secret-live-qa", SECRET, now)
                .unwrap();
            state
                .resolve(p, ApprovalResolution::ApproveOnce, now)
                .unwrap();
            let g1 = state
                .request_origin_grant(id, "https://fixture.test", &[GrantScope::Interact], now)
                .unwrap();
            state
                .resolve(g1, ApprovalResolution::ApproveOnce, now)
                .unwrap();
            let g2 = state
                .request_origin_grant(
                    id,
                    "https://eval-held.test",
                    &[GrantScope::Interact, GrantScope::Eval],
                    now,
                )
                .unwrap();
            state
                .resolve(g2, ApprovalResolution::ApproveOnce, now)
                .unwrap();
            id
        });
        let secret_name = format!("sec_{}", uuid::Uuid::new_v4().simple());
        ferryx_browser_host::browser::agent::secrets::SECRET_STORE
            .set(
                &controller.to_string(),
                &secret_name,
                zeroize::Zeroizing::new("top-secret-token".to_string()),
            )
            .expect("store secret");

        // 1. Live URL redirected to an ungranted origin -> BROWSER_FORBIDDEN before injection.
        let err = ADMITTED_CONTROLLER
            .scope(
                controller,
                secret_fill(
                    app.handle(),
                    &manager,
                    &tab.browser_id,
                    tab.generation,
                    None,
                    &secret_name,
                    ferryx_browser_host::browser_cli::SecretFillMode::Type,
                    None,
                ),
            )
            .await
            .expect_err("redirected ungranted origin must refuse secret_fill");
        assert_eq!(
            err.code,
            IpcErrorCode::from_code_str(super::super::BROWSER_FORBIDDEN)
        );
        assert!(!injected.load(Ordering::SeqCst));

        // 2. Live URL redirected to an origin where controller holds Eval -> BROWSER_CREDENTIAL_BLOCKED.
        *live_url.lock() = "https://eval-held.test/login".to_string();
        let eval_err = ADMITTED_CONTROLLER
            .scope(
                controller,
                secret_fill(
                    app.handle(),
                    &manager,
                    &tab.browser_id,
                    tab.generation,
                    None,
                    &secret_name,
                    ferryx_browser_host::browser_cli::SecretFillMode::Type,
                    None,
                ),
            )
            .await
            .expect_err("eval-granted live origin must block secret_fill");
        assert_eq!(
            eval_err.code,
            IpcErrorCode::Custom("BROWSER_CREDENTIAL_BLOCKED".into())
        );
        assert!(!injected.load(Ordering::SeqCst));

        ferryx_browser_host::browser::agent::secrets::SECRET_STORE
            .clear(&controller.to_string(), Some(&secret_name));
    }
}
