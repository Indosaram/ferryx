//! Codec fallback for Chromium engine tabs.
//!
//! The Chromium engine Ferryx ships is an open-source build: it has no proprietary codecs (H.264,
//! AAC) and no Widevine CDM, while the system webview plays both through the platform. When a
//! Chromium tab cannot play a page's media, its pane offers to open the page in the system
//! engine, and that choice is kept per site so the next tab for it opens there directly.
//!
//! Detection: at open, an engine tab gets a page-world probe ([`MEDIA_PROBE_SCRIPT`]) and the
//! [`MEDIA_FALLBACK_BINDING`] it reports through. It reports `decode` when a media element fails
//! with `MEDIA_ERR_DECODE` (3) or `MEDIA_ERR_SRC_NOT_SUPPORTED` (4, what an H.264/AAC source
//! gives this build), or when its last `<source>` fails, and `drm` when
//! `navigator.requestMediaKeySystemAccess` is refused. The probe is armed only after the engine
//! reports the tab, by which time a tab's first page may already have failed its media, so on
//! install it also checks the media elements already in the document. The engine forwards only
//! that binding's calls. A page can call the binding itself; all it gets is the offer, which the
//! user answers. An engine that predates forwarded events gets no probe and so never shows the
//! offer.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub use ferryx_browser_engine_protocol::MEDIA_FALLBACK_BINDING;

use super::model::BrowserEngine;

/// Emitted to the app chrome with a [`BrowserMediaUnsupported`] payload.
pub const BROWSER_MEDIA_UNSUPPORTED_EVENT: &str = "browser_media_unsupported";

/// Emitted (empty payload) when the per-site engine choices change, so Settings re-reads them.
pub const BROWSER_SITE_ENGINES_CHANGED_EVENT: &str = "browser_site_engines_changed";

/// The per-site engine choices, in the app data directory.
pub const SITE_ENGINES_FILE: &str = "browser-site-engines.json";

/// Why a Chromium tab could not play the page's media.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum MediaUnsupportedKind {
    /// A codec this engine build lacks (H.264, AAC, ...).
    Decode,
    /// A refused DRM key system (Widevine).
    Drm,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserMediaUnsupported {
    pub browser_id: String,
    pub kind: MediaUnsupportedKind,
}

/// The page-world probe, run on every new document of an engine tab and once on the current
/// one. It reports each kind at most once per document.
pub const MEDIA_PROBE_SCRIPT: &str = r#"(() => {
  const send = globalThis.ferryxMediaUnsupported;
  if (typeof send !== 'function' || globalThis.__ferryxMediaProbe) return;
  Object.defineProperty(globalThis, '__ferryxMediaProbe', { value: true });
  const sent = new Set();
  const report = (kind) => {
    if (sent.has(kind)) return;
    sent.add(kind);
    try { send.call(globalThis, kind); } catch (_) {}
  };
  const failed = (media) => {
    const code = media.error && media.error.code;
    return code === 3 || code === 4 || media.networkState === 3;
  };
  // Sources are tried in order and the first playable one ends the search, so an error on the
  // last <source> means none of them could play.
  const lastSource = (source, media) => {
    const sources = media.querySelectorAll(':scope > source');
    return sources[sources.length - 1] === source;
  };
  document.addEventListener('error', (event) => {
    const target = event.target;
    if (target instanceof HTMLMediaElement) {
      if (failed(target)) report('decode');
    } else if (target instanceof HTMLSourceElement && target.parentElement instanceof HTMLMediaElement) {
      if (lastSource(target, target.parentElement) || failed(target.parentElement)) report('decode');
    }
  }, true);
  // Media that failed before the probe was installed (a tab's first page loads while it is armed).
  for (const media of document.querySelectorAll('video, audio')) {
    if (failed(media)) { report('decode'); break; }
  }
  const request = navigator.requestMediaKeySystemAccess;
  if (typeof request === 'function') {
    navigator.requestMediaKeySystemAccess = function (...args) {
      return request.apply(this, args).catch((error) => { report('drm'); throw error; });
    };
  }
})()"#;

/// Reads a forwarded `Runtime.bindingCalled`: the probe's binding with a known kind, nothing
/// else.
pub fn parse_binding_call(params: &Value) -> Option<MediaUnsupportedKind> {
    if params.get("name")?.as_str()? != MEDIA_FALLBACK_BINDING {
        return None;
    }
    match params.get("payload")?.as_str()? {
        "decode" => Some(MediaUnsupportedKind::Decode),
        "drm" => Some(MediaUnsupportedKind::Drm),
        _ => None,
    }
}

/// The key a page's engine choice is kept under: its host, for http(s) pages only.
pub fn site_key(url: &str) -> Option<String> {
    let url = url::Url::parse(url).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    url.host_str().map(str::to_ascii_lowercase)
}

#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
struct SiteEngines {
    #[serde(default)]
    sites: BTreeMap<String, BrowserEngine>,
}

/// Reads the store; a missing file is empty, an unreadable one is logged and read as empty.
fn load(path: &Path) -> SiteEngines {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|error| {
            tracing::warn!(path = %path.display(), %error, "the per-site engine choices are unreadable");
            SiteEngines::default()
        }),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => SiteEngines::default(),
        Err(error) => {
            tracing::warn!(path = %path.display(), %error, "the per-site engine choices could not be read");
            SiteEngines::default()
        }
    }
}

/// Writes the store through a temporary file, so a crash never leaves half a file.
fn save(path: &Path, engines: &SiteEngines) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let bytes = serde_json::to_vec_pretty(engines).map_err(std::io::Error::other)?;
    let temporary = path.with_extension("json.tmp");
    std::fs::write(&temporary, bytes)?;
    std::fs::rename(&temporary, path)
}

/// The store as last read or written, with the file it came from.
static STORE: LazyLock<Mutex<Option<(PathBuf, SiteEngines)>>> = LazyLock::new(Default::default);

/// The engine chosen for `url`'s site in the store at `path` (blocking: reads the file once).
pub fn site_engine_at(path: &Path, url: &str) -> Option<BrowserEngine> {
    let key = site_key(url)?;
    let mut store = STORE.lock();
    if store.as_ref().is_none_or(|(loaded, _)| loaded != path) {
        *store = Some((path.to_path_buf(), load(path)));
    }
    store
        .as_ref()
        .and_then(|(_, engines)| engines.sites.get(&key).copied())
}

/// Keeps `engine` for `url`'s site in the store at `path` (`None` forgets the choice).
/// Blocking: writes the file.
pub fn set_site_engine_at(
    path: &Path,
    url: &str,
    engine: Option<BrowserEngine>,
) -> Result<(), String> {
    let key = site_key(url).ok_or_else(|| format!("{url} is not an http(s) page"))?;
    let mut store = STORE.lock();
    let mut engines = match store.take() {
        Some((loaded, engines)) if loaded == path => engines,
        _ => load(path),
    };
    match engine {
        Some(engine) => engines.sites.insert(key, engine),
        None => engines.sites.remove(&key),
    };
    let saved = save(path, &engines).map_err(|error| error.to_string());
    *store = Some((path.to_path_buf(), engines));
    saved
}

fn store_path<R: tauri::Runtime>(app: &tauri::AppHandle<R>) -> Result<PathBuf, String> {
    super::data_paths::app_data_root(app).map(|root| root.join(SITE_ENGINES_FILE))
}

/// The engine the user chose for `url`'s site, if any.
pub async fn site_engine<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    url: &str,
) -> Option<BrowserEngine> {
    let path = store_path(app).ok()?;
    let url = url.to_string();
    crate::ipc::run_blocking(move || Ok(site_engine_at(&path, &url)))
        .await
        .ok()
        .flatten()
}

/// Keeps `engine` for `url`'s site (`None` forgets the choice).
pub async fn set_site_engine<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    url: &str,
    engine: Option<BrowserEngine>,
) -> Result<(), crate::ipc::error::IpcError> {
    use crate::ipc::error::{IpcError, IpcErrorCode};
    let path =
        store_path(app).map_err(|error| IpcError::new(IpcErrorCode::InternalError, error))?;
    let url = url.to_string();
    crate::ipc::run_blocking(move || {
        set_site_engine_at(&path, &url, engine)
            .map_err(|error| IpcError::new(IpcErrorCode::InvalidArgument, error))
    })
    .await?;
    // Settings lists the kept choices; it re-reads them on this event (pin, unpin, re-pin).
    use tauri::Emitter;
    let _ = app.emit(BROWSER_SITE_ENGINES_CHANGED_EVENT, serde_json::json!({}));
    Ok(())
}

/// Engines the user chose for single tabs from the pane's engine menu, for the rest of the run.
static TAB_ENGINES: LazyLock<Mutex<std::collections::HashMap<String, BrowserEngine>>> =
    LazyLock::new(Default::default);

/// The engine the user chose for this tab alone, if any.
pub fn tab_engine(browser_id: &str) -> Option<BrowserEngine> {
    TAB_ENGINES.lock().get(browser_id).copied()
}

/// Keeps `engine` for this tab alone (`None` forgets the choice).
pub fn set_tab_engine(browser_id: &str, engine: Option<BrowserEngine>) {
    let mut tabs = TAB_ENGINES.lock();
    match engine {
        Some(engine) => tabs.insert(browser_id.to_string(), engine),
        None => tabs.remove(browser_id),
    };
}

/// The engine the user chose for a tab opening `url`: its own choice first, then its site's.
pub async fn chosen_engine<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    browser_id: Option<&str>,
    url: &str,
) -> Option<BrowserEngine> {
    match browser_id.and_then(tab_engine) {
        Some(engine) => Some(engine),
        None => site_engine(app, url).await,
    }
}

/// Every site the user pinned to an engine, in stable (host) order, for Settings to list.
pub async fn site_engines<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
) -> Result<Vec<(String, BrowserEngine)>, crate::ipc::error::IpcError> {
    use crate::ipc::error::{IpcError, IpcErrorCode};
    let path =
        store_path(app).map_err(|error| IpcError::new(IpcErrorCode::InternalError, error))?;
    crate::ipc::run_blocking(move || {
        let engines = load(&path);
        Ok(engines.sites.into_iter().collect())
    })
    .await
}

/// Installs the probe and its binding in an engine tab. An engine that does not forward events
/// gets nothing (it could never deliver a report).
#[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
pub async fn arm_engine_tab(browser_id: &str) {
    use serde_json::json;
    if !super::cef_engine::tab_engine_supports(
        browser_id,
        ferryx_browser_engine_protocol::FEATURE_CDP_EVENTS,
    ) {
        return;
    }
    let calls = [
        (
            "Runtime.addBinding",
            json!({ "name": MEDIA_FALLBACK_BINDING }),
        ),
        (
            "Page.addScriptToEvaluateOnNewDocument",
            json!({ "source": MEDIA_PROBE_SCRIPT }),
        ),
        // The document already loading: no user gesture is claimed, unlike an agent script.
        (
            "Runtime.evaluate",
            json!({ "expression": MEDIA_PROBE_SCRIPT }),
        ),
    ];
    for (method, params) in calls {
        if let Err(error) = super::cef_engine::devtools(
            browser_id,
            method,
            params,
            std::time::Duration::from_secs(5),
        )
        .await
        {
            tracing::debug!(%browser_id, method, %error, "the media probe was not installed");
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_the_probe_binding_with_a_known_kind_is_read() {
        let call = |name: &str, payload: &str| json!({ "name": name, "payload": payload, "executionContextId": 3 });
        assert_eq!(
            parse_binding_call(&call(MEDIA_FALLBACK_BINDING, "decode")),
            Some(MediaUnsupportedKind::Decode)
        );
        assert_eq!(
            parse_binding_call(&call(MEDIA_FALLBACK_BINDING, "drm")),
            Some(MediaUnsupportedKind::Drm)
        );
        assert_eq!(
            parse_binding_call(&call(MEDIA_FALLBACK_BINDING, "everything")),
            None
        );
        assert_eq!(parse_binding_call(&call("__ferryxVault", "decode")), None);
        assert!(MEDIA_PROBE_SCRIPT.contains(&format!("globalThis.{MEDIA_FALLBACK_BINDING}")));
    }

    #[test]
    fn sites_are_keyed_by_http_host() {
        assert_eq!(
            site_key("https://WWW.Example.com/watch?v=1").as_deref(),
            Some("www.example.com")
        );
        assert_eq!(
            site_key("http://127.0.0.1:8080/").as_deref(),
            Some("127.0.0.1")
        );
        assert_eq!(site_key("file:///tmp/a.html"), None);
        assert_eq!(site_key("about:blank"), None);
    }

    #[test]
    fn a_site_choice_is_kept_on_disk_and_can_be_forgotten() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join(SITE_ENGINES_FILE);
        assert_eq!(site_engine_at(&path, "https://video.test/a"), None);
        set_site_engine_at(&path, "https://video.test/a", Some(BrowserEngine::System))
            .expect("saved");
        assert_eq!(
            site_engine_at(&path, "https://video.test/other"),
            Some(BrowserEngine::System)
        );
        // A fresh read of the file sees the same choice.
        assert_eq!(
            load(&path).sites.get("video.test"),
            Some(&BrowserEngine::System)
        );
        set_site_engine_at(&path, "https://video.test/", None).expect("forgotten");
        assert_eq!(site_engine_at(&path, "https://video.test/a"), None);
        assert!(set_site_engine_at(&path, "file:///x", Some(BrowserEngine::System)).is_err());
    }

    #[test]
    fn a_tab_choice_outranks_its_site_and_can_be_forgotten() {
        use tauri::async_runtime::block_on;
        let app = tauri::test::mock_app();
        set_tab_engine("tab-choice-a", Some(BrowserEngine::Chromium));
        let chosen = block_on(chosen_engine(
            app.handle(),
            Some("tab-choice-a"),
            "https://t.test/",
        ));
        assert_eq!(chosen, Some(BrowserEngine::Chromium));
        set_tab_engine("tab-choice-a", Some(BrowserEngine::System));
        assert_eq!(tab_engine("tab-choice-a"), Some(BrowserEngine::System));
        // Another tab of the same site is not moved by this tab's choice.
        assert_eq!(tab_engine("tab-choice-b"), None);
        set_tab_engine("tab-choice-a", None);
        assert_eq!(tab_engine("tab-choice-a"), None);
    }

    #[test]
    fn an_unreadable_store_reads_as_empty() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join(SITE_ENGINES_FILE);
        std::fs::write(&path, b"{not json").expect("written");
        assert_eq!(load(&path), SiteEngines::default());
    }

    #[test]
    fn pinned_sites_are_listed_in_host_order_with_their_engine() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join(SITE_ENGINES_FILE);
        set_site_engine_at(&path, "https://zulu.test/", Some(BrowserEngine::System))
            .expect("saved");
        set_site_engine_at(&path, "https://alpha.test/", Some(BrowserEngine::System))
            .expect("saved");
        // A pre-existing Chromium pin (an older shape or a future reverse pin) survives and lists.
        set_site_engine_at(&path, "https://mid.test/", Some(BrowserEngine::Chromium))
            .expect("saved");
        let listed: Vec<(String, BrowserEngine)> = load(&path).sites.into_iter().collect();
        assert_eq!(
            listed,
            vec![
                ("alpha.test".to_string(), BrowserEngine::System),
                ("mid.test".to_string(), BrowserEngine::Chromium),
                ("zulu.test".to_string(), BrowserEngine::System),
            ]
        );
        // Forgetting one keeps the others; re-pinning it puts it back (cancel/resume).
        set_site_engine_at(&path, "https://mid.test/", None).expect("forgotten");
        assert_eq!(load(&path).sites.len(), 2);
        set_site_engine_at(&path, "https://mid.test/", Some(BrowserEngine::System))
            .expect("re-pinned");
        assert_eq!(load(&path).sites.len(), 3);
    }
}
