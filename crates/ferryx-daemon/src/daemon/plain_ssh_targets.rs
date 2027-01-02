//! SSH targets without Ferryx, and what is known of the SSH hosts that are not linked.
//!
//! A target that said it has no Ferryx is no owner, so its documents are kept here (`ssh_layouts`).
//! That answer is stored in `plain_ssh_targets.json`, with the documents kept under it:
//! `host:<ssh host id>` holds the connection that gave it, `layout:<document>` and
//! `view:<workspace>` name a document that must still be brought to a Ferryx installed there later.
//! A link always outranks the answer.
//!
//! Asking a host again is paced here per SSH host, so all its projects share one login.

use super::paired_ssh_panes;
use super::session_service::{DaemonSessionService, RemoteSnapshotFileLock};
use ferryx_foundation::ipc_error::IpcError;
use ferryx_ssh::daemon_probe::DaemonProbe;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::time::Instant;

/// How long a machine that could not be asked for its Ferryx is left alone at first, and how old the
/// answer "none" may be when a worktree is opened. The pause doubles with every further failure.
const PROBE_RETRY: Duration = Duration::from_secs(120);
const PROBE_RETRY_MAX: Duration = Duration::from_secs(30 * 60);
/// How often reads alone ask a machine without Ferryx again.
const PLAIN_RECHECK: Duration = Duration::from_secs(10 * 60);

/// The SSH hosts that are not linked, and how asking them went.
#[derive(Default)]
pub(super) struct SshProbes {
    /// `ssh:` workspace id -> its SSH host while that is not linked. Projects of one host share what
    /// is known of it.
    pub(super) unlinked: HashMap<String, UnlinkedHost>,
    /// SSH host id -> how asking it for its Ferryx went last.
    probes: HashMap<String, HostProbe>,
    /// SSH host id -> held while it is being asked.
    asking: HashMap<String, Arc<tokio::sync::Mutex<()>>>,
}

#[derive(Clone)]
pub(super) struct UnlinkedHost {
    pub(super) id: String,
    /// Another connection under the same id is another machine, or another way to log in.
    pub(super) connection: String,
}

struct HostProbe {
    connection: String,
    settled_at: Instant,
    /// `None` when it could not be asked.
    answer: Option<LinkAnswer>,
    failures: u32,
    /// When reads may ask again. `None` after a refused login: every further one can lock the
    /// person out, so only the person's own action or a changed connection asks again.
    next: Option<Instant>,
}

impl SshProbes {
    /// The last attempt over the present connection of `host`.
    fn probe(&self, host: &UnlinkedHost) -> Option<&HostProbe> {
        self.probes
            .get(&host.id)
            .filter(|probe| probe.connection == host.connection)
    }

    fn settle_probe(&mut self, host: &UnlinkedHost, asked: &Result<LinkAnswer, IpcError>) {
        let settled_at = Instant::now();
        let (failures, pause) = match asked {
            Ok(LinkAnswer::Plain) => (0, Some(PLAIN_RECHECK)),
            Ok(LinkAnswer::Linked | LinkAnswer::Unclear) => (0, Some(PROBE_RETRY)),
            Err(error) if ferryx_ssh::tunnel::is_login_refused(error) => (0, None),
            Err(_) => {
                let earlier = self.probe(host).map_or(0, |probe| probe.failures);
                let pause = PROBE_RETRY.saturating_mul(1 << earlier.min(4));
                (earlier.saturating_add(1), Some(pause.min(PROBE_RETRY_MAX)))
            }
        };
        self.probes.insert(
            host.id.clone(),
            HostProbe {
                connection: host.connection.clone(),
                settled_at,
                answer: asked.as_ref().ok().copied(),
                failures,
                next: pause.map(|pause| settled_at + pause),
            },
        );
    }

    /// Forgets the hosts that are not in `known` any more. One that is being asked keeps its lock.
    fn drop_removed(&mut self, known: &HashSet<String>) {
        self.probes.retain(|id, _| known.contains(id));
        self.asking
            .retain(|id, turn| known.contains(id) || Arc::strong_count(turn) > 1);
    }
}

/// What asking an unlinked machine for its Ferryx came to.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum LinkAnswer {
    Linked,
    /// It has none, or one too old to be linked.
    Plain,
    /// Its Ferryx says nothing usable, so it may own documents. A new pane repairs it.
    Unclear,
}

pub(super) fn plain_host_key(host_id: &str) -> String {
    format!("host:{host_id}")
}

pub(super) fn plain_layout_key(workspace_id: &str, worktree_key: Option<&str>) -> String {
    format!("layout:{}", serde_json::json!([workspace_id, worktree_key]))
}

pub(super) fn plain_view_key(workspace_id: &str) -> String {
    format!("view:{workspace_id}")
}

/// Another machine under the same host id has not answered.
pub(super) fn plain_connection(host: &crate::ssh::SshHost) -> String {
    serde_json::json!([host.target(), host.port, host.identity_file, host.jump_host]).to_string()
}

/// The records of `plain_ssh_targets.json`. A file that cannot be parsed is set aside and read as
/// empty; one that cannot be read is an error.
pub(super) fn load(path: &Path) -> Result<BTreeMap<String, String>, String> {
    if is_malformed(path)? {
        // Looked at again under the lock, so a file another writer has just replaced stays.
        let _lock = RemoteSnapshotFileLock::acquire(&path.with_extension("lock"))
            .map_err(|error| format!("PLAIN_SSH_TARGETS_LOCK: {error}"))?;
        if is_malformed(path)? {
            set_aside(path)?;
        }
    }
    paired_ssh_panes::load(path)
}

fn is_malformed(path: &Path) -> Result<bool, String> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(serde_json::from_slice::<BTreeMap<String, String>>(&bytes).is_err()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(format!("PLAIN_SSH_TARGETS_READ: {error}")),
    }
}

fn set_aside(path: &Path) -> Result<(), String> {
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis());
    let mut aside = path.as_os_str().to_owned();
    aside.push(format!(".corrupt-{now_ms}"));
    let aside = PathBuf::from(aside);
    std::fs::rename(path, &aside)
        .map_err(|error| format!("PLAIN_SSH_TARGETS_QUARANTINE: {error}"))?;
    tracing::warn!(
        path = %aside.display(),
        "The record of SSH targets without Ferryx could not be parsed and was set aside; starting empty"
    );
    Ok(())
}

fn insert(path: &Path, key: &str, value: &str) -> Result<(), String> {
    load(path)?;
    paired_ssh_panes::insert(path, key, value)
}

fn remove(path: &Path, key: &str) -> Result<(), String> {
    load(path)?;
    paired_ssh_panes::remove(path, key)
}

fn known_hosts(store: &Path) -> Result<HashSet<String>, IpcError> {
    let hosts = ferryx_ssh::ipc_ssh::load_store(store)?.hosts;
    Ok(hosts.into_iter().map(|host| host.id).collect())
}

/// Forgets the answers of SSH hosts, and the documents of projects, that were removed.
fn drop_removed(path: &Path, store: &Path, hosts: &HashSet<String>) -> Result<(), IpcError> {
    let projects = crate::ssh::projects::read_projects(store)?;
    for key in load(path).map_err(IpcError::internal)?.keys() {
        let is_known = match key.split_once(':') {
            Some(("host", id)) => hosts.contains(id),
            Some(("view", workspace)) => projects.contains_key(workspace),
            Some(("layout", document)) => {
                serde_json::from_str::<(String, Option<String>)>(document)
                    .is_ok_and(|(workspace, _)| projects.contains_key(&workspace))
            }
            _ => true,
        };
        if !is_known {
            remove(path, key).map_err(IpcError::internal)?;
        }
    }
    Ok(())
}

impl DaemonSessionService {
    pub(super) fn plain_targets_path(&self) -> PathBuf {
        self.paired_ssh_panes_path()
            .with_file_name("plain_ssh_targets.json")
    }

    /// Whether `key` is recorded; `Err` when the record cannot be read.
    pub(super) async fn plain_recorded(&self, key: String) -> Result<bool, IpcError> {
        let path = self.plain_targets_path();
        ferryx_foundation::blocking::run_blocking(move || {
            load(&path)
                .map(|recorded| recorded.contains_key(&key))
                .map_err(IpcError::internal)
        })
        .await
    }

    /// Notes that the document `key` names is kept here as the only copy.
    pub(super) async fn keep_plain(&self, key: String) -> Result<(), IpcError> {
        if self.plain_recorded(key.clone()).await? {
            return Ok(());
        }
        let path = self.plain_targets_path();
        ferryx_foundation::blocking::run_blocking(move || {
            insert(&path, &key, "").map_err(IpcError::internal)
        })
        .await
    }

    pub(super) async fn drop_plain(&self, key: String) {
        let path = self.plain_targets_path();
        let dropped = ferryx_foundation::blocking::run_blocking(move || {
            remove(&path, &key).map_err(IpcError::internal)
        })
        .await;
        if let Err(error) = dropped {
            tracing::warn!(error = %error.message, "Could not update the SSH targets without Ferryx");
        }
    }

    /// Whether opening a worktree of a machine without Ferryx asks it again.
    pub(super) fn plain_answer_is_old(&self, workspace_id: &str) -> bool {
        let documents = self.ssh_documents.lock();
        let Some(host) = documents.probing.unlinked.get(workspace_id) else {
            return false;
        };
        documents
            .probing
            .probe(host)
            .is_none_or(|probe| probe.next.is_none() || probe.settled_at.elapsed() >= PROBE_RETRY)
    }

    /// A login to `host_id` worked, or the person gave it a new password: what kept reads from
    /// asking it is over.
    pub(crate) fn forget_failed_ssh_logins(&self, host_id: &str) {
        let mut documents = self.ssh_documents.lock();
        let probes = &mut documents.probing.probes;
        if probes
            .get(host_id)
            .is_some_and(|probe| probe.answer.is_none())
        {
            probes.remove(host_id);
        }
    }

    /// The failures in a row of asking `host_id`, and the pause after the last; `None` when reads
    /// do not ask it again.
    #[cfg(feature = "test-support")]
    pub fn ssh_probe_for_test(&self, host_id: &str) -> Option<(u32, Option<Duration>)> {
        let documents = self.ssh_documents.lock();
        let probe = documents.probing.probes.get(host_id)?;
        let pause = probe.next.map(|next| next - probe.settled_at);
        Some((probe.failures, pause))
    }

    /// Ends the pause after the last attempt to ask `host_id`.
    #[cfg(feature = "test-support")]
    pub fn end_ssh_probe_pause_for_test(&self, host_id: &str) {
        let mut documents = self.ssh_documents.lock();
        if let Some(probe) = documents.probing.probes.get_mut(host_id) {
            probe.next = probe.next.map(|_| Instant::now());
        }
    }

    /// Returns once `host_id` is not being asked.
    #[cfg(feature = "test-support")]
    pub async fn ssh_probe_settled_for_test(&self, host_id: &str) {
        let asking = {
            let documents = self.ssh_documents.lock();
            documents.probing.asking.get(host_id).cloned()
        };
        if let Some(asking) = asking {
            drop(asking.lock().await);
        }
    }

    /// The hosts whose probe state is kept here: outcomes, then locks.
    #[cfg(feature = "test-support")]
    pub fn ssh_probe_hosts_for_test(&self) -> (HashSet<String>, HashSet<String>) {
        let documents = self.ssh_documents.lock();
        let probing = &documents.probing;
        (
            probing.probes.keys().cloned().collect(),
            probing.asking.keys().cloned().collect(),
        )
    }

    /// Asks the unlinked machine of `workspace_id` for its Ferryx when that is due, without holding
    /// up the read that needs it: a phone may be the only one to ask.
    pub(super) fn probe_later(&self, workspace_id: &str) {
        let Some(service) = self.this.upgrade() else {
            return;
        };
        let (host, turn) = {
            let mut documents = self.ssh_documents.lock();
            let probing = &mut documents.probing;
            // A linked target that only lacks the capability is kept here too, and not asked.
            let Some(host) = probing.unlinked.get(workspace_id).cloned() else {
                return;
            };
            let asking = Arc::clone(probing.asking.entry(host.id.clone()).or_default());
            let Ok(turn) = asking.try_lock_owned() else {
                return;
            };
            let now = Instant::now();
            let is_due = probing
                .probe(&host)
                .is_none_or(|probe| probe.next.is_some_and(|next| next <= now));
            if !is_due {
                return;
            }
            (host, turn)
        };
        let workspace = workspace_id.to_owned();
        ferryx_foundation::task::spawn(async move {
            let _turn = turn;
            let asked = service.ask_ssh_machine(&workspace).await;
            service
                .ssh_documents
                .lock()
                .probing
                .settle_probe(&host, &asked);
            if matches!(asked, Ok(LinkAnswer::Linked)) {
                service.announce_ssh_workspace_read_again(&workspace);
            }
            if let Err(error) = asked {
                tracing::debug!(error = %error.message, "Could not ask an SSH machine for its Ferryx");
            }
        });
    }

    /// Links the machine of `workspace_id`, as starting a pane there does. One without a usable
    /// Ferryx is left as it is: nothing runs there for another desktop to share, and only a new pane
    /// installs it. The person waits for this one, so it asks even after a refused login. Requests
    /// that wait together share one answer.
    pub(super) async fn link_ssh_machine(
        &self,
        workspace_id: &str,
    ) -> Result<LinkAnswer, IpcError> {
        let called_at = Instant::now();
        let (host, asking) = {
            let mut documents = self.ssh_documents.lock();
            let probing = &mut documents.probing;
            let Some(host) = probing.unlinked.get(workspace_id).cloned() else {
                return Err(IpcError::internal(
                    "The SSH host of this project is unknown",
                ));
            };
            let asking = Arc::clone(probing.asking.entry(host.id.clone()).or_default());
            (host, asking)
        };
        let _turn = asking.lock().await;
        let shared = self
            .ssh_documents
            .lock()
            .probing
            .probe(&host)
            .filter(|probe| probe.settled_at >= called_at)
            .map(|probe| probe.answer);
        if let Some(answer) = shared {
            return answer.ok_or_else(|| IpcError::internal("The SSH host could not be asked"));
        }
        let asked = self.ask_ssh_machine(workspace_id).await;
        self.ssh_documents
            .lock()
            .probing
            .settle_probe(&host, &asked);
        asked
    }

    /// An answer that it has no Ferryx is recorded; a failure to ask is no answer.
    async fn ask_ssh_machine(&self, workspace_id: &str) -> Result<LinkAnswer, IpcError> {
        let Some(service) = self.paired_hosts.lock().clone() else {
            return Ok(LinkAnswer::Unclear);
        };
        let (store, workspace) = (self.ssh_store_path.clone(), workspace_id.to_owned());
        let path = self.plain_targets_path();
        let (host, known) = ferryx_foundation::blocking::run_blocking(move || {
            let (_, host) = crate::ssh::projects::resolve(&store, &workspace)?;
            let known = known_hosts(&store).inspect_err(|error| {
                tracing::warn!(error = %error.message, "Could not list the SSH hosts");
            });
            if let Ok(known) = &known {
                if let Err(error) = drop_removed(&path, &store, known) {
                    tracing::warn!(error = %error.message, "Could not drop the records of removed SSH hosts and projects");
                }
            }
            Ok((host, known.ok()))
        })
        .await?;
        if let Some(known) = known {
            self.ssh_documents.lock().probing.drop_removed(&known);
        }
        match ferryx_ssh::daemon_probe::probe(&host).await? {
            DaemonProbe::Daemon { .. } => {
                Box::pin(crate::ssh::daemon_route::route(&service, &host)).await?;
                Ok(LinkAnswer::Linked)
            }
            DaemonProbe::Incompatible { version: None } => Ok(LinkAnswer::Unclear),
            DaemonProbe::NotInstalled | DaemonProbe::Incompatible { .. } => {
                let path = self.plain_targets_path();
                ferryx_foundation::blocking::run_blocking(move || {
                    let (key, connection) = (plain_host_key(&host.id), plain_connection(&host));
                    insert(&path, &key, &connection).map_err(IpcError::internal)
                })
                .await?;
                Ok(LinkAnswer::Plain)
            }
        }
    }
}
