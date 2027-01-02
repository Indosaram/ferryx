//! `.worktreeinclude` hydration of a freshly created worktree.
//!
//! The primary checkout's `.worktreeinclude` lists gitignore-style relative globs (blank lines and
//! `#` comments are skipped) naming untracked local state a new worktree needs, typically
//! `node_modules` or `.env`. Matching entries are cloned into the new worktree with the platform's
//! copy-on-write primitive (`macos.rs`: `clonefile(2)`, `linux.rs`: `ioctl(FICLONE)`) and fall back
//! to a streaming copy wherever CoW is unsupported (`windows.rs`, cross-device, non-CoW file
//! systems). The report records which method was used.
//!
//! Safety rules: absolute paths, drive/UNC paths, `..` segments, `.git` and negations are rejected
//! at parse time; symlinks are never followed, a symlink is recreated only when its target stays
//! inside the primary checkout, and every destination parent must be a real directory inside the
//! new worktree. Files already present in the worktree (for example tracked files from the
//! checkout) are never overwritten, and the primary checkout is only ever read.

use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use serde::{Deserialize, Serialize};

use super::external_config::{self, ExternalWorktreeConfig};
use super::model::WorktreeError;
use super::naming;

#[cfg(target_os = "macos")]
#[path = "macos.rs"]
mod platform;

#[cfg(target_os = "linux")]
#[path = "linux.rs"]
mod platform;

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
#[path = "windows.rs"]
mod platform;

pub const WORKTREE_INCLUDE_FILE: &str = ".worktreeinclude";
/// Default cap on directory entries visited plus entries copied in one hydration.
pub const DEFAULT_MAX_ENTRIES: usize = 200_000;
const MAX_INCLUDE_FILE_BYTES: u64 = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum HydrationMethod {
    Clonefile,
    Reflink,
    CopyFallback,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HydrationIssue {
    pub path: String,
    pub reason: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HydrationReport {
    /// Files and symlinks created in the new worktree.
    pub copied_entries: usize,
    /// `CopyFallback` when any file had to be copied, the CoW method when every file was cloned,
    /// `None` when nothing was copied.
    pub method: Option<HydrationMethod>,
    /// Matched top-level entries that were hydrated, as `/`-separated relative paths.
    pub hydrated: Vec<String>,
    /// Patterns that matched nothing in the primary checkout.
    pub skipped_missing: Vec<String>,
    /// Files or symlinks left alone because the worktree already had them.
    pub skipped_existing: usize,
    /// Patterns and entries refused by the safety rules; nothing was copied for them.
    pub rejected: Vec<HydrationIssue>,
    /// Entries whose hydration failed; their partial output was removed.
    pub failed: Vec<HydrationIssue>,
    /// The entry cap was reached before every match was hydrated.
    pub truncated: bool,
}

/// Summary of a worktree hydration pass, preserving both the copy report and any external
/// worktree configuration files detected in the primary repository.
///
/// External `setup_commands` are preserved for inspection/preview only and are NEVER executed
/// during hydration.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HydrationSummary {
    pub report: HydrationReport,
    /// `true` when `.worktreeinclude` existed in the primary checkout and took precedence over
    /// any external config `copy_globs`.
    pub used_worktree_include: bool,
    /// External worktree configs (`t3.json`, `conductor.json`, `.cursor/worktrees.json`) detected
    /// in the primary checkout in deterministic precedence order.
    pub detected_external_configs: Vec<ExternalWorktreeConfig>,
    /// Effective validated copy globs used for hydration.
    pub effective_globs: Vec<String>,
    /// Non-fatal hydration error message when best-effort hydration failed or was cancelled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Inspection result returned to UI/CLI callers previewing external worktree configuration files
/// and effective hydration globs for a repository.
///
/// Setup commands are returned strictly for preview and are NEVER executed.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExternalWorktreeConfigInspection {
    pub repo_path: String,
    /// Detected external config files (`t3.json`, `conductor.json`, `.cursor/worktrees.json`) in
    /// deterministic precedence order.
    pub configs: Vec<ExternalWorktreeConfig>,
    /// Whether `.worktreeinclude` is present in the repository root.
    pub worktree_include_present: bool,
    /// Whether `.worktreeinclude` overrides external config `copy_globs`.
    pub overridden_by_worktree_include: bool,
    /// Effective validated globs that will be hydrated for new worktrees.
    pub effective_copy_globs: Vec<String>,
    /// Unexecuted setup commands from the highest-precedence external config that defines them.
    pub setup_commands: Vec<String>,
    /// Validation or parsing warnings collected while inspecting `.worktreeinclude` and external
    /// config files.
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Copy)]
pub struct HydrateOptions<'a> {
    pub max_entries: usize,
    pub cancel: Option<&'a AtomicBool>,
    /// `false` forces the streaming copy path even where CoW is available.
    pub allow_cow: bool,
}

impl Default for HydrateOptions<'_> {
    fn default() -> Self {
        Self {
            max_entries: DEFAULT_MAX_ENTRIES,
            cancel: None,
            allow_cow: true,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum HydrationError {
    #[error("worktree hydration failed for {} entries", .report.failed.len())]
    Failed { report: Box<HydrationReport> },
    #[error("worktree hydration was cancelled")]
    Cancelled { report: Box<HydrationReport> },
    #[error("invalid hydration root '{}': {reason}", .path.display())]
    InvalidRoot { path: PathBuf, reason: String },
}

impl From<HydrationError> for WorktreeError {
    fn from(error: HydrationError) -> Self {
        match error {
            HydrationError::InvalidRoot { path, reason } => WorktreeError::InvalidPath {
                path,
                reason: format!("worktree hydration refused: {reason}"),
            },
            other => WorktreeError::Io(io::Error::other(other.to_string())),
        }
    }
}

struct ResolvedHydrationPatterns {
    used_worktree_include: bool,
    detected_external_configs: Vec<ExternalWorktreeConfig>,
    patterns: Vec<IncludePattern>,
    effective_globs: Vec<String>,
    rejected: Vec<HydrationIssue>,
    warnings: Vec<String>,
    fast_noop: bool,
    include_file_rejected: bool,
}

fn resolve_hydration_patterns(
    primary_root: &Path,
) -> Result<ResolvedHydrationPatterns, HydrationError> {
    let include_path = primary_root.join(WORKTREE_INCLUDE_FILE);
    match fs::symlink_metadata(&include_path) {
        Ok(include_meta) => {
            let detected_external_configs = external_config::detect_external_configs(primary_root);
            if !include_meta.is_file() || include_meta.len() > MAX_INCLUDE_FILE_BYTES {
                let reason = format!(
                    "must be a regular file of at most {MAX_INCLUDE_FILE_BYTES} bytes, not a symlink"
                );
                return Ok(ResolvedHydrationPatterns {
                    used_worktree_include: true,
                    detected_external_configs,
                    patterns: Vec::new(),
                    effective_globs: Vec::new(),
                    rejected: vec![HydrationIssue {
                        path: WORKTREE_INCLUDE_FILE.into(),
                        reason: reason.clone(),
                    }],
                    warnings: vec![format!("{WORKTREE_INCLUDE_FILE}: {reason}")],
                    fast_noop: false,
                    include_file_rejected: true,
                });
            }
            let bytes = fs::read(&include_path).map_err(|error| HydrationError::InvalidRoot {
                path: include_path.clone(),
                reason: error.to_string(),
            })?;
            let (patterns, rejected) = parse_include(&String::from_utf8_lossy(&bytes));
            let effective_globs = patterns.iter().map(|pattern| pattern.raw.clone()).collect();
            let warnings = rejected
                .iter()
                .map(|issue| format!("{}: {}", issue.path, issue.reason))
                .collect();
            Ok(ResolvedHydrationPatterns {
                used_worktree_include: true,
                detected_external_configs,
                patterns,
                effective_globs,
                rejected,
                warnings,
                fast_noop: false,
                include_file_rejected: false,
            })
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let detected_external_configs = external_config::detect_external_configs(primary_root);
            if detected_external_configs.is_empty() {
                return Ok(ResolvedHydrationPatterns {
                    used_worktree_include: false,
                    detected_external_configs,
                    patterns: Vec::new(),
                    effective_globs: Vec::new(),
                    rejected: Vec::new(),
                    warnings: Vec::new(),
                    fast_noop: true,
                    include_file_rejected: false,
                });
            }
            let mut patterns = Vec::new();
            let mut effective_globs = Vec::new();
            let mut rejected = Vec::new();
            let mut warnings = Vec::new();
            let mut seen = HashSet::new();

            for cfg in &detected_external_configs {
                for warning in &cfg.warnings {
                    tracing::warn!(
                        config = %cfg.config_path,
                        warning = %warning,
                        "skipping rejected external worktree config entry"
                    );
                    rejected.push(HydrationIssue {
                        path: cfg.config_path.clone(),
                        reason: warning.clone(),
                    });
                    warnings.push(format!("{}: {warning}", cfg.config_path));
                }
                for glob in &cfg.copy_globs {
                    if !seen.insert(glob.clone()) {
                        continue;
                    }
                    match parse_line(glob) {
                        Ok(Some(pattern)) => {
                            effective_globs.push(pattern.raw.clone());
                            patterns.push(pattern);
                        }
                        Ok(None) => {}
                        Err(reason) => {
                            let glob_display = display_line(glob);
                            tracing::warn!(
                                config = %cfg.config_path,
                                glob = %glob_display,
                                reason,
                                "skipping rejected external worktree copy glob"
                            );
                            rejected.push(HydrationIssue {
                                path: glob_display.clone(),
                                reason: reason.into(),
                            });
                            warnings.push(format!(
                                "{}: rejected copy glob '{glob_display}': {reason}",
                                cfg.config_path
                            ));
                        }
                    }
                }
            }

            Ok(ResolvedHydrationPatterns {
                used_worktree_include: false,
                detected_external_configs,
                patterns,
                effective_globs,
                rejected,
                warnings,
                fast_noop: false,
                include_file_rejected: false,
            })
        }
        Err(error) => Err(HydrationError::InvalidRoot {
            path: include_path,
            reason: error.to_string(),
        }),
    }
}

/// Inspects `repo_root` for `.worktreeinclude` and external worktree configuration files
/// (`t3.json`, `conductor.json`, `.cursor/worktrees.json`), returning effective copy globs,
/// override state, and unexecuted setup commands for UI/CLI preview.
///
/// Setup commands are NEVER executed.
pub fn inspect_external_worktree_configs(
    repo_root: &Path,
) -> Result<ExternalWorktreeConfigInspection, HydrationError> {
    let canonical = canonical_root(repo_root)?;
    let resolved = resolve_hydration_patterns(&canonical)?;
    let setup_commands = resolved
        .detected_external_configs
        .iter()
        .find(|cfg| !cfg.setup_commands.is_empty())
        .map(|cfg| cfg.setup_commands.clone())
        .unwrap_or_default();
    let mut warnings = resolved.warnings;
    if resolved.used_worktree_include {
        for cfg in &resolved.detected_external_configs {
            for warning in &cfg.warnings {
                warnings.push(format!("{}: {warning}", cfg.config_path));
            }
        }
    }
    Ok(ExternalWorktreeConfigInspection {
        repo_path: canonical.to_string_lossy().into_owned(),
        configs: resolved.detected_external_configs,
        worktree_include_present: resolved.used_worktree_include,
        overridden_by_worktree_include: resolved.used_worktree_include,
        effective_copy_globs: resolved.effective_globs,
        setup_commands,
        warnings,
    })
}

/// Hydrates `worktree_root` from `primary_root/.worktreeinclude` or, when `.worktreeinclude` is
/// absent, from validated `copy_globs` in detected external worktree configs (`t3.json`,
/// `conductor.json`, `.cursor/worktrees.json`). A repo with neither is a no-op that touches
/// nothing. External `setup_commands` are never executed.
pub fn hydrate_worktree(
    primary_root: &Path,
    worktree_root: &Path,
) -> Result<HydrationReport, HydrationError> {
    hydrate_worktree_with(primary_root, worktree_root, &HydrateOptions::default())
}

pub fn hydrate_worktree_with(
    primary_root: &Path,
    worktree_root: &Path,
    options: &HydrateOptions<'_>,
) -> Result<HydrationReport, HydrationError> {
    let resolved = resolve_hydration_patterns(primary_root)?;
    hydrate_from_resolved(primary_root, worktree_root, options, resolved)
}

/// Hydrates `worktree_root` and returns a [`HydrationSummary`] preserving both the
/// [`HydrationReport`] and any detected [`ExternalWorktreeConfig`] metadata, even if hydration
/// encounters a non-fatal failure or cancellation.
pub fn hydrate_worktree_summary(primary_root: &Path, worktree_root: &Path) -> HydrationSummary {
    hydrate_worktree_summary_with(primary_root, worktree_root, &HydrateOptions::default())
}

pub fn hydrate_worktree_summary_with(
    primary_root: &Path,
    worktree_root: &Path,
    options: &HydrateOptions<'_>,
) -> HydrationSummary {
    let resolved = match resolve_hydration_patterns(primary_root) {
        Ok(resolved) => resolved,
        Err(error) => {
            return HydrationSummary {
                error: Some(error.to_string()),
                ..HydrationSummary::default()
            };
        }
    };
    let used_worktree_include = resolved.used_worktree_include;
    let detected_external_configs = resolved.detected_external_configs.clone();
    let effective_globs = resolved.effective_globs.clone();
    match hydrate_from_resolved(primary_root, worktree_root, options, resolved) {
        Ok(report) => HydrationSummary {
            report,
            used_worktree_include,
            detected_external_configs,
            effective_globs,
            error: None,
        },
        Err(error) => {
            let message = error.to_string();
            let report = match error {
                HydrationError::Failed { report } | HydrationError::Cancelled { report } => *report,
                HydrationError::InvalidRoot { .. } => HydrationReport::default(),
            };
            HydrationSummary {
                report,
                used_worktree_include,
                detected_external_configs,
                effective_globs,
                error: Some(message),
            }
        }
    }
}

fn hydrate_from_resolved(
    primary_root: &Path,
    worktree_root: &Path,
    options: &HydrateOptions<'_>,
    resolved: ResolvedHydrationPatterns,
) -> Result<HydrationReport, HydrationError> {
    let mut report = HydrationReport::default();
    if resolved.fast_noop {
        return Ok(report);
    }
    report.rejected.extend(resolved.rejected);
    if resolved.include_file_rejected {
        return Ok(report);
    }

    let primary = canonical_root(primary_root)?;
    let dest = canonical_root(worktree_root)?;
    if dest == primary || primary.starts_with(&dest) {
        return Err(HydrationError::InvalidRoot {
            path: worktree_root.to_path_buf(),
            reason: "the worktree cannot be the primary checkout or one of its parents".into(),
        });
    }

    let patterns = resolved.patterns;
    if patterns.is_empty() {
        return Ok(report);
    }

    let walk = walk_matches(&primary, &dest, &patterns, options.max_entries);
    report.truncated = walk.truncated;
    report.rejected.extend(walk.rejected);
    report.skipped_missing = patterns
        .iter()
        .zip(&walk.hits)
        .filter(|(_, hits)| **hits == 0)
        .map(|(pattern, _)| pattern.raw.clone())
        .collect();

    let mut copier = Copier {
        primary: &primary,
        dest: &dest,
        options,
        report,
        cow_files: 0,
        fallback_files: 0,
        budget: options.max_entries.saturating_sub(walk.visited),
        active_ancestors: HashSet::new(),
    };
    for rel in &walk.matches {
        if copier.report.truncated {
            break;
        }
        if copier.hydrate_entry(&dest, rel).is_err() {
            return Err(HydrationError::Cancelled {
                report: Box::new(copier.finish()),
            });
        }
    }
    let report = copier.finish();
    if report.failed.is_empty() {
        Ok(report)
    } else {
        Err(HydrationError::Failed {
            report: Box::new(report),
        })
    }
}

fn canonical_root(path: &Path) -> Result<PathBuf, HydrationError> {
    let canonical = fs::canonicalize(path).map_err(|error| HydrationError::InvalidRoot {
        path: path.to_path_buf(),
        reason: error.to_string(),
    })?;
    if !canonical.is_dir() {
        return Err(HydrationError::InvalidRoot {
            path: path.to_path_buf(),
            reason: "not a directory".into(),
        });
    }
    Ok(canonical)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct IncludePattern {
    raw: String,
    segments: Vec<String>,
    anchored: bool,
    dir_only: bool,
}

impl IncludePattern {
    fn matches(&self, rel: &[String], is_dir: bool) -> bool {
        if self.dir_only && !is_dir {
            return false;
        }
        if self.anchored {
            path_matches(&self.segments, rel)
        } else {
            rel.last()
                .is_some_and(|name| segment_matches(&self.segments[0], name))
        }
    }

    fn may_match_below(&self, rel_dir: &[String]) -> bool {
        !self.anchored || prefix_may_match(&self.segments, rel_dir)
    }
}

fn parse_include(text: &str) -> (Vec<IncludePattern>, Vec<HydrationIssue>) {
    let mut patterns = Vec::new();
    let mut rejected = Vec::new();
    for line in text.lines() {
        match parse_line(line) {
            Ok(Some(pattern)) => patterns.push(pattern),
            Ok(None) => {}
            Err(reason) => rejected.push(HydrationIssue {
                path: display_line(line),
                reason: reason.into(),
            }),
        }
    }
    (patterns, rejected)
}

fn display_line(line: &str) -> String {
    line.trim()
        .chars()
        .map(|ch| if ch.is_control() { '?' } else { ch })
        .take(200)
        .collect()
}

fn parse_line(line: &str) -> Result<Option<IncludePattern>, &'static str> {
    let line = line.trim();
    if line.is_empty() || line.starts_with('#') {
        return Ok(None);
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
    let (body, dir_only) = match line.strip_suffix('/') {
        Some(body) => (body, true),
        None => (line, false),
    };
    let mut segments = Vec::new();
    for segment in body.split('/') {
        if segment.is_empty() {
            return Err("empty path segments are not allowed");
        }
        if segment == "." || segment == ".." {
            return Err("'.' and '..' segments are not allowed");
        }
        if segment.eq_ignore_ascii_case(".git") {
            return Err(".git is never hydrated");
        }
        segments.push(segment.to_string());
    }
    Ok(Some(IncludePattern {
        raw: line.to_string(),
        anchored: segments.len() > 1,
        segments,
        dir_only,
    }))
}

/// `*` matches any run of characters and `?` exactly one, within one path segment.
fn segment_matches(pattern: &str, name: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let name: Vec<char> = name.chars().collect();
    let (mut pi, mut ni) = (0, 0);
    let mut backtrack: Option<(usize, usize)> = None;
    while ni < name.len() {
        if pi < pattern.len() && (pattern[pi] == '?' || pattern[pi] == name[ni]) {
            pi += 1;
            ni += 1;
        } else if pi < pattern.len() && pattern[pi] == '*' {
            backtrack = Some((pi, ni));
            pi += 1;
        } else if let Some((star, mark)) = backtrack {
            pi = star + 1;
            ni = mark + 1;
            backtrack = Some((star, mark + 1));
        } else {
            return false;
        }
    }
    pattern[pi..].iter().all(|ch| *ch == '*')
}

fn path_matches(pattern: &[String], rel: &[String]) -> bool {
    match pattern.split_first() {
        None => rel.is_empty(),
        Some((first, rest)) if first == "**" => {
            path_matches(rest, rel) || (!rel.is_empty() && path_matches(pattern, &rel[1..]))
        }
        Some((first, rest)) => rel
            .split_first()
            .is_some_and(|(name, tail)| segment_matches(first, name) && path_matches(rest, tail)),
    }
}

fn prefix_may_match(pattern: &[String], rel_dir: &[String]) -> bool {
    match (pattern.split_first(), rel_dir.split_first()) {
        (_, None) => !pattern.is_empty(),
        (None, Some(_)) => false,
        (Some((first, _)), Some(_)) if first == "**" => true,
        (Some((first, rest)), Some((name, tail))) => {
            segment_matches(first, name) && prefix_may_match(rest, tail)
        }
    }
}

struct WalkResult {
    matches: Vec<Vec<String>>,
    hits: Vec<usize>,
    rejected: Vec<HydrationIssue>,
    visited: usize,
    truncated: bool,
}

/// Finds the top-level entries to hydrate without following symlinks. `.git`, the managed
/// worktree directories, other checkouts (any directory holding a `.git`) and the destination
/// itself are never matched or descended into.
fn walk_matches(
    primary: &Path,
    dest: &Path,
    patterns: &[IncludePattern],
    max_entries: usize,
) -> WalkResult {
    let mut result = WalkResult {
        matches: Vec::new(),
        hits: vec![0; patterns.len()],
        rejected: Vec::new(),
        visited: 0,
        truncated: false,
    };
    let mut stack: Vec<(PathBuf, Vec<String>)> = vec![(primary.to_path_buf(), Vec::new())];
    while let Some((dir, rel)) = stack.pop() {
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(error) => {
                result.rejected.push(HydrationIssue {
                    path: rel.join("/"),
                    reason: format!("unreadable directory: {error}"),
                });
                continue;
            }
        };
        let mut entries: Vec<fs::DirEntry> = entries.filter_map(Result::ok).collect();
        entries.sort_by_key(fs::DirEntry::file_name);
        for entry in entries {
            result.visited += 1;
            if result.visited > max_entries {
                result.truncated = true;
                return result;
            }
            let Ok(name) = entry.file_name().into_string() else {
                result.rejected.push(HydrationIssue {
                    path: rel.join("/"),
                    reason: "an entry name is not valid UTF-8".into(),
                });
                continue;
            };
            if name.eq_ignore_ascii_case(".git")
                || (rel.is_empty() && naming::is_worktree_dir(&name))
            {
                continue;
            }
            let path = entry.path();
            if path == dest {
                continue;
            }
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            let is_dir = file_type.is_dir();
            if is_dir && fs::symlink_metadata(path.join(".git")).is_ok() {
                continue;
            }
            let mut child_rel = rel.clone();
            child_rel.push(name);
            if !dest.starts_with(&path) {
                let mut matched = false;
                for (index, pattern) in patterns.iter().enumerate() {
                    if pattern.matches(&child_rel, is_dir) {
                        result.hits[index] += 1;
                        matched = true;
                    }
                }
                if matched {
                    result.matches.push(child_rel);
                    continue;
                }
            }
            if is_dir
                && patterns
                    .iter()
                    .any(|pattern| pattern.may_match_below(&child_rel))
            {
                stack.push((path, child_rel));
            }
        }
    }
    result.matches.sort();
    result
}

/// Every parent of `rel` inside `primary` must be a real directory or a symlink whose canonical
/// target stays inside the primary checkout.
fn ensure_source_contained(primary: &Path, rel: &[String]) -> Result<(), String> {
    let mut current = primary.to_path_buf();
    for segment in rel {
        current.push(segment);
        let meta = fs::symlink_metadata(&current).map_err(|error| error.to_string())?;
        if meta.file_type().is_symlink() {
            let canonical = fs::canonicalize(&current).map_err(|error| error.to_string())?;
            if !canonical.starts_with(primary) {
                return Err("a symlink escapes the primary checkout".into());
            }
        }
    }
    Ok(())
}

/// A symlink at `link_rel` (relative to the primary root) pointing at `target` resolves inside
/// the checkout, lexically, without passing through `.git`.
fn symlink_target_contained(link_rel: &Path, target: &Path) -> bool {
    let mut depth: Vec<&std::ffi::OsStr> = link_rel
        .parent()
        .into_iter()
        .flat_map(Path::components)
        .filter_map(|component| match component {
            Component::Normal(name) => Some(name),
            _ => None,
        })
        .collect();
    for component in target.components() {
        match component {
            Component::Normal(name) => {
                if name.eq_ignore_ascii_case(".git") {
                    return false;
                }
                depth.push(name);
            }
            Component::CurDir => {}
            Component::ParentDir => {
                if depth.pop().is_none() {
                    return false;
                }
            }
            Component::RootDir | Component::Prefix(_) => return false,
        }
    }
    true
}

struct Cancelled;

enum NodeError {
    Io(io::Error),
    Cancelled,
}

impl From<io::Error> for NodeError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

struct Copier<'a> {
    primary: &'a Path,
    dest: &'a Path,
    options: &'a HydrateOptions<'a>,
    report: HydrationReport,
    cow_files: usize,
    fallback_files: usize,
    budget: usize,
    active_ancestors: HashSet<PathBuf>,
}

impl Copier<'_> {
    fn finish(self) -> HydrationReport {
        let mut report = self.report;
        report.method = if self.fallback_files > 0 {
            Some(HydrationMethod::CopyFallback)
        } else if self.cow_files > 0 {
            platform::COW_METHOD
        } else {
            None
        };
        report
    }

    /// Hydrates one matched entry. On failure only what this call created is removed and the
    /// failure is recorded; cancellation is the only error returned.
    fn hydrate_entry(&mut self, dest: &Path, rel: &[String]) -> Result<(), Cancelled> {
        let path_display = rel.join("/");
        if let Err(reason) = ensure_source_contained(self.primary, rel) {
            tracing::warn!(
                path = %path_display,
                reason = %reason,
                "skipping worktree hydration entry: symlink escape"
            );
            self.report.rejected.push(HydrationIssue {
                path: path_display,
                reason,
            });
            return Ok(());
        }
        let counts = (
            self.report.copied_entries,
            self.report.skipped_existing,
            self.cow_files,
            self.fallback_files,
            self.budget,
        );
        let mut created: Vec<(PathBuf, bool)> = Vec::new();
        let source: PathBuf = self.primary.join(rel.iter().collect::<PathBuf>());
        let result = prepare_dest_parents(dest, &rel[..rel.len() - 1], &mut created)
            .map_err(NodeError::from)
            .and_then(|parent| {
                let target = parent.join(&rel[rel.len() - 1]);
                self.copy_node(&source, &target, &mut created)
            });
        match result {
            Ok(()) => {
                self.report.hydrated.push(path_display);
                Ok(())
            }
            Err(error) => {
                remove_created(&created);
                (
                    self.report.copied_entries,
                    self.report.skipped_existing,
                    self.cow_files,
                    self.fallback_files,
                    self.budget,
                ) = counts;
                match error {
                    NodeError::Cancelled => Err(Cancelled),
                    NodeError::Io(error) => {
                        self.report.failed.push(HydrationIssue {
                            path: path_display,
                            reason: error.to_string(),
                        });
                        Ok(())
                    }
                }
            }
        }
    }

    fn copy_node(
        &mut self,
        source: &Path,
        target: &Path,
        created: &mut Vec<(PathBuf, bool)>,
    ) -> Result<(), NodeError> {
        if self
            .options
            .cancel
            .is_some_and(|cancel| cancel.load(Ordering::Relaxed))
        {
            return Err(NodeError::Cancelled);
        }
        if self.report.truncated {
            return Ok(());
        }
        let meta = fs::symlink_metadata(source)?;
        let file_type = meta.file_type();
        if file_type.is_symlink() {
            return self.copy_symlink(source, target, created);
        }
        if file_type.is_dir() {
            let canonical_dir = fs::canonicalize(source).unwrap_or_else(|_| source.to_path_buf());
            if !self.active_ancestors.insert(canonical_dir.clone()) {
                self.report.rejected.push(HydrationIssue {
                    path: self.display(source),
                    reason: "directory cycle detected during hydration".into(),
                });
                return Ok(());
            }
            let dir_result = (|| -> Result<(), NodeError> {
                match fs::symlink_metadata(target) {
                    Ok(existing) if existing.is_dir() => {}
                    Ok(_) => return Err(not_a_directory(target).into()),
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {
                        if platform::SUPPORTS_DIR_CLONE && self.options.allow_cow {
                            if let Some((regular_files, symlinks)) =
                                self.inspect_dir_for_atomic_clone(source)?
                            {
                                match platform::clone_dir(source, target) {
                                    Ok(()) => {
                                        created.push((target.to_path_buf(), true));
                                        let total = regular_files + symlinks;
                                        self.budget -= total;
                                        self.report.copied_entries += total;
                                        self.cow_files += regular_files;
                                        return Ok(());
                                    }
                                    Err(error)
                                        if platform::is_cow_unsupported(&error)
                                            || error.kind() == io::ErrorKind::AlreadyExists => {}
                                    Err(error) => return Err(error.into()),
                                }
                            }
                        }
                        fs::create_dir(target)?;
                        created.push((target.to_path_buf(), false));
                    }
                    Err(error) => return Err(error.into()),
                }
                let at_primary_root =
                    ferryx_foundation::util::paths_equivalent(source, self.primary);
                let mut children: Vec<fs::DirEntry> =
                    fs::read_dir(source)?.collect::<Result<_, _>>()?;
                children.sort_by_key(fs::DirEntry::file_name);
                for child in children {
                    let name = child.file_name();
                    if name.eq_ignore_ascii_case(".git") {
                        continue;
                    }
                    let child_source = source.join(&name);
                    if at_primary_root
                        && (name
                            .to_str()
                            .is_some_and(ferryx_foundation::worktree_naming::is_worktree_dir)
                            || ferryx_foundation::util::paths_equivalent(&child_source, self.dest))
                    {
                        continue;
                    }
                    self.copy_node(&child_source, &target.join(&name), created)?;
                }
                Ok(())
            })();
            self.active_ancestors.remove(&canonical_dir);
            return dir_result;
        }
        if !file_type.is_file() {
            self.report.rejected.push(HydrationIssue {
                path: self.display(source),
                reason: "only regular files, directories and symlinks are hydrated".into(),
            });
            return Ok(());
        }
        if fs::symlink_metadata(target).is_ok() {
            self.report.skipped_existing += 1;
            return Ok(());
        }
        if !self.take_budget() {
            return Ok(());
        }
        let method = copy_file(source, target, self.options.allow_cow)?;
        created.push((target.to_path_buf(), false));
        self.report.copied_entries += 1;
        if method == HydrationMethod::CopyFallback {
            self.fallback_files += 1;
        } else {
            self.cow_files += 1;
        }
        Ok(())
    }

    /// Pre-validates a directory tree using `readdir` (`d_type`, zero per-file `lstat` on APFS)
    /// to confirm it is eligible for a single atomic `clonefile(2)` syscall.
    ///
    /// Returns `Ok(Some((regular_files, symlinks)))` when every descendant is safe (no `.git`,
    /// no escaping symlinks, no special files) and fits within `self.budget`. Returns `Ok(None)`
    /// to fall back to the per-entry recursive copy path when any filter or cap applies.
    fn inspect_dir_for_atomic_clone(
        &self,
        source: &Path,
    ) -> Result<Option<(usize, usize)>, NodeError> {
        let mut stack = vec![source.to_path_buf()];
        let mut regular_files = 0usize;
        let mut symlinks = 0usize;
        let mut visited = 0usize;
        while let Some(dir) = stack.pop() {
            for entry in fs::read_dir(&dir)? {
                visited += 1;
                if visited & 0xff == 0
                    && self
                        .options
                        .cancel
                        .is_some_and(|cancel| cancel.load(Ordering::Relaxed))
                {
                    return Err(NodeError::Cancelled);
                }
                let entry = entry?;
                let name = entry.file_name();
                if name.eq_ignore_ascii_case(".git") {
                    return Ok(None);
                }
                let file_type = entry.file_type()?;
                if file_type.is_dir() {
                    stack.push(entry.path());
                } else if file_type.is_file() {
                    regular_files += 1;
                    if regular_files + symlinks > self.budget {
                        return Ok(None);
                    }
                } else if file_type.is_symlink() {
                    let entry_path = entry.path();
                    let link_target = fs::read_link(&entry_path)?;
                    let link_rel = entry_path.strip_prefix(self.primary).unwrap_or(&entry_path);
                    let canonical = fs::canonicalize(&entry_path).ok();
                    let escapes = !symlink_target_contained(link_rel, &link_target)
                        || canonical
                            .as_ref()
                            .is_some_and(|resolved| !resolved.starts_with(self.primary));
                    if escapes {
                        return Ok(None);
                    }
                    symlinks += 1;
                    if regular_files + symlinks > self.budget {
                        return Ok(None);
                    }
                } else {
                    return Ok(None);
                }
            }
        }
        Ok(Some((regular_files, symlinks)))
    }

    fn copy_symlink(
        &mut self,
        source: &Path,
        target: &Path,
        created: &mut Vec<(PathBuf, bool)>,
    ) -> Result<(), NodeError> {
        let link_target = fs::read_link(source)?;
        let link_rel = source.strip_prefix(self.primary).unwrap_or(source);
        let canonical = fs::canonicalize(source).ok();
        let escapes = !symlink_target_contained(link_rel, &link_target)
            || canonical
                .as_ref()
                .is_some_and(|resolved| !resolved.starts_with(self.primary));
        if escapes {
            let path_display = self.display(source);
            tracing::warn!(
                path = %path_display,
                "skipping worktree hydration symlink: target escapes primary checkout"
            );
            self.report.rejected.push(HydrationIssue {
                path: path_display,
                reason: "symlink target escapes the primary checkout".into(),
            });
            return Ok(());
        }
        if fs::symlink_metadata(target).is_ok() {
            self.report.skipped_existing += 1;
            return Ok(());
        }
        if !self.take_budget() {
            return Ok(());
        }
        let points_to_dir = canonical.as_ref().is_some_and(|resolved| resolved.is_dir());
        match create_symlink(&link_target, target, points_to_dir) {
            Ok(()) => {
                created.push((target.to_path_buf(), false));
                self.report.copied_entries += 1;
                Ok(())
            }
            #[cfg(windows)]
            Err(error) if error.raw_os_error() == Some(1314) => {
                // Standard Windows accounts without Developer Mode get ERROR_PRIVILEGE_NOT_HELD
                // (1314) on symlink creation. Fall back to copying the in-repo resolved target so
                // worktree hydration succeeds instead of rolling back.
                if let Some(resolved) = canonical.as_deref() {
                    if resolved.is_file() {
                        fs::copy(resolved, target)?;
                        created.push((target.to_path_buf(), false));
                        self.report.copied_entries += 1;
                        self.fallback_files += 1;
                        return Ok(());
                    }
                    if resolved.is_dir() {
                        // Refund the single symlink slot; `copy_node` charges per copied descendant.
                        self.budget += 1;
                        if self.active_ancestors.contains(resolved)
                            || ferryx_foundation::util::paths_equivalent(resolved, self.primary)
                            || ferryx_foundation::util::paths_equivalent(resolved, self.dest)
                            || self.dest.starts_with(resolved)
                        {
                            self.report.rejected.push(HydrationIssue {
                                path: self.display(source),
                                reason: "symlink directory target is an ancestor or worktree root"
                                    .into(),
                            });
                            return Ok(());
                        }
                        return self.copy_node(resolved, target, created);
                    }
                }
                let path_display = self.display(source);
                tracing::warn!(
                    path = %path_display,
                    "skipping worktree hydration symlink on Windows: privilege required and target unresolved"
                );
                self.report.failed.push(HydrationIssue {
                    path: path_display,
                    reason: format!(
                        "symlink requires Developer Mode or Administrator privileges: {error}"
                    ),
                });
                Ok(())
            }
            Err(error) => Err(error.into()),
        }
    }

    fn take_budget(&mut self) -> bool {
        if self.budget == 0 {
            self.report.truncated = true;
            return false;
        }
        self.budget -= 1;
        true
    }

    fn display(&self, source: &Path) -> String {
        source
            .strip_prefix(self.primary)
            .unwrap_or(source)
            .components()
            .map(|component| component.as_os_str().to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join("/")
    }
}

fn not_a_directory(path: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::AlreadyExists,
        format!(
            "'{}' exists in the worktree and is not a real directory",
            path.display()
        ),
    )
}

/// Creates the missing parents of an entry inside `dest`. An existing parent must be a real
/// directory: a symlink or file there could redirect writes outside the worktree.
fn prepare_dest_parents(
    dest: &Path,
    rel_parent: &[String],
    created: &mut Vec<(PathBuf, bool)>,
) -> io::Result<PathBuf> {
    let mut current = dest.to_path_buf();
    for segment in rel_parent {
        current.push(segment);
        match fs::symlink_metadata(&current) {
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => return Err(not_a_directory(&current)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                fs::create_dir(&current)?;
                created.push((current.clone(), false));
            }
            Err(error) => return Err(error),
        }
    }
    Ok(current)
}

fn remove_created(created: &[(PathBuf, bool)]) {
    for (path, is_cloned_dir) in created.iter().rev() {
        if *is_cloned_dir {
            let _ = fs::remove_dir_all(path);
            continue;
        }
        let is_dir = fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir());
        let _ = if is_dir {
            fs::remove_dir(path)
        } else {
            fs::remove_file(path)
        };
    }
}

fn copy_file(source: &Path, target: &Path, allow_cow: bool) -> io::Result<HydrationMethod> {
    if allow_cow {
        if let Some(method) = platform::COW_METHOD {
            match platform::clone_file(source, target) {
                Ok(()) => return Ok(method),
                Err(error) if platform::is_cow_unsupported(&error) => {}
                Err(error) => return Err(error),
            }
        }
    }
    stream_copy(source, target)?;
    Ok(HydrationMethod::CopyFallback)
}

/// Copies into a file that must not exist yet (`create_new` never follows a destination symlink),
/// removing it again when the copy fails.
fn stream_copy(source: &Path, target: &Path) -> io::Result<()> {
    let mut input = File::open(source)?;
    let permissions = input.metadata()?.permissions();
    let mut output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(target)?;
    let copied = io::copy(&mut input, &mut output).map(|_| ());
    drop(output);
    let result = copied.and_then(|()| fs::set_permissions(target, permissions));
    if result.is_err() {
        let _ = fs::remove_file(target);
    }
    result
}

#[cfg(unix)]
fn create_symlink(link_target: &Path, path: &Path, _points_to_dir: bool) -> io::Result<()> {
    std::os::unix::fs::symlink(link_target, path)
}

#[cfg(windows)]
fn create_symlink(link_target: &Path, path: &Path, points_to_dir: bool) -> io::Result<()> {
    if points_to_dir {
        std::os::windows::fs::symlink_dir(link_target, path)
    } else {
        std::os::windows::fs::symlink_file(link_target, path)
    }
}

#[cfg(not(any(unix, windows)))]
fn create_symlink(_link_target: &Path, _path: &Path, _points_to_dir: bool) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "symlinks are not supported on this platform",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::setup_test_repo;
    use crate::{git, CreateWorktreeOptions};
    use tempfile::TempDir;

    struct Fixture {
        _temp: TempDir,
        base: PathBuf,
        primary: PathBuf,
        dest: PathBuf,
    }

    fn fixture(include: &str) -> Fixture {
        let temp = TempDir::new().unwrap();
        let base = fs::canonicalize(temp.path()).unwrap();
        let primary = base.join("primary");
        let dest = base.join("dest");
        fs::create_dir_all(&primary).unwrap();
        fs::create_dir_all(&dest).unwrap();
        fs::write(primary.join(WORKTREE_INCLUDE_FILE), include).unwrap();
        Fixture {
            _temp: temp,
            base,
            primary,
            dest,
        }
    }

    fn write(path: &Path, contents: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }

    fn entry_count(dir: &Path) -> usize {
        fs::read_dir(dir).unwrap().count()
    }

    fn rejected_paths(report: &HydrationReport) -> Vec<String> {
        report
            .rejected
            .iter()
            .map(|issue| issue.path.clone())
            .collect()
    }

    #[test]
    fn missing_worktreeinclude_is_a_fast_noop() {
        let temp = TempDir::new().unwrap();
        let primary = temp.path().join("primary");
        let dest = temp.path().join("dest");
        fs::create_dir_all(&primary).unwrap();
        fs::create_dir_all(&dest).unwrap();
        write(&primary.join(".env"), "SECRET=1\n");
        let report = hydrate_worktree(&primary, &dest).unwrap();
        assert_eq!(report, HydrationReport::default());
        assert_eq!(entry_count(&dest), 0);
    }

    #[test]
    fn hydrates_node_modules_nested_matches_and_globs_without_overwriting() {
        let fx =
            fixture("# local state\n\nnode_modules\nconfig/*.local.json\n.env\nmissing-file\n");
        write(
            &fx.primary.join("node_modules/pkg/index.js"),
            "module.exports = 1;\n",
        );
        write(
            &fx.primary.join("packages/app/node_modules/dep/x.js"),
            "x\n",
        );
        write(
            &fx.primary.join("config/app.local.json"),
            "{\"local\":true}\n",
        );
        write(&fx.primary.join("config/app.json"), "{}\n");
        write(&fx.primary.join(".env"), "FROM_PRIMARY=1\n");
        write(&fx.dest.join(".env"), "FROM_WORKTREE=1\n");

        let report = hydrate_worktree(&fx.primary, &fx.dest).unwrap();

        assert_eq!(
            fs::read_to_string(fx.dest.join("node_modules/pkg/index.js")).unwrap(),
            "module.exports = 1;\n"
        );
        assert_eq!(
            fs::read_to_string(fx.dest.join("packages/app/node_modules/dep/x.js")).unwrap(),
            "x\n"
        );
        assert!(fx.dest.join("config/app.local.json").is_file());
        assert!(!fx.dest.join("config/app.json").exists());
        assert_eq!(
            fs::read_to_string(fx.dest.join(".env")).unwrap(),
            "FROM_WORKTREE=1\n"
        );
        assert_eq!(report.copied_entries, 3);
        assert_eq!(report.skipped_existing, 1);
        assert_eq!(report.skipped_missing, vec!["missing-file".to_string()]);
        assert_eq!(
            report.hydrated,
            vec![
                ".env".to_string(),
                "config/app.local.json".to_string(),
                "node_modules".to_string(),
                "packages/app/node_modules".to_string(),
            ]
        );
        assert!(report.rejected.is_empty() && report.failed.is_empty());
        assert!(matches!(
            report.method,
            Some(method) if Some(method) == platform::COW_METHOD
                || method == HydrationMethod::CopyFallback
        ));
        // The primary checkout is only read.
        assert_eq!(
            fs::read_to_string(fx.primary.join(".env")).unwrap(),
            "FROM_PRIMARY=1\n"
        );
    }

    #[test]
    fn copy_fallback_reports_its_method_when_cow_is_unavailable() {
        let fx = fixture(".env\n");
        write(&fx.primary.join(".env"), "A=1\n");
        let options = HydrateOptions {
            allow_cow: false,
            ..HydrateOptions::default()
        };
        let report = hydrate_worktree_with(&fx.primary, &fx.dest, &options).unwrap();
        assert_eq!(report.method, Some(HydrationMethod::CopyFallback));
        assert_eq!(report.copied_entries, 1);
        assert_eq!(fs::read_to_string(fx.dest.join(".env")).unwrap(), "A=1\n");
    }

    #[test]
    fn traversal_absolute_git_and_windows_entries_are_rejected() {
        let fx = fixture(
            "../outside/secret\n/etc/passwd\n.git/config\n.git\nsub/.GIT/hooks\nsub/../../outside/secret\nC:\\Windows\\win.ini\n\\\\server\\share\\x\nC:/x\n!negated\n",
        );
        write(&fx.base.join("outside/secret"), "do not copy\n");
        write(&fx.primary.join(".git/config"), "[core]\n");
        write(&fx.primary.join("sub/x"), "x\n");

        let report = hydrate_worktree(&fx.primary, &fx.dest).unwrap();

        assert_eq!(report.rejected.len(), 10, "{:?}", report.rejected);
        assert_eq!(report.copied_entries, 0);
        assert_eq!(entry_count(&fx.dest), 0);
        assert_eq!(
            entry_count(&fx.base),
            3,
            "nothing may be written beside the checkout"
        );
        assert!(rejected_paths(&report).contains(&"../outside/secret".to_string()));
        assert!(rejected_paths(&report).contains(&"/etc/passwd".to_string()));
        assert!(rejected_paths(&report).contains(&".git/config".to_string()));
    }

    #[test]
    fn glob_and_anchoring_rules() {
        assert!(segment_matches("*.local.json", "app.local.json"));
        assert!(!segment_matches("*.local.json", "app.json"));
        assert!(segment_matches("a?c", "abc"));
        assert!(segment_matches("*", ".env"));
        let seg = |s: &str| s.split('/').map(str::to_string).collect::<Vec<_>>();
        assert!(path_matches(&seg("**/cache"), &seg("a/b/cache")));
        assert!(path_matches(&seg("**/cache"), &seg("cache")));
        assert!(!path_matches(
            &seg("config/*.json"),
            &seg("other/config/a.json")
        ));
        assert!(prefix_may_match(&seg("config/*.json"), &seg("config")));
        assert!(!prefix_may_match(&seg("config/*.json"), &seg("src")));
        let dir_only = parse_line("build/").unwrap().unwrap();
        assert!(dir_only.dir_only && !dir_only.anchored);
        assert!(!dir_only.matches(&seg("build"), false));
        assert!(dir_only.matches(&seg("build"), true));
        assert!(parse_line("   ").unwrap().is_none());
        assert!(parse_line("# comment").unwrap().is_none());
        assert!(parse_line("a//b").is_err());
        assert!(parse_line("./a").is_err());
    }

    #[test]
    fn a_failed_entry_removes_only_its_own_partial_output() {
        let fx = fixture("deep\n.env\n");
        write(&fx.primary.join("deep/aa.txt"), "aa\n");
        write(&fx.primary.join("deep/x/inner.txt"), "inner\n");
        write(&fx.primary.join(".env"), "E=1\n");
        // The worktree already has `deep/x` as a file, so the `deep/x` directory cannot land.
        write(&fx.dest.join("deep/x"), "kept\n");

        let error = hydrate_worktree(&fx.primary, &fx.dest).unwrap_err();
        let HydrationError::Failed { report } = error else {
            panic!("expected a typed hydration failure");
        };
        assert_eq!(report.failed.len(), 1);
        assert_eq!(report.failed[0].path, "deep");
        assert!(
            !fx.dest.join("deep/aa.txt").exists(),
            "partial output is removed"
        );
        assert_eq!(
            fs::read_to_string(fx.dest.join("deep/x")).unwrap(),
            "kept\n"
        );
        assert_eq!(report.hydrated, vec![".env".to_string()]);
        assert_eq!(report.copied_entries, 1);
        assert_eq!(
            fs::read_to_string(fx.primary.join("deep/aa.txt")).unwrap(),
            "aa\n"
        );
        assert!(matches!(
            WorktreeError::from(HydrationError::Failed { report }),
            WorktreeError::Io(_)
        ));
    }

    #[test]
    fn cancellation_and_entry_cap_are_respected() {
        let fx = fixture("a.txt\nb.txt\n");
        write(&fx.primary.join("a.txt"), "a\n");
        write(&fx.primary.join("b.txt"), "b\n");
        let cancel = AtomicBool::new(true);
        let cancelled = hydrate_worktree_with(
            &fx.primary,
            &fx.dest,
            &HydrateOptions {
                cancel: Some(&cancel),
                ..HydrateOptions::default()
            },
        );
        assert!(matches!(cancelled, Err(HydrationError::Cancelled { .. })));
        assert_eq!(entry_count(&fx.dest), 0);

        // Three directory entries are visited (the include file, a.txt, b.txt); one more is
        // left for copying.
        let capped = hydrate_worktree_with(
            &fx.primary,
            &fx.dest,
            &HydrateOptions {
                max_entries: 4,
                ..HydrateOptions::default()
            },
        )
        .unwrap();
        assert!(capped.truncated);
        assert_eq!(capped.copied_entries, 1);
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_escaping_the_primary_checkout_are_never_followed_or_recreated() {
        use std::os::unix::fs::symlink;
        let fx = fixture("escape\nnode_modules\nvia-parent/file\n");
        write(&fx.base.join("outside/secret"), "secret\n");
        symlink(fx.base.join("outside"), fx.primary.join("escape")).unwrap();
        write(&fx.primary.join("node_modules/pkg/index.js"), "ok\n");
        symlink("../../outside/secret", fx.primary.join("node_modules/evil")).unwrap();
        symlink("pkg/index.js", fx.primary.join("node_modules/inside")).unwrap();
        symlink(fx.base.join("outside"), fx.primary.join("via-parent")).unwrap();

        let report = hydrate_worktree(&fx.primary, &fx.dest).unwrap();

        assert!(fs::symlink_metadata(fx.dest.join("escape")).is_err());
        assert!(fs::symlink_metadata(fx.dest.join("node_modules/evil")).is_err());
        assert!(fs::symlink_metadata(fx.dest.join("via-parent")).is_err());
        assert_eq!(
            fs::read_link(fx.dest.join("node_modules/inside")).unwrap(),
            PathBuf::from("pkg/index.js")
        );
        assert_eq!(
            fs::read_to_string(fx.dest.join("node_modules/inside")).unwrap(),
            "ok\n"
        );
        let rejected = rejected_paths(&report);
        assert!(rejected.contains(&"escape".to_string()), "{rejected:?}");
        assert!(
            rejected.contains(&"node_modules/evil".to_string()),
            "{rejected:?}"
        );
        assert_eq!(report.skipped_missing, vec!["via-parent/file".to_string()]);
        assert_eq!(entry_count(&fx.base.join("outside")), 1);
        assert!(ensure_source_contained(&fx.primary, &["via-parent".into(), "x".into()]).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_destination_symlink_cannot_redirect_writes_outside_the_worktree() {
        use std::os::unix::fs::symlink;
        let fx = fixture("node_modules/pkg\n");
        write(&fx.primary.join("node_modules/pkg/a.js"), "a\n");
        fs::create_dir_all(fx.base.join("sink")).unwrap();
        symlink(fx.base.join("sink"), fx.dest.join("node_modules")).unwrap();

        let error = hydrate_worktree(&fx.primary, &fx.dest).unwrap_err();
        assert!(matches!(error, HydrationError::Failed { .. }));
        assert_eq!(entry_count(&fx.base.join("sink")), 0);
    }

    #[test]
    fn creating_a_worktree_hydrates_ignored_state_but_keeps_checked_out_files() {
        let (_temp, manager) = setup_test_repo();
        let root = manager.repo_root().to_path_buf();
        fs::write(root.join(".gitignore"), ".env\n").unwrap();
        git::run_git(&root, &["add", ".gitignore"]).unwrap();
        git::run_git(&root, &["commit", "-m", "ignore env"]).unwrap();
        fs::write(root.join(WORKTREE_INCLUDE_FILE), ".env\nREADME.md\n").unwrap();
        fs::write(root.join(".env"), "TOKEN=local\n").unwrap();
        fs::write(root.join("README.md"), "# primary edit\n").unwrap();

        let path = manager.worktree_path_for("ws-hy", "task").unwrap();
        let created = manager
            .create_worktree(CreateWorktreeOptions::new("ws-hy", "task", &path))
            .unwrap();

        assert_eq!(
            fs::read_to_string(created.path.join(".env")).unwrap(),
            "TOKEN=local\n"
        );
        assert_eq!(
            fs::read_to_string(created.path.join("README.md"))
                .unwrap()
                .replace("\r\n", "\n"),
            "# Test Repo\n"
        );
        assert_eq!(
            fs::read_to_string(root.join("README.md")).unwrap(),
            "# primary edit\n"
        );
    }

    #[test]
    fn creating_a_worktree_hydrates_from_cursor_config_and_never_executes_setup_commands() {
        let (_temp, manager) = setup_test_repo();
        let root = manager.repo_root().to_path_buf();
        fs::write(root.join(".gitignore"), ".env.local\n").unwrap();
        git::run_git(&root, &["add", ".gitignore"]).unwrap();
        git::run_git(&root, &["commit", "-m", "ignore env.local"]).unwrap();

        let marker = root.join("setup-command-ran.marker");
        let setup_cmd = format!("touch {}", marker.display());
        let cursor_json = serde_json::json!({
            "copy": [".env.local"],
            "setup-worktree": [setup_cmd]
        });
        write(
            &root.join(external_config::CURSOR_CONFIG_PATH),
            &serde_json::to_string(&cursor_json).unwrap(),
        );
        write(&root.join(".env.local"), "CURSOR_SECRET=1\n");

        let path = manager.worktree_path_for("ws-ext", "cursor-task").unwrap();
        let created = manager
            .create_worktree(CreateWorktreeOptions::new("ws-ext", "cursor-task", &path))
            .unwrap();

        assert_eq!(
            fs::read_to_string(created.path.join(".env.local")).unwrap(),
            "CURSOR_SECRET=1\n"
        );
        assert!(
            !marker.exists(),
            "setup-worktree command must NEVER be auto-executed"
        );

        let summary = manager
            .last_hydration_summary(&created.path)
            .expect("manager must preserve HydrationSummary after worktree creation");
        assert!(!summary.used_worktree_include);
        assert_eq!(summary.effective_globs, vec![".env.local".to_string()]);
        assert_eq!(summary.report.copied_entries, 1);
        assert_eq!(summary.report.hydrated, vec![".env.local".to_string()]);
        assert_eq!(summary.detected_external_configs.len(), 1);
        assert_eq!(
            summary.detected_external_configs[0].source,
            external_config::ExternalConfigSource::Cursor
        );
        assert_eq!(
            summary.detected_external_configs[0].setup_commands,
            vec![format!("touch {}", marker.display())]
        );
        assert!(summary.error.is_none());
    }

    #[test]
    fn worktreeinclude_always_overrides_external_config_copy_globs() {
        let temp = TempDir::new().unwrap();
        let base = fs::canonicalize(temp.path()).unwrap();
        let primary = base.join("primary");
        let dest = base.join("dest");
        fs::create_dir_all(&primary).unwrap();
        fs::create_dir_all(&dest).unwrap();

        write(&primary.join(WORKTREE_INCLUDE_FILE), ".env.include\n");
        write(
            &primary.join(external_config::CURSOR_CONFIG_PATH),
            r#"{
                "copy": [".env.cursor"],
                "setup-worktree": ["echo should-not-run"]
            }"#,
        );
        write(&primary.join(".env.include"), "FROM_INCLUDE=1\n");
        write(&primary.join(".env.cursor"), "FROM_CURSOR=1\n");

        let summary = hydrate_worktree_summary(&primary, &dest);
        assert!(summary.used_worktree_include);
        assert_eq!(summary.effective_globs, vec![".env.include".to_string()]);
        assert_eq!(summary.report.hydrated, vec![".env.include".to_string()]);
        assert!(dest.join(".env.include").is_file());
        assert!(
            !dest.join(".env.cursor").exists(),
            ".worktreeinclude must override external config copy_globs"
        );
        assert_eq!(summary.detected_external_configs.len(), 1);
        assert_eq!(
            summary.detected_external_configs[0].setup_commands,
            vec!["echo should-not-run".to_string()]
        );

        let inspection = inspect_external_worktree_configs(&primary).unwrap();
        assert!(inspection.worktree_include_present);
        assert!(inspection.overridden_by_worktree_include);
        assert_eq!(
            inspection.effective_copy_globs,
            vec![".env.include".to_string()]
        );
        assert_eq!(
            inspection.setup_commands,
            vec!["echo should-not-run".to_string()]
        );
        assert_eq!(inspection.configs.len(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn external_config_symlink_escape_is_skipped_with_warning() {
        use std::os::unix::fs::symlink;

        let temp = TempDir::new().unwrap();
        let base = fs::canonicalize(temp.path()).unwrap();
        let primary = base.join("primary");
        let dest = base.join("dest");
        fs::create_dir_all(&primary).unwrap();
        fs::create_dir_all(&dest).unwrap();

        write(&base.join("outside/secret.txt"), "TOP_SECRET=1\n");
        symlink(
            base.join("outside/secret.txt"),
            primary.join("direct-escape"),
        )
        .unwrap();
        symlink(
            base.join("outside/secret.txt"),
            primary.join("wild-escape.env"),
        )
        .unwrap();
        write(&primary.join("safe.env"), "SAFE=1\n");

        write(
            &primary.join(external_config::CURSOR_CONFIG_PATH),
            r#"{
                "copy": ["direct-escape", "*.env"]
            }"#,
        );

        let summary = hydrate_worktree_summary(&primary, &dest);
        assert!(!summary.used_worktree_include);
        assert!(summary.error.is_none());
        assert_eq!(
            fs::read_to_string(dest.join("safe.env")).unwrap(),
            "SAFE=1\n"
        );
        assert!(
            fs::symlink_metadata(dest.join("direct-escape")).is_err(),
            "direct escaping symlink must not be copied"
        );
        assert!(
            fs::symlink_metadata(dest.join("wild-escape.env")).is_err(),
            "wildcard-matched escaping symlink must not be copied"
        );
        assert!(
            summary
                .report
                .rejected
                .iter()
                .any(|issue| issue.reason.contains("symlink escapes repository root")),
            "expected warning for direct symlink escape in rejected issues: {:?}",
            summary.report.rejected
        );
        assert!(
            summary
                .report
                .rejected
                .iter()
                .any(|issue| issue.path == "wild-escape.env" && issue.reason.contains("symlink")),
            "expected warning for wildcard symlink escape in rejected issues: {:?}",
            summary.report.rejected
        );
    }

    #[test]
    fn dir_clone_preserves_git_exclusion_and_allow_cow_fallback() {
        let fx = fixture("clean_dir\nwith_git\n");
        write(&fx.primary.join("clean_dir/a/one.js"), "1\n");
        write(&fx.primary.join("clean_dir/b/two.js"), "2\n");
        write(&fx.primary.join("with_git/keep.js"), "keep\n");
        write(&fx.primary.join("with_git/nested/.git/HEAD"), "ref: main\n");

        let report = hydrate_worktree(&fx.primary, &fx.dest).unwrap();
        assert_eq!(
            fs::read_to_string(fx.dest.join("clean_dir/a/one.js")).unwrap(),
            "1\n"
        );
        assert_eq!(
            fs::read_to_string(fx.dest.join("clean_dir/b/two.js")).unwrap(),
            "2\n"
        );
        assert_eq!(
            fs::read_to_string(fx.dest.join("with_git/keep.js")).unwrap(),
            "keep\n"
        );
        assert!(
            !fx.dest.join("with_git/nested/.git").exists(),
            "nested .git inside a hydrated directory must still be excluded"
        );
        assert_eq!(report.copied_entries, 3);
        assert!(report.failed.is_empty());

        // `allow_cow: false` must bypass directory clonefile and report CopyFallback.
        let dest_fallback = fx.base.join("dest-fallback");
        fs::create_dir_all(&dest_fallback).unwrap();
        let fallback_report = hydrate_worktree_with(
            &fx.primary,
            &dest_fallback,
            &HydrateOptions {
                allow_cow: false,
                ..HydrateOptions::default()
            },
        )
        .unwrap();
        assert_eq!(fallback_report.method, Some(HydrationMethod::CopyFallback));
        assert_eq!(fallback_report.copied_entries, 3);
    }

    #[test]
    #[ignore = "10WH benchmark"]
    fn bench_10wh_hydrate_node_modules() {
        let fx = fixture("node_modules\n");
        for pkg in 0..40 {
            for file in 0..50 {
                write(
                    &fx.primary
                        .join(format!("node_modules/pkg-{pkg:03}/file-{file:03}.js")),
                    "export const x = 42;\n",
                );
            }
        }
        let t0 = std::time::Instant::now();
        let cow_report = hydrate_worktree(&fx.primary, &fx.dest).unwrap();
        let cow_ms = t0.elapsed().as_secs_f64() * 1000.0;

        let dest_copy = fx.base.join("dest-copy");
        fs::create_dir_all(&dest_copy).unwrap();
        let t1 = std::time::Instant::now();
        let copy_report = hydrate_worktree_with(
            &fx.primary,
            &dest_copy,
            &HydrateOptions {
                allow_cow: false,
                ..HydrateOptions::default()
            },
        )
        .unwrap();
        let copy_ms = t1.elapsed().as_secs_f64() * 1000.0;

        assert_eq!(cow_report.copied_entries, 2000);
        assert_eq!(copy_report.copied_entries, 2000);
        println!(
            "10WH_BENCH hydrate_files=2000 cow_ms={cow_ms:.2} copy_ms={copy_ms:.2} speedup={:.2}x",
            copy_ms / cow_ms.max(0.001)
        );
    }
}
