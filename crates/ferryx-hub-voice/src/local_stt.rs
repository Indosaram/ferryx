//! Local speech-to-text settings, whisper.cpp CLI runner, and GGML model management.
//!
//! Pure Rust, zero extra dependencies, cross-platform (macOS, Windows, Linux).
//! HTTP model downloads compile behind `#[cfg(feature = "hub-voice")]`.

use std::collections::{BTreeMap, HashSet};
use std::ffi::OsStr;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde::{Deserialize, Serialize};

pub const ENV_STT_ENGINE: &str = "FERRYX_STT_ENGINE";
pub const ENV_STT_LOCALE: &str = "FERRYX_STT_LOCALE";
pub const ENV_WHISPER_CLI_PATH: &str = "FERRYX_WHISPER_CLI_PATH";
pub const ENV_WHISPER_MODEL: &str = "FERRYX_WHISPER_MODEL";
pub const ENV_STT_BASE_URL: &str = "OMON_STT_BASE_URL";
pub const DEFAULT_WHISPER_MODEL: &str = "small-q5_1";

const MAX_VOCAB_ENTRIES: usize = 100;
const MAX_VOCAB_ENTRY_CHARS: usize = 120;
const MAX_VOCAB_CHARS: usize = 512;
const MAX_LOCALE_CHARS: usize = 64;
const WHISPER_CLI_TIMEOUT: Duration = Duration::from_secs(60);
const WHISPER_REQUIRED_SAMPLE_RATE_HZ: u32 = 16_000;

#[cfg(feature = "hub-voice")]
const MODEL_DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(30 * 60);
#[cfg(feature = "hub-voice")]
const MODEL_DOWNLOAD_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SttEnginePreference {
    #[default]
    Auto,
    AppleSpeech,
    WhisperCli,
    Openai,
    Codex,
}

impl SttEnginePreference {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "" | "auto" => Some(Self::Auto),
            "apple_speech" | "apple-speech" | "apple" => Some(Self::AppleSpeech),
            "whisper_cli" | "whisper-cli" | "whisper" => Some(Self::WhisperCli),
            "openai" => Some(Self::Openai),
            "codex" => Some(Self::Codex),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::AppleSpeech => "apple_speech",
            Self::WhisperCli => "whisper_cli",
            Self::Openai => "openai",
            Self::Codex => "codex",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalWhisperModelInfo {
    pub id: String,
    pub label: String,
    pub file_name: String,
    pub size_mb: u32,
    pub url: String,
    pub installed: bool,
    pub path: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalSttSettingsSnapshot {
    pub engine: SttEnginePreference,
    pub locale: Option<String>,
    pub whisper_cli_path: Option<String>,
    pub whisper_model: String,
    pub custom_stt_base_url: Option<String>,
}

impl Default for LocalSttSettingsSnapshot {
    fn default() -> Self {
        Self {
            engine: SttEnginePreference::Auto,
            locale: None,
            whisper_cli_path: None,
            whisper_model: DEFAULT_WHISPER_MODEL.to_owned(),
            custom_stt_base_url: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalSttStatus {
    pub apple_speech_supported: bool,
    pub apple_speech_authorized: bool,
    pub apple_speech_auth_status: String,
    pub whisper_cli_found: bool,
    pub whisper_cli_path: Option<String>,
    pub whisper_model_ready: bool,
    pub models_dir: String,
    pub models: Vec<LocalWhisperModelInfo>,
    pub custom_local_stt_ready: bool,
    pub settings: LocalSttSettingsSnapshot,
}

#[derive(Debug, Clone, Copy)]
struct WhisperModelSpec {
    id: &'static str,
    label: &'static str,
    file_name: &'static str,
    size_mb: u32,
    url: &'static str,
    #[cfg_attr(not(feature = "hub-voice"), allow(dead_code))]
    min_bytes: u64,
    #[cfg_attr(not(feature = "hub-voice"), allow(dead_code))]
    max_bytes: u64,
}

const WHISPER_MODELS: &[WhisperModelSpec] = &[
    WhisperModelSpec {
        id: "base",
        label: "Whisper Base (Multilingual)",
        file_name: "ggml-base.bin",
        size_mb: 148,
        url: "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-base.bin",
        min_bytes: 50_000_000,
        max_bytes: 250_000_000,
    },
    WhisperModelSpec {
        id: "small-q5_1",
        label: "Whisper Small Q5_1 (Recommended)",
        file_name: "ggml-small-q5_1.bin",
        size_mb: 190,
        url: "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-small-q5_1.bin",
        min_bytes: 80_000_000,
        max_bytes: 300_000_000,
    },
    WhisperModelSpec {
        id: "large-v3-turbo-q5_0",
        label: "Whisper Large v3 Turbo Q5_0",
        file_name: "ggml-large-v3-turbo-q5_0.bin",
        size_mb: 574,
        url:
            "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-large-v3-turbo-q5_0.bin",
        min_bytes: 200_000_000,
        max_bytes: 800_000_000,
    },
];

fn find_model_spec(model_id: &str) -> Option<&'static WhisperModelSpec> {
    let trimmed = model_id.trim();
    WHISPER_MODELS
        .iter()
        .find(|spec| spec.id.eq_ignore_ascii_case(trimmed))
}

fn supported_model_ids_csv() -> String {
    WHISPER_MODELS
        .iter()
        .map(|spec| spec.id)
        .collect::<Vec<_>>()
        .join(", ")
}

fn default_platform_data_dir(home: &Path) -> PathBuf {
    #[cfg(target_os = "macos")]
    {
        home.join("Library")
            .join("Application Support")
            .join("Ferryx")
    }
    #[cfg(target_os = "windows")]
    {
        if let Some(local_app_data) = std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()) {
            return PathBuf::from(local_app_data).join("Ferryx");
        }
        home.join("AppData").join("Local").join("Ferryx")
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        if let Some(xdg) = std::env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
            return PathBuf::from(xdg).join("ferryx");
        }
        home.join(".local").join("share").join("ferryx")
    }
}

/// Resolves the voice models directory using an optional data directory override.
pub fn models_dir_with(data_dir_override: Option<&Path>) -> PathBuf {
    if let Some(dir) = data_dir_override.filter(|path| !path.as_os_str().is_empty()) {
        return dir.join("voice-models");
    }
    let base = crate::hub_env::home_dir()
        .map(|home| default_platform_data_dir(&home))
        .unwrap_or_else(|| std::env::temp_dir().join("ferryx"));
    base.join("voice-models")
}

/// Resolves the voice models directory (`FERRYX_DATA_DIR/voice-models`, else platform data dir).
pub fn models_dir() -> PathBuf {
    let data_dir = crate::hub_env::var_os("FERRYX_DATA_DIR")
        .or_else(|| std::env::var_os("FERRYX_DATA_DIR"))
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);
    models_dir_with(data_dir.as_deref())
}

fn non_empty(value: Option<String>) -> Option<String> {
    value
        .map(|item| item.trim().to_owned())
        .filter(|item| !item.is_empty())
}

fn lookup_setting(
    key: &str,
    file_env: &BTreeMap<String, String>,
    process_env: &dyn Fn(&str) -> Option<String>,
) -> Option<String> {
    non_empty(file_env.get(key).cloned()).or_else(|| non_empty(process_env(key)))
}

/// Reads local STT settings from explicit env maps (`file_env` takes precedence over `process_env`).
pub fn settings_snapshot_from(
    file_env: &BTreeMap<String, String>,
    process_env: &dyn Fn(&str) -> Option<String>,
) -> LocalSttSettingsSnapshot {
    let engine = lookup_setting(ENV_STT_ENGINE, file_env, process_env)
        .and_then(|raw| SttEnginePreference::parse(&raw))
        .unwrap_or_default();
    let locale = lookup_setting(ENV_STT_LOCALE, file_env, process_env);
    let whisper_cli_path = lookup_setting(ENV_WHISPER_CLI_PATH, file_env, process_env);
    let whisper_model = lookup_setting(ENV_WHISPER_MODEL, file_env, process_env)
        .unwrap_or_else(|| DEFAULT_WHISPER_MODEL.to_owned());
    let custom_stt_base_url = lookup_setting(ENV_STT_BASE_URL, file_env, process_env);

    LocalSttSettingsSnapshot {
        engine,
        locale,
        whisper_cli_path,
        whisper_model,
        custom_stt_base_url,
    }
}

/// Reads local STT settings from the active hub env file and process environment.
pub fn settings_snapshot() -> LocalSttSettingsSnapshot {
    let file = crate::hub_env::read_file_env();
    settings_snapshot_from(&file, &|key| std::env::var(key).ok())
}

fn whisper_cli_candidate_names() -> &'static [&'static str] {
    #[cfg(windows)]
    {
        &["whisper-cli.exe", "whisper-cpp.exe"]
    }
    #[cfg(not(windows))]
    {
        &["whisper-cli", "whisper-cpp"]
    }
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Validates an explicitly configured `whisper-cli` path (must be absolute, free of control
/// characters, and not a Windows `.bat`/`.cmd` shell script).
pub fn validate_whisper_cli_path(raw: &str) -> Result<PathBuf, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("whisper CLI path must not be empty".to_owned());
    }
    if trimmed.chars().any(char::is_control) {
        return Err("whisper CLI path must not contain control characters".to_owned());
    }
    let path = PathBuf::from(trimmed);
    if !path.is_absolute() {
        return Err(
            "whisper CLI path must be an absolute path to the whisper-cli executable".to_owned(),
        );
    }
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        if ext.eq_ignore_ascii_case("bat") || ext.eq_ignore_ascii_case("cmd") {
            return Err("whisper CLI path must not point to a .bat or .cmd script".to_owned());
        }
    }
    Ok(path)
}

fn find_whisper_cli_with(
    explicit: Option<&str>,
    path_env: Option<&OsStr>,
    fallback_paths: &[&Path],
) -> Option<PathBuf> {
    if let Some(raw) = explicit.map(str::trim).filter(|value| !value.is_empty()) {
        let candidate = validate_whisper_cli_path(raw).ok()?;
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
        #[cfg(windows)]
        if candidate.extension().is_none() {
            let with_exe = candidate.with_extension("exe");
            if is_executable_file(&with_exe) {
                return Some(with_exe);
            }
        }
        // When an explicit path was configured and is invalid/missing, fail closed rather than
        // silently executing a different binary from PATH.
        return None;
    }

    if let Some(paths) = path_env {
        for dir in std::env::split_paths(paths) {
            if dir.as_os_str().is_empty() {
                continue;
            }
            for name in whisper_cli_candidate_names() {
                let candidate = dir.join(name);
                if is_executable_file(&candidate) {
                    return Some(candidate);
                }
            }
        }
    }

    for candidate in fallback_paths {
        if is_executable_file(candidate) {
            return Some((*candidate).to_path_buf());
        }
    }

    None
}

/// Locates `whisper-cli` / `whisper-cpp` without executing any binary.
pub fn find_whisper_cli(explicit: Option<&str>) -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    let fallbacks: &[&Path] = &[
        Path::new("/opt/homebrew/bin/whisper-cli"),
        Path::new("/usr/local/bin/whisper-cli"),
        Path::new("/opt/homebrew/bin/whisper-cpp"),
        Path::new("/usr/local/bin/whisper-cpp"),
    ];
    #[cfg(not(target_os = "macos"))]
    let fallbacks: &[&Path] = &[];

    let child_path = crate::child_env::child_path();
    let fallback_path = std::env::var_os("PATH");
    let path_env = if !child_path.is_empty() {
        Some(child_path)
    } else {
        fallback_path.as_deref()
    };
    find_whisper_cli_with(explicit, path_env, fallbacks)
}

fn is_ggml_magic(magic: &[u8; 4]) -> bool {
    magic == b"lmgg" || magic == b"ggml"
}

/// Validates that `path` exists as a regular file of at least 4 bytes starting with GGML magic.
pub fn is_valid_ggml_file(path: &Path) -> bool {
    // Check metadata before `File::open` so an explicit path pointing to a Unix FIFO never hangs.
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() || meta.len() < 4 {
        return false;
    }
    let Ok(mut file) = std::fs::File::open(path) else {
        return false;
    };
    let mut header = [0u8; 4];
    if file.read_exact(&mut header).is_err() {
        return false;
    }
    is_ggml_magic(&header)
}

/// Returns the path of an installed, valid GGML model inside `dir` (or an explicit valid path).
pub fn whisper_model_path_in(dir: &Path, model_id: &str) -> Option<PathBuf> {
    let trimmed = model_id.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(spec) = find_model_spec(trimmed) {
        let candidate = dir.join(spec.file_name);
        return is_valid_ggml_file(&candidate).then_some(candidate);
    }
    let explicit = PathBuf::from(trimmed);
    if explicit.is_absolute() && is_valid_ggml_file(&explicit) {
        return Some(explicit);
    }
    None
}

/// Returns the path of an installed, valid GGML model in the default models directory.
pub fn whisper_model_path(model_id: &str) -> Option<PathBuf> {
    whisper_model_path_in(&models_dir(), model_id)
}

/// Returns `true` when both the configured `whisper-cli` binary and selected GGML model exist.
pub fn is_whisper_cli_ready_in(dir: &Path, settings: &LocalSttSettingsSnapshot) -> bool {
    find_whisper_cli(settings.whisper_cli_path.as_deref()).is_some()
        && whisper_model_path_in(dir, &settings.whisper_model).is_some()
}

/// Returns `true` when both `whisper-cli` and the selected GGML model are ready in [`models_dir`].
pub fn is_whisper_cli_ready(settings: &LocalSttSettingsSnapshot) -> bool {
    is_whisper_cli_ready_in(&models_dir(), settings)
}

fn catalog_models_in(dir: &Path) -> Vec<LocalWhisperModelInfo> {
    WHISPER_MODELS
        .iter()
        .map(|spec| {
            let candidate = dir.join(spec.file_name);
            let installed = is_valid_ggml_file(&candidate);
            LocalWhisperModelInfo {
                id: spec.id.to_owned(),
                label: spec.label.to_owned(),
                file_name: spec.file_name.to_owned(),
                size_mb: spec.size_mb,
                url: spec.url.to_owned(),
                installed,
                path: installed.then(|| candidate.display().to_string()),
            }
        })
        .collect()
}

/// Builds a [`LocalSttStatus`] snapshot from explicit model directory and environment maps.
pub fn local_stt_status_from(
    dir: &Path,
    file_env: &BTreeMap<String, String>,
    process_env: &dyn Fn(&str) -> Option<String>,
    apple_supported: bool,
    apple_auth_status: &str,
) -> LocalSttStatus {
    let settings = settings_snapshot_from(file_env, process_env);
    let auth_status = apple_auth_status.trim().to_owned();
    let apple_speech_authorized = apple_supported && auth_status.eq_ignore_ascii_case("authorized");
    let cli_path = find_whisper_cli(settings.whisper_cli_path.as_deref());
    let whisper_cli_found = cli_path.is_some();
    let whisper_cli_path = cli_path.map(|path| path.display().to_string());
    let models = catalog_models_in(dir);
    let whisper_model_ready = whisper_model_path_in(dir, &settings.whisper_model).is_some();
    let custom_local_stt_ready = settings
        .custom_stt_base_url
        .as_deref()
        .is_some_and(crate::voice::is_loopback_base_url);

    LocalSttStatus {
        apple_speech_supported: apple_supported,
        apple_speech_authorized,
        apple_speech_auth_status: auth_status,
        whisper_cli_found,
        whisper_cli_path,
        whisper_model_ready,
        models_dir: dir.display().to_string(),
        models,
        custom_local_stt_ready,
        settings,
    }
}

/// Builds a [`LocalSttStatus`] snapshot for the current machine.
pub fn local_stt_status(apple_supported: bool, apple_auth_status: &str) -> LocalSttStatus {
    let file = crate::hub_env::read_file_env();
    local_stt_status_from(
        &models_dir(),
        &file,
        &|key| std::env::var(key).ok(),
        apple_supported,
        apple_auth_status,
    )
}

/// Normalizes and bounds untrusted vocabulary hints (strips control characters including NUL,
/// deduplicates case-insensitively, caps at 100 entries and 120 chars each) before dispatch to
/// any STT engine (Apple Speech, whisper-cli, or OpenAI-compatible HTTP).
pub fn sanitize_vocabulary(vocabulary: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut kept = Vec::new();
    for raw in vocabulary {
        if kept.len() >= MAX_VOCAB_ENTRIES {
            break;
        }
        let cleaned: String = raw
            .chars()
            .filter(|ch| !ch.is_control())
            .collect::<String>();
        let trimmed = cleaned.trim();
        if trimmed.is_empty() {
            continue;
        }
        let bounded: String = trimmed.chars().take(MAX_VOCAB_ENTRY_CHARS).collect();
        let bounded = bounded.trim();
        if bounded.is_empty() {
            continue;
        }
        if seen.insert(bounded.to_lowercase()) {
            kept.push(bounded.to_owned());
        }
    }
    kept
}

/// Sanitizes an optional locale hint by stripping control characters and bounding length.
pub fn sanitize_locale(locale: Option<&str>) -> Option<String> {
    let raw = locale?;
    let cleaned: String = raw.chars().filter(|ch| !ch.is_control()).collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(trimmed.chars().take(MAX_LOCALE_CHARS).collect())
}

/// Formats a deduplicated vocabulary hint prompt (`"Vocabulary: a, b, c."`) capped at
/// 100 entries and 512 characters, with control characters stripped.
pub fn format_vocabulary_prompt(vocabulary: &[String]) -> Option<String> {
    const PREFIX: &str = "Vocabulary: ";
    const SUFFIX: &str = ".";
    const SEP: &str = ", ";

    let prefix_chars = PREFIX.chars().count();
    let suffix_chars = SUFFIX.chars().count();
    let sep_chars = SEP.chars().count();

    let sanitized = sanitize_vocabulary(vocabulary);
    let mut kept: Vec<String> = Vec::new();
    let mut body_chars = 0usize;

    for term in sanitized {
        let added_sep = if kept.is_empty() { 0 } else { sep_chars };
        let term_chars = term.chars().count();
        let projected = prefix_chars + body_chars + added_sep + term_chars + suffix_chars;
        if projected <= MAX_VOCAB_CHARS {
            body_chars += added_sep + term_chars;
            kept.push(term);
        } else if kept.is_empty() {
            let max_first = MAX_VOCAB_CHARS.saturating_sub(prefix_chars + suffix_chars);
            if max_first > 0 {
                let clipped: String = term.chars().take(max_first).collect();
                kept.push(clipped);
            }
            break;
        } else {
            break;
        }
    }

    if kept.is_empty() {
        None
    } else {
        Some(format!("{PREFIX}{}{SUFFIX}", kept.join(SEP)))
    }
}

/// Extracts the lowercase primary ISO-639 language code from a BCP-47 / POSIX locale tag.
///
/// Examples: `"ko-KR"` -> `Some("ko")`, `"en_US.UTF-8"` -> `Some("en")`, `"auto"` / `""` -> `None`.
pub fn language_code_from_locale(locale: Option<&str>) -> Option<String> {
    let raw = locale?.trim();
    if raw.is_empty() {
        return None;
    }
    let primary = raw
        .split(['-', '_', '.', '@'])
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    if matches!(
        primary.as_str(),
        "" | "auto" | "c" | "posix" | "und" | "mul" | "zxx"
    ) {
        return None;
    }
    if (2..=3).contains(&primary.len()) && primary.bytes().all(|byte| byte.is_ascii_alphabetic()) {
        Some(primary)
    } else {
        None
    }
}

struct FileCleanupGuard {
    path: Option<PathBuf>,
}

impl FileCleanupGuard {
    fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    fn disarm(&mut self) {
        self.path = None;
    }
}

impl Drop for FileCleanupGuard {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

#[cfg(feature = "hub-voice")]
fn active_downloads() -> &'static std::sync::Mutex<HashSet<String>> {
    static ACTIVE: std::sync::OnceLock<std::sync::Mutex<HashSet<String>>> =
        std::sync::OnceLock::new();
    ACTIVE.get_or_init(|| std::sync::Mutex::new(HashSet::new()))
}

#[cfg(feature = "hub-voice")]
struct ActiveDownloadGuard {
    model_id: String,
}

#[cfg(feature = "hub-voice")]
impl ActiveDownloadGuard {
    fn acquire(model_id: &str) -> Result<Self, String> {
        let mut active = active_downloads()
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if !active.insert(model_id.to_owned()) {
            return Err(format!(
                "whisper model `{model_id}` is already being downloaded"
            ));
        }
        Ok(Self {
            model_id: model_id.to_owned(),
        })
    }
}

#[cfg(feature = "hub-voice")]
impl Drop for ActiveDownloadGuard {
    fn drop(&mut self) {
        if let Ok(mut active) = active_downloads().lock() {
            active.remove(&self.model_id);
        }
    }
}

/// Downloads a pinned whisper.cpp GGML model from `url` into `dir`, streaming to a `.part` file,
/// verifying GGML header magic and size bounds, and renaming atomically into place.
#[cfg(feature = "hub-voice")]
pub(crate) async fn download_whisper_model_from_url(
    dir: &Path,
    model_id: &str,
    url: &str,
    min_bytes: u64,
    max_bytes: u64,
) -> Result<LocalWhisperModelInfo, String> {
    use tokio::io::AsyncWriteExt;

    let spec = find_model_spec(model_id).ok_or_else(|| {
        format!(
            "unknown whisper model `{model_id}` (supported: {})",
            supported_model_ids_csv()
        )
    })?;
    let _download_lock = ActiveDownloadGuard::acquire(spec.id)?;

    tokio::fs::create_dir_all(dir).await.map_err(|error| {
        format!(
            "failed to create models directory {}: {error}",
            dir.display()
        )
    })?;

    let mut builder = reqwest::Client::builder()
        .timeout(MODEL_DOWNLOAD_TIMEOUT)
        .connect_timeout(MODEL_DOWNLOAD_CONNECT_TIMEOUT);
    if crate::voice::is_loopback_base_url(url) {
        builder = builder.no_proxy();
    }
    let client = builder
        .build()
        .map_err(|error| format!("failed to create HTTP client for model download: {error}"))?;

    let mut response = client
        .get(url)
        .send()
        .await
        .map_err(|error| format!("failed to download whisper model `{}`: {error}", spec.id))?;
    let status = response.status();
    if !status.is_success() {
        let body = response.text().await.unwrap_or_default();
        let preview: String = body.trim().chars().take(300).collect();
        return Err(if preview.is_empty() {
            format!("whisper model download failed ({status})")
        } else {
            format!("whisper model download failed ({status}): {preview}")
        });
    }

    let expected_len = response.content_length();
    if let Some(len) = expected_len {
        if len < min_bytes {
            return Err(format!(
                "whisper model `{}` content length is too small ({len} bytes, expected at least {min_bytes} bytes)",
                spec.id
            ));
        }
        if len > max_bytes {
            return Err(format!(
                "whisper model `{}` content length exceeds limit ({len} bytes, maximum {max_bytes} bytes)",
                spec.id
            ));
        }
    }

    let final_path = dir.join(spec.file_name);
    let part_path = dir.join(format!(
        "{}.part.{}",
        spec.file_name,
        uuid::Uuid::new_v4().simple()
    ));
    let mut cleanup = FileCleanupGuard::new(part_path.clone());

    let mut file = tokio::fs::File::create(&part_path)
        .await
        .map_err(|error| format!("failed to create temporary model file: {error}"))?;

    let mut magic_buf = Vec::with_capacity(4);
    let mut magic_checked = false;
    let mut total_bytes = 0u64;

    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| format!("whisper model download stream failed: {error}"))?
    {
        total_bytes = total_bytes.saturating_add(chunk.len() as u64);
        if total_bytes > max_bytes {
            return Err(format!(
                "downloaded whisper model `{}` exceeded maximum allowed size ({max_bytes} bytes)",
                spec.id
            ));
        }
        if !magic_checked && !chunk.is_empty() {
            let need = 4usize.saturating_sub(magic_buf.len());
            let take = need.min(chunk.len());
            magic_buf.extend_from_slice(&chunk[..take]);
            if magic_buf.len() == 4 {
                let header = [magic_buf[0], magic_buf[1], magic_buf[2], magic_buf[3]];
                if !is_ggml_magic(&header) {
                    return Err(format!(
                        "downloaded file for `{}` does not start with a valid GGML header",
                        spec.id
                    ));
                }
                magic_checked = true;
            }
        }
        file.write_all(&chunk)
            .await
            .map_err(|error| format!("failed to write whisper model data: {error}"))?;
    }

    if !magic_checked {
        return Err(format!(
            "downloaded file for `{}` is truncated (missing GGML header)",
            spec.id
        ));
    }
    if total_bytes < min_bytes {
        return Err(format!(
            "downloaded whisper model `{}` is too small ({total_bytes} bytes, expected at least {min_bytes} bytes)",
            spec.id
        ));
    }
    if let Some(len) = expected_len {
        if total_bytes != len {
            return Err(format!(
                "downloaded whisper model `{}` was truncated ({total_bytes} of {len} bytes received)",
                spec.id
            ));
        }
    }

    file.flush()
        .await
        .map_err(|error| format!("failed to flush whisper model file: {error}"))?;
    file.sync_all()
        .await
        .map_err(|error| format!("failed to sync whisper model file: {error}"))?;
    drop(file);

    tokio::fs::rename(&part_path, &final_path)
        .await
        .map_err(|error| format!("failed to finalize whisper model file: {error}"))?;
    cleanup.disarm();

    Ok(LocalWhisperModelInfo {
        id: spec.id.to_owned(),
        label: spec.label.to_owned(),
        file_name: spec.file_name.to_owned(),
        size_mb: spec.size_mb,
        url: spec.url.to_owned(),
        installed: true,
        path: Some(final_path.display().to_string()),
    })
}

/// Downloads a catalog whisper.cpp GGML model into [`models_dir`].
#[cfg(feature = "hub-voice")]
pub async fn download_whisper_model(model_id: &str) -> Result<LocalWhisperModelInfo, String> {
    let spec = find_model_spec(model_id).ok_or_else(|| {
        format!(
            "unknown whisper model `{model_id}` (supported: {})",
            supported_model_ids_csv()
        )
    })?;
    download_whisper_model_from_url(
        &models_dir(),
        spec.id,
        spec.url,
        spec.min_bytes,
        spec.max_bytes,
    )
    .await
}

/// Returns an explicit error when `hub-voice` was not compiled into this binary.
#[cfg(not(feature = "hub-voice"))]
pub async fn download_whisper_model(model_id: &str) -> Result<LocalWhisperModelInfo, String> {
    if find_model_spec(model_id).is_none() {
        return Err(format!(
            "unknown whisper model `{model_id}` (supported: {})",
            supported_model_ids_csv()
        ));
    }
    Err(
        "This build has no voice model download support compiled in (`hub-voice` feature disabled)."
            .to_owned(),
    )
}

/// Removes an installed catalog whisper model from `dir`. Returns `Ok(true)` if removed or
/// `Ok(false)` if it was not present.
pub fn remove_whisper_model_in(dir: &Path, model_id: &str) -> Result<bool, String> {
    let spec = find_model_spec(model_id).ok_or_else(|| {
        format!(
            "unknown whisper model `{model_id}` (supported: {})",
            supported_model_ids_csv()
        )
    })?;
    let path = dir.join(spec.file_name);
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(format!(
            "failed to remove whisper model `{}`: {error}",
            spec.id
        )),
    }
}

/// Removes an installed catalog whisper model from [`models_dir`].
pub fn remove_whisper_model(model_id: &str) -> Result<bool, String> {
    remove_whisper_model_in(&models_dir(), model_id)
}

/// Resamples a canonical PCM16 WAV to 16 kHz mono when its header reports another sample rate,
/// so older `whisper.cpp` (`dr_wav`, <= v1.7.x) builds accept 24 kHz recordings seamlessly.
fn ensure_16khz_mono_wav(wav: &[u8]) -> Vec<u8> {
    if wav.len() < 44 || &wav[0..4] != b"RIFF" || &wav[8..12] != b"WAVE" {
        return wav.to_vec();
    }
    let audio_format = u16::from_le_bytes([wav[20], wav[21]]);
    let channels = u16::from_le_bytes([wav[22], wav[23]]);
    let sample_rate = u32::from_le_bytes([wav[24], wav[25], wav[26], wav[27]]);
    let bits_per_sample = u16::from_le_bytes([wav[34], wav[35]]);
    if audio_format != 1
        || channels == 0
        || sample_rate == 0
        || bits_per_sample != 16
        || (sample_rate == WHISPER_REQUIRED_SAMPLE_RATE_HZ && channels == 1)
    {
        return wav.to_vec();
    }
    // Locate the `data` subchunk safely rather than assuming byte 44 when extra chunks exist.
    let mut offset = 12usize;
    let mut pcm_bytes: Option<&[u8]> = None;
    while offset + 8 <= wav.len() {
        let chunk_id = &wav[offset..offset + 4];
        let chunk_len = u32::from_le_bytes([
            wav[offset + 4],
            wav[offset + 5],
            wav[offset + 6],
            wav[offset + 7],
        ]) as usize;
        let data_start = offset + 8;
        let data_end = data_start.saturating_add(chunk_len).min(wav.len());
        if chunk_id == b"data" {
            pcm_bytes = Some(&wav[data_start..data_end]);
            break;
        }
        offset = data_start.saturating_add(chunk_len + (chunk_len & 1));
    }
    let Some(pcm_bytes) = pcm_bytes else {
        return wav.to_vec();
    };
    let all_samples = crate::voice::pcm_bytes_to_samples(pcm_bytes);
    if all_samples.is_empty() {
        return wav.to_vec();
    }
    let ch = usize::from(channels);
    let mono: Vec<i16> = if ch == 1 {
        all_samples
    } else {
        all_samples
            .chunks_exact(ch)
            .map(|frame| {
                let sum: i32 = frame.iter().map(|&s| i32::from(s)).sum();
                (sum / ch as i32) as i16
            })
            .collect()
    };
    let resampled: Vec<i16> = if sample_rate == WHISPER_REQUIRED_SAMPLE_RATE_HZ {
        mono
    } else {
        let out_len = (((mono.len() as u64) * u64::from(WHISPER_REQUIRED_SAMPLE_RATE_HZ))
            / u64::from(sample_rate))
        .max(1) as usize;
        let ratio = f64::from(sample_rate) / f64::from(WHISPER_REQUIRED_SAMPLE_RATE_HZ);
        let mut out = Vec::with_capacity(out_len);
        for i in 0..out_len {
            let pos = (i as f64) * ratio;
            let idx = (pos.floor() as usize).min(mono.len() - 1);
            let next = (idx + 1).min(mono.len() - 1);
            let frac = pos - (idx as f64);
            let sample = f64::from(mono[idx]) * (1.0 - frac) + f64::from(mono[next]) * frac;
            out.push(
                sample
                    .round()
                    .clamp(f64::from(i16::MIN), f64::from(i16::MAX)) as i16,
            );
        }
        out
    };
    crate::voice::pcm_to_wav(WHISPER_REQUIRED_SAMPLE_RATE_HZ, 1, &resampled)
        .unwrap_or_else(|_| wav.to_vec())
}

fn is_english_only_model_file(model_path: &Path) -> bool {
    let Some(name) = model_path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let lower = name.to_ascii_lowercase();
    lower.ends_with(".en.bin") || lower.contains(".en-") || lower.contains(".en_")
}

fn build_scrubbed_whisper_command(cli_path: &Path) -> tokio::process::Command {
    let mut std_cmd = std::process::Command::new(cli_path);
    std_cmd.env_clear();
    let child_path = crate::child_env::child_path();
    if !child_path.is_empty() {
        std_cmd.env("PATH", child_path);
    } else if let Some(path) = std::env::var_os("PATH") {
        std_cmd.env("PATH", path);
    }
    const SAFE_RUNTIME_VARS: &[&str] = &[
        "HOME",
        "USERPROFILE",
        "TMPDIR",
        "TEMP",
        "TMP",
        "LANG",
        "LC_ALL",
        "LC_CTYPE",
        "SYSTEMROOT",
        "WINDIR",
        "LD_LIBRARY_PATH",
        "DYLD_LIBRARY_PATH",
        "CUDA_VISIBLE_DEVICES",
        "GGML_METAL_PATH_RESOURCES",
        "XDG_CACHE_HOME",
    ];
    for key in SAFE_RUNTIME_VARS {
        if let Some(value) = std::env::var_os(key) {
            std_cmd.env(key, value);
        }
    }
    tokio::process::Command::from(std_cmd)
}

async fn write_private_temp_wav(path: &Path, bytes: &[u8]) -> Result<(), String> {
    use tokio::io::AsyncWriteExt;

    let mut opts = tokio::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        opts.mode(0o600);
    }
    let mut file = opts
        .open(path)
        .await
        .map_err(|error| format!("failed to create temporary WAV file: {error}"))?;
    file.write_all(bytes)
        .await
        .map_err(|error| format!("failed to write temporary WAV file: {error}"))?;
    file.flush()
        .await
        .map_err(|error| format!("failed to flush temporary WAV file: {error}"))?;
    Ok(())
}

/// Runs `whisper-cli` against a temporary WAV file using a model located in `dir`.
pub async fn transcribe_with_whisper_cli_in(
    dir: &Path,
    wav: &[u8],
    settings: &LocalSttSettingsSnapshot,
    vocabulary: &[String],
    locale_override: Option<&str>,
) -> Result<String, String> {
    use tokio::io::AsyncReadExt;

    if wav.is_empty() {
        return Err("audio buffer is empty".to_owned());
    }

    let dir_owned = dir.to_path_buf();
    let cli_override = settings.whisper_cli_path.clone();
    let model_id = settings.whisper_model.clone();
    let wav_owned = wav.to_vec();

    let (cli_path, model_path, wav_16k) = tokio::task::spawn_blocking(move || {
        let cli_path = find_whisper_cli(cli_override.as_deref()).ok_or_else(|| {
            "whisper-cli binary not found; install whisper-cpp or set FERRYX_WHISPER_CLI_PATH"
                .to_owned()
        })?;
        let model_path = whisper_model_path_in(&dir_owned, &model_id).ok_or_else(|| {
            format!(
                "whisper model `{model_id}` is not installed in {}",
                dir_owned.display()
            )
        })?;
        let wav_16k = ensure_16khz_mono_wav(&wav_owned);
        Ok::<_, String>((cli_path, model_path, wav_16k))
    })
    .await
    .map_err(|error| format!("whisper-cli preparation worker failed: {error}"))??;

    let wav_path =
        std::env::temp_dir().join(format!("ferryx-stt-{}.wav", uuid::Uuid::new_v4().simple()));
    let mut wav_guard = FileCleanupGuard::new(wav_path.clone());
    write_private_temp_wav(&wav_path, &wav_16k).await?;

    let effective_locale = locale_override
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .or(settings.locale.as_deref());
    let language = language_code_from_locale(effective_locale);
    let vocab_prompt = format_vocabulary_prompt(vocabulary);

    let mut cmd = build_scrubbed_whisper_command(&cli_path);
    cmd.arg("-m")
        .arg(&model_path)
        .arg("-f")
        .arg(&wav_path)
        .arg("-nt")
        .arg("-np")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    if let Some(lang) = language {
        cmd.arg("-l").arg(lang);
    } else if !is_english_only_model_file(&model_path) {
        // `whisper-cli` defaults `-l` to `en`, so multilingual models must pass `-l auto`.
        cmd.arg("-l").arg("auto");
    }
    if let Some(prompt) = vocab_prompt {
        cmd.arg("--prompt").arg(prompt);
    }

    let mut child = cmd
        .spawn()
        .map_err(|error| format!("failed to run whisper-cli: {error}"))?;
    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();

    let run_result = tokio::time::timeout(WHISPER_CLI_TIMEOUT, async {
        let stdout_task = async {
            let mut buf = Vec::new();
            if let Some(ref mut pipe) = stdout_pipe {
                let _ = pipe.read_to_end(&mut buf).await;
            }
            buf
        };
        let stderr_task = async {
            let mut buf = Vec::new();
            if let Some(ref mut pipe) = stderr_pipe {
                let _ = pipe.read_to_end(&mut buf).await;
            }
            buf
        };
        let (status, stdout_bytes, stderr_bytes) =
            tokio::join!(child.wait(), stdout_task, stderr_task);
        let status = status.map_err(|error| format!("failed to wait for whisper-cli: {error}"))?;
        Ok::<_, String>((status, stdout_bytes, stderr_bytes))
    })
    .await;

    let outcome = match run_result {
        Ok(res) => res,
        Err(_) => {
            // Kill and reap before removing `wav_path` so Windows does not hold an open handle.
            let _ = child.kill().await;
            Err("whisper-cli transcription timed out after 60s".to_owned())
        }
    };

    let _ = tokio::fs::remove_file(&wav_path).await;
    wav_guard.disarm();

    let (status, stdout_bytes, stderr_bytes) = outcome?;
    if !status.success() {
        let stderr = String::from_utf8_lossy(&stderr_bytes);
        let preview: String = stderr.trim().chars().take(400).collect();
        return Err(if preview.is_empty() {
            format!("whisper-cli exited with status {status}")
        } else {
            format!("whisper-cli failed ({status}): {preview}")
        });
    }

    let stdout = String::from_utf8_lossy(&stdout_bytes);
    let transcript = stdout.split_whitespace().collect::<Vec<_>>().join(" ");
    Ok(transcript)
}

/// Runs `whisper-cli` against a temporary WAV file using [`models_dir`].
pub async fn transcribe_with_whisper_cli(
    wav: &[u8],
    settings: &LocalSttSettingsSnapshot,
    vocabulary: &[String],
    locale_override: Option<&str>,
) -> Result<String, String> {
    transcribe_with_whisper_cli_in(&models_dir(), wav, settings, vocabulary, locale_override).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "ferryx-local-stt-{name}-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).expect("create scratch dir");
        dir
    }

    struct DirGuard(PathBuf);
    impl Drop for DirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn engine_preference_parses_and_round_trips() {
        assert_eq!(
            SttEnginePreference::parse(""),
            Some(SttEnginePreference::Auto)
        );
        assert_eq!(
            SttEnginePreference::parse("AUTO"),
            Some(SttEnginePreference::Auto)
        );
        assert_eq!(
            SttEnginePreference::parse("apple_speech"),
            Some(SttEnginePreference::AppleSpeech)
        );
        assert_eq!(
            SttEnginePreference::parse("apple-speech"),
            Some(SttEnginePreference::AppleSpeech)
        );
        assert_eq!(
            SttEnginePreference::parse("whisper_cli"),
            Some(SttEnginePreference::WhisperCli)
        );
        assert_eq!(
            SttEnginePreference::parse("whisper-cli"),
            Some(SttEnginePreference::WhisperCli)
        );
        assert_eq!(
            SttEnginePreference::parse("openai"),
            Some(SttEnginePreference::Openai)
        );
        assert_eq!(
            SttEnginePreference::parse("codex"),
            Some(SttEnginePreference::Codex)
        );
        assert_eq!(SttEnginePreference::parse("unknown"), None);

        for variant in [
            SttEnginePreference::Auto,
            SttEnginePreference::AppleSpeech,
            SttEnginePreference::WhisperCli,
            SttEnginePreference::Openai,
            SttEnginePreference::Codex,
        ] {
            let encoded = serde_json::to_string(&variant).unwrap();
            assert_eq!(encoded, format!("\"{}\"", variant.as_str()));
            let decoded: SttEnginePreference = serde_json::from_str(&encoded).unwrap();
            assert_eq!(decoded, variant);
        }
    }

    #[test]
    fn models_dir_respects_data_dir_override() {
        let dir = scratch_dir("models-dir");
        let _guard = DirGuard(dir.clone());
        assert_eq!(models_dir_with(Some(&dir)), dir.join("voice-models"));
    }

    fn make_executable(path: &Path) {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(path).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(path, perms).unwrap();
        }
        #[cfg(not(unix))]
        let _ = path;
    }

    #[test]
    fn settings_and_status_reflect_env_ggml_validation_and_loopback_stt() {
        let dir = scratch_dir("status");
        let _guard = DirGuard(dir.clone());

        let fake_cli = dir.join("whisper-cli");
        std::fs::write(&fake_cli, b"stub").unwrap();
        make_executable(&fake_cli);

        // Write a valid GGML file for small-q5_1 and an invalid file for base.
        let valid_model = dir.join("ggml-small-q5_1.bin");
        std::fs::write(&valid_model, b"lmgg\x01\x02\x03\x04").unwrap();
        let invalid_model = dir.join("ggml-base.bin");
        std::fs::write(&invalid_model, b"HTML error page").unwrap();

        assert!(is_valid_ggml_file(&valid_model));
        assert!(!is_valid_ggml_file(&invalid_model));
        assert!(!is_valid_ggml_file(&dir.join("missing.bin")));

        let file_env = BTreeMap::from([
            (ENV_STT_ENGINE.to_owned(), "whisper_cli".to_owned()),
            (ENV_STT_LOCALE.to_owned(), "ko-KR".to_owned()),
            (
                ENV_WHISPER_CLI_PATH.to_owned(),
                fake_cli.display().to_string(),
            ),
            (
                ENV_STT_BASE_URL.to_owned(),
                "http://127.0.0.1:8178/v1".to_owned(),
            ),
        ]);
        let proc_env = |key: &str| match key {
            ENV_WHISPER_MODEL => Some("small-q5_1".to_owned()),
            _ => None,
        };

        let status = local_stt_status_from(&dir, &file_env, &proc_env, true, "authorized");
        assert!(status.apple_speech_supported);
        assert!(status.apple_speech_authorized);
        assert_eq!(status.apple_speech_auth_status, "authorized");
        assert!(status.whisper_cli_found);
        assert_eq!(
            status.whisper_cli_path.as_deref(),
            Some(fake_cli.to_string_lossy().as_ref())
        );
        assert!(status.whisper_model_ready);
        assert!(status.custom_local_stt_ready);
        assert_eq!(status.settings.engine, SttEnginePreference::WhisperCli);
        assert_eq!(status.settings.locale.as_deref(), Some("ko-KR"));
        assert_eq!(status.settings.whisper_model, "small-q5_1");
        assert!(is_whisper_cli_ready_in(&dir, &status.settings));

        assert_eq!(status.models.len(), 3);
        let base_info = status.models.iter().find(|m| m.id == "base").unwrap();
        assert!(!base_info.installed);
        assert!(base_info.path.is_none());

        let small_info = status.models.iter().find(|m| m.id == "small-q5_1").unwrap();
        assert!(small_info.installed);
        assert_eq!(
            small_info.path.as_deref(),
            Some(valid_model.to_string_lossy().as_ref())
        );

        // Non-loopback custom STT URL must not report custom_local_stt_ready.
        let remote_env = BTreeMap::from([(
            ENV_STT_BASE_URL.to_owned(),
            "https://api.example.com/v1".to_owned(),
        )]);
        let remote_status = local_stt_status_from(&dir, &remote_env, &|_| None, true, "denied");
        assert!(!remote_status.apple_speech_authorized);
        assert!(!remote_status.custom_local_stt_ready);
    }

    #[test]
    fn find_whisper_cli_checks_explicit_then_path_then_fallbacks() {
        let dir = scratch_dir("cli-probe");
        let _guard = DirGuard(dir.clone());
        let path_dir = dir.join("bin");
        std::fs::create_dir_all(&path_dir).unwrap();
        let bin_name = whisper_cli_candidate_names()[0];
        let in_path = path_dir.join(bin_name);
        std::fs::write(&in_path, b"bin").unwrap();
        make_executable(&in_path);

        let explicit_file = dir.join("custom-whisper");
        std::fs::write(&explicit_file, b"bin").unwrap();
        make_executable(&explicit_file);

        let found_explicit = find_whisper_cli_with(
            Some(explicit_file.to_str().unwrap()),
            Some(path_dir.as_os_str()),
            &[],
        );
        assert_eq!(found_explicit, Some(explicit_file));

        // Non-existent or relative explicit path must NOT fall back to PATH.
        assert_eq!(
            find_whisper_cli_with(
                Some(dir.join("missing-whisper").to_str().unwrap()),
                Some(path_dir.as_os_str()),
                &[],
            ),
            None
        );
        assert_eq!(
            find_whisper_cli_with(Some("whisper-cli"), Some(path_dir.as_os_str()), &[]),
            None
        );

        let found_path = find_whisper_cli_with(None, Some(path_dir.as_os_str()), &[]);
        assert_eq!(found_path, Some(in_path));

        let fallback_file = dir.join("fallback-whisper");
        std::fs::write(&fallback_file, b"bin").unwrap();
        make_executable(&fallback_file);
        let found_fallback = find_whisper_cli_with(None, None, &[fallback_file.as_path()]);
        assert_eq!(found_fallback, Some(fallback_file));

        // Validate path safety rules.
        assert!(validate_whisper_cli_path("relative/whisper-cli").is_err());
        assert!(validate_whisper_cli_path("/tmp/whisper.bat").is_err());
        assert!(validate_whisper_cli_path("/tmp/whisper\ncli").is_err());
    }

    #[test]
    fn vocabulary_prompt_and_locale_parsing_apply_limits_and_normalization() {
        assert_eq!(format_vocabulary_prompt(&[]), None);
        assert_eq!(format_vocabulary_prompt(&["   ".to_owned()]), None);
        assert_eq!(
            format_vocabulary_prompt(&[
                " Ferryx ".to_owned(),
                "ferryx".to_owned(),
                "CarPlay".to_owned(),
                "libghostty".to_owned(),
            ]),
            Some("Vocabulary: Ferryx, CarPlay, libghostty.".to_owned())
        );

        let many: Vec<String> = (0..150).map(|idx| format!("w{idx}")).collect();
        let formatted = format_vocabulary_prompt(&many).unwrap();
        assert!(formatted.starts_with("Vocabulary: "));
        assert!(formatted.ends_with('.'));
        assert!(formatted.chars().count() <= MAX_VOCAB_CHARS);
        let entry_count = formatted
            .trim_start_matches("Vocabulary: ")
            .trim_end_matches('.')
            .split(", ")
            .count();
        assert!(entry_count <= MAX_VOCAB_ENTRIES);

        assert_eq!(language_code_from_locale(Some("ko-KR")), Some("ko".into()));
        assert_eq!(language_code_from_locale(Some("en-US")), Some("en".into()));
        assert_eq!(
            language_code_from_locale(Some("ja_JP.UTF-8")),
            Some("ja".into())
        );
        assert_eq!(language_code_from_locale(Some("auto")), None);
        assert_eq!(language_code_from_locale(Some("und")), None);
        assert_eq!(language_code_from_locale(Some("mul")), None);
        assert_eq!(language_code_from_locale(Some("")), None);
        assert_eq!(language_code_from_locale(None), None);

        // Control chars including NUL and newlines are stripped cleanly.
        assert_eq!(
            format_vocabulary_prompt(&["Ferryx\0\nTest".to_owned(), "Car\rPlay".to_owned()]),
            Some("Vocabulary: FerryxTest, CarPlay.".to_owned())
        );
        assert_eq!(
            sanitize_locale(Some("ko-KR\n--bad")),
            Some("ko-KR--bad".to_owned())
        );
    }

    #[test]
    fn remove_whisper_model_in_deletes_installed_and_handles_missing() {
        let dir = scratch_dir("remove");
        let _guard = DirGuard(dir.clone());
        let model_path = dir.join("ggml-base.bin");
        std::fs::write(&model_path, b"ggml1234").unwrap();

        assert_eq!(remove_whisper_model_in(&dir, "base"), Ok(true));
        assert!(!model_path.exists());
        assert_eq!(remove_whisper_model_in(&dir, "base"), Ok(false));
        assert!(remove_whisper_model_in(&dir, "nonexistent").is_err());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn transcribe_with_whisper_cli_passes_args_collapses_whitespace_and_cleans_wav() {
        use std::os::unix::fs::PermissionsExt;

        let dir = scratch_dir("cli-run");
        let _guard = DirGuard(dir.clone());

        let model_path = dir.join("ggml-small-q5_1.bin");
        std::fs::write(&model_path, b"lmgg0123456789").unwrap();

        let args_log = dir.join("args.log");
        let wav_path_log = dir.join("wav.log");
        let script_path = dir.join("fake-whisper-cli.sh");
        let script = format!(
            "#!/bin/sh\n\
             printf '%s\\n' \"$@\" > \"{}\"\n\
             while [ \"$#\" -gt 0 ]; do\n\
               if [ \"$1\" = \"-f\" ]; then\n\
                 printf '%s' \"$2\" > \"{}\"\n\
                 [ -s \"$2\" ] || {{ echo 'missing wav' >&2; exit 2; }}\n\
               fi\n\
               shift\n\
             done\n\
             printf '  hello   ferryx\\n  world  \\n'\n",
            args_log.display(),
            wav_path_log.display()
        );
        std::fs::write(&script_path, script).unwrap();
        let mut perms = std::fs::metadata(&script_path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script_path, perms).unwrap();

        let settings = LocalSttSettingsSnapshot {
            engine: SttEnginePreference::WhisperCli,
            locale: Some("en-US".to_owned()),
            whisper_cli_path: Some(script_path.display().to_string()),
            whisper_model: "small-q5_1".to_owned(),
            custom_stt_base_url: None,
        };
        let wav = crate::voice::pcm_to_wav(16_000, 1, &[0, 100, -100, 0]).unwrap();
        let transcript = transcribe_with_whisper_cli_in(
            &dir,
            &wav,
            &settings,
            &["Ferryx".to_owned(), "CarPlay".to_owned()],
            Some("ko-KR"),
        )
        .await
        .expect("transcribe succeeds");

        assert_eq!(transcript, "hello ferryx world");

        let logged_args = std::fs::read_to_string(&args_log).unwrap();
        let lines: Vec<&str> = logged_args.lines().collect();
        assert!(lines.contains(&"-m"));
        assert!(lines.contains(&model_path.to_str().unwrap()));
        assert!(lines.contains(&"-nt"));
        assert!(lines.contains(&"-np"));
        assert!(lines.windows(2).any(|w| w == ["-l", "ko"]));
        assert!(lines
            .windows(2)
            .any(|w| w == ["--prompt", "Vocabulary: Ferryx, CarPlay."]));

        // Verify temporary WAV file was removed by the RAII guard.
        let recorded_wav = PathBuf::from(std::fs::read_to_string(&wav_path_log).unwrap());
        assert!(
            !recorded_wav.exists(),
            "temp wav {} should have been removed",
            recorded_wav.display()
        );

        // Multilingual model with unset locale passes `-l auto` and scrubs daemon secrets.
        let env_log = dir.join("env.log");
        let auto_script = dir.join("auto-whisper-cli.sh");
        std::fs::write(
            &auto_script,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"{}\"\nprintf '%s' \"${{OPENAI_API_KEY:-EMPTY}}\" > \"{}\"\nprintf 'ok'\n",
                args_log.display(),
                env_log.display()
            ),
        )
        .unwrap();
        make_executable(&auto_script);
        let auto_settings = LocalSttSettingsSnapshot {
            engine: SttEnginePreference::WhisperCli,
            locale: None,
            whisper_cli_path: Some(auto_script.display().to_string()),
            whisper_model: "small-q5_1".to_owned(),
            custom_stt_base_url: None,
        };
        let wav_24k = crate::voice::pcm_to_wav(24_000, 1, &[0, 100, -100, 0, 50, -50]).unwrap();
        let auto_out = transcribe_with_whisper_cli_in(&dir, &wav_24k, &auto_settings, &[], None)
            .await
            .expect("auto locale succeeds");
        assert_eq!(auto_out, "ok");
        let auto_args = std::fs::read_to_string(&args_log).unwrap();
        let auto_lines: Vec<&str> = auto_args.lines().collect();
        assert!(
            auto_lines.windows(2).any(|w| w == ["-l", "auto"]),
            "expected -l auto, got: {auto_lines:?}"
        );
        assert_eq!(std::fs::read_to_string(&env_log).unwrap(), "EMPTY");

        // Non-zero exit surfaces stderr.
        let fail_script = dir.join("fail-whisper-cli.sh");
        std::fs::write(
            &fail_script,
            "#!/bin/sh\necho 'model load failed' >&2\nexit 1\n",
        )
        .unwrap();
        let mut fail_perms = std::fs::metadata(&fail_script).unwrap().permissions();
        fail_perms.set_mode(0o755);
        std::fs::set_permissions(&fail_script, fail_perms).unwrap();
        let fail_settings = LocalSttSettingsSnapshot {
            whisper_cli_path: Some(fail_script.display().to_string()),
            ..settings
        };
        let err = transcribe_with_whisper_cli_in(&dir, &wav, &fail_settings, &[], None)
            .await
            .unwrap_err();
        assert!(err.contains("model load failed"), "err was: {err}");
    }

    #[cfg(feature = "hub-voice")]
    #[tokio::test]
    async fn download_whisper_model_validates_ggml_magic_min_bytes_and_cleans_parts() {
        use axum::routing::get;
        use axum::Router;

        let app = Router::new()
            .route(
                "/good.bin",
                get(|| async {
                    let mut bytes = b"lmgg".to_vec();
                    bytes.resize(128, 0xAB);
                    bytes
                }),
            )
            .route("/bad-magic.bin", get(|| async { vec![b'H'; 256] }))
            .route("/too-small.bin", get(|| async { b"ggml1234".to_vec() }));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let dir = scratch_dir("download");
        let _guard = DirGuard(dir.clone());

        // 1. Valid GGML download succeeds and installs final file with no leftover .part files.
        let info = download_whisper_model_from_url(
            &dir,
            "base",
            &format!("http://{addr}/good.bin"),
            64,
            1024,
        )
        .await
        .expect("good model downloads");
        assert!(info.installed);
        assert_eq!(info.id, "base");
        let final_path = dir.join("ggml-base.bin");
        assert!(is_valid_ggml_file(&final_path));
        assert_eq!(std::fs::metadata(&final_path).unwrap().len(), 128);

        // 2. Invalid GGML magic fails and cleans up .part file.
        let bad_err = download_whisper_model_from_url(
            &dir,
            "small-q5_1",
            &format!("http://{addr}/bad-magic.bin"),
            64,
            1024,
        )
        .await
        .unwrap_err();
        assert!(bad_err.contains("GGML"), "err was: {bad_err}");
        assert!(!dir.join("ggml-small-q5_1.bin").exists());

        // 3. Too-small file fails and cleans up .part file.
        let small_err = download_whisper_model_from_url(
            &dir,
            "small-q5_1",
            &format!("http://{addr}/too-small.bin"),
            64,
            1024,
        )
        .await
        .unwrap_err();
        assert!(small_err.contains("too small"), "err was: {small_err}");

        // 4. Oversize file exceeding max_bytes is rejected cleanly.
        let big_err = download_whisper_model_from_url(
            &dir,
            "small-q5_1",
            &format!("http://{addr}/good.bin"),
            16,
            64,
        )
        .await
        .unwrap_err();
        assert!(
            big_err.contains("limit") || big_err.contains("maximum"),
            "err was: {big_err}"
        );

        // Confirm no stray .part files remain in dir.
        let leftovers: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains(".part."))
            .collect();
        assert!(leftovers.is_empty(), "leftover part files: {leftovers:?}");

        server.abort();
    }
}
