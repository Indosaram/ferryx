//! Background rescan that surfaces externally created, removed, or moved
//! worktrees in the project list.
//!
//! In-app CRUD already emits `worktree_changed` from the create/remove
//! commands, but worktrees made by running agents or other processes only
//! appeared after the user opened the project again. This module closes the
//! gap the same way Orca's `scanAdmin` does: a sweep per registered git
//! workspace, woken by native watches on each repository's worktree admin
//! store (with a slow safety sweep behind them), gated by a cheap,
//! subprocess-free fingerprint of git's
//! worktree admin state (`$GIT_COMMON_DIR/worktrees`, HEADs, loose refs,
//! packed-refs) so unchanged repositories cost no `git` subprocesses. Any
//! sweep the fingerprint cannot prove unchanged falls back to a real
//! `list_worktrees()` scan; the diff against the previously observed list is
//! emitted as the same `worktree_changed` events CRUD already sends.
//!
//! Scope note: detection lists whatever `git worktree list` reports for the
//! registered repository root (main checkout + linked worktrees). Sibling
//! worktrees of OTHER checkouts outside the root are intentionally not part
//! of a workspace, consistent with the path jail.

use crate::change_events::{emit_worktree_changed, WorktreeChangeKind};
use crate::git::{with_git_budget, GitBudget};
use crate::registry::WorkspaceRegistry;
use crate::{Worktree, WorktreeIdentity, WorktreeManager};
use ferryx_foundation::blocking::run_blocking;
use parking_lot::Mutex;
use std::collections::{HashMap, HashSet};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Safety sweep cadence. The admin-store watches deliver changes within
/// `WATCH_DEBOUNCE`; this sweep only catches what no watch sees (a checkout
/// directory deleted by hand, `git init` in a plain folder, a watch the OS
/// dropped).
pub const WORKTREE_SAFETY_SWEEP_INTERVAL: Duration = Duration::from_secs(10 * 60);

/// Sweep cadence when the OS refuses a file watcher: the polling contract the
/// watches replaced (mirrors Orca's 30s scan TTL).
const WORKTREE_POLL_FALLBACK_INTERVAL: Duration = Duration::from_secs(30);

/// Coalesces the burst of admin-store writes one `git worktree add` makes
/// into one sweep.
const WATCH_DEBOUNCE: Duration = Duration::from_millis(200);

/// Minimum spacing between sweeps woken only by moved refs or HEADs (each
/// commit or checkout in any worktree): the old polling cadence, so busy
/// agents cost no more `git` subprocesses than the 30s sweep did. Checkout
/// additions and removals are never held back by it.
pub const WORKTREE_REF_SWEEP_SPACING: Duration = Duration::from_secs(30);

/// Spacing of the initial reconcile offsets of successive git workspaces.
const RECONCILE_STAGGER_STEP: Duration = Duration::from_secs(30);

/// Bounded reconciliation: force a real scan this often even when the
/// fingerprint proves nothing changed, so anything the probe cannot observe
/// still converges (mirrors Orca's
/// `WORKTREE_SCAN_ADMIN_RECONCILE_INTERVAL_MS`).
const RECONCILE_INTERVAL: Duration = Duration::from_secs(5 * 60);

/// Budget for one fingerprint probe. The probe only reads a handful of small
/// admin files; exceeding this means the filesystem is wedged.
const FINGERPRINT_PROBE_TIMEOUT: Duration = Duration::from_secs(2);

/// Workspace ID assigned to event identities whose branch does not follow the
/// managed `orca/<ws-id>/<slug>` namespace (external worktrees created by
/// other tools).
const DETECTED_WORKSPACE_ID: &str = "detected";

/// Component separator for the fingerprint string. Git ref names and file
/// paths cannot contain NUL, so content can never be confused with framing.
const FINGERPRINT_SEP: char = '\u{0}';

/// One externally-detected worktree change ready to be emitted as
/// `worktree_changed` (same payload shape the CRUD commands emit).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetectedWorktreeChange {
    pub workspace_id: String,
    pub identity: WorktreeIdentity,
    pub kind: WorktreeChangeKind,
}

#[derive(Debug, Default)]
pub struct WorktreeRescanCache {
    entries: Mutex<HashMap<String, RescanEntry>>,
    /// Workspaces whose probe wedged at least once. Permanent until the app
    /// restarts: these never probe again and always reconcile with a real
    /// scan. Tracked independently of the baseline entry so a wedged first
    /// sweep still takes effect even when that sweep's real scan also fails.
    wedged: Mutex<HashSet<String>>,
}

impl WorktreeRescanCache {
    /// Drops cached state for workspaces that are no longer registered.
    /// Without this, a removed workspace's baseline and wedge marker would
    /// outlive it for the life of the process, and a later re-registration
    /// under the same ID would inherit a stale baseline that suppresses the
    /// events its new checkout deserves.
    fn retain_workspaces(&self, active: &HashSet<String>) {
        self.entries.lock().retain(|id, _| active.contains(id));
        self.wedged.lock().retain(|id| active.contains(id));
    }
}

/// Deterministic stagger offset for a git workspace's initial `last_scan` so
/// multiple workspaces do not all hit `RECONCILE_INTERVAL` on the same tick.
/// Index 0 gets zero offset so a single workspace reconciles at the exact bound.
fn reconcile_stagger_offset(git_workspace_index: usize) -> Duration {
    let slots = (RECONCILE_INTERVAL.as_secs() / RECONCILE_STAGGER_STEP.as_secs()).max(1) as usize;
    let slot = (git_workspace_index % slots) as u64;
    Duration::from_secs(slot * RECONCILE_STAGGER_STEP.as_secs())
}

#[derive(Debug)]
struct RescanEntry {
    /// Admin fingerprint captured immediately before `worktrees` was scanned.
    /// `None` means the last probe failed; the gate then always opens.
    fingerprint: Option<String>,
    worktrees: Vec<Worktree>,
    /// Time of the last REAL scan. The reconcile bound is measured from this
    /// and ONLY real scans update it — gate extensions must never touch it,
    /// or 30s extensions postpone reconciliation forever.
    last_scan: Instant,
}

enum ProbeOutcome {
    /// The probe finished; `None` means an unexpected admin-store read error.
    Done(Option<String>),
    /// The probe did not finish within the budget (wedged mount). Mirrors
    /// Orca's in-flight probe guard: the gate stays disabled for the
    /// workspace and every sweep reconciles with a real scan.
    TimedOut,
}

/// Reads a cheap, subprocess-free fingerprint of the repository's worktree
/// admin state. It only reads files inside the git directory tree:
///
/// - `<common>/worktrees` entry names (creation, removal, prune)
/// - per entry: HEAD contents, `gitdir` target content and existence,
///   `locked` presence, and the checkout's branch tip via the loose ref
/// - main checkout HEAD + branch tip, plus the HEAD of the checkout the
///   registered root points at when it is a linked worktree
/// - existence of the registered root itself
/// - `packed-refs` / reftable mtime+size (branch tips moved while refs are
///   packed away)
///
/// `None` means "cannot prove unchanged" (not a git checkout, unexpected IO
/// error); the sweep then always performs a real scan. Failing open is the
/// correct direction: a redundant scan costs one `git` subprocess, a missed
/// change costs a stale project list.
pub fn read_worktree_admin_fingerprint(repo_root: &Path) -> Option<String> {
    let git_dir = resolve_git_dir(repo_root)?;
    let common_dir = resolve_common_dir(&git_dir)?;
    let mut parts: Vec<String> = Vec::new();

    // Linked worktree admin entries. A linked worktree's HEAD lives in its
    // admin entry, so checkout/branch switches inside that worktree are
    // observed here; its branch tip is a loose ref under the common store.
    let worktrees_dir = common_dir.join("worktrees");
    match std::fs::read_dir(&worktrees_dir) {
        Ok(entries) => {
            let mut names: Vec<String> = entries
                .filter_map(|entry| entry.ok())
                .filter_map(|entry| {
                    if entry
                        .file_type()
                        .map(|file_type| file_type.is_dir())
                        .unwrap_or(false)
                    {
                        entry.file_name().into_string().ok()
                    } else {
                        None
                    }
                })
                .collect();
            names.sort();
            parts.push(format!(
                "entries:{}",
                names.join(&FINGERPRINT_SEP.to_string())
            ));
            for name in &names {
                let entry_dir = worktrees_dir.join(name);
                let head = read_file_stable(&entry_dir.join("HEAD"))?
                    .trim()
                    .to_string();
                parts.push(format!("head:{name}:{head}"));
                let gitdir = read_file_stable(&entry_dir.join("gitdir"))?
                    .trim()
                    .to_string();
                parts.push(format!("gitdir:{name}:{gitdir}"));
                let checkout_exists = if gitdir.is_empty() {
                    false
                } else {
                    // Git 2.48+ may write a `gitdir` relative to this admin
                    // entry (`worktree.useRelativePaths`); resolving it
                    // against the process cwd would misreport the checkout
                    // as missing.
                    let target = PathBuf::from(&gitdir);
                    let checkout = if target.is_absolute() {
                        target
                    } else {
                        // Strip `\\?\` before joining relative Git paths (`../...` with `/`),
                        // because Windows verbatim paths do not collapse `..` or `/` segments.
                        ferryx_foundation::util::normalize_process_cwd(&entry_dir).join(target)
                    };
                    checkout.exists()
                };
                parts.push(format!("checkout-exists:{name}:{checkout_exists}"));
                parts.push(format!(
                    "locked:{name}:{}",
                    entry_dir.join("locked").exists()
                ));
                if !head.is_empty() {
                    let tip = ref_fingerprint(&common_dir, &head)?;
                    parts.push(format!("ref:{name}:{tip}"));
                }
            }
        }
        // No linked worktrees yet is a stable recorded value.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            parts.push("entries:none".to_string());
        }
        Err(_) => return None,
    }

    // Main checkout HEAD and its branch tip.
    let main_head = read_file_stable(&common_dir.join("HEAD"))?;
    parts.push(format!("main-head:{}", main_head.trim()));
    if !main_head.is_empty() {
        let tip = ref_fingerprint(&common_dir, &main_head)?;
        parts.push(format!("main-ref:{tip}"));
    }

    // HEAD of the checkout the registered root points at, when that checkout
    // is itself a linked worktree rather than the main checkout. (Identical
    // to `main-head` for the common case, so it is only recorded when the
    // paths differ.)
    if git_dir != common_dir {
        let root_head = read_file_stable(&git_dir.join("HEAD"))?;
        parts.push(format!("root-head:{}", root_head.trim()));
        if !root_head.is_empty() {
            let tip = ref_fingerprint(&common_dir, &root_head)?;
            parts.push(format!("root-ref:{tip}"));
        }
    }

    // Presence of the registered checkout itself (removed/moved project).
    parts.push(format!("root-exists:{}", repo_root.exists()));

    // Packed ref storage: branch tips moved while loose refs are packed away.
    parts.push(store_entry_fingerprint(
        &common_dir.join("packed-refs"),
        "packed-refs",
    )?);
    parts.push(store_entry_fingerprint(
        &common_dir.join("reftable"),
        "reftable",
    )?);

    Some(parts.join(&FINGERPRINT_SEP.to_string()))
}

struct ProbeRequest {
    repo_root: PathBuf,
    reply: std::sync::mpsc::Sender<Option<String>>,
}

struct ProbeWorker {
    tx: Option<std::sync::mpsc::Sender<ProbeRequest>>,
}

impl ProbeWorker {
    fn spawn_sender() -> Option<std::sync::mpsc::Sender<ProbeRequest>> {
        let (tx, rx) = std::sync::mpsc::channel::<ProbeRequest>();
        std::thread::Builder::new()
            .name("worktree-fingerprint".to_string())
            .spawn(move || {
                while let Ok(request) = rx.recv() {
                    let _ = request
                        .reply
                        .send(read_worktree_admin_fingerprint(&request.repo_root));
                }
            })
            .ok()?;
        Some(tx)
    }

    fn probe(&mut self, repo_root: &Path) -> ProbeOutcome {
        if self.tx.is_none() {
            self.tx = Self::spawn_sender();
        }
        let Some(tx) = self.tx.as_ref() else {
            return ProbeOutcome::Done(None);
        };
        let (reply_tx, reply_rx) = std::sync::mpsc::channel();
        if tx
            .send(ProbeRequest {
                repo_root: repo_root.to_path_buf(),
                reply: reply_tx,
            })
            .is_err()
        {
            // Worker exited unexpectedly; respawn once.
            self.tx = Self::spawn_sender();
            let Some(tx) = self.tx.as_ref() else {
                return ProbeOutcome::Done(None);
            };
            let (retry_tx, retry_rx) = std::sync::mpsc::channel();
            if tx
                .send(ProbeRequest {
                    repo_root: repo_root.to_path_buf(),
                    reply: retry_tx,
                })
                .is_err()
            {
                self.tx = None;
                return ProbeOutcome::Done(None);
            }
            return self.await_reply(retry_rx);
        }
        self.await_reply(reply_rx)
    }

    fn await_reply(&mut self, reply_rx: std::sync::mpsc::Receiver<Option<String>>) -> ProbeOutcome {
        match reply_rx.recv_timeout(FINGERPRINT_PROBE_TIMEOUT) {
            Ok(result) => ProbeOutcome::Done(result),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                // Detach the wedged worker so healthy workspaces get a fresh
                // worker on the next probe; the caller marks this workspace
                // wedged so it will not wedge another thread.
                self.tx = None;
                ProbeOutcome::TimedOut
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                self.tx = None;
                ProbeOutcome::Done(None)
            }
        }
    }
}

/// Runs the fingerprint probe on a single persistent worker thread with a hard
/// deadline so steady-state sweeps spawn zero OS threads and a wedged mount
/// cannot stall healthy workspaces.
fn probe_fingerprint(repo_root: &Path) -> ProbeOutcome {
    static WORKER: std::sync::LazyLock<Mutex<ProbeWorker>> =
        std::sync::LazyLock::new(|| Mutex::new(ProbeWorker { tx: None }));
    WORKER.lock().probe(repo_root)
}

fn read_file(path: &Path) -> std::io::Result<String> {
    let mut file = std::fs::File::open(path)?;
    let mut contents = Vec::new();
    file.read_to_end(&mut contents)?;
    Ok(String::from_utf8_lossy(&contents).into_owned())
}

/// Reads a file whose absence is a meaningful, stable value; unexpected read
/// failures yield `None` and fail the whole probe.
fn read_file_stable(path: &Path) -> Option<String> {
    match read_file(path) {
        Ok(contents) => Some(contents),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Some(String::new()),
        Err(_) => None,
    }
}

fn resolve_git_dir(repo_root: &Path) -> Option<PathBuf> {
    let dot_git = repo_root.join(".git");
    match std::fs::metadata(&dot_git) {
        Ok(meta) if meta.is_dir() => Some(dot_git),
        Ok(_) => {
            // `.git` file (`gitdir: <path>`): repo_root is itself a linked
            // worktree of some other repository.
            let contents = read_file(&dot_git).ok()?;
            let target = contents.lines().next()?.trim();
            let target = target.strip_prefix("gitdir:")?.trim();
            let path = PathBuf::from(target);
            Some(if path.is_absolute() {
                path
            } else {
                repo_root.join(path)
            })
        }
        Err(_) => None,
    }
}

/// Resolves the common git dir of a checkout. The main checkout's admin dir
/// is the common dir itself; linked worktrees point back via `commondir`.
fn resolve_common_dir(git_dir: &Path) -> Option<PathBuf> {
    match read_file_stable(&git_dir.join("commondir")) {
        None => None,
        Some(contents) if !contents.is_empty() => {
            let target = PathBuf::from(contents.trim());
            Some(if target.is_absolute() {
                target
            } else {
                git_dir.join(target)
            })
        }
        Some(_) => Some(git_dir.to_path_buf()),
    }
}

/// Resolves a HEAD value (`ref: <name>` or an oid) to its fingerprint: the
/// loose ref's content, or a stable marker when the ref is packed away
/// (packed-refs/reftable metadata covers moves of the packed copy). Only
/// relative POSIX refs under `refs/` are followed, so a hand-edited HEAD
/// cannot steer the probe outside the ref store — backslashes, colons, and
/// absolute paths are rejected too because the Win32 filesystem layer would
/// otherwise honor them as separators/drive specs. Symlinked refs are out
/// of scope: the admin store is git-owned and git itself never creates
/// them; anyone able to plant one already owns the repository.
fn ref_fingerprint(common_dir: &Path, head_value: &str) -> Option<String> {
    let reference = match head_value.strip_prefix("ref:") {
        Some(reference) => reference.trim(),
        None => return Some(head_value.trim().to_string()),
    };
    let escapes_store = !reference.starts_with("refs/")
        || reference.split('/').any(|part| part == "..")
        || reference.contains('\\')
        || reference.contains(':')
        || reference.starts_with('/');
    if escapes_store {
        return Some(format!("unfollowed:{reference}"));
    }
    match read_file(&common_dir.join(reference)) {
        Ok(content) => Some(content.trim().to_string()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            Some(format!("packed:{reference}"))
        }
        Err(_) => None,
    }
}

fn store_entry_fingerprint(path: &Path, label: &str) -> Option<String> {
    match std::fs::metadata(path) {
        Ok(meta) => Some(format!("{label}:{:?}:{}", meta.modified().ok(), meta.len())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            Some(format!("{label}:absent"))
        }
        Err(_) => None,
    }
}

/// Diffs two real-scan snapshots into `worktree_changed` events, keyed by
/// checkout path.
fn diff_worktrees(
    old: &[Worktree],
    new: &[Worktree],
    workspace_id: &str,
) -> Vec<DetectedWorktreeChange> {
    let old_by_path: HashMap<&Path, &Worktree> = old
        .iter()
        .map(|worktree| (worktree.path.as_path(), worktree))
        .collect();
    let new_by_path: HashMap<&Path, &Worktree> = new
        .iter()
        .map(|worktree| (worktree.path.as_path(), worktree))
        .collect();

    let mut changes = Vec::new();
    for worktree in new {
        if !old_by_path.contains_key(worktree.path.as_path()) {
            changes.push(DetectedWorktreeChange {
                workspace_id: workspace_id.to_string(),
                identity: detected_identity(worktree),
                kind: WorktreeChangeKind::Created,
            });
        }
    }
    for worktree in old {
        if !new_by_path.contains_key(worktree.path.as_path()) {
            changes.push(DetectedWorktreeChange {
                workspace_id: workspace_id.to_string(),
                identity: detected_identity(worktree),
                kind: WorktreeChangeKind::Pruned,
            });
        }
    }
    for worktree in new {
        if let Some(previous) = old_by_path.get(worktree.path.as_path()) {
            if !worktree_equivalent(previous, worktree) {
                changes.push(DetectedWorktreeChange {
                    workspace_id: workspace_id.to_string(),
                    identity: detected_identity(worktree),
                    kind: WorktreeChangeKind::Updated,
                });
            }
        }
    }
    changes
}

fn worktree_equivalent(previous: &Worktree, current: &Worktree) -> bool {
    previous.head == current.head
        && previous.branch == current.branch
        && previous.bare == current.bare
        && previous.detached == current.detached
        && previous.locked == current.locked
        && previous.prunable == current.prunable
}

/// Identity for events about externally managed worktrees: parses the managed
/// `orca/<ws-id>/<slug>` branch namespace when possible, else falls back to a
/// stable `detected` workspace with the checkout's directory name.
fn detected_identity(worktree: &Worktree) -> WorktreeIdentity {
    if let Some(info) = worktree.orca_info() {
        return WorktreeIdentity {
            ws_id: info.ws_id,
            slug: info.slug,
        };
    }
    WorktreeIdentity {
        ws_id: DETECTED_WORKSPACE_ID.to_string(),
        slug: worktree
            .path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "root".to_string()),
    }
}

/// Runs one sweep over every registered git workspace and returns the
/// detected changes. The first observation of a workspace is a silent
/// baseline: existing worktrees are recorded without emitting events, so
/// startup cannot flood the UI with events for worktrees that already
/// existed.
pub fn sweep_registry_once(
    cache: &WorktreeRescanCache,
    registry: &WorkspaceRegistry,
    now: Instant,
) -> Vec<DetectedWorktreeChange> {
    sweep_with_probe(cache, registry, now, probe_fingerprint)
}

fn sweep_with_probe<F>(
    cache: &WorktreeRescanCache,
    registry: &WorkspaceRegistry,
    now: Instant,
    probe: F,
) -> Vec<DetectedWorktreeChange>
where
    F: Fn(&Path) -> ProbeOutcome,
{
    let mut workspaces = registry.list();
    workspaces.sort_by(|(a, _), (b, _)| a.cmp(b));
    let active_ids: HashSet<String> = workspaces.iter().map(|(id, _)| id.clone()).collect();
    cache.retain_workspaces(&active_ids);

    let mut changes = Vec::new();
    let mut git_index = 0usize;
    for (workspace_id, manager) in workspaces {
        let stagger = if manager.is_git_backed() {
            let offset = reconcile_stagger_offset(git_index);
            git_index += 1;
            offset
        } else {
            Duration::ZERO
        };
        changes.extend(sweep_workspace_with_probe(
            cache,
            &workspace_id,
            &manager,
            now,
            stagger,
            &probe,
        ));
    }
    changes
}

/// Sweeps one workspace: gate by fingerprint, else real scan + diff. All
/// filesystem and git-subprocess work happens here with no cache lock held.
fn sweep_workspace_with_probe<F>(
    cache: &WorktreeRescanCache,
    workspace_id: &str,
    manager: &WorktreeManager,
    now: Instant,
    stagger: Duration,
    probe: &F,
) -> Vec<DetectedWorktreeChange>
where
    F: Fn(&Path) -> ProbeOutcome,
{
    let git_backed = match manager.git_backing() {
        Ok(git_backed) => git_backed,
        Err(error) => {
            // Unknown: keep the baseline, so no row is reported as removed.
            tracing::warn!(workspace_id = %workspace_id, %error, "worktree rescan failed");
            return Vec::new();
        }
    };
    if !git_backed {
        // A plain folder has no worktrees, but it keeps a baseline so a later
        // `git init` surfaces its main checkout (and a removed `.git` prunes
        // the rows) instead of passing as a silent first observation.
        let mut entries = cache.entries.lock();
        let prior = entries.insert(
            workspace_id.to_string(),
            RescanEntry {
                fingerprint: None,
                worktrees: Vec::new(),
                last_scan: now,
            },
        );
        return prior
            .map(|entry| diff_worktrees(&entry.worktrees, &[], workspace_id))
            .unwrap_or_default();
    }
    let repo_root = manager.repo_root().to_path_buf();

    // Read only the cached gate state (never cloning `entry.worktrees`) without
    // holding the lock across IO.
    let (stored_fingerprint, reconcile_due) = {
        let entries = cache.entries.lock();
        match entries.get(workspace_id) {
            Some(entry) => (
                entry.fingerprint.clone(),
                now.saturating_duration_since(entry.last_scan) >= RECONCILE_INTERVAL,
            ),
            None => (None, false),
        }
    };
    let probe_wedged = cache.wedged.lock().contains(workspace_id);

    let captured = if probe_wedged {
        None
    } else {
        match probe(&repo_root) {
            ProbeOutcome::TimedOut => {
                // Persist the wedge before anything else so a failed scan
                // cannot re-arm the gate: wedged workspaces never probe
                // again; every sweep reconciles with a real scan.
                cache.wedged.lock().insert(workspace_id.to_string());
                None
            }
            ProbeOutcome::Done(fingerprint) => fingerprint,
        }
    };

    // Gate: skip the real scan when the fresh probe proves the admin state
    // unchanged and the last real scan is still fresh. Gate extensions must
    // NOT update `last_scan` — that timestamp belongs to real scans only,
    // or 30s extensions postpone reconciliation forever.
    if let Some(fingerprint) = &captured {
        if !reconcile_due && stored_fingerprint.as_deref() == Some(fingerprint.as_str()) {
            return Vec::new();
        }
    }

    let mut scanned = match manager.list_worktrees() {
        Ok(worktrees) => worktrees,
        Err(error) => {
            tracing::warn!(
                workspace_id = %workspace_id,
                error = %error,
                "worktree rescan failed"
            );
            return Vec::new();
        }
    };

    scanned.retain(|row| !super::naming::is_retired_checkout(manager.repo_root(), &row.path));
    let mut entries = cache.entries.lock();
    match entries.get_mut(workspace_id) {
        Some(entry) => {
            let changes = diff_worktrees(&entry.worktrees, &scanned, workspace_id);
            entry.fingerprint = captured;
            entry.worktrees = scanned;
            entry.last_scan = now;
            changes
        }
        None => {
            entries.insert(
                workspace_id.to_string(),
                RescanEntry {
                    fingerprint: captured,
                    worktrees: scanned,
                    last_scan: now.checked_sub(stagger).unwrap_or(now),
                },
            );
            Vec::new()
        }
    }
}

/// Per-workspace scan budget. A wedged filesystem can make `list_worktrees`
/// hang forever; bounding each workspace keeps one bad mount from stalling
/// every other workspace's sweep (and from withholding already-detected
/// events). Generous relative to git subprocess cost; overflow is absorbed
/// by `MissedTickBehavior::Delay`.
const WORKSPACE_SCAN_TIMEOUT: Duration = Duration::from_secs(30);

/// Runs one workspace sweep with a `GitBudget` installed for its whole
/// duration. The budget MUST be installed here, on the blocking-domain
/// worker: `run_git` reads it from a thread-local, so installing it on the
/// async caller would leave every `git` child unbounded. With the budget in
/// scope an expired deadline kills a hung child through its Unix
/// process-group / Windows job-object containment instead of leaking the
/// blocking worker and orphaning `git`.
fn sweep_workspace_with_budget<F>(
    cache: &WorktreeRescanCache,
    workspace_id: &str,
    manager: &WorktreeManager,
    now: Instant,
    stagger: Duration,
    probe: &F,
    budget: GitBudget,
) -> Vec<DetectedWorktreeChange>
where
    F: Fn(&Path) -> ProbeOutcome,
{
    with_git_budget(budget, || {
        sweep_workspace_with_probe(cache, workspace_id, manager, now, stagger, probe)
    })
}

/// Maximum number of workspaces swept concurrently during multi-workspace baseline, reconcile,
/// or safety sweeps. Bounded so a 100-workspace fleet saturates cores without spawning an
/// unbounded storm of `git worktree list` children.
const RESCAN_SWEEP_CONCURRENCY: usize = 8;

/// The canonical common git dir and subdirectories whose writes can move the admin fingerprint of
/// `repo_root`: the common git dir itself (HEAD, packed-refs, the `worktrees` dir appearing),
/// plus `worktrees/` (per-checkout HEAD, gitdir, locked), `refs/heads/` (branch tips) and
/// `reftable/` when they exist. Objects and logs are never watched. `None` when `repo_root` is
/// no checkout.
fn admin_watch_target(
    repo_root: &Path,
) -> Option<(PathBuf, Vec<(PathBuf, notify::RecursiveMode)>)> {
    use notify::RecursiveMode::{NonRecursive, Recursive};
    // Canonical, so a linked checkout's `<admin>/../..` commondir and the
    // main checkout name the same directories (and match the OS's event paths).
    let common_dir = resolve_git_dir(repo_root)
        .and_then(|dir| resolve_common_dir(&dir))
        .and_then(|dir| std::fs::canonicalize(dir).ok())?;
    let mut paths = Vec::new();
    for (relative, mode) in [
        ("", NonRecursive),
        ("worktrees", Recursive),
        ("refs/heads", Recursive),
        ("reftable", NonRecursive),
    ] {
        let path = if relative.is_empty() {
            common_dir.clone()
        } else {
            common_dir.join(relative)
        };
        if path.is_dir() {
            paths.push((path, mode));
        }
    }
    Some((common_dir, paths))
}

#[cfg(test)]
fn admin_watch_paths(repo_root: &Path) -> Vec<(PathBuf, notify::RecursiveMode)> {
    admin_watch_target(repo_root)
        .map(|(_, paths)| paths)
        .unwrap_or_default()
}

/// Native watches on the admin stores of every registered git workspace. Any
/// write there wakes the rescan, which the fingerprint gate keeps cheap.
/// Windows uses the same `notify` backend (ReadDirectoryChangesW), macOS
/// FSEvents, Linux inotify.
struct AdminWatch {
    watcher: notify::RecommendedWatcher,
    watched: HashMap<PathBuf, notify::RecursiveMode>,
    /// Per registered `repo_root`: its canonical common git dir and the paths currently watched
    /// for it, so single-repo wakes can target only the dirty root without re-syncing the fleet.
    watched_by_root: HashMap<PathBuf, (PathBuf, Vec<PathBuf>)>,
    /// Paths the OS reported removed. A watched directory that was deleted
    /// (git drops an empty `worktrees/`) lost its native watch even when it
    /// is recreated under the same name, so `sync` re-arms these.
    removed: Arc<Mutex<HashSet<PathBuf>>>,
    /// Raw event paths from non-`Nothing` watch notifications since the previous sweep.
    dirty_paths: Arc<Mutex<Vec<PathBuf>>>,
    /// Set when the watch backend drops/overflows events or emits a pathless notification,
    /// requiring a full-fleet sweep rather than a dirty-root targeted sweep.
    full_sweep_needed: Arc<std::sync::atomic::AtomicBool>,
    /// Set by an event that may have added, removed or moved a checkout.
    /// Such a change skips the ref-change spacing (see `run_rescan_loop`).
    worktree_set_changed: Arc<std::sync::atomic::AtomicBool>,
}

/// What an admin-store event can have changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum AdminChange {
    /// Nothing the fingerprint covers: reads, index refreshes (`git status`
    /// in any checkout), fetch/merge bookkeeping and reflogs.
    Nothing,
    /// A branch tip or a checkout's HEAD: what every commit or checkout in
    /// any worktree writes.
    Refs,
    /// The set of checkouts: `worktrees/` itself, an entry in it, or an
    /// entry's `gitdir`/`locked` (add, remove, move, prune, lock).
    WorktreeSet,
}

fn classify_admin_event(event: &notify::Event) -> AdminChange {
    if matches!(event.kind, notify::EventKind::Access(_)) {
        return AdminChange::Nothing;
    }
    event
        .paths
        .iter()
        .map(|path| classify_admin_path(path))
        .max()
        // An event without paths (a rescan request from the backend) may hide anything.
        .unwrap_or(AdminChange::WorktreeSet)
}

/// Classifies one path under a watched admin store by its last components,
/// so the directories above the repository never matter.
fn classify_admin_path(path: &Path) -> AdminChange {
    let names: Vec<&std::ffi::OsStr> = path.components().map(|part| part.as_os_str()).collect();
    let from_end = |back: usize| {
        names
            .len()
            .checked_sub(back + 1)
            .and_then(|index| names[index].to_str())
    };
    let worktrees_at = |back: usize| from_end(back) == Some("worktrees");
    if worktrees_at(0)
        || worktrees_at(1)
        || (worktrees_at(2) && matches!(from_end(0), Some("gitdir" | "locked")))
    {
        return AdminChange::WorktreeSet;
    }
    // Names under `refs/` are branch names (a branch may be called `index`).
    let in_refs = names.iter().any(|part| *part == "refs");
    if !in_refs
        && matches!(
            from_end(0),
            Some(
                "index"
                    | "index.lock"
                    | "FETCH_HEAD"
                    | "ORIG_HEAD"
                    | "COMMIT_EDITMSG"
                    | "AUTO_MERGE"
            )
        )
    {
        return AdminChange::Nothing;
    }
    // Reflogs: `<common>/logs/HEAD`, `<common>/logs/refs/...` and
    // `worktrees/<name>/logs/HEAD` (a checkout named `logs` is not one).
    if let Some(logs) = names.iter().rposition(|part| *part == "logs") {
        let tail = &names[logs + 1..];
        let is_reflog = (tail.len() == 1 && tail[0] == "HEAD")
            || tail.first().is_some_and(|first| *first == "refs");
        let names_a_checkout = logs > 0 && names[logs - 1] == "worktrees";
        if is_reflog && !names_a_checkout {
            return AdminChange::Nothing;
        }
    }
    AdminChange::Refs
}

impl AdminWatch {
    fn new(wake: tokio::sync::mpsc::Sender<()>) -> notify::Result<Self> {
        let removed: Arc<Mutex<HashSet<PathBuf>>> = Arc::default();
        let reported = Arc::clone(&removed);
        let dirty_paths: Arc<Mutex<Vec<PathBuf>>> = Arc::default();
        let dirty = Arc::clone(&dirty_paths);
        let full_sweep_needed: Arc<std::sync::atomic::AtomicBool> = Arc::default();
        let full_needed = Arc::clone(&full_sweep_needed);
        let worktree_set_changed: Arc<std::sync::atomic::AtomicBool> = Arc::default();
        let set_changed = Arc::clone(&worktree_set_changed);
        let watcher = notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
            let change = match event {
                Ok(event) => {
                    if matches!(event.kind, notify::EventKind::Remove(_)) {
                        reported.lock().extend(event.paths.iter().cloned());
                    }
                    let change = classify_admin_event(&event);
                    if change != AdminChange::Nothing {
                        if event.paths.is_empty() {
                            full_needed.store(true, std::sync::atomic::Ordering::Release);
                        } else {
                            dirty.lock().extend(event.paths);
                        }
                    }
                    change
                }
                // A dropped or overflowed watch may have hidden a change.
                Err(error) => {
                    tracing::debug!(%error, "worktree admin watch error");
                    full_needed.store(true, std::sync::atomic::Ordering::Release);
                    AdminChange::WorktreeSet
                }
            };
            match change {
                AdminChange::Nothing => return,
                AdminChange::Refs => {}
                // Stored before the wake, so the loop sees it once woken.
                AdminChange::WorktreeSet => {
                    set_changed.store(true, std::sync::atomic::Ordering::Release)
                }
            }
            // Full means a sweep is already pending; closed means shutdown.
            let _ = wake.try_send(());
        })?;
        Ok(Self {
            watcher,
            watched: HashMap::new(),
            watched_by_root: HashMap::new(),
            removed,
            dirty_paths,
            full_sweep_needed,
            worktree_set_changed,
        })
    }

    /// Maps raw watch event paths to the registered `repo_root`s whose canonical common git dir
    /// contains them. Returns `None` when `event_paths` is empty or any path fails to match a
    /// known watched common dir (caller safely falls back to a full sweep).
    fn match_dirty_roots(&self, event_paths: &[PathBuf]) -> Option<HashSet<PathBuf>> {
        if event_paths.is_empty() || self.watched_by_root.is_empty() {
            return None;
        }
        let mut matched = HashSet::new();
        for event_path in event_paths {
            let mut found = false;
            for (repo_root, (common_dir, _)) in &self.watched_by_root {
                if event_path.starts_with(common_dir) {
                    matched.insert(repo_root.clone());
                    found = true;
                }
            }
            if !found {
                return None;
            }
        }
        Some(matched)
    }

    /// Re-arms the watch set for `roots`: directories that appeared (a first
    /// `worktrees/`) are added, ones that went away are dropped. Blocking.
    fn sync(&mut self, roots: &[PathBuf]) {
        use notify::Watcher as _;
        let mut wanted: HashMap<PathBuf, notify::RecursiveMode> = HashMap::new();
        let mut by_root: HashMap<PathBuf, (PathBuf, Vec<PathBuf>)> =
            HashMap::with_capacity(roots.len());
        for root in roots {
            if let Some((common_dir, paths)) = admin_watch_target(root) {
                let mut root_paths = Vec::with_capacity(paths.len());
                for (path, mode) in paths {
                    root_paths.push(path.clone());
                    wanted.insert(path, mode);
                }
                by_root.insert(root.clone(), (common_dir, root_paths));
            }
        }
        let removed = std::mem::take(&mut *self.removed.lock());
        self.watched.retain(|path, mode| {
            if wanted.get(path) == Some(&*mode) && !removed.contains(path) {
                return true;
            }
            // Gone already when its directory was deleted.
            let _ = self.watcher.unwatch(path);
            false
        });
        for (path, mode) in wanted {
            if self.watched.contains_key(&path) {
                continue;
            }
            match self.watcher.watch(&path, mode) {
                Ok(()) => {
                    self.watched.insert(path, mode);
                }
                // The safety sweep still covers it.
                Err(error) => tracing::warn!(
                    path = %path.display(),
                    %error,
                    "cannot watch worktree admin dir"
                ),
            }
        }
        self.watched_by_root = by_root;
    }

    /// Re-arms watches ONLY for `dirty_roots`, leaving all other registered workspaces untouched.
    fn sync_subset(&mut self, dirty_roots: &[PathBuf]) {
        use notify::Watcher as _;
        let removed = std::mem::take(&mut *self.removed.lock());
        // Drop any removed watch paths first so recreated directories get freshly armed.
        for path in &removed {
            if self.watched.remove(path).is_some() {
                let _ = self.watcher.unwatch(path);
            }
        }

        let dirty_set: HashSet<&PathBuf> = dirty_roots.iter().collect();
        // Collect paths still needed by non-dirty roots so we never unwatch a shared common dir.
        let mut kept_by_others: HashSet<PathBuf> = HashSet::new();
        for (root, (_, paths)) in &self.watched_by_root {
            if !dirty_set.contains(root) {
                kept_by_others.extend(paths.iter().cloned());
            }
        }

        let mut wanted_dirty: HashMap<PathBuf, notify::RecursiveMode> = HashMap::new();
        let mut old_dirty_paths: Vec<PathBuf> = Vec::new();
        for root in dirty_roots {
            if let Some((_, old_paths)) = self.watched_by_root.remove(root) {
                old_dirty_paths.extend(old_paths);
            }
            if let Some((common_dir, paths)) = admin_watch_target(root) {
                let mut root_paths = Vec::with_capacity(paths.len());
                for (path, mode) in paths {
                    root_paths.push(path.clone());
                    wanted_dirty.insert(path, mode);
                }
                self.watched_by_root
                    .insert(root.clone(), (common_dir, root_paths));
            }
        }

        for old_path in old_dirty_paths {
            if kept_by_others.contains(&old_path) {
                continue;
            }
            let keep = wanted_dirty
                .get(&old_path)
                .is_some_and(|mode| self.watched.get(&old_path) == Some(mode));
            if !keep && self.watched.remove(&old_path).is_some() {
                let _ = self.watcher.unwatch(&old_path);
            }
        }

        for (path, mode) in wanted_dirty {
            if self.watched.get(&path) == Some(&mode) {
                continue;
            }
            if self.watched.remove(&path).is_some() {
                let _ = self.watcher.unwatch(&path);
            }
            match self.watcher.watch(&path, mode) {
                Ok(()) => {
                    self.watched.insert(path, mode);
                }
                Err(error) => tracing::warn!(
                    path = %path.display(),
                    %error,
                    "cannot watch worktree admin dir"
                ),
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SweepTrigger {
    Full,
    Watch { worktree_set_changed: bool },
}

async fn sweep_one_workspace_bounded(
    cache: Arc<WorktreeRescanCache>,
    workspace_id: String,
    manager: WorktreeManager,
    now: Instant,
    stagger: Duration,
) -> (
    String,
    Result<
        Result<Vec<DetectedWorktreeChange>, ferryx_foundation::ipc_error::IpcError>,
        tokio::time::error::Elapsed,
    >,
) {
    let closure_workspace_id = workspace_id.clone();
    let scan = tokio::time::timeout(
        // Deliberately wider than the GitBudget: the budget is
        // what kills a hung git child, this only keeps a wedged
        // sweep from delaying every other workspace forever.
        WORKSPACE_SCAN_TIMEOUT + Duration::from_secs(5),
        run_blocking(move || {
            // Installed on the blocking worker, never on the
            // async caller: the budget is thread-local, so it
            // must live on the thread that spawns git children.
            let (_grant, revoked) = tokio::sync::watch::channel(false);
            let budget = GitBudget {
                deadline: Instant::now() + WORKSPACE_SCAN_TIMEOUT,
                revoked,
                cancelled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
                cancellation: None,
            };
            Ok(sweep_workspace_with_budget(
                &cache,
                &closure_workspace_id,
                &manager,
                now,
                stagger,
                &probe_fingerprint,
                budget,
            ))
        }),
    )
    .await;
    (workspace_id, scan)
}

/// The rescan loop: sweep every registered workspace, then sleep until an
/// admin store changes, the workspace set changes, or the safety sweep is due.
/// A change to the set of checkouts sweeps after `WATCH_DEBOUNCE`; a change
/// that only moved refs or HEADs (every commit an agent makes) sweeps no
/// sooner than `ref_change_spacing` after the previous sweep, so a burst of
/// commits costs one `git` subprocess per spacing, not one per commit.
/// Each workspace is scanned in its own bounded `run_blocking` job (up to
/// `RESCAN_SWEEP_CONCURRENCY` in parallel for multi-workspace sweeps) and its
/// result is handed to `on_scanned` immediately (an empty list included), so
/// a hung scan for one workspace delays (bounded by the timeout) but never
/// blocks the others. The first sweep establishes the baseline silently.
pub async fn run_rescan_loop<F>(
    registry: WorkspaceRegistry,
    ref_change_spacing: Duration,
    mut on_scanned: F,
) where
    F: FnMut(Vec<DetectedWorktreeChange>),
{
    let cache = Arc::new(WorktreeRescanCache::default());
    let (wake, mut woken) = tokio::sync::mpsc::channel(1);
    let mut watch = match AdminWatch::new(wake) {
        Ok(watch) => Some(watch),
        Err(error) => {
            tracing::warn!(%error, "worktree admin watches unavailable; polling instead");
            None
        }
    };
    let worktree_set_changed = watch
        .as_ref()
        .map(|watch| Arc::clone(&watch.worktree_set_changed))
        .unwrap_or_default();
    let dirty_paths = watch
        .as_ref()
        .map(|watch| Arc::clone(&watch.dirty_paths))
        .unwrap_or_default();
    let full_sweep_needed = watch
        .as_ref()
        .map(|watch| Arc::clone(&watch.full_sweep_needed))
        .unwrap_or_default();
    let removed_paths = watch
        .as_ref()
        .map(|watch| Arc::clone(&watch.removed))
        .unwrap_or_default();
    let sweep_interval = if watch.is_some() {
        WORKTREE_SAFETY_SWEEP_INTERVAL
    } else {
        WORKTREE_POLL_FALLBACK_INTERVAL
    };
    let membership = registry.membership_changes();
    let mut ticker = tokio::time::interval(sweep_interval);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // The first tick is immediate: the baseline sweep.
    ticker.tick().await;
    let mut trigger = SweepTrigger::Full;
    loop {
        let now = Instant::now();
        let mut workspaces = registry.list();
        workspaces.sort_by(|(a, _), (b, _)| a.cmp(b));
        // Prune cache state for workspaces removed since the previous
        // sweep so their baselines and wedge markers cannot outlive them.
        let active_ids: HashSet<String> = workspaces.iter().map(|(id, _)| id.clone()).collect();
        cache.retain_workspaces(&active_ids);

        let drained_dirty = std::mem::take(&mut *dirty_paths.lock());
        let overflowed = full_sweep_needed.swap(false, std::sync::atomic::Ordering::AcqRel);
        let has_removed = !removed_paths.lock().is_empty();

        // Decide whether this wake can target only dirty repo roots or requires a full sweep.
        let dirty_target_roots: Option<HashSet<PathBuf>> = match (trigger, overflowed, &watch) {
            (SweepTrigger::Watch { .. }, false, Some(armed)) => {
                armed.match_dirty_roots(&drained_dirty)
            }
            _ => None,
        };

        // Armed before the sweep, so a change racing the scan still wakes the next one.
        if let Some(armed) = watch.take() {
            let sync_outcome = match (&dirty_target_roots, trigger) {
                // Ordinary ref-only watch wake on already-watched roots: skip AdminWatch::sync!
                (
                    Some(_),
                    SweepTrigger::Watch {
                        worktree_set_changed: false,
                    },
                ) if !has_removed => Ok(armed),
                // Worktree-set or removal wake on targeted dirty roots: re-arm only those roots.
                (Some(dirty_roots), SweepTrigger::Watch { .. }) => {
                    let subset: Vec<PathBuf> = dirty_roots.iter().cloned().collect();
                    run_blocking(move || {
                        let mut armed = armed;
                        armed.sync_subset(&subset);
                        Ok(armed)
                    })
                    .await
                }
                // Full baseline / membership / safety / overflow sweep: sync entire fleet.
                _ => {
                    let roots: Vec<PathBuf> = workspaces
                        .iter()
                        .filter(|(_, manager)| manager.is_git_backed())
                        .map(|(_, manager)| manager.repo_root().to_path_buf())
                        .collect();
                    run_blocking(move || {
                        let mut armed = armed;
                        armed.sync(&roots);
                        Ok(armed)
                    })
                    .await
                }
            };
            match sync_outcome {
                Ok(armed) => watch = Some(armed),
                Err(error) => {
                    tracing::warn!(%error, "worktree admin watch sync failed; polling instead");
                    ticker = tokio::time::interval_at(
                        tokio::time::Instant::now() + WORKTREE_POLL_FALLBACK_INTERVAL,
                        WORKTREE_POLL_FALLBACK_INTERVAL,
                    );
                    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                }
            }
        }

        let mut git_index = 0usize;
        let mut scheduled: Vec<(String, WorktreeManager, Duration)> = Vec::new();
        for (workspace_id, manager) in workspaces {
            let stagger = if manager.is_git_backed() {
                let offset = reconcile_stagger_offset(git_index);
                git_index += 1;
                offset
            } else {
                Duration::ZERO
            };
            if let Some(dirty_roots) = &dirty_target_roots {
                if !dirty_roots.contains(manager.repo_root()) {
                    continue;
                }
            }
            scheduled.push((workspace_id, manager, stagger));
        }

        let mut handle_scan_result = |workspace_id: String,
                                      scan: Result<
            Result<Vec<DetectedWorktreeChange>, ferryx_foundation::ipc_error::IpcError>,
            tokio::time::error::Elapsed,
        >| match scan {
            Ok(Ok(changes)) => on_scanned(changes),
            Ok(Err(error)) => {
                tracing::warn!(
                    workspace_id = %workspace_id,
                    error = %error,
                    "worktree rescan sweep failed"
                );
            }
            Err(_elapsed) => {
                tracing::warn!(
                    workspace_id = %workspace_id,
                    "worktree rescan scan exceeded its budget; skipping this sweep"
                );
            }
        };

        if scheduled.len() <= 1 {
            for (workspace_id, manager, stagger) in scheduled {
                let (id, scan) = sweep_one_workspace_bounded(
                    Arc::clone(&cache),
                    workspace_id,
                    manager,
                    now,
                    stagger,
                )
                .await;
                handle_scan_result(id, scan);
            }
        } else {
            let semaphore = Arc::new(tokio::sync::Semaphore::new(RESCAN_SWEEP_CONCURRENCY));
            let mut join_set = tokio::task::JoinSet::new();
            for (workspace_id, manager, stagger) in scheduled {
                let sem = Arc::clone(&semaphore);
                let workspace_cache = Arc::clone(&cache);
                join_set.spawn(async move {
                    let _permit = match sem.acquire_owned().await {
                        Ok(permit) => permit,
                        Err(_) => return (workspace_id, Ok(Ok(Vec::new()))),
                    };
                    sweep_one_workspace_bounded(
                        workspace_cache,
                        workspace_id,
                        manager,
                        now,
                        stagger,
                    )
                    .await
                });
            }
            while let Some(joined) = join_set.join_next().await {
                match joined {
                    Ok((workspace_id, scan)) => handle_scan_result(workspace_id, scan),
                    Err(error) => {
                        tracing::warn!(%error, "worktree rescan worker task failed");
                    }
                }
            }
        }

        let swept_at = tokio::time::Instant::now();
        // When ref-only changes are due a sweep; `None` while there are none.
        let mut refs_due: Option<tokio::time::Instant> = None;
        loop {
            let refs_deadline = async move {
                match refs_due {
                    Some(due) => tokio::time::sleep_until(due).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                _ = ticker.tick() => {
                    trigger = SweepTrigger::Full;
                    break;
                }
                _ = membership.notified() => {
                    trigger = SweepTrigger::Full;
                    break;
                }
                _ = refs_deadline => {
                    trigger = SweepTrigger::Watch {
                        worktree_set_changed: false,
                    };
                    break;
                }
                Some(()) = woken.recv() => {
                    // Let the rest of the burst land, then sweep once for all of it.
                    tokio::time::sleep(WATCH_DEBOUNCE).await;
                    while woken.try_recv().is_ok() {}
                    if worktree_set_changed.swap(false, std::sync::atomic::Ordering::AcqRel) {
                        trigger = SweepTrigger::Watch {
                            worktree_set_changed: true,
                        };
                        break;
                    }
                    refs_due.get_or_insert(swept_at + ref_change_spacing);
                }
            }
        }
    }
}

/// Hands one sweep's detected changes to the registered process-wide
/// `worktree_changed` emitter (a no-op when unregistered).
pub fn emit_detected_changes(changes: Vec<DetectedWorktreeChange>) {
    for change in changes {
        tracing::debug!(
            workspace_id = %change.workspace_id,
            ws_id = %change.identity.ws_id,
            slug = %change.identity.slug,
            kind = ?change.kind,
            "worktree rescan detected an external change"
        );
        if let Err(error) = emit_worktree_changed(change.workspace_id, change.identity, change.kind)
        {
            tracing::warn!(error = %error, "failed to emit worktree rescan change");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git;
    use crate::test_support::setup_test_repo;
    use crate::{CreateWorktreeOptions, WorktreeManager};
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn register_git_workspace() -> (tempfile::TempDir, WorktreeManager, WorkspaceRegistry) {
        let (temp, manager) = setup_test_repo();
        let registry = WorkspaceRegistry::new();
        registry.register("ws-a", manager.repo_root()).unwrap();
        (temp, manager, registry)
    }

    fn worktree_from(path: &Path, head: &str, branch: Option<&str>) -> Worktree {
        Worktree {
            path: path.to_path_buf(),
            head: head.to_string(),
            branch: branch.map(|b| b.to_string()),
            bare: false,
            detached: false,
            locked: None,
            prunable: None,
        }
    }

    /// Lexical `to` expressed relative to the absolute directory `from_dir`.
    fn relative_path(from_dir: &Path, to: &Path) -> PathBuf {
        let from: Vec<_> = from_dir.components().collect();
        let target: Vec<_> = to.components().collect();
        let common = from
            .iter()
            .zip(&target)
            .take_while(|(left, right)| left == right)
            .count();
        let mut relative = PathBuf::new();
        for _ in common..from.len() {
            relative.push("..");
        }
        for component in &target[common..] {
            relative.push(component.as_os_str());
        }
        relative
    }

    #[test]
    fn fingerprint_is_stable_and_tracks_worktree_admin_changes() {
        let (_temp, manager) = setup_test_repo();
        let root = manager.repo_root().to_path_buf();

        let before = read_worktree_admin_fingerprint(&root).expect("git repo has a fingerprint");
        let again = read_worktree_admin_fingerprint(&root).expect("git repo has a fingerprint");
        assert_eq!(before, again, "unchanged repo must not change fingerprint");

        let wt_path = manager.worktree_path_for("ws-a", "task-1").unwrap();
        manager
            .create_worktree(CreateWorktreeOptions::new("ws-a", "task-1", &wt_path))
            .unwrap();
        let with_wt = read_worktree_admin_fingerprint(&root).expect("fingerprint");
        assert_ne!(before, with_wt, "worktree add must change fingerprint");

        std::fs::write(wt_path.join("file.txt"), "x").unwrap();
        git::run_git(&wt_path, &["add", "."]).unwrap();
        git::run_git(&wt_path, &["commit", "-m", "wip"]).unwrap();
        let after_commit = read_worktree_admin_fingerprint(&root).expect("fingerprint");
        assert_ne!(
            with_wt, after_commit,
            "branch tip movement must change fingerprint"
        );

        git::run_git(&wt_path, &["checkout", "-b", "renamed-task"]).unwrap();
        let after_switch = read_worktree_admin_fingerprint(&root).expect("fingerprint");
        assert_ne!(
            after_commit, after_switch,
            "checkout must change fingerprint"
        );

        git::run_git(&root, &["worktree", "lock", wt_path.to_str().unwrap()]).unwrap();
        let after_lock = read_worktree_admin_fingerprint(&root).expect("fingerprint");
        assert_ne!(after_switch, after_lock, "locking must change fingerprint");

        git::run_git(&root, &["worktree", "unlock", wt_path.to_str().unwrap()]).unwrap();
        let after_unlock = read_worktree_admin_fingerprint(&root).expect("fingerprint");
        assert_ne!(
            after_lock, after_unlock,
            "unlocking must change fingerprint"
        );
    }

    #[test]
    fn fingerprint_probes_from_linked_worktree_root_are_stable_and_track_changes() {
        let (_temp, manager) = setup_test_repo();
        let root = manager.repo_root().to_path_buf();
        let wt_path = manager.worktree_path_for("ws-a", "linked").unwrap();
        manager
            .create_worktree(CreateWorktreeOptions::new("ws-a", "linked", &wt_path))
            .unwrap();

        let before = read_worktree_admin_fingerprint(&wt_path).expect("linked root fingerprint");
        let again = read_worktree_admin_fingerprint(&wt_path).expect("linked root fingerprint");
        assert_eq!(before, again);

        let other = manager.worktree_path_for("ws-a", "task-2").unwrap();
        manager
            .create_worktree(CreateWorktreeOptions::new("ws-a", "task-2", &other))
            .unwrap();
        let after = read_worktree_admin_fingerprint(&wt_path).expect("linked root fingerprint");
        assert_ne!(
            before, after,
            "admin store growth must be visible from a linked root"
        );

        manager.safe_delete(&other).unwrap();
        let after_delete =
            read_worktree_admin_fingerprint(&wt_path).expect("linked root fingerprint");
        assert_ne!(
            after, after_delete,
            "admin store shrink must be visible from a linked root"
        );

        let _ = root;
    }

    #[test]
    fn fingerprint_is_none_for_non_git_directories() {
        let plain = tempfile::TempDir::new().unwrap();
        assert_eq!(read_worktree_admin_fingerprint(plain.path()), None);
        assert_eq!(
            read_worktree_admin_fingerprint(&plain.path().join("missing")),
            None
        );
    }

    #[test]
    fn diff_worktrees_reports_created_removed_updated_and_external_identities() {
        let kept = worktree_from(
            Path::new("/repo/wt-kept"),
            "aaa",
            Some("refs/heads/orca/ws/kept"),
        );
        let removed = worktree_from(
            Path::new("/repo/wt-removed"),
            "bbb",
            Some("refs/heads/orca/ws/removed"),
        );
        let updated_old = worktree_from(
            Path::new("/repo/wt-moved"),
            "ccc",
            Some("refs/heads/orca/ws/moved"),
        );
        let updated_new = worktree_from(
            Path::new("/repo/wt-moved"),
            "ddd",
            Some("refs/heads/orca/ws/moved"),
        );
        let created = worktree_from(
            Path::new("/repo/wt-created"),
            "eee",
            Some("refs/heads/orca/ws/created"),
        );
        let external = worktree_from(
            Path::new("/repo/wt-ext"),
            "fff",
            Some("refs/heads/feature-x"),
        );
        let external_new = worktree_from(
            Path::new("/repo/wt-ext"),
            "ggg",
            Some("refs/heads/feature-x"),
        );

        let old = vec![kept.clone(), removed.clone(), updated_old, external.clone()];
        let new = vec![kept, updated_new, created, external_new];
        let changes = diff_worktrees(&old, &new, "ws-a");

        assert!(changes.contains(&DetectedWorktreeChange {
            workspace_id: "ws-a".into(),
            identity: WorktreeIdentity {
                ws_id: "ws".into(),
                slug: "removed".into()
            },
            kind: WorktreeChangeKind::Pruned,
        }));
        assert!(changes.contains(&DetectedWorktreeChange {
            workspace_id: "ws-a".into(),
            identity: WorktreeIdentity {
                ws_id: "ws".into(),
                slug: "created".into()
            },
            kind: WorktreeChangeKind::Created,
        }));
        assert!(changes.contains(&DetectedWorktreeChange {
            workspace_id: "ws-a".into(),
            identity: WorktreeIdentity {
                ws_id: "ws".into(),
                slug: "moved".into()
            },
            kind: WorktreeChangeKind::Updated,
        }));
        assert!(changes.contains(&DetectedWorktreeChange {
            workspace_id: "ws-a".into(),
            identity: WorktreeIdentity {
                ws_id: DETECTED_WORKSPACE_ID.into(),
                slug: "wt-ext".into()
            },
            kind: WorktreeChangeKind::Updated,
        }));
        assert_eq!(changes.len(), 4);
    }

    #[test]
    fn sweep_baseline_is_silent_then_emits_created_and_settles() {
        let (_temp, manager, registry) = register_git_workspace();
        let cache = WorktreeRescanCache::default();
        let now = Instant::now();

        let plain = tempfile::TempDir::new().unwrap();
        registry.register("plain", plain.path()).unwrap();

        let changes = sweep_registry_once(&cache, &registry, now);
        assert!(changes.is_empty(), "baseline sweep must not emit events");
        {
            let entries = cache.entries.lock();
            assert!(entries.contains_key("ws-a"));
            assert!(
                entries
                    .get("plain")
                    .is_some_and(|entry| entry.worktrees.is_empty()),
                "non-git workspaces keep an empty baseline"
            );
        }

        let wt_path = manager.worktree_path_for("ws-a", "ext-task").unwrap();
        manager
            .create_worktree(CreateWorktreeOptions::new("ws-a", "ext-task", &wt_path))
            .unwrap();

        let changes = sweep_registry_once(&cache, &registry, now + Duration::from_secs(30));
        assert_eq!(
            changes,
            vec![DetectedWorktreeChange {
                workspace_id: "ws-a".into(),
                identity: WorktreeIdentity {
                    ws_id: "ws-a".into(),
                    slug: "ext-task".into()
                },
                kind: WorktreeChangeKind::Created,
            }]
        );

        let changes = sweep_registry_once(&cache, &registry, now + Duration::from_secs(60));
        assert!(changes.is_empty(), "steady state must not re-emit");
    }

    #[test]
    fn sweep_reports_the_main_checkout_once_a_plain_folder_becomes_a_repository() {
        let plain = tempfile::TempDir::new().unwrap();
        let registry = WorkspaceRegistry::new();
        registry.register("plain", plain.path()).unwrap();
        let cache = WorktreeRescanCache::default();
        let now = Instant::now();
        assert!(sweep_registry_once(&cache, &registry, now).is_empty());
        assert!(
            sweep_registry_once(&cache, &registry, now + Duration::from_secs(30)).is_empty(),
            "an unchanged plain folder stays silent"
        );

        let root = plain.path();
        git::run_git(root, &["init"]).unwrap();
        git::run_git(root, &["config", "user.name", "Orca Test"]).unwrap();
        git::run_git(root, &["config", "user.email", "test@orca.dev"]).unwrap();
        std::fs::write(root.join("README.md"), "# Later\n").unwrap();
        git::run_git(root, &["add", "README.md"]).unwrap();
        git::run_git(root, &["commit", "-m", "Initial commit"]).unwrap();

        let changes = sweep_registry_once(&cache, &registry, now + Duration::from_secs(60));
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].workspace_id, "plain");
        assert_eq!(changes[0].kind, WorktreeChangeKind::Created);

        std::fs::remove_dir_all(root.join(".git")).unwrap();
        let changes = sweep_registry_once(&cache, &registry, now + Duration::from_secs(90));
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].kind, WorktreeChangeKind::Pruned);
    }

    #[test]
    fn sweep_emits_updated_when_a_worktree_head_moves() {
        let (_temp, manager, registry) = register_git_workspace();
        let wt_path = manager.worktree_path_for("ws-a", "moving").unwrap();
        manager
            .create_worktree(CreateWorktreeOptions::new("ws-a", "moving", &wt_path))
            .unwrap();

        let cache = WorktreeRescanCache::default();
        let now = Instant::now();
        assert!(sweep_registry_once(&cache, &registry, now).is_empty());

        std::fs::write(wt_path.join("file.txt"), "data").unwrap();
        git::run_git(&wt_path, &["add", "."]).unwrap();
        git::run_git(&wt_path, &["commit", "-m", "move head"]).unwrap();

        let changes = sweep_registry_once(&cache, &registry, now + Duration::from_secs(30));
        assert_eq!(
            changes,
            vec![DetectedWorktreeChange {
                workspace_id: "ws-a".into(),
                identity: WorktreeIdentity {
                    ws_id: "ws-a".into(),
                    slug: "moving".into()
                },
                kind: WorktreeChangeKind::Updated,
            }]
        );
    }

    #[test]
    fn sweep_emits_pruned_when_a_worktree_disappears() {
        let (_temp, manager, registry) = register_git_workspace();
        let wt_path = manager.worktree_path_for("ws-a", "doomed").unwrap();
        manager
            .create_worktree(CreateWorktreeOptions::new("ws-a", "doomed", &wt_path))
            .unwrap();

        let cache = WorktreeRescanCache::default();
        let now = Instant::now();
        assert!(sweep_registry_once(&cache, &registry, now).is_empty());

        manager.safe_delete(&wt_path).unwrap();

        let changes = sweep_registry_once(&cache, &registry, now + Duration::from_secs(30));
        assert_eq!(
            changes,
            vec![DetectedWorktreeChange {
                workspace_id: "ws-a".into(),
                identity: WorktreeIdentity {
                    ws_id: "ws-a".into(),
                    slug: "doomed".into()
                },
                kind: WorktreeChangeKind::Pruned,
            }]
        );
    }

    #[test]
    fn equal_fingerprint_suppresses_scans_until_reconcile_interval() {
        let (_temp, manager, registry) = register_git_workspace();
        let wt_path = manager.worktree_path_for("ws-a", "pre-existing").unwrap();
        manager
            .create_worktree(CreateWorktreeOptions::new("ws-a", "pre-existing", &wt_path))
            .unwrap();

        let cache = WorktreeRescanCache::default();
        let now = Instant::now();
        let probe_calls = Arc::new(AtomicUsize::new(0));
        let probe = {
            let calls = Arc::clone(&probe_calls);
            move |_root: &Path| {
                calls.fetch_add(1, Ordering::SeqCst);
                ProbeOutcome::Done(Some("static-claim-unchanged".to_string()))
            }
        };

        assert!(sweep_with_probe(&cache, &registry, now, &probe).is_empty());
        assert_eq!(
            probe_calls.load(Ordering::SeqCst),
            1,
            "baseline always scans"
        );

        // The probe lies (claims unchanged) while the real admin state changes;
        // the gate must trust it and skip the scan.
        manager.safe_delete(&wt_path).unwrap();
        let changes = sweep_with_probe(&cache, &registry, now + Duration::from_secs(30), &probe);
        assert!(
            changes.is_empty(),
            "gate must suppress while the fingerprint claims unchanged"
        );

        // Past the reconcile interval the real scan runs anyway and surfaces
        // the removal the fingerprint failed to report.
        let changes = sweep_with_probe(
            &cache,
            &registry,
            now + RECONCILE_INTERVAL + Duration::from_secs(30),
            &probe,
        );
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].kind, WorktreeChangeKind::Pruned);
    }

    #[test]
    fn gate_extensions_never_postpone_reconciliation() {
        // Continuous 30s sweeps with a fingerprint-blind change: the gate may
        // suppress every intermediate tick, but bounded reconciliation MUST
        // fire a real scan at the 5-minute mark (Orca's
        // WORKTREE_SCAN_ADMIN_RECONCILE_INTERVAL_MS contract).
        let (_temp, manager, registry) = register_git_workspace();
        let wt_path = manager.worktree_path_for("ws-a", "blind-spot").unwrap();
        manager
            .create_worktree(CreateWorktreeOptions::new("ws-a", "blind-spot", &wt_path))
            .unwrap();

        let cache = WorktreeRescanCache::default();
        let now = Instant::now();
        let probe =
            move |_root: &Path| ProbeOutcome::Done(Some("static-claim-unchanged".to_string()));

        assert!(sweep_with_probe(&cache, &registry, now, probe).is_empty());
        manager.safe_delete(&wt_path).unwrap();

        for seconds in (30..RECONCILE_INTERVAL.as_secs()).step_by(30) {
            let changes =
                sweep_with_probe(&cache, &registry, now + Duration::from_secs(seconds), probe);
            assert!(
                changes.is_empty(),
                "suppression must hold before the reconcile bound (t=+{seconds}s)"
            );
        }

        let changes = sweep_with_probe(&cache, &registry, now + RECONCILE_INTERVAL, probe);
        assert_eq!(
            changes.len(),
            1,
            "reconciliation must fire despite gate extensions"
        );
        assert_eq!(changes[0].kind, WorktreeChangeKind::Pruned);

        // The next sweep is a fresh 5-minute window; suppression resumes.
        let changes = sweep_with_probe(
            &cache,
            &registry,
            now + RECONCILE_INTERVAL + Duration::from_secs(30),
            probe,
        );
        assert!(changes.is_empty());
    }

    #[test]
    fn probe_timeout_permanently_falls_back_to_real_scans() {
        let (_temp, manager, registry) = register_git_workspace();
        let cache = WorktreeRescanCache::default();
        let now = Instant::now();
        let probe_calls = Arc::new(AtomicUsize::new(0));
        let probe = {
            let calls = Arc::clone(&probe_calls);
            move |_root: &Path| {
                calls.fetch_add(1, Ordering::SeqCst);
                ProbeOutcome::TimedOut
            }
        };

        assert!(sweep_with_probe(&cache, &registry, now, &probe).is_empty());
        assert_eq!(probe_calls.load(Ordering::SeqCst), 1);

        let wt_path = manager.worktree_path_for("ws-a", "after-wedge").unwrap();
        manager
            .create_worktree(CreateWorktreeOptions::new("ws-a", "after-wedge", &wt_path))
            .unwrap();

        let changes = sweep_with_probe(&cache, &registry, now + Duration::from_secs(30), &probe);
        assert_eq!(
            probe_calls.load(Ordering::SeqCst),
            1,
            "wedged workspaces never probe again"
        );
        assert_eq!(
            changes.len(),
            1,
            "wedged workspaces always reconcile with a real scan"
        );
        assert_eq!(changes[0].kind, WorktreeChangeKind::Created);
        assert!(cache.wedged.lock().contains("ws-a"));

        // A wedged first sweep persists even though that sweep's baseline had
        // not been recorded when the probe timed out.
        let fresh_cache = WorktreeRescanCache::default();
        assert!(sweep_with_probe(&fresh_cache, &registry, now, &probe).is_empty());
        assert!(fresh_cache.wedged.lock().contains("ws-a"));
    }

    #[test]
    fn fingerprint_resolves_relative_gitdir_for_checkout_presence() {
        let (_temp, manager) = setup_test_repo();
        let root = manager.repo_root().to_path_buf();
        // Ask Git for the 2.48+ relative `gitdir` layout. Older Git rejects the
        // key; the fallback below then writes the file the same way.
        let _ = git::run_git(&root, &["config", "worktree.useRelativePaths", "true"]);
        let wt_path = manager.worktree_path_for("ws-a", "relative").unwrap();
        manager
            .create_worktree(CreateWorktreeOptions::new("ws-a", "relative", &wt_path))
            .unwrap();

        let expected = std::fs::canonicalize(wt_path.join(".git")).unwrap();
        let worktrees_dir = root.join(".git").join("worktrees");
        let (entry_name, entry_dir) = std::fs::read_dir(&worktrees_dir)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .find_map(|entry| {
                let dir = entry.path();
                let recorded = std::fs::read_to_string(dir.join("gitdir")).ok()?;
                let recorded = PathBuf::from(recorded.trim());
                // Resolve exactly like the probe: relative targets are
                // relative to the admin entry, not to the process cwd.
                let resolved = if recorded.is_absolute() {
                    recorded
                } else {
                    dir.join(recorded)
                };
                if std::fs::canonicalize(resolved).ok()? != expected {
                    return None;
                }
                Some((entry.file_name().into_string().ok()?, dir))
            })
            .expect("admin entry for the created worktree");

        let entry_dir = std::fs::canonicalize(&entry_dir).unwrap();
        let recorded = std::fs::read_to_string(entry_dir.join("gitdir")).unwrap();
        if Path::new(recorded.trim()).is_absolute() {
            let relative = relative_path(&entry_dir, &expected);
            std::fs::write(
                entry_dir.join("gitdir"),
                relative.to_string_lossy().as_bytes(),
            )
            .unwrap();
        }
        let recorded = std::fs::read_to_string(entry_dir.join("gitdir")).unwrap();
        assert!(
            !Path::new(recorded.trim()).is_absolute(),
            "the fixture must exercise a relative gitdir, got {recorded:?}"
        );

        let with_checkout = read_worktree_admin_fingerprint(&root).expect("fingerprint");
        assert!(
            with_checkout.contains(&format!("checkout-exists:{entry_name}:true")),
            "a relative gitdir must resolve against its admin entry: {with_checkout}"
        );

        std::fs::remove_dir_all(&wt_path).unwrap();
        let without_checkout = read_worktree_admin_fingerprint(&root).expect("fingerprint");
        assert!(
            without_checkout.contains(&format!("checkout-exists:{entry_name}:false")),
            "a removed checkout must be reported absent: {without_checkout}"
        );
        assert_ne!(
            with_checkout, without_checkout,
            "checkout presence must change the fingerprint"
        );
    }

    #[test]
    fn retain_workspaces_prunes_removed_workspaces_from_entries_and_wedged() {
        let (_temp, _manager, registry) = register_git_workspace();
        let plain = tempfile::TempDir::new().unwrap();
        registry.register("plain", plain.path()).unwrap();
        let cache = WorktreeRescanCache::default();
        let now = Instant::now();

        assert!(sweep_registry_once(&cache, &registry, now).is_empty());
        cache.wedged.lock().insert("plain".to_string());
        {
            let entries = cache.entries.lock();
            assert!(entries.contains_key("ws-a"));
            assert!(entries.contains_key("plain"));
        }

        // Exactly what a tick computes before scanning: the live ID set.
        assert!(registry.unregister("plain"));
        let active_ids: HashSet<String> = registry
            .list()
            .into_iter()
            .map(|(workspace_id, _)| workspace_id)
            .collect();
        cache.retain_workspaces(&active_ids);

        {
            let entries = cache.entries.lock();
            assert!(
                !entries.contains_key("plain"),
                "removed workspaces must not keep a baseline in entries"
            );
            assert!(
                entries.contains_key("ws-a"),
                "active workspaces keep their baseline"
            );
        }
        assert!(
            !cache.wedged.lock().contains("plain"),
            "removed workspaces must not keep a wedge marker"
        );

        // The surviving baseline still suppresses a redundant scan.
        assert!(sweep_registry_once(&cache, &registry, now + Duration::from_secs(30)).is_empty());

        // The prune covers both maps in one pass, including an empty registry.
        cache.wedged.lock().insert("ghost".to_string());
        cache.retain_workspaces(&HashSet::new());
        assert!(cache.entries.lock().is_empty());
        assert!(cache.wedged.lock().is_empty());
    }

    #[test]
    #[cfg(unix)]
    fn expired_git_budget_aborts_scan_without_advancing_last_scan_or_spawning_git() {
        let (_temp, manager, registry) = register_git_workspace();
        let cache = WorktreeRescanCache::default();
        let now = Instant::now();

        // A real baseline first, so there is a `last_scan` the sweep could
        // wrongly advance. It also pins the cached git-backing state, so the
        // aborted sweep fails inside `list_worktrees` (where the budget is
        // observable) rather than while detecting the backing.
        assert!(sweep_registry_once(&cache, &registry, now).is_empty());
        assert!(manager.is_git_backed());
        let (primed_last_scan, primed_fingerprint) = {
            let entries = cache.entries.lock();
            let entry = entries.get("ws-a").expect("baseline entry");
            (entry.last_scan, entry.fingerprint.clone())
        };

        let (started, _observed) = tokio::sync::oneshot::channel::<u32>();
        git::CHILD_STARTED.with(|slot| *slot.borrow_mut() = Some(started));
        let (_grant, revoked) = tokio::sync::watch::channel(false);
        let budget = GitBudget {
            // Already expired by the time the sweep admits a git child.
            deadline: Instant::now(),
            revoked,
            cancelled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            cancellation: None,
        };
        // A changed fingerprint opens the gate so the sweep really attempts a
        // real scan instead of skipping on an unchanged probe result.
        let changed = |_root: &Path| ProbeOutcome::Done(Some("changed".to_string()));
        let changes = sweep_workspace_with_budget(
            &cache,
            "ws-a",
            &manager,
            now + Duration::from_secs(30),
            Duration::ZERO,
            &changed,
            budget,
        );
        assert!(changes.is_empty(), "an aborted scan detects nothing");

        // `bounded_output` takes the sender only after a child is spawned, so
        // a still-present sender proves no `git` process was started.
        let child_started = git::CHILD_STARTED.with(|slot| slot.borrow_mut().take().is_none());
        assert!(
            !child_started,
            "an expired GitBudget must reject the scan before spawning git"
        );

        {
            let entries = cache.entries.lock();
            let entry = entries.get("ws-a").expect("baseline entry survives");
            assert_eq!(
                entry.last_scan, primed_last_scan,
                "a budget-aborted scan must not advance last_scan"
            );
            assert_eq!(
                entry.fingerprint, primed_fingerprint,
                "a budget-aborted scan must not record a fingerprint"
            );
        }

        // The budget must not leak into the caller's thread after the sweep:
        // a leaked expired budget would make this call fail with TIMEOUT.
        assert!(git::run_git(manager.repo_root(), &["rev-parse", "HEAD"]).is_ok());
    }

    #[test]
    fn worktree_change_kind_wire_names_cover_updated() {
        assert_eq!(
            serde_json::to_value(WorktreeChangeKind::Updated).unwrap(),
            serde_json::json!("updated")
        );
        assert_eq!(
            serde_json::to_value(WorktreeChangeKind::DirtyChanged).unwrap(),
            serde_json::json!("dirtyChanged")
        );
    }

    #[test]
    fn sweep_prunes_unregistered_workspaces_from_cache_and_wedged() {
        let (_temp_a, manager_a) = setup_test_repo();
        let (_temp_b, manager_b) = setup_test_repo();
        let registry = WorkspaceRegistry::new();
        registry.register("ws-a", manager_a.repo_root()).unwrap();
        registry.register("ws-b", manager_b.repo_root()).unwrap();

        let cache = WorktreeRescanCache::default();
        let now = Instant::now();
        let _ = sweep_with_probe(&cache, &registry, now, |_root| ProbeOutcome::TimedOut);
        assert!(cache.entries.lock().contains_key("ws-a"));
        assert!(cache.entries.lock().contains_key("ws-b"));
        assert!(cache.wedged.lock().contains("ws-a"));
        assert!(cache.wedged.lock().contains("ws-b"));

        assert!(registry.unregister("ws-b"));
        let _ = sweep_with_probe(&cache, &registry, now + Duration::from_secs(30), |_root| {
            ProbeOutcome::Done(Some("fp".into()))
        });
        assert!(cache.entries.lock().contains_key("ws-a"));
        assert!(!cache.entries.lock().contains_key("ws-b"));
        assert!(cache.wedged.lock().contains("ws-a"));
        assert!(!cache.wedged.lock().contains("ws-b"));
    }

    #[test]
    fn sweep_staggers_reconcile_across_multiple_workspaces() {
        let (_temp_a, manager_a) = setup_test_repo();
        let (_temp_b, manager_b) = setup_test_repo();
        let (_temp_c, manager_c) = setup_test_repo();
        let registry = WorkspaceRegistry::new();
        registry.register("ws-a", manager_a.repo_root()).unwrap();
        registry.register("ws-b", manager_b.repo_root()).unwrap();
        registry.register("ws-c", manager_c.repo_root()).unwrap();

        let cache = WorktreeRescanCache::default();
        // Anchor well past RECONCILE_INTERVAL so checked_sub cannot underflow on freshly booted hosts.
        let now = Instant::now() + RECONCILE_INTERVAL;
        let probe = |_root: &Path| ProbeOutcome::Done(Some("static".into()));
        assert!(sweep_with_probe(&cache, &registry, now, probe).is_empty());

        let entries = cache.entries.lock();
        let last_a = entries["ws-a"].last_scan;
        let last_b = entries["ws-b"].last_scan;
        let last_c = entries["ws-c"].last_scan;
        assert_eq!(last_a, now);
        assert_eq!(
            last_a.saturating_duration_since(last_b),
            RECONCILE_STAGGER_STEP
        );
        assert_eq!(
            last_a.saturating_duration_since(last_c),
            RECONCILE_STAGGER_STEP * 2
        );
    }

    #[test]
    fn admin_watch_paths_cover_the_admin_store_and_nothing_for_plain_folders() {
        let (_temp, manager) = setup_test_repo();
        let common = std::fs::canonicalize(manager.repo_root().join(".git")).unwrap();
        let paths = admin_watch_paths(manager.repo_root());
        assert!(paths.contains(&(common.clone(), notify::RecursiveMode::NonRecursive)));
        assert!(paths.contains(&(common.join("refs/heads"), notify::RecursiveMode::Recursive)));
        assert!(
            !paths.iter().any(|(path, _)| path.ends_with("objects")),
            "object writes never change the worktree list: {paths:?}"
        );

        let wt_path = manager.worktree_path_for("ws-a", "watched").unwrap();
        manager
            .create_worktree(CreateWorktreeOptions::new("ws-a", "watched", &wt_path))
            .unwrap();
        // A linked checkout watches the same common store as the main one.
        let from_linked = admin_watch_paths(&wt_path);
        assert!(
            from_linked.contains(&(common.join("worktrees"), notify::RecursiveMode::Recursive)),
            "linked checkout {} must watch {}: {from_linked:?}",
            wt_path.display(),
            common.join("worktrees").display()
        );
        assert_eq!(from_linked, admin_watch_paths(manager.repo_root()));

        let plain = tempfile::TempDir::new().unwrap();
        assert!(admin_watch_paths(plain.path()).is_empty());
    }

    #[test]
    fn admin_events_are_classified_by_what_they_can_change() {
        use notify::event::{AccessKind, CreateKind, ModifyKind, RemoveKind};
        let event = |kind: notify::EventKind, paths: &[&str]| {
            paths.iter().fold(notify::Event::new(kind), |event, path| {
                event.add_path(PathBuf::from(path))
            })
        };
        let write = || notify::EventKind::Modify(ModifyKind::Any);
        let classify = |paths: &[&str]| classify_admin_event(&event(write(), paths));
        use AdminChange::{Nothing, Refs, WorktreeSet};

        // Index refreshes, fetch/merge bookkeeping and reflogs.
        assert_eq!(classify(&["/r/.git/index"]), Nothing);
        assert_eq!(classify(&["/r/.git/worktrees/a/index.lock"]), Nothing);
        assert_eq!(classify(&["/r/.git/FETCH_HEAD"]), Nothing);
        assert_eq!(classify(&["/r/.git/logs/HEAD"]), Nothing);
        assert_eq!(classify(&["/r/.git/logs/refs/heads/main"]), Nothing);
        assert_eq!(classify(&["/r/.git/worktrees/a/logs/HEAD"]), Nothing);
        assert_eq!(
            classify_admin_event(&event(
                notify::EventKind::Access(AccessKind::Any),
                &["/r/.git/HEAD"]
            )),
            Nothing
        );
        // What a commit or checkout writes.
        assert_eq!(classify(&["/r/.git/HEAD"]), Refs);
        assert_eq!(classify(&["/r/.git/refs/heads/main.lock"]), Refs);
        assert_eq!(classify(&["/r/.git/worktrees/a/HEAD"]), Refs);
        assert_eq!(classify(&["/r/.git/packed-refs"]), Refs);
        // A branch may be called `index`; a repository may live under a `logs` folder.
        assert_eq!(classify(&["/r/.git/refs/heads/index"]), Refs);
        assert_eq!(classify(&["/home/logs/r/.git/HEAD"]), Refs);
        // The set of checkouts.
        assert_eq!(
            classify_admin_event(&event(
                notify::EventKind::Create(CreateKind::Folder),
                &["/r/.git/worktrees"]
            )),
            WorktreeSet
        );
        assert_eq!(
            classify_admin_event(&event(
                notify::EventKind::Remove(RemoveKind::Folder),
                &["/r/.git/worktrees/a"]
            )),
            WorktreeSet
        );
        assert_eq!(classify(&["/r/.git/worktrees/a/gitdir"]), WorktreeSet);
        assert_eq!(classify(&["/r/.git/worktrees/a/locked"]), WorktreeSet);
        // A checkout named `logs` or `index` is still one.
        assert_eq!(classify(&["/r/.git/worktrees/logs"]), WorktreeSet);
        assert_eq!(classify(&["/r/.git/worktrees/index"]), WorktreeSet);
        // The strongest path of an event wins; an event without paths may hide anything.
        assert_eq!(classify(&["/r/.git/index", "/r/.git/refs/heads/x"]), Refs);
        assert_eq!(
            classify(&["/r/.git/HEAD", "/r/.git/worktrees/b"]),
            WorktreeSet
        );
        assert_eq!(classify(&[]), WorktreeSet);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn repeated_commits_wait_out_the_ref_change_spacing_and_share_one_sweep() {
        let (_temp, manager, registry) = register_git_workspace();
        let root = manager.repo_root().to_path_buf();
        let spacing = Duration::from_millis(1500);
        let (scanned_tx, mut scanned) = tokio::sync::mpsc::unbounded_channel();
        let rescan = tokio::spawn(run_rescan_loop(registry.clone(), spacing, move |changes| {
            // Stamped inside the loop, before it records when the sweep ended.
            let _ = scanned_tx.send((Instant::now(), changes));
        }));
        let (baseline_at, baseline) = tokio::time::timeout(Duration::from_secs(30), scanned.recv())
            .await
            .expect("baseline sweep")
            .expect("rescan loop running");
        assert!(baseline.is_empty(), "baseline must be silent: {baseline:?}");

        // An agent committing in a loop: every commit moves the branch tip.
        for n in 0..5 {
            std::fs::write(root.join("README.md"), format!("edit {n}\n")).unwrap();
            git::run_git(&root, &["commit", "-qam", &format!("edit {n}")]).unwrap();
        }

        // Sweeps woken by something else (the registration's stored permit)
        // may follow the baseline; the first one that reports the commits must
        // start a full spacing after the sweep before it.
        let mut previous_at = baseline_at;
        let (swept_at, changes) = loop {
            let (at, changes) =
                tokio::time::timeout(spacing + Duration::from_secs(10), scanned.recv())
                    .await
                    .expect("moved refs still reach a sweep")
                    .expect("rescan loop running");
            if !changes.is_empty() {
                break (at, changes);
            }
            previous_at = at;
        };
        assert!(
            swept_at.duration_since(previous_at) >= spacing,
            "a ref-only change swept {:?} after the previous sweep, inside the {spacing:?} spacing",
            swept_at.duration_since(previous_at)
        );
        // The first sweep after the commits is the one that reports them.
        assert!(
            !changes.is_empty(),
            "the commits are reported by the first sweep after them"
        );
        assert!(
            changes.iter().all(|change| change.workspace_id == "ws-a"
                && change.kind == WorktreeChangeKind::Updated),
            "{changes:?}"
        );

        rescan.abort();
    }

    /// Waits until a sweep reports `kind` for `slug`, at most until `deadline`.
    /// Other reports (empty steady-state sweeps, follow-up updates of an
    /// earlier checkout) are skipped.
    async fn expect_change(
        scanned: &mut tokio::sync::mpsc::UnboundedReceiver<Vec<DetectedWorktreeChange>>,
        slug: &str,
        kind: WorktreeChangeKind,
        deadline: tokio::time::Instant,
    ) -> DetectedWorktreeChange {
        loop {
            let changes = tokio::time::timeout_at(deadline, scanned.recv())
                .await
                .unwrap_or_else(|_| panic!("no {kind:?} for {slug} before the deadline"))
                .expect("the rescan loop is running");
            if let Some(change) = changes
                .into_iter()
                .find(|change| change.identity.slug == slug && change.kind == kind)
            {
                return change;
            }
        }
    }

    fn within_two_seconds() -> tokio::time::Instant {
        tokio::time::Instant::now() + Duration::from_secs(2)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn external_worktree_add_is_reported_within_two_seconds() {
        let (_temp, manager, registry) = register_git_workspace();
        let root = manager.repo_root().to_path_buf();
        let (scanned_tx, mut scanned) = tokio::sync::mpsc::unbounded_channel();
        let rescan = tokio::spawn(run_rescan_loop(
            registry.clone(),
            WORKTREE_REF_SWEEP_SPACING,
            move |changes| {
                let _ = scanned_tx.send(changes);
            },
        ));

        // The baseline sweep runs with the watches already armed.
        let baseline = tokio::time::timeout(Duration::from_secs(30), scanned.recv())
            .await
            .expect("baseline sweep")
            .expect("rescan loop running");
        assert!(baseline.is_empty(), "baseline must be silent: {baseline:?}");

        let add = |slug: &str| {
            // Plain `git worktree add`, as an agent in a terminal would run it.
            git::run_git(&root, &["worktree", "add", "-b", slug, slug]).unwrap();
        };

        add("external-add");
        let change = expect_change(
            &mut scanned,
            "external-add",
            WorktreeChangeKind::Created,
            within_two_seconds(),
        )
        .await;
        assert_eq!(
            change,
            DetectedWorktreeChange {
                workspace_id: "ws-a".into(),
                identity: WorktreeIdentity {
                    ws_id: DETECTED_WORKSPACE_ID.into(),
                    slug: "external-add".into()
                },
                kind: WorktreeChangeKind::Created,
            }
        );

        // `.git/worktrees` did not exist when the watches were first armed;
        // later adds land in the re-armed set.
        add("external-second");
        expect_change(
            &mut scanned,
            "external-second",
            WorktreeChangeKind::Created,
            within_two_seconds(),
        )
        .await;

        // Removing the last checkout makes git delete `.git/worktrees`; the
        // directory that comes back is a new one and needs a new watch.
        for slug in ["external-add", "external-second"] {
            git::run_git(&root, &["worktree", "remove", "--force", slug]).unwrap();
        }
        assert!(
            !root.join(".git/worktrees").exists(),
            "git drops the empty admin dir"
        );
        expect_change(
            &mut scanned,
            "external-second",
            WorktreeChangeKind::Pruned,
            within_two_seconds(),
        )
        .await;
        add("external-third");
        expect_change(
            &mut scanned,
            "external-third",
            WorktreeChangeKind::Created,
            within_two_seconds(),
        )
        .await;
        add("external-fourth");
        expect_change(
            &mut scanned,
            "external-fourth",
            WorktreeChangeKind::Created,
            within_two_seconds(),
        )
        .await;

        rescan.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_workspace_registered_later_is_watched_without_waiting_for_the_safety_sweep() {
        let registry = WorkspaceRegistry::new();
        let (scanned_tx, mut scanned) = tokio::sync::mpsc::unbounded_channel();
        let rescan = tokio::spawn(run_rescan_loop(
            registry.clone(),
            WORKTREE_REF_SWEEP_SPACING,
            move |changes| {
                let _ = scanned_tx.send(changes);
            },
        ));

        let (_temp, manager) = setup_test_repo();
        let root = manager.repo_root().to_path_buf();
        registry.register("ws-late", &root).unwrap();
        let baseline = tokio::time::timeout(Duration::from_secs(30), scanned.recv())
            .await
            .expect("registration wakes a baseline sweep")
            .expect("rescan loop running");
        assert!(baseline.is_empty(), "baseline must be silent: {baseline:?}");

        git::run_git(&root, &["worktree", "add", "-b", "late-add", "late-add"]).unwrap();
        let change = expect_change(
            &mut scanned,
            "late-add",
            WorktreeChangeKind::Created,
            within_two_seconds(),
        )
        .await;
        assert_eq!(change.workspace_id, "ws-late");

        rescan.abort();
    }

    #[test]
    fn probe_fingerprint_reuses_persistent_worker_across_calls() {
        let (_temp, manager) = setup_test_repo();
        let first = match probe_fingerprint(manager.repo_root()) {
            ProbeOutcome::Done(fp) => fp.expect("git repo fingerprint"),
            ProbeOutcome::TimedOut => panic!("probe timed out on local tempdir"),
        };
        let second = match probe_fingerprint(manager.repo_root()) {
            ProbeOutcome::Done(fp) => fp.expect("git repo fingerprint"),
            ProbeOutcome::TimedOut => panic!("probe timed out on local tempdir"),
        };
        assert_eq!(first, second);
    }

    #[test]
    fn admin_watch_match_dirty_roots_targets_single_repo_and_falls_back_on_unknown() {
        let (_t1, m1) = setup_test_repo();
        let (_t2, m2) = setup_test_repo();
        let root1 = m1.repo_root().to_path_buf();
        let root2 = m2.repo_root().to_path_buf();
        let (wake, _rx) = tokio::sync::mpsc::channel(1);
        let mut watch = AdminWatch::new(wake).expect("watcher");
        watch.sync(&[root1.clone(), root2.clone()]);

        let common1 = watch.watched_by_root.get(&root1).unwrap().0.clone();
        let matched = watch
            .match_dirty_roots(&[common1.join("refs/heads/main")])
            .expect("known common dir matches");
        assert_eq!(matched.len(), 1);
        assert!(matched.contains(&root1));
        assert!(!matched.contains(&root2));

        // Empty or unknown paths must return None so caller falls back to a full sweep.
        assert!(watch.match_dirty_roots(&[]).is_none());
        assert!(watch
            .match_dirty_roots(&[PathBuf::from("/nonexistent/outside/path/.git/HEAD")])
            .is_none());

        // Creating a worktree in repo 1 and calling sync_subset arms repo 1's `worktrees/`
        // without touching repo 2's watches.
        git::run_git(&root1, &["worktree", "add", "-b", "sub-wt", "sub-wt"]).unwrap();
        watch.sync_subset(&[root1.clone()]);
        assert!(
            watch.watched.contains_key(&common1.join("worktrees")),
            "sync_subset must arm newly created worktrees/ dir"
        );
        let common2 = watch.watched_by_root.get(&root2).unwrap().0.clone();
        assert!(
            watch.watched.contains_key(&common2),
            "sync_subset must preserve untouched repos' watches"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn single_repo_commit_wake_targets_only_dirty_workspace() {
        let (_t1, m1) = setup_test_repo();
        let (_t2, m2) = setup_test_repo();
        let (_t3, m3) = setup_test_repo();
        let registry = WorkspaceRegistry::new();
        registry.register("ws-1", m1.repo_root()).unwrap();
        registry.register("ws-2", m2.repo_root()).unwrap();
        registry.register("ws-3", m3.repo_root()).unwrap();

        let (scanned_tx, mut scanned) = tokio::sync::mpsc::unbounded_channel();
        let rescan = tokio::spawn(run_rescan_loop(
            registry.clone(),
            Duration::from_millis(200),
            move |changes| {
                let _ = scanned_tx.send(changes);
            },
        ));

        // Wait for all 3 baseline sweeps.
        for _ in 0..3 {
            let baseline = tokio::time::timeout(Duration::from_secs(30), scanned.recv())
                .await
                .expect("baseline sweep")
                .expect("loop running");
            assert!(baseline.is_empty());
        }

        // Mutate only ws-2.
        std::fs::write(m2.repo_root().join("README.md"), "targeted\n").unwrap();
        git::run_git(m2.repo_root(), &["commit", "-qam", "targeted"]).unwrap();

        let changes = loop {
            let batch = tokio::time::timeout(Duration::from_secs(10), scanned.recv())
                .await
                .expect("ws-2 commit reported")
                .expect("loop running");
            if !batch.is_empty() {
                break batch;
            }
        };
        assert!(changes.iter().all(|c| c.workspace_id == "ws-2"));

        rescan.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "10WH benchmark"]
    async fn bench_10wh_rescan_dirty_wake_and_parallel_sweep() {
        let repo_count = 24usize;
        let mut repos = Vec::with_capacity(repo_count);
        for i in 0..repo_count {
            let (temp, manager) = setup_test_repo();
            repos.push((format!("ws-{i:02}"), temp, manager));
        }
        let roots: Vec<PathBuf> = repos
            .iter()
            .map(|(_, _, m)| m.repo_root().to_path_buf())
            .collect();

        // Measure serial baseline sweep vs bounded parallel sweep.
        let serial_cache = Arc::new(WorktreeRescanCache::default());
        let now = Instant::now();
        let t_serial = Instant::now();
        for (idx, (id, _, manager)) in repos.iter().enumerate() {
            let (_, scan) = sweep_one_workspace_bounded(
                Arc::clone(&serial_cache),
                id.clone(),
                manager.clone(),
                now,
                reconcile_stagger_offset(idx),
            )
            .await;
            assert!(scan.is_ok());
        }
        let serial_ms = t_serial.elapsed().as_secs_f64() * 1000.0;

        let parallel_cache = Arc::new(WorktreeRescanCache::default());
        let t_parallel = Instant::now();
        let sem = Arc::new(tokio::sync::Semaphore::new(RESCAN_SWEEP_CONCURRENCY));
        let mut join_set = tokio::task::JoinSet::new();
        for (idx, (id, _, manager)) in repos.iter().enumerate() {
            let sem = Arc::clone(&sem);
            let cache = Arc::clone(&parallel_cache);
            let id = id.clone();
            let manager = manager.clone();
            join_set.spawn(async move {
                let _permit = sem.acquire_owned().await.unwrap();
                sweep_one_workspace_bounded(cache, id, manager, now, reconcile_stagger_offset(idx))
                    .await
            });
        }
        while let Some(joined) = join_set.join_next().await {
            assert!(joined.unwrap().1.is_ok());
        }
        let parallel_ms = t_parallel.elapsed().as_secs_f64() * 1000.0;

        // Measure full AdminWatch::sync vs targeted dirty-root match.
        let (wake, _rx) = tokio::sync::mpsc::channel(1);
        let mut watch = AdminWatch::new(wake).expect("watcher");
        let t_sync = Instant::now();
        watch.sync(&roots);
        let full_sync_ms = t_sync.elapsed().as_secs_f64() * 1000.0;

        let common0 = watch.watched_by_root.get(&roots[0]).unwrap().0.clone();
        let t_match = Instant::now();
        let matched = watch
            .match_dirty_roots(&[common0.join("refs/heads/main")])
            .unwrap();
        let targeted_match_ms = t_match.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(matched.len(), 1);

        println!(
            "10WH_BENCH worktree_rescan repos={repo_count} serial_sweep_ms={serial_ms:.2} parallel_sweep_ms={parallel_ms:.2} speedup_sweep={:.2}x full_sync_ms={full_sync_ms:.2} targeted_match_ms={targeted_match_ms:.4}",
            serial_ms / parallel_ms.max(1e-6),
        );
    }
}
