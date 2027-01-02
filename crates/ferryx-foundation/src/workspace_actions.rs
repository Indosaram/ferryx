//! Safe read-only parser and loader for declarative per-project workspace actions
//! stored at `<workspace-root>/.ferryx/actions.json`.
//!
//! Security invariants:
//! - Never executes commands; callers must explicitly ask the user before running any action.
//! - Refuses symlinks escaping the validated workspace/worktree root (both for `.ferryx`,
//!   `actions.json`, and any declared `cwdRelative` target or ancestor).
//! - Caps raw file reads at [`MAX_ACTIONS_FILE_BYTES`] (64 KiB) using a bounded reader to avoid
//!   TOCTOU memory spikes, and caps the manifest at [`MAX_ACTIONS_COUNT`] (32) actions.
//! - Validates `cwdRelative` cross-platform (rejecting absolute paths, drive prefixes, UNC paths,
//!   and `..` traversal segments on macOS, Linux, and Windows alike).
//! - Defaults `confirm` to `true` when omitted so untrusted/first-run repos prompt explicitly.
//! - Keeps `command` and `args` as explicit argv with no implicit shell interpolation.

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

/// Directory under a workspace/worktree root that holds project-local Ferryx declarations.
pub const ACTIONS_DIR_NAME: &str = ".ferryx";
/// File name inside [`ACTIONS_DIR_NAME`] declaring workspace actions.
pub const ACTIONS_FILE_NAME: &str = "actions.json";
/// Only schema version accepted by this loader.
pub const ACTIONS_SCHEMA_VERSION: u32 = 1;
/// Hard byte cap on `.ferryx/actions.json`.
pub const MAX_ACTIONS_FILE_BYTES: u64 = 64 * 1024;
/// Maximum number of actions permitted in one manifest.
pub const MAX_ACTIONS_COUNT: usize = 32;
/// Maximum UTF-8 byte length of an action `id`.
pub const MAX_ACTION_ID_BYTES: usize = 64;
/// Maximum UTF-8 byte length of an action `label`.
pub const MAX_ACTION_LABEL_BYTES: usize = 128;
/// Maximum UTF-8 byte length of an action `description`.
pub const MAX_ACTION_DESCRIPTION_BYTES: usize = 512;
/// Maximum UTF-8 byte length of an action `command`.
pub const MAX_ACTION_COMMAND_BYTES: usize = 512;
/// Maximum number of explicit argv arguments per action.
pub const MAX_ACTION_ARGS_COUNT: usize = 64;
/// Maximum UTF-8 byte length of a single argv argument.
pub const MAX_ACTION_ARG_BYTES: usize = 2048;
/// Maximum UTF-8 byte length of `cwdRelative`.
pub const MAX_CWD_RELATIVE_BYTES: usize = 512;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WorkspaceActionCategory {
    Setup,
    Dev,
    Test,
    Lint,
    #[default]
    Custom,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceAction {
    pub id: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd_relative: Option<String>,
    /// Defaults to `true` when omitted in JSON so untrusted/first-run repos always confirm.
    pub confirm: bool,
    #[serde(default)]
    pub category: WorkspaceActionCategory,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceActionsManifest {
    pub version: u32,
    pub actions: Vec<WorkspaceAction>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_path: Option<String>,
    pub root_path: String,
    /// Lowercase hex SHA-256 of the raw manifest bytes, or `None` when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub digest: Option<String>,
}

impl WorkspaceActionsManifest {
    pub fn empty(root_path: impl Into<String>) -> Self {
        Self {
            version: ACTIONS_SCHEMA_VERSION,
            actions: Vec::new(),
            source_path: None,
            root_path: root_path.into(),
            digest: None,
        }
    }
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum WorkspaceActionsError {
    #[error("Workspace root '{path}' is invalid or inaccessible: {reason}")]
    InvalidRoot { path: String, reason: String },

    #[error("Refused path '{path}': escapes workspace root '{root}'")]
    PathEscape { path: String, root: String },

    #[error("Workspace actions file '{path}' must be a regular file")]
    NotRegularFile { path: String },

    #[error("Workspace actions file exceeds {max_bytes} byte limit")]
    FileTooLarge { max_bytes: u64 },

    #[error("Workspace actions JSON is invalid: {reason}")]
    InvalidJson { reason: String },

    #[error("Unsupported workspace actions schema version {found}; expected {expected}")]
    UnsupportedVersion { found: u32, expected: u32 },

    #[error("Too many workspace actions ({count}); maximum allowed is {max}")]
    TooManyActions { count: usize, max: usize },

    #[error("Duplicate workspace action id '{id}'")]
    DuplicateActionId { id: String },

    #[error("Invalid workspace action '{id}': {reason}")]
    InvalidAction { id: String, reason: String },

    #[error("Failed to read workspace actions: {reason}")]
    Io { reason: String },
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RawActionsFile {
    version: u32,
    actions: Vec<RawWorkspaceAction>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RawWorkspaceAction {
    id: String,
    label: String,
    #[serde(default)]
    description: Option<String>,
    command: String,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    cwd_relative: Option<String>,
    #[serde(default)]
    confirm: Option<bool>,
    #[serde(default)]
    category: WorkspaceActionCategory,
}

/// Loads and validates `<root>/.ferryx/actions.json`.
///
/// When `.ferryx` or `.ferryx/actions.json` does not exist, returns an empty manifest with
/// `source_path: None`. Any symlink escaping `root`, oversized file, malformed JSON, or invalid
/// action returns a typed [`WorkspaceActionsError`].
pub fn load_workspace_actions(
    root: &Path,
) -> Result<WorkspaceActionsManifest, WorkspaceActionsError> {
    let canonical_root = canonicalize_root(root)?;
    let root_display = canonical_root.to_string_lossy().into_owned();

    let ferryx_dir = canonical_root.join(ACTIONS_DIR_NAME);
    match fs::symlink_metadata(&ferryx_dir) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(WorkspaceActionsManifest::empty(root_display));
        }
        Err(err) => {
            return Err(WorkspaceActionsError::Io {
                reason: err.to_string(),
            });
        }
        Ok(_) => {}
    }

    let canonical_dir = canonicalize_within_root(&ferryx_dir, &canonical_root)?;
    let dir_meta = fs::metadata(&canonical_dir).map_err(|err| WorkspaceActionsError::Io {
        reason: err.to_string(),
    })?;
    if !dir_meta.is_dir() {
        return Err(WorkspaceActionsError::NotRegularFile {
            path: ferryx_dir.to_string_lossy().into_owned(),
        });
    }

    let actions_file = canonical_dir.join(ACTIONS_FILE_NAME);
    match fs::symlink_metadata(&actions_file) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(WorkspaceActionsManifest::empty(root_display));
        }
        Err(err) => {
            return Err(WorkspaceActionsError::Io {
                reason: err.to_string(),
            });
        }
        Ok(_) => {}
    }

    let canonical_file = canonicalize_within_root(&actions_file, &canonical_root)?;
    let file_meta = fs::metadata(&canonical_file).map_err(|err| WorkspaceActionsError::Io {
        reason: err.to_string(),
    })?;
    if !file_meta.is_file() {
        return Err(WorkspaceActionsError::NotRegularFile {
            path: actions_file.to_string_lossy().into_owned(),
        });
    }
    if file_meta.len() > MAX_ACTIONS_FILE_BYTES {
        return Err(WorkspaceActionsError::FileTooLarge {
            max_bytes: MAX_ACTIONS_FILE_BYTES,
        });
    }

    let file = File::open(&canonical_file).map_err(|err| WorkspaceActionsError::Io {
        reason: err.to_string(),
    })?;
    let mut bytes = Vec::with_capacity(
        usize::try_from(file_meta.len().min(MAX_ACTIONS_FILE_BYTES)).unwrap_or(0),
    );
    file.take(MAX_ACTIONS_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|err| WorkspaceActionsError::Io {
            reason: err.to_string(),
        })?;
    if bytes.len() as u64 > MAX_ACTIONS_FILE_BYTES {
        return Err(WorkspaceActionsError::FileTooLarge {
            max_bytes: MAX_ACTIONS_FILE_BYTES,
        });
    }

    let mut manifest = parse_workspace_actions_bytes(&bytes, Some(&canonical_root))?;
    manifest.root_path = root_display;
    manifest.source_path = Some(canonical_file.to_string_lossy().into_owned());
    Ok(manifest)
}

/// Parses and validates raw JSON bytes for a workspace actions manifest.
///
/// When `canonical_root` is `Some`, also verifies on disk that every action's `cwdRelative`
/// (and its deepest existing ancestor) stays inside `canonical_root` without symlink escape.
pub fn parse_workspace_actions_bytes(
    bytes: &[u8],
    canonical_root: Option<&Path>,
) -> Result<WorkspaceActionsManifest, WorkspaceActionsError> {
    if bytes.len() as u64 > MAX_ACTIONS_FILE_BYTES {
        return Err(WorkspaceActionsError::FileTooLarge {
            max_bytes: MAX_ACTIONS_FILE_BYTES,
        });
    }
    let raw: RawActionsFile =
        serde_json::from_slice(bytes).map_err(|err| WorkspaceActionsError::InvalidJson {
            reason: err.to_string(),
        })?;

    if raw.version != ACTIONS_SCHEMA_VERSION {
        return Err(WorkspaceActionsError::UnsupportedVersion {
            found: raw.version,
            expected: ACTIONS_SCHEMA_VERSION,
        });
    }

    if raw.actions.len() > MAX_ACTIONS_COUNT {
        return Err(WorkspaceActionsError::TooManyActions {
            count: raw.actions.len(),
            max: MAX_ACTIONS_COUNT,
        });
    }

    let mut seen_ids = HashSet::with_capacity(raw.actions.len());
    let mut actions = Vec::with_capacity(raw.actions.len());

    for raw_action in raw.actions {
        let action = validate_action(raw_action, canonical_root)?;
        if !seen_ids.insert(action.id.clone()) {
            return Err(WorkspaceActionsError::DuplicateActionId { id: action.id });
        }
        actions.push(action);
    }

    let digest = hex_sha256(bytes);

    Ok(WorkspaceActionsManifest {
        version: ACTIONS_SCHEMA_VERSION,
        actions,
        source_path: None,
        root_path: canonical_root
            .map(|root| root.to_string_lossy().into_owned())
            .unwrap_or_default(),
        digest: Some(digest),
    })
}

/// Validates a declared `cwdRelative` string purely lexically (cross-platform) and returns a
/// normalized `/`-separated relative path, or `None` when it refers to the workspace root itself
/// (empty or `.`).
pub fn validate_cwd_relative(raw: &str) -> Result<Option<String>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "." {
        return Ok(None);
    }
    if trimmed.len() > MAX_CWD_RELATIVE_BYTES {
        return Err(format!(
            "cwdRelative exceeds {MAX_CWD_RELATIVE_BYTES} bytes"
        ));
    }
    if has_disallowed_control_or_format(trimmed) {
        return Err(
            "cwdRelative must not contain control or invisible formatting characters".into(),
        );
    }
    // Reject absolute Unix paths, UNC paths, and Windows drive prefixes on EVERY OS.
    if trimmed.starts_with('/') || trimmed.starts_with('\\') {
        return Err("cwdRelative must be a relative path inside the workspace root".into());
    }
    let bytes = trimmed.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Err("cwdRelative must not specify a drive prefix".into());
    }

    let mut normalized_parts = Vec::new();
    for segment in trimmed.split(['/', '\\']) {
        if segment.is_empty() || segment == "." {
            continue;
        }
        if segment == ".." {
            return Err("cwdRelative must not contain '..' path traversal".into());
        }
        normalized_parts.push(segment);
    }

    // Secondary std::path check for platform-specific prefixes/components.
    let joined = normalized_parts.join("/");
    for component in Path::new(&joined).components() {
        match component {
            Component::Normal(_) => {}
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err("cwdRelative escapes workspace root".into());
            }
        }
    }

    if normalized_parts.is_empty() {
        Ok(None)
    } else {
        Ok(Some(joined))
    }
}

/// Resolves an action's optional `cwdRelative` against a workspace root, verifying both lexical
/// containment and on-disk symlink containment.
pub fn resolve_action_cwd(
    root: &Path,
    cwd_relative: Option<&str>,
) -> Result<PathBuf, WorkspaceActionsError> {
    let canonical_root = canonicalize_root(root)?;
    let Some(raw) = cwd_relative else {
        return Ok(canonical_root);
    };
    let normalized =
        validate_cwd_relative(raw).map_err(|reason| WorkspaceActionsError::InvalidAction {
            id: "<cwd>".to_string(),
            reason,
        })?;
    let Some(rel) = normalized else {
        return Ok(canonical_root);
    };
    verify_relative_dir_within_root(&canonical_root, &rel)
}

fn validate_action(
    raw: RawWorkspaceAction,
    canonical_root: Option<&Path>,
) -> Result<WorkspaceAction, WorkspaceActionsError> {
    let id = raw.id.trim().to_string();
    validate_action_id(&id)?;

    let label = raw.label.trim().to_string();
    if label.is_empty() || label.len() > MAX_ACTION_LABEL_BYTES {
        return Err(WorkspaceActionsError::InvalidAction {
            id,
            reason: format!("label must be 1-{MAX_ACTION_LABEL_BYTES} bytes"),
        });
    }
    if has_disallowed_control_or_format(&label) {
        return Err(WorkspaceActionsError::InvalidAction {
            id,
            reason: "label must not contain control or invisible formatting characters".into(),
        });
    }

    let description = match raw.description {
        Some(desc) => {
            let trimmed = desc.trim().to_string();
            if trimmed.is_empty() {
                None
            } else {
                if trimmed.len() > MAX_ACTION_DESCRIPTION_BYTES {
                    return Err(WorkspaceActionsError::InvalidAction {
                        id,
                        reason: format!(
                            "description must be at most {MAX_ACTION_DESCRIPTION_BYTES} bytes"
                        ),
                    });
                }
                if has_disallowed_control_or_format(&trimmed) {
                    return Err(WorkspaceActionsError::InvalidAction {
                        id,
                        reason: "description must not contain control or invisible formatting characters".into(),
                    });
                }
                Some(trimmed)
            }
        }
        None => None,
    };

    let command = raw.command.trim().to_string();
    if command.is_empty() || command.len() > MAX_ACTION_COMMAND_BYTES {
        return Err(WorkspaceActionsError::InvalidAction {
            id,
            reason: format!("command must be 1-{MAX_ACTION_COMMAND_BYTES} bytes"),
        });
    }
    if has_disallowed_control_or_format(&command) {
        return Err(WorkspaceActionsError::InvalidAction {
            id,
            reason: "command must be a single executable without control characters".into(),
        });
    }

    if raw.args.len() > MAX_ACTION_ARGS_COUNT {
        return Err(WorkspaceActionsError::InvalidAction {
            id,
            reason: format!("args exceeds maximum of {MAX_ACTION_ARGS_COUNT} entries"),
        });
    }
    let mut args = Vec::with_capacity(raw.args.len());
    for (idx, arg) in raw.args.into_iter().enumerate() {
        if arg.len() > MAX_ACTION_ARG_BYTES {
            return Err(WorkspaceActionsError::InvalidAction {
                id,
                reason: format!("args[{idx}] exceeds {MAX_ACTION_ARG_BYTES} bytes"),
            });
        }
        if arg.contains('\0') || arg.chars().any(is_format_char) {
            return Err(WorkspaceActionsError::InvalidAction {
                id,
                reason: format!(
                    "args[{idx}] must not contain NUL or invisible formatting characters"
                ),
            });
        }
        args.push(arg);
    }

    let cwd_relative = match raw.cwd_relative.as_deref() {
        Some(rel) => {
            validate_cwd_relative(rel).map_err(|reason| WorkspaceActionsError::InvalidAction {
                id: id.clone(),
                reason,
            })?
        }
        None => None,
    };

    if let (Some(root), Some(rel)) = (canonical_root, cwd_relative.as_deref()) {
        verify_relative_dir_within_root(root, rel)?;
    }

    Ok(WorkspaceAction {
        id,
        label,
        description,
        command,
        args,
        cwd_relative,
        confirm: raw.confirm.unwrap_or(true),
        category: raw.category,
    })
}

fn validate_action_id(id: &str) -> Result<(), WorkspaceActionsError> {
    let bytes = id.as_bytes();
    let first_ok = bytes.first().is_some_and(|b| b.is_ascii_alphanumeric());
    let rest_ok = bytes
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b':'));
    if !first_ok || !rest_ok || bytes.len() > MAX_ACTION_ID_BYTES {
        return Err(WorkspaceActionsError::InvalidAction {
            id: id.to_string(),
            reason: format!(
                "id must match ^[A-Za-z0-9][A-Za-z0-9._:-]{{0,{}}}$",
                MAX_ACTION_ID_BYTES - 1
            ),
        });
    }
    Ok(())
}

fn canonicalize_root(root: &Path) -> Result<PathBuf, WorkspaceActionsError> {
    let canonical = fs::canonicalize(root).map_err(|err| WorkspaceActionsError::InvalidRoot {
        path: root.to_string_lossy().into_owned(),
        reason: err.to_string(),
    })?;
    let meta = fs::metadata(&canonical).map_err(|err| WorkspaceActionsError::InvalidRoot {
        path: root.to_string_lossy().into_owned(),
        reason: err.to_string(),
    })?;
    if !meta.is_dir() {
        return Err(WorkspaceActionsError::InvalidRoot {
            path: root.to_string_lossy().into_owned(),
            reason: "workspace root is not a directory".into(),
        });
    }
    Ok(canonical)
}

fn canonicalize_within_root(
    candidate: &Path,
    canonical_root: &Path,
) -> Result<PathBuf, WorkspaceActionsError> {
    let canonical =
        fs::canonicalize(candidate).map_err(|err| WorkspaceActionsError::PathEscape {
            path: candidate.to_string_lossy().into_owned(),
            root: format!("{} ({err})", canonical_root.display()),
        })?;
    if !canonical.starts_with(canonical_root) {
        return Err(WorkspaceActionsError::PathEscape {
            path: candidate.to_string_lossy().into_owned(),
            root: canonical_root.to_string_lossy().into_owned(),
        });
    }
    Ok(canonical)
}

fn verify_relative_dir_within_root(
    canonical_root: &Path,
    normalized_rel: &str,
) -> Result<PathBuf, WorkspaceActionsError> {
    let mut current = canonical_root.to_path_buf();
    let mut exists_so_far = true;

    for segment in normalized_rel.split('/') {
        current.push(segment);
        if exists_so_far {
            match fs::symlink_metadata(&current) {
                Ok(_) => {
                    let canonical = canonicalize_within_root(&current, canonical_root)?;
                    let meta =
                        fs::metadata(&canonical).map_err(|err| WorkspaceActionsError::Io {
                            reason: err.to_string(),
                        })?;
                    if !meta.is_dir() {
                        return Err(WorkspaceActionsError::InvalidAction {
                            id: normalized_rel.to_string(),
                            reason: format!(
                                "cwdRelative '{}' resolves to a non-directory path",
                                normalized_rel
                            ),
                        });
                    }
                    current = canonical;
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    exists_so_far = false;
                }
                Err(err) => {
                    return Err(WorkspaceActionsError::Io {
                        reason: err.to_string(),
                    });
                }
            }
        }
    }

    if !current.starts_with(canonical_root) {
        return Err(WorkspaceActionsError::PathEscape {
            path: normalized_rel.to_string(),
            root: canonical_root.to_string_lossy().into_owned(),
        });
    }
    Ok(current)
}

fn has_disallowed_control_or_format(text: &str) -> bool {
    text.chars().any(|ch| ch.is_control() || is_format_char(ch))
}

/// Unicode general category Cf (format characters): bidi overrides/isolates, zero-width chars,
/// BOM, soft hyphen, interlinear annotation marks, and tag characters.
fn is_format_char(ch: char) -> bool {
    matches!(
        u32::from(ch),
        0x00AD
            | 0x0600..=0x0605
            | 0x061C
            | 0x06DD
            | 0x070F
            | 0x0890..=0x0891
            | 0x08E2
            | 0x180E
            | 0x200B..=0x200F
            | 0x202A..=0x202E
            | 0x2060..=0x2064
            | 0x2066..=0x206F
            | 0xFEFF
            | 0xFFF9..=0xFFFB
            | 0x110BD
            | 0x110CD
            | 0x13430..=0x1343F
            | 0x1BCA0..=0x1BCA3
            | 0x1D173..=0x1D17A
            | 0xE0001
            | 0xE0020..=0xE007F
    )
}

fn hex_sha256(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn write_manifest(root: &Path, body: &str) {
        let dir = root.join(ACTIONS_DIR_NAME);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(ACTIONS_FILE_NAME), body).unwrap();
    }

    #[test]
    fn absent_manifest_returns_empty_manifest() {
        let dir = tempdir().unwrap();
        let manifest = load_workspace_actions(dir.path()).unwrap();
        assert_eq!(manifest.version, 1);
        assert!(manifest.actions.is_empty());
        assert_eq!(manifest.source_path, None);
        assert_eq!(manifest.digest, None);
        assert_eq!(
            PathBuf::from(&manifest.root_path),
            fs::canonicalize(dir.path()).unwrap()
        );
    }

    #[test]
    fn loads_valid_manifest_with_defaults_and_categories() {
        let dir = tempdir().unwrap();
        fs::create_dir_all(dir.path().join("packages/web")).unwrap();
        write_manifest(
            dir.path(),
            r#"{
                "version": 1,
                "actions": [
                    {
                        "id": "dev-web",
                        "label": "Start Web Dev Server",
                        "description": "Runs Vite in packages/web",
                        "command": "bun",
                        "args": ["run", "dev", "--port", "5173"],
                        "cwdRelative": "packages/web",
                        "category": "dev"
                    },
                    {
                        "id": "test",
                        "label": "Run Unit Tests",
                        "command": "cargo",
                        "args": ["test", "--lib"],
                        "confirm": false,
                        "category": "test"
                    }
                ]
            }"#,
        );

        let manifest = load_workspace_actions(dir.path()).unwrap();
        assert_eq!(manifest.version, 1);
        assert!(manifest.source_path.is_some());
        assert_eq!(manifest.digest.as_deref().map(str::len), Some(64));
        assert_eq!(manifest.actions.len(), 2);

        let first = &manifest.actions[0];
        assert_eq!(first.id, "dev-web");
        assert_eq!(first.label, "Start Web Dev Server");
        assert_eq!(
            first.description.as_deref(),
            Some("Runs Vite in packages/web")
        );
        assert_eq!(first.command, "bun");
        assert_eq!(first.args, vec!["run", "dev", "--port", "5173"]);
        assert_eq!(first.cwd_relative.as_deref(), Some("packages/web"));
        assert!(first.confirm, "confirm must default to true when omitted");
        assert_eq!(first.category, WorkspaceActionCategory::Dev);

        let second = &manifest.actions[1];
        assert_eq!(second.id, "test");
        assert!(!second.confirm);
        assert_eq!(second.category, WorkspaceActionCategory::Test);
        assert_eq!(second.cwd_relative, None);
    }

    #[test]
    fn rejects_unsupported_version_and_unknown_fields() {
        let bad_version = parse_workspace_actions_bytes(br#"{"version": 2, "actions": []}"#, None);
        assert_eq!(
            bad_version,
            Err(WorkspaceActionsError::UnsupportedVersion {
                found: 2,
                expected: 1
            })
        );

        let unknown_field = parse_workspace_actions_bytes(
            br#"{"version": 1, "actions": [{"id":"a","label":"A","command":"echo","script":"bad"}]}"#,
            None,
        );
        assert!(matches!(
            unknown_field,
            Err(WorkspaceActionsError::InvalidJson { .. })
        ));
    }

    #[test]
    fn enforces_max_file_size_and_max_actions_count() {
        let dir = tempdir().unwrap();
        let oversized = " ".repeat((MAX_ACTIONS_FILE_BYTES + 1) as usize);
        write_manifest(dir.path(), &oversized);
        assert_eq!(
            load_workspace_actions(dir.path()),
            Err(WorkspaceActionsError::FileTooLarge {
                max_bytes: MAX_ACTIONS_FILE_BYTES
            })
        );

        let mut actions = Vec::new();
        for idx in 0..=MAX_ACTIONS_COUNT {
            actions.push(serde_json::json!({
                "id": format!("a{idx}"),
                "label": format!("Action {idx}"),
                "command": "echo",
                "args": [format!("{idx}")]
            }));
        }
        let body = serde_json::json!({ "version": 1, "actions": actions }).to_string();
        assert_eq!(
            parse_workspace_actions_bytes(body.as_bytes(), None),
            Err(WorkspaceActionsError::TooManyActions {
                count: MAX_ACTIONS_COUNT + 1,
                max: MAX_ACTIONS_COUNT
            })
        );
    }

    #[test]
    fn rejects_duplicate_ids_and_control_or_bidi_chars() {
        let dup = r#"{
            "version": 1,
            "actions": [
                {"id": "dup", "label": "One", "command": "echo"},
                {"id": "dup", "label": "Two", "command": "echo"}
            ]
        }"#;
        assert_eq!(
            parse_workspace_actions_bytes(dup.as_bytes(), None),
            Err(WorkspaceActionsError::DuplicateActionId { id: "dup".into() })
        );

        let bidi_label =
            r#"{"version":1,"actions":[{"id":"a","label":"safe\u202Eevil","command":"echo"}]}"#;
        assert!(matches!(
            parse_workspace_actions_bytes(bidi_label.as_bytes(), None),
            Err(WorkspaceActionsError::InvalidAction { .. })
        ));

        let multiline_cmd =
            r#"{"version":1,"actions":[{"id":"a","label":"Run","command":"echo\nrm -rf /"}]}"#;
        assert!(matches!(
            parse_workspace_actions_bytes(multiline_cmd.as_bytes(), None),
            Err(WorkspaceActionsError::InvalidAction { .. })
        ));
    }

    #[test]
    fn rejects_cwd_relative_escapes_cross_platform() {
        for bad in [
            "../outside",
            "a/../../outside",
            "a\\..\\..\\outside",
            "/etc",
            "\\Windows\\System32",
            "C:\\Windows",
            "c:relative",
            "\\\\server\\share",
            "sub/\0bad",
        ] {
            assert!(
                validate_cwd_relative(bad).is_err(),
                "expected '{bad}' to be rejected"
            );
        }

        assert_eq!(validate_cwd_relative("").unwrap(), None);
        assert_eq!(validate_cwd_relative(".").unwrap(), None);
        assert_eq!(
            validate_cwd_relative("packages/app").unwrap().as_deref(),
            Some("packages/app")
        );
        assert_eq!(
            validate_cwd_relative("./packages\\app/")
                .unwrap()
                .as_deref(),
            Some("packages/app")
        );
    }

    #[cfg(unix)]
    #[test]
    fn refuses_symlinks_escaping_workspace_root() {
        use std::os::unix::fs::symlink;

        let outside = tempdir().unwrap();
        let outside_file = outside.path().join("evil.json");
        fs::write(
            &outside_file,
            r#"{"version":1,"actions":[{"id":"x","label":"X","command":"echo"}]}"#,
        )
        .unwrap();

        // Case 1: `.ferryx/actions.json` is a symlink pointing outside the root.
        let repo1 = tempdir().unwrap();
        fs::create_dir_all(repo1.path().join(ACTIONS_DIR_NAME)).unwrap();
        symlink(
            &outside_file,
            repo1.path().join(ACTIONS_DIR_NAME).join(ACTIONS_FILE_NAME),
        )
        .unwrap();
        assert!(matches!(
            load_workspace_actions(repo1.path()),
            Err(WorkspaceActionsError::PathEscape { .. })
        ));

        // Case 2: `.ferryx` itself is a symlink pointing outside the root.
        let outside_dir = tempdir().unwrap();
        fs::write(
            outside_dir.path().join(ACTIONS_FILE_NAME),
            r#"{"version":1,"actions":[{"id":"x","label":"X","command":"echo"}]}"#,
        )
        .unwrap();
        let repo2 = tempdir().unwrap();
        symlink(outside_dir.path(), repo2.path().join(ACTIONS_DIR_NAME)).unwrap();
        assert!(matches!(
            load_workspace_actions(repo2.path()),
            Err(WorkspaceActionsError::PathEscape { .. })
        ));

        // Case 3: `cwdRelative` traverses a symlink inside the repo pointing outside the root.
        let repo3 = tempdir().unwrap();
        symlink(outside.path(), repo3.path().join("escape_link")).unwrap();
        write_manifest(
            repo3.path(),
            r#"{"version":1,"actions":[{"id":"x","label":"X","command":"echo","cwdRelative":"escape_link"}]}"#,
        );
        assert!(matches!(
            load_workspace_actions(repo3.path()),
            Err(WorkspaceActionsError::PathEscape { .. })
        ));

        // Case 4: An in-root symlink inside the workspace stays allowed.
        let repo4 = tempdir().unwrap();
        fs::create_dir_all(repo4.path().join("real_sub")).unwrap();
        symlink(
            repo4.path().join("real_sub"),
            repo4.path().join("local_link"),
        )
        .unwrap();
        write_manifest(
            repo4.path(),
            r#"{"version":1,"actions":[{"id":"x","label":"X","command":"echo","cwdRelative":"local_link"}]}"#,
        );
        let ok = load_workspace_actions(repo4.path()).unwrap();
        assert_eq!(ok.actions.len(), 1);
        let resolved =
            resolve_action_cwd(repo4.path(), ok.actions[0].cwd_relative.as_deref()).unwrap();
        assert_eq!(
            resolved,
            fs::canonicalize(repo4.path().join("real_sub")).unwrap()
        );
    }
}
