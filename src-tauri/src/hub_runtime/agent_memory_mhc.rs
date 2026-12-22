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
use ferryx_hub::sync::{AgentExport, AgentMemoryKey, AgentMemoryRow, RowOutcome};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use super::agent_memory::{AgentMemoryPort, PortError, PortIdentity};
use super::omo_memory::{scope_includes_agent, OmoMemoryScope};

const TIMEOUT: Duration = Duration::from_secs(60);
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
        crate::ipc::run_blocking(move || Ok(work(&run)))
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
        Err(_) => Err(failed(format!("took over {} s", TIMEOUT.as_secs()))),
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
struct Identities {
    identities: Vec<Identity>,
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
    rows: Vec<Row>,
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
    rows: Vec<Row>,
}

#[derive(Deserialize)]
struct Applied {
    outcomes: Vec<Outcome>,
}

#[derive(Deserialize)]
struct Outcome {
    kind: String,
    key: String,
    outcome: String,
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

/// Whether mhc keeps at least one memory store under `agents`.
fn has_stores(agents: &Path) -> bool {
    std::fs::read_dir(agents).is_ok_and(|entries| {
        entries
            .flatten()
            .any(|entry| entry.path().join("repo").join(".git").exists())
    })
}

fn outcome_of(name: &str) -> RowOutcome {
    match name {
        // `already-applied`: an earlier call applied it and its answer was lost. If that call kept
        // both, the parent of the next row differs from the file and mhc keeps both again.
        "written" | "removed" | "unchanged" | "already-applied" => RowOutcome::Held,
        // The larger hash keeps the memory id.
        "kept-both" => RowOutcome::GreaterHashHeld,
        // `merged`, `conflict`, `kept-local`, `own-row`, `tombstoned`.
        _ => RowOutcome::Kept,
    }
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
                Err(PortError::new("MHC_TOO_OLD", "mhc too old"))
            }
        })
        .await
    }

    /// Every synced store except those of other bots' supervisors.
    async fn identities(&self, group: &SupervisorId) -> Result<Vec<PortIdentity>, PortError> {
        let agents = self.agents.clone();
        let scope = OmoMemoryScope::for_bot(group.clone(), true);
        self.blocking(move |run| {
            let listed: Identities = parse(
                "sync-identities",
                &run(&["sync-identities", "--json"], None)?,
            )?;
            if listed.identities.is_empty() && has_stores(&agents) {
                return Err(PortError::new(
                    "IDENTITIES_EMPTY",
                    "mhc has memory stores here but lists none to sync (sync turned off, or its data directory is under a symlink)",
                ));
            }
            Ok(listed
                .identities
                .into_iter()
                .filter(|identity| scope_includes_agent(&scope, &identity.identity_key))
                .map(|identity| PortIdentity {
                    version: Some(version_of(&identity)),
                    watch: vec![identity.repo.join(".git").join("refs").join("heads")],
                    key: identity.identity_key,
                })
                .collect())
        })
        .await
    }

    async fn export(&self, identity: &str, cursor: Option<&str>) -> Result<AgentExport, PortError> {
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
            let rows = export
                .rows
                .into_iter()
                .map(|row| AgentMemoryRow {
                    id: AgentMemoryKey {
                        identity_key: identity.clone(),
                        kind: row.kind,
                        key: row.key,
                    },
                    content: row.content,
                    content_sha256: row.content_sha256,
                    parent_sha256: row.parent_sha256,
                    deleted: row.deleted,
                    origin_machine: row.origin_machine,
                    hlc: row.hlc,
                    supersedes: Vec::new(),
                    revision: 0,
                })
                .collect();
            Ok(AgentExport {
                cursor: export.cursor,
                rows,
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
                .map(|row| Row {
                    kind: row.id.kind.clone(),
                    key: row.id.key.clone(),
                    content: row.content.clone(),
                    content_sha256: row.content_sha256.clone(),
                    parent_sha256: row.parent_sha256.clone(),
                    deleted: row.deleted,
                    origin_machine: row.origin_machine.clone(),
                    hlc: row.hlc.clone(),
                })
                .collect(),
        };
        let input = serde_json::to_vec(&input)
            .map_err(|_| PortError::new("INTERNAL", "the rows for mhc do not serialize"))?;
        let applied: Applied = self
            .blocking(move |run| {
                parse(
                    "sync-apply",
                    &run(&["sync-apply", "--json"], Some(input))?,
                )
            })
            .await?;
        // A row mhc refused has no outcome.
        Ok(rows
            .iter()
            .map(|row| {
                applied
                    .outcomes
                    .iter()
                    .find(|outcome| outcome.kind == row.id.kind && outcome.key == row.id.key)
                    .map_or(RowOutcome::Refused, |outcome| outcome_of(&outcome.outcome))
            })
            .collect())
    }
}

#[cfg(test)]
#[path = "agent_memory_mhc_tests.rs"]
mod tests;
