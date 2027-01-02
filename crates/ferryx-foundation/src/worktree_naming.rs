//! Single source for managed worktree names.
//!
//! New managed worktrees live at `<repo>/.ferryx-worktrees/<ws>/<slug>` on branch
//! `<prefix>/<ws>/<slug>`, where `<prefix>` defaults to `ferryx` and can be configured per
//! repository in `<data>/worktree-settings.json`. Everything that parses names also accepts the
//! legacy Orca layout (`.orca-worktrees`, `orca/<ws>/<slug>`) and the old SSH `wt-<slug>`
//! directory, so existing checkouts and branches keep working without being moved.
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::SystemTime;

/// Directory, under the repository root, that new managed worktrees are created in.
pub const WORKTREE_DIR: &str = ".ferryx-worktrees";
pub const WORKTREE_LOCK_REASON_PREFIX: &str = "ferryx:";
pub const WORKTREE_ARCHIVE_DIR: &str = ".archive";
pub const WORKTREE_TRASH_DIR: &str = ".trash";
pub const WORKTREE_TRASH_RETENTION_DAYS: u64 = 14;

pub fn format_lock_reason(session_id: &str) -> String {
    format!("{WORKTREE_LOCK_REASON_PREFIX}{session_id}")
}

pub fn parse_lock_holder(reason: &str) -> Option<&str> {
    reason
        .strip_prefix(WORKTREE_LOCK_REASON_PREFIX)
        .filter(|id| !id.is_empty())
}

pub fn archive_dir_for(managed_root: &Path, ws_id: &str, slug: &str, ts_ms: u64) -> PathBuf {
    managed_root
        .join(WORKTREE_ARCHIVE_DIR)
        .join(ws_id)
        .join(format!("{slug}-{ts_ms}"))
}

pub fn trash_dir_for(managed_root: &Path, ws_id: &str, slug: &str, ts_ms: u64) -> PathBuf {
    managed_root
        .join(WORKTREE_TRASH_DIR)
        .join(ws_id)
        .join(format!("{slug}-{ts_ms}"))
}

/// True when `path` is a checkout retired into a managed dir's archive or trash (current or
/// legacy dir). Git keeps listing such a checkout until it is pruned; it is never a live row.
pub fn is_retired_checkout(repo_root: &Path, path: &Path) -> bool {
    all_worktree_dirs().any(|dir| {
        let managed = repo_root.join(dir);
        path.starts_with(managed.join(WORKTREE_ARCHIVE_DIR))
            || path.starts_with(managed.join(WORKTREE_TRASH_DIR))
    })
}
/// Directories older builds created managed worktrees in. Recognized, never created anew.
pub const LEGACY_WORKTREE_DIRS: [&str; 1] = [".orca-worktrees"];
/// Branch prefix for repositories with no managed worktrees and no configured prefix.
pub const DEFAULT_BRANCH_PREFIX: &str = "ferryx";
/// Branch prefixes older builds used, index-aligned with [`LEGACY_WORKTREE_DIRS`].
pub const LEGACY_BRANCH_PREFIXES: [&str; 1] = ["orca"];
/// The old SSH layout named a worktree directory `wt-<slug>` directly under the managed dir.
pub const LEGACY_SLUG_DIR_PREFIX: &str = "wt-";
/// File name of the backend-side worktree settings, inside the Ferryx data directory.
pub const SETTINGS_FILE_NAME: &str = "worktree-settings.json";
/// Canonical settings key for automatic per-turn checkpoints on managed worktrees.
pub const AUTO_TURN_CHECKPOINTS_KEY: &str = "ferryx.worktree.autoTurnCheckpoints";
/// Environment override for automatic per-turn checkpoints (`0`/`false`/`off` or `1`/`true`/`on`).
pub const AUTO_TURN_CHECKPOINTS_ENV: &str = "FERRYX_WORKTREE_AUTO_TURN_CHECKPOINTS";
const MAX_PREFIX_LEN: usize = 31;

/// Every managed worktree directory name, current first.
pub fn all_worktree_dirs() -> impl Iterator<Item = &'static str> {
    std::iter::once(WORKTREE_DIR).chain(LEGACY_WORKTREE_DIRS)
}

pub fn is_worktree_dir(name: &str) -> bool {
    all_worktree_dirs().any(|dir| dir == name)
}

/// The built-in branch prefixes, current first.
pub fn builtin_branch_prefixes() -> impl Iterator<Item = &'static str> {
    std::iter::once(DEFAULT_BRANCH_PREFIX).chain(LEGACY_BRANCH_PREFIXES)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrefixError {
    pub reason: String,
}

impl std::fmt::Display for PrefixError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.reason)
    }
}

impl std::error::Error for PrefixError {}

/// Accepts `^[a-z0-9][a-z0-9._-]{0,30}$` that is also a valid Git ref component.
pub fn validate_branch_prefix(prefix: &str) -> Result<(), PrefixError> {
    let bytes = prefix.as_bytes();
    let first_ok = bytes
        .first()
        .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit());
    let rest_ok = bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-'));
    if !first_ok || !rest_ok || bytes.len() > MAX_PREFIX_LEN {
        return Err(PrefixError {
            reason: format!("Branch prefix '{prefix}' must match ^[a-z0-9][a-z0-9._-]{{0,30}}$"),
        });
    }
    if prefix.contains("..") || prefix.ends_with('.') || prefix.ends_with(".lock") {
        return Err(PrefixError {
            reason: format!("Branch prefix '{prefix}' is not a valid Git ref component"),
        });
    }
    Ok(())
}

/// Splits `[refs/heads/]<prefix>/<ws>/<slug...>` when `<prefix>` is one of `prefixes`.
pub fn parse_branch<'a>(
    branch: &str,
    prefixes: impl IntoIterator<Item = &'a str>,
) -> Option<(String, String)> {
    let short = branch.strip_prefix("refs/heads/").unwrap_or(branch);
    let mut parts = short.splitn(3, '/');
    let prefix = parts.next()?;
    let ws = parts.next()?;
    let slug = parts.next()?;
    if ws.is_empty() || slug.is_empty() {
        return None;
    }
    prefixes
        .into_iter()
        .any(|known| known == prefix)
        .then(|| (ws.to_string(), slug.to_string()))
}

/// Parses a branch with every prefix Ferryx knows about: built-in, legacy and configured.
pub fn parse_known_branch(branch: &str) -> Option<(String, String)> {
    let known = known_branch_prefixes();
    parse_branch(branch, known.iter().map(String::as_str))
}

/// Built-in prefixes plus every prefix configured in the settings file of this environment.
pub fn known_branch_prefixes() -> Vec<String> {
    let mut known: Vec<String> = builtin_branch_prefixes().map(str::to_string).collect();
    for prefix in configured_prefixes(settings_path().as_deref()) {
        if !known.contains(&prefix) {
            known.push(prefix);
        }
    }
    known
}

/// Where new worktrees of one repository go and which branch prefix they use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeLayout {
    pub branch_prefix: String,
    pub worktree_dir: &'static str,
}

/// Resolves the layout for `repo_root`.
///
/// A configured prefix wins. Without one, a repository that already has a legacy managed dir
/// keeps the legacy prefix and dir, so one repository never ends up with mixed layouts unless
/// the user changes the setting. Everything else gets the Ferryx names.
pub fn layout_for_repo(settings: Option<&Path>, repo_root: &Path) -> WorktreeLayout {
    let configured = configured_prefix(settings, repo_root);
    let legacy = LEGACY_WORKTREE_DIRS
        .into_iter()
        .zip(LEGACY_BRANCH_PREFIXES)
        .find(|(dir, _)| repo_root.join(dir).is_dir());
    match (configured, legacy) {
        (Some(prefix), Some((dir, legacy_prefix))) if prefix == legacy_prefix => WorktreeLayout {
            branch_prefix: prefix,
            worktree_dir: dir,
        },
        (Some(prefix), _) => WorktreeLayout {
            branch_prefix: prefix,
            worktree_dir: WORKTREE_DIR,
        },
        (None, Some((dir, legacy_prefix))) => WorktreeLayout {
            branch_prefix: legacy_prefix.to_string(),
            worktree_dir: dir,
        },
        (None, None) => WorktreeLayout {
            branch_prefix: DEFAULT_BRANCH_PREFIX.to_string(),
            worktree_dir: WORKTREE_DIR,
        },
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorktreeSettings {
    #[serde(default)]
    pub version: u32,
    /// Global default for `ferryx.worktree.autoTurnCheckpoints` (defaults to `true` when absent).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_turn_checkpoints: Option<bool>,
    /// Keyed by the canonical repository root.
    #[serde(default)]
    pub repos: BTreeMap<String, RepoWorktreeSettings>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RepoWorktreeSettings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch_prefix: Option<String>,
    /// Typed into the first shell of every new worktree of this repository.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub setup_command: Option<String>,
    /// Per-repository override for automatic per-turn checkpoints (`None` inherits global default).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_turn_checkpoints: Option<bool>,
}

impl RepoWorktreeSettings {
    fn is_empty(&self) -> bool {
        self.branch_prefix.is_none()
            && self.setup_command.is_none()
            && self.auto_turn_checkpoints.is_none()
    }
}

const MAX_SETUP_COMMAND_BYTES: usize = 1024;

/// Accepts a single-line command of 1-1024 bytes after trimming, with no NUL, CR or LF.
pub fn validate_setup_command(command: &str) -> Result<(), PrefixError> {
    let trimmed = command.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_SETUP_COMMAND_BYTES {
        return Err(PrefixError {
            reason: format!("Setup command must be 1-{MAX_SETUP_COMMAND_BYTES} bytes"),
        });
    }
    if trimmed.contains(['\0', '\r', '\n']) {
        return Err(PrefixError {
            reason: "Setup command must be a single line".into(),
        });
    }
    Ok(())
}

/// The Ferryx data directory: `FERRYX_DATA_DIR`, else the per-user platform location.
pub fn data_dir_with_env(lookup: impl Fn(&str) -> Option<std::ffi::OsString>) -> Option<PathBuf> {
    if let Some(dir) = lookup("FERRYX_DATA_DIR") {
        return Some(PathBuf::from(dir));
    }
    #[cfg(windows)]
    {
        lookup("LOCALAPPDATA")
            .map(|base| PathBuf::from(base).join("Ferryx"))
            .or_else(|| lookup("USERPROFILE").map(|base| PathBuf::from(base).join(".ferryx")))
    }
    #[cfg(not(windows))]
    {
        lookup("HOME")
            .or_else(|| lookup("USERPROFILE"))
            .map(|base| PathBuf::from(base).join(".ferryx"))
    }
}

/// `<data>/worktree-settings.json` for the current environment.
pub fn settings_path() -> Option<PathBuf> {
    data_dir_with_env(|key| std::env::var_os(key)).map(|dir| dir.join(SETTINGS_FILE_NAME))
}

/// Reads the settings; a missing or malformed file reads as empty settings.
pub fn load_settings(path: &Path) -> WorktreeSettings {
    std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn repo_key(repo_root: &Path) -> String {
    repo_root.to_string_lossy().into_owned()
}

/// The valid prefix configured for `repo_root`, if any.
pub fn configured_prefix(settings: Option<&Path>, repo_root: &Path) -> Option<String> {
    let settings = load_settings(settings?);
    settings
        .repos
        .get(&repo_key(repo_root))
        .and_then(|repo| repo.branch_prefix.clone())
        .filter(|prefix| validate_branch_prefix(prefix).is_ok())
}

/// The valid setup command configured for `repo_root`, if any.
pub fn configured_setup_command(settings: Option<&Path>, repo_root: &Path) -> Option<String> {
    let settings = load_settings(settings?);
    settings
        .repos
        .get(&repo_key(repo_root))
        .and_then(|repo| repo.setup_command.clone())
        .filter(|command| validate_setup_command(command).is_ok())
}

fn parse_bool_override(raw: &std::ffi::OsStr) -> Option<bool> {
    match raw.to_string_lossy().trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

/// Resolves `ferryx.worktree.autoTurnCheckpoints` for `repo_root` with an injectable env lookup.
/// Precedence: env override -> repo setting -> global setting -> default `true`.
pub fn configured_auto_turn_checkpoints_with_env(
    settings: Option<&Path>,
    repo_root: &Path,
    env: impl Fn(&str) -> Option<std::ffi::OsString>,
) -> bool {
    if let Some(value) = env(AUTO_TURN_CHECKPOINTS_ENV).and_then(|v| parse_bool_override(&v)) {
        return value;
    }
    let Some(path) = settings else {
        return true;
    };
    let loaded = load_settings(path);
    if let Some(repo_setting) = loaded
        .repos
        .get(&repo_key(repo_root))
        .and_then(|repo| repo.auto_turn_checkpoints)
    {
        return repo_setting;
    }
    loaded.auto_turn_checkpoints.unwrap_or(true)
}

/// Whether automatic per-turn checkpoints are enabled for `repo_root` (defaults to `true`).
pub fn configured_auto_turn_checkpoints(settings: Option<&Path>, repo_root: &Path) -> bool {
    configured_auto_turn_checkpoints_with_env(settings, repo_root, |key| std::env::var_os(key))
}

/// Stores (or clears, with `None`) the per-repository auto-turn checkpoint setting.
pub fn write_repo_auto_turn_checkpoints(
    path: &Path,
    repo_root: &Path,
    enabled: Option<bool>,
) -> std::io::Result<()> {
    update_repo_settings(path, repo_root, |repo| {
        repo.auto_turn_checkpoints = enabled;
    })
}

/// Stores (or clears, with `None`) the global default auto-turn checkpoint setting.
pub fn write_global_auto_turn_checkpoints(
    path: &Path,
    enabled: Option<bool>,
) -> std::io::Result<()> {
    update_settings(path, |settings| {
        settings.auto_turn_checkpoints = enabled;
    })
}

/// Stores (or clears, with `None`) the prefix for `repo_root`. Validate before calling.
pub fn write_configured_prefix(
    path: &Path,
    repo_root: &Path,
    prefix: Option<&str>,
) -> std::io::Result<()> {
    update_repo_settings(path, repo_root, |repo| {
        repo.branch_prefix = prefix.map(str::to_string);
    })
}

/// Stores (or clears, with `None`) both the prefix and the trimmed setup command of
/// `repo_root` in one locked write. Validate both before calling.
pub fn write_repo_settings(
    path: &Path,
    repo_root: &Path,
    prefix: Option<&str>,
    setup_command: Option<&str>,
) -> std::io::Result<()> {
    update_repo_settings(path, repo_root, |repo| {
        repo.branch_prefix = prefix.map(str::to_string);
        repo.setup_command = setup_command.map(|command| command.trim().to_string());
    })
}

/// Stores prefix, setup command, and optionally updates `auto_turn_checkpoints` in one locked write.
/// When `auto_turn_checkpoints` is `None`, the existing per-repo value is preserved.
pub fn write_repo_settings_full(
    path: &Path,
    repo_root: &Path,
    prefix: Option<&str>,
    setup_command: Option<&str>,
    auto_turn_checkpoints: Option<bool>,
) -> std::io::Result<()> {
    update_repo_settings(path, repo_root, |repo| {
        repo.branch_prefix = prefix.map(str::to_string);
        repo.setup_command = setup_command.map(|command| command.trim().to_string());
        if let Some(enabled) = auto_turn_checkpoints {
            repo.auto_turn_checkpoints = Some(enabled);
        }
    })
}

/// Locked read-modify-write of the settings file.
fn update_settings(path: &Path, update: impl FnOnce(&mut WorktreeSettings)) -> std::io::Result<()> {
    let _write_guard = SETTINGS_WRITE_LOCK
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    let mut settings = load_settings(path);
    settings.version = 1;
    update(&mut settings);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let bytes = serde_json::to_vec_pretty(&settings)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let temp = path.with_extension(format!("json.{}.{}.tmp", std::process::id(), seq));
    std::fs::write(&temp, bytes)?;
    std::fs::rename(&temp, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&temp);
    })?;
    // Publish after rename; readers that raced this write retain an older generation.
    SETTINGS_WRITE_GEN.fetch_add(1, Ordering::Release);
    Ok(())
}

/// Locked read-modify-write of one repository's settings; an emptied entry is removed.
fn update_repo_settings(
    path: &Path,
    repo_root: &Path,
    update: impl FnOnce(&mut RepoWorktreeSettings),
) -> std::io::Result<()> {
    let key = repo_key(repo_root);
    update_settings(path, |settings| {
        let mut repo = settings.repos.remove(&key).unwrap_or_default();
        update(&mut repo);
        if !repo.is_empty() {
            settings.repos.insert(key, repo);
        }
    })
}

static SETTINGS_WRITE_LOCK: Mutex<()> = Mutex::new(());
static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);
static SETTINGS_WRITE_GEN: AtomicU64 = AtomicU64::new(0);
type PrefixCache = Option<(PathBuf, Option<SystemTime>, u64, Vec<String>)>;
static PREFIX_CACHE: Mutex<PrefixCache> = Mutex::new(None);

/// Every valid prefix configured for any repository, cached by mtime and in-process generation.
pub fn configured_prefixes(settings: Option<&Path>) -> Vec<String> {
    let Some(path) = settings else {
        return Vec::new();
    };
    let mut cache = PREFIX_CACHE
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    // Capture before reading so a concurrent write cannot stamp stale data as current.
    let generation = SETTINGS_WRITE_GEN.load(Ordering::Acquire);
    let modified = std::fs::metadata(path).and_then(|m| m.modified()).ok();
    if let Some((cached_path, cached_modified, cached_generation, prefixes)) = cache.as_ref() {
        if cached_path == path
            && *cached_modified == modified
            && modified.is_some()
            && *cached_generation == generation
        {
            return prefixes.clone();
        }
    }
    let mut prefixes: Vec<String> = load_settings(path)
        .repos
        .into_values()
        .filter_map(|repo| repo.branch_prefix)
        .filter(|prefix| validate_branch_prefix(prefix).is_ok())
        .collect();
    prefixes.sort();
    prefixes.dedup();
    *cache = Some((path.to_path_buf(), modified, generation, prefixes.clone()));
    prefixes
}

/// `<dir>/<ws>/<slug>` with `/` separators.
pub fn worktree_rel_path(dir: &str, ws: &str, slug: &str) -> String {
    format!("{dir}/{ws}/{slug}")
}

/// The root-anchored `info/exclude` pattern for one directory under the repository root.
pub fn exclude_pattern(rel_dir: &str) -> String {
    format!("/{}/", rel_dir.trim_matches('/'))
}

/// Exclude patterns for a new managed worktree under `current_dir`: that dir, plus every legacy
/// managed dir already present in `repo_root`.
pub fn managed_exclude_patterns(repo_root: &Path, current_dir: &str) -> Vec<String> {
    let mut patterns = vec![exclude_pattern(current_dir)];
    for dir in all_worktree_dirs() {
        if dir != current_dir && repo_root.join(dir).is_dir() {
            patterns.push(exclude_pattern(dir));
        }
    }
    patterns
}

/// `<common_dir>/info/exclude`, resolving a relative `git rev-parse --git-common-dir` result
/// against the directory git ran in.
pub fn exclude_file(git_cwd: &Path, common_dir_output: &str) -> PathBuf {
    let common = PathBuf::from(common_dir_output.trim());
    let common = if common.is_absolute() {
        common
    } else {
        git_cwd.join(common)
    };
    common.join("info").join("exclude")
}

/// Appends each pattern missing from the repository-local `info/exclude` file and returns how
/// many were added. Running it again adds nothing. Only `info/exclude` is written; tracked
/// files such as `.gitignore` are never touched.
pub fn ensure_excluded(exclude_file: &Path, patterns: &[String]) -> std::io::Result<usize> {
    let existing = match std::fs::read_to_string(exclude_file) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error),
    };
    let present = |pattern: &str| {
        let bare = pattern.trim_matches('/');
        existing.lines().map(str::trim).any(|line| {
            line == pattern
                || line == bare
                || line.strip_prefix('/') == Some(bare)
                || line.strip_suffix('/') == Some(bare)
        })
    };
    let mut addition = String::new();
    for pattern in patterns {
        if !present(pattern) && !addition.lines().any(|line| line == pattern) {
            addition.push_str(pattern);
            addition.push('\n');
        }
    }
    if addition.is_empty() {
        return Ok(0);
    }
    if !existing.is_empty() && !existing.ends_with('\n') {
        addition.insert(0, '\n');
    }
    if let Some(parent) = exclude_file.parent() {
        std::fs::create_dir_all(parent)?;
    }
    use std::io::Write as _;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(exclude_file)?;
    file.write_all(addition.as_bytes())?;
    Ok(addition.lines().filter(|line| !line.is_empty()).count())
}

/// The text before the first managed worktree dir component of `path` (either separator).
pub fn split_repo_root(path: &str) -> Option<&str> {
    let bytes = path.as_bytes();
    let mut best: Option<usize> = None;
    for dir in all_worktree_dirs() {
        let mut from = 0;
        while let Some(found) = path[from..].find(dir) {
            let index = from + found;
            let end = index + dir.len();
            let before_ok = index > 0 && matches!(bytes[index - 1], b'/' | b'\\');
            let after_ok = end == bytes.len() || matches!(bytes[end], b'/' | b'\\');
            if before_ok && after_ok {
                let root_end = index - 1;
                best = Some(best.map_or(root_end, |b| b.min(root_end)));
                break;
            }
            from = index + 1;
        }
    }
    best.map(|end| &path[..end])
}

fn components(path: &str) -> Vec<&str> {
    path.split(['/', '\\']).collect()
}

fn subpath(rest: &[&str]) -> Option<String> {
    let sub: Vec<&str> = rest.iter().copied().filter(|s| !s.is_empty()).collect();
    (!sub.is_empty()).then(|| sub.join("/"))
}

/// When `path` lies inside the managed worktree for `slug` (`<dir>/<ws>/<slug>` in any managed
/// dir, or the legacy `<dir>/wt-<slug>`), returns the subdirectory below the worktree root
/// (`None` for the root itself). Returns `None` when `path` is not inside such a worktree.
pub fn managed_worktree_subdir(path: &str, slug: &str) -> Option<Option<String>> {
    let comps = components(path);
    let slug_parts: Vec<&str> = slug.split('/').collect();
    let legacy = format!("{LEGACY_SLUG_DIR_PREFIX}{slug}");
    let legacy_parts: Vec<&str> = legacy.split('/').collect();
    for (index, comp) in comps.iter().enumerate() {
        if !is_worktree_dir(comp) {
            continue;
        }
        let rest = &comps[index + 1..];
        if rest.len() >= legacy_parts.len() && rest[..legacy_parts.len()] == legacy_parts[..] {
            return Some(subpath(&rest[legacy_parts.len()..]));
        }
        let n = slug_parts.len();
        if rest.len() > n && !rest[0].is_empty() && rest[1..=n] == slug_parts[..] {
            return Some(subpath(&rest[n + 1..]));
        }
    }
    None
}

/// Resolves the worktree slug from an explicit slug or by inferring it from a target working
/// directory inside a managed worktree.
pub fn infer_worktree_slug(
    explicit_slug: Option<&str>,
    target_cwd: Option<&Path>,
) -> Option<String> {
    explicit_slug
        .map(str::to_owned)
        .or_else(|| target_cwd.and_then(|cwd| infer_slug(&cwd.to_string_lossy())))
}

/// The first slug segment of a path inside a managed worktree, from either layout.
pub fn infer_slug(path: &str) -> Option<String> {
    let comps = components(path);
    for (index, comp) in comps.iter().enumerate() {
        if !is_worktree_dir(comp) {
            continue;
        }
        let rest = &comps[index + 1..];
        if let Some(slug) = rest
            .first()
            .and_then(|first| first.strip_prefix(LEGACY_SLUG_DIR_PREFIX))
            .filter(|slug| !slug.is_empty())
        {
            return Some(slug.to_string());
        }
        if rest.len() >= 2 && !rest[0].is_empty() && !rest[1].is_empty() {
            return Some(rest[1].to_string());
        }
    }
    None
}

/// The full slug of a managed worktree root path, from either layout.
pub fn slug_from_worktree_path(path: &str) -> Option<String> {
    let comps = components(path);
    let index = comps.iter().rposition(|comp| is_worktree_dir(comp))?;
    let rest: Vec<&str> = comps[index + 1..]
        .iter()
        .copied()
        .filter(|s| !s.is_empty())
        .collect();
    match rest.as_slice() {
        [single] => single
            .strip_prefix(LEGACY_SLUG_DIR_PREFIX)
            .filter(|slug| !slug.is_empty())
            .map(str::to_string),
        [_ws, slug @ ..] if !slug.is_empty() => Some(slug.join("/")),
        _ => None,
    }
}

/// The spelling of a worktree path the clients hash; mirrors `canonicalWirePath` of `layoutSync.ts`.
fn canonical_wire_path(path: &str) -> String {
    let bytes = path.as_bytes();
    let drive = bytes.len() > 2
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/');
    if !drive && !path.starts_with(r"\\?\") {
        return path.trim_end_matches('/').to_owned();
    }
    let path = path.replace('\\', "/").to_lowercase();
    let plain = match path.strip_prefix("//?/unc/") {
        Some(share) => format!("//{share}"),
        None => path.strip_prefix("//?/").unwrap_or(&path).to_owned(),
    };
    plain.trim_end_matches('/').to_owned()
}

/// The folder below a managed worktree dir that holds the worktrees of a project. An SSH project's id
/// is no folder name; its desktop shortens it.
fn worktree_folder(workspace_id: &str) -> String {
    match workspace_id.strip_prefix("ssh:") {
        Some(id) => format!("ssh-{}", id.chars().take(12).collect::<String>()),
        None => workspace_id.to_owned(),
    }
}

/// Whether `wt:<slug>` is a key every client and daemon takes.
fn is_key_slug(slug: &str) -> bool {
    (1..=128).contains(&slug.len())
        && !slug.contains("..")
        && slug
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

/// `ext:` and a digest of a worktree path; mirrors `worktreePathDigest` of `layoutSync.ts`: two seeded
/// FNV-1a passes over UTF-16 units.
pub fn worktree_digest_key(path: &str) -> String {
    let canonical = canonical_wire_path(path);
    let hash = |seed: u32| {
        canonical.encode_utf16().fold(seed, |hash, unit| {
            (hash ^ u32::from(unit)).wrapping_mul(0x0100_0193)
        })
    };
    format!("ext:{:08x}{:08x}", hash(0x811c_9dc5), hash(0x9e37_79b9))
}

/// The key of the shared layout of a worktree that is not the main checkout; mirrors
/// `wireWorktreeKey` of `layoutSync.ts`. A worktree in the folder of its own project is `wt:<slug>`.
/// Every other one has the digest of its path: a folder that another project id left behind can have
/// the same slug, and a key cannot hold every slug.
pub fn worktree_layout_key(path: &str, workspace_id: &str) -> String {
    let parts = components(path);
    let below: Vec<&str> = parts
        .iter()
        .rposition(|part| is_worktree_dir(part))
        .map(|at| &parts[at + 1..])
        .unwrap_or_default()
        .iter()
        .copied()
        .filter(|part| !part.is_empty())
        .collect();
    if let [folder, slug] = below[..] {
        if folder == worktree_folder(workspace_id) && is_key_slug(slug) {
            return format!("wt:{slug}");
        }
    }
    worktree_digest_key(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The table of `names for the project %s the worktree %s` in `layoutSync.test.ts`.
    #[test]
    fn a_worktree_has_the_key_the_clients_use() {
        for (workspace, path, key) in [
            ("ws", "/repo/.ferryx-worktrees/ws/feat-1", "wt:feat-1"),
            ("ws", r"C:\repo\.ferryx-worktrees\ws\feat-1\", "wt:feat-1"),
            ("ws", "/repo/.orca-worktrees/ws/old", "wt:old"),
            (
                "ssh:0123456789abcdef",
                "/repo/.ferryx-worktrees/ssh-0123456789ab/feat",
                "wt:feat",
            ),
            ("ws", "/repo/side/", "ext:268c576ca5482ab0"),
            ("ws", "/repo/\u{ac00}", "ext:d46c87959b02b7b1"),
            ("ws", r"\\?\C:\Repo\Side", "ext:b2114a05b67cbde9"),
            ("ws", "/repo/wt/feat", "ext:a02f472d64efd099"),
            ("ws", r"C:\Repo\wt\Feat", "ext:7b5d2652bc11432e"),
            ("ws", r"\\?\c:\repo\wt\feat\", "ext:7b5d2652bc11432e"),
            ("ws", r"\\?\UNC\Host\share\Feat", "ext:6502db4a08d97a26"),
        ] {
            assert_eq!(worktree_layout_key(path, workspace), key, "{path}");
        }
        let mut keys = std::collections::HashSet::new();
        for path in [
            "/repo/.ferryx-worktrees/old/feat-1",
            "/repo/.orca-worktrees/wt-old",
            "/repo/.ferryx-worktrees/ssh-0123456789ab/feat",
            "/repo/.ferryx-worktrees/ws/fix/login",
            "/repo/.ferryx-worktrees/ws/\u{b85c}\u{adf8}\u{c778}",
            "/repo/.ferryx-worktrees/ws/a..b",
            "/repo/.ferryx-worktrees/ws",
        ] {
            let key = worktree_layout_key(path, "ws");
            assert!(key.starts_with("ext:"), "{path}");
            assert!(keys.insert(key), "{path}");
        }
    }

    struct SettingsDir(PathBuf);

    impl SettingsDir {
        fn new() -> Self {
            let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir()
                .join(format!("ferryx-naming-test-{}-{seq}", std::process::id()));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }

        fn settings_path(&self) -> PathBuf {
            self.0.join(SETTINGS_FILE_NAME)
        }
    }

    impl Drop for SettingsDir {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).expect("remove settings test directory");
        }
    }

    #[test]
    fn concurrent_prefix_writes_preserve_repos_and_refresh_cached_prefixes() {
        const WRITERS: usize = 8;
        let dir = SettingsDir::new();
        let path = dir.settings_path();
        let start = std::sync::Barrier::new(WRITERS);
        std::thread::scope(|scope| {
            for index in 0..WRITERS {
                let path = &path;
                let start = &start;
                scope.spawn(move || {
                    let repo = PathBuf::from(format!("repo-{index}"));
                    start.wait();
                    for round in 0..8 {
                        let prefix = format!("team-{index}-{round}");
                        write_configured_prefix(path, &repo, Some(&prefix)).unwrap();
                        assert!(configured_prefixes(Some(path)).contains(&prefix));
                    }
                });
            }
        });
        let settings = load_settings(&path);
        assert_eq!(settings.version, 1);
        assert_eq!(settings.repos.len(), WRITERS);
        let expected: Vec<String> = (0..WRITERS).map(|i| format!("team-{i}-7")).collect();
        assert_eq!(configured_prefixes(Some(&path)), expected);
        assert_eq!(std::fs::read_dir(&dir.0).unwrap().count(), 1);
    }

    #[test]
    fn prefix_cache_refreshes_when_writes_have_identical_mtimes() {
        let dir = SettingsDir::new();
        let path = dir.settings_path();
        let repo = dir.0.join("repo");
        let modified = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        for prefix in [Some("first"), Some("other"), None] {
            write_configured_prefix(&path, &repo, prefix).unwrap();
            std::fs::File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_times(std::fs::FileTimes::new().set_modified(modified))
                .unwrap();
            assert_eq!(
                std::fs::metadata(&path).unwrap().modified().unwrap(),
                modified
            );
            let expected: Vec<String> = prefix.into_iter().map(str::to_string).collect();
            assert_eq!(configured_prefixes(Some(&path)), expected);
        }
    }

    #[test]
    fn prefix_write_cleans_up_temp_file_when_rename_fails() {
        let dir = SettingsDir::new();
        let path = dir.settings_path();
        std::fs::create_dir(&path).unwrap();
        assert!(write_configured_prefix(&path, &dir.0.join("repo"), Some("team")).is_err());
        assert_eq!(std::fs::read_dir(&dir.0).unwrap().count(), 1);
    }

    #[test]
    fn setup_command_is_stored_beside_the_prefix_and_cleared_on_its_own() {
        let dir = SettingsDir::new();
        let path = dir.settings_path();
        let repo = dir.0.join("repo");
        write_repo_settings(&path, &repo, None, Some("  bun install  ")).unwrap();
        assert_eq!(
            configured_setup_command(Some(&path), &repo).as_deref(),
            Some("bun install")
        );
        // Setting the prefix keeps the command, and the reverse.
        write_configured_prefix(&path, &repo, Some("team")).unwrap();
        assert_eq!(
            configured_setup_command(Some(&path), &repo).as_deref(),
            Some("bun install")
        );
        write_repo_settings(&path, &repo, Some("team"), Some("make setup")).unwrap();
        assert_eq!(
            configured_prefix(Some(&path), &repo).as_deref(),
            Some("team")
        );
        // Clearing the prefix keeps the command; clearing both drops the repository entry.
        write_configured_prefix(&path, &repo, None).unwrap();
        assert_eq!(configured_prefix(Some(&path), &repo), None);
        assert_eq!(
            configured_setup_command(Some(&path), &repo).as_deref(),
            Some("make setup")
        );
        write_repo_settings(&path, &repo, None, None).unwrap();
        assert_eq!(configured_setup_command(Some(&path), &repo), None);
        assert!(load_settings(&path).repos.is_empty());
    }

    #[test]
    fn setup_command_validation_refuses_multi_line_and_oversized_commands() {
        for ok in [
            "bun install",
            "  make  ",
            "echo ferryx-setup-ok > .setup-ran",
        ] {
            assert!(validate_setup_command(ok).is_ok(), "{ok}");
        }
        let oversized = "x".repeat(1025);
        for bad in ["", "   ", "a\nb", "a\rb", "a\0b", oversized.as_str()] {
            assert!(validate_setup_command(bad).is_err(), "{bad:?}");
        }
        assert!(validate_setup_command(&"x".repeat(1024)).is_ok());
    }

    #[test]
    fn settings_written_before_the_setup_command_still_load() {
        let dir = SettingsDir::new();
        let path = dir.settings_path();
        std::fs::write(
            &path,
            r#"{"version":1,"repos":{"/srv/repo":{"branchPrefix":"team"}}}"#,
        )
        .unwrap();
        let repo = Path::new("/srv/repo");
        assert_eq!(
            configured_prefix(Some(&path), repo).as_deref(),
            Some("team")
        );
        assert_eq!(configured_setup_command(Some(&path), repo), None);
        // A stored command that no longer validates reads as unset.
        std::fs::write(
            &path,
            r#"{"version":1,"repos":{"/srv/repo":{"setupCommand":"a\nb"}}}"#,
        )
        .unwrap();
        assert_eq!(configured_setup_command(Some(&path), repo), None);
    }

    #[test]
    fn prefix_validation_follows_the_documented_pattern() {
        for ok in ["ferryx", "orca", "a", "team-1", "x.y_z", "0abc"] {
            assert!(validate_branch_prefix(ok).is_ok(), "{ok}");
        }
        for bad in [
            "",
            "Bad Prefix!",
            "-x",
            ".x",
            "_x",
            "UPPER",
            "a/b",
            "a..b",
            "a.",
            "a.lock",
            "abcdefghijklmnopqrstuvwxyzabcdef",
        ] {
            assert!(validate_branch_prefix(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn branch_parsing_accepts_current_and_legacy_prefixes() {
        let known = || builtin_branch_prefixes();
        assert_eq!(
            parse_branch("refs/heads/ferryx/ws/a/b", known()),
            Some(("ws".into(), "a/b".into()))
        );
        assert_eq!(
            parse_branch("orca/ws/a", known()),
            Some(("ws".into(), "a".into()))
        );
        assert_eq!(parse_branch("feature/ws/a", known()), None);
        assert_eq!(parse_branch("ferryx/ws", known()), None);
    }

    #[test]
    fn path_helpers_recognize_every_layout() {
        assert_eq!(
            split_repo_root("/srv/repo/.ferryx-worktrees/ws/a"),
            Some("/srv/repo")
        );
        assert_eq!(
            split_repo_root("/srv/repo/.orca-worktrees/wt-a"),
            Some("/srv/repo")
        );
        assert_eq!(
            split_repo_root(r"C:\repo\.orca-worktrees\wt-a\sub"),
            Some(r"C:\repo")
        );
        assert_eq!(split_repo_root("/srv/repo/x.ferryx-worktrees/a"), None);
        assert_eq!(split_repo_root("/srv/repo"), None);

        assert_eq!(
            managed_worktree_subdir("/r/.ferryx-worktrees/ws/feat/src/lib", "feat"),
            Some(Some("src/lib".into()))
        );
        assert_eq!(
            managed_worktree_subdir(".ferryx-worktrees/ws/feat", "feat"),
            Some(None)
        );
        assert_eq!(
            managed_worktree_subdir(r"C:\r\.orca-worktrees\wt-feat\sub", "feat"),
            Some(Some("sub".into()))
        );
        assert_eq!(
            managed_worktree_subdir("/r/.orca-worktrees/ws/feat", "feat"),
            Some(None)
        );
        assert_eq!(
            managed_worktree_subdir("/r/.ferryx-worktrees/ws/other", "feat"),
            None
        );

        assert_eq!(
            infer_slug("/r/.ferryx-worktrees/ws/feat/sub").as_deref(),
            Some("feat")
        );
        assert_eq!(
            infer_slug("/r/.orca-worktrees/wt-feat/sub").as_deref(),
            Some("feat")
        );
        assert_eq!(infer_slug("/r/src").as_deref(), None);

        assert_eq!(
            slug_from_worktree_path("/r/.ferryx-worktrees/ssh-ab/a/b").as_deref(),
            Some("a/b")
        );
        assert_eq!(
            slug_from_worktree_path(r"C:\r\.orca-worktrees\wt-feat").as_deref(),
            Some("feat")
        );
        assert_eq!(slug_from_worktree_path("/r/plain").as_deref(), None);
    }

    #[test]
    fn auto_turn_checkpoints_default_true_and_honor_repo_global_and_env_overrides() {
        let dir = SettingsDir::new();
        let path = dir.settings_path();
        let repo_a = dir.0.join("repo-a");
        let repo_b = dir.0.join("repo-b");
        let no_env = |_: &str| None;

        // Default is true when settings file is absent.
        assert!(configured_auto_turn_checkpoints_with_env(
            Some(&path),
            &repo_a,
            no_env
        ));
        assert!(configured_auto_turn_checkpoints_with_env(
            None, &repo_a, no_env
        ));

        // Global false disables both repos unless overridden per-repo.
        write_global_auto_turn_checkpoints(&path, Some(false)).unwrap();
        assert!(!configured_auto_turn_checkpoints_with_env(
            Some(&path),
            &repo_a,
            no_env
        ));
        assert!(!configured_auto_turn_checkpoints_with_env(
            Some(&path),
            &repo_b,
            no_env
        ));

        // Repo-level true overrides global false.
        write_repo_auto_turn_checkpoints(&path, &repo_a, Some(true)).unwrap();
        assert!(configured_auto_turn_checkpoints_with_env(
            Some(&path),
            &repo_a,
            no_env
        ));
        assert!(!configured_auto_turn_checkpoints_with_env(
            Some(&path),
            &repo_b,
            no_env
        ));

        // Env override takes precedence over both.
        assert!(!configured_auto_turn_checkpoints_with_env(
            Some(&path),
            &repo_a,
            |key| (key == AUTO_TURN_CHECKPOINTS_ENV).then(|| "false".into())
        ));
        assert!(configured_auto_turn_checkpoints_with_env(
            Some(&path),
            &repo_b,
            |key| (key == AUTO_TURN_CHECKPOINTS_ENV).then(|| "1".into())
        ));
    }
}
