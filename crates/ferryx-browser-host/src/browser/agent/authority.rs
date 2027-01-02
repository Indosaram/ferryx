//! Controller registry, origin grants, one-shot capabilities and tab leases (plan C1-C3).
//!
//! The state is pure: callers pass the current [`Instant`], so expiry is tested with an
//! injected clock. Secrets are never stored, only their SHA-256 digest, compared in constant
//! time. Persistence (`PersistedRegistry`) holds paired identities and grants the user chose
//! to keep; sessions, leases, pending approvals and one-shot grants live only in memory, so a
//! GUI restart drops them.

use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::catalog::{GrantScope, ToolId};
use super::grants::{broad_grants_cover, GrantBreadth, GrantTarget};
use super::policy::{Authorization, Obligation};
use super::protocol::{
    ApprovalId, ApprovalKind, ApprovalResolution, AuthorityError, ControllerDirectory,
    ControllerId, ControllerStanding, Principal, SessionEpoch,
    MAX_PENDING_APPROVALS_PER_CONTROLLER, MAX_PENDING_PAIRINGS, PAIRING_APPROVAL_TTL,
    RESOLVED_APPROVAL_RETENTION,
};
pub use ferryx_browser::browser::agent::origin::Origin;

/// A local tab lease lasts this long without a renewing action.
pub const TAB_LEASE_TTL: Duration = Duration::from_secs(15);

/// `<data>/agent-screenshots` for this environment (`FERRYX_DATA_DIR` keeps QA isolated).
pub fn agent_screenshot_root() -> Option<PathBuf> {
    ferryx_foundation::worktree_naming::data_dir_with_env(|key| std::env::var_os(key))
        .map(|dir| dir.join("agent-screenshots"))
}

/// `<data>/agent-pdfs` for this environment (`FERRYX_DATA_DIR` keeps QA isolated).
pub fn agent_pdf_root() -> Option<PathBuf> {
    ferryx_foundation::worktree_naming::data_dir_with_env(|key| std::env::var_os(key))
        .map(|dir| dir.join("agent-pdfs"))
}

/// The directory one controller's path-free PDFs are written to; `local` for a token-only
/// caller (pairing switched off), which has no controller id.
pub fn agent_pdf_dir(root: &Path, controller: Option<&ControllerId>) -> PathBuf {
    root.join(controller.map_or_else(|| "local".to_string(), ToString::to_string))
}

/// Creates (owner-only) the calling controller's PDF directory and names a fresh `.pdf` file
/// in it.
pub fn new_agent_pdf_path(controller: Option<&str>) -> Result<String, String> {
    let root = agent_pdf_root().ok_or("no Ferryx data directory for agent PDFs")?;
    let controller = controller
        .map(ControllerId::parse)
        .transpose()
        .map_err(|error| error.to_string())?;
    let dir = agent_pdf_dir(&root, controller.as_ref());
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder
        .create(&dir)
        .map_err(|error| format!("cannot create {}: {error}", dir.display()))?;
    Ok(dir
        .join(format!("{}.pdf", uuid::Uuid::new_v4()))
        .to_string_lossy()
        .into_owned())
}

/// Whether `path` names a `.pdf` directly inside the controller's agent-pdfs directory.
fn is_agent_pdf_path(root: &Path, controller: &ControllerId, path: &str) -> bool {
    let path = Path::new(path);
    let mut rest = match path.strip_prefix(agent_pdf_dir(root, Some(controller))) {
        Ok(rest) => rest.components(),
        Err(_) => return false,
    };
    path.is_absolute()
        && matches!(
            (rest.next(), rest.next()),
            (Some(Component::Normal(_)), None)
        )
        && path.extension().is_some_and(|extension| extension == "pdf")
}

/// The directory one controller's path-free screenshots are written to; `local` for a
/// token-only caller (pairing switched off), which has no controller id.
pub fn agent_screenshot_dir(root: &Path, controller: Option<&ControllerId>) -> PathBuf {
    root.join(controller.map_or_else(|| "local".to_string(), ToString::to_string))
}

/// Creates (owner-only) the calling controller's screenshot directory and names a fresh file
/// in it. Runs in the CLI or adapter process, before the request is sent.
pub fn new_agent_screenshot_path(controller: Option<&str>) -> Result<String, String> {
    let root = agent_screenshot_root().ok_or("no Ferryx data directory for agent screenshots")?;
    let controller = controller
        .map(ControllerId::parse)
        .transpose()
        .map_err(|error| error.to_string())?;
    let dir = agent_screenshot_dir(&root, controller.as_ref());
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder
        .create(&dir)
        .map_err(|error| format!("cannot create {}: {error}", dir.display()))?;
    Ok(dir
        .join(format!("{}.png", uuid::Uuid::new_v4()))
        .to_string_lossy()
        .into_owned())
}

/// Whether `path` names a `.png` directly inside the controller's screenshot directory.
/// Lexical on purpose (it runs under the authority lock, so no file system access): an
/// absolute path whose part below the controller's directory is one plain file name cannot
/// leave that directory.
fn is_agent_screenshot_path(root: &Path, controller: &ControllerId, path: &str) -> bool {
    let path = Path::new(path);
    // Only what follows the agent directory is checked: the data directory itself may be
    // spelled with `..` (a TMPDIR or FERRYX_DATA_DIR like `/build/../tmp`), which is no escape.
    let mut rest = match path.strip_prefix(agent_screenshot_dir(root, Some(controller))) {
        Ok(rest) => rest.components(),
        Err(_) => return false,
    };
    path.is_absolute()
        && matches!(
            (rest.next(), rest.next()),
            (Some(Component::Normal(_)), None)
        )
        && path.extension().is_some_and(|extension| extension == "png")
}

/// `about:blank` carries no page data: bookkeeping on it needs no origin grant.
fn is_blank(url: &str) -> bool {
    url.trim().eq_ignore_ascii_case("about:blank")
}

fn digest(secret: &str) -> [u8; 32] {
    Sha256::digest(secret.as_bytes()).into()
}

fn digests_match(left: &[u8; 32], right: &[u8; 32]) -> bool {
    left.iter()
        .zip(right.iter())
        .fold(0u8, |acc, (a, b)| acc | (a ^ b))
        == 0
}

/// Minimum accepted secret length (hex of 32 random bytes is 64).
pub const MIN_SECRET_LEN: usize = 32;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ControllerRecord {
    label: String,
    digest: [u8; 32],
    epoch: u64,
    revoked: bool,
}

/// What a controller may do on one origin, domain or on every site.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OriginGrantEntry {
    /// The canonical grant target: an exact origin, `https://*.<domain>:<port>` or `*`.
    pub origin: GrantTarget,
    /// How wide `origin` is, so the app can call out domain and all-sites grants.
    pub breadth: GrantBreadth,
    /// Every scope the controller holds on the origin (this session's and the kept ones).
    pub scopes: Vec<GrantScope>,
    /// Whether any scope on the origin survives a restart.
    pub persistent: bool,
    /// The scopes that survive a restart.
    #[serde(default)]
    pub persistent_scopes: Vec<GrantScope>,
}

/// Scopes held on one origin: approved once (this GUI session only) and approved to persist.
#[derive(Debug, Clone, Default)]
struct OriginScopes {
    session: HashSet<GrantScope>,
    persistent: HashSet<GrantScope>,
}

#[derive(Debug, Clone)]
struct Pending {
    kind: ApprovalKind,
    /// Digest the pairing will store when approved.
    digest: Option<[u8; 32]>,
    expires: Instant,
    resolution: Option<ApprovalResolution>,
    /// When the request was resolved, expired or denied by a revocation; it is dropped
    /// [`RESOLVED_APPROVAL_RETENTION`] later.
    settled_at: Option<Instant>,
    /// True when opened for a remote paired-machine controller over `/api/v1/browser/agent`
    /// (one-shot approval on the target desktop app; never mutates local controller grants).
    remote_forwarded: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Lease {
    controller: ControllerId,
    epoch: u64,
    expires: Instant,
}

/// Secret-free view of a pending approval for the app chrome.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingApproval {
    pub id: ApprovalId,
    #[serde(flatten)]
    pub kind: ApprovalKind,
    pub expires_in_ms: u64,
}

/// Secret-free view of a controller for the app chrome and `browser controllers list`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ControllerSummary {
    pub id: ControllerId,
    pub label: String,
    pub revoked: bool,
    pub grants: Vec<OriginGrantEntry>,
    /// A process of this controller (`ferryx browser mcp|pipe|repl`) holds its presence with the
    /// app now. Filled in by the service, which owns the presence connections.
    pub live: bool,
}

/// A tab a controller is acting on: its live lease, for the app chrome. Leases live in memory
/// only and lapse [`TAB_LEASE_TTL`] after the controller's last act, so a controller that went
/// away stops showing as acting.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TabLeaseSummary {
    pub browser_id: String,
    pub controller_id: ControllerId,
    pub expires_in_ms: u64,
}

/// A kept grant as written to disk. The target stays a string here so one entry that no
/// longer parses (say, a domain that has since become a public suffix) is dropped on load
/// instead of making the whole registry unreadable.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PersistedGrant {
    origin: String,
    scopes: Vec<GrantScope>,
    #[serde(default)]
    persistent: bool,
    #[serde(default)]
    persistent_scopes: Vec<GrantScope>,
}

/// What persists across GUI restarts.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PersistedRegistry {
    controllers: Vec<(String, ControllerRecord)>,
    grants: Vec<(String, PersistedGrant)>,
}

/// Facts about the target tab the obligations are checked against.
#[derive(Debug, Clone, Copy)]
pub struct TabFacts<'a> {
    pub browser_id: &'a str,
    pub url: &'a str,
    pub is_private: bool,
}

#[derive(Debug, Default)]
pub struct AuthorityState {
    controllers: HashMap<ControllerId, ControllerRecord>,
    grants: HashMap<ControllerId, HashMap<GrantTarget, OriginScopes>>,
    /// One-shot capabilities: the tool and, for file tools, the exact path it may use.
    one_shot: HashMap<ControllerId, HashSet<(ToolId, Option<String>)>>,
    /// Native capabilities approved for one controller session: `(tool, session epoch)`. A new
    /// pairing bumps the epoch, so a grant from an earlier session no longer matches.
    session_native: HashMap<ControllerId, HashSet<(ToolId, u64)>>,
    /// Where path-free agent screenshots go (`<data>/agent-screenshots`); `None` uses the
    /// data directory of this environment.
    screenshot_root: Option<PathBuf>,
    /// Where path-free agent PDFs go (`<data>/agent-pdfs`); `None` uses the data directory of
    /// this environment.
    pdf_root: Option<PathBuf>,
    pending: HashMap<ApprovalId, Pending>,
    leases: HashMap<String, Lease>,
    /// Tabs the desktop user took back; an agent cannot lease them until the user resumes.
    reclaimed: HashSet<String>,
    next_lease_epoch: u64,
}

/// A one-shot capability an admitted request used up: [`AuthorityState::enforce`] hands it to the
/// dispatcher, which gives it back through [`AuthorityState::refund_capability`] when the tab
/// refused the call before it did anything.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpentCapability {
    controller: ControllerId,
    tool: ToolId,
    path: Option<String>,
}

impl ControllerDirectory for AuthorityState {
    fn standing(&self, id: &ControllerId) -> ControllerStanding {
        match self.controllers.get(id) {
            None => ControllerStanding::Unpaired,
            Some(record) if record.revoked => ControllerStanding::Revoked,
            Some(record) => ControllerStanding::Active {
                session_epoch: SessionEpoch(record.epoch),
            },
        }
    }
}

impl AuthorityState {
    pub fn from_persisted(persisted: PersistedRegistry) -> Self {
        let mut state = Self::default();
        for (id, record) in persisted.controllers {
            if let Ok(id) = ControllerId::parse(&id) {
                state.controllers.insert(id, record);
            }
        }
        for (id, entry) in persisted.grants {
            let Ok(id) = ControllerId::parse(&id) else {
                continue;
            };
            let target = match GrantTarget::parse(&entry.origin) {
                Ok(target) => target,
                Err(error) => {
                    tracing::warn!(origin = %entry.origin, %error, "dropping a kept browser agent grant that no longer parses");
                    continue;
                }
            };
            state
                .grants
                .entry(id)
                .or_default()
                .entry(target)
                .or_default()
                .persistent
                .extend(entry.scopes);
        }
        state
    }

    pub fn to_persisted(&self) -> PersistedRegistry {
        let mut controllers: Vec<_> = self
            .controllers
            .iter()
            .map(|(id, record)| (id.to_string(), record.clone()))
            .collect();
        controllers.sort_by(|a, b| a.0.cmp(&b.0));
        let mut grants: Vec<_> = self
            .grants
            .iter()
            .flat_map(|(id, origins)| {
                // Only the scopes approved to persist are written; approve-once scopes end
                // with this GUI session even when the same origin also holds kept ones.
                origins
                    .iter()
                    .filter(|(_, scopes)| !scopes.persistent.is_empty())
                    .map(move |(origin, scopes)| {
                        let kept = sorted(&scopes.persistent);
                        (
                            id.to_string(),
                            PersistedGrant {
                                origin: origin.canonical(),
                                scopes: kept.clone(),
                                persistent: true,
                                persistent_scopes: kept,
                            },
                        )
                    })
            })
            .collect();
        grants.sort_by(|a, b| (&a.0, &a.1.origin).cmp(&(&b.0, &b.1.origin)));
        PersistedRegistry {
            controllers,
            grants,
        }
    }

    fn expire(&mut self, now: Instant) {
        for pending in self.pending.values_mut() {
            if pending.resolution.is_none() && now >= pending.expires {
                pending.resolution = Some(ApprovalResolution::Expired);
                pending.settled_at = Some(pending.expires);
            }
        }
        self.pending.retain(|_, pending| {
            pending
                .settled_at
                .is_none_or(|at| now.saturating_duration_since(at) < RESOLVED_APPROVAL_RETENTION)
        });
        self.leases.retain(|_, lease| now < lease.expires);
    }

    fn pending_for(&self, controller: &ControllerId) -> usize {
        self.pending
            .values()
            .filter(|pending| {
                pending.resolution.is_none() && approval_controller(&pending.kind) == controller
            })
            .count()
    }

    fn open_approval(
        &mut self,
        kind: ApprovalKind,
        digest: Option<[u8; 32]>,
        now: Instant,
    ) -> Result<ApprovalId, AuthorityError> {
        self.open_approval_with_mode(kind, digest, now, false)
    }

    fn open_approval_with_mode(
        &mut self,
        kind: ApprovalKind,
        digest: Option<[u8; 32]>,
        now: Instant,
        remote_forwarded: bool,
    ) -> Result<ApprovalId, AuthorityError> {
        self.expire(now);
        // A repeated request coalesces with the one still waiting.
        if let Some((id, _)) = self.pending.iter().find(|(_, pending)| {
            pending.resolution.is_none()
                && pending.kind == kind
                && pending.digest == digest
                && pending.remote_forwarded == remote_forwarded
        }) {
            return Ok(*id);
        }
        if self.pending_for(approval_controller(&kind)) >= MAX_PENDING_APPROVALS_PER_CONTROLLER {
            return Err(AuthorityError::Forbidden {
                tool: None,
                reason: "too many approval requests are waiting for this controller",
            });
        }
        if matches!(kind, ApprovalKind::PairController { .. })
            && self
                .pending
                .values()
                .filter(|pending| {
                    pending.resolution.is_none()
                        && matches!(pending.kind, ApprovalKind::PairController { .. })
                })
                .count()
                >= MAX_PENDING_PAIRINGS
        {
            return Err(AuthorityError::Forbidden {
                tool: None,
                reason: "too many pairing requests are waiting for the desktop user",
            });
        }
        let id = ApprovalId::generate();
        self.pending.insert(
            id,
            Pending {
                kind,
                digest,
                expires: now + PAIRING_APPROVAL_TTL,
                resolution: None,
                settled_at: None,
                remote_forwarded,
            },
        );
        Ok(id)
    }

    /// Returns the paired controller's display label and sorted unique grant scopes held on this
    /// machine (secret-free), for forwarding over `/api/v1/browser/agent`.
    pub fn controller_label_and_scopes(
        &self,
        id: &ControllerId,
    ) -> Option<(String, Vec<GrantScope>)> {
        let record = self.controllers.get(id)?;
        if record.revoked {
            return None;
        }
        let mut scopes: HashSet<GrantScope> = HashSet::new();
        if let Some(grants) = self.grants.get(id) {
            for entry in grants.values() {
                scopes.extend(entry.session.iter().copied());
                scopes.extend(entry.persistent.iter().copied());
            }
        }
        let mut sorted_scopes: Vec<GrantScope> = scopes.into_iter().collect();
        sorted_scopes.sort_by_key(|scope| *scope as u8);
        Some((record.label.clone(), sorted_scopes))
    }

    /// Opens a one-shot approval card on the target desktop app for a high-risk operation
    /// forwarded from a paired Machine + Control peer over `/api/v1/browser/agent`.
    pub fn request_remote_high_risk_approval(
        &mut self,
        controller: ControllerId,
        tool: ToolId,
        path: Option<&str>,
        now: Instant,
    ) -> Result<ApprovalId, AuthorityError> {
        let kind = match path.map(str::trim).filter(|p| !p.is_empty()) {
            Some(path) => ApprovalKind::FileCapability {
                controller,
                tool,
                path: path.to_string(),
            },
            None => ApprovalKind::NativeCapability { controller, tool },
        };
        self.open_approval_with_mode(kind, None, now, true)
    }

    /// Opens a pairing request. It grants nothing until the desktop user approves it.
    pub fn request_pairing(
        &mut self,
        controller: ControllerId,
        label: &str,
        secret: &str,
        now: Instant,
    ) -> Result<ApprovalId, AuthorityError> {
        if secret.len() < MIN_SECRET_LEN {
            return Err(AuthorityError::Forbidden {
                tool: None,
                reason: "controller secret is too short",
            });
        }
        if self
            .controllers
            .get(&controller)
            .is_some_and(|record| !record.revoked)
        {
            return Err(AuthorityError::Forbidden {
                tool: None,
                reason: "this controller id is already paired",
            });
        }
        let label: String = label.chars().filter(|c| !c.is_control()).take(64).collect();
        let label = if label.trim().is_empty() {
            "unnamed controller".to_string()
        } else {
            label
        };
        self.open_approval(
            ApprovalKind::PairController { controller, label },
            Some(digest(secret)),
            now,
        )
    }

    fn require_active(&self, controller: ControllerId) -> Result<(), AuthorityError> {
        match self.standing(&controller) {
            ControllerStanding::Active { .. } => Ok(()),
            ControllerStanding::Revoked => Err(AuthorityError::Revoked { controller }),
            ControllerStanding::Unpaired => Err(AuthorityError::PairingRequired),
        }
    }

    /// Opens a grant request for a paired controller: an exact origin, a `*.<domain>` pattern
    /// or `*` for every site (see [`super::grants`]).
    pub fn request_origin_grant(
        &mut self,
        controller: ControllerId,
        origin: &str,
        scopes: &[GrantScope],
        now: Instant,
    ) -> Result<ApprovalId, AuthorityError> {
        self.require_active(controller)?;
        let target = GrantTarget::parse(origin)?;
        let mut scopes: Vec<GrantScope> = scopes.to_vec();
        scopes.sort_by_key(|scope| *scope as u8);
        scopes.dedup();
        if scopes.is_empty() {
            return Err(AuthorityError::Forbidden {
                tool: None,
                reason: "a grant needs at least one scope",
            });
        }
        self.open_approval(
            ApprovalKind::OriginGrant {
                controller,
                origin: target.canonical(),
                breadth: target.breadth(),
                scopes,
            },
            None,
            now,
        )
    }

    /// Opens a one-shot file or native capability request (screenshot, state export, focus).
    /// A file capability is bound to the one `path` the approved call may use.
    pub fn request_capability(
        &mut self,
        controller: ControllerId,
        tool: ToolId,
        path: Option<&str>,
        now: Instant,
    ) -> Result<ApprovalId, AuthorityError> {
        self.require_active(controller)?;
        let kind = match tool.spec().scope {
            super::catalog::Scope::File => {
                let path = path.map(str::trim).filter(|path| !path.is_empty()).ok_or(
                    AuthorityError::Forbidden {
                        tool: Some(tool),
                        reason: "a file capability names the one path it may use (--path)",
                    },
                )?;
                ApprovalKind::FileCapability {
                    controller,
                    tool,
                    path: path.to_string(),
                }
            }
            super::catalog::Scope::Native => ApprovalKind::NativeCapability { controller, tool },
            _ => {
                return Err(AuthorityError::Forbidden {
                    tool: Some(tool),
                    reason: "only file and native tools need a capability approval",
                })
            }
        };
        self.open_approval(kind, None, now)
    }

    /// Resolves a pending approval. Only app-chrome IPC calls this. An expired or already
    /// resolved request cannot be approved.
    pub fn resolve(
        &mut self,
        approval: ApprovalId,
        resolution: ApprovalResolution,
        now: Instant,
    ) -> Result<ApprovalKind, AuthorityError> {
        self.expire(now);
        let not_open = AuthorityError::ApprovalClosed;
        let pending = self
            .pending
            .get_mut(&approval)
            .ok_or_else(|| not_open.clone())?;
        if pending.resolution.is_some() || resolution == ApprovalResolution::Expired {
            return Err(not_open);
        }
        if resolution == ApprovalResolution::ApproveForSession
            && (pending.remote_forwarded
                || !matches!(pending.kind, ApprovalKind::NativeCapability { .. }))
        {
            return Err(AuthorityError::Forbidden {
                tool: None,
                reason: "only a focus or tab-activate approval can be kept for the session",
            });
        }
        pending.resolution = Some(resolution);
        pending.settled_at = Some(now);
        let (kind, secret_digest, remote_forwarded) = (
            pending.kind.clone(),
            pending.digest,
            pending.remote_forwarded,
        );
        if resolution == ApprovalResolution::Deny {
            return Ok(kind);
        }
        if remote_forwarded {
            // Remote high-risk approvals are strictly one-shot per call and never mutate
            // local controller grants or pairing state.
            return Ok(kind);
        }
        if !matches!(kind, ApprovalKind::PairController { .. }) {
            if let Err(err) = self.require_active(*approval_controller(&kind)) {
                if let Some(pending) = self.pending.get_mut(&approval) {
                    pending.resolution = Some(ApprovalResolution::Deny);
                    pending.settled_at = Some(now);
                }
                return Err(err);
            }
        }
        let persistent = resolution == ApprovalResolution::ApprovePersistent;
        match &kind {
            ApprovalKind::PairController { controller, label } => {
                let epoch = self
                    .controllers
                    .get(controller)
                    .map_or(1, |record| record.epoch + 1);
                self.controllers.insert(
                    *controller,
                    ControllerRecord {
                        label: label.clone(),
                        digest: secret_digest.ok_or(not_open)?,
                        epoch,
                        revoked: false,
                    },
                );
            }
            ApprovalKind::OriginGrant {
                controller,
                origin,
                scopes,
                ..
            } => {
                // Opened from a parsed target, so its canonical form parses again.
                let target = GrantTarget::parse(origin).map_err(|_| not_open.clone())?;
                let entry = self
                    .grants
                    .entry(*controller)
                    .or_default()
                    .entry(target)
                    .or_default();
                if persistent {
                    entry.persistent.extend(scopes.iter().copied());
                } else {
                    entry.session.extend(scopes.iter().copied());
                }
            }
            ApprovalKind::FileCapability {
                controller,
                tool,
                path,
            } => {
                self.one_shot
                    .entry(*controller)
                    .or_default()
                    .insert((*tool, Some(path.clone())));
            }
            ApprovalKind::NativeCapability { controller, tool } => {
                if resolution == ApprovalResolution::ApproveForSession {
                    let epoch = self
                        .controllers
                        .get(controller)
                        .map_or(0, |record| record.epoch);
                    self.session_native
                        .entry(*controller)
                        .or_default()
                        .insert((*tool, epoch));
                } else {
                    self.one_shot
                        .entry(*controller)
                        .or_default()
                        .insert((*tool, None));
                }
            }
        }
        Ok(kind)
    }

    /// The outcome of an approval once it is resolved (or expired), else `None`.
    pub fn resolution(&mut self, approval: ApprovalId, now: Instant) -> Option<ApprovalResolution> {
        self.expire(now);
        self.pending
            .get(&approval)
            .and_then(|pending| pending.resolution)
    }

    /// Forgets a resolved approval once its requester has read the outcome.
    pub fn forget_approval(&mut self, approval: ApprovalId) {
        self.pending.remove(&approval);
    }

    /// The requester of `approval` went away while waiting: a request nobody will read the
    /// answer to ends as expired, so its card closes. False when it was already settled.
    pub fn withdraw_approval(&mut self, approval: ApprovalId, now: Instant) -> bool {
        self.expire(now);
        match self.pending.get_mut(&approval) {
            Some(pending) if pending.resolution.is_none() => {
                pending.resolution = Some(ApprovalResolution::Expired);
                pending.settled_at = Some(now);
                true
            }
            _ => false,
        }
    }

    /// The last process of `controller` ended: its unanswered requests end as expired and the
    /// tabs it was acting on are free again. Its pairing and grants stay. True when anything
    /// the app chrome shows changed.
    pub fn controller_departed(&mut self, controller: ControllerId, now: Instant) -> bool {
        self.expire(now);
        let mut changed = false;
        for pending in self.pending.values_mut() {
            if pending.resolution.is_none() && *approval_controller(&pending.kind) == controller {
                pending.resolution = Some(ApprovalResolution::Expired);
                pending.settled_at = Some(now);
                changed = true;
            }
        }
        let leased = self.leases.len();
        self.leases
            .retain(|_, lease| lease.controller != controller);
        changed || self.leases.len() != leased
    }

    pub fn pending_approvals(&mut self, now: Instant) -> Vec<PendingApproval> {
        self.expire(now);
        let mut list: Vec<_> = self
            .pending
            .iter()
            .filter(|(_, pending)| pending.resolution.is_none())
            .map(|(id, pending)| PendingApproval {
                id: *id,
                kind: pending.kind.clone(),
                expires_in_ms: pending.expires.saturating_duration_since(now).as_millis() as u64,
            })
            .collect();
        list.sort_by_key(|approval| approval.expires_in_ms);
        list
    }

    /// Checks a presented credential and returns the host-constructed principal.
    pub fn authenticate(
        &self,
        controller: &str,
        secret: &str,
    ) -> Result<Principal, AuthorityError> {
        let id = ControllerId::parse(controller)?;
        let record = self
            .controllers
            .get(&id)
            .ok_or(AuthorityError::PairingRequired)?;
        if !digests_match(&record.digest, &digest(secret)) {
            return Err(AuthorityError::PairingRequired);
        }
        if record.revoked {
            return Err(AuthorityError::Revoked { controller: id });
        }
        Ok(Principal::LocalController {
            id,
            session_epoch: SessionEpoch(record.epoch),
        })
    }

    /// Revokes a controller: its credential, sessions, leases, grants, one-shot capabilities
    /// and pending approvals end at once.
    pub fn revoke(&mut self, controller: &ControllerId, now: Instant) -> bool {
        let Some(record) = self.controllers.get_mut(controller) else {
            return false;
        };
        record.revoked = true;
        record.epoch += 1;
        self.grants.remove(controller);
        self.one_shot.remove(controller);
        self.session_native.remove(controller);
        self.leases
            .retain(|_, lease| lease.controller != *controller);
        for pending in self.pending.values_mut() {
            if pending.resolution.is_none() && approval_controller(&pending.kind) == controller {
                pending.resolution = Some(ApprovalResolution::Deny);
                pending.settled_at = Some(now);
            }
        }
        true
    }

    /// Withdraws one grant from a controller: an exact origin, a domain pattern or `*`, in any
    /// spelling [`GrantTarget::parse`] accepts.
    pub fn revoke_grant(&mut self, controller: &ControllerId, origin: &str) -> bool {
        let Ok(target) = GrantTarget::parse(origin) else {
            return false;
        };
        self.grants
            .get_mut(controller)
            .is_some_and(|targets| targets.remove(&target).is_some())
    }

    /// Whether any grant the controller holds (exact, domain or all-sites) gives `scope` on the
    /// URL's origin.
    pub fn has_grant(&self, controller: &ControllerId, url: &str, scope: GrantScope) -> bool {
        self.grant_matches(controller, url, scope, true)
    }

    /// Whether an exact-origin grant gives `scope` on the URL's origin; domain and all-sites
    /// grants do not count.
    pub fn has_exact_grant(&self, controller: &ControllerId, url: &str, scope: GrantScope) -> bool {
        self.grant_matches(controller, url, scope, false)
    }

    fn grant_matches(
        &self,
        controller: &ControllerId,
        url: &str,
        scope: GrantScope,
        broad: bool,
    ) -> bool {
        let Ok(origin) = Origin::parse(url) else {
            return false;
        };
        self.grants.get(controller).is_some_and(|targets| {
            targets.iter().any(|(target, scopes)| {
                (broad || !target.is_broad())
                    && target.covers(&origin)
                    && (scopes.session.contains(&scope) || scopes.persistent.contains(&scope))
            })
        })
    }

    /// F6: eval reads page-world values, so a controller holding eval on this origin could read
    /// back whatever a fill wrote. Vault use and eval are mutually exclusive per origin; the
    /// controller must revoke the eval grant before it may touch credentials here. A domain or
    /// all-sites eval grant that covers the origin blocks the vault the same way.
    pub fn eval_blocks_vault(&self, controller: &ControllerId, url: &str) -> bool {
        self.has_grant(controller, url, GrantScope::Eval)
    }

    /// Terminal-agent broker fills have no browser-agent controller identity, so they cannot
    /// prove which controller they act for. Fail closed: any eval grant on the origin blocks
    /// vault fills, because eval can read back page-world values after a fill.
    pub fn any_eval_grant_on_origin(&self, origin: &str) -> bool {
        let Ok(origin) = Origin::parse(origin) else {
            return true;
        };
        self.grants.values().any(|targets| {
            targets.iter().any(|(target, scopes)| {
                target.covers(&origin)
                    && (scopes.session.contains(&GrantScope::Eval)
                        || scopes.persistent.contains(&GrantScope::Eval))
            })
        })
    }

    pub fn controllers(&self) -> Vec<ControllerSummary> {
        let mut list: Vec<_> = self
            .controllers
            .iter()
            .map(|(id, record)| ControllerSummary {
                id: *id,
                label: record.label.clone(),
                revoked: record.revoked,
                grants: self
                    .grants
                    .get(id)
                    .map(|origins| {
                        let mut entries: Vec<_> = origins
                            .iter()
                            .map(|(origin, scopes)| OriginGrantEntry {
                                origin: origin.clone(),
                                breadth: origin.breadth(),
                                scopes: sorted(
                                    &scopes
                                        .session
                                        .union(&scopes.persistent)
                                        .copied()
                                        .collect::<HashSet<_>>(),
                                ),
                                persistent: !scopes.persistent.is_empty(),
                                persistent_scopes: sorted(&scopes.persistent),
                            })
                            .collect();
                        entries.sort_by(|a, b| a.origin.cmp(&b.origin));
                        entries
                    })
                    .unwrap_or_default(),
                live: false,
            })
            .collect();
        list.sort_by(|a, b| {
            a.label
                .cmp(&b.label)
                .then(a.id.as_uuid().cmp(b.id.as_uuid()))
        });
        list
    }

    /// The desktop user takes a tab back: the agent lease ends and stays off until resume.
    pub fn reclaim(&mut self, browser_id: &str) {
        self.leases.remove(browser_id);
        self.reclaimed.insert(browser_id.to_string());
    }

    /// The desktop user hands a reclaimed tab back to agents.
    pub fn resume(&mut self, browser_id: &str) {
        self.reclaimed.remove(browser_id);
    }

    /// Whether the desktop user holds a tab that agents get back only on resume.
    pub fn is_reclaimed(&self, browser_id: &str) -> bool {
        self.reclaimed.contains(browser_id)
    }

    pub fn release_tab(&mut self, browser_id: &str) {
        self.leases.remove(browser_id);
        self.reclaimed.remove(browser_id);
    }

    fn take_lease(
        &mut self,
        controller: ControllerId,
        browser_id: &str,
        now: Instant,
    ) -> Result<(), AuthorityError> {
        if self.is_reclaimed(browser_id) {
            return Err(AuthorityError::Forbidden {
                tool: None,
                reason: "the desktop user took control of this tab; it returns to agents only when the user resumes it",
            });
        }
        match self.leases.get_mut(browser_id) {
            Some(lease) if lease.controller != controller => Err(AuthorityError::Forbidden {
                tool: None,
                reason: "another controller holds this tab",
            }),
            Some(lease) => {
                lease.expires = now + TAB_LEASE_TTL;
                Ok(())
            }
            None => {
                self.next_lease_epoch += 1;
                self.leases.insert(
                    browser_id.to_string(),
                    Lease {
                        controller,
                        epoch: self.next_lease_epoch,
                        expires: now + TAB_LEASE_TTL,
                    },
                );
                Ok(())
            }
        }
    }

    /// An explicit `browser lease` claim: the same state transition as the implicit
    /// [`Obligation::TabLease`](super::policy::Obligation) path, with the typed refusals the
    /// remote driver lease reports (busy / reclaimed). Returns the claimed epoch and the
    /// lease's remaining life.
    pub fn claim_tab_lease(
        &mut self,
        controller: ControllerId,
        browser_id: &str,
        now: Instant,
    ) -> Result<(u64, Duration), AuthorityError> {
        self.require_active(controller)?;
        self.expire(now);
        if self.is_reclaimed(browser_id) {
            return Err(AuthorityError::TabLeaseReclaimed);
        }
        if let Some(lease) = self.leases.get(browser_id) {
            if lease.controller != controller {
                return Err(AuthorityError::TabLeaseBusy {
                    lease_epoch: lease.epoch,
                });
            }
        }
        self.take_lease(controller, browser_id, now)?;
        let lease = self
            .leases
            .get(browser_id)
            .expect("take_lease just held or created it");
        Ok((lease.epoch, lease.expires.saturating_duration_since(now)))
    }

    /// An explicit `browser lease release`. `expected_epoch` fences the release against a
    /// stale handle: releasing with an epoch that is no longer the tab's is a `StaleTabLease`,
    /// and a controller holding no lease on the tab is told the current epoch instead of a
    /// silent success. The desktop user (`None`) releases unconditionally.
    pub fn release_tab_lease(
        &mut self,
        controller: Option<ControllerId>,
        browser_id: &str,
        expected_epoch: Option<u64>,
        now: Instant,
    ) -> Result<(), AuthorityError> {
        let Some(controller) = controller else {
            self.release_tab(browser_id);
            return Ok(());
        };
        self.expire(now);
        match self.lease_holder(browser_id, now) {
            Some((holder, epoch)) if holder == controller => {
                if let Some(expected) = expected_epoch {
                    if expected != epoch {
                        return Err(AuthorityError::StaleTabLease {
                            presented: expected,
                            current: epoch,
                        });
                    }
                }
                self.leases.remove(browser_id);
                Ok(())
            }
            Some((_, epoch)) => Err(AuthorityError::TabLeaseNotHeld { lease_epoch: epoch }),
            None => Err(AuthorityError::TabLeaseNotHeld {
                lease_epoch: self.next_lease_epoch,
            }),
        }
    }

    /// Lease epoch of the current holder of a tab, for a recheck just before a side effect.
    pub fn lease_epoch(&self, browser_id: &str) -> Option<u64> {
        self.leases.get(browser_id).map(|lease| lease.epoch)
    }

    /// Tabs currently leased (unexpired or not yet swept) by `controller`.
    pub fn leased_tabs(&self, controller: &ControllerId) -> Vec<String> {
        self.leases
            .iter()
            .filter(|(_, lease)| lease.controller == *controller)
            .map(|(browser_id, _)| browser_id.clone())
            .collect()
    }

    /// The controller and epoch of the unexpired lease on a tab, if any.
    pub fn lease_holder(&self, browser_id: &str, now: Instant) -> Option<(ControllerId, u64)> {
        self.leases
            .get(browser_id)
            .filter(|lease| now < lease.expires)
            .map(|lease| (lease.controller, lease.epoch))
    }

    /// Every tab a controller is acting on now (its unexpired lease), by browser id.
    pub fn active_leases(&self, now: Instant) -> Vec<TabLeaseSummary> {
        let mut leases: Vec<_> = self
            .leases
            .iter()
            .filter(|(_, lease)| now < lease.expires)
            .map(|(browser_id, lease)| TabLeaseSummary {
                browser_id: browser_id.clone(),
                controller_id: lease.controller,
                expires_in_ms: lease.expires.saturating_duration_since(now).as_millis() as u64,
            })
            .collect();
        leases.sort_by(|a, b| a.browser_id.cmp(&b.browser_id));
        leases
    }

    /// When the first unexpired lease runs out, if any tab is leased.
    pub fn next_lease_expiry(&self, now: Instant) -> Option<Instant> {
        self.leases
            .values()
            .map(|lease| lease.expires)
            .filter(|expires| now < *expires)
            .min()
    }

    /// Pairs a controller the desktop user created themselves ("Attach agent to this tab"). The
    /// click in app chrome is the approval a CLI pairing waits for, so no card is shown; the
    /// controller still holds no origin grant until the user approves one.
    pub fn pair_from_desktop(
        &mut self,
        controller: ControllerId,
        label: &str,
        secret: &str,
    ) -> Result<(), AuthorityError> {
        if secret.len() < MIN_SECRET_LEN {
            return Err(AuthorityError::Forbidden {
                tool: None,
                reason: "controller secret is too short",
            });
        }
        if self.controllers.contains_key(&controller) {
            return Err(AuthorityError::Forbidden {
                tool: None,
                reason: "this controller id is already paired",
            });
        }
        let label: String = label.chars().filter(|c| !c.is_control()).take(64).collect();
        let label = if label.trim().is_empty() {
            "attached agent".to_string()
        } else {
            label
        };
        self.controllers.insert(
            controller,
            ControllerRecord {
                label,
                digest: digest(secret),
                epoch: 1,
                revoked: false,
            },
        );
        Ok(())
    }

    /// The desktop user hands a tab to one controller: a reclaim mark the user set is lifted
    /// and the controller takes the tab's lease, replacing whichever controller held it.
    pub fn hand_lease(
        &mut self,
        controller: ControllerId,
        browser_id: &str,
        now: Instant,
    ) -> Result<(), AuthorityError> {
        match self.standing(&controller) {
            ControllerStanding::Active { .. } => {}
            ControllerStanding::Revoked => return Err(AuthorityError::Revoked { controller }),
            ControllerStanding::Unpaired => return Err(AuthorityError::PairingRequired),
        }
        self.expire(now);
        self.reclaimed.remove(browser_id);
        self.leases.remove(browser_id);
        self.take_lease(controller, browser_id, now)
    }

    /// Enforces the obligations of an allowed request for a local controller. Desktop and
    /// remote principals are enforced by their own paths (implicit reclaim, driver broker).
    /// Returns the one-shot capability the request used up, if it used one.
    pub fn enforce(
        &mut self,
        principal: &Principal,
        authorization: &Authorization,
        tab: Option<TabFacts<'_>>,
        now: Instant,
    ) -> Result<Option<SpentCapability>, AuthorityError> {
        self.expire(now);
        let Principal::LocalController { id, session_epoch } = principal else {
            if let (Principal::DesktopUser, Some(tab)) = (principal, tab) {
                if authorization.obligations.contains(&Obligation::ReclaimTab) {
                    self.reclaim(tab.browser_id);
                }
            }
            return Ok(None);
        };
        let mut spent = None;
        match self.standing(id) {
            ControllerStanding::Active {
                session_epoch: current,
            } if current == *session_epoch => {}
            ControllerStanding::Active {
                session_epoch: current,
            } => {
                return Err(AuthorityError::StaleSession {
                    presented: *session_epoch,
                    current,
                })
            }
            ControllerStanding::Revoked => return Err(AuthorityError::Revoked { controller: *id }),
            ControllerStanding::Unpaired => return Err(AuthorityError::PairingRequired),
        }
        let tool = authorization.tool;
        if tab.is_some_and(|t| t.is_private) {
            return Err(AuthorityError::Forbidden {
                tool: Some(tool),
                reason: "private tabs are never accessible to browser agents",
            });
        }
        let missing = |reason: &'static str| AuthorityError::Forbidden {
            tool: Some(tool),
            reason,
        };
        for obligation in &authorization.obligations {
            match obligation {
                Obligation::OriginGrant { scope } => {
                    let tab = tab.ok_or_else(|| missing("this request needs a target tab"))?;
                    if is_blank(tab.url) && *scope != GrantScope::Eval {
                        continue;
                    }
                    if broad_grants_cover(tool) {
                        if !self.has_grant(id, tab.url, *scope) {
                            return Err(missing("no grant for this tab's origin and scope; request one and have the desktop user approve it"));
                        }
                    } else if !self.has_exact_grant(id, tab.url, *scope) {
                        return Err(missing(
                            "this tool needs a grant for this tab's exact origin; domain and all-sites grants do not cover vault, cookies, storage or state",
                        ));
                    }
                }
                Obligation::DestinationOriginGrant { url } => {
                    if !is_blank(url) && !self.has_grant(id, url, GrantScope::Interact) {
                        return Err(missing("no interact grant for the destination origin"));
                    }
                }
                Obligation::TabLease => {
                    let tab = tab.ok_or_else(|| missing("this request needs a target tab"))?;
                    self.take_lease(*id, tab.browser_id, now)?;
                }
                Obligation::FileCapability { path } => {
                    let path = path
                        .as_ref()
                        .ok_or_else(|| missing("this file tool needs a path"))?;
                    // A screenshot into the controller's own agent directory needs no approval.
                    let root = self.screenshot_root.clone().or_else(agent_screenshot_root);
                    if tool == ToolId::Screenshot
                        && root.is_some_and(|root| is_agent_screenshot_path(&root, id, path))
                    {
                        continue;
                    }
                    // A PDF into the controller's own agent-pdfs directory needs no approval.
                    let pdf_root = self.pdf_root.clone().or_else(agent_pdf_root);
                    if tool == ToolId::Pdf
                        && pdf_root.is_some_and(|root| is_agent_pdf_path(&root, id, path))
                    {
                        continue;
                    }
                    let key = (tool, Some(path.clone()));
                    let granted = self
                        .one_shot
                        .get_mut(id)
                        .is_some_and(|tools| tools.remove(&key));
                    if !granted {
                        return Err(missing(
                            "this tool needs a one-time approval from the desktop user for this exact path",
                        ));
                    }
                    spent = Some(SpentCapability {
                        controller: *id,
                        tool,
                        path: Some(path.clone()),
                    });
                }
                Obligation::NativeCapability => {
                    if self
                        .session_native
                        .get(id)
                        .is_some_and(|tools| tools.contains(&(tool, session_epoch.0)))
                    {
                        continue;
                    }
                    let granted = self
                        .one_shot
                        .get_mut(id)
                        .is_some_and(|tools| tools.remove(&(tool, None::<String>)));
                    if !granted {
                        return Err(missing(
                            "this tool needs a one-time approval from the desktop user",
                        ));
                    }
                    spent = Some(SpentCapability {
                        controller: *id,
                        tool,
                        path: None,
                    });
                }
                // Listing filters and the remaining kinds are applied by the dispatcher.
                Obligation::VaultGrant { .. }
                | Obligation::FilterToGranted
                | Obligation::DriverLease
                | Obligation::ReclaimTab
                | Obligation::NonBrowserPolicy => {}
            }
        }
        Ok(spent)
    }

    /// Gives a one-shot capability back to its controller. The approval covers one call that
    /// does what was approved; a call the tab refused before it did anything (a hidden tab while
    /// the approval card was on screen) must not use it up. A revoked controller gets nothing.
    pub fn refund_capability(&mut self, spent: SpentCapability) {
        if !matches!(
            self.standing(&spent.controller),
            ControllerStanding::Active { .. }
        ) {
            return;
        }
        self.one_shot
            .entry(spent.controller)
            .or_default()
            .insert((spent.tool, spent.path));
    }

    /// Whether a controller may see a tab in listings (granted origin, blank, or its lease).
    /// Callers that have tab privacy facts should call [`Self::may_list_tab`] so private tabs
    /// are unconditionally excluded.
    pub fn may_list(&self, controller: &ControllerId, browser_id: &str, url: &str) -> bool {
        is_blank(url)
            || self.has_grant(controller, url, GrantScope::Read)
            || self
                .leases
                .get(browser_id)
                .is_some_and(|lease| lease.controller == *controller)
    }

    /// Whether a controller may see `tab` in listings. Private tabs are NEVER listed to local
    /// browser agents even when the controller holds an origin grant or the URL is `about:blank`.
    pub fn may_list_tab(&self, controller: &ControllerId, tab: TabFacts<'_>) -> bool {
        if tab.is_private {
            return false;
        }
        self.may_list(controller, tab.browser_id, tab.url)
    }

    /// Test seam: where path-free agent screenshots are admitted.
    #[cfg(any(test, feature = "test-support"))]
    pub fn set_screenshot_root_for_test(&mut self, root: PathBuf) {
        self.screenshot_root = Some(root);
    }

    /// Test seam: takes a tab lease the way an enforced agent act does.
    #[cfg(any(test, feature = "test-support"))]
    pub fn lease_for_test(
        &mut self,
        controller: ControllerId,
        browser_id: &str,
        now: Instant,
    ) -> Result<(), AuthorityError> {
        self.take_lease(controller, browser_id, now)
    }
}

fn sorted(scopes: &HashSet<GrantScope>) -> Vec<GrantScope> {
    let mut list: Vec<_> = scopes.iter().copied().collect();
    list.sort_by_key(|scope| *scope as u8);
    list
}

fn approval_controller(kind: &ApprovalKind) -> &ControllerId {
    match kind {
        ApprovalKind::PairController { controller, .. }
        | ApprovalKind::OriginGrant { controller, .. }
        | ApprovalKind::FileCapability { controller, .. }
        | ApprovalKind::NativeCapability { controller, .. } => controller,
    }
}

#[cfg(test)]
mod tests {
    use super::super::catalog::Platform;
    use super::super::policy::{authorize_cli, Caller, PolicyContext};
    use super::super::protocol::{
        BROWSER_CONTROLLER_PAIRING_REQUIRED, BROWSER_CONTROLLER_REVOKED, BROWSER_DRIVER_BUSY,
        BROWSER_FORBIDDEN, BROWSER_STALE_LEASE,
    };
    use super::*;
    use crate::browser::model::{BrowserAutomationAction, BrowserAutomationRequest};
    use crate::browser_cli::BrowserCliRequest;

    const SECRET: &str = "0123456789abcdef0123456789abcdef0123456789abcdef";
    const ORIGIN: &str = "http://127.0.0.1:18761";

    fn paired(state: &mut AuthorityState, now: Instant) -> (ControllerId, Principal) {
        let id = ControllerId::generate();
        let approval = state.request_pairing(id, "qa-a", SECRET, now).unwrap();
        state
            .resolve(approval, ApprovalResolution::ApproveOnce, now)
            .unwrap();
        let principal = state.authenticate(&id.to_string(), SECRET).unwrap();
        (id, principal)
    }

    fn grant(state: &mut AuthorityState, id: ControllerId, scopes: &[GrantScope], now: Instant) {
        let approval = state.request_origin_grant(id, ORIGIN, scopes, now).unwrap();
        state
            .resolve(approval, ApprovalResolution::ApproveOnce, now)
            .unwrap();
    }

    fn click(browser_id: &str) -> BrowserCliRequest {
        BrowserCliRequest::Act {
            request: BrowserAutomationRequest {
                postcondition: None,
                browser_id: browser_id.into(),
                generation: 1,
                action: BrowserAutomationAction::Click {
                    reference: "e1".into(),
                },
            },
        }
    }

    fn act(
        state: &mut AuthorityState,
        principal: &Principal,
        url: &str,
        now: Instant,
    ) -> Result<(), AuthorityError> {
        let request = click("b1");
        let authorization = {
            let ctx = PolicyContext {
                controllers: &*state,
                platform: Platform::MacOs,
            };
            authorize_cli(&Caller::Principal(principal.clone()), &request, &ctx)?
        };
        state
            .enforce(
                principal,
                &authorization,
                Some(TabFacts {
                    browser_id: "b1",
                    url,
                    is_private: false,
                }),
                now,
            )
            .map(|_| ())
    }

    #[test]
    fn origins_are_exact_and_opaque_or_credentialed_urls_are_refused() {
        assert_eq!(
            Origin::parse("https://A.test/x?y").unwrap().as_str(),
            "https://a.test:443"
        );
        assert_eq!(
            Origin::parse("http://127.0.0.1:18761/form")
                .unwrap()
                .as_str(),
            ORIGIN
        );
        assert_ne!(
            Origin::parse("http://127.0.0.1:18762/").unwrap().as_str(),
            ORIGIN
        );
        for raw in [
            "data:text/html,hi",
            "file:///etc/passwd",
            "about:blank",
            "https://u:p@a.test/",
            "*.a.test",
        ] {
            assert!(Origin::parse(raw).is_err(), "{raw}");
        }
    }

    #[test]
    fn pairing_grants_nothing_until_approved_and_a_wrong_secret_is_unpaired() {
        let now = Instant::now();
        let mut state = AuthorityState::default();
        let id = ControllerId::generate();
        let approval = state.request_pairing(id, "qa-a", SECRET, now).unwrap();
        assert_eq!(
            state.authenticate(&id.to_string(), SECRET),
            Err(AuthorityError::PairingRequired)
        );
        // A duplicate request coalesces.
        assert_eq!(
            state.request_pairing(id, "qa-a", SECRET, now).unwrap(),
            approval
        );
        state
            .resolve(approval, ApprovalResolution::ApproveOnce, now)
            .unwrap();
        assert!(state.authenticate(&id.to_string(), SECRET).is_ok());
        let wrong = state
            .authenticate(&id.to_string(), &SECRET.replace('0', "1"))
            .unwrap_err();
        assert_eq!(wrong.code(), BROWSER_CONTROLLER_PAIRING_REQUIRED);
        assert!(state
            .request_pairing(ControllerId::generate(), "x", "short", now)
            .is_err());
    }

    #[test]
    fn an_expired_or_denied_request_cannot_be_approved() {
        let now = Instant::now();
        let mut state = AuthorityState::default();
        let id = ControllerId::generate();
        let approval = state.request_pairing(id, "qa-a", SECRET, now).unwrap();
        let later = now + PAIRING_APPROVAL_TTL + Duration::from_millis(1);
        assert_eq!(
            state.resolution(approval, later),
            Some(ApprovalResolution::Expired)
        );
        assert!(state
            .resolve(approval, ApprovalResolution::ApproveOnce, later)
            .is_err());
        assert_eq!(
            state.authenticate(&id.to_string(), SECRET),
            Err(AuthorityError::PairingRequired)
        );

        let denied = state.request_pairing(id, "qa-a", SECRET, later).unwrap();
        state
            .resolve(denied, ApprovalResolution::Deny, later)
            .unwrap();
        assert!(state
            .resolve(denied, ApprovalResolution::ApproveOnce, later)
            .is_err());
        assert!(state.pending_approvals(later).is_empty());
    }

    #[test]
    fn pending_requests_are_capped_per_controller() {
        let now = Instant::now();
        let mut state = AuthorityState::default();
        let (id, _) = paired(&mut state, now);
        for port in 0..MAX_PENDING_APPROVALS_PER_CONTROLLER {
            state
                .request_origin_grant(
                    id,
                    &format!("http://127.0.0.1:{}", 20000 + port),
                    &[GrantScope::Read],
                    now,
                )
                .unwrap();
        }
        let error = state
            .request_origin_grant(id, "http://127.0.0.1:30000", &[GrantScope::Read], now)
            .unwrap_err();
        assert_eq!(error.code(), BROWSER_FORBIDDEN);
    }

    #[test]
    fn act_needs_an_interact_grant_for_the_tabs_exact_origin() {
        let now = Instant::now();
        let mut state = AuthorityState::default();
        let (id, principal) = paired(&mut state, now);
        let page = "http://127.0.0.1:18761/form";
        assert_eq!(
            act(&mut state, &principal, page, now).unwrap_err().code(),
            BROWSER_FORBIDDEN
        );
        grant(&mut state, id, &[GrantScope::Read], now);
        assert_eq!(
            act(&mut state, &principal, page, now).unwrap_err().code(),
            BROWSER_FORBIDDEN
        );
        grant(&mut state, id, &[GrantScope::Interact], now);
        act(&mut state, &principal, page, now).unwrap();
        // Another port is another origin.
        assert!(act(&mut state, &principal, "http://127.0.0.1:18762/form", now).is_err());
    }

    #[test]
    fn a_revoked_grant_blocks_act() {
        let now = Instant::now();
        let mut state = AuthorityState::default();
        let (id, principal) = paired(&mut state, now);
        grant(
            &mut state,
            id,
            &[GrantScope::Read, GrantScope::Interact],
            now,
        );
        let page = "http://127.0.0.1:18761/form";
        act(&mut state, &principal, page, now).unwrap();
        assert!(state.revoke_grant(&id, page));
        let error = act(&mut state, &principal, page, now).unwrap_err();
        assert_eq!(error.code(), BROWSER_FORBIDDEN);
    }

    #[test]
    fn a_revoked_controller_loses_credential_session_lease_and_pending_requests() {
        let now = Instant::now();
        let mut state = AuthorityState::default();
        let (id, principal) = paired(&mut state, now);
        grant(&mut state, id, &[GrantScope::Interact], now);
        act(&mut state, &principal, "http://127.0.0.1:18761/", now).unwrap();
        assert!(state.lease_epoch("b1").is_some());
        let waiting = state
            .request_origin_grant(id, "https://b.test", &[GrantScope::Read], now)
            .unwrap();
        assert!(state.revoke(&id, now));
        assert_eq!(state.lease_epoch("b1"), None);
        assert_eq!(
            state.resolution(waiting, now),
            Some(ApprovalResolution::Deny)
        );
        assert_eq!(
            state
                .authenticate(&id.to_string(), SECRET)
                .unwrap_err()
                .code(),
            BROWSER_CONTROLLER_REVOKED
        );
        // A session authenticated before the revocation is refused too.
        assert_eq!(
            act(&mut state, &principal, "http://127.0.0.1:18761/", now)
                .unwrap_err()
                .code(),
            BROWSER_CONTROLLER_REVOKED
        );
    }

    #[test]
    fn one_controller_holds_a_tab_until_its_lease_expires_or_the_user_reclaims_it() {
        let now = Instant::now();
        let mut state = AuthorityState::default();
        let (a, first) = paired(&mut state, now);
        let (b, second) = paired(&mut state, now);
        grant(&mut state, a, &[GrantScope::Interact], now);
        grant(&mut state, b, &[GrantScope::Interact], now);
        let page = "http://127.0.0.1:18761/";
        act(&mut state, &first, page, now).unwrap();
        assert_eq!(
            act(&mut state, &second, page, now).unwrap_err().code(),
            BROWSER_FORBIDDEN
        );
        let expired = now + TAB_LEASE_TTL + Duration::from_millis(1);
        act(&mut state, &second, page, expired).unwrap();

        state.reclaim("b1");
        assert!(act(&mut state, &second, page, expired).is_err());
        state.resume("b1");
        act(&mut state, &second, page, expired).unwrap();
    }

    #[test]
    fn a_refunded_capability_admits_the_next_call_once_and_never_after_revoke() {
        let now = Instant::now();
        let mut state = AuthorityState::default();
        let (id, principal) = paired(&mut state, now);
        grant(&mut state, id, &[GrantScope::Read], now);
        let request = BrowserCliRequest::Screenshot {
            browser_id: "b1".into(),
            out_path: "/tmp/refund.png".into(),
            full_page: false,
            reference: None,
            annotated: false,
        };
        let authorization = {
            let ctx = PolicyContext {
                controllers: &state,
                platform: Platform::MacOs,
            };
            authorize_cli(&Caller::Principal(principal.clone()), &request, &ctx).unwrap()
        };
        let tab = Some(TabFacts {
            browser_id: "b1",
            url: ORIGIN,
            is_private: false,
        });
        let approve = |state: &mut AuthorityState| {
            let approval = state
                .request_capability(id, ToolId::Screenshot, Some("/tmp/refund.png"), now)
                .unwrap();
            state
                .resolve(approval, ApprovalResolution::ApproveOnce, now)
                .unwrap();
        };
        approve(&mut state);
        let spent = state
            .enforce(&principal, &authorization, tab, now)
            .unwrap()
            .expect("the approved call spends the capability");
        assert_eq!(
            spent,
            SpentCapability {
                controller: id,
                tool: ToolId::Screenshot,
                path: Some("/tmp/refund.png".into()),
            }
        );
        assert!(state.enforce(&principal, &authorization, tab, now).is_err());
        state.refund_capability(spent);
        let again = state
            .enforce(&principal, &authorization, tab, now)
            .unwrap()
            .expect("the refunded capability admits the retry");
        assert!(
            state.enforce(&principal, &authorization, tab, now).is_err(),
            "a refund restores one call, not a standing grant"
        );
        state.revoke(&id, now);
        state.refund_capability(again);
        assert!(
            !state.one_shot.contains_key(&id),
            "a revoked controller gets nothing back"
        );
    }

    #[test]
    fn file_and_native_capabilities_are_one_shot() {
        let now = Instant::now();
        let mut state = AuthorityState::default();
        let (id, principal) = paired(&mut state, now);
        grant(&mut state, id, &[GrantScope::Read], now);
        let request = BrowserCliRequest::Screenshot {
            browser_id: "b1".into(),
            out_path: "/tmp/x.png".into(),
            full_page: false,
            reference: None,
            annotated: false,
        };
        let authorization = {
            let ctx = PolicyContext {
                controllers: &state,
                platform: Platform::MacOs,
            };
            authorize_cli(&Caller::Principal(principal.clone()), &request, &ctx).unwrap()
        };
        let tab = Some(TabFacts {
            browser_id: "b1",
            url: ORIGIN,
            is_private: false,
        });
        assert!(state.enforce(&principal, &authorization, tab, now).is_err());
        let approval = state
            .request_capability(id, ToolId::Screenshot, Some("/tmp/x.png"), now)
            .unwrap();
        state
            .resolve(approval, ApprovalResolution::ApproveOnce, now)
            .unwrap();
        state.enforce(&principal, &authorization, tab, now).unwrap();
        assert!(state.enforce(&principal, &authorization, tab, now).is_err());
        assert!(state
            .request_capability(id, ToolId::Act, None, now)
            .is_err());
        assert!(state
            .request_capability(id, ToolId::Screenshot, None, now)
            .is_err());
    }

    #[test]
    fn a_file_capability_is_bound_to_the_approved_path() {
        let now = Instant::now();
        let mut state = AuthorityState::default();
        let (id, principal) = paired(&mut state, now);
        grant(&mut state, id, &[GrantScope::Read], now);
        let tab = Some(TabFacts {
            browser_id: "b1",
            url: ORIGIN,
            is_private: false,
        });
        let shot = |path: &str| BrowserCliRequest::Screenshot {
            browser_id: "b1".into(),
            out_path: path.into(),
            full_page: false,
            reference: None,
            annotated: false,
        };
        let authorize = |state: &AuthorityState, request: &BrowserCliRequest| {
            let ctx = PolicyContext {
                controllers: state,
                platform: Platform::MacOs,
            };
            authorize_cli(&Caller::Principal(principal.clone()), request, &ctx).unwrap()
        };
        let approval = state
            .request_capability(id, ToolId::Screenshot, Some("/tmp/a.png"), now)
            .unwrap();
        state
            .resolve(approval, ApprovalResolution::ApproveOnce, now)
            .unwrap();

        let other = authorize(&state, &shot("/tmp/b.png"));
        assert_eq!(
            state
                .enforce(&principal, &other, tab, now)
                .unwrap_err()
                .code(),
            BROWSER_FORBIDDEN
        );
        let approved = authorize(&state, &shot("/tmp/a.png"));
        state.enforce(&principal, &approved, tab, now).unwrap();
        assert!(
            state.enforce(&principal, &approved, tab, now).is_err(),
            "consumed once"
        );

        // A file obligation without a path never consumes a capability.
        let approval = state
            .request_capability(id, ToolId::Screenshot, Some("/tmp/a.png"), now)
            .unwrap();
        state
            .resolve(approval, ApprovalResolution::ApproveOnce, now)
            .unwrap();
        let pathless = Authorization {
            principal: None,
            tool: ToolId::Screenshot,
            obligations: vec![Obligation::FileCapability { path: None }],
        };
        assert!(state.enforce(&principal, &pathless, tab, now).is_err());
        state.enforce(&principal, &approved, tab, now).unwrap();
    }

    #[test]
    fn a_screenshot_into_the_controllers_agent_dir_needs_no_approval_and_others_do() {
        let now = Instant::now();
        let mut state = AuthorityState::default();
        let root = std::env::temp_dir().join("ferryx-agent-shots-test");
        state.set_screenshot_root_for_test(root.clone());
        let (id, principal) = paired(&mut state, now);
        let (other, _) = paired(&mut state, now);
        grant(&mut state, id, &[GrantScope::Read], now);
        let tab = Some(TabFacts {
            browser_id: "b1",
            url: ORIGIN,
            is_private: false,
        });
        let enforce = |state: &mut AuthorityState, path: &str| {
            let request = BrowserCliRequest::Screenshot {
                browser_id: "b1".into(),
                out_path: path.into(),
                full_page: false,
                reference: None,
                annotated: false,
            };
            let authorization = {
                let ctx = PolicyContext {
                    controllers: &*state,
                    platform: Platform::MacOs,
                };
                authorize_cli(&Caller::Principal(principal.clone()), &request, &ctx).unwrap()
            };
            state.enforce(&principal, &authorization, tab, now)
        };
        let own = agent_screenshot_dir(&root, Some(&id));
        let fresh = own.join("0b6f3d2e.png");
        enforce(&mut state, fresh.to_str().unwrap()).expect("own agent dir is admitted");
        enforce(&mut state, fresh.to_str().unwrap())
            .expect("and stays admitted (no one-shot consumed)");
        let refused = [
            own.join("..").join(other.to_string()).join("x.png"),
            agent_screenshot_dir(&root, Some(&other)).join("x.png"),
            own.join("nested").join("x.png"),
            own.join("x.txt"),
            std::env::temp_dir().join("x.png"),
        ];
        for path in refused {
            let error =
                enforce(&mut state, path.to_str().unwrap()).expect_err("outside the agent dir");
            assert_eq!(error.code(), BROWSER_FORBIDDEN, "{}", path.display());
        }
        assert!(!is_agent_screenshot_path(&root, &id, "relative/x.png"));
        // A data directory spelled with `..` (Codemagic's TMPDIR is `<clone>/../ferryx-ci-tmp`)
        // still admits its own files and still refuses an escape below it.
        let dotted = std::env::temp_dir()
            .join("a")
            .join("..")
            .join("ferryx-agent-shots-test");
        let dotted_own = agent_screenshot_dir(&dotted, Some(&id));
        assert!(is_agent_screenshot_path(
            &dotted,
            &id,
            dotted_own.join("y.png").to_str().unwrap()
        ));
        assert!(!is_agent_screenshot_path(
            &dotted,
            &id,
            dotted_own
                .join("..")
                .join(other.to_string())
                .join("y.png")
                .to_str()
                .unwrap()
        ));
    }

    #[test]
    fn a_session_native_approval_lasts_until_the_controller_session_ends() {
        let now = Instant::now();
        let mut state = AuthorityState::default();
        let (id, principal) = paired(&mut state, now);
        let focus = |state: &mut AuthorityState, principal: &Principal| {
            let request = BrowserCliRequest::Focus {
                browser_id: "b1".into(),
            };
            let authorization = {
                let ctx = PolicyContext {
                    controllers: &*state,
                    platform: Platform::MacOs,
                };
                authorize_cli(&Caller::Principal(principal.clone()), &request, &ctx)?
            };
            state.enforce(
                principal,
                &authorization,
                Some(TabFacts {
                    browser_id: "b1",
                    url: ORIGIN,
                    is_private: false,
                }),
                now,
            )
        };
        assert!(focus(&mut state, &principal).is_err());
        let approval = state
            .request_capability(id, ToolId::Focus, None, now)
            .unwrap();
        state
            .resolve(approval, ApprovalResolution::ApproveForSession, now)
            .unwrap();
        focus(&mut state, &principal).expect("first focus");
        focus(&mut state, &principal).expect("kept for the session");
        // A file capability cannot be kept for a session, and the request stays open.
        let file = state
            .request_capability(id, ToolId::Screenshot, Some("/tmp/s.png"), now)
            .unwrap();
        assert!(state
            .resolve(file, ApprovalResolution::ApproveForSession, now)
            .is_err());
        state
            .resolve(file, ApprovalResolution::ApproveOnce, now)
            .unwrap();
        // Revoking ends the session; pairing the id again starts a new one without the grant.
        assert!(state.revoke(&id, now));
        let again = state.request_pairing(id, "qa-a", SECRET, now).unwrap();
        state
            .resolve(again, ApprovalResolution::ApproveOnce, now)
            .unwrap();
        let renewed = state.authenticate(&id.to_string(), SECRET).unwrap();
        assert_eq!(
            focus(&mut state, &renewed).unwrap_err().code(),
            BROWSER_FORBIDDEN
        );
    }

    #[test]
    fn settled_approvals_are_dropped_after_the_retention() {
        let now = Instant::now();
        let mut state = AuthorityState::default();
        let (id, _) = paired(&mut state, now);
        let approval = state
            .request_origin_grant(id, ORIGIN, &[GrantScope::Read], now)
            .unwrap();
        state
            .resolve(approval, ApprovalResolution::Deny, now)
            .unwrap();
        let before = now + RESOLVED_APPROVAL_RETENTION - Duration::from_millis(1);
        assert_eq!(
            state.resolution(approval, before),
            Some(ApprovalResolution::Deny)
        );
        assert_eq!(
            state.resolution(approval, now + RESOLVED_APPROVAL_RETENTION),
            None
        );

        // An expired request is kept for the retention after its expiry, then dropped.
        let waiting = state
            .request_origin_grant(id, ORIGIN, &[GrantScope::Interact], now)
            .unwrap();
        let expired = now + PAIRING_APPROVAL_TTL;
        assert_eq!(
            state.resolution(waiting, expired),
            Some(ApprovalResolution::Expired)
        );
        assert_eq!(
            state.resolution(waiting, expired + RESOLVED_APPROVAL_RETENTION),
            None
        );

        // A request a revocation denied, likewise.
        let denied = state
            .request_origin_grant(id, "https://b.test", &[GrantScope::Read], now)
            .unwrap();
        state.revoke(&id, now);
        assert_eq!(
            state.resolution(denied, before),
            Some(ApprovalResolution::Deny)
        );
        assert_eq!(
            state.resolution(denied, now + RESOLVED_APPROVAL_RETENTION),
            None
        );
    }

    #[test]
    fn unresolved_pairings_are_capped_across_controllers() {
        let now = Instant::now();
        let mut state = AuthorityState::default();
        for _ in 0..MAX_PENDING_PAIRINGS {
            state
                .request_pairing(ControllerId::generate(), "qa", SECRET, now)
                .unwrap();
        }
        let error = state
            .request_pairing(ControllerId::generate(), "qa", SECRET, now)
            .unwrap_err();
        assert_eq!(error.code(), BROWSER_FORBIDDEN);
        // Once they expire, pairing is possible again.
        let later = now + PAIRING_APPROVAL_TTL;
        state
            .request_pairing(ControllerId::generate(), "qa", SECRET, later)
            .unwrap();
    }

    #[test]
    fn approve_once_scopes_are_never_persisted_beside_kept_ones() {
        let now = Instant::now();
        // Once first, then persistent on the same origin.
        let mut state = AuthorityState::default();
        let (id, _) = paired(&mut state, now);
        grant(&mut state, id, &[GrantScope::Read], now);
        let keep = state
            .request_origin_grant(id, ORIGIN, &[GrantScope::Interact], now)
            .unwrap();
        state
            .resolve(keep, ApprovalResolution::ApprovePersistent, now)
            .unwrap();
        assert!(state.has_grant(&id, ORIGIN, GrantScope::Read));
        let summary = &state.controllers()[0].grants[0];
        assert_eq!(summary.scopes, vec![GrantScope::Read, GrantScope::Interact]);
        assert!(summary.persistent);
        assert_eq!(summary.persistent_scopes, vec![GrantScope::Interact]);
        let restored = AuthorityState::from_persisted(state.to_persisted());
        assert!(restored.has_grant(&id, ORIGIN, GrantScope::Interact));
        assert!(!restored.has_grant(&id, ORIGIN, GrantScope::Read));

        // Persistent first, then once on the same origin.
        let mut state = AuthorityState::default();
        let (id, _) = paired(&mut state, now);
        let keep = state
            .request_origin_grant(id, ORIGIN, &[GrantScope::Interact], now)
            .unwrap();
        state
            .resolve(keep, ApprovalResolution::ApprovePersistent, now)
            .unwrap();
        grant(&mut state, id, &[GrantScope::Eval], now);
        let restored = AuthorityState::from_persisted(state.to_persisted());
        assert!(restored.has_grant(&id, ORIGIN, GrantScope::Interact));
        assert!(!restored.has_grant(&id, ORIGIN, GrantScope::Eval));

        // An origin holding only approve-once scopes is not written at all.
        let mut state = AuthorityState::default();
        let (id, _) = paired(&mut state, now);
        grant(&mut state, id, &[GrantScope::Read], now);
        assert!(state.to_persisted().grants.is_empty());
        // Revoking the origin removes both kinds.
        let keep = state
            .request_origin_grant(id, ORIGIN, &[GrantScope::Interact], now)
            .unwrap();
        state
            .resolve(keep, ApprovalResolution::ApprovePersistent, now)
            .unwrap();
        assert!(state.revoke_grant(&id, ORIGIN));
        assert!(!state.has_grant(&id, ORIGIN, GrantScope::Read));
        assert!(!state.has_grant(&id, ORIGIN, GrantScope::Interact));
    }

    // F6: eval reads page-world values, so a controller allowed to run eval on an origin must
    // not also be allowed to fill credentials there. Revoking the eval grant is the only way
    // back, and the exclusion is per origin.
    #[test]
    fn eval_on_an_origin_blocks_vault_there() {
        let now = Instant::now();
        let mut state = AuthorityState::default();
        let (id, _) = paired(&mut state, now);
        grant(
            &mut state,
            id,
            &[GrantScope::Read, GrantScope::Interact],
            now,
        );
        assert!(
            !state.eval_blocks_vault(&id, ORIGIN),
            "read+interact alone must not block the vault"
        );
        grant(&mut state, id, &[GrantScope::Eval], now);
        assert!(
            state.eval_blocks_vault(&id, ORIGIN),
            "an eval grant on the same origin must block the vault"
        );
        assert!(
            !state.eval_blocks_vault(&id, "https://b.test"),
            "the exclusion is per origin"
        );
        assert!(state.revoke_grant(&id, ORIGIN));
        assert!(
            !state.eval_blocks_vault(&id, ORIGIN),
            "revoking the origin grant clears the exclusion"
        );
    }

    #[test]
    fn lease_holder_reports_only_an_unexpired_lease() {
        let now = Instant::now();
        let mut state = AuthorityState::default();
        let (id, principal) = paired(&mut state, now);
        grant(&mut state, id, &[GrantScope::Interact], now);
        assert_eq!(state.lease_holder("b1", now), None);
        act(&mut state, &principal, ORIGIN, now).unwrap();
        let epoch = state.lease_epoch("b1").unwrap();
        assert_eq!(state.lease_holder("b1", now), Some((id, epoch)));
        assert_eq!(state.lease_holder("b1", now + TAB_LEASE_TTL), None);
    }

    #[test]
    fn only_paired_identities_and_persistent_grants_survive_a_restart() {
        let now = Instant::now();
        let mut state = AuthorityState::default();
        let (id, principal) = paired(&mut state, now);
        grant(&mut state, id, &[GrantScope::Read], now);
        let keep = state
            .request_origin_grant(id, "https://keep.test", &[GrantScope::Interact], now)
            .unwrap();
        state
            .resolve(keep, ApprovalResolution::ApprovePersistent, now)
            .unwrap();
        act(&mut state, &principal, "about:blank", now).unwrap();

        let json = serde_json::to_string(&state.to_persisted()).unwrap();
        assert!(!json.contains(SECRET));
        let restored = AuthorityState::from_persisted(serde_json::from_str(&json).unwrap());
        assert!(restored.authenticate(&id.to_string(), SECRET).is_ok());
        assert!(restored.has_grant(&id, "https://keep.test/a", GrantScope::Interact));
        assert!(!restored.has_grant(&id, ORIGIN, GrantScope::Read));
        assert_eq!(restored.lease_epoch("b1"), None);
    }

    fn grant_target(
        state: &mut AuthorityState,
        id: ControllerId,
        target: &str,
        scopes: &[GrantScope],
        keep: bool,
        now: Instant,
    ) {
        let approval = state.request_origin_grant(id, target, scopes, now).unwrap();
        let resolution = if keep {
            ApprovalResolution::ApprovePersistent
        } else {
            ApprovalResolution::ApproveOnce
        };
        state.resolve(approval, resolution, now).unwrap();
    }

    fn enforce_cli(
        state: &mut AuthorityState,
        principal: &Principal,
        request: &BrowserCliRequest,
        url: &str,
        now: Instant,
    ) -> Result<(), AuthorityError> {
        let authorization = {
            let ctx = PolicyContext {
                controllers: &*state,
                platform: Platform::MacOs,
            };
            authorize_cli(&Caller::Principal(principal.clone()), request, &ctx)?
        };
        state
            .enforce(
                principal,
                &authorization,
                Some(TabFacts {
                    browser_id: "b1",
                    url,
                    is_private: false,
                }),
                now,
            )
            .map(|_| ())
    }

    #[test]
    fn grant_requests_carry_the_canonical_target_and_its_breadth() {
        let now = Instant::now();
        let mut state = AuthorityState::default();
        let (id, _) = paired(&mut state, now);
        state
            .request_origin_grant(id, "*.Example.com", &[GrantScope::Read], now)
            .unwrap();
        state
            .request_origin_grant(id, "*", &[GrantScope::Eval], now)
            .unwrap();
        let kinds: Vec<_> = state
            .pending_approvals(now)
            .into_iter()
            .map(|pending| pending.kind)
            .collect();
        assert!(kinds.contains(&ApprovalKind::OriginGrant {
            controller: id,
            origin: "https://*.example.com:443".into(),
            breadth: GrantBreadth::Domain,
            scopes: vec![GrantScope::Read],
        }));
        assert!(kinds.contains(&ApprovalKind::OriginGrant {
            controller: id,
            origin: "*".into(),
            breadth: GrantBreadth::AllSites,
            scopes: vec![GrantScope::Eval],
        }));
        let json = serde_json::to_value(state.pending_approvals(now)).unwrap();
        assert!(json
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["breadth"] == "allSites" && item["origin"] == "*"));
        for refused in ["*.com", "*.co.uk", "*.127.0.0.1", "ftp://*.a.test"] {
            assert_eq!(
                state
                    .request_origin_grant(id, refused, &[GrantScope::Read], now)
                    .unwrap_err()
                    .code(),
                BROWSER_FORBIDDEN,
                "{refused}"
            );
        }
    }

    #[test]
    fn a_domain_grant_admits_act_on_the_domain_and_its_subdomains_only() {
        let now = Instant::now();
        let mut state = AuthorityState::default();
        let (id, principal) = paired(&mut state, now);
        grant_target(
            &mut state,
            id,
            "*.example.com",
            &[GrantScope::Interact],
            false,
            now,
        );
        act(&mut state, &principal, "https://example.com/", now).unwrap();
        let later = now + TAB_LEASE_TTL + Duration::from_millis(1);
        act(&mut state, &principal, "https://docs.example.com/a", later).unwrap();
        for refused in [
            "https://evilexample.com/",
            "https://example.com.evil.test/",
            "http://docs.example.com/",
            "https://docs.example.com:8443/",
            "https://docs.example.com./",
        ] {
            assert_eq!(
                act(&mut state, &principal, refused, later)
                    .unwrap_err()
                    .code(),
                BROWSER_FORBIDDEN,
                "{refused}"
            );
        }
        assert!(
            state.may_list(&id, "b2", "https://x.example.com/") == false,
            "interact alone does not list"
        );
        grant_target(
            &mut state,
            id,
            "*.example.com",
            &[GrantScope::Read],
            false,
            now,
        );
        assert!(state.may_list(&id, "b2", "https://x.example.com/"));
        assert!(!state.may_list(&id, "b2", "https://x.example.org/"));
        assert!(state.revoke_grant(&id, "https://*.example.com:443"));
        assert!(act(&mut state, &principal, "https://docs.example.com/a", later).is_err());
    }

    #[test]
    fn an_all_sites_grant_covers_every_web_origin_but_not_opaque_ones() {
        let now = Instant::now();
        let mut state = AuthorityState::default();
        let (id, principal) = paired(&mut state, now);
        grant_target(&mut state, id, "*", &[GrantScope::Interact], false, now);
        let mut at = now;
        for page in [
            "https://a.test/",
            "http://localhost:3000/",
            "http://10.0.0.1/",
            "https://b.example.co.uk/",
        ] {
            at += TAB_LEASE_TTL + Duration::from_millis(1);
            act(&mut state, &principal, page, at).unwrap_or_else(|error| panic!("{page}: {error}"));
        }
        assert!(!state.has_grant(&id, "file:///etc/passwd", GrantScope::Interact));
        assert!(!state.has_grant(&id, "data:text/html,x", GrantScope::Interact));
        assert!(
            !state.has_grant(&id, "https://a.test/", GrantScope::Eval),
            "scopes stay separate"
        );
    }

    #[test]
    fn broad_grants_never_admit_vault_cookies_storage_or_state() {
        let now = Instant::now();
        let mut state = AuthorityState::default();
        let (id, principal) = paired(&mut state, now);
        grant_target(
            &mut state,
            id,
            "*",
            &[GrantScope::Read, GrantScope::Interact, GrantScope::Eval],
            false,
            now,
        );
        grant_target(
            &mut state,
            id,
            "*.example.com",
            &[GrantScope::Read, GrantScope::Interact, GrantScope::Eval],
            false,
            now,
        );
        let page = "https://shop.example.com/login";
        let cookies = BrowserCliRequest::Cookies {
            browser_id: "b1".into(),
            action: "list".into(),
            name: None,
            value: None,
            domain: None,
            path: None,
        };
        let storage = BrowserCliRequest::Storage {
            browser_id: "b1".into(),
            kind: "local".into(),
            action: "set".into(),
            key: Some("k".into()),
            value: Some("v".into()),
            clear_all: None,
            url: None,
            domain: None,
        };
        let vault = BrowserCliRequest::Vault {
            browser_id: "b1".into(),
            action: crate::browser_cli::BrowserVaultCliAction::ListForPage,
        };
        for request in [&cookies, &storage, &vault] {
            let error = enforce_cli(&mut state, &principal, request, page, now).unwrap_err();
            assert_eq!(error.code(), BROWSER_FORBIDDEN, "{request:?}");
        }
        // Eval itself is covered by the all-sites eval grant.
        let eval = BrowserCliRequest::Eval {
            browser_id: "b1".into(),
            script: "1".into(),
        };
        enforce_cli(&mut state, &principal, &eval, page, now).unwrap();
        // An exact eval grant admits cookies on that origin only.
        grant_target(
            &mut state,
            id,
            "https://shop.example.com",
            &[GrantScope::Eval],
            false,
            now,
        );
        enforce_cli(&mut state, &principal, &cookies, page, now).unwrap();
        assert!(enforce_cli(
            &mut state,
            &principal,
            &cookies,
            "https://www.example.com/",
            now
        )
        .is_err());
    }

    // F6 with broad grants: an eval grant that covers an origin, however it was granted, blocks
    // vault use there, for this controller and for broker fills.
    #[test]
    fn broad_eval_grants_block_the_vault_on_every_origin_they_cover() {
        let now = Instant::now();
        let mut state = AuthorityState::default();
        let (id, _) = paired(&mut state, now);
        grant_target(
            &mut state,
            id,
            "*.example.com",
            &[GrantScope::Eval],
            false,
            now,
        );
        assert!(state.eval_blocks_vault(&id, "https://login.example.com/"));
        assert!(state.any_eval_grant_on_origin("https://login.example.com"));
        assert!(!state.eval_blocks_vault(&id, "https://login.example.org/"));
        assert!(!state.any_eval_grant_on_origin("https://login.example.org"));
        grant_target(&mut state, id, "*", &[GrantScope::Eval], false, now);
        assert!(state.eval_blocks_vault(&id, "https://login.example.org/"));
        assert!(state.any_eval_grant_on_origin("https://login.example.org"));
        assert!(state.revoke_grant(&id, "*"));
        assert!(state.revoke_grant(&id, "*.example.com"));
        assert!(!state.any_eval_grant_on_origin("https://login.example.com"));
    }

    #[test]
    fn kept_broad_grants_round_trip_and_session_ones_do_not() {
        let now = Instant::now();
        let mut state = AuthorityState::default();
        let (id, _) = paired(&mut state, now);
        grant_target(
            &mut state,
            id,
            "*.example.com",
            &[GrantScope::Read],
            true,
            now,
        );
        grant_target(&mut state, id, "*", &[GrantScope::Interact], true, now);
        grant_target(&mut state, id, "*", &[GrantScope::Eval], false, now);
        let summary = &state.controllers()[0].grants;
        assert_eq!(summary[0].origin, GrantTarget::AllSites);
        assert_eq!(summary[0].breadth, GrantBreadth::AllSites);
        assert_eq!(
            summary[0].scopes,
            vec![GrantScope::Interact, GrantScope::Eval]
        );
        assert_eq!(summary[0].persistent_scopes, vec![GrantScope::Interact]);
        let summary_json = serde_json::to_value(&state.controllers()[0]).unwrap();
        assert_eq!(summary_json["grants"][0]["origin"], "*");
        assert_eq!(
            summary_json["grants"][1]["origin"],
            "https://*.example.com:443"
        );
        assert_eq!(summary_json["grants"][1]["breadth"], "domain");

        let json = serde_json::to_string(&state.to_persisted()).unwrap();
        let restored = AuthorityState::from_persisted(serde_json::from_str(&json).unwrap());
        assert!(restored.has_grant(&id, "https://a.example.com/", GrantScope::Read));
        assert!(restored.has_grant(&id, "https://any.test/", GrantScope::Interact));
        assert!(
            !restored.has_grant(&id, "https://any.test/", GrantScope::Eval),
            "approve-once eval-all is not kept"
        );
        assert_eq!(restored.to_persisted(), state.to_persisted());
    }

    #[test]
    fn a_kept_grant_that_no_longer_parses_is_dropped_alone() {
        let id = ControllerId::generate();
        let json = serde_json::json!({
            "controllers": [],
            "grants": [
                [id.to_string(), { "origin": "https://*.com:443", "scopes": ["read"], "persistent": true, "persistentScopes": ["read"] }],
                [id.to_string(), { "origin": "https://keep.test:443", "scopes": ["read"], "persistent": true, "persistentScopes": ["read"] }],
                [id.to_string(), { "origin": "https://old.test:443", "scopes": ["interact"] }]
            ]
        });
        let restored = AuthorityState::from_persisted(serde_json::from_value(json).unwrap());
        assert!(restored.has_grant(&id, "https://keep.test/", GrantScope::Read));
        assert!(
            restored.has_grant(&id, "https://old.test/", GrantScope::Interact),
            "older files without the kept-scope fields"
        );
        assert!(!restored.has_grant(&id, "https://example.com/", GrantScope::Read));
    }

    #[test]
    fn a_desktop_attach_pairs_without_a_card_but_grants_nothing_until_approved() {
        let now = Instant::now();
        let mut state = AuthorityState::default();
        let id = ControllerId::generate();
        assert!(state.pair_from_desktop(id, "Claude Code", "short").is_err());
        state.pair_from_desktop(id, "Claude Code", SECRET).unwrap();
        assert!(
            state.pair_from_desktop(id, "again", SECRET).is_err(),
            "an id pairs once"
        );
        assert!(
            state.pending_approvals(now).is_empty(),
            "the click is the approval: no card"
        );
        let principal = state.authenticate(&id.to_string(), SECRET).unwrap();
        // Paired, yet an act on the tab's origin is still refused until a grant is approved.
        assert!(act(&mut state, &principal, ORIGIN, now).is_err());
        grant(&mut state, id, &[GrantScope::Interact], now);
        act(&mut state, &principal, ORIGIN, now).unwrap();
    }

    #[test]
    fn handing_a_lease_lifts_a_reclaim_and_replaces_the_holder() {
        let now = Instant::now();
        let mut state = AuthorityState::default();
        let (other, _) = paired(&mut state, now);
        state.lease_for_test(other, "b1", now).unwrap();
        state.reclaim("b1");
        let id = ControllerId::generate();
        state.pair_from_desktop(id, "Codex", SECRET).unwrap();
        state.hand_lease(id, "b1", now).unwrap();
        assert_eq!(
            state.lease_holder("b1", now).map(|(holder, _)| holder),
            Some(id)
        );
        // A revoked controller (detach) loses the lease and cannot be handed one again.
        assert!(state.revoke(&id, now));
        assert_eq!(state.lease_holder("b1", now), None);
        assert!(matches!(
            state.hand_lease(id, "b1", now),
            Err(AuthorityError::Revoked { .. })
        ));
        assert!(matches!(
            state.hand_lease(ControllerId::generate(), "b1", now),
            Err(AuthorityError::PairingRequired)
        ));
    }

    #[test]
    fn claim_tab_lease_reports_busy_reclaimed_and_renews_for_the_holder() {
        let now = Instant::now();
        let mut state = AuthorityState::default();
        let (a, _) = paired(&mut state, now);
        let (b, _) = paired(&mut state, now);
        // First claim mints an epoch; the holder's re-claim renews and keeps it.
        let (epoch, ttl) = state.claim_tab_lease(a, "b1", now).unwrap();
        assert!(ttl <= TAB_LEASE_TTL && ttl > Duration::ZERO);
        let (again, _) = state.claim_tab_lease(a, "b1", now).unwrap();
        assert_eq!(again, epoch);
        // Another controller gets the typed busy error, not a generic forbidden.
        let busy = state.claim_tab_lease(b, "b1", now).expect_err("held by a");
        assert!(matches!(
            busy,
            AuthorityError::TabLeaseBusy { lease_epoch } if lease_epoch == epoch
        ));
        assert_eq!(busy.code(), BROWSER_DRIVER_BUSY);
        // A reclaimed tab refuses until the user resumes; the typed error carries that.
        state.reclaim("b2");
        let reclaimed = state.claim_tab_lease(a, "b2", now).expect_err("reclaimed");
        assert_eq!(reclaimed, AuthorityError::TabLeaseReclaimed);
        state.resume("b2");
        state.claim_tab_lease(a, "b2", now).unwrap();
        // Release by the holder, then a re-claim mints a fresh (higher) epoch.
        state
            .release_tab_lease(Some(a), "b1", Some(epoch), now)
            .unwrap();
        assert_eq!(state.lease_holder("b1", now), None);
        let (fresh, _) = state.claim_tab_lease(b, "b1", now).unwrap();
        assert!(fresh > epoch);
    }

    #[test]
    fn release_tab_lease_fences_the_epoch_and_refuses_a_non_holder() {
        let now = Instant::now();
        let mut state = AuthorityState::default();
        let (a, _) = paired(&mut state, now);
        let (b, _) = paired(&mut state, now);
        let (epoch, _) = state.claim_tab_lease(a, "b1", now).unwrap();
        // A stale epoch never releases and the lease survives.
        let stale = state
            .release_tab_lease(Some(a), "b1", Some(epoch + 7), now)
            .expect_err("stale epoch");
        assert!(matches!(
            stale,
            AuthorityError::StaleTabLease { presented, current }
                if presented == epoch + 7 && current == epoch
        ));
        assert_eq!(stale.code(), BROWSER_STALE_LEASE);
        assert!(state.lease_holder("b1", now).is_some());
        // A non-holder learns the current epoch instead of a silent success.
        let not_held = state
            .release_tab_lease(Some(b), "b1", None, now)
            .expect_err("b holds nothing");
        assert!(matches!(
            not_held,
            AuthorityError::TabLeaseNotHeld { lease_epoch } if lease_epoch == epoch
        ));
        // The holder releases with its epoch.
        state
            .release_tab_lease(Some(a), "b1", Some(epoch), now)
            .unwrap();
        // Releasing an unleased tab reports the floor epoch; the desktop user releases anyway.
        assert!(matches!(
            state.release_tab_lease(Some(a), "b1", None, now),
            Err(AuthorityError::TabLeaseNotHeld { .. })
        ));
        state.claim_tab_lease(a, "b1", now).unwrap();
        state.release_tab_lease(None, "b1", None, now).unwrap();
        assert_eq!(state.lease_holder("b1", now), None);
    }

    /// F3 r2 todo 68: when a controller's last process ends, its open approval cards close
    /// (as expired) and the tabs it was acting on are free; another controller's card and lease
    /// stay, and the departed controller keeps its pairing and grants.
    #[test]
    fn a_departed_controller_closes_its_cards_and_frees_its_tabs_only() {
        let now = Instant::now();
        let mut state = AuthorityState::default();
        let (gone, _) = paired(&mut state, now);
        let (stays, _) = paired(&mut state, now);
        grant(&mut state, gone, &[GrantScope::Interact], now);
        let gone_card = state
            .request_origin_grant(gone, "https://gone.test", &[GrantScope::Read], now)
            .unwrap();
        let stays_card = state
            .request_origin_grant(stays, "https://stays.test", &[GrantScope::Read], now)
            .unwrap();
        state.claim_tab_lease(gone, "b1", now).unwrap();
        state.claim_tab_lease(stays, "b2", now).unwrap();

        assert!(state.controller_departed(gone, now));

        let open: Vec<_> = state
            .pending_approvals(now)
            .into_iter()
            .map(|approval| approval.id)
            .collect();
        assert_eq!(open, vec![stays_card]);
        assert_eq!(
            state.resolution(gone_card, now),
            Some(ApprovalResolution::Expired)
        );
        assert_eq!(state.lease_holder("b1", now), None);
        assert_eq!(state.lease_holder("b2", now).map(|(id, _)| id), Some(stays));
        let leased: Vec<_> = state
            .active_leases(now)
            .into_iter()
            .map(|lease| (lease.browser_id, lease.controller_id))
            .collect();
        assert_eq!(leased, vec![("b2".to_string(), stays)]);
        let record = state
            .controllers()
            .into_iter()
            .find(|record| record.id == gone)
            .expect("the departed controller stays paired");
        assert!(!record.revoked);
        assert_eq!(record.grants.len(), 1);
        // Nothing left to close: a second departure changes nothing.
        assert!(!state.controller_departed(gone, now));
    }

    /// F3 r2 todo 68: a requester that stops waiting withdraws exactly its own card; a card the
    /// user already answered keeps that answer.
    #[test]
    fn withdrawing_an_approval_closes_only_an_unanswered_card() {
        let now = Instant::now();
        let mut state = AuthorityState::default();
        let (id, _) = paired(&mut state, now);
        let waiting = state
            .request_origin_grant(id, ORIGIN, &[GrantScope::Read], now)
            .unwrap();
        let answered = state
            .request_origin_grant(id, "https://answered.test", &[GrantScope::Read], now)
            .unwrap();
        state
            .resolve(answered, ApprovalResolution::Deny, now)
            .unwrap();

        assert!(state.withdraw_approval(waiting, now));
        assert!(!state.withdraw_approval(answered, now));

        assert!(state.pending_approvals(now).is_empty());
        assert_eq!(
            state.resolution(waiting, now),
            Some(ApprovalResolution::Expired)
        );
        assert_eq!(
            state.resolution(answered, now),
            Some(ApprovalResolution::Deny)
        );
    }

    /// The app chrome shows a tab as controlled only while a lease is live: a lease lapses
    /// [`TAB_LEASE_TTL`] after the last act, and the next expiry is what the chrome wakes for.
    #[test]
    fn active_leases_lapse_with_their_ttl() {
        let now = Instant::now();
        let mut state = AuthorityState::default();
        let (id, _) = paired(&mut state, now);
        state.claim_tab_lease(id, "b1", now).unwrap();
        assert_eq!(state.active_leases(now).len(), 1);
        assert_eq!(state.next_lease_expiry(now), Some(now + TAB_LEASE_TTL));
        let later = now + TAB_LEASE_TTL;
        assert!(state.active_leases(later).is_empty());
        assert_eq!(state.next_lease_expiry(later), None);
    }

    #[test]
    fn revoked_or_unpaired_controller_cannot_request_grants_or_capabilities() {
        let now = Instant::now();
        let mut state = AuthorityState::default();
        let unpaired = ControllerId::generate();
        assert!(matches!(
            state.request_origin_grant(unpaired, ORIGIN, &[GrantScope::Read], now),
            Err(AuthorityError::PairingRequired)
        ));
        assert!(matches!(
            state.request_capability(unpaired, ToolId::Screenshot, Some("/tmp/x.png"), now),
            Err(AuthorityError::PairingRequired)
        ));
        assert!(matches!(
            state.request_capability(unpaired, ToolId::Focus, None, now),
            Err(AuthorityError::PairingRequired)
        ));

        let (id, _) = paired(&mut state, now);
        assert!(state.revoke(&id, now));
        assert!(matches!(
            state.request_origin_grant(id, ORIGIN, &[GrantScope::Read], now),
            Err(AuthorityError::Revoked { controller }) if controller == id
        ));
        assert!(matches!(
            state.request_capability(id, ToolId::Screenshot, Some("/tmp/x.png"), now),
            Err(AuthorityError::Revoked { controller }) if controller == id
        ));
        assert!(matches!(
            state.request_capability(id, ToolId::Focus, None, now),
            Err(AuthorityError::Revoked { controller }) if controller == id
        ));
        assert!(state.pending_approvals(now).is_empty());
    }

    #[test]
    fn resolving_pending_approval_for_revoked_controller_denies_without_granting() {
        let now = Instant::now();
        let mut state = AuthorityState::default();
        let (id, _) = paired(&mut state, now);

        // Standard revoke closes pending approvals and prevents approval.
        let revoked_grant = state
            .request_origin_grant(id, ORIGIN, &[GrantScope::Interact], now)
            .unwrap();
        assert!(state.revoke(&id, now));
        assert_eq!(
            state.resolution(revoked_grant, now),
            Some(ApprovalResolution::Deny)
        );
        assert!(matches!(
            state.resolve(revoked_grant, ApprovalResolution::ApproveOnce, now),
            Err(AuthorityError::ApprovalClosed)
        ));
        assert!(!state.has_grant(&id, ORIGIN, GrantScope::Interact));

        // Defense-in-depth in resolve(): even if a pending approval stays open when the
        // controller becomes revoked, approving it must fail, settle as Deny, and record nothing.
        let (id2, _) = paired(&mut state, now);
        let origin_approval = state
            .request_origin_grant(id2, ORIGIN, &[GrantScope::Read], now)
            .unwrap();
        let file_approval = state
            .request_capability(id2, ToolId::Screenshot, Some("/tmp/shot.png"), now)
            .unwrap();
        let native_approval = state
            .request_capability(id2, ToolId::Focus, None, now)
            .unwrap();
        state.controllers.get_mut(&id2).unwrap().revoked = true;

        assert!(matches!(
            state.resolve(origin_approval, ApprovalResolution::ApprovePersistent, now),
            Err(AuthorityError::Revoked { controller }) if controller == id2
        ));
        assert!(matches!(
            state.resolve(file_approval, ApprovalResolution::ApproveOnce, now),
            Err(AuthorityError::Revoked { controller }) if controller == id2
        ));
        assert!(matches!(
            state.resolve(native_approval, ApprovalResolution::ApproveForSession, now),
            Err(AuthorityError::Revoked { controller }) if controller == id2
        ));

        for approval in [origin_approval, file_approval, native_approval] {
            assert_eq!(
                state.resolution(approval, now),
                Some(ApprovalResolution::Deny)
            );
        }
        assert!(!state.has_grant(&id2, ORIGIN, GrantScope::Read));
        assert!(state.one_shot.get(&id2).is_none_or(HashSet::is_empty));
        assert!(state.session_native.get(&id2).is_none_or(HashSet::is_empty));
    }

    #[test]
    fn claim_tab_lease_rejects_revoked_and_unpaired_controllers() {
        let now = Instant::now();
        let mut state = AuthorityState::default();
        let (revoked, _) = paired(&mut state, now);
        assert!(state.revoke(&revoked, now));

        let err = state
            .claim_tab_lease(revoked, "b1", now)
            .expect_err("revoked controller must not claim a lease");
        assert_eq!(
            err,
            AuthorityError::Revoked {
                controller: revoked
            }
        );
        assert_eq!(state.lease_holder("b1", now), None);

        let unpaired = ControllerId::generate();
        let err = state
            .claim_tab_lease(unpaired, "b1", now)
            .expect_err("unpaired controller must not claim a lease");
        assert_eq!(err, AuthorityError::PairingRequired);
        assert_eq!(state.lease_holder("b1", now), None);
    }

    #[test]
    fn claim_tab_lease_expires_stale_lease_before_reporting_busy() {
        let now = Instant::now();
        let mut state = AuthorityState::default();
        let (a, _) = paired(&mut state, now);
        let (b, _) = paired(&mut state, now);
        let (first_epoch, _) = state.claim_tab_lease(a, "b1", now).unwrap();

        let later = now + TAB_LEASE_TTL;
        let (second_epoch, ttl) = state
            .claim_tab_lease(b, "b1", later)
            .expect("expired lease must not block another controller");
        assert!(second_epoch > first_epoch);
        assert!(ttl <= TAB_LEASE_TTL && ttl > Duration::ZERO);
        assert_eq!(state.lease_holder("b1", later), Some((b, second_epoch)));
    }

    #[test]
    fn claim_tab_lease_busy_reports_tabs_own_epoch_not_global_epoch() {
        let now = Instant::now();
        let mut state = AuthorityState::default();
        let (a, _) = paired(&mut state, now);
        let (b, _) = paired(&mut state, now);
        let (b1_epoch, _) = state.claim_tab_lease(a, "b1", now).unwrap();
        let (b2_epoch, _) = state.claim_tab_lease(a, "b2", now).unwrap();
        assert!(b2_epoch > b1_epoch);

        let busy = state
            .claim_tab_lease(b, "b1", now)
            .expect_err("b1 is still held by a");
        assert!(matches!(
            busy,
            AuthorityError::TabLeaseBusy { lease_epoch } if lease_epoch == b1_epoch
        ));
    }

    #[test]
    fn pdf_in_controllers_agent_pdf_folder_needs_no_approval_while_other_paths_do() {
        let now = Instant::now();
        let mut state = AuthorityState::default();
        let pdf_root = std::env::temp_dir().join("ferryx-agent-pdfs-test");
        state.pdf_root = Some(pdf_root.clone());

        let (id, principal) = paired(&mut state, now);
        let (other, _) = paired(&mut state, now);
        grant(&mut state, id, &[GrantScope::Read], now);
        let tab = Some(TabFacts {
            browser_id: "b1",
            url: ORIGIN,
            is_private: false,
        });
        let enforce = |state: &mut AuthorityState, out_path: Option<String>| {
            let request = BrowserCliRequest::Pdf {
                browser_id: "b1".into(),
                out_path,
                format: Some("A4".into()),
                landscape: false,
                print_background: true,
            };
            let authorization = {
                let ctx = PolicyContext {
                    controllers: &*state,
                    platform: Platform::MacOs,
                };
                authorize_cli(&Caller::Principal(principal.clone()), &request, &ctx).unwrap()
            };
            state.enforce(&principal, &authorization, tab, now)
        };

        // Path-free PDF (server resolves inside agent-pdfs) needs no file capability approval.
        assert_eq!(enforce(&mut state, None), Ok(None));

        // Explicit path inside this controller's own agent-pdfs folder needs no approval.
        let own_pdf = agent_pdf_dir(&pdf_root, Some(&id)).join("report.pdf");
        assert_eq!(
            enforce(&mut state, Some(own_pdf.to_string_lossy().into_owned())),
            Ok(None)
        );

        // Another controller's folder or external path requires a one-shot file capability.
        for refused in [
            agent_pdf_dir(&pdf_root, Some(&other)).join("stolen.pdf"),
            agent_pdf_dir(&pdf_root, Some(&id)).join("nested").join("x.pdf"),
            agent_pdf_dir(&pdf_root, Some(&id)).join("x.txt"),
            std::env::temp_dir().join("export.pdf"),
        ] {
            let error = enforce(&mut state, Some(refused.to_string_lossy().into_owned()))
                .expect_err("path outside controller agent-pdfs must be refused");
            assert_eq!(error.code(), BROWSER_FORBIDDEN, "{}", refused.display());
        }
    }

    #[test]
    fn local_agent_never_lists_or_touches_private_tabs() {
        let now = Instant::now();
        let mut state = AuthorityState::default();
        let (id, principal) = paired(&mut state, now);
        grant_target(
            &mut state,
            id,
            "*",
            &[GrantScope::Read, GrantScope::Interact, GrantScope::Eval],
            false,
            now,
        );

        let private_tab = TabFacts {
            browser_id: "priv-1",
            url: ORIGIN,
            is_private: true,
        };
        let private_blank = TabFacts {
            browser_id: "priv-2",
            url: "about:blank",
            is_private: true,
        };
        assert!(!state.may_list_tab(&id, private_tab));
        assert!(!state.may_list_tab(&id, private_blank));
        assert!(state.may_list_tab(
            &id,
            TabFacts {
                browser_id: "pub-1",
                url: ORIGIN,
                is_private: false,
            }
        ));

        for request in [
            click("priv-1"),
            BrowserCliRequest::Snapshot {
                browser_id: "priv-1".into(),
                diff: false,
                selector: None,
                reference: None,
                show_hidden: false,
            },
            BrowserCliRequest::TabLease {
                browser_id: "priv-1".into(),
                action: "acquire".into(),
                lease_epoch: None,
            },
        ] {
            let authorization = {
                let ctx = PolicyContext {
                    controllers: &state,
                    platform: Platform::MacOs,
                };
                authorize_cli(&Caller::Principal(principal.clone()), &request, &ctx).unwrap()
            };
            let err = state
                .enforce(&principal, &authorization, Some(private_tab), now)
                .expect_err("private tab must be refused for local agent");
            assert_eq!(err.code(), BROWSER_FORBIDDEN);
        }
    }
}
