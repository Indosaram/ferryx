//! Detection and parsing of external worktree configuration files (`t3.json`, `conductor.json`,
//! and `.cursor/worktrees.json`) with strict path-jail validation.
//!
//! Safety rules match [`super::hydrate`]:
//! - Config files must be regular files (never symlinks, and never traversed through symlinked
//!   parent directories) of at most 64 KiB.
//! - Invalid JSON and non-object roots are rejected with warnings instead of panicking or silently
//!   accepting partial garbage.
//! - Copy globs reject absolute paths, drive/UNC prefixes, backslashes, home-relative `~` paths,
//!   control characters, `.` / `..` traversal, `.git`, negations (`!`), and repo-local symlink
//!   escapes.
//! - Commands (`setup`, `run`, `archive`) are parsed as plain strings and are NEVER executed here.

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// Maximum accepted size for any external worktree configuration file (64 KiB).
pub const MAX_EXTERNAL_CONFIG_BYTES: u64 = 64 * 1024;

pub const T3_CONFIG_PATH: &str = "t3.json";
pub const CONDUCTOR_CONFIG_PATH: &str = "conductor.json";
pub const CURSOR_CONFIG_PATH: &str = ".cursor/worktrees.json";

/// Known external worktree configuration sources in deterministic precedence order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ExternalConfigSource {
    T3,
    Conductor,
    Cursor,
}

impl ExternalConfigSource {
    /// All supported external config sources ordered from highest to lowest precedence.
    pub const ALL: [Self; 3] = [Self::T3, Self::Conductor, Self::Cursor];

    /// Repository-relative path using `/` separators.
    pub const fn rel_path(self) -> &'static str {
        match self {
            Self::T3 => T3_CONFIG_PATH,
            Self::Conductor => CONDUCTOR_CONFIG_PATH,
            Self::Cursor => CURSOR_CONFIG_PATH,
        }
    }
}

/// Normalized representation of an external worktree config file.
///
/// Commands are stored verbatim (trimmed) for downstream display/preview or explicit user-approved
/// execution; this module never executes them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExternalWorktreeConfig {
    pub source: ExternalConfigSource,
    pub config_path: String,
    pub copy_globs: Vec<String>,
    pub setup_commands: Vec<String>,
    pub run_commands: Vec<String>,
    pub archive_commands: Vec<String>,
    pub warnings: Vec<String>,
}

impl ExternalWorktreeConfig {
    pub fn empty(source: ExternalConfigSource) -> Self {
        Self {
            source,
            config_path: source.rel_path().to_string(),
            copy_globs: Vec::new(),
            setup_commands: Vec::new(),
            run_commands: Vec::new(),
            archive_commands: Vec::new(),
            warnings: Vec::new(),
        }
    }
}

/// Detects and parses all external worktree config files present under `repo_root` in deterministic
/// precedence order (`t3.json`, `conductor.json`, `.cursor/worktrees.json`).
pub fn detect_external_configs(repo_root: &Path) -> Vec<ExternalWorktreeConfig> {
    ExternalConfigSource::ALL
        .into_iter()
        .filter_map(|source| parse_external_config(repo_root, source))
        .collect()
}

/// Detects the highest-precedence external worktree config under `repo_root` (`t3.json` >
/// `conductor.json` > `.cursor/worktrees.json`).
///
/// When multiple external config files exist in the same repository, a warning is appended to the
/// selected config noting the additional config files that were skipped.
pub fn detect_primary_external_config(repo_root: &Path) -> Option<ExternalWorktreeConfig> {
    let mut configs = detect_external_configs(repo_root);
    if configs.is_empty() {
        return None;
    }
    let mut primary = configs.remove(0);
    if !configs.is_empty() {
        let others: Vec<&'static str> = configs.iter().map(|cfg| cfg.source.rel_path()).collect();
        primary.warnings.push(format!(
            "multiple external worktree configs detected; using '{}' over {}",
            primary.source.rel_path(),
            others.join(", ")
        ));
    }
    Some(primary)
}

/// Reads and parses a single external worktree config file at `repo_root`, returning `None` only
/// when the config file does not exist.
///
/// Safety violations (symlink traversal/escape, oversized file, invalid JSON, unsafe globs) are
/// recorded in `warnings` rather than silently accepted.
pub fn parse_external_config(
    repo_root: &Path,
    source: ExternalConfigSource,
) -> Option<ExternalWorktreeConfig> {
    parse_external_config_for_os(repo_root, source, cfg!(windows))
}

fn parse_external_config_for_os(
    repo_root: &Path,
    source: ExternalConfigSource,
    is_windows: bool,
) -> Option<ExternalWorktreeConfig> {
    let canonical_root = match fs::canonicalize(repo_root) {
        Ok(path) if path.is_dir() => path,
        Ok(_) => {
            let mut cfg = ExternalWorktreeConfig::empty(source);
            cfg.warnings.push(format!(
                "repository root '{}' is not a directory",
                repo_root.display()
            ));
            return Some(cfg);
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => return None,
        Err(error) => {
            let mut cfg = ExternalWorktreeConfig::empty(source);
            cfg.warnings.push(format!(
                "failed to resolve repository root '{}': {error}",
                repo_root.display()
            ));
            return Some(cfg);
        }
    };

    let rel_path = source.rel_path();
    let segments: Vec<&str> = rel_path.split('/').collect();
    let mut current = canonical_root.clone();

    for (idx, segment) in segments.iter().enumerate() {
        current.push(segment);
        let is_last = idx + 1 == segments.len();
        let meta = match fs::symlink_metadata(&current) {
            Ok(meta) => meta,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return None,
            Err(error) => {
                let mut cfg = ExternalWorktreeConfig::empty(source);
                cfg.warnings
                    .push(format!("failed to inspect '{rel_path}': {error}"));
                return Some(cfg);
            }
        };

        if meta.file_type().is_symlink() {
            let mut cfg = ExternalWorktreeConfig::empty(source);
            let reason = match fs::canonicalize(&current) {
                Ok(target) if !target.starts_with(&canonical_root) => {
                    "symlink escapes repository root"
                }
                _ => "symlinks are not allowed for external config files",
            };
            cfg.warnings
                .push(format!("rejected '{rel_path}': {reason}"));
            return Some(cfg);
        }

        if !is_last {
            if !meta.is_dir() {
                return None;
            }
            continue;
        }

        if !meta.is_file() {
            let mut cfg = ExternalWorktreeConfig::empty(source);
            cfg.warnings
                .push(format!("rejected '{rel_path}': must be a regular file"));
            return Some(cfg);
        }

        if meta.len() > MAX_EXTERNAL_CONFIG_BYTES {
            let mut cfg = ExternalWorktreeConfig::empty(source);
            cfg.warnings.push(format!(
                "rejected '{rel_path}': file size {} bytes exceeds {MAX_EXTERNAL_CONFIG_BYTES}-byte limit",
                meta.len()
            ));
            return Some(cfg);
        }
    }

    match fs::canonicalize(&current) {
        Ok(canonical_file) if canonical_file.starts_with(&canonical_root) => {}
        Ok(_) => {
            let mut cfg = ExternalWorktreeConfig::empty(source);
            cfg.warnings.push(format!(
                "rejected '{rel_path}': resolved path escapes repository root"
            ));
            return Some(cfg);
        }
        Err(error) => {
            let mut cfg = ExternalWorktreeConfig::empty(source);
            cfg.warnings.push(format!(
                "rejected '{rel_path}': failed to canonicalize path: {error}"
            ));
            return Some(cfg);
        }
    }

    let file = match File::open(&current) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return None,
        Err(error) => {
            let mut cfg = ExternalWorktreeConfig::empty(source);
            cfg.warnings
                .push(format!("failed to open '{rel_path}': {error}"));
            return Some(cfg);
        }
    };

    let mut bytes = Vec::new();
    if let Err(error) = file
        .take(MAX_EXTERNAL_CONFIG_BYTES + 1)
        .read_to_end(&mut bytes)
    {
        let mut cfg = ExternalWorktreeConfig::empty(source);
        cfg.warnings
            .push(format!("failed to read '{rel_path}': {error}"));
        return Some(cfg);
    }

    if bytes.len() as u64 > MAX_EXTERNAL_CONFIG_BYTES {
        let mut cfg = ExternalWorktreeConfig::empty(source);
        cfg.warnings.push(format!(
            "rejected '{rel_path}': file exceeds {MAX_EXTERNAL_CONFIG_BYTES}-byte limit"
        ));
        return Some(cfg);
    }

    let raw_json = match String::from_utf8(bytes) {
        Ok(text) => text,
        Err(error) => {
            let mut cfg = ExternalWorktreeConfig::empty(source);
            cfg.warnings.push(format!(
                "rejected '{rel_path}': file is not valid UTF-8: {error}"
            ));
            return Some(cfg);
        }
    };

    let mut config = parse_external_config_str_for_os(source, &raw_json, is_windows);
    filter_symlink_escaping_globs(&canonical_root, &mut config);
    Some(config)
}

/// Parses an external worktree config JSON string for the current OS (`cfg!(windows)`).
pub fn parse_external_config_str(
    source: ExternalConfigSource,
    raw_json: &str,
) -> ExternalWorktreeConfig {
    parse_external_config_str_for_os(source, raw_json, cfg!(windows))
}

/// Parses an external worktree config JSON string with explicit OS selection for OS-specific keys.
pub fn parse_external_config_str_for_os(
    source: ExternalConfigSource,
    raw_json: &str,
    is_windows: bool,
) -> ExternalWorktreeConfig {
    let mut cfg = ExternalWorktreeConfig::empty(source);
    let rel_path = source.rel_path();

    if raw_json.len() as u64 > MAX_EXTERNAL_CONFIG_BYTES {
        cfg.warnings.push(format!(
            "rejected '{rel_path}': input size {} bytes exceeds {MAX_EXTERNAL_CONFIG_BYTES}-byte limit",
            raw_json.len()
        ));
        return cfg;
    }

    let value: Value = match serde_json::from_str(raw_json) {
        Ok(value) => value,
        Err(error) => {
            cfg.warnings
                .push(format!("rejected '{rel_path}': invalid JSON: {error}"));
            return cfg;
        }
    };

    let Some(root) = value.as_object() else {
        cfg.warnings.push(format!(
            "rejected '{rel_path}': top-level JSON value must be an object"
        ));
        return cfg;
    };

    match source {
        ExternalConfigSource::Cursor => parse_cursor(root, is_windows, &mut cfg),
        ExternalConfigSource::Conductor => parse_conductor(root, &mut cfg),
        ExternalConfigSource::T3 => parse_t3(root, &mut cfg),
    }

    cfg
}

fn parse_cursor(root: &Map<String, Value>, is_windows: bool, cfg: &mut ExternalWorktreeConfig) {
    let os_key = if is_windows {
        "setup-worktree-windows"
    } else {
        "setup-worktree-unix"
    };

    if let Some(val) = non_null(root.get(os_key)) {
        cfg.setup_commands = extract_commands(val, os_key, &mut cfg.warnings);
    } else if let Some(val) = non_null(root.get("setup-worktree")) {
        cfg.setup_commands = extract_commands(val, "setup-worktree", &mut cfg.warnings);
    }

    let mut raw_globs = Vec::new();
    if let Some(val) = non_null(root.get("copy")) {
        extract_raw_strings(val, "copy", &mut raw_globs, &mut cfg.warnings);
    }
    if let Some(val) = non_null(root.get("include")) {
        extract_raw_strings(val, "include", &mut raw_globs, &mut cfg.warnings);
    }
    cfg.copy_globs = validate_copy_globs(&raw_globs, &mut cfg.warnings);
}

fn parse_conductor(root: &Map<String, Value>, cfg: &mut ExternalWorktreeConfig) {
    if let Some(scripts_val) = non_null(root.get("scripts")) {
        match scripts_val.as_object() {
            Some(scripts) => {
                if let Some(val) = non_null(scripts.get("setup")) {
                    cfg.setup_commands = extract_commands(val, "scripts.setup", &mut cfg.warnings);
                }
                if let Some(val) = non_null(scripts.get("run")) {
                    cfg.run_commands = extract_commands(val, "scripts.run", &mut cfg.warnings);
                }
                if let Some(val) = non_null(scripts.get("archive")) {
                    cfg.archive_commands =
                        extract_commands(val, "scripts.archive", &mut cfg.warnings);
                }
            }
            None => cfg
                .warnings
                .push("ignored 'scripts': expected a JSON object".into()),
        }
    }

    let mut raw_globs = Vec::new();
    if let Some(val) = non_null(root.get("copy")) {
        extract_raw_strings(val, "copy", &mut raw_globs, &mut cfg.warnings);
    }
    if let Some(val) = non_null(root.get("files")) {
        extract_raw_strings(val, "files", &mut raw_globs, &mut cfg.warnings);
    }
    cfg.copy_globs = validate_copy_globs(&raw_globs, &mut cfg.warnings);
}

fn parse_t3(root: &Map<String, Value>, cfg: &mut ExternalWorktreeConfig) {
    let worktree = match non_null(root.get("worktree")) {
        Some(val) => match val.as_object() {
            Some(obj) => Some(obj),
            None => {
                cfg.warnings
                    .push("ignored 'worktree': expected a JSON object".into());
                None
            }
        },
        None => None,
    };

    let scripts = match non_null(root.get("scripts")) {
        Some(val) => match val.as_object() {
            Some(obj) => Some(obj),
            None => {
                cfg.warnings
                    .push("ignored 'scripts': expected a JSON object".into());
                None
            }
        },
        None => None,
    };

    // Setup commands: worktree.setup > setup > scripts.setup
    if let Some(val) = worktree.and_then(|w| non_null(w.get("setup"))) {
        cfg.setup_commands = extract_commands(val, "worktree.setup", &mut cfg.warnings);
    } else if let Some(val) = non_null(root.get("setup")) {
        cfg.setup_commands = extract_commands(val, "setup", &mut cfg.warnings);
    } else if let Some(val) = scripts.and_then(|s| non_null(s.get("setup"))) {
        cfg.setup_commands = extract_commands(val, "scripts.setup", &mut cfg.warnings);
    }

    // Optional run/archive commands if present in nested or flat shapes
    if let Some(val) = worktree.and_then(|w| non_null(w.get("run"))) {
        cfg.run_commands = extract_commands(val, "worktree.run", &mut cfg.warnings);
    } else if let Some(val) = non_null(root.get("run")) {
        cfg.run_commands = extract_commands(val, "run", &mut cfg.warnings);
    } else if let Some(val) = scripts.and_then(|s| non_null(s.get("run"))) {
        cfg.run_commands = extract_commands(val, "scripts.run", &mut cfg.warnings);
    }

    if let Some(val) = worktree.and_then(|w| non_null(w.get("archive"))) {
        cfg.archive_commands = extract_commands(val, "worktree.archive", &mut cfg.warnings);
    } else if let Some(val) = non_null(root.get("archive")) {
        cfg.archive_commands = extract_commands(val, "archive", &mut cfg.warnings);
    } else if let Some(val) = scripts.and_then(|s| non_null(s.get("archive"))) {
        cfg.archive_commands = extract_commands(val, "scripts.archive", &mut cfg.warnings);
    }

    // Copy globs: worktree.copy / worktree.include / copy / include
    let mut raw_globs = Vec::new();
    if let Some(w) = worktree {
        if let Some(val) = non_null(w.get("copy")) {
            extract_raw_strings(val, "worktree.copy", &mut raw_globs, &mut cfg.warnings);
        }
        if let Some(val) = non_null(w.get("include")) {
            extract_raw_strings(val, "worktree.include", &mut raw_globs, &mut cfg.warnings);
        }
    }
    if let Some(val) = non_null(root.get("copy")) {
        extract_raw_strings(val, "copy", &mut raw_globs, &mut cfg.warnings);
    }
    if let Some(val) = non_null(root.get("include")) {
        extract_raw_strings(val, "include", &mut raw_globs, &mut cfg.warnings);
    }
    cfg.copy_globs = validate_copy_globs(&raw_globs, &mut cfg.warnings);
}

fn non_null(value: Option<&Value>) -> Option<&Value> {
    value.filter(|v| !v.is_null())
}

fn extract_raw_strings(
    value: &Value,
    field: &str,
    out: &mut Vec<String>,
    warnings: &mut Vec<String>,
) {
    match value {
        Value::String(s) => out.push(s.clone()),
        Value::Array(items) => {
            for (idx, item) in items.iter().enumerate() {
                match item.as_str() {
                    Some(s) => out.push(s.to_string()),
                    None => warnings.push(format!("ignored '{field}[{idx}]': expected a string")),
                }
            }
        }
        _ => warnings.push(format!(
            "ignored '{field}': expected a string or array of strings"
        )),
    }
}

fn extract_commands(value: &Value, field: &str, warnings: &mut Vec<String>) -> Vec<String> {
    let mut raw = Vec::new();
    extract_raw_strings(value, field, &mut raw, warnings);
    let mut commands = Vec::new();
    for entry in raw {
        let trimmed = entry.trim();
        if trimmed.is_empty() {
            warnings.push(format!("ignored empty command in '{field}'"));
            continue;
        }
        if trimmed.contains('\0') {
            warnings.push(format!(
                "ignored command in '{field}': NUL characters are not allowed"
            ));
            continue;
        }
        commands.push(trimmed.to_string());
    }
    commands
}

/// Validates a single copy glob against the path-jail rules matching `worktree::hydrate`.
pub fn validate_copy_glob(raw: &str) -> Result<String, &'static str> {
    let line = raw.trim();
    if line.is_empty() {
        return Err("empty copy glob is not allowed");
    }
    if line.chars().any(char::is_control) {
        return Err("control characters are not allowed");
    }
    if line.starts_with('!') {
        return Err("negated patterns are not supported");
    }
    if line.contains('\\') {
        return Err("backslashes are not allowed (Windows and UNC paths are rejected)");
    }
    if line.starts_with('/') {
        return Err("absolute paths are not allowed");
    }
    if line.contains(':') {
        return Err("drive letters, URLs and ':' are not allowed");
    }
    if line.starts_with('~') {
        return Err("home-relative paths are not allowed");
    }
    let body = line.strip_suffix('/').unwrap_or(line);
    if body.is_empty() {
        return Err("empty path segments are not allowed");
    }
    for segment in body.split('/') {
        if segment.is_empty() {
            return Err("empty path segments are not allowed");
        }
        if segment == "." || segment == ".." {
            return Err("'.' and '..' segments are not allowed");
        }
        if segment.eq_ignore_ascii_case(".git") {
            return Err(".git is never copied");
        }
    }
    Ok(line.to_string())
}

fn validate_copy_globs(raw_globs: &[String], warnings: &mut Vec<String>) -> Vec<String> {
    let mut valid = Vec::new();
    let mut seen = HashSet::new();
    for raw in raw_globs {
        match validate_copy_glob(raw) {
            Ok(glob) => {
                if seen.insert(glob.clone()) {
                    valid.push(glob);
                }
            }
            Err(reason) => warnings.push(format!(
                "rejected copy glob '{}': {reason}",
                sanitize_for_warning(raw)
            )),
        }
    }
    valid
}

fn sanitize_for_warning(raw: &str) -> String {
    raw.trim()
        .chars()
        .map(|ch| if ch.is_control() { '?' } else { ch })
        .take(200)
        .collect()
}

/// Rejects any copy glob whose concrete leading path traverses or points to a symlink that escapes
/// `canonical_root` (or targets `.git`).
fn filter_symlink_escaping_globs(canonical_root: &Path, cfg: &mut ExternalWorktreeConfig) {
    let mut kept = Vec::with_capacity(cfg.copy_globs.len());
    for glob in cfg.copy_globs.drain(..) {
        match check_glob_symlink_containment(canonical_root, &glob) {
            Ok(()) => kept.push(glob),
            Err(reason) => cfg
                .warnings
                .push(format!("rejected copy glob '{glob}': {reason}")),
        }
    }
    cfg.copy_globs = kept;
}

fn check_glob_symlink_containment(canonical_root: &Path, glob: &str) -> Result<(), String> {
    let body = glob.strip_suffix('/').unwrap_or(glob);
    let mut current = canonical_root.to_path_buf();
    let mut rel_path = PathBuf::new();

    for segment in body.split('/') {
        if segment.contains('*') || segment.contains('?') {
            break;
        }
        current.push(segment);
        rel_path.push(segment);
        let meta = match fs::symlink_metadata(&current) {
            Ok(meta) => meta,
            Err(error) if error.kind() == io::ErrorKind::NotFound => break,
            Err(error) => return Err(format!("failed to inspect path: {error}")),
        };
        if meta.file_type().is_symlink() {
            let link_target =
                fs::read_link(&current).map_err(|error| format!("unreadable symlink: {error}"))?;
            if !symlink_target_contained(&rel_path, &link_target) {
                return Err("symlink escapes repository root".into());
            }
            let canonical_target = fs::canonicalize(&current).map_err(|_| {
                "symlink target cannot be resolved inside repository root".to_string()
            })?;
            if !canonical_target.starts_with(canonical_root) {
                return Err("symlink escapes repository root".into());
            }
        }
    }
    Ok(())
}

/// Checks lexically that a symlink at `link_rel` pointing to `target` stays inside the repo root
/// without traversing `.git` (mirrors `worktree::hydrate::symlink_target_contained`).
fn symlink_target_contained(link_rel: &Path, target: &Path) -> bool {
    let mut depth: usize = link_rel
        .parent()
        .into_iter()
        .flat_map(Path::components)
        .filter(|component| matches!(component, Component::Normal(_)))
        .count();
    for component in target.components() {
        match component {
            Component::Normal(name) => {
                if name
                    .to_str()
                    .is_some_and(|s| s.eq_ignore_ascii_case(".git"))
                {
                    return false;
                }
                depth += 1;
            }
            Component::CurDir => {}
            Component::ParentDir => {
                if depth == 0 {
                    return false;
                }
                depth -= 1;
            }
            Component::RootDir | Component::Prefix(_) => return false,
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn parses_all_three_formats() {
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path();

        // 1. t3.json (nested worktree shape + unknown fields)
        fs::write(
            root.join(T3_CONFIG_PATH),
            r#"{
                "unknownTopLevel": { "nested": true },
                "worktree": {
                    "setup": ["pnpm install --frozen-lockfile", "pnpm build"],
                    "copy": [".env.local", "apps/web/.env"],
                    "include": [".env.local", "config/local.json"],
                    "extraField": 42
                }
            }"#,
        )
        .unwrap();

        let t3 = parse_external_config(root, ExternalConfigSource::T3).expect("t3 config");
        assert_eq!(t3.source, ExternalConfigSource::T3);
        assert_eq!(t3.config_path, T3_CONFIG_PATH);
        assert_eq!(
            t3.setup_commands,
            vec!["pnpm install --frozen-lockfile", "pnpm build"]
        );
        assert_eq!(
            t3.copy_globs,
            vec![".env.local", "apps/web/.env", "config/local.json"]
        );
        assert!(t3.run_commands.is_empty());
        assert!(t3.archive_commands.is_empty());
        assert!(t3.warnings.is_empty());

        // t3.json flat & scripts.setup shapes
        let t3_flat = parse_external_config_str(
            ExternalConfigSource::T3,
            r#"{ "setup": "npm ci", "copy": ".env", "futureKey": "ignored" }"#,
        );
        assert_eq!(t3_flat.setup_commands, vec!["npm ci"]);
        assert_eq!(t3_flat.copy_globs, vec![".env"]);
        assert!(t3_flat.warnings.is_empty());

        let t3_scripts = parse_external_config_str(
            ExternalConfigSource::T3,
            r#"{ "scripts": { "setup": ["cargo fetch"] }, "include": ["target/debug"] }"#,
        );
        assert_eq!(t3_scripts.setup_commands, vec!["cargo fetch"]);
        assert_eq!(t3_scripts.copy_globs, vec!["target/debug"]);
        assert!(t3_scripts.warnings.is_empty());

        // 2. conductor.json (scripts.setup / run / archive + copy/files + unknown fields)
        fs::write(
            root.join(CONDUCTOR_CONFIG_PATH),
            r#"{
                "version": 1,
                "scripts": {
                    "setup": "bun install",
                    "run": ["bun run dev", "bun run worker"],
                    "archive": "bun run clean",
                    "unknownScript": "ignored"
                },
                "copy": [".env"],
                "files": ["certs/*.pem", ".env"]
            }"#,
        )
        .unwrap();

        let conductor =
            parse_external_config(root, ExternalConfigSource::Conductor).expect("conductor config");
        assert_eq!(conductor.source, ExternalConfigSource::Conductor);
        assert_eq!(conductor.config_path, CONDUCTOR_CONFIG_PATH);
        assert_eq!(conductor.setup_commands, vec!["bun install"]);
        assert_eq!(
            conductor.run_commands,
            vec!["bun run dev", "bun run worker"]
        );
        assert_eq!(conductor.archive_commands, vec!["bun run clean"]);
        assert_eq!(conductor.copy_globs, vec![".env", "certs/*.pem"]);
        assert!(conductor.warnings.is_empty());

        // 3. .cursor/worktrees.json (OS-specific overrides + fallback + copy/include + unknown fields)
        fs::create_dir_all(root.join(".cursor")).unwrap();
        let cursor_json = r#"{
            "setup-worktree": ["echo generic"],
            "setup-worktree-unix": ["cp $ROOT_WORKTREE_PATH/.env .env", "pnpm install"],
            "setup-worktree-windows": "pwsh -File scripts/setup.ps1",
            "copy": [".env.development"],
            "include": ["node_modules/"],
            "futureCursorOption": true
        }"#;
        fs::write(root.join(CURSOR_CONFIG_PATH), cursor_json).unwrap();

        let cursor_unix =
            parse_external_config_str_for_os(ExternalConfigSource::Cursor, cursor_json, false);
        assert_eq!(cursor_unix.source, ExternalConfigSource::Cursor);
        assert_eq!(cursor_unix.config_path, CURSOR_CONFIG_PATH);
        assert_eq!(
            cursor_unix.setup_commands,
            vec!["cp $ROOT_WORKTREE_PATH/.env .env", "pnpm install"]
        );
        assert_eq!(
            cursor_unix.copy_globs,
            vec![".env.development", "node_modules/"]
        );
        assert!(cursor_unix.warnings.is_empty());

        let cursor_win =
            parse_external_config_str_for_os(ExternalConfigSource::Cursor, cursor_json, true);
        assert_eq!(
            cursor_win.setup_commands,
            vec!["pwsh -File scripts/setup.ps1"]
        );
        assert_eq!(
            cursor_win.copy_globs,
            vec![".env.development", "node_modules/"]
        );
        assert!(cursor_win.warnings.is_empty());

        // Fallback to generic setup-worktree when OS-specific key is absent
        let cursor_fallback = parse_external_config_str_for_os(
            ExternalConfigSource::Cursor,
            r#"{ "setup-worktree": "npm ci" }"#,
            cfg!(windows),
        );
        assert_eq!(cursor_fallback.setup_commands, vec!["npm ci"]);
        assert!(cursor_fallback.warnings.is_empty());

        // Disk read uses cfg!(windows)
        let cursor_disk =
            parse_external_config(root, ExternalConfigSource::Cursor).expect("cursor config");
        if cfg!(windows) {
            assert_eq!(
                cursor_disk.setup_commands,
                vec!["pwsh -File scripts/setup.ps1"]
            );
        } else {
            assert_eq!(
                cursor_disk.setup_commands,
                vec!["cp $ROOT_WORKTREE_PATH/.env .env", "pnpm install"]
            );
        }
    }

    #[test]
    fn precedence_and_multiple_config_detection() {
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path();

        assert!(detect_external_configs(root).is_empty());
        assert!(detect_primary_external_config(root).is_none());

        // Only Cursor present -> Cursor wins with no precedence warning
        fs::create_dir_all(root.join(".cursor")).unwrap();
        fs::write(
            root.join(CURSOR_CONFIG_PATH),
            r#"{ "setup-worktree": "npm install" }"#,
        )
        .unwrap();
        let primary = detect_primary_external_config(root).expect("cursor primary");
        assert_eq!(primary.source, ExternalConfigSource::Cursor);
        assert!(primary.warnings.is_empty());

        // Add Conductor -> Conductor beats Cursor, warns about multiple configs
        fs::write(
            root.join(CONDUCTOR_CONFIG_PATH),
            r#"{ "scripts": { "setup": "pnpm install" } }"#,
        )
        .unwrap();
        let all = detect_external_configs(root);
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].source, ExternalConfigSource::Conductor);
        assert_eq!(all[1].source, ExternalConfigSource::Cursor);

        let primary = detect_primary_external_config(root).expect("conductor primary");
        assert_eq!(primary.source, ExternalConfigSource::Conductor);
        assert!(primary
            .warnings
            .iter()
            .any(|w| w.contains("conductor.json") && w.contains(".cursor/worktrees.json")));

        // Add T3 -> T3 beats both Conductor and Cursor
        fs::write(
            root.join(T3_CONFIG_PATH),
            r#"{ "worktree": { "setup": "cargo fetch" } }"#,
        )
        .unwrap();
        let all = detect_external_configs(root);
        assert_eq!(all.len(), 3);
        assert_eq!(all[0].source, ExternalConfigSource::T3);
        assert_eq!(all[1].source, ExternalConfigSource::Conductor);
        assert_eq!(all[2].source, ExternalConfigSource::Cursor);

        let primary = detect_primary_external_config(root).expect("t3 primary");
        assert_eq!(primary.source, ExternalConfigSource::T3);
        assert!(primary.warnings.iter().any(|w| w.contains("t3.json")
            && w.contains("conductor.json")
            && w.contains(".cursor/worktrees.json")));
    }

    #[test]
    fn rejects_path_escape_and_oversized() {
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path();

        // 1. Path-jail violations inside copy globs
        let malicious_globs = r#"{
            "worktree": {
                "copy": [
                    "../secret",
                    "a/../b",
                    "./local",
                    "/etc/passwd",
                    "C:\\Windows",
                    "\\\\server\\share\\file",
                    "~/.ssh/id_rsa",
                    ".git/config",
                    ".GIT/HEAD",
                    "!neg",
                    "foo//bar",
                    "valid/.env.local"
                ]
            }
        }"#;
        let parsed = parse_external_config_str(ExternalConfigSource::T3, malicious_globs);
        assert_eq!(parsed.copy_globs, vec!["valid/.env.local"]);
        assert_eq!(
            parsed.warnings.len(),
            11,
            "expected 11 rejected globs, got: {:?}",
            parsed.warnings
        );

        // 2. Oversized file (> 64 KiB)
        let oversized = " ".repeat((MAX_EXTERNAL_CONFIG_BYTES as usize) + 1);
        fs::write(root.join(T3_CONFIG_PATH), &oversized).unwrap();
        let over_cfg = parse_external_config(root, ExternalConfigSource::T3)
            .expect("oversized file should return config with warning");
        assert!(over_cfg.copy_globs.is_empty());
        assert!(over_cfg.setup_commands.is_empty());
        assert!(over_cfg
            .warnings
            .iter()
            .any(|w| w.contains("65536") || w.contains("limit")));

        // 3. Malformed JSON
        fs::write(root.join(CONDUCTOR_CONFIG_PATH), "{ not valid json").unwrap();
        let bad_json = parse_external_config(root, ExternalConfigSource::Conductor)
            .expect("malformed json should return config with warning");
        assert!(bad_json.copy_globs.is_empty());
        assert!(bad_json.setup_commands.is_empty());
        assert!(bad_json.warnings.iter().any(|w| w.contains("invalid JSON")));

        // Non-object JSON root
        let array_root = parse_external_config_str(ExternalConfigSource::Cursor, "[\"oops\"]");
        assert!(array_root
            .warnings
            .iter()
            .any(|w| w.contains("top-level JSON value must be an object")));

        // 4. Symlink escape checks (Unix)
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;

            let outside = TempDir::new().expect("outside dir");
            let secret = outside.path().join("secret.json");
            fs::write(&secret, r#"{ "setup-worktree": "echo pwned" }"#).unwrap();

            // 4a. Config file itself is a symlink escaping repo_root
            fs::create_dir_all(root.join(".cursor")).unwrap();
            symlink(&secret, root.join(CURSOR_CONFIG_PATH)).unwrap();
            let sym_cfg = parse_external_config(root, ExternalConfigSource::Cursor)
                .expect("symlink config should return warning");
            assert!(sym_cfg.setup_commands.is_empty());
            assert!(sym_cfg.warnings.iter().any(|w| w.contains("symlink")));

            // 4b. Copy glob points to a symlink inside repo that escapes repo_root
            let escape_link = root.join("escape-env");
            symlink(&secret, &escape_link).unwrap();
            fs::write(
                root.join(T3_CONFIG_PATH),
                r#"{ "worktree": { "copy": ["escape-env", ".env.safe"] } }"#,
            )
            .unwrap();
            let escape_cfg = parse_external_config(root, ExternalConfigSource::T3)
                .expect("t3 config with symlink glob");
            assert_eq!(escape_cfg.copy_globs, vec![".env.safe"]);
            assert!(
                escape_cfg
                    .warnings
                    .iter()
                    .any(|w| w.contains("escape-env")
                        && w.contains("symlink escapes repository root"))
            );
        }
    }

    #[test]
    fn serde_round_trip_and_never_executes_commands() {
        // Command containing a side-effect marker file must never be executed during parsing.
        let dir = TempDir::new().expect("tempdir");
        let marker = dir.path().join("must-not-exist");
        let cmd = format!("touch {}", marker.display());
        let json = serde_json::json!({
            "scripts": {
                "setup": cmd,
                "run": ["echo run"],
                "archive": ["echo archive"]
            },
            "copy": [".env"]
        });
        fs::write(
            dir.path().join(CONDUCTOR_CONFIG_PATH),
            serde_json::to_string(&json).unwrap(),
        )
        .unwrap();

        let cfg = parse_external_config(dir.path(), ExternalConfigSource::Conductor)
            .expect("conductor config");
        assert!(!marker.exists(), "parser must never execute commands");

        let serialized = serde_json::to_string(&cfg).expect("serialize");
        let deserialized: ExternalWorktreeConfig =
            serde_json::from_str(&serialized).expect("deserialize");
        assert_eq!(cfg, deserialized);
    }
}
