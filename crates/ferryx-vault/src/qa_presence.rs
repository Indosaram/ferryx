//! QA-only scripted OS-presence source for the in-process broker.
//!
//! Compiled only under `vault-scripted-presence` (aliased as the plan's `qa-scripted-presence`).
//! Without the feature this module does not exist and `VaultBrokerHost::start` keeps the OS
//! boundary, so no scripted approval is reachable from a default or release build.
//!
//! A QA daemon substitutes this source only when `FERRYX_VAULT_QA_PRESENCE_SCRIPT` names a private
//! script file bound to the current `FERRYX_QA_RUN_ID`. A set-but-unusable script is a hard
//! refusal, never a silent approval and never a silent OS prompt: a run that loses its script must
//! fail closed where the operator can see it, because an auto-approving presence boundary would
//! make every positive-path vault assertion meaningless.
//!
//! Script file (JSON; one decision consumed per owner operation):
//! ```json
//! {"format":"ferryx-vault-qa-presence/v1","runId":"20261201t101500z","outcomes":["approve","deny","timeout"]}
//! ```
//! Outcomes are single-use and the file is rewritten after each decision, so a scripted approval
//! cannot be replayed by a restarted daemon and an operator can append steps between them.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use keyferryx_core::presence::{OsPresence, Presence, PresenceError, PresenceMethod};
use serde::{Deserialize, Serialize};

/// Absolute path of this run's presence script. Unset means "use the OS boundary".
pub const ENV_SCRIPT: &str = "FERRYX_VAULT_QA_PRESENCE_SCRIPT";
/// The run id every script must name. Written by `scripts/qa/daemon-lifetime` for its own runs.
pub const ENV_RUN_ID: &str = "FERRYX_QA_RUN_ID";
/// Marker separating a QA script from any other JSON file that happens to sit at the path.
pub const SCRIPT_FORMAT: &str = "ferryx-vault-qa-presence/v1";

/// Why a QA presence script was refused. Every variant is fail-closed; none approves anything.
#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
pub enum QaPresenceError {
    #[error("FERRYX_VAULT_QA_PRESENCE_SCRIPT is unset")]
    ScriptUnset,
    #[error("FERRYX_QA_RUN_ID is unset, so no presence script can be bound to a run")]
    RunIdMissing,
    #[error("FERRYX_QA_RUN_ID {0:?} is not a QA run id (expected yyyymmddthhmmssz)")]
    RunIdInvalid(String),
    #[error("presence script {0} does not exist")]
    ScriptMissing(PathBuf),
    #[error("presence script {0} is not a private regular file")]
    ScriptNotPrivate(PathBuf),
    #[error("presence script {0} is invalid: {1}")]
    ScriptInvalid(PathBuf, String),
    #[error("presence script belongs to run {script_run:?}, not {expected:?}")]
    RunIdMismatch {
        script_run: String,
        expected: String,
    },
    #[error("presence script {0} is inside the production vault root {1}")]
    ProductionPath(PathBuf, PathBuf),
    #[error("presence script {0} could not be rewritten: {1}")]
    Rewrite(PathBuf, String),
}

/// One scripted decision, mirroring the outcomes a real presence boundary can produce.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum QaOutcome {
    Approve,
    Deny,
    Timeout,
    Unavailable,
}

impl QaOutcome {
    /// `approve` reports the scripted method, which no audit reader can mistake for a real one.
    fn resolve(self) -> Result<PresenceMethod, PresenceError> {
        match self {
            Self::Approve => Ok(PresenceMethod::Scripted),
            Self::Deny => Err(PresenceError::Denied),
            Self::Timeout => Err(PresenceError::Timeout),
            Self::Unavailable => Err(PresenceError::Unavailable(
                "scripted outcome unavailable".into(),
            )),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct ScriptFile {
    format: String,
    run_id: String,
    outcomes: Vec<QaOutcome>,
}

/// The presence boundary a QA build uses: ordered, single-use, run-bound decisions from a file.
#[derive(Clone, Debug)]
pub struct QaScriptedPresence {
    path: PathBuf,
    run_id: String,
}

impl QaScriptedPresence {
    /// Reads `FERRYX_VAULT_QA_PRESENCE_SCRIPT` and validates it once, so a misconfigured run fails
    /// at daemon startup rather than at the first owner operation.
    ///
    /// # Errors
    /// [`QaPresenceError`] for a missing, non-private, unbound or production-path script.
    pub fn from_env() -> Result<Self, QaPresenceError> {
        let path = std::env::var_os(ENV_SCRIPT)
            .map(PathBuf::from)
            .filter(|path| !path.as_os_str().is_empty())
            .ok_or(QaPresenceError::ScriptUnset)?;
        let run_id = std::env::var(ENV_RUN_ID).unwrap_or_default();
        if run_id.trim().is_empty() {
            return Err(QaPresenceError::RunIdMissing);
        }
        if !is_run_id(&run_id) {
            return Err(QaPresenceError::RunIdInvalid(run_id));
        }
        let script = Self { path, run_id };
        let file = script.read()?;
        script.check_binding(&file)?;
        Ok(script)
    }

    /// The script path, for a status line that never prints the outcomes.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    fn read(&self) -> Result<ScriptFile, QaPresenceError> {
        let metadata = std::fs::symlink_metadata(&self.path).map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                QaPresenceError::ScriptMissing(self.path.clone())
            } else {
                QaPresenceError::ScriptInvalid(self.path.clone(), error.to_string())
            }
        })?;
        // `symlink_metadata` reports the link itself, so a symlink is refused here rather than
        // followed into a file whose permissions prove nothing about the path the env named.
        if !metadata.file_type().is_file() {
            return Err(QaPresenceError::ScriptNotPrivate(self.path.clone()));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            if metadata.permissions().mode() & 0o077 != 0 {
                return Err(QaPresenceError::ScriptNotPrivate(self.path.clone()));
            }
        }
        refuse_production_path(&self.path)?;
        let text = std::fs::read_to_string(&self.path).map_err(|error| {
            QaPresenceError::ScriptInvalid(self.path.clone(), error.to_string())
        })?;
        serde_json::from_str(&text)
            .map_err(|error| QaPresenceError::ScriptInvalid(self.path.clone(), error.to_string()))
    }

    fn check_binding(&self, file: &ScriptFile) -> Result<(), QaPresenceError> {
        if file.format != SCRIPT_FORMAT {
            return Err(QaPresenceError::ScriptInvalid(
                self.path.clone(),
                format!("format is {:?}, expected {SCRIPT_FORMAT:?}", file.format),
            ));
        }
        if file.run_id != self.run_id {
            return Err(QaPresenceError::RunIdMismatch {
                script_run: file.run_id.clone(),
                expected: self.run_id.clone(),
            });
        }
        Ok(())
    }

    fn write(&self, file: &ScriptFile) -> Result<(), QaPresenceError> {
        let text = serde_json::to_string(file)
            .map_err(|error| QaPresenceError::Rewrite(self.path.clone(), error.to_string()))?;
        // Write beside the script and rename, so a reader never sees a half-written outcome list.
        // The staged file is created 0600 and never relies on the umask: the rename puts it at the
        // script path, and a later `read` refuses any script that group or other can read.
        let temp = self
            .path
            .with_extension(format!("tmp-{}", std::process::id()));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        let staged = options.open(&temp).and_then(|mut staged| {
            use std::io::Write as _;
            staged.write_all(text.as_bytes())?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                // A leftover temp file from an earlier run keeps its old mode through `open`.
                staged.set_permissions(std::fs::Permissions::from_mode(0o600))?;
            }
            staged.sync_all()
        });
        staged.map_err(|error| QaPresenceError::Rewrite(self.path.clone(), error.to_string()))?;
        std::fs::rename(&temp, &self.path)
            .map_err(|error| QaPresenceError::Rewrite(self.path.clone(), error.to_string()))
    }
}

impl Presence for QaScriptedPresence {
    fn confirm(&self, reason: &str, timeout: Duration) -> Result<PresenceMethod, PresenceError> {
        // The same two refusals the OS boundary makes, so a QA run cannot assert behaviour the
        // production boundary would never reach.
        if timeout.is_zero() {
            return Err(PresenceError::Timeout);
        }
        if reason.trim().is_empty() {
            return Err(PresenceError::Failed("a reason is required".into()));
        }
        let file = self
            .read()
            .map_err(|error| PresenceError::Unavailable(error.to_string()))?;
        self.check_binding(&file)
            .map_err(|error| PresenceError::Failed(error.to_string()))?;
        let Some((outcome, rest)) = file.outcomes.split_first() else {
            return Err(PresenceError::Unavailable(
                "QA presence script is exhausted".into(),
            ));
        };
        self.write(&ScriptFile {
            format: file.format,
            run_id: file.run_id,
            outcomes: rest.to_vec(),
        })
        .map_err(|error| PresenceError::Failed(error.to_string()))?;
        outcome.resolve()
    }
}

/// The scripted boundary when this build is configured for one, else the OS boundary.
///
/// # Errors
/// [`QaPresenceError`] only when a script is configured and unusable. With no script configured a
/// QA build behaves exactly like production, so an unset variable never auto-approves.
pub fn presence_from_env() -> Result<Arc<dyn Presence>, QaPresenceError> {
    let configured = std::env::var_os(ENV_SCRIPT).is_some_and(|value| !value.is_empty());
    if configured {
        return Ok(Arc::new(QaScriptedPresence::from_env()?));
    }
    Ok(Arc::new(OsPresence))
}

/// A boundary that refuses every decision with the reason it was configured wrong.
///
/// A QA daemon that cannot honour its own script must not fall back to the OS prompt (an operator
/// would approve a run whose positive path was never scripted) and must not fall back to
/// `approve`. It refuses, so the run stops on a visible denial instead of recording a false pass.
#[derive(Clone, Debug)]
pub struct RefusedPresence {
    reason: String,
}

impl RefusedPresence {
    #[must_use]
    pub fn new(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
        }
    }

    #[must_use]
    pub fn reason(&self) -> &str {
        &self.reason
    }
}

impl Presence for RefusedPresence {
    fn confirm(&self, _reason: &str, _timeout: Duration) -> Result<PresenceMethod, PresenceError> {
        Err(PresenceError::Unavailable(format!(
            "QA presence is misconfigured: {}",
            self.reason
        )))
    }
}

/// `yyyymmddthhmmssz`, the run id `scripts/qa/daemon-lifetime` writes.
fn is_run_id(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() == 16
        && bytes[8] == b't'
        && bytes[15] == b'z'
        && bytes
            .iter()
            .enumerate()
            .all(|(index, byte)| index == 8 || index == 15 || byte.is_ascii_digit())
}

/// Refuses a script that lives inside this user's real vault data directory.
fn refuse_production_path(path: &Path) -> Result<(), QaPresenceError> {
    for root in production_roots() {
        if path.starts_with(&root) {
            return Err(QaPresenceError::ProductionPath(path.to_path_buf(), root));
        }
    }
    Ok(())
}

fn production_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    let home = std::env::var_os("HOME").map(PathBuf::from);
    if cfg!(target_os = "macos") {
        if let Some(home) = home.as_ref() {
            roots.push(home.join("Library/Application Support/Ferryx"));
        }
    } else if cfg!(target_os = "windows") {
        if let Some(appdata) = std::env::var_os("APPDATA").map(PathBuf::from) {
            roots.push(appdata.join("Ferryx"));
        }
    } else if let Some(base) = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| home.as_ref().map(|home| home.join(".local/share")))
    {
        roots.push(base.join("Ferryx"));
    }
    roots
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// The script path and run id are process-global, so these tests take turns.
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    struct Script {
        _dir: tempfile::TempDir,
        path: PathBuf,
    }

    fn write_script(run_id: &str, outcomes: &[&str], mode: u32) -> Script {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("presence.json");
        let body = serde_json::json!({
            "format": SCRIPT_FORMAT,
            "runId": run_id,
            "outcomes": outcomes,
        });
        std::fs::write(&path, body.to_string()).expect("write script");
        set_mode(&path, mode);
        Script { _dir: dir, path }
    }

    fn set_mode(path: &Path, mode: u32) {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
                .expect("chmod script");
        }
        #[cfg(not(unix))]
        let _ = (path, mode);
    }

    fn configured(path: &Path, run_id: &str) {
        std::env::set_var(ENV_SCRIPT, path);
        std::env::set_var(ENV_RUN_ID, run_id);
    }

    fn clear() {
        std::env::remove_var(ENV_SCRIPT);
        std::env::remove_var(ENV_RUN_ID);
    }

    const RUN: &str = "20261201t101500z";

    #[test]
    fn without_a_script_the_boundary_is_the_os_one() {
        let _guard = ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        clear();
        let presence = presence_from_env().expect("no script configured is not an error");
        // A zero timeout is refused by both boundaries; the point is that this call reaches a
        // boundary at all without a script, i.e. nothing was auto-approved.
        assert!(matches!(
            presence.confirm("qa", Duration::ZERO),
            Err(PresenceError::Timeout)
        ));
    }

    #[test]
    fn a_configured_but_broken_script_refuses_instead_of_falling_back() {
        let _guard = ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let script = write_script("20260101t000000z", &["approve"], 0o600);
        configured(&script.path, RUN);
        // The boundary the daemon installs for a misconfigured run denies; it never reaches the OS
        // prompt and never approves, which is what the daemon does with this error at startup.
        // `Arc<dyn Presence>` has no `Debug`, so the error is taken by matching, not `expect_err`.
        let Err(error) = presence_from_env() else {
            panic!("a mismatched script is an error");
        };
        let refused = RefusedPresence::new(error.to_string());
        assert!(matches!(
            refused.confirm("anything", Duration::from_secs(30)),
            Err(PresenceError::Unavailable(_))
        ));
        clear();
    }

    #[test]
    fn outcomes_are_consumed_in_order_and_then_fail_closed() {
        let _guard = ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let script = write_script(RUN, &["approve", "deny"], 0o600);
        configured(&script.path, RUN);
        let presence = QaScriptedPresence::from_env().expect("valid script");

        assert_eq!(
            presence.confirm("approve one", Duration::from_secs(30)),
            Ok(PresenceMethod::Scripted)
        );
        assert_eq!(
            presence.confirm("deny two", Duration::from_secs(30)),
            Err(PresenceError::Denied)
        );
        assert!(matches!(
            presence.confirm("exhausted", Duration::from_secs(30)),
            Err(PresenceError::Unavailable(_))
        ));

        // Single use survives a restart: the file itself now holds no outcomes.
        clear();
        configured(&script.path, RUN);
        let restarted = QaScriptedPresence::from_env().expect("script still parses");
        assert!(matches!(
            restarted.confirm("replay", Duration::from_secs(30)),
            Err(PresenceError::Unavailable(_))
        ));
        clear();
    }

    #[test]
    fn a_script_for_another_run_is_refused() {
        let _guard = ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let script = write_script("20260101t000000z", &["approve"], 0o600);
        configured(&script.path, RUN);
        let error = QaScriptedPresence::from_env().expect_err("run id must match");
        assert!(
            matches!(error, QaPresenceError::RunIdMismatch { .. }),
            "{error:?}"
        );
        clear();
    }

    #[cfg(unix)]
    #[test]
    fn a_group_or_world_readable_script_is_refused() {
        let _guard = ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let script = write_script(RUN, &["approve"], 0o644);
        configured(&script.path, RUN);
        let error = QaScriptedPresence::from_env().expect_err("0644 script must be refused");
        assert!(
            matches!(error, QaPresenceError::ScriptNotPrivate(_)),
            "{error:?}"
        );
        clear();
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_script_is_refused() {
        use std::os::unix::fs::symlink;

        let _guard = ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let script = write_script(RUN, &["approve"], 0o600);
        let link = script.path.with_file_name("presence-link.json");
        symlink(&script.path, &link).expect("symlink");
        configured(&link, RUN);
        let error = QaScriptedPresence::from_env().expect_err("a symlink is not a script");
        assert!(
            matches!(error, QaPresenceError::ScriptNotPrivate(_)),
            "{error:?}"
        );
        clear();
    }

    #[test]
    fn a_missing_run_id_is_refused_rather_than_defaulted() {
        let _guard = ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let script = write_script(RUN, &["approve"], 0o600);
        std::env::set_var(ENV_SCRIPT, &script.path);
        std::env::remove_var(ENV_RUN_ID);
        let error = QaScriptedPresence::from_env().expect_err("no run id, no script");
        assert_eq!(error, QaPresenceError::RunIdMissing);
        clear();
    }

    #[test]
    fn an_unknown_outcome_is_refused() {
        let _guard = ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let script = write_script(RUN, &["approved"], 0o600);
        configured(&script.path, RUN);
        let error = QaScriptedPresence::from_env().expect_err("a typo must not approve");
        assert!(
            matches!(error, QaPresenceError::ScriptInvalid(_, _)),
            "{error:?}"
        );
        clear();
    }

    #[test]
    fn a_script_inside_the_production_vault_root_is_refused() {
        let _guard = ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(root) = production_roots().into_iter().next() else {
            return; // no HOME in this environment; the path predicate is still covered below
        };
        // Pure path predicate: this test must never create anything under the user's real app-data
        // directory, so it refuses the path without writing to it.
        let path = root.join("qa-presence-should-never-live-here.json");
        let error = refuse_production_path(&path).expect_err("production path must be refused");
        assert!(
            matches!(error, QaPresenceError::ProductionPath(_, _)),
            "{error:?}"
        );
        // A sibling outside that root is accepted, so the predicate is not simply refusing everything.
        assert!(refuse_production_path(&std::env::temp_dir().join("qa-presence.json")).is_ok());
    }

    #[test]
    fn run_ids_match_the_harness_shape_only() {
        assert!(is_run_id("20261201t101500z"));
        assert!(!is_run_id("2026-12-01T10:15:00Z"));
        assert!(!is_run_id("20261201t10150z"));
        assert!(!is_run_id(""));
    }
}
