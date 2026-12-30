//! Reference-chat history acquisition, paging and generation (plan task 3).
//!
//! Ported from `devswha/herdr-web-ui` @ `54e5a1f67090cb09552d182e7e30dd0ecc314918`
//! (MIT, see `docs/chat/HERDR_LICENSE`). Upstream anchors, read at the pinned revision:
//!
//! | Upstream | What this module ports |
//! |---|---|
//! | `server/conversation.ts` (`turnStarts`, `opensTurn`, `history_id`, `pageBefore`, `newestPage`, `historyChain`/`liveChain`) | the pager: how one page of a store is cut, and what a cursor names |
//! | `server/conversation.ts` session discovery, `server/omo.ts`, `server/pi.ts`, `server/gjc-runtime.ts` | the exact-owner rules: a reader-identified session id, the agent's own session id, or a cwd this pane owns alone |
//! | `src/lib/api.ts` ETag/`version` cache, `ChatView.tsx` identity reset | the `generation` fence, so a response whose answer could have changed is never painted |
//!
//! Frozen contract: `docs/chat/herdr-port-contract.md` sections 4 and 6. This module owns the
//! byte-level page machinery the contract names (`ReferenceHistoryPage`, `ReferenceHistoryCursor`)
//! and nothing else: it declares no shared type, registers no route and edits no sibling lane.
//!
//! ## What "exact owner" means here
//!
//! A page is served for one target — owning host + backend session + daemon incarnation +
//! provider/native session identity where the reader identified one — and the resolution below
//! either binds that target's own store or refuses. It never picks a file by recency:
//!
//! * An identity-exact hit ([`crate::agent_transcript::transcript_path_for_session`] over the
//!   provider session id, the agent's own session id, or the backend session id) is bound.
//! * The cwd is used **only** when no other live session shares it and it holds exactly one
//!   candidate. A shared cwd, or several candidates, is `CONTROL_CONFLICT` — "the newest file in
//!   this directory" is how one pane would show another pane's conversation, which IS-02 forbids.
//! * A reader-identified session with nothing written yet is `notStarted` (a conversation with
//!   zero turns, not a missing one). Nothing identified at all is `NOT_FOUND`.
//! * A registry entry the reference has no reader for is `scrollback`: a legitimate primary
//!   result, labelled as this pane's own output, never an invented conversation.
//!
//! ## Boundaries, recorded rather than silently exceeded
//!
//! * **No provider process is spawned, and no provider RPC is issued.** Acquisition reads the
//!   owning host's own session store, exactly as the reference does; a pane's program is never
//!   asked for its history.
//! * **No root is guessed from the registry label.** The identity-exact lookup uses Ferryx's
//!   existing `.omo` session root ([`crate::agent_transcript`]) and, per reader, the one store
//!   layout measured for that agent ([`reference_history_exact_store`]: Claude's
//!   `~/.claude/projects/*/<id>.jsonl`, Codex's `~/.codex/sessions/Y/M/D/rollout-*-<id>.jsonl`,
//!   …), built from the session id itself and never picked by recency. `.pi` and `.omp` stores
//!   are still reached through the absolute `provider_transcript_path` the provider record
//!   already resolved.
//! * **A store that is not a line stream is paged as a projection.** Cline's whole-document JSON,
//!   OpenCode's SQLite rows and Cursor's SQLite blob tree are read whole and projected to one JSON
//!   line per message ([`ReferenceHistoryLocation::Rows`] for a session inside a shared database);
//!   cursors then name offsets in that projection.
//! * **A page is cut at turn boundaries**, so it never splits a turn. `limit` counts boundaries —
//!   each boundary opens a human turn, and the page carries that turn and everything that followed
//!   it up to the next boundary — so a page may hold more turns than `limit` (a tool result, a
//!   background-task wake, a notice or a compaction are turns no boundary opens). This mirrors the
//!   pinned reader, whose `turnStarts` are exactly the lines `opensTurn` accepts.
//! * **pi's stream is its projected active branch**, not its raw bytes: the store is an entry tree
//!   and `/tree` leaves entries a page can no longer reach. A tree the reader cannot project is
//!   disclosed as same-pane output ([`super::history_pi::PI_BRANCH_UNREADABLE`]), never approximated.
//! * **A cursor is never re-anchored.** One minted against another stream, past the stream's end
//!   (a rotation/truncation) or below the readable window is refused with `TARGET_EXPIRED`.
//! * **`generation` is computed over the whole stream, never the page**, so pagination cannot
//!   rotate it; an append cannot either; a prefix rewrite, a truncation, a head removal or a
//!   provider change can. That is the fence task 4 discards a late response with.

use std::collections::HashMap;
use std::ffi::OsString;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use sha2::{Digest, Sha256};

use ferryx_foundation::scoped_contracts::{CanonicalProvider, ScopeError, ScopeErrorCode};
use ferryx_terminal::spawn_env::AccountHomeEnv;

use super::types::{
    ReferenceHistoryAvailability, ReferenceHistoryCursor, ReferenceHistoryPage,
    ReferenceHistorySource, ReferenceNativeHistoryKind, ReferencePart, ReferenceTargetRef,
    ReferenceTextPhase, ReferenceToolStatus, ReferenceTurn, ReferenceTurnRole,
    REFERENCE_SCROLLBACK_DISCLOSURE,
};

/// The page size a caller gets when it names none (the reference's own default window).
pub const REFERENCE_HISTORY_DEFAULT_LIMIT: usize = 200;

/// The largest page a caller may ask for. A transcript is megabytes and the client polls, so an
/// unbounded page would put the whole store on the wire on every refresh.
pub const REFERENCE_HISTORY_MAX_LIMIT: usize = 1000;

/// How many bytes of a linear store a reader may hold at once. A real transcript measured 11 MB
/// over 3730 lines, so the newest window is read and the partial first line is dropped rather than
/// handing the parser a torn record. Mirrors the ceiling `server.rs` clamps its own read to.
pub const REFERENCE_HISTORY_MAX_BYTES: usize = 4 * 1024 * 1024;

/// How many bytes of a pi session file may be read. pi's branch cannot be projected from a tail
/// window — the entry tree links by id, so the whole file is needed — and this is the same cap the
/// pi lane refuses a branch past ([`super::history_pi::PI_MAX_BRANCH_BYTES`]).
pub const REFERENCE_HISTORY_MAX_PI_BYTES: usize = super::history_pi::PI_MAX_BRANCH_BYTES;

/// How many bytes of a pi session file may be read over a raw SSH fallback.
///
/// Smaller than the 64 MiB local disk [`REFERENCE_HISTORY_MAX_PI_BYTES`] cap so a raw SSH read
/// never pulls tens of megabytes over an interactive SSH pipe; larger pi transcripts require
/// pairing the host with `ferryx-cli` for daemon-backed history forwarding.
pub const REMOTE_SSH_MAX_PI_BYTES: usize = REFERENCE_HISTORY_MAX_BYTES;

/// The disclosure a page carries when its store exists but cannot be projected as a conversation.
pub const REFERENCE_HISTORY_UNREADABLE_REASON: &str =
    "the session store could not be read as a conversation";

fn history_error(code: ScopeErrorCode, message: impl Into<String>) -> ScopeError {
    ScopeError {
        code,
        message: message.into(),
        // A read is idempotent: retrying it cannot duplicate anything, but a refusal is a refusal.
        retryable: false,
        details: serde_json::Value::Null,
    }
}

/// Everything the acquisition layer needs to bind a page to exactly one owner.
///
/// The provider/native session identity is **not** duplicated here: it is
/// [`ReferenceTargetRef::provider_session_id`], so the target the route authorized and the target
/// the store was resolved for are the same value by construction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReferenceHistoryIdentity {
    /// The authorized target: owning host + backend session + daemon incarnation.
    pub target: ReferenceTargetRef,
    /// The registry entry the pane runs, as the inventory publishes it (`omo`, `codex`, `pi`, …).
    /// This is the only label→reader mapping the contract allows
    /// ([`ReferenceNativeHistoryKind::from_registry_id`]), never a terminal title.
    pub registry_id: String,
    /// The pane's cwd, when the daemon knows it. Used only for the cwd-unique fallback.
    pub cwd: Option<String>,
    /// An absolute transcript path the provider record already resolved on the owning host.
    pub provider_transcript_path: Option<PathBuf>,
    /// The agent's own session id for this pane, when the daemon knows it (a handover daemon
    /// knows no agent's conversation until that agent next changes state).
    pub agent_session_id: Option<String>,
    /// The owning host's `describe_session` running bit: the backend session is alive and its
    /// agent process is still running. Absent or unknown stays false, so a tail read after
    /// exit, crash, or restart cannot invent `running`.
    pub agent_running: bool,
}

impl ReferenceHistoryIdentity {
    /// An identity with only a target and a registry label.
    pub fn new(target: ReferenceTargetRef, registry_id: impl Into<String>) -> Self {
        Self {
            target,
            registry_id: registry_id.into(),
            cwd: None,
            provider_transcript_path: None,
            agent_session_id: None,
            agent_running: false,
        }
    }

    /// The identity of a pane whose cwd the daemon knows.
    pub fn with_cwd(mut self, cwd: impl Into<String>) -> Self {
        self.cwd = Some(cwd.into());
        self
    }

    /// The identity of a pane whose provider record resolved an absolute transcript path.
    pub fn with_provider_transcript_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.provider_transcript_path = Some(path.into());
        self
    }

    /// The identity of a pane whose agent session id the daemon knows.
    pub fn with_agent_session_id(mut self, session_id: impl Into<String>) -> Self {
        self.agent_session_id = Some(session_id.into());
        self
    }

    /// Record that the owning host verified this backend session's agent process is running.
    pub fn with_agent_running(mut self, running: bool) -> Self {
        self.agent_running = running;
        self
    }

    /// The provider/native session identity, where the reader identified one.
    pub fn provider_session_id(&self) -> Option<&str> {
        self.target
            .provider_session_id
            .as_deref()
            .filter(|id| !id.trim().is_empty())
    }

    /// The reader this pane's registry entry maps to.
    pub fn native_kind(&self) -> ReferenceNativeHistoryKind {
        ReferenceNativeHistoryKind::from_registry_id(&self.registry_id)
    }

    /// The session ids that identify this pane's store exactly, most specific first.
    ///
    /// The provider session identity leads (it is what the reader identified), then the agent's
    /// own session id, then the backend session id — which is the agent session id in the common
    /// case and is why the existing reader looks it up too. The backend id is only a stand-in: it
    /// is used when neither the provider nor the agent session is known (a known, unwritten
    /// session must never bind an older session's store), and only for the `.omo` reader, the
    /// only store that lives under the root the lookup searches.
    fn exact_session_ids(&self) -> Vec<&str> {
        let mut ids: Vec<&str> = Vec::new();
        if let Some(id) = self.provider_session_id() {
            ids.push(id);
        }
        if let Some(id) = self
            .agent_session_id
            .as_deref()
            .filter(|id| !id.trim().is_empty())
        {
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
        if ids.is_empty() && self.native_kind() == ReferenceNativeHistoryKind::Omo {
            ids.push(self.target.target.backend_session_id.as_str());
        }
        ids
    }
}

/// Another live session on the same host, as far as ownership of a cwd goes.
///
/// Only the session id and the cwd are needed: whether a cwd belongs to one pane or several is
/// decided by the live sessions that share it, not by which transcript is newest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReferenceHistorySibling {
    pub session_id: String,
    pub cwd: Option<String>,
}

impl ReferenceHistorySibling {
    /// A live session that may or may not share a cwd with the pane being resolved.
    pub fn new(session_id: impl Into<String>, cwd: Option<String>) -> Self {
        Self {
            session_id: session_id.into(),
            cwd,
        }
    }
}

/// Where the resolved stream's bytes are, or why there are none.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReferenceHistoryLocation {
    /// A store on the owning host that this reader may read.
    File(PathBuf),
    /// No native reader: the pane's own output is the conversation (task 6 supplies it).
    Scrollback,
    /// A reader-identified session the agent has not written a turn to yet.
    NotStarted,
    /// One session's rows inside a SQLite store other sessions share (OpenCode's
    /// `opencode.db`, a Crush project's `crush.db`). It is read as a projection, never as bytes.
    Rows { store: PathBuf, session_id: String },
}

/// The store one target's page is served from, and the identity a cursor is minted against.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReferenceHistoryStream {
    /// The reader family the page is labelled with.
    pub source: ReferenceHistorySource,
    /// The reader this stream belongs to. `Unavailable` means there is no native stream at all.
    pub kind: ReferenceNativeHistoryKind,
    /// How honestly the page's turns are sourced.
    pub availability: ReferenceHistoryAvailability,
    /// Identity of this transcript stream: what a cursor names, and what a foreign cursor is
    /// refused against. Opaque — it never carries an absolute path to the client.
    pub stream_id: String,
    /// Where the bytes are.
    pub location: ReferenceHistoryLocation,
    /// The disclosure the page carries when `availability` is not `native`.
    pub unavailable_reason: Option<String>,
    /// The exact target this stream was resolved for. Every later read is checked against it, so a
    /// page cannot be served for a target the stream does not belong to.
    pub owner: ReferenceTargetRef,
}

impl ReferenceHistoryStream {
    /// Is this an exact native transcript?
    pub fn is_native(&self) -> bool {
        self.availability == ReferenceHistoryAvailability::Native
    }

    /// The file this stream reads, when it has one.
    pub fn file_path(&self) -> Option<&Path> {
        match &self.location {
            ReferenceHistoryLocation::File(path) => Some(path.as_path()),
            _ => None,
        }
    }
}

/// The source a reader family labels its pages with.
pub fn reference_history_source_for_kind(
    kind: ReferenceNativeHistoryKind,
) -> ReferenceHistorySource {
    match kind {
        ReferenceNativeHistoryKind::Claude => ReferenceHistorySource::ClaudeTranscript,
        ReferenceNativeHistoryKind::Codex => ReferenceHistorySource::CodexTranscript,
        ReferenceNativeHistoryKind::Omp => ReferenceHistorySource::OmpTranscript,
        ReferenceNativeHistoryKind::Omo => ReferenceHistorySource::OmoTranscript,
        ReferenceNativeHistoryKind::Gjc => ReferenceHistorySource::GjcTranscript,
        ReferenceNativeHistoryKind::Pi => ReferenceHistorySource::PiTranscript,
        ReferenceNativeHistoryKind::Copilot => ReferenceHistorySource::CopilotTranscript,
        ReferenceNativeHistoryKind::Antigravity => ReferenceHistorySource::AntigravityTranscript,
        ReferenceNativeHistoryKind::Kimi => ReferenceHistorySource::KimiTranscript,
        ReferenceNativeHistoryKind::Grok => ReferenceHistorySource::GrokTranscript,
        ReferenceNativeHistoryKind::Cline => ReferenceHistorySource::ClineTranscript,
        ReferenceNativeHistoryKind::Opencode => ReferenceHistorySource::OpencodeTranscript,
        ReferenceNativeHistoryKind::Cursor => ReferenceHistorySource::CursorTranscript,
        ReferenceNativeHistoryKind::Crush => ReferenceHistorySource::CrushTranscript,
        ReferenceNativeHistoryKind::Unavailable => ReferenceHistorySource::Scrollback,
    }
}

/// The canonical provider whose store root a reader family reads.
///
/// `Unavailable` has no store and so no provider. Every other reader maps one-to-one, which is
/// what lets the remote readers take their root from the same resolver the history dialog uses.
fn reference_history_provider(kind: ReferenceNativeHistoryKind) -> Option<CanonicalProvider> {
    match kind {
        ReferenceNativeHistoryKind::Claude => Some(CanonicalProvider::Claude),
        ReferenceNativeHistoryKind::Codex => Some(CanonicalProvider::Codex),
        ReferenceNativeHistoryKind::Omp => Some(CanonicalProvider::Omp),
        ReferenceNativeHistoryKind::Omo => Some(CanonicalProvider::Omo),
        ReferenceNativeHistoryKind::Gjc => Some(CanonicalProvider::Gjc),
        ReferenceNativeHistoryKind::Pi => Some(CanonicalProvider::Pi),
        ReferenceNativeHistoryKind::Copilot => Some(CanonicalProvider::Copilot),
        ReferenceNativeHistoryKind::Antigravity => Some(CanonicalProvider::Antigravity),
        ReferenceNativeHistoryKind::Kimi => Some(CanonicalProvider::Kimi),
        ReferenceNativeHistoryKind::Grok => Some(CanonicalProvider::Grok),
        ReferenceNativeHistoryKind::Cline => Some(CanonicalProvider::Cline),
        ReferenceNativeHistoryKind::Opencode => Some(CanonicalProvider::Opencode),
        ReferenceNativeHistoryKind::Cursor => Some(CanonicalProvider::Cursor),
        ReferenceNativeHistoryKind::Crush => Some(CanonicalProvider::Crush),
        ReferenceNativeHistoryKind::Unavailable => None,
    }
}

/// One reader's store root, resolved through
/// [`ferryx_scope::agent_discovery::history_root_for`] — the same resolver the history dialog uses, so
/// an evidenced env override (`CODEX_HOME`, `GROK_HOME`, `CRUSH_GLOBAL_DATA`, …) moves the remote
/// readers too. Only the root moves: the layout below it stays each agent's measured one.
fn reference_history_root(
    home: &Path,
    kind: ReferenceNativeHistoryKind,
    get_env: &dyn Fn(&str) -> Option<OsString>,
) -> Option<PathBuf> {
    reference_history_provider(kind)
        .map(|provider| ferryx_scope::agent_discovery::history_root_for(home, provider, get_env))
}

/// The store-root environment of a session that recorded an agent account: that account's managed
/// home answers its provider's root key (`CLAUDE_CONFIG_DIR` / `CODEX_HOME`); every other key, and
/// every key when no account was recorded, falls through to `get_env`.
#[cfg_attr(not(test), allow(dead_code))]
pub fn account_scoped_env<'a>(
    account_home: Option<&'a AccountHomeEnv>,
    get_env: &'a dyn Fn(&str) -> Option<OsString>,
) -> impl Fn(&str) -> Option<OsString> + 'a {
    move |key: &str| {
        let overridden = match account_home {
            Some(AccountHomeEnv::Claude(path)) if key == "CLAUDE_CONFIG_DIR" => Some(path),
            Some(AccountHomeEnv::Codex(path)) if key == "CODEX_HOME" => Some(path),
            _ => None,
        };
        overridden
            .map(|path| path.as_os_str().to_owned())
            .or_else(|| get_env(key))
    }
}

/// The managed home of the account a session recorded, resolved by opaque id through the daemon's
/// account store; `None` for no account, an unknown or malformed id, or a home not created yet.
/// Blocking: reads the store.
#[cfg_attr(not(test), allow(dead_code))]
pub fn recorded_account_home(account_id: Option<&str>) -> Option<AccountHomeEnv> {
    ferryx_agent_accounts::AgentAccountStore::from_env()
        .ok()?
        .existing_account_home(account_id?)
        .ok()
        .flatten()
}

/// [`resolve_reference_history_stream_with_env`] for a session launched under a named account: its
/// Claude/Codex store root is that account's managed home rather than the default one.
#[cfg_attr(not(test), allow(dead_code))]
pub fn resolve_reference_history_stream_for_account(
    home: &Path,
    identity: &ReferenceHistoryIdentity,
    siblings: &[ReferenceHistorySibling],
    account_home: Option<&AccountHomeEnv>,
    get_env: &dyn Fn(&str) -> Option<OsString>,
) -> Result<ReferenceHistoryStream, ScopeError> {
    let env = account_scoped_env(account_home, get_env);
    resolve_reference_history_stream_with_env(home, identity, siblings, &env)
}

/// The opaque identity of one target's stream: the target tuple, the reader, and the store.
///
/// The store's path is hashed, never carried: a cursor is client-visible and an absolute owning
/// host path must not cross the wire. A different store (a rotation, a re-resolution to another
/// file) mints a different identity, so a cursor from the old one is refused rather than
/// re-anchored onto the new one.
pub fn reference_history_stream_id(
    identity: &ReferenceHistoryIdentity,
    kind: ReferenceNativeHistoryKind,
    store: Option<&Path>,
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(identity.target.target.host_id.as_bytes());
    hasher.update(b"|");
    hasher.update(identity.target.target.owner_id.as_bytes());
    hasher.update(b"|");
    hasher.update(identity.target.target.epoch.0.to_string().as_bytes());
    hasher.update(b"|");
    hasher.update(identity.target.target.backend_session_id.as_bytes());
    hasher.update(b"|");
    hasher.update(kind.as_str().as_bytes());
    if let Some(provider) = identity.provider_session_id() {
        hasher.update(b"|p:");
        hasher.update(provider.as_bytes());
    }
    if let Some(store) = store {
        hasher.update(b"|s:");
        hasher.update(store.to_string_lossy().as_bytes());
    }
    let digest = format!("{:x}", hasher.finalize());
    format!("{}:{}", kind.as_str(), &digest[..16])
}

/// Resolve the store one target's page must be read from.
///
/// Returns the stream to read, or a typed refusal — never a different session's file:
///
/// * `FORBIDDEN` — the target names a provider session that is not a session id, or names an
///   absolute transcript path that is not that session's store, or is not a usable path at all.
/// * `CONTROL_CONFLICT` — the pane's cwd is shared by another live session, or holds more than one
///   candidate store, so no reader can say which one is this pane's.
/// * `NOT_FOUND` — nothing identifies a store for this pane at all.
/// * `UNAUTHORIZED` — the target names no backend session.
///
/// Store roots are resolved against this process's environment; see
/// [`resolve_reference_history_stream_with_env`].
pub fn resolve_reference_history_stream(
    home: &Path,
    identity: &ReferenceHistoryIdentity,
    siblings: &[ReferenceHistorySibling],
) -> Result<ReferenceHistoryStream, ScopeError> {
    // Root overrides describe this user's own stores, so they apply only when `home` is this
    // process's home; an explicitly different home (a test home, an alternate history home) is
    // read as given rather than redirected by the caller's environment.
    if ferryx_foundation::runtime_paths::home_dir().as_deref() == Some(home) {
        resolve_reference_history_stream_with_env(home, identity, siblings, &|key| {
            std::env::var_os(key)
        })
    } else {
        resolve_reference_history_stream_with_env(home, identity, siblings, &|_| None)
    }
}

/// [`resolve_reference_history_stream`] against a named environment, so a test can state an
/// override without mutating the process's own.
pub fn resolve_reference_history_stream_with_env(
    home: &Path,
    identity: &ReferenceHistoryIdentity,
    siblings: &[ReferenceHistorySibling],
    get_env: &dyn Fn(&str) -> Option<OsString>,
) -> Result<ReferenceHistoryStream, ScopeError> {
    let kind = identity.native_kind();
    let owner = identity.target.clone();

    // A registry entry the reference has no reader for is same-pane output, disclosed as such.
    // It is a legitimate primary result, never a failure and never an invented conversation.
    if !kind.is_native() {
        return Ok(ReferenceHistoryStream {
            source: ReferenceHistorySource::Scrollback,
            kind,
            availability: ReferenceHistoryAvailability::Scrollback,
            stream_id: reference_history_stream_id(identity, kind, None),
            location: ReferenceHistoryLocation::Scrollback,
            unavailable_reason: Some(format!(
                "`{}` has no native transcript reader in the reference; showing this pane's own output",
                identity.registry_id.trim()
            )),
            owner,
        });
    }

    validate_reference_identity(identity)?;

    // 1. The absolute path the provider record already resolved. It is authoritative: if it names
    //    a file, that file is this session's store; if it names nothing, the session is unwritten
    //    and no other file may be substituted for it.
    //    A shared database (OpenCode's, Crush's) holds every session, so a path to it identifies
    //    none.
    let named = identity.provider_transcript_path.as_deref().filter(|_| {
        !matches!(
            kind,
            ReferenceNativeHistoryKind::Opencode | ReferenceNativeHistoryKind::Crush
        )
    });
    if let Some(path) = named {
        if path.is_file() {
            verify_named_transcript_identity(identity, path)?;
            return Ok(native_stream(identity, kind, path));
        }
        if identity.provider_session_id().is_some() {
            return Ok(not_started_stream(identity, kind));
        }
    }

    // 2-4. Identity-exact lookups: the reader's own store layout first, then the `.omo` root the
    //      omo-shaped readers (and a claude/codex pane run by OmO) share.
    for session_id in identity.exact_session_ids() {
        if let Some(location) = reference_history_exact_store(home, kind, session_id, get_env)? {
            return Ok(located_stream(identity, kind, location));
        }
        if !reads_omo_root(kind) {
            continue;
        }
        if let Some(path) = crate::agent_transcript::transcript_path_for_session_with_cwd(
            home,
            session_id,
            identity.cwd.as_deref(),
        ) {
            return Ok(native_stream(identity, kind, &path));
        }
    }

    // A reader-identified session with nothing written yet is a conversation with zero turns,
    // which is a different answer from "this pane has no store at all". It is answered before the
    // cwd fallback: a known session must never be bound to another (older) session's file.
    if identity.provider_session_id().is_some()
        || identity.agent_session_id.is_some()
        || identity.provider_transcript_path.is_some()
    {
        return Ok(not_started_stream(identity, kind));
    }

    // 5. The cwd, only when nothing identifies the session, this pane owns the cwd alone, it
    //    holds exactly one candidate, and the candidate store is this reader's (`.omo`) store.
    // omp and gjc keep their stores elsewhere, so an `.omo` file in the cwd is never theirs.
    let reads_omo_store = kind == ReferenceNativeHistoryKind::Omo;
    if let Some(cwd) = identity
        .cwd
        .as_deref()
        .filter(|cwd| reads_omo_store && !cwd.trim().is_empty())
    {
        let backend = identity.target.target.backend_session_id.as_str();
        if let Some(other) = siblings
            .iter()
            .find(|sibling| sibling.session_id != backend && sibling.cwd.as_deref() == Some(cwd))
        {
            return Err(history_error(
                ScopeErrorCode::ControlConflict,
                format!(
                    "another live session (`{}`) shares this pane's cwd; refusing to pick a \
                     transcript for it",
                    other.session_id
                ),
            ));
        }
        let candidates = reference_history_cwd_candidates(home, cwd, get_env);
        match candidates.len() {
            0 => {}
            1 => return Ok(native_stream(identity, kind, &candidates[0])),
            count => {
                return Err(history_error(
                    ScopeErrorCode::ControlConflict,
                    format!(
                        "{count} transcripts exist in this pane's cwd and none matches its \
                         identity; the owner is ambiguous"
                    ),
                ))
            }
        }
    }

    Err(history_error(
        ScopeErrorCode::NotFound,
        format!(
            "nothing identifies a `{}` transcript for this session",
            identity.registry_id.trim()
        ),
    ))
}

/// Refuse a stream that does not belong to the target being served.
///
/// Every read runs this before it touches bytes: a page must not be served for a target the
/// stream was not resolved for, and a daemon incarnation change invalidates the resolution rather
/// than silently re-binding it.
pub fn ensure_reference_history_owner(
    stream: &ReferenceHistoryStream,
    identity: &ReferenceHistoryIdentity,
) -> Result<(), ScopeError> {
    let owner = &stream.owner.target;
    let requested = &identity.target.target;
    if owner.host_id != requested.host_id
        || owner.owner_id != requested.owner_id
        || owner.epoch != requested.epoch
        || owner.backend_session_id != requested.backend_session_id
    {
        return Err(history_error(
            ScopeErrorCode::TargetExpired,
            format!(
                "this stream was resolved for backend session `{}` at epoch {} on host `{}`",
                owner.backend_session_id, owner.epoch.0, owner.host_id
            ),
        ));
    }
    if stream.owner.provider_session_id != identity.target.provider_session_id {
        return Err(history_error(
            ScopeErrorCode::Forbidden,
            "this stream was resolved for another provider session",
        ));
    }
    if stream.kind != identity.native_kind() {
        return Err(history_error(
            ScopeErrorCode::Forbidden,
            format!(
                "this stream was resolved for the `{}` reader",
                stream.kind.as_str()
            ),
        ));
    }
    Ok(())
}

fn validate_reference_identity(identity: &ReferenceHistoryIdentity) -> Result<(), ScopeError> {
    if identity.target.target.backend_session_id.trim().is_empty() {
        return Err(history_error(
            ScopeErrorCode::Unauthorized,
            "the target names no backend session",
        ));
    }
    if let Some(provider) = identity.target.provider_session_id.as_deref() {
        if !crate::agent_transcript::is_valid_session_id(provider) {
            return Err(history_error(
                ScopeErrorCode::Forbidden,
                format!("`{provider}` is not a provider session id"),
            ));
        }
    }
    if let Some(agent) = identity.agent_session_id.as_deref() {
        if !crate::agent_transcript::is_valid_session_id(agent) {
            return Err(history_error(
                ScopeErrorCode::Forbidden,
                format!("`{agent}` is not an agent session id"),
            ));
        }
    }
    if let Some(path) = identity.provider_transcript_path.as_deref() {
        if !path.is_absolute() || path.components().any(|part| part.as_os_str() == "..") {
            return Err(history_error(
                ScopeErrorCode::Forbidden,
                "the named transcript path is not a usable absolute path",
            ));
        }
    }
    Ok(())
}

/// A named transcript must be the target's own store.
///
/// The provider record is authoritative about *where* a store is, but not about *whose* it is:
/// a path whose file name encodes another session's id is a wrong identity, and serving it would
/// show one pane another session's conversation.
fn verify_named_transcript_identity(
    identity: &ReferenceHistoryIdentity,
    path: &Path,
) -> Result<(), ScopeError> {
    let Some(provider) = identity.provider_session_id() else {
        return Ok(());
    };
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return Err(history_error(
            ScopeErrorCode::Forbidden,
            "the named transcript has no file name to check its identity against",
        ));
    };
    let expected = format!("{provider}.jsonl");
    // Stores kept in a directory per session name the session by that directory, not the file.
    let in_session_dir = reference_history_store_is_per_session_dir(identity.native_kind())
        && path.components().any(|part| part.as_os_str() == provider);
    if !name.ends_with(&expected) && !in_session_dir {
        return Err(history_error(
            ScopeErrorCode::Forbidden,
            format!("`{name}` is not the store of provider session `{provider}`"),
        ));
    }
    Ok(())
}

fn native_stream(
    identity: &ReferenceHistoryIdentity,
    kind: ReferenceNativeHistoryKind,
    path: &Path,
) -> ReferenceHistoryStream {
    located_stream(
        identity,
        kind,
        ReferenceHistoryLocation::File(path.to_path_buf()),
    )
}

/// The stream of a store that lives on a paired SSH host, named by its path THERE.
///
/// The path only names the stream (its identity and cursor domain); the caller reads the bytes
/// over SSH and pages them with [`reference_history_page_from_window`], never from this host.
pub fn remote_reference_history_stream(
    identity: &ReferenceHistoryIdentity,
    remote_path: &str,
) -> ReferenceHistoryStream {
    native_stream(identity, identity.native_kind(), Path::new(remote_path))
}

/// Same-pane output for a paired-host session whose store cannot be read from here.
pub fn remote_reference_scrollback_stream(
    identity: &ReferenceHistoryIdentity,
    reason: impl Into<String>,
) -> ReferenceHistoryStream {
    let kind = identity.native_kind();
    ReferenceHistoryStream {
        source: ReferenceHistorySource::Scrollback,
        kind,
        availability: ReferenceHistoryAvailability::Scrollback,
        stream_id: reference_history_stream_id(identity, kind, None),
        location: ReferenceHistoryLocation::Scrollback,
        unavailable_reason: Some(reason.into()),
        owner: identity.target.clone(),
    }
}

/// How a paired-host store for a given reader can be acquired over raw SSH when daemon
/// forwarding is not active.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteSshHistoryReadMode {
    /// No native reader exists for this kind.
    Unavailable,
    /// Line-oriented store whose newest window can be streamed via `tail -c`.
    TailReadable,
    /// Entry-tree store (`pi`) that requires a bounded full-file read (`cat`, never `tail -c`).
    BoundedFullFile,
    /// Database or projected store (`crush`, `cline`, `opencode`, `cursor`) that cannot be
    /// streamed over raw SSH and requires `ferryx-cli` daemon forwarding.
    RequiresDaemonForwarding,
}

/// Classify how a paired-host store of this reader can be read over raw SSH.
pub fn remote_ssh_history_read_mode(kind: ReferenceNativeHistoryKind) -> RemoteSshHistoryReadMode {
    if !kind.is_native() {
        RemoteSshHistoryReadMode::Unavailable
    } else if kind == ReferenceNativeHistoryKind::Pi {
        RemoteSshHistoryReadMode::BoundedFullFile
    } else if kind == ReferenceNativeHistoryKind::Crush || reference_history_kind_is_projected(kind)
    {
        RemoteSshHistoryReadMode::RequiresDaemonForwarding
    } else {
        RemoteSshHistoryReadMode::TailReadable
    }
}

/// Can a paired-host store of this reader be paged from a byte tail read over SSH?
///
/// Line-oriented stores only: pi needs a bounded full-file read of its entry tree, and the
/// projected and SQLite stores are not byte streams.
pub fn remote_reference_history_kind_is_tail_readable(kind: ReferenceNativeHistoryKind) -> bool {
    matches!(
        remote_ssh_history_read_mode(kind),
        RemoteSshHistoryReadMode::TailReadable
    )
}

/// Guard a bounded full-file raw SSH transcript read (`pi`) before parsing.
///
/// Checks the remote-safe size budget first (since the remote shell skips `cat` when over budget),
/// then requires the received byte count to match the reported file size so truncated reads or
/// concurrent appends never feed a torn entry tree to the parser.
pub fn validate_remote_bounded_full_file_read(
    true_bytes: usize,
    body_len: usize,
    budget: usize,
) -> Result<(), &'static str> {
    if true_bytes > budget {
        return Err(
            "this pi transcript on the paired host exceeds the remote read limit; pair the host with ferryx-cli for full history",
        );
    }
    if body_len != true_bytes {
        return Err("the paired host's transcript read was incomplete");
    }
    Ok(())
}

/// Does this reader keep its store under the `.omo` session root on the owning host?
pub fn remote_reference_history_reads_omo_root(kind: ReferenceNativeHistoryKind) -> bool {
    reads_omo_root(kind)
}

fn located_stream(
    identity: &ReferenceHistoryIdentity,
    kind: ReferenceNativeHistoryKind,
    location: ReferenceHistoryLocation,
) -> ReferenceHistoryStream {
    // A session inside a shared store is named by the store and the session together, so two
    // sessions of one database never share a stream identity.
    let store = match &location {
        ReferenceHistoryLocation::File(path) => Some(path.clone()),
        ReferenceHistoryLocation::Rows { store, session_id } => Some(store.join(session_id)),
        _ => None,
    };
    ReferenceHistoryStream {
        source: reference_history_source_for_kind(kind),
        kind,
        availability: ReferenceHistoryAvailability::Native,
        stream_id: reference_history_stream_id(identity, kind, store.as_deref()),
        location,
        unavailable_reason: None,
        owner: identity.target.clone(),
    }
}

/// Do this reader's stores live under the `.omo` session root `transcript_path_for_session`
/// searches? The omo-shaped readers do, and a claude/codex pane run by OmO keeps its store there;
/// the other readers' stores never do.
fn reads_omo_root(kind: ReferenceNativeHistoryKind) -> bool {
    matches!(
        kind,
        ReferenceNativeHistoryKind::Claude
            | ReferenceNativeHistoryKind::Codex
            | ReferenceNativeHistoryKind::Omo
            | ReferenceNativeHistoryKind::Omp
            | ReferenceNativeHistoryKind::Gjc
            | ReferenceNativeHistoryKind::Pi
    )
}

/// Does this reader keep one directory per session, named by the session id?
fn reference_history_store_is_per_session_dir(kind: ReferenceNativeHistoryKind) -> bool {
    matches!(
        kind,
        ReferenceNativeHistoryKind::Antigravity
            | ReferenceNativeHistoryKind::Kimi
            | ReferenceNativeHistoryKind::Grok
            | ReferenceNativeHistoryKind::Cline
            | ReferenceNativeHistoryKind::Cursor
    )
}

/// Is this reader's stream a projection of a store that is not a line stream?
fn reference_history_kind_is_projected(kind: ReferenceNativeHistoryKind) -> bool {
    matches!(
        kind,
        ReferenceNativeHistoryKind::Cline
            | ReferenceNativeHistoryKind::Opencode
            | ReferenceNativeHistoryKind::Cursor
    )
}

/// The exact store one reader keeps for one session id on the owning host.
///
/// Every arm builds the path from the id and the layout measured for that agent
/// (`.omo-parity/facts`); none lists a folder by recency. Where one level of the layout encodes
/// the cwd (Claude's project slug, Kimi's and Cursor's cwd hash, Grok's url-encoded cwd), that
/// level is searched for the file or directory the id names exactly, which is the same answer as
/// recomputing the encoding without depending on how the agent spelled the cwd. Two hits for one
/// id is an ambiguous owner and is refused. `None` means this reader has no store for the id yet
/// (or keeps it under the `.omo` root, which the caller searches).
fn reference_history_exact_store(
    home: &Path,
    kind: ReferenceNativeHistoryKind,
    session_id: &str,
    get_env: &dyn Fn(&str) -> Option<OsString>,
) -> Result<Option<ReferenceHistoryLocation>, ScopeError> {
    // The root is whatever the shared resolver says it is; only the layout below it is this
    // reader's own. A kind with no store root (`Unavailable`) has no store for any id.
    let Some(root) = reference_history_root(home, kind, get_env) else {
        return Ok(None);
    };
    let candidates: Vec<PathBuf> = match kind {
        ReferenceNativeHistoryKind::Claude => {
            under_each_dir(&root, |dir| dir.join(format!("{session_id}.jsonl")))
        }
        ReferenceNativeHistoryKind::Codex => codex_rollouts(&root, session_id),
        ReferenceNativeHistoryKind::Copilot => existing(root.join(format!("{session_id}.jsonl"))),
        ReferenceNativeHistoryKind::Antigravity => existing(
            root.join("brain")
                .join(session_id)
                .join(".system_generated")
                .join("logs")
                .join("transcript_full.jsonl"),
        ),
        ReferenceNativeHistoryKind::Kimi => {
            under_each_dir(&root, |dir| dir.join(session_id).join("wire.jsonl"))
        }
        ReferenceNativeHistoryKind::Grok => {
            under_each_dir(&root, |dir| dir.join(session_id).join("updates.jsonl"))
        }
        ReferenceNativeHistoryKind::Cline => existing(
            root.join(session_id)
                .join(format!("{session_id}.messages.json")),
        ),
        ReferenceNativeHistoryKind::Cursor => {
            under_each_dir(&root, |dir| dir.join(session_id).join("store.db"))
        }
        ReferenceNativeHistoryKind::Opencode => {
            let store = root.join("opencode.db");
            if !store.is_file() {
                return Ok(None);
            }
            let held = super::history_opencode::opencode_store_has_session(&store, session_id)
                .map_err(|error| history_error(ScopeErrorCode::NotFound, error))?;
            return Ok(held.then(|| ReferenceHistoryLocation::Rows {
                store,
                session_id: session_id.to_string(),
            }));
        }
        ReferenceNativeHistoryKind::Crush => {
            // Every project database the index names is asked for this exact UUID; none is
            // picked by recency, and two holding it is an ambiguous owner.
            let mut held = Vec::new();
            for store in super::history_crush::crush_indexed_stores_in(&root) {
                if super::history_crush::crush_store_has_session(&store, session_id)
                    .map_err(|error| history_error(ScopeErrorCode::NotFound, error))?
                {
                    held.push(store);
                }
            }
            return match held.as_slice() {
                [] => Ok(None),
                [store] => Ok(Some(ReferenceHistoryLocation::Rows {
                    store: store.clone(),
                    session_id: session_id.to_string(),
                })),
                many => Err(history_error(
                    ScopeErrorCode::ControlConflict,
                    format!(
                        "{} crush stores name session `{session_id}`; the owner is ambiguous",
                        many.len()
                    ),
                )),
            };
        }
        ReferenceNativeHistoryKind::Omp
        | ReferenceNativeHistoryKind::Omo
        | ReferenceNativeHistoryKind::Gjc
        | ReferenceNativeHistoryKind::Pi
        | ReferenceNativeHistoryKind::Unavailable => Vec::new(),
    };
    match candidates.as_slice() {
        [] => Ok(None),
        [only] => Ok(Some(ReferenceHistoryLocation::File(only.clone()))),
        many => Err(history_error(
            ScopeErrorCode::ControlConflict,
            format!(
                "{} `{}` stores name session `{session_id}`; the owner is ambiguous",
                many.len(),
                kind.as_str()
            ),
        )),
    }
}

fn existing(path: PathBuf) -> Vec<PathBuf> {
    if path.is_file() {
        vec![path]
    } else {
        Vec::new()
    }
}

/// `store(dir)` for every directory directly under `root` where it is a file, sorted.
fn under_each_dir(root: &Path, store: impl Fn(&Path) -> PathBuf) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    let mut found: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|dir| dir.is_dir())
        .map(|dir| store(&dir))
        .filter(|path| path.is_file())
        .collect();
    found.sort();
    found
}

/// Codex's `sessions/YYYY/MM/DD/rollout-<timestamp>-<id>.jsonl` files for exactly this id.
fn codex_rollouts(root: &Path, session_id: &str) -> Vec<PathBuf> {
    let suffix = format!("-{session_id}.jsonl");
    let mut found = Vec::new();
    for year in child_dirs(root) {
        for month in child_dirs(&year) {
            for day in child_dirs(&month) {
                let Ok(entries) = std::fs::read_dir(&day) else {
                    continue;
                };
                found.extend(entries.flatten().map(|entry| entry.path()).filter(|path| {
                    path.is_file()
                        && path
                            .file_name()
                            .and_then(|name| name.to_str())
                            .is_some_and(|name| {
                                name.starts_with("rollout-") && name.ends_with(&suffix)
                            })
                }));
            }
        }
    }
    found.sort();
    found
}

fn child_dirs(root: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(root)
        .map(|entries| {
            entries
                .flatten()
                .map(|entry| entry.path())
                .filter(|path| path.is_dir())
                .collect()
        })
        .unwrap_or_default()
}

fn not_started_stream(
    identity: &ReferenceHistoryIdentity,
    kind: ReferenceNativeHistoryKind,
) -> ReferenceHistoryStream {
    ReferenceHistoryStream {
        source: reference_history_source_for_kind(kind),
        kind,
        availability: ReferenceHistoryAvailability::NotStarted,
        stream_id: reference_history_stream_id(identity, kind, None),
        location: ReferenceHistoryLocation::NotStarted,
        unavailable_reason: Some(
            "the agent holds a session it has not written a turn to yet".to_string(),
        ),
        owner: identity.target.clone(),
    }
}

/// The candidate stores in a cwd's own session folder, in a deterministic order.
///
/// Deliberately **not** ordered by mtime: tool activity is not evidence of pane ownership, and a
/// recency pick is how a pane would show another session's conversation. The caller accepts a
/// single candidate and refuses several.
fn reference_history_cwd_candidates(
    home: &Path,
    cwd: &str,
    get_env: &dyn Fn(&str) -> Option<OsString>,
) -> Vec<PathBuf> {
    let Some(root) = reference_history_root(home, ReferenceNativeHistoryKind::Omo, get_env) else {
        return Vec::new();
    };
    let folder = root.join(super::history_omo::omo_session_folder(cwd));
    let Ok(entries) = std::fs::read_dir(&folder) else {
        return Vec::new();
    };
    let mut candidates: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().and_then(|extension| extension.to_str()) == Some("jsonl"))
        .filter(|path| {
            use std::io::BufRead as _;

            let Ok(file) = File::open(path) else {
                return false;
            };
            // The folder slug is lossy. Only an exact cwd in the session header establishes
            // ownership; bound the header read just like the transcript window read.
            let mut reader = std::io::BufReader::new(file.take(REFERENCE_HISTORY_MAX_BYTES as u64));
            let mut first_line = String::new();
            reader.read_line(&mut first_line).is_ok()
                && super::history_omo::omo_session_header(&first_line, cwd).is_some()
        })
        .collect();
    candidates.sort();
    candidates
}

/// The bytes of one stream, and the stream offset they begin at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReferenceHistoryWindow {
    /// The absolute offset in the stream the bytes begin at. `0` for a whole-store read.
    pub start: u64,
    pub bytes: Vec<u8>,
}

/// Read one bounded window of a store. Synchronous by design: every caller runs it through
/// [`ferryx_foundation::blocking::run_blocking`].
pub fn read_reference_history_window(
    path: &Path,
    kind: ReferenceNativeHistoryKind,
) -> Result<ReferenceHistoryWindow, ScopeError> {
    let metadata = std::fs::metadata(path).map_err(|error| {
        history_error(
            ScopeErrorCode::NotFound,
            format!("{}: {error}", path.display()),
        )
    })?;
    if !metadata.is_file() {
        return Err(history_error(
            ScopeErrorCode::NotFound,
            format!("{} is not a file", path.display()),
        ));
    }
    let length = metadata.len();

    // pi's store is an entry tree: the active branch is the path from the last entry written back
    // to its root, and that path cannot be projected from a tail window. The whole file is read,
    // and a file past the branch cap is refused rather than projected from bytes nobody saw.
    if kind == ReferenceNativeHistoryKind::Pi {
        if length > REFERENCE_HISTORY_MAX_PI_BYTES as u64 {
            return Err(history_error(
                ScopeErrorCode::PayloadTooLarge,
                format!(
                    "{} is {length} bytes, past the {} byte pi read cap",
                    path.display(),
                    REFERENCE_HISTORY_MAX_PI_BYTES
                ),
            ));
        }
        let bytes = std::fs::read(path).map_err(|error| {
            history_error(
                ScopeErrorCode::NotFound,
                format!("{}: {error}", path.display()),
            )
        })?;
        return Ok(ReferenceHistoryWindow { start: 0, bytes });
    }

    let cap = REFERENCE_HISTORY_MAX_BYTES as u64;
    if length <= cap {
        let bytes = std::fs::read(path).map_err(|error| {
            history_error(
                ScopeErrorCode::NotFound,
                format!("{}: {error}", path.display()),
            )
        })?;
        return Ok(ReferenceHistoryWindow { start: 0, bytes });
    }

    // Read one byte before the window too, so a window that begins exactly on a record boundary
    // keeps that record instead of discarding it as a torn head.
    let start = length - cap - 1;
    let mut file = File::open(path).map_err(|error| {
        history_error(
            ScopeErrorCode::NotFound,
            format!("{}: {error}", path.display()),
        )
    })?;
    file.seek(SeekFrom::Start(start)).map_err(|error| {
        history_error(
            ScopeErrorCode::NotFound,
            format!("{}: {error}", path.display()),
        )
    })?;
    let mut bytes: Vec<u8> = Vec::with_capacity(cap as usize + 1);
    file.take(cap + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| {
            history_error(
                ScopeErrorCode::NotFound,
                format!("{}: {error}", path.display()),
            )
        })?;

    // Drop everything through the first line break: when the byte before the window is one, that
    // is only that byte; otherwise it is the torn head of a record, which the parser must never
    // see. A window with no line break at all holds nothing that can be read.
    match bytes.iter().position(|byte| *byte == b'\n') {
        Some(index) => Ok(ReferenceHistoryWindow {
            start: start + index as u64 + 1,
            bytes: bytes.split_off(index + 1),
        }),
        None => Ok(ReferenceHistoryWindow {
            start: length,
            bytes: Vec::new(),
        }),
    }
}

/// The last `max` bytes of a store, read without holding the rest.
///
/// Synchronous by design: every caller runs it through [`ferryx_foundation::blocking::run_blocking`].
pub fn read_reference_history_tail<R: Read + Seek>(
    reader: &mut R,
    max: usize,
) -> std::io::Result<Vec<u8>> {
    let length = reader.seek(SeekFrom::End(0))?;
    let start = length.saturating_sub(max as u64);
    reader.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::with_capacity((length - start) as usize);
    reader.by_ref().take(max as u64).read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// [`read_reference_history_tail`] over a file on the owning host.
pub fn read_reference_history_tail_file(path: &Path, max: usize) -> std::io::Result<Vec<u8>> {
    let mut file = File::open(path)?;
    read_reference_history_tail(&mut file, max)
}

/// Does this raw line open a turn?
///
/// Each family's own `opensTurn` predicate decides, so a page never starts mid-turn. omp, gjc and
/// pi are read through the pinned reader that reads omo's record shape
/// (`transcript-records.ts` `parseOmpTranscript`), so they share omo's boundary predicate.
pub fn reference_history_line_opens_turn(kind: ReferenceNativeHistoryKind, line: &str) -> bool {
    match kind {
        ReferenceNativeHistoryKind::Claude => super::history_claude::opens_claude_turn(line),
        ReferenceNativeHistoryKind::Codex => super::history_parse::codex_line_opens_turn(line),
        ReferenceNativeHistoryKind::Omo => super::history_omo::omo_line_opens_turn(line),
        ReferenceNativeHistoryKind::Omp
        | ReferenceNativeHistoryKind::Gjc
        | ReferenceNativeHistoryKind::Pi => super::history_omo::omo_line_opens_turn(line),
        ReferenceNativeHistoryKind::Copilot => {
            super::history_copilot::copilot_line_opens_turn(line)
        }
        ReferenceNativeHistoryKind::Antigravity => {
            super::history_antigravity::antigravity_line_opens_turn(line)
        }
        ReferenceNativeHistoryKind::Kimi => super::history_kimi::kimi_line_opens_turn(line),
        ReferenceNativeHistoryKind::Grok => super::history_grok::grok_line_opens_turn(line),
        ReferenceNativeHistoryKind::Cline => super::history_cline::cline_line_opens_turn(line),
        ReferenceNativeHistoryKind::Opencode => {
            super::history_opencode::opencode_line_opens_turn(line)
        }
        ReferenceNativeHistoryKind::Cursor => super::history_cursor::cursor_line_opens_turn(line),
        ReferenceNativeHistoryKind::Crush => super::history_crush::crush_line_opens_turn(line),
        ReferenceNativeHistoryKind::Unavailable => false,
    }
}

fn slice_as_utf8_cow<'a>(
    bytes: &'a [u8],
    whole_utf8: Option<&'a str>,
    range: std::ops::Range<usize>,
) -> std::borrow::Cow<'a, str> {
    if let Some(text) = whole_utf8 {
        if text.is_char_boundary(range.start) && text.is_char_boundary(range.end) {
            return std::borrow::Cow::Borrowed(&text[range]);
        }
    }
    String::from_utf8_lossy(&bytes[range])
}

/// The byte offsets of the lines that open a turn, ascending.
///
/// Offsets are taken over the raw bytes (never over a lossily decoded string) so a cursor minted
/// from one of them names a real position in the stream the caller holds.
pub fn reference_history_turn_starts(kind: ReferenceNativeHistoryKind, bytes: &[u8]) -> Vec<usize> {
    reference_history_turn_starts_with_utf8(kind, bytes, std::str::from_utf8(bytes).ok())
}

fn reference_history_turn_starts_with_utf8(
    kind: ReferenceNativeHistoryKind,
    bytes: &[u8],
    utf8: Option<&str>,
) -> Vec<usize> {
    let mut starts: Vec<usize> = Vec::new();
    let mut line_start = 0usize;
    while line_start < bytes.len() {
        let line_end = bytes[line_start..]
            .iter()
            .position(|byte| *byte == b'\n')
            .map(|index| line_start + index)
            .unwrap_or(bytes.len());
        let mut trimmed_end = line_end;
        if trimmed_end > line_start && bytes[trimmed_end - 1] == b'\r' {
            trimmed_end -= 1;
        }
        if trimmed_end > line_start {
            let opens = match utf8 {
                Some(text) => {
                    reference_history_line_opens_turn(kind, text[line_start..trimmed_end].trim())
                }
                None => {
                    let text = String::from_utf8_lossy(&bytes[line_start..trimmed_end]);
                    reference_history_line_opens_turn(kind, text.trim())
                }
            };
            if opens {
                starts.push(line_start);
            }
        }
        line_start = line_end + 1;
    }
    starts
}

/// A position in pi's branch view as its offset in the file.
fn pi_view_to_file(
    segments: &[super::history_pi::PiTranscriptSegment],
    view_offset: usize,
) -> usize {
    let mut base = 0usize;
    for segment in segments {
        let len = segment.end - segment.start;
        if view_offset < base + len {
            return segment.start + (view_offset - base);
        }
        base += len;
    }
    segments.last().map_or(view_offset, |segment| segment.end)
}

/// A file offset as its position in pi's branch view, or `None` when the active branch no longer
/// holds it (the entry it named was left behind by `/tree`).
fn pi_file_to_view(
    segments: &[super::history_pi::PiTranscriptSegment],
    file_offset: usize,
) -> Option<usize> {
    let mut base = 0usize;
    for segment in segments {
        if (segment.start..segment.end).contains(&file_offset) {
            return Some(base + (file_offset - segment.start));
        }
        base += segment.end - segment.start;
    }
    (segments.last().map(|segment| segment.end) == Some(file_offset)).then_some(base)
}

/// The bytes of pi's projected active branch, concatenated in order.
fn branch_bytes(bytes: &[u8], segments: &[super::history_pi::PiTranscriptSegment]) -> Vec<u8> {
    let mut branch: Vec<u8> = Vec::new();
    for segment in segments {
        if let Some(slice) = bytes.get(segment.start..segment.end) {
            branch.extend_from_slice(slice);
        }
    }
    branch
}

fn parse_reference_history_turns(
    kind: ReferenceNativeHistoryKind,
    bytes: &[u8],
) -> Result<Vec<ReferenceTurn>, ScopeError> {
    match kind {
        // pi's byte-level entry point is the branch projection plus the record loop; the text it
        // is handed here is already the projected branch.
        ReferenceNativeHistoryKind::Pi => {
            super::history_pi::parse_pi_history(kind, &String::from_utf8_lossy(bytes))
                .map_err(|error| history_error(ScopeErrorCode::Unsupported, error))
        }
        _ => super::history_parse::dispatch_reference_history(kind, bytes)
            .map_err(|error| history_error(ScopeErrorCode::Unsupported, error)),
    }
}

/// The stable fingerprint of one turn, over its canonical wire JSON.
///
/// Rev3 `previousTurnFingerprint` is this digest. The delta anchor compares it with the turn
/// before `anchorTurnId`, so the inputs of this digest are part of the anchor contract.
pub fn reference_turn_fingerprint(turn: &ReferenceTurn) -> String {
    let mut hasher = Sha256::new();
    match serde_json::to_vec(turn) {
        Ok(json) => hasher.update(&json),
        // A turn that cannot be serialized still gets a fingerprint, so it is never mistaken for a
        // neighbour: the debug rendering is stable for a stable value.
        Err(_) => hasher.update(format!("{turn:?}").as_bytes()),
    }
    format!("{:x}", hasher.finalize())
}

/// The genesis generation of a stream whose provider session identity is not known.
///
/// Stable for as long as the stream's own first turn is unchanged, so an append cannot rotate it
/// and a rewritten head cannot fail to.
pub fn reference_history_genesis_generation(
    stream_id: &str,
    first: Option<&ReferenceTurn>,
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(stream_id.as_bytes());
    if let Some(turn) = first {
        hasher.update(b":first:");
        hasher.update(reference_turn_fingerprint(turn).as_bytes());
    }
    let digest = format!("{:x}", hasher.finalize());
    format!("{stream_id}:{}", &digest[..16])
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ReferenceStreamState {
    provider_session_id: Option<String>,
    fingerprints: Vec<String>,
    incarnation: u64,
    /// The stream offset the observed turns were read from (`0` for a whole-store read).
    window_start: u64,
    /// When this stream was last observed, for least-recently-observed eviction.
    last_seen: u64,
}

#[derive(Debug, Default)]
struct ReferenceTrackerInner {
    streams: HashMap<String, ReferenceStreamState>,
    clock: u64,
}

/// Does `current` continue `previous` after its head moved forward? True when some non-empty
/// suffix of the previous turns is exactly the start of the current ones. The last previous turn
/// may still be growing, so it is only required to still be there.
fn reference_history_head_shifted(previous: &[String], current: &[String]) -> bool {
    (1..previous.len()).any(|drop| {
        let kept = &previous[drop..];
        let closed = kept.len() - 1;
        current.len() >= kept.len() && current[..closed] == kept[..closed]
    })
}

static REFERENCE_HISTORY_NEXT_INCARNATION: AtomicU64 = AtomicU64::new(1);

/// The next generation incarnation. A new tracker and an evicted stream both take this, so neither
/// reissues `inc-1`.
pub fn next_reference_history_incarnation() -> u64 {
    REFERENCE_HISTORY_NEXT_INCARNATION.fetch_add(1, Ordering::Relaxed)
}

/// Tracks a stream's incarnation so `generation` changes exactly when the answer could have.
///
/// The invariants, each one a case the fence must get right:
///
/// 1. **Pagination-independent** — the token is computed over the whole stream, never a page, so
///    asking for an older page cannot rotate it.
/// 2. **Append preserves** — new turns extending the known prefix leave the token identical, so a
///    growing transcript does not make the client discard a page it just rendered.
/// 3. **Prefix rewrite rotates** — a rewritten existing turn (even with an identical first turn)
///    rotates it.
/// 4. **Truncation rotates** — a stream shorter than the known one rotates it.
/// 5. **Head removal rotates** — dropping the first turn shifts the chain and rotates it.
/// 6. **Provider change rotates** — a different provider session identity rotates it.
///
/// A bounded window whose head moved forward (the store outgrew the read cap and the oldest turns
/// fell out of the window) is an append, not a head removal: the turns it still holds continue the
/// known ones, so the token is kept. At most [`REFERENCE_HISTORY_MAX_TRACKED_STREAMS`] streams are
/// remembered; the least recently observed one is forgotten first.
#[derive(Debug, Default)]
pub struct ReferenceHistoryGenerationTracker {
    inner: Mutex<ReferenceTrackerInner>,
}

impl ReferenceHistoryGenerationTracker {
    /// A tracker with no observed stream.
    pub fn new() -> Self {
        Self::default()
    }

    /// Observe a stream's whole turn list and answer its current generation.
    pub fn observe(
        &self,
        stream_id: &str,
        provider_session_id: Option<&str>,
        turns: &[ReferenceTurn],
    ) -> String {
        self.observe_window(stream_id, provider_session_id, 0, turns)
    }

    /// Observe the turns of a stream read from `window_start` onward.
    pub fn observe_window(
        &self,
        stream_id: &str,
        provider_session_id: Option<&str>,
        window_start: u64,
        turns: &[ReferenceTurn],
    ) -> String {
        let fingerprints: Vec<String> = turns.iter().map(reference_turn_fingerprint).collect();
        self.observe_window_fingerprints(stream_id, provider_session_id, window_start, fingerprints)
    }

    /// Observe precomputed per-turn fingerprints of a stream read from `window_start` onward.
    fn observe_window_fingerprints(
        &self,
        stream_id: &str,
        provider_session_id: Option<&str>,
        window_start: u64,
        fingerprints: Vec<String>,
    ) -> String {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.clock += 1;
        let now = inner.clock;
        let streams = &mut inner.streams;

        let Some(state) = streams.get_mut(stream_id) else {
            if streams.len() >= REFERENCE_HISTORY_MAX_TRACKED_STREAMS {
                let oldest = streams
                    .iter()
                    .min_by_key(|(_, state)| state.last_seen)
                    .map(|(id, _)| id.clone());
                if let Some(oldest) = oldest {
                    streams.remove(&oldest);
                }
            }
            let incarnation = next_reference_history_incarnation();
            streams.insert(
                stream_id.to_string(),
                ReferenceStreamState {
                    provider_session_id: provider_session_id.map(str::to_string),
                    fingerprints,
                    incarnation,
                    window_start,
                    last_seen: now,
                },
            );
            return format!("{stream_id}:inc-{incarnation}");
        };
        state.last_seen = now;

        if state.provider_session_id.as_deref() != provider_session_id {
            state.provider_session_id = provider_session_id.map(str::to_string);
            state.fingerprints = fingerprints;
            state.window_start = window_start;
            state.incarnation = next_reference_history_incarnation();
            return format!("{stream_id}:inc-{}", state.incarnation);
        }

        let truncated = fingerprints.len() < state.fingerprints.len();
        // The newest observed turn is still open: an agent appends records to it until it settles,
        // so its growth is an append, not a rewrite.
        let closed = state.fingerprints.len().saturating_sub(1);
        let rewritten = state
            .fingerprints
            .iter()
            .take(closed)
            .zip(fingerprints.iter())
            .any(|(previous, current)| previous != current);
        let head_moved = window_start > state.window_start
            && reference_history_head_shifted(&state.fingerprints, &fingerprints);
        if (truncated || rewritten) && !head_moved {
            state.incarnation = next_reference_history_incarnation();
        }
        state.fingerprints = fingerprints;
        state.window_start = window_start;
        format!("{stream_id}:inc-{}", state.incarnation)
    }
}

static REFERENCE_HISTORY_GENERATIONS: OnceLock<ReferenceHistoryGenerationTracker> = OnceLock::new();

/// How many streams the process-wide tracker remembers before it forgets the least recently
/// observed one.
pub const REFERENCE_HISTORY_MAX_TRACKED_STREAMS: usize = 1024;

impl ReferenceHistoryGenerationTracker {
    /// How many streams the tracker currently remembers.
    pub fn tracked_stream_count(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .streams
            .len()
    }
}

/// The process-wide tracker the page reader uses.
pub fn global_reference_history_generation_tracker() -> &'static ReferenceHistoryGenerationTracker {
    REFERENCE_HISTORY_GENERATIONS.get_or_init(ReferenceHistoryGenerationTracker::new)
}

/// The generation of one stream's whole turn list.
///
/// A reader-identified stream is tracked by incarnation, so an append cannot rotate the token; a
/// stream with no identified provider session falls back to its genesis digest.
pub fn reference_history_generation(
    stream_id: &str,
    provider_session_id: Option<&str>,
    turns: &[ReferenceTurn],
) -> String {
    match provider_session_id {
        Some(_) => global_reference_history_generation_tracker().observe(
            stream_id,
            provider_session_id,
            turns,
        ),
        None => reference_history_genesis_generation(stream_id, turns.first()),
    }
}

/// The generation of a stream read as a bounded window starting at `window_start`, from
/// precomputed per-turn fingerprints.
fn reference_history_window_generation_from_fingerprints(
    stream_id: &str,
    provider_session_id: Option<&str>,
    window_start: u64,
    fingerprints: Vec<String>,
) -> String {
    global_reference_history_generation_tracker().observe_window_fingerprints(
        stream_id,
        provider_session_id,
        window_start,
        fingerprints,
    )
}

/// Append-only JSONL readers may attach turn ids. Pi/tree, regenerated projections and
/// non-append-only stores omit them.
pub fn reference_history_reader_may_align(kind: ReferenceNativeHistoryKind) -> bool {
    !matches!(
        kind,
        ReferenceNativeHistoryKind::Pi
            | ReferenceNativeHistoryKind::Cursor
            | ReferenceNativeHistoryKind::Opencode
            | ReferenceNativeHistoryKind::Crush
            | ReferenceNativeHistoryKind::Cline
            | ReferenceNativeHistoryKind::Unavailable
    )
}

/// Parsed turns align with source segments when each turn-opening record is one user turn.
pub fn reference_history_turns_align(
    kind: ReferenceNativeHistoryKind,
    bytes: &[u8],
    turns: &[ReferenceTurn],
) -> bool {
    if !reference_history_reader_may_align(kind) {
        return false;
    }
    let users = turns
        .iter()
        .filter(|turn| turn.role == ReferenceTurnRole::User)
        .count();
    reference_history_turn_starts(kind, bytes).len() == users
}

/// Turns with an unanswered call, open commentary, or still-growing tail text.
pub fn reference_history_open_turn_indexes(turns: &[ReferenceTurn]) -> Vec<usize> {
    let last = turns.len().saturating_sub(1);
    turns
        .iter()
        .enumerate()
        .filter(|(index, turn)| reference_turn_is_open(turn, *index == last && !turns.is_empty()))
        .map(|(index, _)| index)
        .collect()
}

/// A turn is open when it has an unanswered call id, commentary that never became a final
/// answer, or — if it is the newest assistant turn — prose that can still grow. A user turn
/// whose text was already submitted is closed, even when it is the newest turn.
pub fn reference_turn_is_open(turn: &ReferenceTurn, newest: bool) -> bool {
    let unanswered = turn.parts.iter().any(|part| match part {
        ReferencePart::Tool {
            call_id,
            output,
            status,
            error,
            ..
        } => {
            matches!(status, Some(ReferenceToolStatus::Running))
                || (call_id.is_some()
                    && output.is_empty()
                    && *error != Some(true)
                    && !matches!(
                        status,
                        Some(
                            ReferenceToolStatus::Completed
                                | ReferenceToolStatus::Failed
                                | ReferenceToolStatus::Cancelled
                                | ReferenceToolStatus::Unverifiable
                        )
                    ))
        }
        _ => false,
    });
    let open_commentary = turn.parts.iter().any(|part| {
        matches!(
            part,
            ReferencePart::Text {
                phase: Some(ReferenceTextPhase::Commentary),
                ..
            }
        )
    }) && !turn.parts.iter().any(|part| {
        matches!(
            part,
            ReferencePart::Text {
                phase: Some(ReferenceTextPhase::FinalAnswer),
                ..
            }
        )
    });
    let tail_text = newest
        && turn.role != ReferenceTurnRole::User
        && turn.parts.iter().any(|part| {
            matches!(
                part,
                ReferencePart::Text { .. } | ReferencePart::Thinking { .. }
            )
        });
    unanswered || open_commentary || tail_text
}

/// Attach generation-scoped turn and part ids when the read aligns. Returns whether it did.
/// Unaligned readers omit ids. `call_id` is left as the parser recorded it.
/// Reader-provided `meta` is preserved. The assembler owns ids, not model or usage, and does
/// not invent `meta` for a turn the reader left without it.
pub fn attach_reference_history_identity(
    kind: ReferenceNativeHistoryKind,
    generation: &str,
    base_offset: u64,
    bytes: &[u8],
    turns: &mut [ReferenceTurn],
) -> bool {
    if !reference_history_reader_may_align(kind) {
        clear_reference_anchor_ids(turns);
        return false;
    }
    let starts = reference_history_turn_starts(kind, bytes);
    attach_reference_history_identity_with_starts(
        kind,
        generation,
        base_offset,
        bytes,
        &starts,
        turns,
    )
}

fn attach_reference_history_identity_with_starts(
    kind: ReferenceNativeHistoryKind,
    generation: &str,
    base_offset: u64,
    bytes: &[u8],
    starts: &[usize],
    turns: &mut [ReferenceTurn],
) -> bool {
    if !reference_history_reader_may_align(kind) {
        clear_reference_anchor_ids(turns);
        return false;
    }
    let users = turns
        .iter()
        .filter(|turn| turn.role == ReferenceTurnRole::User)
        .count();
    if starts.len() != users {
        clear_reference_anchor_ids(turns);
        return false;
    }
    let mut opener = 0usize;
    let mut segment_offset = 0u64;
    let mut local = 0usize;
    let mut seen_user = false;
    for turn in turns.iter_mut() {
        if turn.role == ReferenceTurnRole::User {
            segment_offset = starts.get(opener).copied().unwrap_or(0) as u64;
            opener += 1;
            local = 0;
            seen_user = true;
        } else if !seen_user {
            segment_offset = 0;
        }
        let absolute = base_offset + segment_offset;
        let native = if local == 0 {
            line_at(bytes, segment_offset as usize).and_then(|line| native_opening_id(kind, line))
        } else {
            None
        };
        turn.id = Some(native.unwrap_or_else(|| format!("{generation}:{absolute}:{local}")));
        for (part_index, part) in turn.parts.iter_mut().enumerate() {
            let id = part_call_id(part)
                .unwrap_or_else(|| format!("{generation}:{absolute}:{local}:{part_index}"));
            set_part_id(part, id);
        }
        local += 1;
    }
    true
}

fn clear_reference_anchor_ids(turns: &mut [ReferenceTurn]) {
    for turn in turns {
        turn.id = None;
        for part in &mut turn.parts {
            clear_part_id(part);
        }
    }
}

fn line_at(bytes: &[u8], offset: usize) -> Option<&str> {
    let line = bytes.get(offset..)?;
    let end = line
        .iter()
        .position(|byte| *byte == b'\n')
        .unwrap_or(line.len());
    let mut line = &line[..end];
    if line.last() == Some(&b'\r') {
        line = &line[..line.len() - 1];
    }
    std::str::from_utf8(line).ok()
}

fn native_opening_id(kind: ReferenceNativeHistoryKind, line: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(line).ok()?;
    let id = match kind {
        ReferenceNativeHistoryKind::Claude => value.get("uuid").and_then(serde_json::Value::as_str),
        ReferenceNativeHistoryKind::Codex => value
            .pointer("/payload/turn_id")
            .and_then(serde_json::Value::as_str),
        ReferenceNativeHistoryKind::Copilot => value.get("id").and_then(serde_json::Value::as_str),
        ReferenceNativeHistoryKind::Omo
        | ReferenceNativeHistoryKind::Omp
        | ReferenceNativeHistoryKind::Gjc => value.get("id").and_then(serde_json::Value::as_str),
        _ => None,
    };
    id.filter(|id| !id.is_empty()).map(str::to_string)
}

fn part_call_id(part: &ReferencePart) -> Option<String> {
    match part {
        ReferencePart::Tool {
            call_id: Some(call_id),
            ..
        } if !call_id.is_empty() => Some(call_id.clone()),
        _ => None,
    }
}

fn set_part_id(part: &mut ReferencePart, id: String) {
    let slot = part_id_slot(part);
    if slot.is_none() {
        *slot = Some(id);
    }
}

fn clear_part_id(part: &mut ReferencePart) {
    *part_id_slot(part) = None;
}

fn part_id_slot(part: &mut ReferencePart) -> &mut Option<String> {
    match part {
        ReferencePart::Text { id, .. }
        | ReferencePart::Thinking { id, .. }
        | ReferencePart::Skill { id, .. }
        | ReferencePart::Tool { id, .. }
        | ReferencePart::Image { id, .. }
        | ReferencePart::Compact { id, .. }
        | ReferencePart::Notice { id, .. }
        | ReferencePart::TaskResult { id, .. }
        | ReferencePart::Diff { id, .. } => id,
    }
}

/// The byte offset just past the last reset in a stream, if any: an omp-shaped `context_clear`
/// or a Claude `/clear` envelope.
///
/// Every turn before it was cleared, so no page boundary may lie before it.
fn reference_history_reset_end(kind: ReferenceNativeHistoryKind, bytes: &[u8]) -> Option<usize> {
    let marker: &[u8] = match kind {
        ReferenceNativeHistoryKind::Omo
        | ReferenceNativeHistoryKind::Omp
        | ReferenceNativeHistoryKind::Gjc
        | ReferenceNativeHistoryKind::Pi => b"context_clear",
        ReferenceNativeHistoryKind::Claude => b"/clear",
        _ => return None,
    };
    let mut reset = None;
    let mut line_start = 0usize;
    while line_start < bytes.len() {
        let line_end = bytes[line_start..]
            .iter()
            .position(|byte| *byte == b'\n')
            .map(|index| line_start + index)
            .unwrap_or(bytes.len());
        let line = &bytes[line_start..line_end];
        if line.windows(marker.len()).any(|window| window == marker) {
            let cleared = serde_json::from_slice::<serde_json::Value>(line)
                .map(|entry| match kind {
                    ReferenceNativeHistoryKind::Claude => entry
                        .as_object()
                        .is_some_and(super::history_claude::is_claude_context_clear),
                    _ => super::history_omo::is_omo_context_clear(&entry),
                })
                .unwrap_or(false);
            if cleared {
                reset = Some(line_end);
            }
        }
        line_start = line_end + 1;
    }
    reset
}

/// The task titles OmO's `task` calls recorded in these bytes, so a page inherits the titles its
/// older pages named (as `conversation.ts` carries `taskTitles` across pages).
fn reference_history_task_titles_str(text: &str) -> HashMap<String, String> {
    let mut titles = HashMap::new();
    for line in text.split('\n') {
        if !line.contains("\"task\"") {
            continue;
        }
        let Ok(entry) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if let Some(message) = super::history_omo::omo_pi_message(&entry) {
            super::history_omo::omo_task_titles(&message, &mut titles);
        }
    }
    titles
}

const REFERENCE_HISTORY_WINDOW_CACHE_CAPACITY: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct WindowFingerprintCacheKey {
    stream_id: String,
    kind: ReferenceNativeHistoryKind,
    agent_running: bool,
}

#[derive(Clone)]
struct CachedWindowPrefix {
    len: usize,
    hash: [u8; 32],
    fingerprints: Vec<String>,
    task_titles: HashMap<String, String>,
}

#[derive(Clone)]
struct CachedWindowFingerprints {
    window_start: u64,
    whole_from: usize,
    whole_len: usize,
    whole_hash: [u8; 32],
    whole_fingerprints: Vec<String>,
    prefix: Option<CachedWindowPrefix>,
    last_used: u64,
}

#[derive(Default)]
struct ReferenceHistoryWindowCacheInner {
    entries: HashMap<WindowFingerprintCacheKey, CachedWindowFingerprints>,
    clock: u64,
}

#[derive(Default)]
struct ReferenceHistoryWindowCache {
    inner: Mutex<ReferenceHistoryWindowCacheInner>,
}

impl ReferenceHistoryWindowCache {
    fn get(&self, key: &WindowFingerprintCacheKey) -> Option<CachedWindowFingerprints> {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.clock = inner.clock.wrapping_add(1);
        let now = inner.clock;
        let entry = inner.entries.get_mut(key)?;
        entry.last_used = now;
        Some(entry.clone())
    }

    fn insert(&self, key: WindowFingerprintCacheKey, mut entry: CachedWindowFingerprints) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.clock = inner.clock.wrapping_add(1);
        let now = inner.clock;
        entry.last_used = now;
        if !inner.entries.contains_key(&key)
            && inner.entries.len() >= REFERENCE_HISTORY_WINDOW_CACHE_CAPACITY
        {
            if let Some(lru_key) = inner
                .entries
                .iter()
                .min_by_key(|(_, cached)| cached.last_used)
                .map(|(k, _)| k.clone())
            {
                inner.entries.remove(&lru_key);
            }
        }
        inner.entries.insert(key, entry);
    }
}

static REFERENCE_HISTORY_WINDOW_CACHE: OnceLock<ReferenceHistoryWindowCache> = OnceLock::new();

fn global_reference_history_window_cache() -> &'static ReferenceHistoryWindowCache {
    REFERENCE_HISTORY_WINDOW_CACHE.get_or_init(ReferenceHistoryWindowCache::default)
}

fn sha256_bytes(bytes: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher.finalize().into()
}

fn turn_has_unanswered_tool_call(turn: &ReferenceTurn) -> bool {
    turn.parts.iter().any(|part| match part {
        ReferencePart::Tool {
            call_id,
            output,
            status,
            error,
            ..
        } => {
            matches!(status, Some(ReferenceToolStatus::Running))
                || (call_id.is_some()
                    && output.is_empty()
                    && *error != Some(true)
                    && !matches!(
                        status,
                        Some(
                            ReferenceToolStatus::Completed
                                | ReferenceToolStatus::Failed
                                | ReferenceToolStatus::Cancelled
                                | ReferenceToolStatus::Unverifiable
                        )
                    ))
        }
        _ => false,
    })
}

fn build_cached_window_prefix(
    kind: ReferenceNativeHistoryKind,
    whole_bytes: &[u8],
    whole_utf8: Option<&str>,
    whole_starts: &[usize],
    whole_turns: &[ReferenceTurn],
    whole_fingerprints: &[String],
    has_reset: bool,
) -> Option<CachedWindowPrefix> {
    if !matches!(
        kind,
        ReferenceNativeHistoryKind::Omo | ReferenceNativeHistoryKind::Omp
    ) || has_reset
        || whole_starts.len() < 2
    {
        return None;
    }
    let user_positions: Vec<usize> = whole_turns
        .iter()
        .enumerate()
        .filter_map(|(idx, turn)| (turn.role == ReferenceTurnRole::User).then_some(idx))
        .collect();
    if user_positions.len() != whole_starts.len() {
        return None;
    }
    let split_start = *whole_starts.last()?;
    let split_turn_idx = *user_positions.last()?;
    if split_start == 0
        || split_start >= whole_bytes.len()
        || split_turn_idx == 0
        || whole_turns[..split_turn_idx]
            .iter()
            .any(turn_has_unanswered_tool_call)
    {
        return None;
    }
    let prefix_text = slice_as_utf8_cow(whole_bytes, whole_utf8, 0..split_start);
    Some(CachedWindowPrefix {
        len: split_start,
        hash: sha256_bytes(&whole_bytes[..split_start]),
        fingerprints: whole_fingerprints[..split_turn_idx].to_vec(),
        task_titles: reference_history_task_titles_str(&prefix_text),
    })
}

#[allow(clippy::too_many_arguments)]
fn compute_whole_window_fingerprints(
    stream: &ReferenceHistoryStream,
    agent_running: bool,
    window_start: u64,
    whole_from: usize,
    view: &[u8],
    view_utf8: Option<&str>,
    raw_starts: &[usize],
    has_reset: bool,
    reusable_page_turns: Option<&[ReferenceTurn]>,
) -> Result<Vec<String>, ScopeError> {
    let whole_bytes = &view[whole_from..];
    let whole_utf8 = view_utf8.and_then(|text| {
        text.is_char_boundary(whole_from)
            .then(|| &text[whole_from..])
    });
    let key = WindowFingerprintCacheKey {
        stream_id: stream.stream_id.clone(),
        kind: stream.kind,
        agent_running,
    };

    if let Some(cached) = global_reference_history_window_cache().get(&key) {
        if cached.window_start == window_start && cached.whole_from == whole_from {
            if cached.whole_len == whole_bytes.len()
                && sha256_bytes(whole_bytes) == cached.whole_hash
            {
                return Ok(cached.whole_fingerprints);
            }
            if let Some(prefix) = &cached.prefix {
                if whole_bytes.len() > prefix.len
                    && sha256_bytes(&whole_bytes[..prefix.len]) == prefix.hash
                    && reference_history_reset_end(stream.kind, &whole_bytes[prefix.len..])
                        .is_none()
                {
                    let tail_text =
                        slice_as_utf8_cow(whole_bytes, whole_utf8, prefix.len..whole_bytes.len());
                    let mut titles = prefix.task_titles.clone();
                    let mut tail_turns = if stream.kind == ReferenceNativeHistoryKind::Omo {
                        super::history_omo::parse_omo_transcript(
                            &tail_text,
                            usize::MAX,
                            true,
                            &mut titles,
                        )
                    } else {
                        super::history_omp::parse_omp_transcript_with_titles(&tail_text, titles)
                    };
                    super::history_parse::reference_finalize_work_status(
                        &mut tail_turns,
                        agent_running,
                    );
                    let tail_fps: Vec<String> =
                        tail_turns.iter().map(reference_turn_fingerprint).collect();
                    let mut whole_fingerprints =
                        Vec::with_capacity(prefix.fingerprints.len() + tail_fps.len());
                    whole_fingerprints.extend_from_slice(&prefix.fingerprints);
                    whole_fingerprints.extend(tail_fps);

                    let tail_starts: Vec<usize> = raw_starts
                        .iter()
                        .filter_map(|&s| s.checked_sub(whole_from + prefix.len))
                        .collect();
                    let new_prefix = if tail_starts.len() >= 2 {
                        let tail_user_positions: Vec<usize> = tail_turns
                            .iter()
                            .enumerate()
                            .filter_map(|(idx, turn)| {
                                (turn.role == ReferenceTurnRole::User).then_some(idx)
                            })
                            .collect();
                        if tail_user_positions.len() == tail_starts.len() {
                            let rel_split = *tail_starts.last().unwrap();
                            let rel_turn_idx = *tail_user_positions.last().unwrap();
                            if rel_split > 0
                                && rel_turn_idx > 0
                                && !tail_turns[..rel_turn_idx]
                                    .iter()
                                    .any(turn_has_unanswered_tool_call)
                            {
                                let abs_split = prefix.len + rel_split;
                                let mut updated_titles = prefix.task_titles.clone();
                                let delta_text = slice_as_utf8_cow(
                                    whole_bytes,
                                    whole_utf8,
                                    prefix.len..abs_split,
                                );
                                for (k, v) in reference_history_task_titles_str(&delta_text) {
                                    updated_titles.insert(k, v);
                                }
                                Some(CachedWindowPrefix {
                                    len: abs_split,
                                    hash: sha256_bytes(&whole_bytes[..abs_split]),
                                    fingerprints: whole_fingerprints
                                        [..prefix.fingerprints.len() + rel_turn_idx]
                                        .to_vec(),
                                    task_titles: updated_titles,
                                })
                            } else {
                                Some(prefix.clone())
                            }
                        } else {
                            Some(prefix.clone())
                        }
                    } else {
                        Some(prefix.clone())
                    };

                    global_reference_history_window_cache().insert(
                        key,
                        CachedWindowFingerprints {
                            window_start,
                            whole_from,
                            whole_len: whole_bytes.len(),
                            whole_hash: sha256_bytes(whole_bytes),
                            whole_fingerprints: whole_fingerprints.clone(),
                            prefix: new_prefix,
                            last_used: 0,
                        },
                    );
                    return Ok(whole_fingerprints);
                }
            }
        }
    }

    let parsed_whole;
    let whole_turns: &[ReferenceTurn] = match reusable_page_turns {
        Some(turns) => turns,
        None => {
            let mut whole = parse_reference_history_turns(stream.kind, whole_bytes)?;
            super::history_parse::reference_finalize_work_status(&mut whole, agent_running);
            parsed_whole = whole;
            &parsed_whole
        }
    };
    let whole_fingerprints: Vec<String> =
        whole_turns.iter().map(reference_turn_fingerprint).collect();
    let whole_starts: Vec<usize> = raw_starts
        .iter()
        .filter_map(|&s| s.checked_sub(whole_from))
        .collect();
    let prefix = build_cached_window_prefix(
        stream.kind,
        whole_bytes,
        whole_utf8,
        &whole_starts,
        whole_turns,
        &whole_fingerprints,
        has_reset,
    );
    global_reference_history_window_cache().insert(
        key,
        CachedWindowFingerprints {
            window_start,
            whole_from,
            whole_len: whole_bytes.len(),
            whole_hash: sha256_bytes(whole_bytes),
            whole_fingerprints: whole_fingerprints.clone(),
            prefix,
            last_used: 0,
        },
    );
    Ok(whole_fingerprints)
}

/// The page size a caller's `limit` resolves to.
///
/// `0` is refused rather than silently raised: a caller that asks for nothing is a caller whose
/// request was not understood. Anything past [`REFERENCE_HISTORY_MAX_LIMIT`] is clamped, because
/// the page bound exists to keep a polled response bounded.
pub fn normalize_reference_history_limit(limit: usize) -> Result<usize, ScopeError> {
    if limit == 0 {
        return Err(history_error(
            ScopeErrorCode::InvalidRequest,
            "a history page must ask for at least one turn boundary",
        ));
    }
    Ok(limit.min(REFERENCE_HISTORY_MAX_LIMIT))
}

/// A cursor names one stream. A foreign cursor is `TARGET_EXPIRED`, never an empty or unreadable page.
fn ensure_history_cursor_stream(
    stream: &ReferenceHistoryStream,
    cursor: Option<&ReferenceHistoryCursor>,
) -> Result<(), ScopeError> {
    let Some(cursor) = cursor else {
        return Ok(());
    };
    if cursor.matches_stream(&stream.stream_id) {
        return Ok(());
    }
    Err(history_error(
        ScopeErrorCode::TargetExpired,
        format!(
            "the cursor belongs to stream `{}`, not `{}`",
            cursor.stream_id, stream.stream_id
        ),
    ))
}

/// Serve one page from a store whose bytes are already in hand.
///
/// `window_start` is the stream offset `bytes` begins at (`0` for a whole-store read); a cursor
/// below it names a position this reader no longer holds and is refused rather than re-anchored.
pub fn reference_history_page_from_window(
    stream: &ReferenceHistoryStream,
    identity: &ReferenceHistoryIdentity,
    window_start: u64,
    bytes: &[u8],
    limit: usize,
    cursor: Option<&ReferenceHistoryCursor>,
) -> Result<ReferenceHistoryPage, ScopeError> {
    ensure_reference_history_owner(stream, identity)?;

    let limit = normalize_reference_history_limit(limit)?;

    // A cursor names one stream. Not-started and scrollback pages used to return before this
    // check, so a foreign cursor was answered as an empty page instead of TARGET_EXPIRED.
    // A cursor-less read still falls through to those pages. The unreadable-page returns that
    // never reach this function run the same check.
    ensure_history_cursor_stream(stream, cursor)?;

    match stream.availability {
        ReferenceHistoryAvailability::Scrollback => return Ok(scrollback_page(stream)),
        ReferenceHistoryAvailability::NotStarted => return Ok(not_started_page(stream)),
        ReferenceHistoryAvailability::Native => {}
    }

    // pi's stream is its projected active branch; every other family's stream is its own bytes.
    // pi's cursor offsets are file offsets, not view offsets: a view offset names a different
    // entry once `/tree` moves the branch, so it is mapped through the segments both ways.
    let pi_segments = match stream.kind {
        ReferenceNativeHistoryKind::Pi => match super::history_pi::pi_transcript_segments(bytes) {
            Some(segments) => Some(segments),
            None => {
                return Ok(unreadable_page(
                    stream,
                    super::history_pi::PI_BRANCH_UNREADABLE,
                ));
            }
        },
        _ => None,
    };
    let view: std::borrow::Cow<'_, [u8]> = match &pi_segments {
        Some(segments) => std::borrow::Cow::Owned(branch_bytes(bytes, segments)),
        None => std::borrow::Cow::Borrowed(bytes),
    };
    let view_utf8 = std::str::from_utf8(&view).ok();

    let raw_starts = reference_history_turn_starts_with_utf8(stream.kind, &view, view_utf8);
    // Taken before the reset filter: the whole-stream generation below starts at this boundary.
    let first_start = raw_starts.first().copied();
    // A reset clears every turn before it: no page may start before it, so no cursor can reach
    // the cleared conversation.
    let reset = reference_history_reset_end(stream.kind, &view);
    let starts: std::borrow::Cow<'_, [usize]> = match reset {
        Some(reset) => std::borrow::Cow::Owned(
            raw_starts
                .iter()
                .copied()
                .filter(|start| *start > reset)
                .collect(),
        ),
        None => std::borrow::Cow::Borrowed(&raw_starts),
    };
    let stream_length = window_start + view.len() as u64;

    let end = match cursor {
        Some(cursor) => {
            ensure_history_cursor_stream(stream, Some(cursor))?;
            if let Some(segments) = &pi_segments {
                let mapped = cursor
                    .offset
                    .checked_sub(window_start)
                    .and_then(|offset| pi_file_to_view(segments, offset as usize));
                match mapped {
                    Some(view_offset) => window_start + view_offset as u64,
                    None => {
                        return Err(history_error(
                            ScopeErrorCode::TargetExpired,
                            format!(
                                "the cursor names offset {}, which is not on the active pi branch",
                                cursor.offset
                            ),
                        ));
                    }
                }
            } else {
                if cursor.offset > stream_length {
                    return Err(history_error(
                        ScopeErrorCode::TargetExpired,
                        format!(
                            "the stream is {stream_length} bytes; the cursor names offset {}",
                            cursor.offset
                        ),
                    ));
                }
                if cursor.offset < window_start {
                    return Err(history_error(
                        ScopeErrorCode::TargetExpired,
                        format!(
                            "the cursor names offset {}, below the readable window at {window_start}",
                            cursor.offset
                        ),
                    ));
                }
                cursor.offset
            }
        }
        None => stream_length,
    };

    let end_relative = (end - window_start) as usize;
    let end_index = starts.partition_point(|start| *start < end_relative);
    let start_index = end_index.saturating_sub(limit);

    // The oldest page also carries what precedes the first boundary: the records after a reset
    // (or the head of a whole store) that no prompt opened still belong to the conversation. A
    // tail window's head is a torn older turn, so there it starts at the first boundary.
    let page_start = if start_index == 0 {
        match reset {
            Some(reset) => (reset + 1).min(end_relative),
            None if window_start == 0 => 0,
            // A window no prompt opens is one long turn in progress: its records ARE the live
            // turn, so they are parsed rather than dropped (the torn head line was already cut by
            // the window reader, and the parsers skip unopened tool results).
            None => starts.first().copied().unwrap_or(0).min(end_relative),
        }
    } else {
        starts[start_index]
    };
    let page_bytes: &[u8] = if page_start < end_relative {
        &view[page_start..end_relative]
    } else {
        &[]
    };
    let mut turns = match stream.kind {
        // A task's title is recorded where it was started; a page that only holds its result
        // inherits the titles every older byte named.
        ReferenceNativeHistoryKind::Omo | ReferenceNativeHistoryKind::Omp
            if page_start < end_relative =>
        {
            let mut titles = if page_start > 0 {
                let prefix_text = slice_as_utf8_cow(&view, view_utf8, 0..page_start);
                reference_history_task_titles_str(&prefix_text)
            } else {
                HashMap::new()
            };
            let text = slice_as_utf8_cow(&view, view_utf8, page_start..end_relative);
            if stream.kind == ReferenceNativeHistoryKind::Omo {
                super::history_omo::parse_omo_transcript(&text, usize::MAX, true, &mut titles)
            } else {
                super::history_omp::parse_omp_transcript_with_titles(&text, titles)
            }
        }
        _ => parse_reference_history_turns(stream.kind, page_bytes)?,
    };

    // Running needs both: this page reaches the stream tail, and the owning host verified
    // the agent process is still running. A file tail after exit or restart is not enough.
    let page_holds_live_tail = identity.agent_running && end == stream_length;
    super::history_parse::reference_finalize_work_status(&mut turns, page_holds_live_tail);

    // The generation is computed over the whole stream, never the page: asking for an older page
    // must not look like a change to the client's fence.
    // A tail window begins mid-stream, so what precedes its first boundary is a torn piece of an
    // older turn and is left out.
    let whole_from = if window_start > 0 {
        first_start.unwrap_or(0)
    } else {
        0
    };
    let can_reuse_page_turns = whole_from == page_start
        && end_relative == view.len()
        && (page_start == 0
            || !matches!(
                stream.kind,
                ReferenceNativeHistoryKind::Omo | ReferenceNativeHistoryKind::Omp
            ));
    let whole_fingerprints = compute_whole_window_fingerprints(
        stream,
        identity.agent_running,
        window_start,
        whole_from,
        &view,
        view_utf8,
        &raw_starts,
        reset.is_some(),
        can_reuse_page_turns.then_some(turns.as_slice()),
    )?;
    let generation = reference_history_window_generation_from_fingerprints(
        &stream.stream_id,
        identity.provider_session_id(),
        window_start,
        whole_fingerprints,
    );
    let page_starts: Vec<usize> = starts[start_index..end_index]
        .iter()
        .map(|start| start - page_start)
        .collect();
    attach_reference_history_identity_with_starts(
        stream.kind,
        &generation,
        window_start + page_start as u64,
        page_bytes,
        &page_starts,
        &mut turns,
    );
    super::payload::bind_reference_payload_refs(stream.kind, &generation, page_bytes, &mut turns);

    let selection = match stream.kind {
        ReferenceNativeHistoryKind::Omo => {
            let text = slice_as_utf8_cow(&view, view_utf8, 0..view.len());
            super::history_omo::omo_session_selection(&text)
        }
        ReferenceNativeHistoryKind::Antigravity => {
            let text = slice_as_utf8_cow(&view, view_utf8, 0..view.len());
            super::history_antigravity::antigravity_session_selection(&text)
        }
        _ => Default::default(),
    };

    let next_cursor = (start_index > 0).then(|| ReferenceHistoryCursor {
        stream_id: stream.stream_id.clone(),
        offset: window_start
            + match &pi_segments {
                Some(segments) => pi_view_to_file(segments, starts[start_index]),
                None => starts[start_index],
            } as u64,
    });
    // A tail window's oldest page is not the conversation's beginning: the turns before the window
    // were never read, so the page says so rather than passing its first turn off as the start. A
    // reset inside the window is the conversation's beginning, so nothing older is missing.
    let unavailable_reason = (window_start > 0 && start_index == 0 && reset.is_none()).then(|| {
        format!(
            "older history lies beyond the {REFERENCE_HISTORY_MAX_BYTES} byte read cap; the {window_start} \
             bytes before this window were not read"
        )
    });

    Ok(ReferenceHistoryPage {
        source: stream.source,
        availability: ReferenceHistoryAvailability::Native,
        turns,
        cursor: next_cursor,
        has_more: start_index > 0,
        generation,
        unavailable_reason,

        composer: None,
        selection,
    })
}

/// Serve one page from bytes already in memory, as a whole-store read.
pub fn reference_history_page_from_bytes(
    stream: &ReferenceHistoryStream,
    identity: &ReferenceHistoryIdentity,
    bytes: &[u8],
    limit: usize,
    cursor: Option<&ReferenceHistoryCursor>,
) -> Result<ReferenceHistoryPage, ScopeError> {
    reference_history_page_from_window(stream, identity, 0, bytes, limit, cursor)
}

/// Serve one page from a paired host's answer, which leads with the store's true size.
///
/// The size line is what lets the reader say honestly that it is holding a tail: a cursor below
/// the window it names is refused rather than answered from bytes nobody read.
pub fn reference_history_page_from_remote_bytes(
    stream: &ReferenceHistoryStream,
    identity: &ReferenceHistoryIdentity,
    bytes: &[u8],
    limit: usize,
    cursor: Option<&ReferenceHistoryCursor>,
) -> Result<ReferenceHistoryPage, ScopeError> {
    let (total, body) =
        crate::agent_transcript::split_remote_size_line(bytes).ok_or_else(|| {
            history_error(
                ScopeErrorCode::InvalidRequest,
                "the paired reader's answer carries no size line",
            )
        })?;
    let window_start = (total as u64).saturating_sub(body.len() as u64);
    reference_history_page_from_window(stream, identity, window_start, body, limit, cursor)
}

/// How much of a store's head [`reference_history_first_prompt`] reads for its opening turn.
const FIRST_PROMPT_HEAD_BYTES: u64 = 256 * 1024;

/// Longest thread title [`reference_history_first_prompt`] returns, in characters.
const FIRST_PROMPT_TITLE_CHARS: usize = 80;

/// The first prompt a person typed into this pane's conversation, as a one-line thread title.
///
/// Reads only the head of the pane's own native store (the same resolution the history route
/// uses, so never another session's file) and parses only up to the second turn boundary.
/// `None` when the pane has no native file store, nothing was typed yet, or the head is
/// unreadable: a title is a label, so every failure falls back to the caller's next choice.
pub fn reference_history_first_prompt(
    home: &Path,
    identity: &ReferenceHistoryIdentity,
) -> Option<String> {
    let stream = resolve_reference_history_stream(home, identity, &[]).ok()?;
    if !stream.is_native() {
        return None;
    }
    let mut head = Vec::new();
    File::open(stream.file_path()?)
        .ok()?
        .take(FIRST_PROMPT_HEAD_BYTES)
        .read_to_end(&mut head)
        .ok()?;
    // A torn last record is not a record: keep whole lines only.
    let whole = head
        .iter()
        .rposition(|byte| *byte == b'\n')
        .map_or(0, |end| end + 1);
    head.truncate(whole);
    let starts = reference_history_turn_starts(stream.kind, &head);
    if let Some(second) = starts.get(1) {
        head.truncate(*second);
    }
    let page = reference_history_page_from_bytes(&stream, identity, &head, 8, None).ok()?;
    page.turns
        .iter()
        .filter(|turn| {
            turn.role == ReferenceTurnRole::User
                && turn.source != Some(super::types::ReferenceTurnSource::Runtime)
        })
        .find_map(|turn| {
            turn.parts.iter().find_map(|part| match part {
                ReferencePart::Text { text, .. } => thread_title_line(text),
                _ => None,
            })
        })
}

/// The first non-blank line of `text`, whitespace collapsed, cut to a title's length.
fn thread_title_line(text: &str) -> Option<String> {
    let line = text
        .lines()
        .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
        .find(|line| !line.is_empty())?;
    if line.chars().count() <= FIRST_PROMPT_TITLE_CHARS {
        return Some(line);
    }
    let mut cut: String = line.chars().take(FIRST_PROMPT_TITLE_CHARS - 1).collect();
    cut.truncate(cut.trim_end().len());
    cut.push('\u{2026}');
    Some(cut)
}

const REFERENCE_HISTORY_PAGE_CACHE_CAPACITY: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct HistoryFileStamp {
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    len: u64,
    mtime: std::time::SystemTime,
}

impl HistoryFileStamp {
    fn read(path: &Path) -> Option<Self> {
        let meta = std::fs::metadata(path).ok()?;
        if !meta.is_file() {
            return None;
        }
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Some(Self {
            #[cfg(unix)]
            dev: meta.dev(),
            #[cfg(unix)]
            ino: meta.ino(),
            len: meta.len(),
            mtime: meta.modified().ok()?,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct HistoryPageCacheKey {
    path: PathBuf,
    stamp: HistoryFileStamp,
    stream_id: String,
    kind: ReferenceNativeHistoryKind,
    provider_session_id: Option<String>,
    agent_running: bool,
    limit: usize,
    cursor: Option<(String, u64)>,
}

struct CachedHistoryPage {
    page: ReferenceHistoryPage,
    last_used: u64,
}

#[derive(Default)]
struct ReferenceHistoryPageCacheInner {
    entries: HashMap<HistoryPageCacheKey, CachedHistoryPage>,
    clock: u64,
}

#[derive(Default)]
struct ReferenceHistoryPageCache {
    inner: Mutex<ReferenceHistoryPageCacheInner>,
}

impl ReferenceHistoryPageCache {
    fn get(&self, key: &HistoryPageCacheKey) -> Option<ReferenceHistoryPage> {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.clock = inner.clock.wrapping_add(1);
        let now = inner.clock;
        let entry = inner.entries.get_mut(key)?;
        entry.last_used = now;
        Some(entry.page.clone())
    }

    fn insert(&self, key: HistoryPageCacheKey, page: ReferenceHistoryPage) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.clock = inner.clock.wrapping_add(1);
        let now = inner.clock;
        if !inner.entries.contains_key(&key)
            && inner.entries.len() >= REFERENCE_HISTORY_PAGE_CACHE_CAPACITY
        {
            if let Some(lru_key) = inner
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(k, _)| k.clone())
            {
                inner.entries.remove(&lru_key);
            }
        }
        inner.entries.insert(
            key,
            CachedHistoryPage {
                page,
                last_used: now,
            },
        );
    }
}

static REFERENCE_HISTORY_PAGE_CACHE: OnceLock<ReferenceHistoryPageCache> = OnceLock::new();

fn global_reference_history_page_cache() -> &'static ReferenceHistoryPageCache {
    REFERENCE_HISTORY_PAGE_CACHE.get_or_init(ReferenceHistoryPageCache::default)
}

/// Read one page of a local store, off the async reactor.
///
/// The read is synchronous file I/O and the paging parses the whole window, so both are handed
/// to [`ferryx_foundation::blocking::run_blocking`]. Unchanged file-backed transcripts are served from a bounded
/// [`HistoryFileStamp`]-keyed LRU cache so repeated polls skip reading and hashing megabytes.
pub async fn read_reference_history_page(
    stream: &ReferenceHistoryStream,
    identity: &ReferenceHistoryIdentity,
    limit: usize,
    cursor: Option<&ReferenceHistoryCursor>,
) -> Result<ReferenceHistoryPage, ScopeError> {
    ensure_reference_history_owner(stream, identity)?;

    if let ReferenceHistoryLocation::Rows { store, session_id } = &stream.location {
        let (store, session_id) = (store.clone(), session_id.clone());
        if stream.kind == ReferenceNativeHistoryKind::Crush {
            return read_projected_page(stream, identity, limit, cursor, move || {
                super::history_crush::crush_store_projection(&store, &session_id)
            })
            .await;
        }
        return read_projected_page(stream, identity, limit, cursor, move || {
            super::history_opencode::opencode_store_projection(&store, &session_id)
        })
        .await;
    }
    let Some(path) = stream.file_path() else {
        return reference_history_page_from_window(stream, identity, 0, &[], limit, cursor);
    };
    let path = path.to_path_buf();
    let kind = stream.kind;
    if reference_history_kind_is_projected(kind) {
        return read_projected_page(stream, identity, limit, cursor, move || {
            reference_history_file_projection(kind, &path)
        })
        .await;
    }
    let normalized_limit = normalize_reference_history_limit(limit)?;
    ensure_history_cursor_stream(stream, cursor)?;
    let stream = stream.clone();
    let identity = identity.clone();
    let cursor = cursor.cloned();
    ferryx_foundation::blocking::run_blocking(move || {
        let page = (|| -> Result<ReferenceHistoryPage, ScopeError> {
            let pre_stamp = HistoryFileStamp::read(&path);
            let make_cache_key = |stamp: HistoryFileStamp| HistoryPageCacheKey {
                path: path.clone(),
                stamp,
                stream_id: stream.stream_id.clone(),
                kind,
                provider_session_id: identity.provider_session_id().map(str::to_string),
                agent_running: identity.agent_running,
                limit: normalized_limit,
                cursor: cursor.as_ref().map(|c| (c.stream_id.clone(), c.offset)),
            };
            if let Some(stamp) = pre_stamp {
                let key = make_cache_key(stamp);
                if let Some(cached) = global_reference_history_page_cache().get(&key) {
                    return Ok(cached);
                }
            }
            // A pi store past the branch cap is disclosed like a branch past it: the pane shows
            // its own output rather than an error that leaves it with nothing.
            let (page, cache_stamp) = match read_reference_history_window(&path, kind) {
                Err(error)
                    if kind == ReferenceNativeHistoryKind::Pi
                        && error.code == ScopeErrorCode::PayloadTooLarge =>
                {
                    ensure_history_cursor_stream(&stream, cursor.as_ref())?;
                    let post_stamp = HistoryFileStamp::read(&path);
                    let stamp = pre_stamp.filter(|pre| post_stamp.as_ref() == Some(pre));
                    (
                        unreadable_page(&stream, super::history_pi::PI_BRANCH_UNREADABLE),
                        stamp,
                    )
                }
                other => {
                    let window = other?;
                    let read_end = window.start + window.bytes.len() as u64;
                    let after_read_stamp = HistoryFileStamp::read(&path);
                    let stamp = after_read_stamp.filter(|after| {
                        after.len == read_end
                            && pre_stamp.is_some_and(|pre| *after == pre || after.len > pre.len)
                    });
                    let page = reference_history_page_from_window(
                        &stream,
                        &identity,
                        window.start,
                        &window.bytes,
                        normalized_limit,
                        cursor.as_ref(),
                    )?;
                    (page, stamp)
                }
            };
            if let Some(stamp) = cache_stamp {
                global_reference_history_page_cache().insert(make_cache_key(stamp), page.clone());
            }
            Ok(page)
        })();
        Ok::<_, ferryx_foundation::ipc_error::IpcError>(page)
    })
    .await
    .map_err(|error| {
        history_error(
            ScopeErrorCode::Timeout,
            format!("the transcript read did not finish: {}", error.message),
        )
    })?
}

/// The projection of a whole-document or SQLite store, one JSON message per line.
/// Synchronous: every caller runs it through [`ferryx_foundation::blocking::run_blocking`].
fn reference_history_file_projection(
    kind: ReferenceNativeHistoryKind,
    path: &Path,
) -> Result<String, String> {
    match kind {
        ReferenceNativeHistoryKind::Cline => {
            let length = std::fs::metadata(path)
                .map_err(|error| error.to_string())?
                .len();
            if length > REFERENCE_HISTORY_MAX_PI_BYTES as u64 {
                return Err(format!(
                    "the document is {length} bytes, past the whole-store read cap"
                ));
            }
            let document = std::fs::read_to_string(path).map_err(|error| error.to_string())?;
            super::history_cline::cline_messages_projection(&document)
                .ok_or_else(|| "the document is not a Cline message list".to_string())
        }
        ReferenceNativeHistoryKind::Cursor => super::history_cursor::cursor_store_projection(path),
        other => Err(format!("{} is not a projected store", other.as_str())),
    }
}

/// Serve one page of a projected store. The projection is built off the reactor; a store that
/// cannot be projected is disclosed as same-pane output, never as an empty conversation.
async fn read_projected_page<F>(
    stream: &ReferenceHistoryStream,
    identity: &ReferenceHistoryIdentity,
    limit: usize,
    cursor: Option<&ReferenceHistoryCursor>,
    project: F,
) -> Result<ReferenceHistoryPage, ScopeError>
where
    F: FnOnce() -> Result<String, String> + Send + 'static,
{
    let stream = stream.clone();
    let identity = identity.clone();
    let cursor = cursor.cloned();
    ferryx_foundation::blocking::run_blocking(move || {
        let page = match project() {
            Ok(projection) => reference_history_page_from_window(
                &stream,
                &identity,
                0,
                projection.as_bytes(),
                limit,
                cursor.as_ref(),
            ),
            Err(reason) => ensure_history_cursor_stream(&stream, cursor.as_ref())
                .map(|()| unreadable_page(&stream, &reason)),
        };
        Ok::<_, ferryx_foundation::ipc_error::IpcError>(page)
    })
    .await
    .map_err(|error| {
        history_error(
            ScopeErrorCode::Timeout,
            format!("the transcript read did not finish: {}", error.message),
        )
    })?
}

fn scrollback_page(stream: &ReferenceHistoryStream) -> ReferenceHistoryPage {
    ReferenceHistoryPage {
        source: ReferenceHistorySource::Scrollback,
        availability: ReferenceHistoryAvailability::Scrollback,
        turns: Vec::new(),
        // Same-pane output has no older page: it is the pane's own screen, not a stream.
        cursor: None,
        has_more: false,
        generation: reference_history_generation(&stream.stream_id, None, &[]),
        unavailable_reason: Some(
            stream
                .unavailable_reason
                .clone()
                .unwrap_or_else(|| REFERENCE_SCROLLBACK_DISCLOSURE.to_string()),
        ),

        composer: None,
        selection: Default::default(),
    }
}

fn not_started_page(stream: &ReferenceHistoryStream) -> ReferenceHistoryPage {
    ReferenceHistoryPage {
        source: stream.source,
        availability: ReferenceHistoryAvailability::NotStarted,
        turns: Vec::new(),
        cursor: None,
        has_more: false,
        generation: reference_history_generation(&stream.stream_id, None, &[]),
        unavailable_reason: Some(
            stream
                .unavailable_reason
                .clone()
                .unwrap_or_else(|| REFERENCE_SCROLLBACK_DISCLOSURE.to_string()),
        ),

        composer: None,
        selection: Default::default(),
    }
}

fn unreadable_page(stream: &ReferenceHistoryStream, reason: &str) -> ReferenceHistoryPage {
    ReferenceHistoryPage {
        source: ReferenceHistorySource::Scrollback,
        availability: ReferenceHistoryAvailability::Scrollback,
        turns: Vec::new(),
        cursor: None,
        has_more: false,
        generation: reference_history_generation(&stream.stream_id, None, &[]),
        unavailable_reason: Some(format!(
            "{REFERENCE_HISTORY_UNREADABLE_REASON} ({reason}); showing this pane's own output"
        )),

        composer: None,
        selection: Default::default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reference_chat::types::{ReferencePart, ReferenceTargetRef, ReferenceTurnRole};
    use ferryx_foundation::scoped_contracts::{Epoch, TargetRef};

    /// An omo-shaped store: three human turns, each with the assistant's answer after it. Every
    /// user record carries an array content block, which is the shape the families' own
    /// `opensTurn` accepts as a turn boundary.
    const THREE_TURNS: &str = concat!(
        r#"{"type":"session","id":"sess-a","cwd":"/w","timestamp":"2026-10-06T09:00:00.000Z"}"#,
        "\n",
        r#"{"type":"message","id":"m1","timestamp":"2026-10-06T09:00:01.000Z","message":{"role":"user","content":[{"type":"text","text":"first"}]}}"#,
        "\n",
        r#"{"type":"message","id":"m2","timestamp":"2026-10-06T09:00:02.000Z","message":{"role":"assistant","content":[{"type":"text","text":"one"}]}}"#,
        "\n",
        r#"{"type":"message","id":"m3","timestamp":"2026-10-06T09:00:03.000Z","message":{"role":"user","content":[{"type":"text","text":"second"}]}}"#,
        "\n",
        r#"{"type":"message","id":"m4","timestamp":"2026-10-06T09:00:04.000Z","message":{"role":"assistant","content":[{"type":"text","text":"two"}]}}"#,
        "\n",
        r#"{"type":"message","id":"m5","timestamp":"2026-10-06T09:00:05.000Z","message":{"role":"user","content":[{"type":"text","text":"third"}]}}"#,
        "\n",
        r#"{"type":"message","id":"m6","timestamp":"2026-10-06T09:00:06.000Z","message":{"role":"assistant","content":[{"type":"text","text":"three"}]}}"#,
        "\n",
    );

    /// A home directory that cleans itself up, so a failing assertion leaves nothing behind.
    struct TempHome(PathBuf);

    impl TempHome {
        fn new() -> Self {
            let dir =
                std::env::temp_dir().join(format!("ferryx-ref-history-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&dir).expect("a temp home is creatable");
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }

        /// Write a store under the `.omo` session root, in the folder a cwd slugs to.
        fn write_session(&self, folder: &str, file: &str, body: &str) -> PathBuf {
            let dir = self
                .0
                .join(".omo")
                .join("agent")
                .join("sessions")
                .join(folder);
            std::fs::create_dir_all(&dir).expect("a session folder is creatable");
            let path = dir.join(file);
            std::fs::write(&path, body).expect("a session file is writable");
            path
        }
    }

    impl Drop for TempHome {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn target(backend: &str) -> ReferenceTargetRef {
        ReferenceTargetRef::without_provider_session(TargetRef {
            host_id: "host-a".into(),
            owner_id: "owner-a".into(),
            epoch: Epoch(11),
            backend_session_id: backend.into(),
        })
    }

    fn identity(registry: &str, backend: &str) -> ReferenceHistoryIdentity {
        ReferenceHistoryIdentity::new(target(backend), registry)
    }

    fn bound_identity(registry: &str, backend: &str, provider: &str) -> ReferenceHistoryIdentity {
        ReferenceHistoryIdentity::new(
            ReferenceTargetRef::with_provider_session(
                TargetRef {
                    host_id: "host-a".into(),
                    owner_id: "owner-a".into(),
                    epoch: Epoch(11),
                    backend_session_id: backend.into(),
                },
                provider,
            ),
            registry,
        )
    }

    fn first_text(turn: &ReferenceTurn) -> String {
        turn.parts
            .iter()
            .find_map(|part| match part {
                ReferencePart::Text { text, .. } => Some(text.clone()),
                _ => None,
            })
            .unwrap_or_default()
    }

    fn omo_stream(home: &TempHome, identity: &ReferenceHistoryIdentity) -> ReferenceHistoryStream {
        resolve_reference_history_stream(home.path(), identity, &[])
            .expect("the store resolves for its own target")
    }

    fn full_turns() -> Vec<ReferenceTurn> {
        super::super::history_parse::dispatch_reference_history(
            ReferenceNativeHistoryKind::Omo,
            THREE_TURNS.as_bytes(),
        )
        .expect("the omo reader parses its own records")
    }

    #[test]
    fn the_registry_label_decides_the_reader_and_an_unknown_one_is_never_native() {
        let home = TempHome::new();
        for (registry, kind) in [
            ("claude", ReferenceNativeHistoryKind::Claude),
            ("codex", ReferenceNativeHistoryKind::Codex),
            ("omo", ReferenceNativeHistoryKind::Omo),
            ("omp", ReferenceNativeHistoryKind::Omp),
            ("gjc", ReferenceNativeHistoryKind::Gjc),
            ("pi", ReferenceNativeHistoryKind::Pi),
            ("copilot", ReferenceNativeHistoryKind::Copilot),
            ("antigravity", ReferenceNativeHistoryKind::Antigravity),
            ("kimi", ReferenceNativeHistoryKind::Kimi),
            ("grok", ReferenceNativeHistoryKind::Grok),
            ("cline", ReferenceNativeHistoryKind::Cline),
            ("opencode", ReferenceNativeHistoryKind::Opencode),
            ("cursor-agent", ReferenceNativeHistoryKind::Cursor),
            ("crush", ReferenceNativeHistoryKind::Crush),
        ] {
            assert_eq!(
                identity(registry, "sess-1").native_kind(),
                kind,
                "{registry}"
            );
        }
        for registry in ["aider", "droid", "mimo-code", ""] {
            let scrollback =
                resolve_reference_history_stream(home.path(), &identity(registry, "sess-1"), &[])
                    .expect("a pane with no reader is still a legitimate result");
            assert_eq!(scrollback.kind, ReferenceNativeHistoryKind::Unavailable);
            assert_eq!(
                scrollback.availability,
                ReferenceHistoryAvailability::Scrollback
            );
            assert!(!scrollback.is_native());
            assert_eq!(scrollback.location, ReferenceHistoryLocation::Scrollback);
            assert!(scrollback.file_path().is_none());
            assert!(scrollback.unavailable_reason.is_some());
        }
    }

    #[test]
    fn resolve_binds_the_exact_provider_transcript_and_refuses_another_sessions_file() {
        let home = TempHome::new();
        let own = home.write_session("--w--", "2026-10-06_aaa.jsonl", THREE_TURNS);
        let other = home.write_session("--w--", "2026-10-06_bbb.jsonl", THREE_TURNS);

        let identity = bound_identity("omo", "sess-1", "aaa").with_provider_transcript_path(&own);
        let stream = omo_stream(&home, &identity);
        assert_eq!(stream.file_path(), Some(own.as_path()));
        assert_eq!(stream.availability, ReferenceHistoryAvailability::Native);
        assert_eq!(stream.source, ReferenceHistorySource::OmoTranscript);

        let wrong = bound_identity("omo", "sess-1", "aaa").with_provider_transcript_path(&other);
        let refusal = resolve_reference_history_stream(home.path(), &wrong, &[])
            .expect_err("another session's store is refused");
        assert_eq!(refusal.code, ScopeErrorCode::Forbidden);
    }

    #[test]
    fn the_first_prompt_titles_the_thread_and_a_pane_without_a_store_has_none() {
        let home = TempHome::new();
        let own = home.write_session("--w--", "2026-10-06_aaa.jsonl", THREE_TURNS);
        let bound = bound_identity("omo", "sess-1", "aaa").with_provider_transcript_path(&own);
        assert_eq!(
            reference_history_first_prompt(home.path(), &bound).as_deref(),
            Some("first")
        );
        // A torn opening record is not a prompt yet.
        let torn = home.write_session(
            "--w--",
            "2026-10-06_ccc.jsonl",
            &THREE_TURNS[..THREE_TURNS.find("\"first\"").expect("fixture")],
        );
        let torn_identity =
            bound_identity("omo", "sess-2", "ccc").with_provider_transcript_path(&torn);
        assert_eq!(
            reference_history_first_prompt(home.path(), &torn_identity),
            None
        );
        // No reader means no native store, so no thread title.
        assert_eq!(
            reference_history_first_prompt(home.path(), &identity("aider", "sess-3")),
            None
        );
    }

    #[test]
    fn a_thread_title_is_the_first_line_collapsed_and_cut() {
        assert_eq!(
            thread_title_line("\n  fix   the\tlogin bug \nmore detail").as_deref(),
            Some("fix the login bug")
        );
        assert_eq!(thread_title_line(" \n\t"), None);
        let long = "word ".repeat(40);
        let cut = thread_title_line(&long).expect("a title");
        assert!(cut.chars().count() <= FIRST_PROMPT_TITLE_CHARS);
        assert!(cut.ends_with('\u{2026}'));
        assert!(!cut.contains(" \u{2026}"));
    }

    /// Write a file under the temp home, creating its folders.
    fn write_store(home: &TempHome, relative: &str, body: &str) -> PathBuf {
        let path = home.path().join(relative);
        std::fs::create_dir_all(path.parent().expect("a parent")).expect("a store folder");
        std::fs::write(&path, body).expect("a store file");
        path
    }

    /// Make `path` strictly newer than every other file, so a recency pick would choose it.
    fn make_newest(path: &Path) {
        let later = std::time::SystemTime::now() + std::time::Duration::from_secs(3600);
        std::fs::File::options()
            .write(true)
            .open(path)
            .and_then(|file| file.set_times(std::fs::FileTimes::new().set_modified(later)))
            .expect("the decoy's mtime is settable");
    }

    // C2: a claude/codex pane whose session id was discovered binds its own store under the
    // agent's own root, not `notStarted`, and never a newer file of another session.
    #[test]
    fn every_reader_binds_its_exact_store_by_id_and_ignores_a_newer_foreign_one() {
        let own = "11111111-2222-4333-8444-555555555555";
        let other = "99999999-8888-4777-8666-555555555555";
        let cases: [(&str, String, String); 8] = [
            ("claude", format!(".claude/projects/-w/{own}.jsonl"), format!(".claude/projects/-w/{other}.jsonl")),
            (
                "codex",
                format!(".codex/sessions/2026/10/22/rollout-2026-10-22T16-07-46-{own}.jsonl"),
                format!(".codex/sessions/2026/10/22/rollout-2026-10-22T16-09-00-{other}.jsonl"),
            ),
            ("copilot", format!(".copilot/session-state/{own}.jsonl"), format!(".copilot/session-state/{other}.jsonl")),
            (
                "antigravity",
                format!(".gemini/antigravity-cli/brain/{own}/.system_generated/logs/transcript_full.jsonl"),
                format!(".gemini/antigravity-cli/brain/{other}/.system_generated/logs/transcript_full.jsonl"),
            ),
            ("kimi", format!(".kimi/sessions/aaaa/{own}/wire.jsonl"), format!(".kimi/sessions/aaaa/{other}/wire.jsonl")),
            ("grok", format!(".grok/sessions/%2Fw/{own}/updates.jsonl"), format!(".grok/sessions/%2Fw/{other}/updates.jsonl")),
            (
                "cline",
                format!(".cline/data/sessions/{own}/{own}.messages.json"),
                format!(".cline/data/sessions/{other}/{other}.messages.json"),
            ),
            ("cursor", format!(".cursor/chats/bbbb/{own}/store.db"), format!(".cursor/chats/bbbb/{other}/store.db")),
        ];
        for (registry, own_store, foreign_store) in cases {
            let home = TempHome::new();
            let mine = write_store(&home, &own_store, "{}\n");
            let decoy = write_store(&home, &foreign_store, "{}\n");
            make_newest(&decoy);

            let stream = resolve_reference_history_stream(
                home.path(),
                &bound_identity(registry, "sess-1", own),
                &[],
            )
            .unwrap_or_else(|error| panic!("{registry} resolves its own store: {error:?}"));
            assert_eq!(
                stream.availability,
                ReferenceHistoryAvailability::Native,
                "{registry}"
            );
            assert_eq!(stream.file_path(), Some(mine.as_path()), "{registry}");
            assert_eq!(
                stream.source,
                reference_history_source_for_kind(stream.kind),
                "{registry}"
            );

            // The agent's own session id (no provider id) reaches the same store.
            let agent = identity(registry, "sess-1").with_agent_session_id(own);
            let stream = resolve_reference_history_stream(home.path(), &agent, &[])
                .expect("agent id resolves");
            assert_eq!(
                stream.file_path(),
                Some(mine.as_path()),
                "{registry} by agent id"
            );

            // A known session with nothing written is notStarted, never the newer foreign store.
            std::fs::remove_file(&mine).expect("the own store is removable");
            let stream = resolve_reference_history_stream(
                home.path(),
                &bound_identity(registry, "sess-1", own),
                &[],
            )
            .expect("an unwritten session resolves");
            assert_eq!(
                stream.availability,
                ReferenceHistoryAvailability::NotStarted,
                "{registry}"
            );
            assert!(
                stream.file_path().is_none(),
                "{registry} bound {:?}",
                stream.file_path()
            );
        }
    }

    // C15/C16: the remote readers take every root from the same resolver the history dialog uses,
    // so an evidenced env override moves them too. Stated against a named environment, never the
    // process's own, so the case is deterministic under a shared test binary.
    #[test]
    fn a_store_root_env_override_moves_the_remote_readers_root() {
        let id = "11111111-2222-4333-8444-555555555555";
        let cases: [(&str, &str, String); 2] = [
            (
                "grok",
                "GROK_HOME",
                format!("sessions/%2Fw/{id}/updates.jsonl"),
            ),
            (
                "codex",
                "CODEX_HOME",
                format!("sessions/2026/10/22/rollout-2026-10-22T16-07-46-{id}.jsonl"),
            ),
        ];
        for (registry, key, relative) in cases {
            // The home-relative default root is left empty, so only the overridden root can
            // answer, and the subpath below it is still the agent's measured layout.
            let home = TempHome::new();
            let overridden = home.path().join("elsewhere").join(key);
            let mine = overridden.join(&relative);
            std::fs::create_dir_all(mine.parent().expect("a parent")).expect("an override root");
            std::fs::write(&mine, "{}\n").expect("a store file");
            let value = OsString::from(overridden.as_os_str());
            let env = |asked: &str| (asked == key).then(|| value.clone());

            let identity = bound_identity(registry, "sess-1", id);
            let stream =
                resolve_reference_history_stream_with_env(home.path(), &identity, &[], &env)
                    .unwrap_or_else(|error| panic!("{key} moves {registry}'s root: {error:?}"));
            assert_eq!(
                stream.availability,
                ReferenceHistoryAvailability::Native,
                "{key}"
            );
            assert_eq!(stream.file_path(), Some(mine.as_path()), "{key}");

            // With no override the same home answers notStarted: the default root is unchanged.
            let stream =
                resolve_reference_history_stream_with_env(home.path(), &identity, &[], &|_| None)
                    .expect("an unwritten session resolves");
            assert_eq!(
                stream.availability,
                ReferenceHistoryAvailability::NotStarted,
                "{key}"
            );
            assert!(
                stream.file_path().is_none(),
                "{key} bound {:?}",
                stream.file_path()
            );
        }
    }

    #[test]
    fn a_recorded_account_home_moves_its_providers_root_only() {
        let id = "11111111-2222-4333-8444-555555555555";
        let home = TempHome::new();
        let account = home.path().join("account-homes").join("work");
        let mine = account.join(format!(
            "sessions/2026/10/22/rollout-2026-10-22T16-07-46-{id}.jsonl"
        ));
        std::fs::create_dir_all(mine.parent().expect("a parent")).expect("an account root");
        std::fs::write(&mine, "{}\n").expect("a store file");
        let identity = bound_identity("codex", "sess-1", id);

        let codex_home = AccountHomeEnv::Codex(account.clone());
        let stream = resolve_reference_history_stream_for_account(
            home.path(),
            &identity,
            &[],
            Some(&codex_home),
            &|_| None,
        )
        .expect("the account root resolves");
        assert_eq!(stream.availability, ReferenceHistoryAvailability::Native);
        assert_eq!(stream.file_path(), Some(mine.as_path()));

        // A Claude account never moves Codex's root, and no account keeps the default root.
        let claude_home = AccountHomeEnv::Claude(account.clone());
        for account_home in [Some(&claude_home), None] {
            let stream = resolve_reference_history_stream_for_account(
                home.path(),
                &identity,
                &[],
                account_home,
                &|_| None,
            )
            .expect("an unwritten session resolves");
            assert_eq!(
                stream.availability,
                ReferenceHistoryAvailability::NotStarted
            );
        }

        let fallback = OsString::from("/fallback");
        let inherited = |key: &str| (key == "GROK_HOME").then(|| fallback.clone());
        let env = account_scoped_env(Some(&codex_home), &inherited);
        assert_eq!(env("CODEX_HOME"), Some(account.into_os_string()));
        assert_eq!(env("CLAUDE_CONFIG_DIR"), None);
        assert_eq!(env("GROK_HOME"), Some(fallback.clone()));
        assert!(recorded_account_home(None).is_none());
        assert!(recorded_account_home(Some("../escape")).is_none());
    }

    #[test]
    fn an_exact_lookup_that_finds_two_stores_for_one_id_refuses() {
        let home = TempHome::new();
        let id = "11111111-2222-4333-8444-555555555555";
        write_store(&home, &format!(".claude/projects/-a/{id}.jsonl"), "{}\n");
        write_store(&home, &format!(".claude/projects/-b/{id}.jsonl"), "{}\n");
        let refusal = resolve_reference_history_stream(
            home.path(),
            &bound_identity("claude", "sess-1", id),
            &[],
        )
        .expect_err("two stores for one id is no owner");
        assert_eq!(refusal.code, ScopeErrorCode::ControlConflict);
    }

    #[test]
    fn an_opencode_session_binds_its_rows_in_the_shared_store_only() {
        let home = TempHome::new();
        let store = home.path().join(".local/share/opencode/opencode.db");
        std::fs::create_dir_all(store.parent().expect("parent")).expect("store folder");
        {
            let connection = rusqlite::Connection::open(&store).expect("a scratch store");
            connection
                .execute_batch(
                    "CREATE TABLE session (id TEXT PRIMARY KEY);
                     INSERT INTO session VALUES ('ses_own'), ('ses_other');",
                )
                .expect("sessions");
        }
        let stream = resolve_reference_history_stream(
            home.path(),
            &bound_identity("opencode", "sess-1", "ses_own"),
            &[],
        )
        .expect("the session resolves");
        assert_eq!(
            stream.location,
            ReferenceHistoryLocation::Rows {
                store: store.clone(),
                session_id: "ses_own".into()
            }
        );
        let other = resolve_reference_history_stream(
            home.path(),
            &bound_identity("opencode", "sess-1", "ses_other"),
            &[],
        )
        .expect("the other session resolves");
        assert_ne!(
            stream.stream_id, other.stream_id,
            "two sessions of one store are two streams"
        );
        let missing = resolve_reference_history_stream(
            home.path(),
            &bound_identity("opencode", "sess-1", "ses_gone"),
            &[],
        )
        .expect("an unwritten session resolves");
        assert_eq!(
            missing.availability,
            ReferenceHistoryAvailability::NotStarted
        );
        // A provider path naming the shared database identifies no session by itself.
        let named =
            bound_identity("opencode", "sess-1", "ses_own").with_provider_transcript_path(&store);
        assert_eq!(
            resolve_reference_history_stream(home.path(), &named, &[])
                .expect("resolves")
                .location,
            stream.location
        );
    }

    #[tokio::test]
    async fn a_crush_session_binds_its_rows_in_the_indexed_project_store_only() {
        let home = TempHome::new();
        let own = "3df112d9-e56f-4f69-b8bb-c58b5d580e89";
        let mut stores = Vec::new();
        for project in ["a", "b"] {
            let data_dir = home.path().join(project).join(".crush");
            std::fs::create_dir_all(&data_dir).expect("a data dir");
            let store = data_dir.join("crush.db");
            let connection = rusqlite::Connection::open(&store).expect("a scratch store");
            connection
                .execute_batch(
                    "CREATE TABLE sessions (id TEXT PRIMARY KEY);
                     CREATE TABLE messages (id TEXT PRIMARY KEY, session_id TEXT, role TEXT, parts TEXT, created_at INTEGER);",
                )
                .expect("schema");
            stores.push((data_dir, store, connection));
        }
        // Project a holds this session; project b holds a newer, different one.
        stores[0]
            .2
            .execute("INSERT INTO sessions VALUES (?1)", [own])
            .expect("own session");
        stores[0]
            .2
            .execute(
                "INSERT INTO messages VALUES ('m1', ?1, 'user', '[{\"type\":\"text\",\"data\":{\"text\":\"SLOW please answer\"}}]', 1792652762)",
                [own],
            )
            .expect("own message");
        stores[1]
            .2
            .execute("INSERT INTO sessions VALUES ('other')", [])
            .expect("other session");
        let index = serde_json::json!({"projects": stores
            .iter()
            .map(|(data_dir, _, _)| serde_json::json!({"path": data_dir.parent(), "data_dir": data_dir}))
            .collect::<Vec<_>>()});
        write_store(
            &home,
            ".local/share/crush/projects.json",
            &index.to_string(),
        );

        let identity = bound_identity("crush", "sess-1", own);
        let stream = resolve_reference_history_stream(home.path(), &identity, &[])
            .expect("the session resolves");
        assert_eq!(
            stream.location,
            ReferenceHistoryLocation::Rows {
                store: stores[0].1.clone(),
                session_id: own.into()
            }
        );
        assert_eq!(stream.source, ReferenceHistorySource::CrushTranscript);
        let page = read_reference_history_page(&stream, &identity, 10, None)
            .await
            .expect("a page");
        assert_eq!(page.availability, ReferenceHistoryAvailability::Native);
        assert_eq!(
            page.turns.first().map(|turn| turn.parts.clone()),
            Some(vec![ReferencePart::Text {
                text: "SLOW please answer".into(),
                phase: None,
                id: None
            }])
        );
        let missing = resolve_reference_history_stream(
            home.path(),
            &bound_identity("crush", "sess-1", "gone"),
            &[],
        )
        .expect("an unwritten session resolves");
        assert_eq!(
            missing.availability,
            ReferenceHistoryAvailability::NotStarted
        );
    }

    #[tokio::test]
    async fn a_cline_document_is_paged_as_its_projected_message_list() {
        let home = TempHome::new();
        let id = "1792653340197_ys4yu";
        let path = write_store(
            &home,
            &format!(".cline/data/sessions/{id}/{id}.messages.json"),
            include_str!("../../../../crates/ferryx-remote-chat/src/fixtures/cline/history/1792653340197_ys4yu.messages.json"),
        );
        let identity = bound_identity("cline", "sess-1", id);
        let stream =
            resolve_reference_history_stream(home.path(), &identity, &[]).expect("resolves");
        assert_eq!(stream.file_path(), Some(path.as_path()));
        let page = read_reference_history_page(&stream, &identity, 2, None)
            .await
            .expect("a page");
        assert_eq!(page.availability, ReferenceHistoryAvailability::Native);
        assert_eq!(page.source, ReferenceHistorySource::ClineTranscript);
        assert!(page.has_more, "six prompts do not fit a two-boundary page");
        assert_eq!(
            page.turns.first().map(|turn| turn.role),
            Some(ReferenceTurnRole::User)
        );
        assert_eq!(
            page.turns.last().and_then(|turn| turn.parts.last()),
            Some(&ReferencePart::Text {
                text: "OK".into(),
                phase: None,
                id: None
            })
        );
        let older = read_reference_history_page(&stream, &identity, 10, page.cursor.as_ref())
            .await
            .expect("the page before");
        assert!(!older.has_more);
        assert_eq!(older.turns.len() + page.turns.len(), 12);

        std::fs::write(&path, "{\"messages\": [").expect("a torn rewrite");
        let torn = read_reference_history_page(&stream, &identity, 2, None)
            .await
            .expect("disclosed");
        assert_eq!(torn.availability, ReferenceHistoryAvailability::Scrollback);
        assert!(torn.turns.is_empty());
    }

    #[tokio::test]
    async fn a_foreign_cursor_on_an_unreadable_projection_is_refused_before_the_unreadable_page() {
        let home = TempHome::new();
        let id = "1792653340197_ys4yu";
        write_store(
            &home,
            &format!(".cline/data/sessions/{id}/{id}.messages.json"),
            "{\"messages\": [",
        );
        let identity = bound_identity("cline", "sess-1", id);
        let stream =
            resolve_reference_history_stream(home.path(), &identity, &[]).expect("resolves");
        let bare = read_reference_history_page(&stream, &identity, 2, None)
            .await
            .expect("a cursor-less unreadable projection is disclosed");
        assert_eq!(bare.availability, ReferenceHistoryAvailability::Scrollback);
        assert!(bare.turns.is_empty());

        let foreign = ReferenceHistoryCursor {
            stream_id: "foreign-stream-not-this-session".into(),
            offset: 0,
        };
        let refusal = read_reference_history_page(&stream, &identity, 2, Some(&foreign))
            .await
            .expect_err("a foreign cursor is refused before the unreadable page");
        assert_eq!(refusal.code, ScopeErrorCode::TargetExpired);
        assert!(refusal.message.contains("foreign-stream-not-this-session"));
    }

    #[test]
    fn resolve_refuses_a_provider_identity_or_path_that_is_not_usable() {
        let home = TempHome::new();
        let traversal = bound_identity("omo", "sess-1", "../etc/passwd");
        let refusal = resolve_reference_history_stream(home.path(), &traversal, &[])
            .expect_err("a traversal id is not a session id");
        assert_eq!(refusal.code, ScopeErrorCode::Forbidden);

        let relative = bound_identity("omo", "sess-1", "aaa")
            .with_provider_transcript_path("relative/2026-10-06_aaa.jsonl");
        let refusal = resolve_reference_history_stream(home.path(), &relative, &[])
            .expect_err("a relative transcript path is not usable");
        assert_eq!(refusal.code, ScopeErrorCode::Forbidden);
    }

    #[test]
    fn resolve_binds_a_cwd_only_when_this_pane_owns_it_alone() {
        let home = TempHome::new();
        let only = home.write_session("--w--", "2026-10-06_aaa.jsonl", THREE_TURNS);
        // No identity-exact hit: the pane's session id matches no store's file name.
        let identity = identity("omo", "sess-z").with_cwd("/w");
        let stream = omo_stream(&home, &identity);
        assert_eq!(stream.file_path(), Some(only.as_path()));
    }

    // rs-history-r4-1
    #[test]
    fn resolve_binds_a_windows_cwd_to_the_folder_omo_names_for_it() {
        let home = TempHome::new();
        let transcript = THREE_TURNS.replacen(r#""cwd":"/w""#, r#""cwd":"C:\\Users\\me\\app""#, 1);
        let only = home.write_session("--C--Users-me-app--", "2026-10-06_aaa.jsonl", &transcript);
        let identity = identity("omo", "sess-z").with_cwd(r"C:\Users\me\app");
        let stream = resolve_reference_history_stream(home.path(), &identity, &[])
            .expect("a Windows cwd resolves to OmO's own folder for it");
        assert_eq!(stream.file_path(), Some(only.as_path()));
    }

    // rs-history-r4-2
    #[test]
    fn the_oldest_page_of_a_tail_window_discloses_the_history_past_the_read_cap() {
        let home = TempHome::new();
        home.write_session("--w--", "2026-10-06_aaa.jsonl", THREE_TURNS);
        let identity = bound_identity("omo", "sess-1", "aaa");
        let stream = omo_stream(&home, &identity);

        // A whole-store read reaches the conversation's real beginning and says nothing.
        let starts =
            reference_history_turn_starts(ReferenceNativeHistoryKind::Omo, THREE_TURNS.as_bytes());
        let whole_oldest =
            reference_history_page_from_bytes(&stream, &identity, THREE_TURNS.as_bytes(), 3, None)
                .expect("the whole store is one page");
        assert!(whole_oldest.cursor.is_none());
        assert_eq!(whole_oldest.unavailable_reason, None);

        // A tail window that begins inside the first turn holds only turns two and three.
        let window_start = starts[1] - 10;
        let window = &THREE_TURNS.as_bytes()[window_start..];
        let newest = reference_history_page_from_window(
            &stream,
            &identity,
            window_start as u64,
            window,
            1,
            None,
        )
        .expect("the newest page of the window is served");
        assert_eq!(
            newest.unavailable_reason, None,
            "a page with an older page in the window says nothing"
        );
        let cursor = newest.cursor.expect("the window holds an older turn");
        let oldest = reference_history_page_from_window(
            &stream,
            &identity,
            window_start as u64,
            window,
            1,
            Some(&cursor),
        )
        .expect("the window's oldest page is served");
        assert_eq!(first_text(&oldest.turns[0]), "second");
        assert!(
            oldest.cursor.is_none(),
            "no byte below the window is reachable"
        );
        assert!(!oldest.has_more);
        assert_eq!(oldest.availability, ReferenceHistoryAvailability::Native);
        assert!(
            oldest
                .unavailable_reason
                .as_deref()
                .is_some_and(|reason| reason.contains("read cap")),
            "the window's oldest page must disclose the older history it cannot reach: {:?}",
            oldest.unavailable_reason
        );
    }

    // rs-history-r7-1
    #[test]
    fn a_tail_window_without_a_turn_boundary_still_serves_the_turn_it_read() {
        let home = TempHome::new();
        home.write_session("--w--", "2026-10-06_aaa.jsonl", THREE_TURNS);
        let identity = bound_identity("omo", "sess-1", "aaa");
        let stream = omo_stream(&home, &identity);

        // The window opens on the last line, an assistant record: one long turn that no prompt in
        // the window opened (the torn head line was already dropped by the window reader).
        let window_start = THREE_TURNS
            .rfind(r#"{"type":"message","id":"m6""#)
            .expect("m6 is in the fixture");
        let window = &THREE_TURNS.as_bytes()[window_start..];
        assert!(
            reference_history_turn_starts(ReferenceNativeHistoryKind::Omo, window).is_empty(),
            "the fixture window must hold no turn boundary"
        );
        let newest = reference_history_page_from_window(
            &stream,
            &identity,
            window_start as u64,
            window,
            1,
            None,
        )
        .expect("the newest page of the window is served");
        assert!(
            !newest.turns.is_empty(),
            "the live turn the window read must be shown: {:?}",
            newest.turns
        );
        assert!(newest.cursor.is_none());
        assert!(newest
            .unavailable_reason
            .as_deref()
            .is_some_and(|reason| reason.contains("read cap")));
    }

    #[test]
    fn live_owning_tail_promotes_an_open_tool_and_a_stale_page_does_not() {
        let home = TempHome::new();
        home.write_session("--w--", "2026-10-06_aaa.jsonl", THREE_TURNS);
        let identity = bound_identity("omo", "sess-1", "aaa");
        let stream = omo_stream(&home, &identity);
        let identity = identity.with_agent_running(true);
        let open = concat!(
            r#"{"type":"session","id":"sess-a","cwd":"/w","timestamp":"2026-10-06T09:00:00.000Z"}"#,
            "\n",
            r#"{"type":"message","id":"m1","timestamp":"2026-10-06T09:00:01.000Z","message":{"role":"user","content":[{"type":"text","text":"go"}]}}"#,
            "\n",
            r#"{"type":"message","id":"m2","timestamp":"2026-10-06T09:00:02.000Z","message":{"role":"assistant","content":[{"type":"toolCall","id":"c-open","name":"bash","arguments":{"command":"sleep"}}]}}"#,
            "\n",
        );
        let stored = super::super::history_omo::parse_omo_transcript(
            open,
            usize::MAX,
            false,
            &mut std::collections::HashMap::new(),
        );
        let stored_status = stored.iter().find_map(|turn| {
            turn.parts.iter().find_map(|part| match part {
                ReferencePart::Tool { status, .. } => *status,
                _ => None,
            })
        });
        assert_eq!(
            stored_status,
            Some(ReferenceToolStatus::Unverifiable),
            "a reader without a live owning tail does not invent running"
        );
        let page = reference_history_page_from_bytes(&stream, &identity, open.as_bytes(), 10, None)
            .expect("the owning tail page");
        let live_status = page.turns.iter().find_map(|turn| {
            turn.parts.iter().find_map(|part| match part {
                ReferencePart::Tool { status, .. } => *status,
                _ => None,
            })
        });
        assert_eq!(live_status, Some(ReferenceToolStatus::Running));

        let stale = format!(
            "{open}{{\"type\":\"message\",\"id\":\"m3\",\"timestamp\":\"2026-10-06T09:00:03.000Z\",\"message\":{{\"role\":\"user\",\"content\":[{{\"type\":\"text\",\"text\":\"later\"}}]}}}}\n"
        );
        let later = stale
            .find(r#"{"type":"message","id":"m3""#)
            .expect("later turn");
        let cursor = ReferenceHistoryCursor {
            stream_id: stream.stream_id.clone(),
            offset: later as u64,
        };
        let older = reference_history_page_from_bytes(
            &stream,
            &identity,
            stale.as_bytes(),
            10,
            Some(&cursor),
        )
        .expect("the page that ends before the tail");
        let stale_status = older.turns.iter().find_map(|turn| {
            turn.parts.iter().find_map(|part| match part {
                ReferencePart::Tool { status, .. } => *status,
                _ => None,
            })
        });
        assert_eq!(stale_status, Some(ReferenceToolStatus::Unverifiable));
    }

    #[test]
    fn tail_page_without_a_live_agent_stays_unverifiable() {
        let home = TempHome::new();
        home.write_session("--w--", "2026-10-06_aaa.jsonl", THREE_TURNS);
        let identity = bound_identity("omo", "sess-1", "aaa");
        assert!(
            !identity.agent_running,
            "an unknown or exited agent is not live"
        );
        let stream = omo_stream(&home, &identity);
        let open = concat!(
            r#"{"type":"session","id":"sess-a","cwd":"/w","timestamp":"2026-10-06T09:00:00.000Z"}"#,
            "\n",
            r#"{"type":"message","id":"m1","timestamp":"2026-10-06T09:00:01.000Z","message":{"role":"user","content":[{"type":"text","text":"go"}]}}"#,
            "\n",
            r#"{"type":"message","id":"m2","timestamp":"2026-10-06T09:00:02.000Z","message":{"role":"assistant","content":[{"type":"toolCall","id":"c-open","name":"bash","arguments":{"command":"sleep"}}]}}"#,
            "\n",
        );
        let page = reference_history_page_from_bytes(&stream, &identity, open.as_bytes(), 10, None)
            .expect("the tail page of an exited session");
        let status = page.turns.iter().find_map(|turn| {
            turn.parts.iter().find_map(|part| match part {
                ReferencePart::Tool { status, .. } => *status,
                _ => None,
            })
        });
        assert_eq!(status, Some(ReferenceToolStatus::Unverifiable));
    }

    #[test]
    fn resolve_refuses_a_cwd_two_live_sessions_share() {
        let home = TempHome::new();
        home.write_session("--w--", "2026-10-06_aaa.jsonl", THREE_TURNS);
        let identity = identity("omo", "sess-z").with_cwd("/w");
        let siblings = [ReferenceHistorySibling::new(
            "sess-other",
            Some("/w".into()),
        )];
        let refusal = resolve_reference_history_stream(home.path(), &identity, &siblings)
            .expect_err("a shared cwd has no single owner");
        assert_eq!(refusal.code, ScopeErrorCode::ControlConflict);
        assert!(refusal.message.contains("sess-other"));

        let elsewhere = [ReferenceHistorySibling::new(
            "sess-other",
            Some("/other".into()),
        )];
        assert!(resolve_reference_history_stream(home.path(), &identity, &elsewhere).is_ok());
    }

    #[test]
    fn resolve_refuses_a_cwd_that_holds_more_than_one_candidate() {
        let home = TempHome::new();
        home.write_session("--w--", "2026-10-06_aaa.jsonl", THREE_TURNS);
        home.write_session("--w--", "2026-10-06_bbb.jsonl", THREE_TURNS);
        let identity = identity("omo", "sess-z").with_cwd("/w");
        let refusal = resolve_reference_history_stream(home.path(), &identity, &[])
            .expect_err("two candidates and no identity match is an ambiguous owner");
        assert_eq!(refusal.code, ScopeErrorCode::ControlConflict);
        assert!(refusal.message.contains('2'));
    }

    #[test]
    fn cwd_fallback_refuses_a_transcript_from_a_colliding_cwd_slug() {
        let home = TempHome::new();
        let cwd = "/work/a/b";
        let other_cwd = "/work/a-b";
        let folder = super::super::history_omo::omo_session_folder(cwd);
        assert_eq!(
            folder,
            super::super::history_omo::omo_session_folder(other_cwd)
        );
        let body = serde_json::json!({"type": "session", "id": "old", "cwd": other_cwd});
        home.write_session(&folder, "old.jsonl", &format!("{body}\n"));
        let identity = identity("omo", "sess-live").with_cwd(cwd);

        let refusal = resolve_reference_history_stream(home.path(), &identity, &[])
            .expect_err("a colliding slug is not exact cwd ownership");

        assert_eq!(refusal.code, ScopeErrorCode::NotFound);
    }

    #[test]
    fn cwd_fallback_selects_only_the_exact_header_among_colliding_slugs() {
        let home = TempHome::new();
        let cwd = "/work/a/b";
        let folder = super::super::history_omo::omo_session_folder(cwd);
        let other = serde_json::json!({"type": "session", "id": "old", "cwd": "/work/a-b"});
        let own = serde_json::json!({"type": "session", "id": "own", "cwd": cwd});
        home.write_session(&folder, "old.jsonl", &format!("{other}\n"));
        let path = home.write_session(&folder, "own.jsonl", &format!("{own}\n"));
        let identity = identity("omo", "sess-live").with_cwd(cwd);

        let stream = resolve_reference_history_stream(home.path(), &identity, &[])
            .expect("the exact cwd header identifies the only candidate");

        assert_eq!(stream.file_path(), Some(path.as_path()));
    }

    #[test]
    fn cwd_fallback_refuses_missing_malformed_and_non_session_headers() {
        for body in [
            "",
            "not json\n",
            r#"{"type":"message","id":"old","cwd":"/w"}"#,
        ] {
            let home = TempHome::new();
            home.write_session("--w--", "old.jsonl", body);
            let identity = identity("omo", "sess-live").with_cwd("/w");

            let refusal = resolve_reference_history_stream(home.path(), &identity, &[])
                .expect_err("a transcript without a valid cwd header has no proven owner");

            assert_eq!(refusal.code, ScopeErrorCode::NotFound);
        }
    }

    #[test]
    fn resolve_reports_not_started_when_the_identity_is_known_and_nothing_was_written() {
        let home = TempHome::new();
        let identity = bound_identity("omo", "sess-1", "sess-never-written");
        let stream = omo_stream(&home, &identity);
        assert_eq!(
            stream.availability,
            ReferenceHistoryAvailability::NotStarted
        );
        assert_eq!(stream.location, ReferenceHistoryLocation::NotStarted);
        assert!(stream.file_path().is_none());
        assert!(!stream.is_native());
    }

    #[test]
    fn resolve_refuses_a_pane_nothing_identifies() {
        let home = TempHome::new();
        let refusal =
            resolve_reference_history_stream(home.path(), &identity("omo", "sess-1"), &[])
                .expect_err("no identity and no cwd is not a store");
        assert_eq!(refusal.code, ScopeErrorCode::NotFound);
    }

    #[test]
    fn the_owner_check_refuses_a_rotated_target_and_a_foreign_provider() {
        let home = TempHome::new();
        home.write_session("--w--", "2026-10-06_aaa.jsonl", THREE_TURNS);
        let identity = bound_identity("omo", "sess-1", "aaa");
        let stream = omo_stream(&home, &identity);
        assert!(ensure_reference_history_owner(&stream, &identity).is_ok());

        let rotated = ReferenceHistoryIdentity::new(
            ReferenceTargetRef::with_provider_session(
                TargetRef {
                    epoch: Epoch(12),
                    ..identity.target.target.clone()
                },
                "aaa",
            ),
            "omo",
        );
        assert_eq!(
            ensure_reference_history_owner(&stream, &rotated)
                .unwrap_err()
                .code,
            ScopeErrorCode::TargetExpired
        );

        let foreign = bound_identity("omo", "sess-1", "bbb");
        assert_eq!(
            ensure_reference_history_owner(&stream, &foreign)
                .unwrap_err()
                .code,
            ScopeErrorCode::Forbidden
        );

        let other_reader = bound_identity("codex", "sess-1", "aaa");
        assert_eq!(
            ensure_reference_history_owner(&stream, &other_reader)
                .unwrap_err()
                .code,
            ScopeErrorCode::Forbidden
        );
    }

    #[test]
    fn turn_starts_land_on_the_families_own_turn_predicates() {
        let user = r#"{"type":"message","message":{"role":"user","content":[{"type":"text","text":"hi"}]}}"#;
        let assistant = r#"{"type":"message","message":{"role":"assistant","content":[{"type":"text","text":"hi"}]}}"#;
        let claude_user = r#"{"type":"user","message":{"content":[{"type":"text","text":"hi"}]}}"#;
        let claude_assistant =
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"hi"}]}}"#;
        let codex_start = r#"{"type":"event_msg","payload":{"type":"task_started"}}"#;
        let codex_other = r#"{"type":"event_msg","payload":{"type":"agent_message"}}"#;

        for kind in [
            ReferenceNativeHistoryKind::Omo,
            ReferenceNativeHistoryKind::Omp,
            ReferenceNativeHistoryKind::Gjc,
            ReferenceNativeHistoryKind::Pi,
        ] {
            assert!(
                reference_history_line_opens_turn(kind, user),
                "{}",
                kind.as_str()
            );
            assert!(
                !reference_history_line_opens_turn(kind, assistant),
                "{}",
                kind.as_str()
            );
        }
        assert!(reference_history_line_opens_turn(
            ReferenceNativeHistoryKind::Claude,
            claude_user
        ));
        assert!(!reference_history_line_opens_turn(
            ReferenceNativeHistoryKind::Claude,
            claude_assistant
        ));
        assert!(reference_history_line_opens_turn(
            ReferenceNativeHistoryKind::Codex,
            codex_start
        ));
        assert!(!reference_history_line_opens_turn(
            ReferenceNativeHistoryKind::Codex,
            codex_other
        ));
        for (kind, opens, continues) in [
            (
                ReferenceNativeHistoryKind::Copilot,
                r#"{"type":"user.message","data":{"content":"hi"}}"#,
                r#"{"type":"assistant.message","data":{"content":"hi"}}"#,
            ),
            (
                ReferenceNativeHistoryKind::Antigravity,
                r#"{"type":"USER_INPUT","content":"<USER_REQUEST>\nhi\n</USER_REQUEST>"}"#,
                r#"{"type":"PLANNER_RESPONSE","content":"hi"}"#,
            ),
            (
                ReferenceNativeHistoryKind::Kimi,
                r#"{"message":{"type":"TurnBegin","payload":{"user_input":"hi"}}}"#,
                r#"{"message":{"type":"ContentPart","payload":{"type":"text","text":"hi"}}}"#,
            ),
            (
                ReferenceNativeHistoryKind::Grok,
                r#"{"params":{"update":{"sessionUpdate":"user_message_chunk","content":{"text":"hi"}}}}"#,
                r#"{"params":{"update":{"sessionUpdate":"agent_message_chunk","content":{"text":"hi"}}}}"#,
            ),
            (
                ReferenceNativeHistoryKind::Cline,
                r#"{"role":"user","content":[{"type":"text","text":"hi"}]}"#,
                r#"{"role":"user","content":[{"type":"tool_result","tool_use_id":"c1"}]}"#,
            ),
            (
                ReferenceNativeHistoryKind::Opencode,
                r#"{"info":{"role":"user"},"parts":[{"type":"text","text":"hi"}]}"#,
                r#"{"info":{"role":"assistant"},"parts":[{"type":"text","text":"hi"}]}"#,
            ),
            (
                ReferenceNativeHistoryKind::Cursor,
                r#"{"role":"user","content":"<user_query>\nhi\n</user_query>"}"#,
                r#"{"role":"user","content":"<user_info>\nctx\n</user_info>"}"#,
            ),
        ] {
            assert!(
                reference_history_line_opens_turn(kind, opens),
                "{}",
                kind.as_str()
            );
            assert!(
                !reference_history_line_opens_turn(kind, continues),
                "{}",
                kind.as_str()
            );
        }
        assert!(!reference_history_line_opens_turn(
            ReferenceNativeHistoryKind::Unavailable,
            user
        ));

        // The offsets are real positions in the bytes, and they are the three user records.
        let starts =
            reference_history_turn_starts(ReferenceNativeHistoryKind::Omo, THREE_TURNS.as_bytes());
        assert_eq!(starts.len(), 3);
        let lines: Vec<&str> = THREE_TURNS.lines().collect();
        for (index, start) in starts.iter().enumerate() {
            let expected: usize = lines[..index * 2 + 1]
                .iter()
                .map(|line| line.len() + 1)
                .sum();
            assert_eq!(*start, expected, "boundary {index}");
            assert!(lines[index * 2 + 1].contains(r#""role":"user""#));
        }
    }

    #[test]
    fn a_page_carries_the_newest_turns_and_the_cursor_for_the_page_before() {
        let home = TempHome::new();
        home.write_session("--w--", "2026-10-06_aaa.jsonl", THREE_TURNS);
        let identity = bound_identity("omo", "sess-1", "aaa");
        let stream = omo_stream(&home, &identity);

        let page =
            reference_history_page_from_bytes(&stream, &identity, THREE_TURNS.as_bytes(), 2, None)
                .expect("the newest page is served");
        assert_eq!(page.availability, ReferenceHistoryAvailability::Native);
        assert_eq!(page.source, ReferenceHistorySource::OmoTranscript);
        assert!(page.is_native());
        assert_eq!(page.disclosure(), None);
        assert_eq!(page.unavailable_reason, None);
        assert!(page.has_more);

        let starts =
            reference_history_turn_starts(ReferenceNativeHistoryKind::Omo, THREE_TURNS.as_bytes());
        let cursor = page.cursor.expect("an older page exists");
        assert_eq!(cursor.stream_id, stream.stream_id);
        assert_eq!(cursor.offset, starts[1] as u64);

        // The page never splits a turn: it starts on the boundary it names.
        assert_eq!(page.turns[0].role, ReferenceTurnRole::User);
        assert_eq!(first_text(&page.turns[0]), "second");
        assert_eq!(
            page.turns.len(),
            4,
            "the boundary's turn and what followed it"
        );
    }

    #[test]
    fn paging_the_whole_stream_reassembles_it_once_in_order() {
        let home = TempHome::new();
        home.write_session("--w--", "2026-10-06_aaa.jsonl", THREE_TURNS);
        let identity = bound_identity("omo", "sess-1", "aaa");
        let stream = omo_stream(&home, &identity);

        let mut collected: Vec<ReferenceTurn> = Vec::new();
        let mut cursor: Option<ReferenceHistoryCursor> = None;
        let mut pages = 0;
        loop {
            let page = reference_history_page_from_bytes(
                &stream,
                &identity,
                THREE_TURNS.as_bytes(),
                1,
                cursor.as_ref(),
            )
            .expect("every page is served");
            let mut oldest_first = page.turns;
            oldest_first.extend(collected);
            collected = oldest_first;
            pages += 1;
            cursor = page.cursor;
            assert!(pages <= 4, "paging must terminate");
            if cursor.is_none() {
                break;
            }
        }

        assert_eq!(pages, 3, "one page per human turn");
        clear_reference_anchor_ids(&mut collected);
        let mut expected = full_turns();
        clear_reference_anchor_ids(&mut expected);
        assert_eq!(
            collected, expected,
            "no turn is duplicated and none is dropped"
        );
    }

    #[test]
    fn a_cursor_minted_against_another_stream_is_refused() {
        let home = TempHome::new();
        home.write_session("--w--", "2026-10-06_aaa.jsonl", THREE_TURNS);
        let identity = bound_identity("omo", "sess-1", "aaa");
        let stream = omo_stream(&home, &identity);

        let foreign = ReferenceHistoryCursor {
            stream_id: "omo:0123456789abcdef".into(),
            offset: 10,
        };
        let refusal = reference_history_page_from_bytes(
            &stream,
            &identity,
            THREE_TURNS.as_bytes(),
            2,
            Some(&foreign),
        )
        .expect_err("a cursor from another stream is never re-anchored");
        assert_eq!(refusal.code, ScopeErrorCode::TargetExpired);
        assert!(refusal.message.contains(&stream.stream_id));
    }

    #[test]
    fn a_foreign_cursor_on_a_not_started_stream_is_refused_before_the_empty_page() {
        let home = TempHome::new();
        let unwritten = bound_identity("omo", "sess-1", "sess-never-written");
        let stream = omo_stream(&home, &unwritten);
        assert_eq!(
            stream.availability,
            ReferenceHistoryAvailability::NotStarted
        );

        let bare = reference_history_page_from_bytes(&stream, &unwritten, b"", 20, None)
            .expect("a cursor-less not-started read is the not-started page");
        assert_eq!(bare.availability, ReferenceHistoryAvailability::NotStarted);
        assert!(bare.turns.is_empty());

        let foreign = ReferenceHistoryCursor {
            stream_id: "foreign-stream-not-this-session".into(),
            offset: 0,
        };
        let refusal =
            reference_history_page_from_bytes(&stream, &unwritten, b"", 20, Some(&foreign))
                .expect_err("a cursor from another stream is never answered as not-started");
        assert_eq!(refusal.code, ScopeErrorCode::TargetExpired);
        assert!(refusal.message.contains("foreign-stream-not-this-session"));
    }

    #[test]
    fn a_cursor_past_the_stream_or_before_the_window_is_refused() {
        let home = TempHome::new();
        home.write_session("--w--", "2026-10-06_aaa.jsonl", THREE_TURNS);
        let identity = bound_identity("omo", "sess-1", "aaa");
        let stream = omo_stream(&home, &identity);

        let rotated = ReferenceHistoryCursor {
            stream_id: stream.stream_id.clone(),
            offset: THREE_TURNS.len() as u64 + 1,
        };
        assert_eq!(
            reference_history_page_from_bytes(
                &stream,
                &identity,
                THREE_TURNS.as_bytes(),
                2,
                Some(&rotated)
            )
            .unwrap_err()
            .code,
            ScopeErrorCode::TargetExpired
        );

        let below = ReferenceHistoryCursor {
            stream_id: stream.stream_id.clone(),
            offset: 4,
        };
        assert_eq!(
            reference_history_page_from_window(
                &stream,
                &identity,
                64,
                THREE_TURNS.as_bytes(),
                2,
                Some(&below)
            )
            .unwrap_err()
            .code,
            ScopeErrorCode::TargetExpired
        );
    }

    #[test]
    fn the_limit_is_bounded_and_zero_is_refused() {
        assert_eq!(
            normalize_reference_history_limit(0).unwrap_err().code,
            ScopeErrorCode::InvalidRequest
        );
        assert_eq!(normalize_reference_history_limit(1).unwrap(), 1);
        assert_eq!(
            normalize_reference_history_limit(REFERENCE_HISTORY_MAX_LIMIT).unwrap(),
            REFERENCE_HISTORY_MAX_LIMIT
        );
        assert_eq!(
            normalize_reference_history_limit(REFERENCE_HISTORY_MAX_LIMIT * 4).unwrap(),
            REFERENCE_HISTORY_MAX_LIMIT
        );
    }

    #[test]
    fn scrollback_and_not_started_pages_carry_no_older_cursor() {
        let home = TempHome::new();
        let scrollback =
            resolve_reference_history_stream(home.path(), &identity("droid", "s1"), &[])
                .expect("a pane with no reader resolves to its own output");
        let page =
            reference_history_page_from_bytes(&scrollback, &identity("droid", "s1"), b"", 50, None)
                .expect("a scrollback page is served");
        assert_eq!(page.availability, ReferenceHistoryAvailability::Scrollback);
        assert_eq!(page.source, ReferenceHistorySource::Scrollback);
        assert!(page.turns.is_empty());
        assert!(page.cursor.is_none());
        assert!(!page.has_more);
        assert!(page.disclosure().is_some());
        assert!(page.unavailable_reason.is_some());
        assert!(!page.can_reach_provider_read(&scrollback.owner));

        let unwritten = bound_identity("omo", "sess-1", "sess-never-written");
        let stream = omo_stream(&home, &unwritten);
        let page = reference_history_page_from_bytes(&stream, &unwritten, b"", 50, None)
            .expect("an unwritten session is served");
        assert_eq!(page.availability, ReferenceHistoryAvailability::NotStarted);
        assert!(page.turns.is_empty());
        assert!(page.cursor.is_none());
        assert!(!page.has_more);
        assert!(page.disclosure().is_some());
    }

    fn pi_entry(id: &str, parent: &str, role: &str, text: &str) -> String {
        let content = if role == "user" {
            serde_json::json!(text)
        } else {
            serde_json::json!([{ "type": "text", "text": text }])
        };
        let mut line = serde_json::json!({
            "type": "message",
            "id": id,
            "parentId": parent,
            "timestamp": "2026-10-06T10:00:01.000Z",
            "message": { "role": role, "content": content, "stopReason": "stop" },
        })
        .to_string();
        line.push('\n');
        line
    }

    #[test]
    fn a_pi_cursor_minted_before_a_tree_is_refused_not_reanchored_onto_the_new_branch() {
        let home = TempHome::new();
        let mut store = String::from(
            "{\"type\":\"session\",\"version\":\"0.87.1\",\"cwd\":\"/w\",\"timestamp\":\"2026-10-06T10:00:00.000Z\"}\n",
        );
        store += &pi_entry("u1", "session", "user", "one");
        store += &pi_entry("a1", "u1", "assistant", "answer one");
        store += &pi_entry("u2", "a1", "user", "two");
        store += &pi_entry("a2", "u2", "assistant", "answer two");
        store += &pi_entry("u3", "a2", "user", "three");
        store += &pi_entry("a3", "u3", "assistant", "answer three");
        home.write_session("--w--", "2026-10-06_aaa.jsonl", &store);
        let identity = bound_identity("pi", "sess-1", "aaa");
        let stream = omo_stream(&home, &identity);
        assert_eq!(stream.kind, ReferenceNativeHistoryKind::Pi);

        let newest =
            reference_history_page_from_bytes(&stream, &identity, store.as_bytes(), 1, None)
                .expect("the newest page is served");
        let cursor = newest.cursor.expect("an older page exists");
        // The cursor still works while the branch it was minted on is the live one.
        let older = reference_history_page_from_bytes(
            &stream,
            &identity,
            store.as_bytes(),
            1,
            Some(&cursor),
        )
        .expect("an unchanged branch keeps its cursor");
        assert_eq!(first_text(&older.turns[0]), "two");

        // `/tree` back to a1, then a new exchange long enough that the new branch view reaches
        // past the old cursor's offset.
        store += &pi_entry("u4", "a1", "user", &"four ".repeat(80));
        store += &pi_entry("a4", "u4", "assistant", &"answer four ".repeat(80));
        let after = reference_history_page_from_bytes(
            &stream,
            &identity,
            store.as_bytes(),
            1,
            Some(&cursor),
        );
        match after {
            Err(refusal) => assert_eq!(refusal.code, ScopeErrorCode::TargetExpired),
            Ok(page) => panic!(
                "a cursor from the abandoned branch was re-anchored onto the new one: {:?}",
                page.turns.iter().map(first_text).collect::<Vec<_>>()
            ),
        }

        // A cursor minted on the new branch pages it exactly.
        let newest =
            reference_history_page_from_bytes(&stream, &identity, store.as_bytes(), 1, None)
                .expect("the new branch is served");
        assert_eq!(first_text(&newest.turns[0]), "four ".repeat(80));
        let cursor = newest.cursor.expect("the new branch has older turns");
        let older = reference_history_page_from_bytes(
            &stream,
            &identity,
            store.as_bytes(),
            1,
            Some(&cursor),
        )
        .expect("the live branch's own cursor is honoured");
        assert_eq!(first_text(&older.turns[0]), "one");
        assert!(!older.has_more);
    }

    #[test]
    fn a_pi_tree_that_cannot_be_projected_is_disclosed_rather_than_invented() {
        let home = TempHome::new();
        home.write_session(
            "--w--",
            "2026-10-06_aaa.jsonl",
            "not an entry tree at all\n",
        );
        let identity = bound_identity("pi", "sess-1", "aaa");
        let stream = omo_stream(&home, &identity);
        let page = reference_history_page_from_bytes(
            &stream,
            &identity,
            b"not an entry tree at all\n",
            10,
            None,
        )
        .expect("an unprojectable tree is disclosed, not an error");
        assert_eq!(page.availability, ReferenceHistoryAvailability::Scrollback);
        assert_eq!(page.source, ReferenceHistorySource::Scrollback);
        assert!(
            page.turns.is_empty(),
            "a branch nobody could walk is never approximated"
        );
        assert!(
            page.unavailable_reason.as_deref().is_some_and(
                |reason| reason.contains(super::super::history_pi::PI_BRANCH_UNREADABLE)
            ),
            "{:?}",
            page.unavailable_reason
        );
    }

    #[test]
    fn a_remote_reader_reports_the_window_its_size_line_names() {
        let home = TempHome::new();
        home.write_session("--w--", "2026-10-06_aaa.jsonl", THREE_TURNS);
        let identity = bound_identity("omo", "sess-1", "aaa");
        let stream = omo_stream(&home, &identity);

        let whole = format!("{}\n{THREE_TURNS}", THREE_TURNS.len());
        let from_remote =
            reference_history_page_from_remote_bytes(&stream, &identity, whole.as_bytes(), 2, None)
                .expect("a whole-store answer is served");
        let from_bytes =
            reference_history_page_from_bytes(&stream, &identity, THREE_TURNS.as_bytes(), 2, None)
                .expect("the same page from bytes");
        assert_eq!(from_remote, from_bytes);

        let tail_start = THREE_TURNS.len() - 120;
        let tail = format!("{}\n{}", THREE_TURNS.len(), &THREE_TURNS[tail_start..]);
        let page =
            reference_history_page_from_remote_bytes(&stream, &identity, tail.as_bytes(), 2, None)
                .expect("a tail answer is served");
        assert!(
            !page.has_more,
            "the reader holds no older bytes to page from"
        );
        let below = ReferenceHistoryCursor {
            stream_id: stream.stream_id.clone(),
            offset: 4,
        };
        assert_eq!(
            reference_history_page_from_remote_bytes(
                &stream,
                &identity,
                tail.as_bytes(),
                2,
                Some(&below)
            )
            .unwrap_err()
            .code,
            ScopeErrorCode::TargetExpired
        );

        let sizeless = reference_history_page_from_remote_bytes(&stream, &identity, b"", 2, None)
            .expect_err("an answer with no size line is not a page");
        assert_eq!(sizeless.code, ScopeErrorCode::InvalidRequest);
    }

    #[test]
    fn a_bounded_window_drops_the_torn_first_line() {
        let home = TempHome::new();
        let path = home.write_session("--w--", "2026-10-06_aaa.jsonl", THREE_TURNS);
        let window = read_reference_history_window(&path, ReferenceNativeHistoryKind::Omo)
            .expect("a small store is read whole");
        assert_eq!(window.start, 0);
        assert_eq!(window.bytes, THREE_TURNS.as_bytes());

        let missing = read_reference_history_window(
            &path.with_extension("gone"),
            ReferenceNativeHistoryKind::Omo,
        )
        .expect_err("a store that is not there is not readable");
        assert_eq!(missing.code, ScopeErrorCode::NotFound);
    }

    #[test]
    fn an_append_does_not_rotate_the_generation_and_a_truncation_does() {
        let tracker = ReferenceHistoryGenerationTracker::new();
        let stream_id = "omo:0123456789abcdef";
        let turns = full_turns();

        let first = tracker.observe(stream_id, Some("provider-1"), &turns);
        assert_eq!(
            tracker.observe(stream_id, Some("provider-1"), &turns),
            first,
            "observing the same stream twice is not a change"
        );

        // The page reader hands the whole stream over every time, so a page cannot look like a
        // change to the client's fence.
        let mut appended = turns.clone();
        appended.push(turns[0].clone());
        assert_eq!(
            tracker.observe(stream_id, Some("provider-1"), &appended),
            first,
            "an append extends the known prefix and keeps the incarnation"
        );

        assert_ne!(
            tracker.observe(stream_id, Some("provider-1"), &turns[..2]),
            first,
            "a shorter stream is a truncation, and a truncation rotates"
        );
    }

    #[test]
    fn a_prefix_rewrite_a_truncation_a_head_removal_and_a_provider_change_rotate() {
        let stream_id = "omo:0123456789abcdef";
        let turns = full_turns();
        let base =
            ReferenceHistoryGenerationTracker::new().observe(stream_id, Some("provider-1"), &turns);

        let mut rewritten = turns.clone();
        rewritten[1].parts = vec![ReferencePart::Text {
            text: "rewritten".into(),
            phase: None,
            id: None,
        }];
        let rewrite = ReferenceHistoryGenerationTracker::new();
        let rewrite_base = rewrite.observe(stream_id, Some("provider-1"), &turns);
        assert_ne!(
            rewrite_base, base,
            "a new tracker takes the next incarnation and does not reuse one"
        );
        assert_eq!(
            rewrite.observe(stream_id, Some("provider-1"), &turns),
            rewrite_base,
            "observing the same stream again is not a change"
        );
        assert_ne!(
            rewrite.observe(stream_id, Some("provider-1"), &rewritten),
            rewrite_base,
            "a rewritten existing turn rotates"
        );

        let mut truncated = turns.clone();
        truncated.pop();
        let truncation = ReferenceHistoryGenerationTracker::new();
        let truncation_base = truncation.observe(stream_id, Some("provider-1"), &turns);
        assert_ne!(
            truncation_base, rewrite_base,
            "a new tracker does not reuse an incarnation"
        );
        assert_eq!(
            truncation.observe(stream_id, Some("provider-1"), &turns),
            truncation_base,
            "observing the same stream again is not a change"
        );
        assert_ne!(
            truncation.observe(stream_id, Some("provider-1"), &truncated),
            truncation_base,
            "a shorter stream rotates"
        );

        let without_head = turns[1..].to_vec();
        let head_removal = ReferenceHistoryGenerationTracker::new();
        let head_base = head_removal.observe(stream_id, Some("provider-1"), &turns);
        assert_ne!(
            head_base, truncation_base,
            "a new tracker does not reuse an incarnation"
        );
        assert_eq!(
            head_removal.observe(stream_id, Some("provider-1"), &turns),
            head_base,
            "observing the same stream again is not a change"
        );
        assert_ne!(
            head_removal.observe(stream_id, Some("provider-1"), &without_head),
            head_base,
            "dropping the first turn shifts the chain and rotates"
        );

        let provider_change = ReferenceHistoryGenerationTracker::new();
        let provider_base = provider_change.observe(stream_id, Some("provider-1"), &turns);
        assert_ne!(
            provider_base, head_base,
            "a new tracker does not reuse an incarnation"
        );
        assert_eq!(
            provider_change.observe(stream_id, Some("provider-1"), &turns),
            provider_base,
            "observing the same stream again is not a change"
        );
        assert_ne!(
            provider_change.observe(stream_id, Some("provider-2"), &turns),
            provider_base,
            "another provider session is another conversation"
        );
    }

    #[test]
    fn a_stream_without_a_provider_identity_keeps_a_genesis_generation() {
        let turns = full_turns();
        let stream_id = "omo:0123456789abcdef";
        let genesis = reference_history_genesis_generation(stream_id, turns.first());
        assert_eq!(
            genesis,
            reference_history_genesis_generation(stream_id, turns.first())
        );
        assert!(genesis.starts_with(stream_id));

        let rewritten = ReferencePart::Text {
            text: "different".into(),
            phase: None,
            id: None,
        };
        let mut other = turns[0].clone();
        other.parts = vec![rewritten];
        assert_ne!(
            genesis,
            reference_history_genesis_generation(stream_id, Some(&other))
        );
        assert!(reference_history_genesis_generation(stream_id, None).starts_with(stream_id));
    }

    #[test]
    fn a_native_page_reaches_provider_read_only_with_an_identified_provider_session() {
        let home = TempHome::new();
        home.write_session("--w--", "2026-10-06_aaa.jsonl", THREE_TURNS);
        let bound = bound_identity("omo", "sess-1", "aaa");
        let stream = omo_stream(&home, &bound);
        let page =
            reference_history_page_from_bytes(&stream, &bound, THREE_TURNS.as_bytes(), 5, None)
                .expect("the page is served");
        assert!(page.can_reach_provider_read(&stream.owner));

        // The same store, with no provider identity: `transcript_path_for_session` matches a
        // store by the session id in its own file name, so the backend session id that resolves
        // this store is the id the store is named with (`aaa`) — the daemon's backend session id
        // is the agent's own session id in the common case.
        let unbound = identity("omo", "aaa");
        let stream = resolve_reference_history_stream(home.path(), &unbound, &[])
            .expect("the backend session id resolves the same store");
        let page =
            reference_history_page_from_bytes(&stream, &unbound, THREE_TURNS.as_bytes(), 5, None)
                .expect("the page is served");
        assert!(page.is_native());
        assert!(
            !page.can_reach_provider_read(&stream.owner),
            "an unbound target stops at accepted"
        );
    }

    fn omo_line(role: &str, text: &str) -> String {
        serde_json::json!({
            "type": "message",
            "message": {"role": role, "content": [{"type": "text", "text": text}]}
        })
        .to_string()
    }

    fn joined(lines: &[String]) -> String {
        lines.iter().map(|line| format!("{line}\n")).collect()
    }

    // rs-history-core-1
    #[test]
    fn a_claude_page_keeps_every_turn_its_boundaries_hold() {
        let home = TempHome::new();
        let mut body = String::new();
        for index in 1..=150 {
            body.push_str(
                &serde_json::json!({
                    "type": "user",
                    "message": {"role": "user", "content": format!("prompt {index}")}
                })
                .to_string(),
            );
            body.push('\n');
            body.push_str(
                &serde_json::json!({
                    "type": "assistant",
                    "message": {"role": "assistant", "content": [{"type": "text", "text": format!("answer {index}")}]}
                })
                .to_string(),
            );
            body.push('\n');
        }
        let path = home.path().join("aaa.jsonl");
        std::fs::write(&path, &body).expect("a claude store is writable");
        let identity =
            bound_identity("claude", "sess-1", "aaa").with_provider_transcript_path(&path);
        let stream = resolve_reference_history_stream(home.path(), &identity, &[])
            .expect("the named claude store resolves");
        assert_eq!(stream.kind, ReferenceNativeHistoryKind::Claude);

        let page =
            reference_history_page_from_bytes(&stream, &identity, body.as_bytes(), 200, None)
                .expect("the page is served");
        assert_eq!(
            page.turns.len(),
            300,
            "every turn the page's boundaries hold is served"
        );
        assert_eq!(first_text(&page.turns[0]), "prompt 1");
        assert!(!page.has_more);
    }

    // rs-history-r5-1
    #[test]
    fn the_backend_id_never_binds_an_older_store_when_the_current_session_is_known() {
        let home = TempHome::new();
        let old = home.write_session("--w--", "2026-10-06_sess-b.jsonl", THREE_TURNS);

        // The pane's backend id names the first session's store; the current one is unwritten.
        let provider = bound_identity("omo", "sess-b", "sess-x");
        let stream = resolve_reference_history_stream(home.path(), &provider, &[])
            .expect("a known, unwritten provider session resolves");
        assert_eq!(
            stream.availability,
            ReferenceHistoryAvailability::NotStarted,
            "bound {:?} for an unwritten provider session",
            stream.file_path()
        );

        let agent = identity("omo", "sess-b").with_agent_session_id("sess-x");
        let stream = resolve_reference_history_stream(home.path(), &agent, &[])
            .expect("a known, unwritten agent session resolves");
        assert_eq!(
            stream.availability,
            ReferenceHistoryAvailability::NotStarted
        );

        // Another reader's pane whose backend id matches an `.omo` file never reads it.
        let codex = identity("codex", "sess-b");
        match resolve_reference_history_stream(home.path(), &codex, &[]) {
            Ok(stream) => assert_ne!(
                stream.file_path(),
                Some(old.as_path()),
                "a codex pane must not read an omo store"
            ),
            Err(error) => assert_eq!(error.code, ScopeErrorCode::NotFound),
        }

        // The common case still binds: nothing but the backend id identifies the omo pane.
        let backend_only = identity("omo", "sess-b");
        assert_eq!(
            omo_stream(&home, &backend_only).file_path(),
            Some(old.as_path())
        );
    }

    // rs-history-core-2
    #[test]
    fn the_cwd_fallback_never_binds_a_store_when_the_session_is_known_or_the_reader_differs() {
        let home = TempHome::new();
        let old = home.write_session("--w--", "2026-10-06_old.jsonl", THREE_TURNS);

        let known = identity("omo", "sess-z")
            .with_cwd("/w")
            .with_agent_session_id("new-sess");
        let stream = resolve_reference_history_stream(home.path(), &known, &[])
            .expect("a known, unwritten session resolves");
        assert_eq!(
            stream.availability,
            ReferenceHistoryAvailability::NotStarted,
            "bound {:?} instead of reporting the unwritten session",
            stream.file_path()
        );

        let named = identity("omo", "sess-z")
            .with_cwd("/w")
            .with_provider_transcript_path(home.path().join("not-written-yet.jsonl"));
        let stream = resolve_reference_history_stream(home.path(), &named, &[])
            .expect("a named, unwritten store resolves");
        assert_eq!(
            stream.availability,
            ReferenceHistoryAvailability::NotStarted
        );

        let claude = identity("claude", "sess-z").with_cwd("/w");
        match resolve_reference_history_stream(home.path(), &claude, &[]) {
            Ok(stream) => assert_ne!(
                stream.file_path(),
                Some(old.as_path()),
                "a claude pane must not read an omo store"
            ),
            Err(error) => assert_eq!(error.code, ScopeErrorCode::NotFound),
        }
    }

    // rs-history-core-4
    #[test]
    fn a_window_whose_head_moves_with_an_append_keeps_the_generation() {
        let home = TempHome::new();
        let lines: Vec<String> = (0..11)
            .map(|index| {
                omo_line(
                    if index % 2 == 0 { "user" } else { "assistant" },
                    &format!("line {index}"),
                )
            })
            .collect();
        let first = joined(&lines[..10]);
        let second = joined(&lines[1..11]);
        let shifted = 1000 + lines[0].len() as u64 + 1;
        let mut rewritten_lines = lines[1..11].to_vec();
        rewritten_lines[3] = omo_line("user", "rewritten");
        let rewritten = joined(&rewritten_lines);
        home.write_session("--w--", "2026-10-06_aaa.jsonl", &first);

        for identity in [
            bound_identity("omo", "sess-1", "aaa"),
            identity("omo", "aaa"),
        ] {
            let stream = omo_stream(&home, &identity);
            let before = reference_history_page_from_window(
                &stream,
                &identity,
                1000,
                first.as_bytes(),
                50,
                None,
            )
            .expect("the first window is served")
            .generation;
            let after = reference_history_page_from_window(
                &stream,
                &identity,
                shifted,
                second.as_bytes(),
                50,
                None,
            )
            .expect("the shifted window is served")
            .generation;
            assert_eq!(
                after, before,
                "an append that moves the window head is not a change"
            );
            let rotated = reference_history_page_from_window(
                &stream,
                &identity,
                shifted,
                rewritten.as_bytes(),
                50,
                None,
            )
            .expect("the rewritten window is served")
            .generation;
            assert_ne!(rotated, before, "a rewrite inside the window still rotates");
        }
    }

    // rs-history-core-5
    #[test]
    fn the_generation_tracker_forgets_streams_past_its_bound() {
        let tracker = ReferenceHistoryGenerationTracker::new();
        for index in 0..10_000u32 {
            tracker.observe(&format!("omo:{index:016x}"), Some("provider-1"), &[]);
        }
        assert!(
            tracker.tracked_stream_count() <= REFERENCE_HISTORY_MAX_TRACKED_STREAMS,
            "the tracker holds {} streams",
            tracker.tracked_stream_count()
        );
        let newest = format!("omo:{:016x}", 9_999u32);
        let kept = tracker.observe(&newest, Some("provider-1"), &[]);
        assert_eq!(
            tracker.observe(&newest, Some("provider-1"), &[]),
            kept,
            "the most recently observed stream is still tracked"
        );
        let evicted = "omo:evicted-stream";
        let first = tracker.observe(evicted, Some("provider-1"), &[]);
        for index in 0..REFERENCE_HISTORY_MAX_TRACKED_STREAMS + 8 {
            tracker.observe(&format!("omo:evict-{index:016x}"), Some("provider-1"), &[]);
        }
        let again = tracker.observe(evicted, Some("provider-1"), &[]);
        assert_ne!(again, first, "eviction must not reissue the generation");
        let restarted = ReferenceHistoryGenerationTracker::new();
        assert_ne!(
            restarted.observe(evicted, Some("provider-1"), &[]),
            first,
            "a restarted tracker must not reissue a generation"
        );
    }

    /// A store of any size whose bytes are generated on demand, counting what was read.
    struct SyntheticStore {
        length: u64,
        position: u64,
        delivered: u64,
    }

    impl SyntheticStore {
        fn byte_at(position: u64) -> u8 {
            if position % 97 == 96 {
                b'\n'
            } else {
                b'a' + (position % 26) as u8
            }
        }
    }

    impl Read for SyntheticStore {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            let remaining = self.length.saturating_sub(self.position);
            let count = (buffer.len() as u64).min(remaining) as usize;
            for (index, slot) in buffer[..count].iter_mut().enumerate() {
                *slot = Self::byte_at(self.position + index as u64);
            }
            self.position += count as u64;
            self.delivered += count as u64;
            Ok(count)
        }
    }

    impl Seek for SyntheticStore {
        fn seek(&mut self, position: SeekFrom) -> std::io::Result<u64> {
            let next = match position {
                SeekFrom::Start(offset) => offset as i128,
                SeekFrom::End(delta) => self.length as i128 + delta as i128,
                SeekFrom::Current(delta) => self.position as i128 + delta as i128,
            };
            if next < 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "before the start",
                ));
            }
            self.position = next as u64;
            Ok(self.position)
        }
    }

    // rs-history-core-6
    #[test]
    fn the_prompt_session_tail_reads_only_the_bytes_it_keeps() {
        let max = 4 * 1024 * 1024;
        let length = 50 * 1024 * 1024u64;
        let mut store = SyntheticStore {
            length,
            position: 0,
            delivered: 0,
        };
        let tail = read_reference_history_tail(&mut store, max).expect("the tail is readable");
        assert_eq!(tail.len(), max);
        assert_eq!(tail[0], SyntheticStore::byte_at(length - max as u64));
        assert_eq!(tail[max - 1], SyntheticStore::byte_at(length - 1));
        assert!(
            store.delivered <= max as u64,
            "read {} bytes to keep {max}",
            store.delivered
        );

        let mut small = SyntheticStore {
            length: 10,
            position: 0,
            delivered: 0,
        };
        let whole =
            read_reference_history_tail(&mut small, max).expect("a small store is read whole");
        assert_eq!(whole.len(), 10);
    }

    // rs-history-other-3
    #[test]
    fn a_context_clear_ends_paging_so_no_older_page_serves_the_cleared_conversation() {
        let home = TempHome::new();
        let body = joined(&[
            omo_line("user", "A"),
            omo_line("assistant", "answer A"),
            omo_line("user", "A2"),
            omo_line("assistant", "answer A2"),
            r#"{"type":"custom","customType":"context_clear"}"#.to_string(),
            omo_line("user", "B"),
            omo_line("assistant", "answer B"),
        ]);
        home.write_session("--w--", "2026-10-06_aaa.jsonl", &body);
        for registry in ["omo", "omp", "gjc"] {
            let identity = bound_identity(registry, "sess-1", "aaa");
            let stream = omo_stream(&home, &identity);
            let page =
                reference_history_page_from_bytes(&stream, &identity, body.as_bytes(), 1, None)
                    .expect("the newest page is served");
            assert_eq!(first_text(&page.turns[0]), "B", "{registry}");
            let mut served: Vec<String> = page.turns.iter().map(first_text).collect();
            let mut cursor = page.cursor.clone();
            let mut pages = 0;
            while let Some(older) = cursor.take() {
                pages += 1;
                assert!(pages < 5, "{registry}: paging must terminate");
                let older = reference_history_page_from_bytes(
                    &stream,
                    &identity,
                    body.as_bytes(),
                    1,
                    Some(&older),
                )
                .expect("the older page is served");
                served.extend(older.turns.iter().map(first_text));
                cursor = older.cursor;
            }
            assert_eq!(
                served,
                vec!["B".to_string(), "answer B".to_string()],
                "{registry}: the cleared conversation came back"
            );
            assert!(
                !page.has_more,
                "{registry}: nothing before the reset is reachable"
            );
        }
    }

    // rs-history-r6-1
    #[test]
    fn the_oldest_page_keeps_records_after_a_reset_that_no_prompt_opened() {
        let home = TempHome::new();
        let body = joined(&[
            omo_line("user", "A"),
            omo_line("assistant", "answer A"),
            r#"{"type":"custom","customType":"context_clear"}"#.to_string(),
            omo_line("assistant", "done"),
        ]);
        home.write_session("--w--", "2026-10-06_aaa.jsonl", &body);
        let identity = bound_identity("omo", "sess-1", "aaa");
        let stream = omo_stream(&home, &identity);
        let page = reference_history_page_from_bytes(&stream, &identity, body.as_bytes(), 10, None)
            .expect("the page is served");
        let texts: Vec<String> = page.turns.iter().map(first_text).collect();
        assert_eq!(
            texts,
            vec!["done".to_string()],
            "the answer after the reset is served"
        );
        assert!(!page.has_more, "nothing before the reset is reachable");

        // A whole store whose first record precedes any turn opener keeps that record too.
        let body = joined(&[omo_line("assistant", "hello"), omo_line("user", "B")]);
        let page = reference_history_page_from_bytes(&stream, &identity, body.as_bytes(), 10, None)
            .expect("the page is served");
        let texts: Vec<String> = page.turns.iter().map(first_text).collect();
        assert_eq!(texts, vec!["hello".to_string(), "B".to_string()]);
    }

    // rs-history-other-4
    #[test]
    fn a_task_title_from_an_earlier_page_still_names_its_result() {
        let home = TempHome::new();
        let body = joined(&[
            omo_line("user", "spawn a worker"),
            serde_json::json!({"type": "message", "message": {"role": "assistant", "stopReason": "toolUse", "content": [{"type": "toolCall", "id": "c9", "name": "task", "arguments": {"task_summary": "audit parser", "prompt": "audit"}}]}}).to_string(),
            serde_json::json!({"type": "message", "message": {"role": "toolResult", "toolName": "task", "toolCallId": "c9", "content": [{"type": "text", "text": "started"}], "details": {"task_id": "st-1", "task_summary": "audit parser"}}}).to_string(),
            omo_line("user", "next"),
            serde_json::json!({"type": "custom_message", "customType": "omo-senpi:wake", "display": false, "details": [{"customType": "senpi-task.completion", "details": [{"task_id": "st-1", "status": "completed", "name": "worker-a", "final_response": "clean"}]}]}).to_string(),
        ]);
        home.write_session("--w--", "2026-10-06_aaa.jsonl", &body);
        for registry in ["omo", "omp"] {
            let identity = bound_identity(registry, "sess-1", "aaa");
            let stream = omo_stream(&home, &identity);
            let page =
                reference_history_page_from_bytes(&stream, &identity, body.as_bytes(), 1, None)
                    .expect("the newest page is served");
            let title = page
                .turns
                .iter()
                .flat_map(|turn| turn.parts.iter())
                .find_map(|part| match part {
                    ReferencePart::TaskResult { tasks, .. } => Some(tasks[0].title.clone()),
                    _ => None,
                })
                .expect("the wake is on the newest page");
            assert_eq!(title, "audit parser", "{registry}");
        }
    }

    #[test]
    fn the_cwd_fallback_never_binds_an_omo_store_to_an_omp_or_gjc_pane() {
        let home = TempHome::new();
        home.write_session("--w--", "2026-10-06_aaa.jsonl", THREE_TURNS);
        for registry in ["omp", "gjc"] {
            let identity = identity(registry, "sess-z").with_cwd("/w");
            let refusal = resolve_reference_history_stream(home.path(), &identity, &[])
                .expect_err("an omo store in the cwd is not this reader's store");
            assert_eq!(refusal.code, ScopeErrorCode::NotFound, "{registry}");
        }
    }

    #[test]
    fn a_claude_clear_fences_paging_so_no_older_page_reaches_the_cleared_conversation() {
        let home = TempHome::new();
        let user = |text: &str| {
            serde_json::json!({"type": "user", "message": {"role": "user", "content": text}})
                .to_string()
        };
        let assistant = serde_json::json!({"type": "assistant", "message": {"role": "assistant", "content": [{"type": "text", "text": "ok"}]}}).to_string();
        let mut lines = Vec::new();
        for index in 0..5 {
            lines.push(user(&format!("cleared {index}")));
            lines.push(assistant.clone());
        }
        lines.push(user("<command-name>/clear</command-name>"));
        for index in 0..2 {
            lines.push(user(&format!("kept {index}")));
            lines.push(assistant.clone());
        }
        let body = format!("{}\n", lines.join("\n"));
        let dir = home.path().join("claude");
        std::fs::create_dir_all(&dir).expect("a claude folder is creatable");
        let path = dir.join("aaa.jsonl");
        std::fs::write(&path, &body).expect("a claude store is writable");

        let identity =
            bound_identity("claude", "sess-1", "aaa").with_provider_transcript_path(&path);
        let stream = omo_stream(&home, &identity);
        assert_eq!(stream.kind, ReferenceNativeHistoryKind::Claude);
        let page = reference_history_page_from_bytes(&stream, &identity, body.as_bytes(), 4, None)
            .expect("the newest page is served");
        assert_eq!(
            page.turns.len(),
            4,
            "the two kept prompts and their answers"
        );
        assert!(!page.has_more, "nothing before the clear may be paged in");
        assert!(page.cursor.is_none());
    }

    /// The open turn of an omo store: a prompt and an answer that called a tool and has not yet
    /// recorded its result. `grown` adds the tool result and the answer's closing text.
    fn open_turn_lines(prompt: &str, grown: bool) -> Vec<String> {
        let mut lines = vec![
            omo_line("user", prompt),
            serde_json::json!({"type": "message", "message": {"role": "assistant", "stopReason": "toolUse", "content": [{"type": "text", "text": "looking"}, {"type": "toolCall", "id": "t1", "name": "read", "arguments": {"path": "a"}}]}}).to_string(),
        ];
        if grown {
            lines.push(serde_json::json!({"type": "message", "message": {"role": "toolResult", "toolName": "read", "toolCallId": "t1", "content": [{"type": "text", "text": "contents"}]}}).to_string());
            lines.push(omo_line("assistant", "done"));
        }
        lines
    }

    // rs-history-r15-1
    #[test]
    fn the_open_tail_turn_growing_keeps_the_generation() {
        // A whole-store read: the newest turn grows in place, no existing record is rewritten.
        let home = TempHome::new();
        home.write_session("--w--", "2026-10-06_aaa.jsonl", THREE_TURNS);
        let identity = bound_identity("omo", "sess-1", "aaa");
        let stream = omo_stream(&home, &identity);
        let closed = vec![omo_line("user", "U0"), omo_line("assistant", "A0")];
        let mut open_lines = closed.clone();
        open_lines.extend(open_turn_lines("U", false));
        let mut grown_lines = closed.clone();
        grown_lines.extend(open_turn_lines("U", true));
        let open = joined(&open_lines);
        let grown = joined(&grown_lines);
        let before =
            reference_history_page_from_bytes(&stream, &identity, open.as_bytes(), 10, None)
                .expect("the open turn is served");
        let after =
            reference_history_page_from_bytes(&stream, &identity, grown.as_bytes(), 10, None)
                .expect("the grown turn is served");
        assert_eq!(
            after.turns.len(),
            before.turns.len(),
            "the fixture grows a turn, it does not add one"
        );
        assert_eq!(
            after.generation, before.generation,
            "growth of the open tail turn is an append"
        );
        let mut rewritten_lines = grown_lines.clone();
        rewritten_lines[0] = omo_line("user", "rewritten");
        let rewritten = joined(&rewritten_lines);
        let rotated =
            reference_history_page_from_bytes(&stream, &identity, rewritten.as_bytes(), 10, None)
                .expect("the rewritten store is served");
        assert_ne!(
            rotated.generation, before.generation,
            "a rewritten closed turn still rotates"
        );

        // A tail window whose head moves forward while its newest turn grows.
        let home = TempHome::new();
        home.write_session("--w--", "2026-10-06_aaa.jsonl", THREE_TURNS);
        let stream = omo_stream(&home, &identity);
        let head = vec![omo_line("user", "U0"), omo_line("assistant", "A0")];
        let mut first_lines = head.clone();
        first_lines.extend(open_turn_lines("U", false));
        let mut second_lines = head[1..].to_vec();
        second_lines.extend(open_turn_lines("U", true));
        let first = joined(&first_lines);
        let second = joined(&second_lines);
        let shifted = 1000 + head[0].len() as u64 + 1;
        let before = reference_history_page_from_window(
            &stream,
            &identity,
            1000,
            first.as_bytes(),
            10,
            None,
        )
        .expect("the first window is served")
        .generation;
        let after = reference_history_page_from_window(
            &stream,
            &identity,
            shifted,
            second.as_bytes(),
            10,
            None,
        )
        .expect("the shifted window is served")
        .generation;
        assert_eq!(
            after, before,
            "a moved head with a growing tail turn is an append"
        );
    }

    // rs-history-r14-2
    #[test]
    fn a_store_growing_past_the_read_cap_keeps_the_generation() {
        let home = TempHome::new();
        home.write_session("--w--", "2026-10-06_aaa.jsonl", THREE_TURNS);
        let identity = identity("omo", "aaa");
        let stream = omo_stream(&home, &identity);
        assert!(
            identity.provider_session_id().is_none(),
            "the stream has no provider session id"
        );
        let mut lines = vec![
            omo_line("user", "U0"),
            omo_line("assistant", "A0"),
            omo_line("user", "U1"),
            omo_line("assistant", "A1"),
        ];
        let whole = joined(&lines);
        let before =
            reference_history_page_from_window(&stream, &identity, 0, whole.as_bytes(), 10, None)
                .expect("the whole store is served")
                .generation;
        lines.push(omo_line("user", "U2"));
        lines.push(omo_line("assistant", "A2"));
        let appended = joined(&lines);
        // The store passed the cap: the window now starts inside the first record.
        let window_start = 5usize;
        let after = reference_history_page_from_window(
            &stream,
            &identity,
            window_start as u64,
            &appended.as_bytes()[window_start..],
            10,
            None,
        )
        .expect("the tail window is served")
        .generation;
        assert_eq!(
            after, before,
            "an append that pushes the store past the read cap is not a change"
        );
    }

    // rs-history-r15-2
    #[test]
    fn a_bounded_window_starting_on_a_line_boundary_keeps_its_first_record() {
        let home = TempHome::new();
        let cap = REFERENCE_HISTORY_MAX_BYTES;
        let base = joined(&[
            omo_line("user", "boundary prompt"),
            omo_line("assistant", ""),
        ])
        .len();
        let rest = joined(&[
            omo_line("user", "boundary prompt"),
            omo_line("assistant", &"p".repeat(cap - base)),
        ]);
        assert_eq!(rest.len(), cap, "the fixture tail is exactly the read cap");
        let head = format!("{}\n", "x".repeat(16));
        let path = home.write_session("--w--", "2026-10-06_aaa.jsonl", &format!("{head}{rest}"));
        let window = read_reference_history_window(&path, ReferenceNativeHistoryKind::Omo)
            .expect("the bounded window is read");
        assert_eq!(
            window.start,
            head.len() as u64,
            "the window starts on the record boundary"
        );
        assert!(
            window.bytes == rest.as_bytes(),
            "the record the window starts on is kept whole"
        );

        // A window that starts mid-record still drops the torn head.
        let torn = format!("{head}y{rest}");
        std::fs::write(&path, &torn).expect("the store is rewritable");
        let window = read_reference_history_window(&path, ReferenceNativeHistoryKind::Omo)
            .expect("the bounded window is read");
        let first_line = rest.find('\n').expect("the tail has a line") + 1;
        assert_eq!(window.start, (head.len() + 1 + first_line) as u64);
        assert!(
            window.bytes == rest.as_bytes()[first_line..],
            "the torn head line is dropped"
        );
    }

    // rs-history-r13-3
    #[test]
    fn a_reset_inside_a_tail_window_fences_the_unread_history_disclosure() {
        let home = TempHome::new();
        home.write_session("--w--", "2026-10-06_aaa.jsonl", THREE_TURNS);
        let identity = bound_identity("omo", "sess-1", "aaa");
        let stream = omo_stream(&home, &identity);
        let window = joined(&[
            omo_line("assistant", "tail of an older turn"),
            r#"{"type":"custom","customType":"context_clear"}"#.to_string(),
            omo_line("user", "B"),
            omo_line("assistant", "answer B"),
        ]);
        let page = reference_history_page_from_window(
            &stream,
            &identity,
            1000,
            window.as_bytes(),
            10,
            None,
        )
        .expect("the oldest page of the window is served");
        assert_eq!(first_text(&page.turns[0]), "B");
        assert!(!page.has_more);
        assert_eq!(
            page.unavailable_reason, None,
            "nothing before the reset belongs to the conversation, so no older history is unread"
        );
    }

    #[tokio::test]
    async fn a_pi_store_past_the_read_cap_is_disclosed_as_scrollback_not_an_error() {
        let home = TempHome::new();
        let path = home.write_session("--w--", "2026-10-06_aaa.jsonl", "");
        std::fs::File::options()
            .write(true)
            .open(&path)
            .and_then(|file| file.set_len(REFERENCE_HISTORY_MAX_PI_BYTES as u64 + 1))
            .expect("a sparse oversized store is creatable");
        let identity = bound_identity("pi", "sess-1", "aaa");
        let stream = omo_stream(&home, &identity);
        assert_eq!(stream.file_path(), Some(path.as_path()));

        let page = read_reference_history_page(&stream, &identity, 10, None)
            .await
            .expect("an oversized pi store is disclosed, not an error");
        assert_eq!(page.availability, ReferenceHistoryAvailability::Scrollback);
        assert!(page.turns.is_empty());
        assert!(
            page.unavailable_reason.as_deref().is_some_and(
                |reason| reason.contains(super::super::history_pi::PI_BRANCH_UNREADABLE)
            ),
            "{:?}",
            page.unavailable_reason
        );
    }

    #[tokio::test]
    async fn a_foreign_cursor_on_an_oversized_pi_store_is_refused_before_the_unreadable_page() {
        let home = TempHome::new();
        let path = home.write_session("--w--", "2026-10-06_aaa.jsonl", "");
        std::fs::File::options()
            .write(true)
            .open(&path)
            .and_then(|file| file.set_len(REFERENCE_HISTORY_MAX_PI_BYTES as u64 + 1))
            .expect("a sparse oversized store is creatable");
        let identity = bound_identity("pi", "sess-1", "aaa");
        let stream = omo_stream(&home, &identity);

        let bare = read_reference_history_page(&stream, &identity, 10, None)
            .await
            .expect("a cursor-less oversized pi store is disclosed");
        assert_eq!(bare.availability, ReferenceHistoryAvailability::Scrollback);
        assert!(
            bare.unavailable_reason.as_deref().is_some_and(
                |reason| reason.contains(super::super::history_pi::PI_BRANCH_UNREADABLE)
            ),
            "{:?}",
            bare.unavailable_reason
        );

        let foreign = ReferenceHistoryCursor {
            stream_id: "foreign-stream-not-this-session".into(),
            offset: 0,
        };
        let refusal = read_reference_history_page(&stream, &identity, 10, Some(&foreign))
            .await
            .expect_err("a foreign cursor is refused before the unreadable page");
        assert_eq!(refusal.code, ScopeErrorCode::TargetExpired);
        assert!(refusal.message.contains("foreign-stream-not-this-session"));
    }

    #[tokio::test]
    async fn a_stream_read_off_the_reactor_matches_the_byte_reader() {
        let home = TempHome::new();
        let path = home.write_session("--w--", "2026-10-06_aaa.jsonl", THREE_TURNS);
        let identity = bound_identity("omo", "sess-1", "aaa");
        let stream = omo_stream(&home, &identity);
        assert_eq!(stream.file_path(), Some(path.as_path()));

        let from_file = read_reference_history_page(&stream, &identity, 2, None)
            .await
            .expect("the store is read through run_blocking");
        let from_bytes =
            reference_history_page_from_bytes(&stream, &identity, THREE_TURNS.as_bytes(), 2, None)
                .expect("the same page from bytes");
        assert_eq!(from_file, from_bytes);
    }

    #[test]
    fn rev2_wire_omits_unfilled_identity_fields() {
        let turn = ReferenceTurn {
            role: ReferenceTurnRole::User,
            started_at: None,
            ended_at: None,
            source: None,
            parts: vec![ReferencePart::Text {
                text: "same".into(),
                phase: None,
                id: None,
            }],
            abandoned: None,
            id: None,
            meta: None,
        };
        let rendered = serde_json::to_string(&turn).expect("serializes");
        assert!(!rendered.contains("\"id\""));
        assert!(!rendered.contains("callId"));
        assert!(!rendered.contains("meta"));
        assert!(!rendered.contains("status"));
    }

    #[test]
    fn repeated_identical_turns_stay_distinct_and_survive_a_window_slide() {
        let bytes = b"{\"type\":\"message\",\"message\":{\"role\":\"user\",\"content\":[{\"type\":\"text\",\"text\":\"same\"}]}}\n{\"type\":\"message\",\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"same\"}]}}\n{\"type\":\"message\",\"message\":{\"role\":\"user\",\"content\":[{\"type\":\"text\",\"text\":\"same\"}]}}\n{\"type\":\"message\",\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"same\"}]}}\n";
        let mut turns = super::super::history_omo::parse_omo_transcript(
            &String::from_utf8_lossy(bytes),
            usize::MAX,
            false,
            &mut std::collections::HashMap::new(),
        );
        assert!(attach_reference_history_identity(
            ReferenceNativeHistoryKind::Omo,
            "gen-a",
            0,
            bytes,
            &mut turns,
        ));
        let ids: Vec<_> = turns.iter().map(|turn| turn.id.clone().unwrap()).collect();
        assert_eq!(ids.len(), 4);
        assert_eq!(
            ids.iter().collect::<std::collections::HashSet<_>>().len(),
            4
        );
        let second = bytes.iter().position(|byte| *byte == b'\n').unwrap() + 1;
        let third = bytes[second..]
            .iter()
            .position(|byte| *byte == b'\n')
            .unwrap()
            + second
            + 1;
        let mut slid = super::super::history_omo::parse_omo_transcript(
            &String::from_utf8_lossy(&bytes[third..]),
            usize::MAX,
            false,
            &mut std::collections::HashMap::new(),
        );
        assert!(attach_reference_history_identity(
            ReferenceNativeHistoryKind::Omo,
            "gen-a",
            third as u64,
            &bytes[third..],
            &mut slid,
        ));
        assert_eq!(slid[0].id, turns[2].id);
        assert_eq!(slid[1].id, turns[3].id);
    }

    #[test]
    fn an_earlier_unanswered_call_is_in_the_open_set() {
        let open_call = ReferencePart::Tool {
            name: "read".into(),
            summary: String::new(),
            input: String::new(),
            output: String::new(),
            error: None,
            skill: None,
            output_ref: None,
            output_size: None,
            images: Vec::new(),
            id: None,
            call_id: Some("call-early".into()),
            status: Some(ReferenceToolStatus::Running),
            output_payload: Box::new(None),
        };
        let closed = ReferencePart::Text {
            text: "done".into(),
            phase: None,
            id: None,
        };
        let turns = vec![
            ReferenceTurn {
                role: ReferenceTurnRole::Assistant,
                started_at: None,
                ended_at: None,
                source: None,
                parts: vec![open_call],
                abandoned: None,
                id: None,
                meta: None,
            },
            ReferenceTurn {
                role: ReferenceTurnRole::User,
                started_at: None,
                ended_at: None,
                source: None,
                parts: vec![closed],
                abandoned: None,
                id: None,
                meta: None,
            },
        ];
        let open = reference_history_open_turn_indexes(&turns);
        assert!(
            open.contains(&0),
            "the earlier unanswered call is open: {open:?}"
        );
        assert!(
            !open.contains(&1),
            "a closed user turn is not open: {open:?}"
        );
    }

    #[test]
    fn unaligned_readers_omit_ids() {
        let mut turns = vec![ReferenceTurn {
            role: ReferenceTurnRole::User,
            started_at: None,
            ended_at: None,
            source: None,
            parts: vec![ReferencePart::Text {
                text: "x".into(),
                phase: None,
                id: Some("stale".into()),
            }],
            abandoned: None,
            id: Some("stale".into()),
            meta: None,
        }];
        assert!(!attach_reference_history_identity(
            ReferenceNativeHistoryKind::Pi,
            "gen",
            0,
            b"{}",
            &mut turns,
        ));
        assert!(turns[0].id.is_none());
        assert!(matches!(
            turns[0].parts[0],
            ReferencePart::Text { id: None, .. }
        ));
        assert!(!attach_reference_history_identity(
            ReferenceNativeHistoryKind::Cursor,
            "gen",
            0,
            b"{}",
            &mut turns,
        ));
        assert!(!reference_history_reader_may_align(
            ReferenceNativeHistoryKind::Opencode
        ));
        assert!(!reference_history_reader_may_align(
            ReferenceNativeHistoryKind::Crush
        ));
        assert!(!reference_history_reader_may_align(
            ReferenceNativeHistoryKind::Cline
        ));
    }

    /// Page assembly must not replace reader meta with a provider-only stamp, and must not
    /// invent meta. A turn the reader left without meta keeps the rev2 wire (no `meta` key).
    #[test]
    fn page_assembly_preserves_reader_meta_and_leaves_absent_meta_off_the_wire() {
        let claude = concat!(
            r#"{"type":"user","timestamp":"2026-10-06T13:00:00.000Z","message":{"role":"user","content":"plain prompt"}}"#,
            "\n",
            r#"{"type":"assistant","timestamp":"2026-10-06T13:00:01.000Z","message":{"role":"assistant","model":"claude-opus","usage":{"input_tokens":2,"output_tokens":3},"content":[{"type":"text","text":"done"}]}}"#,
            "\n",
        );
        let claude_identity = bound_identity("claude", "sess-meta", "native-meta");
        let claude_stream = native_stream(
            &claude_identity,
            ReferenceNativeHistoryKind::Claude,
            Path::new("/tmp/claude-meta.jsonl"),
        );
        let claude_parsed = super::super::history_parse::dispatch_reference_history(
            ReferenceNativeHistoryKind::Claude,
            claude.as_bytes(),
        )
        .expect("claude fixture parses");
        let claude_page = reference_history_page_from_bytes(
            &claude_stream,
            &claude_identity,
            claude.as_bytes(),
            50,
            None,
        )
        .expect("claude page");
        assert!(
            claude_page.turns[0].meta.is_none(),
            "a prompt with no recorded model or usage stays without meta"
        );
        let claude_user =
            serde_json::to_string(&claude_page.turns[0]).expect("user turn serializes");
        assert!(
            !claude_user.contains("\"meta\""),
            "rev2 bytes must not gain meta: {claude_user}"
        );
        let mut stripped = claude_page.turns[0].clone();
        stripped.id = None;
        for part in &mut stripped.parts {
            clear_part_id(part);
        }
        assert_eq!(
            stripped, claude_parsed[0],
            "identity attachment must not add meta or other reader fields"
        );
        assert_eq!(
            serde_json::to_string(&stripped).expect("stripped user"),
            serde_json::to_string(&claude_parsed[0]).expect("parsed user"),
            "rev2 bytes of a turn without meta are unchanged once assembler-owned ids are removed"
        );
        let kept = claude_page.turns[1]
            .meta
            .as_ref()
            .expect("assistant meta survives assembly");
        let reader = claude_parsed[1]
            .meta
            .as_ref()
            .expect("reader attached meta");
        assert_eq!(kept.model.as_deref(), Some("claude-opus"));
        assert_eq!(kept.usage, reader.usage);
        assert_eq!(kept, reader);

        let cline = concat!(
            r#"{"role":"user","content":[{"type":"text","text":"<user_input>plain</user_input>"}]}"#,
            "\n",
            r#"{"role":"assistant","model":"cline-model","usage":{"input_tokens":4,"output_tokens":5},"content":[{"type":"text","text":"done"}]}"#,
            "\n",
        );
        let cline_identity = bound_identity("cline", "sess-meta", "native-meta");
        let cline_stream = native_stream(
            &cline_identity,
            ReferenceNativeHistoryKind::Cline,
            Path::new("/tmp/cline-meta.jsonl"),
        );
        let cline_parsed = super::super::history_parse::dispatch_reference_history(
            ReferenceNativeHistoryKind::Cline,
            cline.as_bytes(),
        )
        .expect("cline fixture parses");
        let cline_page = reference_history_page_from_bytes(
            &cline_stream,
            &cline_identity,
            cline.as_bytes(),
            50,
            None,
        )
        .expect("cline page");
        assert!(cline_page.turns[0].meta.is_none());
        assert_eq!(
            serde_json::to_string(&cline_page.turns[0]).expect("unaligned user"),
            serde_json::to_string(&cline_parsed[0]).expect("parsed user"),
            "an unaligned turn without meta keeps rev2 bytes"
        );
        assert!(!serde_json::to_string(&cline_page.turns[0])
            .expect("wire")
            .contains("\"meta\""));
        assert_eq!(cline_page.turns[1].meta, cline_parsed[1].meta);
        assert_eq!(
            cline_page.turns[1]
                .meta
                .as_ref()
                .and_then(|meta| meta.model.as_deref()),
            Some("cline-model")
        );
        assert_eq!(
            cline_page.turns[1]
                .meta
                .as_ref()
                .and_then(|meta| meta.usage.as_ref())
                .and_then(|usage| usage.output_tokens),
            Some(5)
        );
    }

    #[tokio::test]
    async fn read_reference_history_page_caches_by_file_stamp_and_invalidates_on_mutation() {
        let home = TempHome::new();
        let path = home.write_session("--w--", "2026-10-06_cache.jsonl", THREE_TURNS);
        let identity = bound_identity("omo", "sess-cache", "cache");
        let stream = omo_stream(&home, &identity);

        let first = read_reference_history_page(&stream, &identity, 2, None)
            .await
            .expect("first page read");
        let stamp_before = HistoryFileStamp::read(&path).expect("file stamp");
        let key_before = HistoryPageCacheKey {
            path: path.clone(),
            stamp: stamp_before,
            stream_id: stream.stream_id.clone(),
            kind: stream.kind,
            provider_session_id: identity.provider_session_id().map(str::to_string),
            agent_running: identity.agent_running,
            limit: 2,
            cursor: None,
        };
        assert_eq!(
            global_reference_history_page_cache().get(&key_before),
            Some(first.clone()),
            "first read must populate the file-stamp page cache"
        );

        let second = read_reference_history_page(&stream, &identity, 2, None)
            .await
            .expect("cached page read");
        assert_eq!(second, first);

        // Appending a new turn changes the file length (and mtime), invalidating the cache immediately.
        let mut extended = String::from(THREE_TURNS);
        extended.push_str(
            r#"{"type":"message","id":"m7","message":{"role":"user","content":"fourth prompt"}}"#,
        );
        extended.push('\n');
        std::fs::write(&path, &extended).expect("append fourth turn");
        let updated = read_reference_history_page(&stream, &identity, 2, None)
            .await
            .expect("updated page read");
        assert_ne!(
            updated.turns, first.turns,
            "file mutation must bypass stale cache entry"
        );

        // Standalone LRU eviction check: capacity is strictly bounded at 16 and evicts LRU.
        let cache = ReferenceHistoryPageCache::default();
        let make_key = |idx: u64| HistoryPageCacheKey {
            path: PathBuf::from(format!("/tmp/lru-{idx}.jsonl")),
            stamp: HistoryFileStamp {
                #[cfg(unix)]
                dev: 1,
                #[cfg(unix)]
                ino: idx,
                len: idx,
                mtime: std::time::UNIX_EPOCH + std::time::Duration::from_secs(idx),
            },
            stream_id: format!("s-{idx}"),
            kind: ReferenceNativeHistoryKind::Omo,
            provider_session_id: None,
            agent_running: false,
            limit: 10,
            cursor: None,
        };
        for idx in 0..REFERENCE_HISTORY_PAGE_CACHE_CAPACITY as u64 {
            cache.insert(make_key(idx), first.clone());
        }
        // Touch entry 0 so entry 1 becomes least recently used.
        assert!(cache.get(&make_key(0)).is_some());
        cache.insert(
            make_key(REFERENCE_HISTORY_PAGE_CACHE_CAPACITY as u64),
            first.clone(),
        );
        assert_eq!(
            cache.inner.lock().unwrap().entries.len(),
            REFERENCE_HISTORY_PAGE_CACHE_CAPACITY
        );
        assert!(
            cache.get(&make_key(0)).is_some(),
            "recently used entry 0 must stay cached"
        );
        assert!(
            cache.get(&make_key(1)).is_none(),
            "least recently used entry 1 must be evicted"
        );
        assert!(cache
            .get(&make_key(REFERENCE_HISTORY_PAGE_CACHE_CAPACITY as u64))
            .is_some());
    }

    #[test]
    fn remote_ssh_history_read_mode_classifies_all_native_and_unavailable_kinds() {
        assert_eq!(REMOTE_SSH_MAX_PI_BYTES, REFERENCE_HISTORY_MAX_BYTES);
        assert!(REMOTE_SSH_MAX_PI_BYTES < REFERENCE_HISTORY_MAX_PI_BYTES);

        // (a) Pi uses bounded full-file read, never raw SSH tail.
        assert_eq!(
            remote_ssh_history_read_mode(ReferenceNativeHistoryKind::Pi),
            RemoteSshHistoryReadMode::BoundedFullFile
        );
        assert!(!remote_reference_history_kind_is_tail_readable(
            ReferenceNativeHistoryKind::Pi
        ));

        // (b) Line-oriented native stores remain tail-readable.
        for kind in [
            ReferenceNativeHistoryKind::Claude,
            ReferenceNativeHistoryKind::Codex,
            ReferenceNativeHistoryKind::Omo,
            ReferenceNativeHistoryKind::Omp,
            ReferenceNativeHistoryKind::Gjc,
            ReferenceNativeHistoryKind::Copilot,
            ReferenceNativeHistoryKind::Antigravity,
            ReferenceNativeHistoryKind::Kimi,
            ReferenceNativeHistoryKind::Grok,
        ] {
            assert_eq!(
                remote_ssh_history_read_mode(kind),
                RemoteSshHistoryReadMode::TailReadable,
                "{kind:?} must be TailReadable"
            );
            assert!(
                remote_reference_history_kind_is_tail_readable(kind),
                "{kind:?} must remain tail-readable"
            );
        }

        // (c) Non-stream database / projected stores require daemon forwarding.
        for kind in [
            ReferenceNativeHistoryKind::Crush,
            ReferenceNativeHistoryKind::Cline,
            ReferenceNativeHistoryKind::Opencode,
            ReferenceNativeHistoryKind::Cursor,
        ] {
            assert_eq!(
                remote_ssh_history_read_mode(kind),
                RemoteSshHistoryReadMode::RequiresDaemonForwarding,
                "{kind:?} must require daemon forwarding"
            );
            assert!(
                !remote_reference_history_kind_is_tail_readable(kind),
                "{kind:?} must never be tail-readable over raw SSH"
            );
        }

        // (d) Unavailable has no remote reader.
        assert_eq!(
            remote_ssh_history_read_mode(ReferenceNativeHistoryKind::Unavailable),
            RemoteSshHistoryReadMode::Unavailable
        );
        assert!(!remote_reference_history_kind_is_tail_readable(
            ReferenceNativeHistoryKind::Unavailable
        ));
    }

    #[test]
    fn validate_remote_bounded_full_file_read_enforces_budget_and_exact_size() {
        let budget = REMOTE_SSH_MAX_PI_BYTES;

        // (e) Over-budget reports the remote read limit + ferryx-cli pairing fallback,
        // even when the remote shell skipped `cat` (body_len == 0).
        let over = validate_remote_bounded_full_file_read(budget + 1, 0, budget)
            .expect_err("over-budget read must fail");
        assert!(
            over.contains("remote read limit"),
            "unexpected reason: {over}"
        );
        assert!(over.contains("ferryx-cli"), "unexpected reason: {over}");

        // (f) Within budget but truncated or concurrently appended reports incomplete read
        // (not over-limit).
        let truncated = validate_remote_bounded_full_file_read(1024, 512, budget)
            .expect_err("truncated read must fail");
        assert_eq!(
            truncated,
            "the paired host's transcript read was incomplete"
        );
        assert!(!truncated.contains("remote read limit"));

        let concurrent_append = validate_remote_bounded_full_file_read(1024, 1280, budget)
            .expect_err("concurrent append size mismatch must fail");
        assert_eq!(
            concurrent_append,
            "the paired host's transcript read was incomplete"
        );
        assert!(!concurrent_append.contains("remote read limit"));

        // (g) Exact match within or at budget succeeds.
        assert_eq!(validate_remote_bounded_full_file_read(0, 0, budget), Ok(()));
        assert_eq!(
            validate_remote_bounded_full_file_read(1024, 1024, budget),
            Ok(())
        );
        assert_eq!(
            validate_remote_bounded_full_file_read(budget, budget, budget),
            Ok(())
        );
    }

    #[tokio::test]
    async fn read_reference_history_page_avoids_lru_thrash_across_40_sessions() {
        let home = TempHome::new();
        let mut items = Vec::with_capacity(40);
        for idx in 0..40usize {
            let sid = format!("thrash-{idx:03}");
            let path = home.write_session("--w--", &format!("2026-12-30_{sid}.jsonl"), THREE_TURNS);
            let ident = bound_identity("omo", &format!("backend-{idx:03}"), &sid);
            let stream = omo_stream(&home, &ident);
            items.push((path, ident, stream));
        }

        // Round 1 populates the cache for all 40 sessions (well above the old cap=16).
        let mut first_pages = Vec::with_capacity(items.len());
        for (_, ident, stream) in &items {
            let page = read_reference_history_page(stream, ident, 2, None)
                .await
                .expect("round 1 page");
            first_pages.push(page);
        }

        // All 40 entries must remain resident in the page cache (100% hit rate, zero thrash).
        let mut hits = 0usize;
        for ((path, ident, stream), expected) in items.iter().zip(first_pages.iter()) {
            let stamp = HistoryFileStamp::read(path).expect("file stamp");
            let key = HistoryPageCacheKey {
                path: path.clone(),
                stamp,
                stream_id: stream.stream_id.clone(),
                kind: stream.kind,
                provider_session_id: ident.provider_session_id().map(str::to_string),
                agent_running: ident.agent_running,
                limit: 2,
                cursor: None,
            };
            if global_reference_history_page_cache().get(&key).as_ref() == Some(expected) {
                hits += 1;
            }
        }
        assert_eq!(
            hits, 40,
            "all 40 active sessions must stay cached without LRU thrashing"
        );
    }

    #[test]
    fn incremental_window_cache_preserves_generation_tracker_invariants_on_append_rewrite_truncation_and_reset(
    ) {
        let home = TempHome::new();
        let sid = format!("inc-cache-{}", uuid::Uuid::new_v4());
        let _path = home.write_session("--w--", &format!("2026-12-30_{sid}.jsonl"), THREE_TURNS);
        let ident = bound_identity("omo", &format!("backend-{sid}"), &sid).with_agent_running(true);
        let stream = omo_stream(&home, &ident);

        // Initial read with limit=1 so page_start > whole_from, populating CachedWindowPrefix.
        let p1 =
            reference_history_page_from_bytes(&stream, &ident, THREE_TURNS.as_bytes(), 1, None)
                .expect("initial page");
        assert_eq!(p1.turns.len(), 2);

        // Invariant 1 (pagination-independent): reading an older page preserves generation.
        let older = reference_history_page_from_bytes(
            &stream,
            &ident,
            THREE_TURNS.as_bytes(),
            1,
            p1.cursor.as_ref(),
        )
        .expect("older page");
        assert_eq!(older.generation, p1.generation);

        // Invariant 2 (append preserves): appending a 4th user turn + assistant reply uses
        // incremental tail parsing and keeps generation identical.
        let mut appended = String::from(THREE_TURNS);
        appended.push_str(
            r#"{"type":"message","id":"m7","timestamp":"2026-10-06T09:00:07.000Z","message":{"role":"user","content":[{"type":"text","text":"fourth"}]}}"#,
        );
        appended.push('\n');
        let p2 = reference_history_page_from_bytes(&stream, &ident, appended.as_bytes(), 1, None)
            .expect("appended user turn");
        assert_eq!(p2.generation, p1.generation);
        assert_eq!(first_text(&p2.turns[0]), "fourth");

        appended.push_str(
            r#"{"type":"message","id":"m8","timestamp":"2026-10-06T09:00:08.000Z","message":{"role":"assistant","content":[{"type":"text","text":"four"}]}}"#,
        );
        appended.push('\n');
        let p3 = reference_history_page_from_bytes(&stream, &ident, appended.as_bytes(), 1, None)
            .expect("appended assistant turn");
        assert_eq!(p3.generation, p1.generation);
        assert_eq!(first_text(&p3.turns[1]), "four");

        // Invariant 3 (prefix rewrite rotates): modifying turn 1 invalidates the prefix hash
        // and rotates generation.
        let rewritten = appended.replacen("\"first\"", "\"first-rewritten\"", 1);
        let p4 = reference_history_page_from_bytes(&stream, &ident, rewritten.as_bytes(), 1, None)
            .expect("rewritten prefix");
        assert_ne!(
            p4.generation, p1.generation,
            "rewriting a closed prefix turn must invalidate incremental cache and rotate generation"
        );

        // Invariant 4 (truncation rotates): shortening back to 2 turns rotates generation.
        let cut = THREE_TURNS
            .find(r#"{"type":"message","id":"m5""#)
            .expect("third turn");
        let truncated = &THREE_TURNS[..cut];
        let p5 = reference_history_page_from_bytes(&stream, &ident, truncated.as_bytes(), 1, None)
            .expect("truncated stream");
        assert_ne!(
            p5.generation, p4.generation,
            "truncating the stream must rotate generation"
        );

        // Appending a context_clear resets the visible conversation cleanly without stale prefix.
        let mut cleared = String::from(THREE_TURNS);
        cleared.push_str(
            r#"{"type":"custom_message","customType":"context_clear","content":"cleared"}"#,
        );
        cleared.push('\n');
        cleared.push_str(
            r#"{"type":"message","id":"m9","timestamp":"2026-10-06T09:00:09.000Z","message":{"role":"user","content":[{"type":"text","text":"after clear"}]}}"#,
        );
        cleared.push('\n');
        let p6 = reference_history_page_from_bytes(&stream, &ident, cleared.as_bytes(), 10, None)
            .expect("post-clear page");
        assert_eq!(p6.turns.len(), 1);
        assert_eq!(first_text(&p6.turns[0]), "after clear");
    }

    #[tokio::test]
    #[ignore = "10WH benchmark"]
    async fn bench_history_page_cache_40_sessions_4mb_3_sweeps() {
        let home = TempHome::new();
        let padding = "x".repeat(4096);
        let mut body = String::with_capacity(4 * 1024 * 1024 + 8192);
        body.push_str(
            r#"{"type":"session","id":"bench","cwd":"/w","timestamp":"2026-12-30T00:00:00.000Z"}"#,
        );
        body.push('\n');
        let mut turn_idx = 0usize;
        while body.len() < 3_900_000 {
            body.push_str(&format!(
                r#"{{"type":"message","id":"u{turn_idx}","timestamp":"2026-12-30T00:00:01.000Z","message":{{"role":"user","content":[{{"type":"text","text":"prompt {turn_idx}"}}]}}}}"#
            ));
            body.push('\n');
            body.push_str(&format!(
                r#"{{"type":"message","id":"a{turn_idx}","timestamp":"2026-12-30T00:00:02.000Z","message":{{"role":"assistant","content":[{{"type":"text","text":"reply {turn_idx} {padding}"}}]}}}}"#
            ));
            body.push('\n');
            turn_idx += 1;
        }

        let mut sessions = Vec::with_capacity(40);
        for i in 0..40usize {
            let sid = format!("bench4mb-{i:03}");
            let path = home.write_session("--w--", &format!("2026-12-30_{sid}.jsonl"), &body);
            let ident = bound_identity("omo", &format!("bench-backend-{i:03}"), &sid);
            let stream = omo_stream(&home, &ident);
            sessions.push((path, ident, stream));
        }

        let t0 = std::time::Instant::now();
        for (_, ident, stream) in &sessions {
            let page = read_reference_history_page(stream, ident, 20, None)
                .await
                .expect("cold sweep");
            assert!(!page.turns.is_empty());
        }
        let cold_sweep = t0.elapsed();

        let t1 = std::time::Instant::now();
        for _round in 0..2 {
            for (_, ident, stream) in &sessions {
                let page = read_reference_history_page(stream, ident, 20, None)
                    .await
                    .expect("warm sweep");
                assert!(!page.turns.is_empty());
            }
        }
        let warm_2_sweeps = t1.elapsed();

        // Also benchmark 5 incremental 1-turn appends on a 4 MB transcript.
        let (ref active_path, ref active_ident, ref active_stream) = sessions[0];
        let mut active_body = body;
        let t2 = std::time::Instant::now();
        for step in 0..5usize {
            active_body.push_str(&format!(
                r#"{{"type":"message","id":"inc-u-{step}","timestamp":"2026-12-30T00:05:00.000Z","message":{{"role":"user","content":[{{"type":"text","text":"incremental {step}"}}]}}}}"#
            ));
            active_body.push('\n');
            std::fs::write(active_path, &active_body).expect("write append");
            let page = read_reference_history_page(active_stream, active_ident, 20, None)
                .await
                .expect("incremental append");
            assert!(!page.turns.is_empty());
        }
        let incremental_5_appends = t2.elapsed();

        eprintln!(
            "10WH_BENCH history_page_40x4mb cold_sweep_1={:?} warm_sweeps_2_3={:?} total_3_sweeps={:?} incremental_5_appends={:?}",
            cold_sweep,
            warm_2_sweeps,
            cold_sweep + warm_2_sweeps,
            incremental_5_appends
        );
    }
}
