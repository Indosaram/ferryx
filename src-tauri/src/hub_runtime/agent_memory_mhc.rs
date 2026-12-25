//! The mhc side of agent memory sync: [`AgentMemoryPort`] over `mhc memory sync-identities`,
//! `sync-export` and `sync-apply` (mhc's `docs/cleanroom/specs/memory-engine.md` §3.6). mhc keeps its
//! repositories, locks, recall banks and conflict copies to itself; nothing here opens them.
//!
//! mhc's own messages are not repeated: they can name or quote memories.
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{mpsc, Arc};
use std::time::Duration;

use async_trait::async_trait;
use ferryx_hub::supervisor_home::SupervisorId;
use ferryx_hub::sync::{AgentExport, AgentMemoryKey, AgentMemoryRow, Ancestor, RowOutcome};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use super::agent_memory::{
    AgentMemoryPort, PortError, PortExport, PortIdentities, PortIdentity, TIMED_OUT,
};
use super::omo_memory::{scope_includes_agent, OmoMemoryScope};

const TIMEOUT: Duration = Duration::from_secs(60);
/// From this `sync_contract` on, mhc says what a store holds after an apply and where an exported
/// row came from. Without that nothing can be synced safely.
const SYNC_CONTRACT: u32 = 2;
/// The largest answer read from mhc.
const MAX_OUTPUT_BYTES: u64 = 64 * 1024 * 1024;

/// Runs `mhc memory <args>` with the given stdin and returns its stdout. Blocking.
type Runner = Arc<dyn Fn(&[&str], Option<Vec<u8>>) -> Result<Vec<u8>, PortError> + Send + Sync>;

pub(super) struct MhcPort {
    /// `<memory root>/agents`, where mhc keeps one store per identity.
    agents: PathBuf,
    run: Runner,
}

/// `$MAHO_MEMORY_HOME` (against `home`, the directory mhc runs in here), else `~/.omo/memory`.
fn memory_root(home: &Path, configured: Option<&str>) -> PathBuf {
    match configured.map(str::trim).filter(|root| !root.is_empty()) {
        Some(root) => home.join(root),
        None => home.join(".omo").join("memory"),
    }
}

impl MhcPort {
    pub(super) fn new(home: &Path) -> Self {
        let configured = std::env::var("MAHO_MEMORY_HOME").ok();
        let cwd = home.to_owned();
        Self {
            agents: memory_root(home, configured.as_deref()).join("agents"),
            run: Arc::new(move |args, stdin| run_mhc(&cwd, args, stdin)),
        }
    }

    async fn blocking<T: Send + 'static>(
        &self,
        work: impl FnOnce(&Runner) -> Result<T, PortError> + Send + 'static,
    ) -> Result<T, PortError> {
        let run = Arc::clone(&self.run);
        ferryx_foundation::blocking::run_blocking(move || Ok(work(&run)))
            .await
            .map_err(|error| PortError::new("INTERNAL", error.message))?
    }
}

/// Runs this app's mhc. Its stderr is dropped, see the module docs.
fn run_mhc(cwd: &Path, args: &[&str], stdin: Option<Vec<u8>>) -> Result<Vec<u8>, PortError> {
    let binary = ferryx_hub::meta::supervisor::local_mhc_bin()
        .ok_or_else(|| PortError::new("NOT_INSTALLED", "mhc is not installed"))?;
    let what = args.first().copied().unwrap_or_default();
    let failed = |how: String| PortError::new("MHC_FAILED", format!("mhc memory {what} {how}"));
    let mut child = crate::util::no_window_command(binary)
        .arg("memory")
        .args(args)
        .current_dir(cwd)
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| failed(format!("did not start: {}", error.kind())))?;
    if let (Some(bytes), Some(mut pipe)) = (stdin, child.stdin.take()) {
        // A child that exits without reading its input is reported by its exit status.
        std::thread::spawn(move || pipe.write_all(&bytes));
    }
    let (sender, receiver) = mpsc::channel();
    if let Some(stdout) = child.stdout.take() {
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            let read = stdout.take(MAX_OUTPUT_BYTES + 1).read_to_end(&mut bytes);
            sender.send(read.map(|_| bytes))
        });
    }
    let output = match receiver.recv_timeout(TIMEOUT) {
        Ok(Ok(bytes)) if bytes.len() as u64 <= MAX_OUTPUT_BYTES => Ok(bytes),
        Ok(Ok(_)) => Err(failed("answered more than 64 MiB".into())),
        Ok(Err(error)) => Err(failed(format!("could not be read: {}", error.kind()))),
        Err(_) => Err(PortError::new(
            TIMED_OUT,
            format!("mhc memory {what} took over {} s", TIMEOUT.as_secs()),
        )),
    };
    if output.is_err() {
        // It may have ended on its own in the meantime; the wait below reaps it either way.
        if let Err(error) = child.kill() {
            tracing::debug!(kind = %error.kind(), "mhc had already ended");
        }
    }
    let status = child
        .wait()
        .map_err(|error| failed(format!("was lost: {}", error.kind())))?;
    let bytes = output?;
    if status.success() {
        Ok(bytes)
    } else {
        Err(failed(match status.code() {
            Some(code) => format!("exited with {code}"),
            None => "was ended by a signal".into(),
        }))
    }
}

#[derive(Deserialize)]
struct Contract {
    #[serde(default)]
    sync_contract: u32,
}

#[derive(Deserialize)]
struct Identities {
    identities: Vec<Identity>,
    skipped: Vec<SkippedIdentity>,
    /// Stores that hold no memory yet.
    #[serde(default)]
    empty: usize,
}

#[derive(Deserialize)]
struct SkippedIdentity {
    identity_key: String,
}

#[derive(Deserialize)]
struct Identity {
    identity_key: String,
    repo: PathBuf,
    head: Option<String>,
    bank_paths: Vec<PathBuf>,
}

#[derive(Deserialize)]
struct Export {
    identity_key: String,
    cursor: String,
    rows: Vec<ExportRow>,
    refused: Vec<LeftOut>,
    skipped: Vec<LeftOut>,
}

/// A row mhc did not export. Which one and why is in mhc's own output.
#[derive(Deserialize)]
struct LeftOut {}

#[derive(Deserialize)]
struct ExportRow {
    #[serde(flatten)]
    row: Row,
    /// Versions kept beside it as conflict copies the owner has removed.
    #[serde(default)]
    merged: Vec<MergedVersion>,
    /// Identities here it was adopted from or shares a recall bank with.
    #[serde(default)]
    shared_with: Vec<String>,
}

#[derive(Serialize, Deserialize)]
struct MergedVersion {
    content_sha256: String,
    hlc: String,
}

#[derive(Serialize, Deserialize)]
struct Row {
    kind: String,
    key: String,
    content: String,
    content_sha256: String,
    parent_sha256: Option<String>,
    deleted: bool,
    origin_machine: String,
    hlc: String,
}

#[derive(Serialize)]
struct ApplyInput<'a> {
    identity_key: &'a str,
    rows: Vec<ApplyRow>,
}

#[derive(Serialize)]
struct ApplyRow {
    #[serde(flatten)]
    row: Row,
    /// What it replaces: mhc removes the conflict copies of these that nobody wrote in.
    merged: Vec<MergedVersion>,
}

#[derive(Deserialize)]
struct Applied {
    outcomes: Vec<Outcome>,
    refused: Vec<RefusedRow>,
}

#[derive(Deserialize)]
struct RefusedRow {
    kind: Option<String>,
    key: String,
    #[serde(default)]
    permanent: bool,
}

#[derive(Deserialize)]
struct Outcome {
    kind: String,
    key: String,
    holds_sha256: Option<String>,
    contains: bool,
}

fn parse<T: DeserializeOwned>(what: &str, bytes: &[u8]) -> Result<T, PortError> {
    serde_json::from_slice(bytes).map_err(|_| {
        PortError::new(
            "INVALID_ANSWER",
            format!("the answer of mhc memory {what} does not parse"),
        )
    })
}

/// The head commit and the recall bank files. Banks change without a commit, so their size and
/// time stand for them; opening one may touch it, which only costs one more export.
fn version_of(identity: &Identity) -> String {
    use std::fmt::Write as _;
    let mut version = identity.head.clone().unwrap_or_default();
    for bank in &identity.bank_paths {
        let mut wal = bank.clone().into_os_string();
        wal.push("-wal");
        for file in [bank.as_os_str(), wal.as_os_str()] {
            let stamp = std::fs::metadata(file)
                .ok()
                .map(|meta| (meta.len(), meta.modified().ok()));
            write!(version, "|{stamp:?}").expect("writing to a string");
        }
    }
    version
}

/// How many memory stores mhc keeps under `agents`.
fn stores_in(agents: &Path) -> usize {
    std::fs::read_dir(agents).map_or(0, |entries| {
        entries
            .flatten()
            .filter(|entry| entry.path().join("repo").join(".git").exists())
            .count()
    })
}

fn too_old() -> PortError {
    PortError::new("MHC_TOO_OLD", "mhc too old")
}

#[async_trait]
impl AgentMemoryPort for MhcPort {
    fn harness(&self) -> &'static str {
        "mhc"
    }

    /// Asks for the command list, which an mhc from before the sync commands answers too.
    async fn status(&self) -> Result<(), PortError> {
        self.blocking(|run| {
            let usage = run(&["--help"], None)?;
            let usage = String::from_utf8_lossy(&usage);
            if ["sync-identities", "sync-export", "sync-apply"]
                .iter()
                .all(|command| usage.contains(command))
            {
                Ok(())
            } else {
                Err(too_old())
            }
        })
        .await
    }

    /// Every synced store except those of other bots' supervisors.
    async fn identities(&self, group: &SupervisorId) -> Result<PortIdentities, PortError> {
        let agents = self.agents.clone();
        let scope = OmoMemoryScope::for_bot(group.clone(), true);
        self.blocking(move |run| {
            let answer = run(&["sync-identities", "--json"], None)?;
            if parse::<Contract>("sync-identities", &answer)?.sync_contract < SYNC_CONTRACT {
                return Err(too_old());
            }
            let listed: Identities = parse("sync-identities", &answer)?;
            if listed.identities.is_empty() && stores_in(&agents) > listed.empty {
                return Err(PortError::new(
                    "IDENTITIES_EMPTY",
                    "mhc has memory stores here but lists none to sync (sync turned off, or its data directory is under a symlink)",
                ));
            }
            let unreadable = listed
                .skipped
                .into_iter()
                .filter(|skipped| scope_includes_agent(&scope, &skipped.identity_key))
                .map(|skipped| {
                    let error = PortError::new("UNREADABLE", "mhc cannot read this memory store");
                    (skipped.identity_key, error.to_string())
                })
                .collect();
            let identities = listed
                .identities
                .into_iter()
                .filter(|identity| scope_includes_agent(&scope, &identity.identity_key))
                .map(|identity| PortIdentity {
                    version: Some(version_of(&identity)),
                    watch: vec![identity.repo.join(".git").join("refs").join("heads")],
                    key: identity.identity_key,
                })
                .collect();
            Ok(PortIdentities {
                identities,
                unreadable,
            })
        })
        .await
    }

    async fn export(&self, identity: &str, cursor: Option<&str>) -> Result<PortExport, PortError> {
        let identity = identity.to_owned();
        let cursor = cursor.map(str::to_owned);
        self.blocking(move |run| {
            let mut args = vec!["sync-export", "--identity-key", &identity, "--json"];
            if let Some(cursor) = &cursor {
                args.extend(["--since", cursor]);
            }
            let export: Export = parse("sync-export", &run(&args, None)?)?;
            if export.identity_key != identity {
                return Err(PortError::new(
                    "INVALID_ANSWER",
                    "mhc memory sync-export answered for another identity",
                ));
            }
            let left_out = export.refused.len() + export.skipped.len();
            let mut answer = AgentExport {
                cursor: export.cursor,
                ..AgentExport::default()
            };
            for ExportRow {
                row,
                merged,
                shared_with,
            } in export.rows
            {
                let id = AgentMemoryKey {
                    identity_key: identity.clone(),
                    kind: row.kind,
                    key: row.key,
                };
                if !shared_with.is_empty() {
                    answer.shared_with.insert(id.clone(), shared_with);
                }
                let supersedes = merged.into_iter().map(|version| Ancestor {
                    content_sha256: version.content_sha256,
                    deleted: false,
                    hlc: version.hlc,
                });
                answer.rows.push(AgentMemoryRow {
                    id,
                    content: row.content,
                    content_sha256: row.content_sha256,
                    parent_sha256: row.parent_sha256,
                    deleted: row.deleted,
                    origin_machine: row.origin_machine,
                    hlc: row.hlc,
                    supersedes: supersedes.collect(),
                    revision: 0,
                });
            }
            Ok(PortExport {
                export: answer,
                left_out,
            })
        })
        .await
    }

    async fn apply(
        &self,
        identity: &str,
        rows: &[AgentMemoryRow],
    ) -> Result<Vec<RowOutcome>, PortError> {
        let input = ApplyInput {
            identity_key: identity,
            rows: rows
                .iter()
                .map(|row| ApplyRow {
                    merged: row
                        .supersedes
                        .iter()
                        .filter(|version| !version.deleted)
                        .map(|version| MergedVersion {
                            content_sha256: version.content_sha256.clone(),
                            hlc: version.hlc.clone(),
                        })
                        .collect(),
                    row: Row {
                        kind: row.id.kind.clone(),
                        key: row.id.key.clone(),
                        content: row.content.clone(),
                        content_sha256: row.content_sha256.clone(),
                        parent_sha256: row.parent_sha256.clone(),
                        deleted: row.deleted,
                        origin_machine: row.origin_machine.clone(),
                        hlc: row.hlc.clone(),
                    },
                })
                .collect(),
        };
        let input = serde_json::to_vec(&input)
            .map_err(|_| PortError::new("INTERNAL", "the rows for mhc do not serialize"))?;
        let applied: Applied = self
            .blocking(move |run| parse("sync-apply", &run(&["sync-apply", "--json"], Some(input))?))
            .await?;
        // A row mhc refused has no outcome.
        Ok(rows
            .iter()
            .map(|row| {
                applied
                    .outcomes
                    .iter()
                    .find(|outcome| outcome.kind == row.id.kind && outcome.key == row.id.key)
                    .map_or_else(
                        || RowOutcome::Refused {
                            permanent: applied.refused.iter().any(|refused| {
                                refused.permanent
                                    && refused.kind.as_ref() == Some(&row.id.kind)
                                    && refused.key == row.id.key
                            }),
                        },
                        |outcome| RowOutcome::Landed {
                            holds: outcome.holds_sha256.clone(),
                            contains: outcome.contains,
                        },
                    )
            })
            .collect())
    }
}

#[cfg(test)]
#[path = "agent_memory_mhc_tests.rs"]
mod tests;
