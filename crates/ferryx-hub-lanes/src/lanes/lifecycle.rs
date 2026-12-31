//! Server-owned sidebar lane lifecycle: pin / settle / snooze / archive per worktree row.
//!
//! ## The lifecycle key (decided here, before the code)
//!
//! The sidebar's rendering unit is a worktree/project row; the pin's unit is a *tab*
//! (`SET_TAB_PINNED`, `ui/src/state/workspaceStore.ts`). Neither is usable alone: tabs are
//! re-created with the pane tree and carry no durable identity, and a bare path changes when a
//! managed worktree is moved on disk. So:
//!
//! **The key is worktree identity, and tab pins are folded into it as a per-worktree pin set.**
//!
//! The mapping step, applied identically on both sides (`worktree_key` here, `laneLifecycleKey`
//! in `ui/src/lib/sidebarPersistence.ts`):
//!
//! | row | key |
//! |---|---|
//! | a managed worktree (`branch = orca/<wsId>/<slug>`, so a slug is known) | `w:<wsId>/<slug>` |
//! | a project root, a plain folder, an unmanaged worktree (no slug) | `p:<workspaceId>/<path>` |
//!
//! Key format 2 ([`KEY_FORMAT`]) qualifies the workspace segment with the machine that owns the
//! row, `<machineId>~<workspaceId>` ([`machine_worktree_key`]), so one row has one key on every
//! viewer and two machines with the same folder and slug keep two rows. The section column
//! (`workspace_id`) takes the same qualified form, or the id of the sidebar group the client
//! orders the row under. The client mints both; the hub only stores them, so there is no
//! machine registry here. Unqualified keys are the legacy format and keep working unchanged.
//!
//! `<path>` is normalised to forward slashes with leading, trailing and repeated separators
//! dropped; `wsId` is the slug's owning workspace (the branch's middle segment), not the row's
//! render group. The managed form survives a checkout moving on disk, which is why it is preferred
//! whenever a slug exists.
//!
//! Folding tab pins: a pinned tab has exactly one owning worktree path (the panes' sessions'
//! `worktreePath`), which resolves to exactly one key. `pinned_tabs` therefore stores a JSON
//! array of tab ids under the worktree's row and never mints a key of its own. A row with a
//! non-empty `pinned_tabs` reads as `pinned`: pinning a tab is the owner saying "keep this row
//! where it is", and the row is the only thing a server can order.
use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;

use crate::error::{HubError, Result};
use crate::storage::{now_rfc3339, WriteTx};

use super::pull_request::{self, LanePullRequest};

/// The timestamp columns one lifecycle op writes: the new `state` plus the evidence columns for
/// that state. Exactly one carries a value; every other op clears the rest.
type LifecycleStateColumns = (
    &'static str,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
);

/// Every state the table accepts, in the order the sidebar renders them.
pub const STATES: [&str; 5] = ["pinned", "active", "snoozed", "settled", "archived"];

/// How long a snooze lasts when the caller names no `until`.
pub const DEFAULT_SNOOZE_SECONDS: i64 = 24 * 60 * 60;

/// The key format this hub reads and stores, advertised as `keyFormat` on every model answer and
/// `panel.lanes` frame: 2 is the machine-qualified workspace segment. An older hub omits the field,
/// which is how a client tells it must keep sending legacy keys.
pub const KEY_FORMAT: i64 = 2;

/// Separates the owning machine from the workspace in a qualified workspace segment.
const MACHINE_SEPARATOR: char = '~';

/// The lifecycle key for one sidebar row.
///
/// A managed worktree is keyed by its `orca/<wsId>/<slug>` identity so the row keeps its
/// lifecycle when the checkout moves; everything else is keyed by its workspace and path.
pub fn worktree_key(workspace_id: &str, path: &str, slug: Option<&str>) -> String {
    match slug.map(str::trim).filter(|slug| !slug.is_empty()) {
        Some(slug) => format!("w:{workspace_id}/{slug}"),
        None => format!("p:{workspace_id}/{}", normalize_path(path)),
    }
}

/// [`worktree_key`] for a row owned by `machine_id`: the workspace segment becomes
/// `<machineId>~<workspaceId>`, so a paired row has the same key from its owner and from a peer.
pub fn machine_worktree_key(
    machine_id: &str,
    workspace_id: &str,
    path: &str,
    slug: Option<&str>,
) -> String {
    worktree_key(
        &format!("{machine_id}{MACHINE_SEPARATOR}{workspace_id}"),
        path,
        slug,
    )
}

/// The workspace segment of a key: `ferryx` for `w:ferryx/x`, `M~ferryx` for `p:M~ferryx/code`.
pub fn key_workspace(key: &str) -> Option<&str> {
    key.split_once(':')?
        .1
        .split_once('/')
        .map(|(workspace, _)| workspace)
}

/// Whether a workspace segment names its owning machine (key format 2).
pub fn is_qualified(workspace: &str) -> bool {
    workspace.contains(MACHINE_SEPARATOR)
}

/// The machine a key names, when its workspace segment is qualified.
fn key_machine(key: &str) -> Option<&str> {
    key_workspace(key)?
        .split_once(MACHINE_SEPARATOR)
        .map(|(machine, _)| machine)
}

/// Forward slashes, no leading, trailing or repeated separator: `/code/ferryx`, `code/ferryx`,
/// `C:\code\ferryx\` and `/code//ferryx` all key the same row.
///
/// A `p:<workspaceId>/<path>` key already supplies the separator before `<path>`, so a separator
/// kept at either end of the path is not information, it is a duplicated one: an absolute
/// `/code/ferryx` and the same checkout written `code/ferryx` would key `p:ferryx//code/ferryx`
/// and `p:ferryx/code/ferryx`, and one checkout must never become two sidebar rows. Only
/// separators are dropped, never a segment, so `C:/code/ferryx` keeps its drive.
pub fn normalize_path(path: &str) -> String {
    path.trim()
        .replace('\\', "/")
        .split('/')
        .filter(|segment| !segment.is_empty())
        .collect::<Vec<_>>()
        .join("/")
}

/// A key is accepted only in one of the two documented shapes; anything else is a client bug,
/// and storing it would create a row no later read can match.
///
/// Both shapes are `<prefix>:<workspaceId>/<path>`, and the path part must name a row: no empty
/// segment, so `p:ferryx//code/ferryx` and `p:ferryx/` are refused. That is exactly the shape
/// [`normalize_path`] can never emit, so such a key could never be read back -- it would sit in
/// the table as a row no query matches. The workspace segment itself is allowed to be empty
/// (`p:/code/ferryx`, a row whose workspace is not known yet): it round-trips through
/// [`worktree_key`] unchanged, so it costs nothing to accept. Any segment without `/` is a
/// workspace, which is what lets the machine-qualified `<machineId>~<workspaceId>` form through.
/// Maximum UTF-8 byte length of the `<workspaceId>/<path>` body of a lifecycle key.
pub const MAX_KEY_REST_BYTES: usize = 4096;

pub fn valid_key(key: &str) -> bool {
    let Some((prefix, rest)) = key.split_once(':') else {
        return false;
    };
    if !matches!(prefix, "w" | "p") || rest.len() > MAX_KEY_REST_BYTES || rest.contains('\0') {
        return false;
    }
    match rest.split_once('/') {
        Some((_workspace_id, path)) => path.split('/').all(|segment| !segment.is_empty()),
        None => false,
    }
}

/// What the sidebar reads for one row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LaneLifecycle {
    pub worktree_key: String,
    pub workspace_id: String,
    pub worktree_path: String,
    /// The stored state; `snoozed` past `snoozed_until` still reads as `snoozed` here.
    pub state: String,
    /// What the sidebar renders: the stored state, with an expired snooze read as `active` and a
    /// non-empty pin set read as `pinned`.
    pub effective_state: String,
    pub pinned_tabs: Vec<String>,
    pub pinned_at: Option<String>,
    pub settled_at: Option<String>,
    /// Why the row settled, when a caller named a reason (migration 0058). `None` for a manual
    /// settle and for every row that is not settled: the reducer clears it with the other state
    /// timestamps, so a row never explains a state it is not in.
    #[serde(default)]
    pub settle_reason: Option<String>,
    pub snoozed_until: Option<String>,
    pub archived_at: Option<String>,
    /// Server-computed order inside the row's workspace section.
    pub position: i64,
    /// Bumped on every write; a client undo compares it and refuses a stale write.
    pub revision: i64,
    pub updated_at: String,
    /// The row's pull request, as the last read-only sync observed it (`lanes/pull_request.rs`).
    ///
    /// `None` covers both "this row has no pull request" and "no sync has looked yet", which read
    /// the same on purpose: neither can be rendered as a PR link. The join is the row's worktree
    /// key to the lane key(s) it can own -- one rule, shared with the settle sweep
    /// (`pull_request::candidates_of`), so a row never shows a PR the settle rule cannot see.
    #[serde(default)]
    pub pull_request: Option<LanePullRequest>,
}

/// One workspace's rows, already in the order the sidebar renders them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LaneLifecycleSection {
    pub workspace_id: String,
    pub rows: Vec<LaneLifecycle>,
}

/// The whole server-owned order: sections by workspace, rows by state rank then position.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LaneLifecycleModel {
    pub sections: Vec<LaneLifecycleSection>,
    /// Archived rows, outside the rendered order: a client that did not archive them itself
    /// marks its own checkout row with these and offers the way back.
    #[serde(default)]
    pub archived: Vec<LaneLifecycle>,
    /// Sum of every row's revision, archived included, so it never goes back when a row is
    /// archived and a client can tell "unchanged" from "re-read it".
    pub revision: i64,
}

/// A lifecycle write. `Activate` clears whatever state the row was in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LifecycleOp {
    Pin {
        pinned: bool,
    },
    /// `reason` is what the row records for settling (migration 0058): `None` for an owner's own
    /// settle, `Some("inactivity")` / `Some("pr_merged")` for the auto-settle rule.
    Settle {
        reason: Option<String>,
    },
    Snooze {
        until: Option<String>,
    },
    Archive,
    Activate,
}

impl LifecycleOp {
    pub fn as_str(&self) -> &'static str {
        match self {
            LifecycleOp::Pin { .. } => "pin",
            LifecycleOp::Settle { .. } => "settle",
            LifecycleOp::Snooze { .. } => "snooze",
            LifecycleOp::Archive => "archive",
            LifecycleOp::Activate => "activate",
        }
    }

    pub fn parse(name: &str, pinned: bool, until: Option<String>) -> Option<Self> {
        match name.trim() {
            "pin" => Some(LifecycleOp::Pin { pinned }),
            // A settle from the HTTP layer carries no reason: the owner did it, nobody guessed.
            "settle" => Some(LifecycleOp::Settle { reason: None }),
            "snooze" => Some(LifecycleOp::Snooze { until }),
            "archive" => Some(LifecycleOp::Archive),
            "activate" => Some(LifecycleOp::Activate),
            _ => None,
        }
    }
}

/// The result of a write. `Stale` is not an error: it is the undo guard, and the caller answers
/// 409 with the row the server actually holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Applied {
    Written(Box<LaneLifecycle>),
    Stale(Box<LaneLifecycle>),
}

const COLUMNS: &str = "worktree_key, workspace_id, worktree_path, state, pinned_at, settled_at, \
                       settle_reason, snoozed_until, archived_at, pinned_tabs, position, revision, \
                       updated_at";

#[derive(sqlx::FromRow)]
struct Row {
    worktree_key: String,
    workspace_id: String,
    worktree_path: String,
    state: String,
    pinned_at: Option<String>,
    settled_at: Option<String>,
    settle_reason: Option<String>,
    snoozed_until: Option<String>,
    archived_at: Option<String>,
    pinned_tabs: String,
    position: i64,
    revision: i64,
    updated_at: String,
}

impl Row {
    /// `pull_request` is the projection joined for this row, resolved by the caller: [`model`] joins
    /// the whole page in two queries, [`one`] and [`apply`] join a single row.
    fn into_lifecycle(self, now: &str, pull_request: Option<LanePullRequest>) -> LaneLifecycle {
        let pinned_tabs: Vec<String> = serde_json::from_str(&self.pinned_tabs).unwrap_or_default();
        let effective_state = effective_state(
            &self.state,
            self.snoozed_until.as_deref(),
            now,
            !pinned_tabs.is_empty(),
        );
        LaneLifecycle {
            worktree_key: self.worktree_key,
            workspace_id: self.workspace_id,
            worktree_path: self.worktree_path,
            state: self.state,
            effective_state: effective_state.to_owned(),
            pinned_tabs,
            pinned_at: self.pinned_at,
            settled_at: self.settled_at,
            settle_reason: self.settle_reason,
            snoozed_until: self.snoozed_until,
            archived_at: self.archived_at,
            position: self.position,
            revision: self.revision,
            updated_at: self.updated_at,
            pull_request,
        }
    }
}

/// The rendered state. An expiry is computed on read, so no background job is needed to wake a
/// snoozed row and a restart cannot leave one stuck.
pub fn effective_state(
    state: &str,
    snoozed_until: Option<&str>,
    now: &str,
    pinned: bool,
) -> &'static str {
    if pinned && state != "archived" {
        return "pinned";
    }
    match state {
        "snoozed" => match snoozed_until.and_then(parse_rfc3339) {
            Some(until) if until > parse_rfc3339(now).unwrap_or(until) => "snoozed",
            _ => "active",
        },
        "pinned" => "pinned",
        "settled" => "settled",
        "archived" => "archived",
        _ => "active",
    }
}

fn parse_rfc3339(text: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    chrono::DateTime::parse_from_rfc3339(text)
        .ok()
        .map(|value| value.with_timezone(&chrono::Utc))
}

/// The read path: every live row, sections by workspace, rows by state rank then position.
/// Archived rows are left out of the live list; they are reachable one by one.
///
/// Each row carries its recorded pull request (`LaneLifecycle::pull_request`), joined for the whole
/// page in two queries rather than two per row: this is the read a sidebar re-fetches on a timer.
pub async fn model(pool: &SqlitePool, now: &str) -> Result<LaneLifecycleModel> {
    let rows: Vec<Row> = sqlx::query_as(&format!(
        "SELECT {COLUMNS} FROM lane_lifecycles
          WHERE state <> 'archived'
          ORDER BY workspace_id ASC, position ASC, worktree_key ASC"
    ))
    .fetch_all(pool)
    .await?;
    let keys: Vec<(String, String)> = rows
        .iter()
        .map(|row| (row.worktree_key.clone(), row.worktree_path.clone()))
        .collect();
    let linked = pull_request::linked_by_row(pool, &keys).await?;
    let mut sections: Vec<LaneLifecycleSection> = Vec::new();
    let mut total = 0i64;
    for row in rows {
        let pr = linked.get(&row.worktree_key).cloned();
        let lifecycle = row.into_lifecycle(now, pr);
        total += lifecycle.revision;
        match sections.last_mut() {
            Some(section) if section.workspace_id == lifecycle.workspace_id => {
                section.rows.push(lifecycle);
            }
            _ => sections.push(LaneLifecycleSection {
                workspace_id: lifecycle.workspace_id.clone(),
                rows: vec![lifecycle],
            }),
        }
    }
    for section in &mut sections {
        section
            .rows
            .sort_by_key(|row| match row.effective_state.as_str() {
                "pinned" => 0,
                "active" | "snoozed" => 1,
                "settled" => 2,
                _ => 3,
            });
    }
    let archived: Vec<LaneLifecycle> = sqlx::query_as::<_, Row>(&format!(
        "SELECT {COLUMNS} FROM lane_lifecycles
          WHERE state = 'archived'
          ORDER BY workspace_id ASC, worktree_key ASC"
    ))
    .fetch_all(pool)
    .await?
    .into_iter()
    .map(|row| row.into_lifecycle(now, None))
    .collect();
    total += archived.iter().map(|row| row.revision).sum::<i64>();
    Ok(LaneLifecycleModel {
        sections,
        archived,
        revision: total,
    })
}

/// The model grouped as `workspaceId -> ordered worktree keys`, which is the exact input the
/// sidebar builder orders its rows with.
pub async fn order_by_workspace(
    pool: &SqlitePool,
    now: &str,
) -> Result<BTreeMap<String, Vec<String>>> {
    let model = model(pool, now).await?;
    Ok(model
        .sections
        .into_iter()
        .map(|section| {
            (
                section.workspace_id,
                section
                    .rows
                    .into_iter()
                    .map(|row| row.worktree_key)
                    .collect(),
            )
        })
        .collect())
}

pub async fn one(pool: &SqlitePool, key: &str, now: &str) -> Result<Option<LaneLifecycle>> {
    let row: Option<Row> = sqlx::query_as(&format!(
        "SELECT {COLUMNS} FROM lane_lifecycles WHERE worktree_key = ?"
    ))
    .bind(key)
    .fetch_optional(pool)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let linked = pull_request::for_row(pool, &row.worktree_key, &row.worktree_path).await?;
    Ok(Some(row.into_lifecycle(now, linked)))
}

/// Applies one lifecycle write to `key`.
///
/// `expected_revision` is the client's undo guard: a write carrying a revision the server has
/// already moved past is refused with [`Applied::Stale`] and changes nothing, which is what makes
/// a 5 s undo safe when two windows race. `None` skips the guard (first write of a row).
///
/// The row is created on first write, so a lifecycle survives an app restart even for a row the
/// server has never seen: the key is the worktree's identity, not an id minted at publish time.
pub async fn apply(
    pool: &SqlitePool,
    key: &str,
    workspace_id: &str,
    path: &str,
    op: &LifecycleOp,
    expected_revision: Option<i64>,
    now: &str,
) -> Result<Applied> {
    if matches!(op, LifecycleOp::Snooze { until: None }) && parse_rfc3339(now).is_none() {
        return Err(HubError::message(
            "now must be an RFC 3339 timestamp to calculate the default snooze",
        ));
    }
    if !valid_key(key) {
        return Err(HubError::message(format!("not a lifecycle key: {key}")));
    }
    let mut tx = pool.begin_write().await?;
    converge_managed_row(&mut tx, key, workspace_id, path).await?;
    let current: Option<(i64, i64)> =
        sqlx::query_as("SELECT revision, position FROM lane_lifecycles WHERE worktree_key = ?")
            .bind(key)
            .fetch_optional(&mut *tx)
            .await?;
    if let (Some(expected), Some((revision, _))) = (expected_revision, current) {
        if revision != expected {
            let row: Option<Row> = sqlx::query_as(&format!(
                "SELECT {COLUMNS} FROM lane_lifecycles WHERE worktree_key = ?"
            ))
            .bind(key)
            .fetch_optional(&mut *tx)
            .await?;
            tx.commit().await?;
            return Ok(match row {
                Some(row) => {
                    let linked =
                        pull_request::for_row(pool, &row.worktree_key, &row.worktree_path).await?;
                    Applied::Stale(Box::new(row.into_lifecycle(now, linked)))
                }
                None => Applied::Stale(Box::new(empty_row(key, workspace_id, path, now))),
            });
        }
    }
    let position = match current {
        Some((_, position)) => position,
        // New rows land after everything the workspace already has, keeping import order.
        None => {
            sqlx::query_scalar::<_, Option<i64>>(
                "SELECT MAX(position) FROM lane_lifecycles WHERE workspace_id = ?",
            )
            .bind(workspace_id)
            .fetch_one(&mut *tx)
            .await?
            .unwrap_or(-1)
                + 1
        }
    };
    // Exactly one timestamp column carries the new state; the others are cleared, so a row
    // never claims two states at once. `settle_reason` is one of those state evidence columns:
    // only `Settle` sets it, every other op clears it.
    let (
        state,
        pinned_at,
        settled_at,
        settle_reason,
        snoozed_until,
        archived_at,
    ): LifecycleStateColumns = match op {
        LifecycleOp::Pin { pinned } => (
            if *pinned { "pinned" } else { "active" },
            pinned.then(|| now.to_owned()),
            None,
            None,
            None,
            None,
        ),
        LifecycleOp::Settle { reason } => (
            "settled",
            None,
            Some(now.to_owned()),
            reason.clone(),
            None,
            None,
        ),
        LifecycleOp::Snooze { until } => (
            "snoozed",
            None,
            None,
            None,
            Some(match until {
                Some(until) => until.clone(),
                None => (parse_rfc3339(now).ok_or_else(|| {
                    HubError::message(
                        "now must be an RFC 3339 timestamp to calculate the default snooze",
                    )
                })? + chrono::Duration::seconds(DEFAULT_SNOOZE_SECONDS))
                    .to_rfc3339(),
            }),
            None,
        ),
        LifecycleOp::Archive => ("archived", None, None, None, None, Some(now.to_owned())),
        LifecycleOp::Activate => ("active", None, None, None, None, None),
    };
    sqlx::query(
        "INSERT INTO lane_lifecycles(worktree_key, workspace_id, worktree_path, state, pinned_at,
             settled_at, settle_reason, snoozed_until, archived_at, pinned_tabs, position,
             revision, updated_at, created_at)
         VALUES(?, ?, ?, ?, ?, ?, ?, ?, ?, '[]', ?, 1, ?, ?)
         ON CONFLICT(worktree_key) DO UPDATE SET
             state = excluded.state,
             worktree_path = excluded.worktree_path,
             pinned_at = excluded.pinned_at,
             settled_at = excluded.settled_at,
             settle_reason = excluded.settle_reason,
             snoozed_until = excluded.snoozed_until,
             archived_at = excluded.archived_at,
             revision = lane_lifecycles.revision + 1,
             updated_at = excluded.updated_at",
    )
    .bind(key)
    .bind(workspace_id)
    .bind(path)
    .bind(state)
    .bind(&pinned_at)
    .bind(&settled_at)
    .bind(&settle_reason)
    .bind(&snoozed_until)
    .bind(&archived_at)
    .bind(position)
    .bind(now)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    let row: Row = sqlx::query_as(&format!(
        "SELECT {COLUMNS} FROM lane_lifecycles WHERE worktree_key = ?"
    ))
    .bind(key)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    // The answer is the row a client replaces its own copy with, so it carries the PR link too;
    // the join runs after the commit, outside the write lock.
    let linked = pull_request::for_row(pool, &row.worktree_key, &row.worktree_path).await?;
    Ok(Applied::Written(Box::new(row.into_lifecycle(now, linked))))
}

fn empty_row(key: &str, workspace_id: &str, path: &str, now: &str) -> LaneLifecycle {
    LaneLifecycle {
        worktree_key: key.to_owned(),
        workspace_id: workspace_id.to_owned(),
        worktree_path: path.to_owned(),
        state: "active".into(),
        effective_state: "active".into(),
        pinned_tabs: Vec::new(),
        pinned_at: None,
        settled_at: None,
        settle_reason: None,
        snoozed_until: None,
        archived_at: None,
        position: 0,
        revision: 0,
        updated_at: now.to_owned(),
        // A row the store does not hold has nothing recorded against it, by definition.
        pull_request: None,
    }
}

/// Replaces the per-worktree pin set folded from `SET_TAB_PINNED`. The row reads as `pinned`
/// while the set is non-empty, so pinning a tab needs no separate state write.
pub async fn set_pinned_tabs(
    pool: &SqlitePool,
    key: &str,
    workspace_id: &str,
    path: &str,
    pinned_tabs: &[String],
    now: &str,
) -> Result<LaneLifecycle> {
    if !valid_key(key) {
        return Err(HubError::message(format!("not a lifecycle key: {key}")));
    }
    let encoded =
        serde_json::to_string(pinned_tabs).map_err(|error| HubError::message(error.to_string()))?;
    let mut tx = pool.begin_write().await?;
    converge_managed_row(&mut tx, key, workspace_id, path).await?;
    let position = sqlx::query_scalar::<_, Option<i64>>(
        "SELECT MAX(position) FROM lane_lifecycles WHERE workspace_id = ?",
    )
    .bind(workspace_id)
    .fetch_one(&mut *tx)
    .await?
    .unwrap_or(-1)
        + 1;
    sqlx::query(
        "INSERT INTO lane_lifecycles(worktree_key, workspace_id, worktree_path, state, pinned_tabs,
             position, revision, updated_at, created_at)
         VALUES(?, ?, ?, 'active', ?, ?, 1, ?, ?)
         ON CONFLICT(worktree_key) DO UPDATE SET
             pinned_tabs = excluded.pinned_tabs,
             worktree_path = excluded.worktree_path,
             revision = lane_lifecycles.revision + 1,
             updated_at = excluded.updated_at",
    )
    .bind(key)
    .bind(workspace_id)
    .bind(path)
    .bind(&encoded)
    .bind(position)
    .bind(now)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    let row: Row = sqlx::query_as(&format!(
        "SELECT {COLUMNS} FROM lane_lifecycles WHERE worktree_key = ?"
    ))
    .bind(key)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    let linked = pull_request::for_row(pool, &row.worktree_key, &row.worktree_path).await?;
    Ok(row.into_lifecycle(now, linked))
}

/// Whether a workspace segment carries its own machine/host scope (key format 2 `<machine>~<ws>`
/// or an SSH project workspace `ssh:...`) so group sections must never confuse it with another
/// machine's rows.
pub fn is_scoped_workspace(workspace: &str) -> bool {
    is_qualified(workspace) || workspace.starts_with("ssh:")
}

/// Promote a provisional path identity when the caller supplies the managed identity. Renaming
/// the row preserves state, pins, order, timestamps and revision instead of inserting a sibling.
async fn converge_managed_row(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    key: &str,
    workspace_id: &str,
    path: &str,
) -> Result<()> {
    if !key.starts_with("w:") || path.is_empty() {
        return Ok(());
    }
    // A machine-qualified or SSH-scoped key names its own workspace; the section it is stored
    // under can be a sidebar group's, which may belong to another machine, so never converge a
    // different machine's provisional row into this key.
    let provisional_owner = match key_workspace(key) {
        Some(owner) if is_scoped_workspace(owner) => owner,
        _ if is_scoped_workspace(workspace_id) => return Ok(()),
        _ => workspace_id,
    };
    let exact_provisional = worktree_key(provisional_owner, path, None);
    let provisional = if sqlx::query_scalar::<_, String>(
        "SELECT worktree_key FROM lane_lifecycles WHERE worktree_key = ?",
    )
    .bind(&exact_provisional)
    .fetch_optional(&mut **tx)
    .await?
    .is_some()
    {
        exact_provisional
    } else if is_drive_path(&normalize_path(path)) {
        let prefix = format!("p:{provisional_owner}/");
        let candidates: Vec<String> = sqlx::query_scalar(
            "SELECT worktree_key FROM lane_lifecycles
              WHERE substr(worktree_key, 1, length(?1)) = ?1
              ORDER BY worktree_key ASC",
        )
        .bind(&prefix)
        .fetch_all(&mut **tx)
        .await?;
        candidates
            .into_iter()
            .find(|candidate| candidate.eq_ignore_ascii_case(&exact_provisional))
            .unwrap_or(exact_provisional)
    } else {
        exact_provisional
    };
    let existing: Option<String> =
        sqlx::query_scalar("SELECT worktree_key FROM lane_lifecycles WHERE worktree_key = ?")
            .bind(key)
            .fetch_optional(&mut **tx)
            .await?;
    if existing.is_some() {
        // An old import could already have created the alias. The managed row owns state;
        // preserve the imported order before removing that obsolete alias.
        sqlx::query(
            "UPDATE lane_lifecycles SET position = COALESCE(
                 (SELECT position FROM lane_lifecycles WHERE worktree_key = ?), position)
             WHERE worktree_key = ?",
        )
        .bind(&provisional)
        .bind(key)
        .execute(&mut **tx)
        .await?;
        sqlx::query("DELETE FROM lane_lifecycles WHERE worktree_key = ?")
            .bind(&provisional)
            .execute(&mut **tx)
            .await?;
    } else {
        sqlx::query(
            "UPDATE lane_lifecycles SET worktree_key = ?, worktree_path = ? WHERE worktree_key = ?",
        )
        .bind(key)
        .bind(path)
        .bind(&provisional)
        .execute(&mut **tx)
        .await?;
    }
    Ok(())
}

/// The stored row one candidate `(key, path)` names, as `(worktree_key, worktree_path)`.
///
/// Existing managed rows beat path aliases, even when the import sends an explicit p: key.
/// Machine-qualified and SSH-scoped keys only ever resolve to rows of the same scope: a group
/// section holds rows of several machines, and two of them can share a folder path. Windows drive
/// paths fall back to ASCII case-insensitive matching (restricted to the same workspace for `p:`
/// keys) so `c:/repo` and `C:/repo` converge to one row.
async fn stored_order_match(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    workspace_id: &str,
    key: &str,
    path: &str,
) -> Result<Option<(String, String)>> {
    let machine = key_machine(key);
    let ws = key_workspace(key);
    let ssh_ws = ws.filter(|segment| segment.starts_with("ssh:"));
    let same_scope = |stored_key: &str| {
        if machine.is_some() {
            key_machine(stored_key) == machine
        } else if ssh_ws.is_some() {
            key_workspace(stored_key) == ssh_ws
        } else {
            key_machine(stored_key).is_none()
                && !key_workspace(stored_key).is_some_and(|segment| segment.starts_with("ssh:"))
        }
    };
    let norm_path = normalize_path(path);
    let drive = !norm_path.is_empty() && is_drive_path(&norm_path);
    // A qualified or SSH-scoped row may sit in another section already (its own, or a group's),
    // so its scope's rows are candidates wherever they are stored. Unqualified Windows drive paths
    // also search their own workspace prefix so cross-section case-variant reorders converge.
    let scope_prefix = machine
        .map(|machine| format!("{machine}{MACHINE_SEPARATOR}"))
        .or_else(|| ssh_ws.map(|segment| format!("{segment}/")))
        .or_else(|| {
            drive
                .then_some(ws)
                .flatten()
                .filter(|segment| !segment.is_empty())
                .map(|segment| format!("{segment}/"))
        })
        .unwrap_or_default();
    let mut stored: Vec<(String, String)> = sqlx::query_as(
        "SELECT worktree_key, worktree_path FROM lane_lifecycles
          WHERE workspace_id = ?1
             OR (?2 <> '' AND substr(worktree_key, 3, length(?2)) = ?2)
          ORDER BY worktree_key ASC",
    )
    .bind(workspace_id)
    .bind(&scope_prefix)
    .fetch_all(&mut **tx)
    .await?;
    // 1. Exact managed `w:` path match within scope.
    let exact_managed = stored.iter().position(|(stored_key, stored_path)| {
        !norm_path.is_empty()
            && stored_key.starts_with("w:")
            && same_scope(stored_key.as_str())
            && normalize_path(stored_path) == norm_path
    });
    // 2. Windows drive ASCII case-insensitive `w:` path match within scope (managed rows always
    //    beat stale `p:` path aliases, even when drive/path casing differs).
    let ci_managed = exact_managed.or_else(|| {
        if !drive {
            return None;
        }
        stored.iter().position(|(stored_key, stored_path)| {
            stored_key.starts_with("w:")
                && same_scope(stored_key.as_str())
                && normalize_path(stored_path).eq_ignore_ascii_case(&norm_path)
        })
    });
    // 3. Exact lifecycle key match.
    let exact_key =
        ci_managed.or_else(|| stored.iter().position(|(stored_key, _)| stored_key == key));
    // 4. Windows drive ASCII case-insensitive `p:` match restricted to exact same key_workspace.
    let matched = exact_key.or_else(|| {
        if !drive || !key.starts_with("p:") {
            return None;
        }
        stored.iter().position(|(stored_key, _)| {
            stored_key.starts_with("p:")
                && key_workspace(stored_key) == ws
                && stored_key.eq_ignore_ascii_case(key)
        })
    });
    Ok(matched.map(|index| stored.swap_remove(index)))
}

/// Resolve one import/reorder identifier to its canonical `(worktree_key, worktree_path)` before
/// writing, so callers can deduplicate on the resolved key and track the exact rows written.
async fn resolve_order_row(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    workspace_id: &str,
    identifier: &str,
) -> Result<(String, String)> {
    let trimmed = identifier.trim();
    let candidates: Vec<(String, String)> = if valid_key(trimmed) {
        let path = match trimmed.strip_prefix("p:") {
            Some(rest) => {
                let encoded = rest
                    .split_once('/')
                    .map(|(_, path)| path)
                    .unwrap_or_default();
                if is_drive_path(encoded) {
                    encoded.to_owned()
                } else {
                    format!("/{encoded}")
                }
            }
            None => String::new(),
        };
        vec![(trimmed.to_owned(), path)]
    } else {
        section_readings(workspace_id, trimmed)
            .into_iter()
            .filter_map(|reading| {
                let key = reading.key(workspace_id)?;
                Some((key, reading.path().to_owned()))
            })
            .collect()
    };
    let Some((mut key, mut path)) = candidates.first().cloned() else {
        return Err(HubError::message(format!(
            "identifier names no row: {identifier}"
        )));
    };
    for (candidate_key, candidate_path) in &candidates {
        if let Some((managed, directory)) =
            stored_order_match(tx, workspace_id, candidate_key, candidate_path).await?
        {
            key = managed;
            path = if directory.is_empty() {
                candidate_path.clone()
            } else {
                directory
            };
            break;
        }
    }
    Ok((key, path))
}

async fn write_order_row(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    workspace_id: &str,
    key: &str,
    path: &str,
    position: i64,
    now: &str,
) -> Result<()> {
    converge_managed_row(tx, key, workspace_id, path).await?;
    // The section is part of what an order writes: the client orders a sidebar group under one
    // section id, so a row can move from its own section into its group's even when its index is
    // unchanged, and the read model (grouped by `workspace_id`) must then list it there.
    sqlx::query(
        "INSERT INTO lane_lifecycles(worktree_key, workspace_id, worktree_path, state, pinned_tabs,
             position, revision, updated_at, created_at)
         VALUES(?, ?, ?, 'active', '[]', ?, 1, ?, ?)
         ON CONFLICT(worktree_key) DO UPDATE SET
             position = excluded.position,
             workspace_id = excluded.workspace_id,
             worktree_path = CASE WHEN excluded.worktree_path <> '' THEN excluded.worktree_path
                                 ELSE lane_lifecycles.worktree_path END,
             revision = lane_lifecycles.revision + 1,
             updated_at = excluded.updated_at
         WHERE lane_lifecycles.position IS NOT excluded.position
            OR lane_lifecycles.workspace_id IS NOT excluded.workspace_id
            OR (excluded.worktree_path <> ''
                AND lane_lifecycles.worktree_path IS NOT excluded.worktree_path)",
    )
    .bind(key)
    .bind(workspace_id)
    .bind(path)
    .bind(position)
    .bind(now)
    .bind(now)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Resolve and store import/reorder identically. The key's normalised path is identity only;
/// `worktree_path` retains the actual directory used by activity and PR ownership joins.
///
/// An identifier with two readings ([`identifier_readings`]) takes the first one that names a
/// stored row, and the preferred one when none does, so an ambiguous drive letter never mints a
/// row next to the one it already names.
async fn store_order_row(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    workspace_id: &str,
    identifier: &str,
    position: i64,
    now: &str,
) -> Result<String> {
    let (key, path) = resolve_order_row(tx, workspace_id, identifier).await?;
    write_order_row(tx, workspace_id, &key, &path, position, now).await?;
    Ok(key)
}

/// A listed row's authoritative identity, supplied by the same worktree listing the UI renders.
///
/// `legacy_key` is the row's pre-format-2 key (under the viewer's own workspace id, unqualified).
/// A hub that predates it ignores it, so a client can always send it; the legacy section a client
/// may also send is not read.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListedIdentity {
    pub worktree_key: String,
    pub workspace_id: String,
    pub path: String,
    #[serde(default)]
    pub legacy_key: Option<String>,
}

/// The `hub_meta` key prefix recording that a canonical key was filled from its legacy row.
pub const LEGACY_FILL_MARKER: &str = "lane_lifecycles.legacy_filled:";

/// Resolve provisional imports before rendering, including when listing arrives after import.
/// This only renames existing rows: listing a checkout must not create a lifecycle or wake it.
///
/// It also converges a legacy row onto the machine-qualified key ([`fill_from_legacy`]), the one
/// exception to "creates nothing": the copy exists only because the legacy row does.
pub async fn reconcile_identities(pool: &SqlitePool, rows: &[ListedIdentity]) -> Result<()> {
    let mut tx = pool.begin_write().await?;
    for row in rows {
        for key in std::iter::once(&row.worktree_key).chain(row.legacy_key.as_ref()) {
            if !valid_key(key) {
                return Err(HubError::message(format!("not a lifecycle key: {key}")));
            }
        }
        converge_managed_row(&mut tx, &row.worktree_key, &row.workspace_id, &row.path).await?;
        sqlx::query("UPDATE lane_lifecycles SET worktree_path = ? WHERE worktree_key = ?")
            .bind(&row.path)
            .bind(&row.worktree_key)
            .execute(&mut *tx)
            .await?;
        if let Some(legacy) = row.legacy_key.as_deref() {
            fill_from_legacy(&mut tx, row, legacy).await?;
        }
    }
    tx.commit().await?;
    Ok(())
}

/// Copies a listed row's legacy lifecycle onto its machine-qualified key, at most once per
/// canonical key, for both `w:` and `p:` keys.
///
/// - No canonical row: the legacy row is copied to the canonical key and section, with its state,
///   pins, position and timestamps, and `revision` reset to 0 (the first client write's guard).
/// - A canonical row still in the default state (`active`, no pinned tabs), e.g. one a reorder
///   created first: it takes the legacy row's state columns and keeps its own position. Its
///   revision moves only when that changes a column, so a default legacy row bumps nothing.
/// - A canonical row with its own state keeps it.
///
/// In every case the `hub_meta` key [`LEGACY_FILL_MARKER`]`<canonicalKey>` is written in the same
/// transaction, and a key that has it is never filled again: an unpin, activate or unsnooze on the
/// canonical row is not undone by the next listing. A legacy key with no row fills nothing and
/// writes no marker. Two canonical keys naming one legacy row each get their own copy.
///
/// The legacy row is never modified or deleted: an older desktop keeps reading and writing it
/// during the rolling upgrade (`ui/src/lib/sidebarPersistence.ts` `laneLifecycleKey`), so it loses
/// nothing. The cost is that an older and a newer desktop do not see each other's lane edits until
/// both are upgraded. Removing legacy rows is a follow-up once every owner machine runs format 2.
async fn fill_from_legacy(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    row: &ListedIdentity,
    legacy: &str,
) -> Result<()> {
    let canonical = row.worktree_key.as_str();
    if legacy == canonical {
        return Ok(());
    }
    let marker = format!("{LEGACY_FILL_MARKER}{canonical}");
    let filled: Option<String> = sqlx::query_scalar("SELECT value FROM hub_meta WHERE key = ?")
        .bind(&marker)
        .fetch_optional(&mut **tx)
        .await?;
    let legacy_exists: Option<String> =
        sqlx::query_scalar("SELECT worktree_key FROM lane_lifecycles WHERE worktree_key = ?")
            .bind(legacy)
            .fetch_optional(&mut **tx)
            .await?;
    if filled.is_some() || legacy_exists.is_none() {
        return Ok(());
    }
    let canonical_state: Option<(String, String)> =
        sqlx::query_as("SELECT state, pinned_tabs FROM lane_lifecycles WHERE worktree_key = ?")
            .bind(canonical)
            .fetch_optional(&mut **tx)
            .await?;
    match canonical_state {
        None => {
            sqlx::query(
                "INSERT INTO lane_lifecycles(worktree_key, workspace_id, worktree_path, state,
                     pinned_at, settled_at, settle_reason, snoozed_until, archived_at, pinned_tabs,
                     position, revision, updated_at, created_at)
                 SELECT ?, ?, CASE WHEN ? <> '' THEN ? ELSE worktree_path END, state, pinned_at,
                     settled_at, settle_reason, snoozed_until, archived_at, pinned_tabs, position,
                     0, updated_at, created_at
                   FROM lane_lifecycles WHERE worktree_key = ?",
            )
            .bind(canonical)
            .bind(&row.workspace_id)
            .bind(&row.path)
            .bind(&row.path)
            .bind(legacy)
            .execute(&mut **tx)
            .await?;
        }
        Some((state, pinned_tabs)) if state == "active" && pinned_tabs == "[]" => {
            // A legacy row that holds exactly the canonical row's state changes nothing, so it
            // must not bump the revision either: a client that read the canonical row before this
            // listing would otherwise get a spurious 409 on its next guarded write.
            sqlx::query(
                "UPDATE lane_lifecycles SET
                     (state, pinned_at, settled_at, settle_reason, snoozed_until, archived_at,
                      pinned_tabs) =
                     (SELECT state, pinned_at, settled_at, settle_reason, snoozed_until,
                             archived_at, pinned_tabs
                        FROM lane_lifecycles WHERE worktree_key = ?1),
                     revision = revision + 1
                 WHERE worktree_key = ?2
                   AND NOT EXISTS (
                       SELECT 1 FROM lane_lifecycles AS legacy
                        WHERE legacy.worktree_key = ?1
                          AND legacy.state IS lane_lifecycles.state
                          AND legacy.pinned_at IS lane_lifecycles.pinned_at
                          AND legacy.settled_at IS lane_lifecycles.settled_at
                          AND legacy.settle_reason IS lane_lifecycles.settle_reason
                          AND legacy.snoozed_until IS lane_lifecycles.snoozed_until
                          AND legacy.archived_at IS lane_lifecycles.archived_at
                          AND legacy.pinned_tabs IS lane_lifecycles.pinned_tabs)",
            )
            .bind(legacy)
            .bind(canonical)
            .execute(&mut **tx)
            .await?;
        }
        Some(_) => {}
    }
    sqlx::query("INSERT OR IGNORE INTO hub_meta(key, value) VALUES(?, ?)")
        .bind(&marker)
        .bind(legacy)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// The server-owned section order for one workspace: `keys` become positions `0..n` (after
/// resolving aliases and deduplicating on canonical key, preserving first occurrence). Live rows
/// already in `workspace_id` that were not named (offline machines, deleted checkouts, hidden
/// rows) are pushed past `n` only where they would collide, preserving their relative order
/// without touching `updated_at` (7-day idle clock) or `revision` (pending 5 s undo guards).
pub async fn reorder(
    pool: &SqlitePool,
    workspace_id: &str,
    keys: &[String],
    now: &str,
) -> Result<()> {
    for key in keys {
        if !valid_key(key) {
            return Err(HubError::message(format!("not a lifecycle key: {key}")));
        }
    }
    let mut tx = pool.begin_write().await?;
    let mut written_set = std::collections::HashSet::with_capacity(keys.len());
    let mut next_written_pos = 0i64;
    for key in keys {
        let (canonical_key, path) = resolve_order_row(&mut tx, workspace_id, key).await?;
        if written_set.insert(canonical_key.clone()) {
            write_order_row(
                &mut tx,
                workspace_id,
                &canonical_key,
                &path,
                next_written_pos,
                now,
            )
            .await?;
            next_written_pos += 1;
        }
    }
    let unmentioned: Vec<(String, i64)> = sqlx::query_as(
        "SELECT worktree_key, position FROM lane_lifecycles
          WHERE workspace_id = ? AND state <> 'archived'
          ORDER BY position ASC, worktree_key ASC",
    )
    .bind(workspace_id)
    .fetch_all(&mut *tx)
    .await?;
    let mut next_pos = next_written_pos;
    for (row_key, pos) in unmentioned {
        if written_set.contains(&row_key) {
            continue;
        }
        if pos >= next_pos {
            break;
        }
        sqlx::query("UPDATE lane_lifecycles SET position = ? WHERE worktree_key = ?")
            .bind(next_pos)
            .bind(&row_key)
            .execute(&mut *tx)
            .await?;
        next_pos += 1;
    }
    tx.commit().await?;
    Ok(())
}

/// One way to read an order identifier: the qualifier before its path, if any, and the path.
///
/// Both the drag handler and the pre-server `localStorage` order speak one vocabulary, and only
/// one of its shapes is a qualifier plus a path: `sidebar-worktree:<group>:<rowWorkspace>:<path>`
/// sortable ids and `<workspace>:<path>` member keys.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IdentifierReading<'a> {
    qualifier: Option<&'a str>,
    path: &'a str,
    /// The POSIX reading of an ambiguous drive letter: the qualifier is `<group>:<letter>`, the
    /// letter being a one-letter row workspace.
    letter_row: bool,
}

impl<'a> IdentifierReading<'a> {
    pub fn path(self) -> &'a str {
        self.path
    }

    /// The machine-qualified workspace this reading names as its row's owner, if any.
    ///
    /// A 3-part sortable id (`sidebar-worktree:<group>:<machineId>~<workspaceId>:<path>`) and a
    /// member key (`<machineId>~<workspaceId>:<path>`) name their row's own qualified workspace,
    /// which wins over the section it is ordered under: a group section holds rows of several
    /// machines, so the section alone cannot say which machine a path belongs to. A 2-part
    /// sortable id (`sidebar-worktree:<group>:<path>`) and a bare path name no owner (`None`),
    /// even under a qualified section: the caller looks the path up in that section rather than
    /// assuming the group's machine.
    pub fn owner(self) -> Option<&'a str> {
        let qualifier = self.qualifier?;
        let row = match qualifier.strip_prefix(SORTABLE_PREFIX) {
            Some(sortable) => sortable.rsplit_once(':')?.1,
            None => qualifier.rsplit(':').next()?,
        };
        is_qualified(row).then_some(row)
    }

    /// The SSH-scoped workspace (`ssh:...`) this reading names as its row's owner, if any.
    ///
    /// Kept separate from [`Self::owner`] so legacy pre-format-2 imports into plain sections
    /// (`sidebar-worktree:ferryx:ssh:abc:<path>`) still resolve against existing plain rows when
    /// no `ssh:...` row exists, while live drag resolution (`stored_for_reading`) can match an
    /// existing `w:ssh:...` / `p:ssh:...` row first without misreading a 2-part
    /// `sidebar-worktree:ssh:...:<path>` group id as a row owner.
    pub fn ssh_owner(self) -> Option<&'a str> {
        let qualifier = self.qualifier?;
        match qualifier.strip_prefix(SORTABLE_PREFIX) {
            Some(sortable) => {
                let pos = sortable.find(":ssh:")?;
                Some(&sortable[pos + 1..])
            }
            None => qualifier.starts_with("ssh:").then_some(qualifier),
        }
    }

    /// Whether this reading's group is the section `workspace_id`, each reading by its own shape.
    ///
    /// The POSIX reading of an ambiguous drive letter is `<group>:<letter>`, so its group is the
    /// qualifier without that trailing `:<letter>`, and it must be the section exactly. Any other
    /// sortable reading is `<group>` (2-part) or `<group>:<rowWorkspace>` (3-part), where both the
    /// group and the row workspace may themselves hold a `:` (`ssh:<hash>`, `daemon:<hash>`), so
    /// it belongs when the qualifier is the section or starts with `<section>:`. Anything but a
    /// sortable id names no group and always belongs.
    fn in_section(self, workspace_id: &str) -> bool {
        let Some(sortable) = self
            .qualifier
            .and_then(|qualifier| qualifier.strip_prefix(SORTABLE_PREFIX))
        else {
            return true;
        };
        if self.letter_row {
            return sortable.get(..sortable.len().saturating_sub(2)) == Some(workspace_id);
        }
        sortable == workspace_id
            || sortable
                .strip_prefix(workspace_id)
                .is_some_and(|rest| rest.starts_with(':'))
    }

    /// The `p:` key this reading derives, owned by its own machine or else by `workspace_id`.
    /// `None` when the path has no segment.
    pub fn key(self, workspace_id: &str) -> Option<String> {
        let derived = worktree_key(self.owner().unwrap_or(workspace_id), self.path, None);
        valid_key(&derived).then_some(derived)
    }
}

/// Every reading of an order identifier, the preferred one first; never empty.
///
/// The qualifier ends at the first `:` that is followed by a path, i.e. a `/` or a drive path. A
/// sortable id always has a group, so its prefix alone is never a qualifier, and a bare path,
/// drive path included, has no qualifier.
///
/// A drive path there is ambiguous: `<letter>:/` is a Windows drive, but a one-letter workspace id
/// is legal too (a repo folder named `x` derives workspace `x`). So `sidebar-worktree:x:x:/a`
/// is the POSIX path `/a` of row workspace `x` or the drive path `x:/a` of group `x`. Both
/// readings are returned, POSIX first only when the letter is the id's own group (`x:x`), and
/// the caller that can read the store takes the one that names a stored row
/// ([`section_readings`] first drops a reading whose group is not the section). The drive is the
/// only reading when the letter cannot be a workspace: the segment beside it is machine-qualified
/// (format 2, where every workspace segment is `<machineId>~<workspaceId>`, never one letter, so
/// `sidebar-worktree:g:M~ws:C:/a` is only `C:/a`), or the letter is followed by `\`, which no
/// POSIX path starts with.
pub fn identifier_readings(identifier: &str) -> Vec<IdentifierReading<'_>> {
    let identifier = identifier.trim();
    let bare = IdentifierReading {
        qualifier: None,
        path: identifier,
        letter_row: false,
    };
    if is_drive_path(identifier) {
        return vec![bare];
    }
    let Some(at) = identifier
        .match_indices(':')
        .map(|(at, _)| at)
        .filter(|&at| identifier.get(..=at) != Some(SORTABLE_PREFIX))
        .find(|&at| {
            let rest = &identifier[at + 1..];
            rest.starts_with('/') || is_drive_path(rest)
        })
    else {
        return vec![bare];
    };
    let rest = &identifier[at + 1..];
    let drive = IdentifierReading {
        qualifier: Some(&identifier[..at]),
        path: rest,
        letter_row: false,
    };
    if !is_drive_path(rest) {
        return vec![drive];
    }
    // The letter's own `:` sits at `at + 2`; the POSIX reading splits there.
    let posix = IdentifierReading {
        qualifier: Some(&identifier[..at + 2]),
        path: &rest[2..],
        letter_row: true,
    };
    // The letter cannot be a workspace when the segment it would sit beside is machine-qualified
    // (format 2 never has a one-letter workspace segment) or when it is followed by `\`, which
    // no POSIX path starts with. Then the drive is the only reading: offering the POSIX one as a
    // fallback would let a Windows row's order land on another row at the drive-stripped path.
    let beside = identifier[..at].rsplit(':').next().unwrap_or_default();
    if is_qualified(beside) || rest.as_bytes()[2] == b'\\' {
        return vec![drive];
    }
    // POSIX first only for a project's own one-letter workspace (`sidebar-worktree:x:x:/a`,
    // the letter is its group); anywhere else a lone letter before `:/` is far likelier a drive.
    if identifier[..at].strip_prefix(SORTABLE_PREFIX) == Some(&rest[..1]) {
        vec![posix, drive]
    } else {
        vec![drive, posix]
    }
}

/// The readings of `identifier` that belong to the section `workspace_id` it was ordered under,
/// preferred first; never empty.
///
/// A sortable id carries its group, which is the section's own workspace id, so a reading whose
/// group differs is not a reading of this drag: `sidebar-worktree:ferryx:ferryx:C:/p` ordered under
/// `ferryx` is the drive path `C:/p` (group `ferryx`), never the POSIX `/p` of group
/// `ferryx:ferryx`, so it cannot land on a Mac row at `/p`; `sidebar-worktree:x:x:/a` keeps both
/// readings because both have group `x`. When no reading matches the section, the readings stand
/// as they are.
pub fn section_readings<'a>(workspace_id: &str, identifier: &'a str) -> Vec<IdentifierReading<'a>> {
    let readings = identifier_readings(identifier);
    let in_section: Vec<IdentifierReading<'a>> = readings
        .iter()
        .copied()
        .filter(|reading| reading.in_section(workspace_id))
        .collect();
    if in_section.is_empty() {
        readings
    } else {
        in_section
    }
}

/// A single ASCII letter, a colon, then a separator: `C:/x` and `c:\x`. Nothing else is a drive.
pub fn is_drive_path(identifier: &str) -> bool {
    let bytes = identifier.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'/' || bytes[2] == b'\\')
}

/// The lifecycle key one order identifier names, derived without reading the database.
///
/// This is the single place the identifier vocabulary becomes a key, shared by the drag path
/// (`resolve_identifier`) and the one-time import, so the two cannot mint two keys for one row.
/// A caller that already sends keys is accepted unchanged; everything else is normalised through
/// [`worktree_key`], which is the only place a `p:` key is minted, from the first reading that
/// names a path. `None` means the identifier names no row at all (empty, or a path with no
/// segment), which the callers drop rather than store as a key no read could match.
pub fn key_for_identifier(workspace_id: &str, identifier: &str) -> Option<String> {
    let identifier = identifier.trim();
    if identifier.is_empty() {
        return None;
    }
    if valid_key(identifier) {
        return Some(identifier.to_owned());
    }
    section_readings(workspace_id, identifier)
        .into_iter()
        .find_map(|reading| reading.key(workspace_id))
}

/// The prefix of the sidebar drag handler's sortable ids.
const SORTABLE_PREFIX: &str = "sidebar-worktree:";

/// The `hub_meta` key recording that the desktop's `localStorage` order was already imported.
pub const IMPORT_MARKER: &str = "lane_lifecycles.imported";

/// True once the one-time import happened; from then on the server order is the only order.
pub async fn already_imported(pool: &SqlitePool) -> Result<bool> {
    let marked: Option<String> = sqlx::query_scalar("SELECT value FROM hub_meta WHERE key = ?")
        .bind(IMPORT_MARKER)
        .fetch_optional(pool)
        .await?;
    Ok(marked.is_some())
}

/// The ONE-TIME import of the desktop's `localStorage` `WorktreeOrder`.
///
/// The payload is what `localStorage` actually holds, i.e. the identifiers the drag handler had --
/// `sidebar-worktree:...` sortable ids, `<workspace>:<path>` member keys, or bare paths -- not
/// lifecycle keys. Each is resolved with [`key_for_identifier`], the same step the drag path uses,
/// so an imported row and a dragged row can never disagree about which key a path names. A client
/// that sends keys instead is accepted unchanged.
///
/// `IMPORT_MARKER` in `hub_meta` is the guard: the second call returns `false` and writes nothing,
/// so a stale localStorage copy can never overwrite a server order the owner has changed since.
/// The order and the marker are written in one transaction, so a crash mid-import leaves no
/// marker and the import simply runs again.
pub async fn import_local_order(
    pool: &SqlitePool,
    order: &BTreeMap<String, Vec<String>>,
    now: &str,
) -> Result<bool> {
    if already_imported(pool).await? {
        return Ok(false);
    }
    let mut tx = pool.begin_write().await?;
    for (workspace_id, identifiers) in order {
        for (index, identifier) in identifiers.iter().enumerate() {
            store_order_row(&mut tx, workspace_id, identifier, index as i64, now).await?;
        }
    }
    sqlx::query(
        "INSERT INTO hub_meta(key, value) VALUES(?, ?) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
    )
    .bind(IMPORT_MARKER)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(true)
}

pub fn now() -> String {
    now_rfc3339()
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn row(pool: &SqlitePool, workspace_id: &str, key: &str, position: i64) {
        sqlx::query(
            "INSERT INTO lane_lifecycles(worktree_key, workspace_id, worktree_path, state, position,
                 revision, updated_at, created_at)
             VALUES(?, ?, '', 'active', ?, 1, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
        )
        .bind(key)
        .bind(workspace_id)
        .bind(position)
        .execute(pool)
        .await
        .unwrap();
    }

    #[test]
    fn a_managed_worktree_is_keyed_by_identity_and_anything_else_by_path() {
        assert_eq!(
            worktree_key("ferryx", "/code/ferryx/x", Some("sidebar-polish")),
            "w:ferryx/sidebar-polish"
        );
        // The checkout may move; the key does not.
        assert_eq!(
            worktree_key("ferryx", "/elsewhere/x", Some("sidebar-polish")),
            "w:ferryx/sidebar-polish"
        );
        assert_eq!(
            worktree_key("ferryx", "/code/ferryx/", None),
            "p:ferryx/code/ferryx"
        );
        assert_eq!(
            worktree_key("ferryx", "C:\\code\\ferryx\\", None),
            "p:ferryx/C:/code/ferryx"
        );
        assert_eq!(
            worktree_key("ferryx", "/code/ferryx", Some("  ")),
            "p:ferryx/code/ferryx"
        );
        // One checkout written three ways is ONE row: the separator before the path is supplied by
        // the key itself, so a leading, trailing or doubled one is a duplicate, not a difference.
        let absolute = worktree_key("ferryx", "/code/ferryx", None);
        assert_eq!(worktree_key("ferryx", "code/ferryx", None), absolute);
        assert_eq!(worktree_key("ferryx", "/code//ferryx", None), absolute);
        assert_eq!(worktree_key("ferryx", "/code/ferryx/", None), absolute);
        assert_eq!(absolute, "p:ferryx/code/ferryx");
    }

    #[test]
    fn only_the_two_documented_key_shapes_are_accepted() {
        assert!(valid_key("w:ferryx/sidebar-polish"));
        assert!(valid_key("p:ferryx/code/ferryx"));
        assert!(!valid_key("ferryx"));
        assert!(!valid_key("x:ferryx/a"));
        assert!(!valid_key("p:"));
        // An empty segment names no row: `normalize_path` never emits `//`, so storing one would
        // create a row no read ever asks for.
        assert!(!valid_key("p:ferryx//code/ferryx"));
        assert!(!valid_key("p:ferryx/"));
        assert!(!valid_key("w:ferryx/"));
        // An unknown workspace round-trips through `worktree_key` unchanged, so it stays legal.
        assert!(valid_key("p:/code/ferryx"));
    }

    /// The one place an order identifier becomes a key. Both the drag path and the one-time
    /// import call this, so one row cannot acquire two keys depending on which wrote it.
    #[test]
    fn an_identifier_becomes_the_same_key_however_it_is_written() {
        // A key is already a key.
        assert_eq!(
            key_for_identifier("ferryx", "p:ferryx/code/ferryx").as_deref(),
            Some("p:ferryx/code/ferryx")
        );
        // A sortable id and a bare path (the two shapes localStorage holds) name that same row.
        assert_eq!(
            key_for_identifier("ferryx", "sidebar-worktree:ferryx:ferryx:/code/ferryx").as_deref(),
            Some("p:ferryx/code/ferryx")
        );
        assert_eq!(
            key_for_identifier("ferryx", "/code/ferryx").as_deref(),
            Some("p:ferryx/code/ferryx")
        );
        // The shorter sortable form and a `<workspace>:<path>` member key resolve the same way.
        assert_eq!(
            key_for_identifier("ferryx", "sidebar-worktree:ferryx:/code/ferryx").as_deref(),
            Some("p:ferryx/code/ferryx")
        );
        assert_eq!(
            key_for_identifier("ferryx", "ferryx:/code/ferryx").as_deref(),
            Some("p:ferryx/code/ferryx")
        );
        // A Windows drive path is not a qualifier: the `C:` must survive, or the same checkout
        // keys `p:ferryx/code/ferryx` here and `p:ferryx/C:/code/ferryx` from `worktree_key`.
        assert_eq!(
            key_for_identifier("ferryx", "C:/code/ferryx").as_deref(),
            Some("p:ferryx/C:/code/ferryx")
        );
        assert_eq!(
            key_for_identifier("ferryx", "C:\\code\\ferryx\\").as_deref(),
            Some("p:ferryx/C:/code/ferryx")
        );
        // Nothing to name: dropped, never stored as a key no read could match.
        assert_eq!(key_for_identifier("ferryx", ""), None);
        assert_eq!(
            key_for_identifier("ferryx", "sidebar-worktree:ferryx:ferryx:/"),
            None
        );
    }

    #[test]
    fn an_expired_snooze_reads_as_active_without_a_write() {
        let now = "2026-01-02T00:00:00Z";
        assert_eq!(
            effective_state("snoozed", Some("2026-01-01T23:59:59Z"), now, false),
            "active"
        );
        assert_eq!(
            effective_state("snoozed", Some("2026-01-03T00:00:00Z"), now, false),
            "snoozed"
        );
        assert_eq!(effective_state("snoozed", None, now, false), "active");
    }

    #[test]
    fn a_non_empty_pin_set_reads_as_pinned() {
        assert_eq!(
            effective_state("active", None, "2026-01-02T00:00:00Z", true),
            "pinned"
        );
        assert_eq!(
            effective_state("settled", None, "2026-01-02T00:00:00Z", true),
            "pinned"
        );
        // Archiving a row outranks its pin set: an archived row stays out of the live list.
        assert_eq!(
            effective_state("archived", None, "2026-01-02T00:00:00Z", true),
            "archived"
        );
    }

    #[tokio::test]
    async fn pins_sort_first_settled_after_and_archived_is_not_listed() {
        let pool = crate::storage::memory().await.unwrap();
        let now = "2026-01-02T00:00:00Z";
        row(&pool, "ferryx", "p:ferryx/a", 0).await;
        row(&pool, "ferryx", "p:ferryx/b", 1).await;
        row(&pool, "ferryx", "p:ferryx/c", 2).await;
        apply(
            &pool,
            "p:ferryx/c",
            "ferryx",
            "/a",
            &LifecycleOp::Pin { pinned: true },
            None,
            now,
        )
        .await
        .unwrap();
        apply(
            &pool,
            "p:ferryx/a",
            "ferryx",
            "/b",
            &LifecycleOp::Settle { reason: None },
            None,
            now,
        )
        .await
        .unwrap();
        apply(
            &pool,
            "p:ferryx/b",
            "ferryx",
            "/c",
            &LifecycleOp::Archive,
            None,
            now,
        )
        .await
        .unwrap();
        let model = model(&pool, now).await.unwrap();
        let keys: Vec<&str> = model.sections[0]
            .rows
            .iter()
            .map(|row| row.worktree_key.as_str())
            .collect();
        assert_eq!(keys, ["p:ferryx/c", "p:ferryx/a"]);
        assert_eq!(model.sections[0].rows[0].effective_state, "pinned");
        assert_eq!(model.sections[0].rows[1].effective_state, "settled");
    }

    #[tokio::test]
    async fn tab_pins_sort_before_rows_by_stored_state() {
        let pool = crate::storage::memory().await.unwrap();
        let now = "2026-01-02T00:00:00Z";
        row(&pool, "ferryx", "p:ferryx/snoozed", 0).await;
        row(&pool, "ferryx", "p:ferryx/active", 1).await;
        apply(
            &pool,
            "p:ferryx/snoozed",
            "ferryx",
            "/snoozed",
            &LifecycleOp::Snooze {
                until: Some("2026-01-03T00:00:00Z".into()),
            },
            None,
            now,
        )
        .await
        .unwrap();
        set_pinned_tabs(
            &pool,
            "p:ferryx/active",
            "ferryx",
            "/active",
            &["tab".into()],
            now,
        )
        .await
        .unwrap();
        let model = model(&pool, now).await.unwrap();
        let keys: Vec<&str> = model.sections[0]
            .rows
            .iter()
            .map(|item| item.worktree_key.as_str())
            .collect();
        assert_eq!(keys, ["p:ferryx/active", "p:ferryx/snoozed"]);
        assert_eq!(model.sections[0].rows[0].effective_state, "pinned");
    }

    #[tokio::test]
    async fn default_snooze_is_relative_to_the_supplied_timestamp() {
        let pool = crate::storage::memory().await.unwrap();
        let now = "2020-01-01T00:00:00Z";
        let result = apply(
            &pool,
            "p:ferryx/snoozed",
            "ferryx",
            "/snoozed",
            &LifecycleOp::Snooze { until: None },
            None,
            now,
        )
        .await
        .unwrap();
        let Applied::Written(row) = result else {
            panic!("first write cannot be stale");
        };
        assert_eq!(
            row.snoozed_until.as_deref(),
            Some("2020-01-02T00:00:00+00:00")
        );
    }

    #[tokio::test]
    async fn a_lifecycle_survives_reopening_the_database() {
        let dir =
            std::env::temp_dir().join(format!("ferryx-lane-lifecycle-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("hub.sqlite");
        let now = "2026-01-02T00:00:00Z";
        {
            let pool = crate::storage::connect(&path).await.unwrap();
            apply(
                &pool,
                "w:ferryx/polish",
                "ferryx",
                "/code/ferryx/polish",
                &LifecycleOp::Pin { pinned: true },
                None,
                now,
            )
            .await
            .unwrap();
            crate::storage::close_fully(&pool).await;
        }
        let pool = crate::storage::connect(&path).await.unwrap();
        let row = one(&pool, "w:ferryx/polish", now).await.unwrap().unwrap();
        assert_eq!(row.effective_state, "pinned");
        assert_eq!(row.worktree_path, "/code/ferryx/polish");
        crate::storage::close_fully(&pool).await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_stale_revision_is_refused_and_changes_nothing() {
        let pool = crate::storage::memory().await.unwrap();
        let now = "2026-01-02T00:00:00Z";
        let first = match apply(
            &pool,
            "p:ferryx/a",
            "ferryx",
            "/a",
            &LifecycleOp::Settle { reason: None },
            None,
            now,
        )
        .await
        .unwrap()
        {
            Applied::Written(row) => row,
            Applied::Stale(_) => panic!("the first write cannot be stale"),
        };
        assert_eq!(first.revision, 1);
        let stale = apply(
            &pool,
            "p:ferryx/a",
            "ferryx",
            "/a",
            &LifecycleOp::Archive,
            Some(first.revision - 1),
            now,
        )
        .await
        .unwrap();
        match stale {
            Applied::Stale(row) => assert_eq!(row.state, "settled"),
            Applied::Written(_) => panic!("a stale revision must not write"),
        }
        assert_eq!(
            one(&pool, "p:ferryx/a", now).await.unwrap().unwrap().state,
            "settled"
        );
    }

    #[tokio::test]
    async fn the_import_of_the_local_order_runs_once() {
        let pool = crate::storage::memory().await.unwrap();
        let mut order = BTreeMap::new();
        order.insert(
            "ferryx".to_owned(),
            vec!["p:ferryx/b".to_owned(), "p:ferryx/a".to_owned()],
        );
        assert!(import_local_order(&pool, &order, "2026-01-02T00:00:00Z")
            .await
            .unwrap());
        assert_eq!(
            order_by_workspace(&pool, "2026-01-02T00:00:00Z")
                .await
                .unwrap()["ferryx"],
            ["p:ferryx/b", "p:ferryx/a"]
        );
        // A second import is refused and leaves the order the owner now has alone.
        reorder(
            &pool,
            "ferryx",
            &["p:ferryx/a".into(), "p:ferryx/b".into()],
            "2026-01-02T00:00:00Z",
        )
        .await
        .unwrap();
        assert!(!import_local_order(&pool, &order, "2026-01-03T00:00:00Z")
            .await
            .unwrap());
        assert_eq!(
            order_by_workspace(&pool, "2026-01-03T00:00:00Z")
                .await
                .unwrap()["ferryx"],
            ["p:ferryx/a", "p:ferryx/b"]
        );
    }

    #[tokio::test]
    async fn reorder_lands_positions_the_read_returns() {
        let pool = crate::storage::memory().await.unwrap();
        let now = "2026-01-02T00:00:00Z";
        reorder(
            &pool,
            "ferryx",
            &["p:ferryx/b".into(), "p:ferryx/a".into()],
            now,
        )
        .await
        .unwrap();
        let order = order_by_workspace(&pool, now).await.unwrap();
        assert_eq!(order["ferryx"], ["p:ferryx/b", "p:ferryx/a"]);
    }

    /// Covers the opposite arrival order: an import must reuse a managed row already stored.
    /// Removing the stored-identity lookup leaves both w: and p: rows after the import.
    #[tokio::test]
    async fn importing_a_path_reuses_its_existing_managed_row() {
        let pool = crate::storage::memory().await.expect("memory database");
        let now = "2026-01-02T00:00:00Z";
        set_pinned_tabs(
            &pool,
            "w:ferryx/managed",
            "ferryx",
            "/code/managed",
            &["tab".into()],
            now,
        )
        .await
        .expect("pin tab");
        let order = BTreeMap::from([(
            "ferryx".to_owned(),
            vec!["p:ferryx/code/managed".to_owned()],
        )]);
        import_local_order(&pool, &order, now)
            .await
            .expect("import");
        let shown = model(&pool, now).await.expect("model");
        assert_eq!(shown.sections[0].rows.len(), 1);
        let row = &shown.sections[0].rows[0];
        assert_eq!(row.worktree_key, "w:ferryx/managed");
        assert_eq!(row.worktree_path, "/code/managed");
        assert_eq!(row.pinned_tabs, ["tab"]);
        assert_eq!(row.effective_state, "pinned");
    }

    /// Without path hydration, first-drag plain folders have no activity/PR ownership join.
    #[tokio::test]
    async fn reordered_plain_folders_keep_unix_and_windows_directories() {
        let pool = crate::storage::memory().await.expect("memory database");
        let now = "2026-01-02T00:00:00Z";
        reorder(
            &pool,
            "ferryx",
            &[
                "p:ferryx/code/plain".into(),
                "p:ferryx/C:/code/plain".into(),
            ],
            now,
        )
        .await
        .expect("reorder");
        assert_eq!(
            one(&pool, "p:ferryx/code/plain", now)
                .await
                .expect("read")
                .expect("row")
                .worktree_path,
            "/code/plain"
        );
        assert_eq!(
            one(&pool, "p:ferryx/C:/code/plain", now)
                .await
                .expect("read")
                .expect("row")
                .worktree_path,
            "C:/code/plain"
        );
    }

    /// A drag rewrites the whole section; rows whose position and path are unchanged must keep
    /// their revision (pending undo guards) and updated_at (7-day idle clock).
    #[tokio::test]
    async fn reorder_leaves_unmoved_rows_untouched_and_still_backfills_paths() {
        let pool = crate::storage::memory().await.expect("memory database");
        let (t1, t2, t3) = (
            "2026-01-02T00:00:00Z",
            "2026-01-03T00:00:00Z",
            "2026-01-04T00:00:00Z",
        );
        let (a, b, c) = ("p:ferryx/code/a", "p:ferryx/code/b", "p:ferryx/code/c");
        reorder(&pool, "ferryx", &[a.into(), b.into(), c.into()], t1)
            .await
            .expect("seed");
        reorder(&pool, "ferryx", &[a.into(), c.into(), b.into()], t2)
            .await
            .expect("swap");
        let read = |key: &'static str| {
            let pool = pool.clone();
            async move { one(&pool, key, t3).await.expect("read").expect("row") }
        };
        let (ra, rb, rc) = (read(a).await, read(b).await, read(c).await);
        assert_eq!((ra.revision, ra.position), (1, 0));
        assert_eq!((rb.revision, rb.position), (2, 2));
        assert_eq!((rc.revision, rc.position), (2, 1));
        let updated: String =
            sqlx::query_scalar("SELECT updated_at FROM lane_lifecycles WHERE worktree_key = ?")
                .bind(a)
                .fetch_one(&pool)
                .await
                .expect("updated_at");
        assert_eq!(updated, t1);
        // A row stored without a path keeps its position but must still gain the directory.
        row(&pool, "ferryx", "p:ferryx/code/d", 3).await;
        reorder(
            &pool,
            "ferryx",
            &[a.into(), c.into(), b.into(), "p:ferryx/code/d".into()],
            t3,
        )
        .await
        .expect("backfill");
        let rd = read("p:ferryx/code/d").await;
        assert_eq!(
            (rd.worktree_path.as_str(), rd.revision, rd.position),
            ("/code/d", 2, 3)
        );
        assert_eq!(read(a).await.revision, 1);
    }

    #[tokio::test]
    async fn a_pin_set_is_folded_into_the_row_it_belongs_to() {
        let pool = crate::storage::memory().await.unwrap();
        let now = "2026-01-02T00:00:00Z";
        let key = worktree_key("ferryx", "/code/ferryx/polish", Some("polish"));
        let row = set_pinned_tabs(
            &pool,
            &key,
            "ferryx",
            "/code/ferryx/polish",
            &["tab-1".into()],
            now,
        )
        .await
        .unwrap();
        assert_eq!(row.pinned_tabs, ["tab-1"]);
        assert_eq!(row.effective_state, "pinned");
        // Unpinning the last tab drops the row back to its stored state.
        let row = set_pinned_tabs(&pool, &key, "ferryx", "/code/ferryx/polish", &[], now)
            .await
            .unwrap();
        assert_eq!(row.effective_state, "active");
        assert_eq!(row.revision, 2);
    }

    const NOW: &str = "2026-01-02T00:00:00Z";

    fn listed(key: &str, workspace_id: &str, path: &str, legacy: Option<&str>) -> ListedIdentity {
        ListedIdentity {
            worktree_key: key.to_owned(),
            workspace_id: workspace_id.to_owned(),
            path: path.to_owned(),
            legacy_key: legacy.map(str::to_owned),
        }
    }

    async fn count(pool: &SqlitePool, sql: &str) -> i64 {
        sqlx::query_scalar(sql)
            .fetch_one(pool)
            .await
            .expect("count")
    }

    async fn stored(pool: &SqlitePool, key: &str) -> LaneLifecycle {
        one(pool, key, NOW).await.expect("read").expect("row")
    }

    async fn written(
        pool: &SqlitePool,
        key: &str,
        workspace_id: &str,
        path: &str,
        op: LifecycleOp,
    ) -> LaneLifecycle {
        match apply(pool, key, workspace_id, path, &op, None, NOW)
            .await
            .expect("apply")
        {
            Applied::Written(row) => *row,
            Applied::Stale(_) => panic!("an unguarded write cannot be stale"),
        }
    }

    /// The state columns a legacy fill carries over, so two rows can be compared on them alone.
    fn state_of(row: &LaneLifecycle) -> (String, Vec<String>, [Option<String>; 5]) {
        (
            row.state.clone(),
            row.pinned_tabs.clone(),
            [
                row.pinned_at.clone(),
                row.settled_at.clone(),
                row.settle_reason.clone(),
                row.snoozed_until.clone(),
                row.archived_at.clone(),
            ],
        )
    }

    #[test]
    fn a_machine_qualified_workspace_segment_is_a_valid_key() {
        let managed = machine_worktree_key("mach-pro", "ferryx", "/x", Some("polish"));
        assert_eq!(managed, "w:mach-pro~ferryx/polish");
        let root = machine_worktree_key("mach-pro", "ws-1", "/code/ferryx/", None);
        assert_eq!(root, "p:mach-pro~ws-1/code/ferryx");
        assert!(valid_key(&managed));
        assert!(valid_key(&root));
        // The qualifier lives in the workspace segment only: a path segment is still a path.
        assert_eq!(key_workspace(&root), Some("mach-pro~ws-1"));
        assert_eq!(key_machine(&root), Some("mach-pro"));
        assert_eq!(key_machine("w:ferryx/polish"), None);
        assert!(!valid_key("p:mach-pro~ws-1/"));
    }

    #[test]
    fn a_qualified_identifier_names_its_rows_own_machine() {
        // A sortable id under a group section names the row's own qualified workspace.
        assert_eq!(
            key_for_identifier(
                "mach-air~ferryx",
                "sidebar-worktree:mach-air~ferryx:mach-pro~ferryx:/code/ferryx"
            )
            .as_deref(),
            Some("p:mach-pro~ferryx/code/ferryx")
        );
        // A bare path in a qualified section belongs to that section's machine.
        assert_eq!(
            key_for_identifier("mach-pro~ferryx", "/code/ferryx").as_deref(),
            Some("p:mach-pro~ferryx/code/ferryx")
        );
        // The legacy vocabulary is untouched.
        assert_eq!(
            key_for_identifier("ferryx", "sidebar-worktree:ferryx:ferryx:/code/ferryx").as_deref(),
            Some("p:ferryx/code/ferryx")
        );
    }

    /// A Windows owner's sortable id: the drive's `:/` does not end the qualifier, so the row keeps
    /// its own machine and its `C:` whether the id is 3-part (a group) or 2-part (its own section).
    #[test]
    fn a_drive_path_sortable_id_keeps_its_owning_machine() {
        for id in [
            "sidebar-worktree:mach-air~ferryx:mach-win~ferryx:C:/code/ferryx",
            "sidebar-worktree:mach-air~ferryx:mach-win~ferryx:C:\\code\\ferryx",
            "mach-win~ferryx:C:/code/ferryx",
        ] {
            assert_eq!(
                identifier_readings(id)[0].owner(),
                Some("mach-win~ferryx"),
                "{id}"
            );
            assert_eq!(
                key_for_identifier("mach-air~ferryx", id).as_deref(),
                Some("p:mach-win~ferryx/C:/code/ferryx"),
                "{id}"
            );
        }
        let group_row = "sidebar-worktree:mach-air~ferryx:mach-win~ferryx:C:/code/ferryx";
        assert_eq!(identifier_readings(group_row)[0].path(), "C:/code/ferryx");
        let own_section = "sidebar-worktree:mach-win~ferryx:C:/code/ferryx";
        assert_eq!(identifier_readings(own_section)[0].path(), "C:/code/ferryx");
        assert_eq!(
            key_for_identifier("mach-win~ferryx", own_section).as_deref(),
            Some("p:mach-win~ferryx/C:/code/ferryx")
        );
    }

    /// A 2-part sortable id and a bare path name no owner of their own, even under a qualified
    /// group section, so the drag path looks them up in that section instead of assuming the
    /// group's machine. Minting a key for a path nothing holds still uses the section.
    #[test]
    fn a_two_part_sortable_id_or_bare_path_names_no_owner() {
        for id in [
            "sidebar-worktree:mach-air~ferryx:/code/pro",
            "sidebar-worktree:mach-air~ferryx:C:/code/pro",
            "/code/pro",
            "C:/code/pro",
            // A legacy group id carries its own `:`; its last segment is still not an owner.
            "sidebar-worktree:daemon:abc:daemon:abc:/code/pro",
        ] {
            assert_eq!(identifier_readings(id)[0].owner(), None, "{id}");
        }
        let legacy_group = "sidebar-worktree:daemon:abc:daemon:abc:/code/pro";
        assert_eq!(identifier_readings(legacy_group)[0].path(), "/code/pro");
        // A one-letter group is a group, not a drive.
        let letter_group = "sidebar-worktree:a:/code/pro";
        assert_eq!(identifier_readings(letter_group)[0].path(), "/code/pro");
        assert_eq!(
            key_for_identifier(
                "mach-air~ferryx",
                "sidebar-worktree:mach-air~ferryx:/code/pro"
            )
            .as_deref(),
            Some("p:mach-air~ferryx/code/pro")
        );
    }

    /// D-3a-1: a repo folder named with one letter derives workspace `x`, and its 3-part sortable
    /// id names the POSIX path `/Users/me/x` of row workspace `x`, not the drive path `x:/...`.
    #[test]
    fn a_one_letter_workspace_id_is_not_read_as_a_drive() {
        let own_letter = "sidebar-worktree:x:x:/Users/me/x";
        assert_eq!(identifier_readings(own_letter)[0].path(), "/Users/me/x");
        assert_eq!(
            key_for_identifier("x", "sidebar-worktree:x:x:/Users/me/x").as_deref(),
            Some("p:x/Users/me/x")
        );
        // The drive reading is still offered, second, for a caller that can read the store.
        let paths: Vec<&str> = identifier_readings("sidebar-worktree:x:x:/Users/me/x")
            .into_iter()
            .map(IdentifierReading::path)
            .collect();
        assert_eq!(paths, ["/Users/me/x", "x:/Users/me/x"]);
        // A backslash after the letter is a drive: no POSIX path starts with `\`.
        let backslash = "sidebar-worktree:g:g:C:\\code\\x";
        assert_eq!(identifier_readings(backslash)[0].path(), "C:\\code\\x");
    }

    /// The import takes the reading that names a stored row: a one-letter workspace's POSIX path
    /// lands on its managed row, and a legacy Windows id lands on the row at its drive path, with
    /// no ghost row beside either.
    #[tokio::test]
    async fn an_ambiguous_drive_letter_imports_onto_the_row_it_names() {
        let pool = crate::storage::memory().await.expect("memory database");
        written(&pool, "w:x/main", "x", "/Users/me/x", LifecycleOp::Activate).await;
        written(
            &pool,
            "w:ferryx/win",
            "ferryx",
            "C:/code/ferryx",
            LifecycleOp::Activate,
        )
        .await;
        // A Mac row at the drive-stripped path in the same section must not take the Windows id.
        written(
            &pool,
            "w:ferryx/mac",
            "ferryx",
            "/code/ferryx",
            LifecycleOp::Activate,
        )
        .await;
        let order = BTreeMap::from([
            (
                "x".to_owned(),
                vec!["sidebar-worktree:x:x:/Users/me/x".to_owned()],
            ),
            (
                "ferryx".to_owned(),
                vec![
                    "/code/ferryx".to_owned(),
                    "sidebar-worktree:ferryx:ferryx:C:/code/ferryx".to_owned(),
                ],
            ),
        ]);
        assert!(import_local_order(&pool, &order, NOW)
            .await
            .expect("import"));
        assert_eq!(
            count(&pool, "SELECT COUNT(*) FROM lane_lifecycles").await,
            3,
            "no ghost row"
        );
        assert_eq!(stored(&pool, "w:x/main").await.worktree_path, "/Users/me/x");
        assert_eq!(
            stored(&pool, "w:ferryx/win").await.worktree_path,
            "C:/code/ferryx"
        );
        assert_eq!(stored(&pool, "w:ferryx/mac").await.position, 0);
        assert_eq!(stored(&pool, "w:ferryx/win").await.position, 1);
    }

    /// D-3a-4 repro (3): the row workspace `ssh:abc` holds a `:`, so the drive reading's
    /// qualifier is `ferryx:ssh:abc`; it still belongs to section `ferryx`, and the POSIX reading
    /// (group `ferryx:ssh:abc`) does not.
    #[test]
    fn a_colon_row_workspace_keeps_only_its_drive_reading() {
        let paths: Vec<&str> = section_readings(
            "ferryx",
            "sidebar-worktree:ferryx:ssh:abc:C:/Users/me/code/ferryx",
        )
        .iter()
        .map(|reading| reading.path())
        .collect();
        assert_eq!(paths, ["C:/Users/me/code/ferryx"]);
    }

    /// D-3a-4 repro (4): an `ssh:` row's Windows id and the Mac id of the same path import onto
    /// their own rows, in the sent order.
    #[tokio::test]
    async fn a_colon_row_workspace_windows_id_imports_onto_its_own_row() {
        let pool = crate::storage::memory().await.expect("memory database");
        let win = "p:ferryx/C:/Users/me/code/ferryx";
        written(
            &pool,
            "w:ferryx/mac",
            "ferryx",
            "/Users/me/code/ferryx",
            LifecycleOp::Activate,
        )
        .await;
        written(
            &pool,
            win,
            "ferryx",
            "C:/Users/me/code/ferryx",
            LifecycleOp::Activate,
        )
        .await;
        let order = BTreeMap::from([(
            "ferryx".to_owned(),
            vec![
                "sidebar-worktree:ferryx:ssh:abc:C:/Users/me/code/ferryx".to_owned(),
                "sidebar-worktree:ferryx:ferryx:/Users/me/code/ferryx".to_owned(),
            ],
        )]);
        assert!(import_local_order(&pool, &order, NOW)
            .await
            .expect("import"));
        assert_eq!(stored(&pool, win).await.position, 0);
        assert_eq!(stored(&pool, "w:ferryx/mac").await.position, 1);
        assert_eq!(
            count(&pool, "SELECT COUNT(*) FROM lane_lifecycles").await,
            2
        );
    }

    /// Every sortable-id shape the UI and legacy `localStorage` produce, each imported into a
    /// section that holds both a Mac row and a Windows row at the same folder: the id must land
    /// on the row it names and nowhere else, and no third row may appear.
    #[tokio::test]
    async fn every_sortable_id_shape_lands_on_the_row_it_names() {
        const MAC: bool = true;
        const WIN: bool = false;
        let ferryx = (
            "ferryx",
            ("w:ferryx/mac", "/Users/me/code/ferryx"),
            (
                "p:ferryx/C:/Users/me/code/ferryx",
                "C:/Users/me/code/ferryx",
            ),
        );
        let qualified = (
            "mach-air~ferryx",
            (
                "p:mach-air~ferryx/Users/me/code/ferryx",
                "/Users/me/code/ferryx",
            ),
            (
                "p:mach-win~ferryx/C:/Users/me/code/ferryx",
                "C:/Users/me/code/ferryx",
            ),
        );
        let letter = (
            "x",
            ("w:x/mac", "/Users/me/x"),
            ("p:x/C:/Users/me/x", "C:/Users/me/x"),
        );
        let colon_group = (
            "daemon:abc",
            ("w:daemon:abc/mac", "/Users/me/code/ferryx"),
            (
                "p:daemon:abc/C:/Users/me/code/ferryx",
                "C:/Users/me/code/ferryx",
            ),
        );
        let cases = [
            // Plain workspace, 3-part and 2-part.
            (
                ferryx,
                "sidebar-worktree:ferryx:ferryx:/Users/me/code/ferryx",
                MAC,
            ),
            (
                ferryx,
                "sidebar-worktree:ferryx:ferryx:C:/Users/me/code/ferryx",
                WIN,
            ),
            (
                ferryx,
                "sidebar-worktree:ferryx:ferryx:C:\\Users\\me\\code\\ferryx",
                WIN,
            ),
            (ferryx, "sidebar-worktree:ferryx:/Users/me/code/ferryx", MAC),
            (
                ferryx,
                "sidebar-worktree:ferryx:C:/Users/me/code/ferryx",
                WIN,
            ),
            // `ssh:` and `daemon:` row workspaces hold a `:`.
            (
                ferryx,
                "sidebar-worktree:ferryx:ssh:abc:/Users/me/code/ferryx",
                MAC,
            ),
            (
                ferryx,
                "sidebar-worktree:ferryx:ssh:abc:C:/Users/me/code/ferryx",
                WIN,
            ),
            (
                ferryx,
                "sidebar-worktree:ferryx:daemon:abc:/Users/me/code/ferryx",
                MAC,
            ),
            (
                ferryx,
                "sidebar-worktree:ferryx:daemon:abc:C:/Users/me/code/ferryx",
                WIN,
            ),
            (
                ferryx,
                "sidebar-worktree:ferryx:daemon:abc:C:\\Users\\me\\code\\ferryx",
                WIN,
            ),
            // Machine-qualified (format 2) group and rows.
            (
                qualified,
                "sidebar-worktree:mach-air~ferryx:mach-air~ferryx:/Users/me/code/ferryx",
                MAC,
            ),
            (
                qualified,
                "sidebar-worktree:mach-air~ferryx:mach-win~ferryx:C:/Users/me/code/ferryx",
                WIN,
            ),
            (
                qualified,
                "sidebar-worktree:mach-air~ferryx:mach-win~ferryx:C:\\Users\\me\\code\\ferryx",
                WIN,
            ),
            // A one-letter workspace (repo folder `x`).
            (letter, "sidebar-worktree:x:x:/Users/me/x", MAC),
            (letter, "sidebar-worktree:x:x:C:/Users/me/x", WIN),
            (letter, "sidebar-worktree:x:/Users/me/x", MAC),
            // A group id that itself holds a `:`.
            (
                colon_group,
                "sidebar-worktree:daemon:abc:daemon:abc:/Users/me/code/ferryx",
                MAC,
            ),
            (
                colon_group,
                "sidebar-worktree:daemon:abc:daemon:abc:C:/Users/me/code/ferryx",
                WIN,
            ),
        ];
        for ((section, mac, win), id, expect_mac) in cases {
            let pool = crate::storage::memory().await.expect("memory database");
            for ((key, path), position) in [(mac, 7_i64), (win, 8)] {
                sqlx::query(
                    "INSERT INTO lane_lifecycles(worktree_key, workspace_id, worktree_path, state,
                         position, revision, updated_at, created_at)
                     VALUES(?, ?, ?, 'active', ?, 1, ?, ?)",
                )
                .bind(key)
                .bind(section)
                .bind(path)
                .bind(position)
                .bind(NOW)
                .bind(NOW)
                .execute(&pool)
                .await
                .expect("seed row");
            }
            let order = BTreeMap::from([(section.to_owned(), vec![id.to_owned()])]);
            assert!(import_local_order(&pool, &order, NOW)
                .await
                .expect("import"));
            let (named, other, other_position) = if expect_mac {
                (mac.0, win.0, 8)
            } else {
                (win.0, mac.0, 7)
            };
            assert_eq!(stored(&pool, named).await.position, 0, "{id} -> {named}");
            assert_eq!(
                stored(&pool, other).await.position,
                other_position,
                "{id} must not touch {other}"
            );
            assert_eq!(
                count(&pool, "SELECT COUNT(*) FROM lane_lifecycles").await,
                2,
                "{id} minted a row"
            );
        }
    }

    /// A legacy row in the default state changes nothing on a default canonical row, so the
    /// revision a client read before the listing still guards its next write.
    #[tokio::test]
    async fn a_default_legacy_row_fills_without_bumping_the_revision() {
        let pool = crate::storage::memory().await.expect("memory database");
        let section = "mach-pro~ferryx";
        let canonical = "w:mach-pro~ferryx/plain";
        reorder(&pool, section, &[canonical.into()], NOW)
            .await
            .expect("reorder");
        let before = stored(&pool, canonical).await;
        written(
            &pool,
            "w:ferryx/plain",
            "ferryx",
            "/plain",
            LifecycleOp::Activate,
        )
        .await;
        let listing = [listed(canonical, section, "/plain", Some("w:ferryx/plain"))];
        reconcile_identities(&pool, &listing)
            .await
            .expect("reconcile");
        let after = stored(&pool, canonical).await;
        assert_eq!(
            after.revision, before.revision,
            "a no-op fill bumps nothing"
        );
        assert_eq!(state_of(&after), state_of(&before));
        let marker = format!("{LEGACY_FILL_MARKER}{canonical}");
        let marked: Option<String> = sqlx::query_scalar("SELECT value FROM hub_meta WHERE key = ?")
            .bind(&marker)
            .fetch_optional(&pool)
            .await
            .expect("marker read");
        assert_eq!(
            marked.as_deref(),
            Some("w:ferryx/plain"),
            "still filled once"
        );
        let guarded = apply(
            &pool,
            canonical,
            section,
            "/plain",
            &LifecycleOp::Pin { pinned: true },
            Some(before.revision),
            NOW,
        )
        .await
        .expect("apply");
        assert!(
            matches!(guarded, Applied::Written(_)),
            "the pre-listing revision still guards the write"
        );
    }

    /// The core of the migration: both key shapes converge, the copy carries the whole state,
    /// and the legacy row an older desktop still reads is left byte-identical.
    #[tokio::test]
    async fn a_legacy_w_and_p_row_each_get_one_canonical_copy_and_stay_readable() {
        let pool = crate::storage::memory().await.expect("memory database");
        let legacy_w = "w:ferryx/polish";
        let legacy_p = "p:daemon:abc/code/ferryx";
        written(
            &pool,
            legacy_w,
            "ferryx",
            "/code/ferryx/polish",
            LifecycleOp::Pin { pinned: true },
        )
        .await;
        set_pinned_tabs(
            &pool,
            legacy_w,
            "ferryx",
            "/code/ferryx/polish",
            &["tab-1".into()],
            NOW,
        )
        .await
        .expect("pin tab");
        written(
            &pool,
            legacy_p,
            "daemon:abc",
            "/code/ferryx",
            LifecycleOp::Snooze {
                until: Some("2026-02-01T00:00:00Z".into()),
            },
        )
        .await;
        let before_w = stored(&pool, legacy_w).await;
        let before_p = stored(&pool, legacy_p).await;
        let canonical_w =
            machine_worktree_key("mach-pro", "ferryx", "/code/ferryx/polish", Some("polish"));
        let canonical_p = machine_worktree_key("mach-pro", "ws-1", "/code/ferryx", None);
        let listing = [
            listed(
                &canonical_w,
                "mach-pro~ferryx",
                "/code/ferryx/polish",
                Some(legacy_w),
            ),
            listed(
                &canonical_p,
                "mach-pro~ws-1",
                "/code/ferryx",
                Some(legacy_p),
            ),
        ];
        reconcile_identities(&pool, &listing)
            .await
            .expect("reconcile");
        reconcile_identities(&pool, &listing)
            .await
            .expect("reconcile again");

        assert_eq!(
            count(&pool, "SELECT COUNT(*) FROM lane_lifecycles").await,
            4,
            "one copy each"
        );
        for (canonical, section, legacy) in [
            (&canonical_w, "mach-pro~ferryx", &before_w),
            (&canonical_p, "mach-pro~ws-1", &before_p),
        ] {
            let copy = stored(&pool, canonical).await;
            assert_eq!(state_of(&copy), state_of(legacy), "{canonical}");
            assert_eq!(copy.effective_state, legacy.effective_state);
            assert_eq!(copy.workspace_id, section);
            assert_eq!(copy.position, legacy.position);
            assert_eq!(copy.revision, 0, "the first client write's guard");
        }
        assert_eq!(
            stored(&pool, legacy_w).await,
            before_w,
            "the legacy row is unchanged"
        );
        assert_eq!(
            stored(&pool, legacy_p).await,
            before_p,
            "the legacy row is unchanged"
        );
        assert_eq!(
            count(
                &pool,
                "SELECT COUNT(*) FROM hub_meta WHERE key LIKE 'lane_lifecycles.legacy_filled:%'"
            )
            .await,
            2
        );

        // An older desktop still writes its legacy key after the copy, guarded as before, and the
        // two rows stay independent from then on.
        let pinned = apply(
            &pool,
            legacy_p,
            "daemon:abc",
            "/code/ferryx",
            &LifecycleOp::Pin { pinned: true },
            Some(before_p.revision),
            NOW,
        )
        .await
        .expect("legacy pin");
        let Applied::Written(pinned) = pinned else {
            panic!("the legacy guard still matches its own row");
        };
        assert_eq!(pinned.effective_state, "pinned");
        assert_eq!(stored(&pool, &canonical_p).await.state, "snoozed");
    }

    /// A reorder on an upgraded desktop can create the canonical row before any listing, in the
    /// default state; the legacy pin and archive must still reach it, at the reorder's position.
    #[tokio::test]
    async fn a_canonical_row_made_by_a_reorder_still_receives_the_legacy_state() {
        let pool = crate::storage::memory().await.expect("memory database");
        let section = "mach-pro~ferryx";
        let (polish, old) = ("w:mach-pro~ferryx/polish", "w:mach-pro~ferryx/old");
        reorder(&pool, section, &[old.into(), polish.into()], NOW)
            .await
            .expect("reorder");
        let mine = "w:mach-pro~ferryx/mine";
        written(
            &pool,
            mine,
            section,
            "/code/mine",
            LifecycleOp::Snooze {
                until: Some("2026-03-01T00:00:00Z".into()),
            },
        )
        .await;
        let legacy_polish = written(
            &pool,
            "w:ferryx/polish",
            "ferryx",
            "/p",
            LifecycleOp::Pin { pinned: true },
        )
        .await;
        let legacy_old = written(&pool, "w:ferryx/old", "ferryx", "/o", LifecycleOp::Archive).await;
        written(
            &pool,
            "w:ferryx/mine",
            "ferryx",
            "/m",
            LifecycleOp::Pin { pinned: true },
        )
        .await;
        reconcile_identities(
            &pool,
            &[
                listed(polish, section, "/p", Some("w:ferryx/polish")),
                listed(old, section, "/o", Some("w:ferryx/old")),
                listed(mine, section, "/m", Some("w:ferryx/mine")),
            ],
        )
        .await
        .expect("reconcile");
        let polish_row = stored(&pool, polish).await;
        assert_eq!(state_of(&polish_row), state_of(&legacy_polish));
        assert_eq!(polish_row.effective_state, "pinned");
        assert_eq!(polish_row.position, 1, "the reorder's position stands");
        let old_row = stored(&pool, old).await;
        assert_eq!(state_of(&old_row), state_of(&legacy_old));
        assert_eq!(old_row.effective_state, "archived");
        assert_eq!(old_row.position, 0);
        assert_eq!(
            stored(&pool, mine).await.state,
            "snoozed",
            "a canonical row with its own state keeps it"
        );
    }

    /// The once-only marker: without it the next listing would pin the row again.
    #[tokio::test]
    async fn an_unpin_on_the_canonical_row_survives_the_next_reconcile() {
        let pool = crate::storage::memory().await.expect("memory database");
        written(
            &pool,
            "w:ferryx/polish",
            "ferryx",
            "/p",
            LifecycleOp::Pin { pinned: true },
        )
        .await;
        let canonical = "w:mach-pro~ferryx/polish";
        let listing = [listed(
            canonical,
            "mach-pro~ferryx",
            "/p",
            Some("w:ferryx/polish"),
        )];
        reconcile_identities(&pool, &listing).await.expect("fill");
        assert_eq!(stored(&pool, canonical).await.effective_state, "pinned");
        let unpinned = written(
            &pool,
            canonical,
            "mach-pro~ferryx",
            "/p",
            LifecycleOp::Pin { pinned: false },
        )
        .await;
        assert_eq!(unpinned.effective_state, "active");
        reconcile_identities(&pool, &listing)
            .await
            .expect("reconcile again");
        let after = stored(&pool, canonical).await;
        assert_eq!(after.effective_state, "active");
        assert_eq!(
            after.revision, unpinned.revision,
            "the reconcile wrote nothing"
        );
    }

    /// Malformed input: a legacy key nothing holds creates no row and no marker, so the fill
    /// still happens once that legacy row does exist.
    #[tokio::test]
    async fn an_unknown_legacy_key_creates_nothing() {
        let pool = crate::storage::memory().await.expect("memory database");
        let canonical = "w:mach-pro~ferryx/ghost";
        let listing = [listed(
            canonical,
            "mach-pro~ferryx",
            "/g",
            Some("w:ferryx/ghost"),
        )];
        reconcile_identities(&pool, &listing)
            .await
            .expect("reconcile");
        assert_eq!(
            count(&pool, "SELECT COUNT(*) FROM lane_lifecycles").await,
            0
        );
        assert_eq!(
            count(
                &pool,
                "SELECT COUNT(*) FROM hub_meta WHERE key LIKE 'lane_lifecycles.legacy_filled:%'"
            )
            .await,
            0
        );
        written(
            &pool,
            "w:ferryx/ghost",
            "ferryx",
            "/g",
            LifecycleOp::Archive,
        )
        .await;
        reconcile_identities(&pool, &listing)
            .await
            .expect("reconcile later");
        assert_eq!(stored(&pool, canonical).await.state, "archived");
    }

    /// The fill commits with the listing or not at all: a bad key later in the same batch rolls
    /// back the copy and its marker, so a retried listing fills cleanly.
    #[tokio::test]
    async fn a_failed_listing_leaves_no_partial_copy_or_marker() {
        let pool = crate::storage::memory().await.expect("memory database");
        written(
            &pool,
            "w:ferryx/polish",
            "ferryx",
            "/p",
            LifecycleOp::Pin { pinned: true },
        )
        .await;
        let good = listed(
            "w:mach-pro~ferryx/polish",
            "mach-pro~ferryx",
            "/p",
            Some("w:ferryx/polish"),
        );
        let bad = listed(
            "w:mach-pro~ferryx/other",
            "mach-pro~ferryx",
            "/o",
            Some("not-a-key"),
        );
        assert!(reconcile_identities(&pool, &[good, bad]).await.is_err());
        assert_eq!(
            count(&pool, "SELECT COUNT(*) FROM lane_lifecycles").await,
            1
        );
        assert_eq!(
            count(
                &pool,
                "SELECT COUNT(*) FROM hub_meta WHERE key LIKE 'lane_lifecycles.legacy_filled:%'"
            )
            .await,
            0
        );
        let good = listed(
            "w:mach-pro~ferryx/polish",
            "mach-pro~ferryx",
            "/p",
            Some("w:ferryx/polish"),
        );
        reconcile_identities(&pool, &[good]).await.expect("retry");
        assert_eq!(
            stored(&pool, "w:mach-pro~ferryx/polish")
                .await
                .effective_state,
            "pinned"
        );
    }

    /// Two viewers' listings can name one legacy row (the same viewer-relative key on one hub);
    /// each canonical key gets its own copy and neither steals the other's.
    #[tokio::test]
    async fn two_listings_of_one_legacy_row_each_get_their_own_copy() {
        let pool = crate::storage::memory().await.expect("memory database");
        written(
            &pool,
            "w:ferryx/polish",
            "ferryx",
            "/p",
            LifecycleOp::Pin { pinned: true },
        )
        .await;
        reconcile_identities(
            &pool,
            &[listed(
                "w:mach-air~ferryx/polish",
                "mach-air~ferryx",
                "/p",
                Some("w:ferryx/polish"),
            )],
        )
        .await
        .expect("air");
        reconcile_identities(
            &pool,
            &[listed(
                "w:mach-pro~ferryx/polish",
                "mach-pro~ferryx",
                "/p",
                Some("w:ferryx/polish"),
            )],
        )
        .await
        .expect("pro");
        assert_eq!(
            count(&pool, "SELECT COUNT(*) FROM lane_lifecycles").await,
            3
        );
        for key in ["w:mach-air~ferryx/polish", "w:mach-pro~ferryx/polish"] {
            assert_eq!(stored(&pool, key).await.effective_state, "pinned", "{key}");
        }
    }

    /// GAP-4: the same folder name and slug on two machines were one key before format 2.
    #[tokio::test]
    async fn two_machines_with_the_same_slug_and_folder_keep_two_rows_and_two_sections() {
        let pool = crate::storage::memory().await.expect("memory database");
        for machine in ["mach-air", "mach-pro"] {
            let section = format!("{machine}~ferryx");
            let managed =
                machine_worktree_key(machine, "ferryx", "/code/ferryx/polish", Some("polish"));
            let root = machine_worktree_key(machine, "ferryx", "/code/ferryx", None);
            written(
                &pool,
                &managed,
                &section,
                "/code/ferryx/polish",
                LifecycleOp::Activate,
            )
            .await;
            written(
                &pool,
                &root,
                &section,
                "/code/ferryx",
                LifecycleOp::Activate,
            )
            .await;
        }
        written(
            &pool,
            "w:mach-air~ferryx/polish",
            "mach-air~ferryx",
            "/code/ferryx/polish",
            LifecycleOp::Pin { pinned: true },
        )
        .await;
        let shown = model(&pool, NOW).await.expect("model");
        let sections: Vec<(&str, Vec<(&str, &str)>)> = shown
            .sections
            .iter()
            .map(|section| {
                (
                    section.workspace_id.as_str(),
                    section
                        .rows
                        .iter()
                        .map(|row| (row.worktree_key.as_str(), row.effective_state.as_str()))
                        .collect(),
                )
            })
            .collect();
        assert_eq!(
            sections,
            [
                (
                    "mach-air~ferryx",
                    vec![
                        ("w:mach-air~ferryx/polish", "pinned"),
                        ("p:mach-air~ferryx/code/ferryx", "active")
                    ]
                ),
                (
                    "mach-pro~ferryx",
                    vec![
                        ("w:mach-pro~ferryx/polish", "active"),
                        ("p:mach-pro~ferryx/code/ferryx", "active")
                    ]
                ),
            ]
        );
    }

    #[tokio::test]
    async fn a_reorder_in_a_qualified_section_orders_only_that_section() {
        let pool = crate::storage::memory().await.expect("memory database");
        let air = ["p:mach-air~ferryx/code/a", "p:mach-air~ferryx/code/b"];
        let pro = ["p:mach-pro~ferryx/code/a", "p:mach-pro~ferryx/code/b"];
        reorder(&pool, "mach-air~ferryx", &air.map(String::from), NOW)
            .await
            .expect("air");
        reorder(&pool, "mach-pro~ferryx", &pro.map(String::from), NOW)
            .await
            .expect("pro");
        let pro_before = (stored(&pool, pro[0]).await, stored(&pool, pro[1]).await);
        reorder(
            &pool,
            "mach-air~ferryx",
            &[air[1].into(), air[0].into()],
            "2026-01-03T00:00:00Z",
        )
        .await
        .expect("swap air");
        let order = order_by_workspace(&pool, NOW).await.expect("order");
        assert_eq!(order["mach-air~ferryx"], [air[1], air[0]]);
        assert_eq!(order["mach-pro~ferryx"], pro);
        assert_eq!(
            (stored(&pool, pro[0]).await, stored(&pool, pro[1]).await),
            pro_before
        );
    }

    /// A sidebar group holding Air/ferryx and Pro/ferryx orders both machines' rows under one
    /// group section id. The Pro row's index is unchanged (1 in its own section, 1 in the group),
    /// so only the section column moves it: without that the read would leave it behind.
    #[tokio::test]
    async fn a_group_reorder_moves_two_machines_rows_into_one_section_in_the_sent_order() {
        let pool = crate::storage::memory().await.expect("memory database");
        let (air, pro, pro_first) = (
            "w:mach-air~ferryx/a",
            "w:mach-pro~ferryx/b",
            "w:mach-pro~ferryx/first",
        );
        reorder(&pool, "mach-air~ferryx", &[air.into()], NOW)
            .await
            .expect("air");
        reorder(
            &pool,
            "mach-pro~ferryx",
            &[pro_first.into(), pro.into()],
            NOW,
        )
        .await
        .expect("pro");
        let before = stored(&pool, pro).await;
        assert_eq!(
            (before.workspace_id.as_str(), before.position),
            ("mach-pro~ferryx", 1)
        );
        let group = "mach-air~ferryx";
        reorder(
            &pool,
            group,
            &[air.into(), pro.into()],
            "2026-01-03T00:00:00Z",
        )
        .await
        .expect("group reorder");
        let order = order_by_workspace(&pool, NOW).await.expect("order");
        assert_eq!(order[group], [air, pro]);
        assert_eq!(
            order["mach-pro~ferryx"],
            [pro_first],
            "only the named row moved"
        );
        let moved = stored(&pool, pro).await;
        assert_eq!((moved.workspace_id.as_str(), moved.position), (group, 1));
        assert_eq!(moved.revision, before.revision + 1);
        assert_eq!(
            count(&pool, "SELECT COUNT(*) FROM lane_lifecycles").await,
            3,
            "no row was created"
        );
    }

    #[test]
    fn valid_key_accepts_deep_paths_up_to_max_rest_bytes_and_ssh_managed_keys() {
        let max_path = "a".repeat(MAX_KEY_REST_BYTES - "ferryx/".len());
        assert!(valid_key(&format!("p:ferryx/{max_path}")));
        let too_long = "a".repeat(MAX_KEY_REST_BYTES - "ferryx/".len() + 1);
        assert!(!valid_key(&format!("p:ferryx/{too_long}")));
        assert!(valid_key("w:ssh:box:ferryx/feat-1"));
        assert!(valid_key("p:ssh:box:ferryx/home/dev/ferryx"));
    }

    #[tokio::test]
    async fn reorder_deduplicates_canonical_keys_and_push_waves_unmentioned_live_rows_without_touching_metadata_or_archived(
    ) {
        let pool = crate::storage::memory().await.expect("memory database");
        let old_ts = "2026-01-01T00:00:00Z";
        let new_ts = "2026-01-05T00:00:00Z";

        // Seed rows: offline at pos 0, a at pos 1, b at pos 2, far at pos 10, archived at pos 0.
        reorder(
            &pool,
            "ferryx",
            &[
                "w:ferryx/offline".into(),
                "w:ferryx/a".into(),
                "w:ferryx/b".into(),
            ],
            old_ts,
        )
        .await
        .expect("seed");
        sqlx::query(
            "INSERT INTO lane_lifecycles(worktree_key, workspace_id, worktree_path, state,
                pinned_tabs, position, revision, updated_at, created_at)
             VALUES('w:ferryx/far', 'ferryx', '/code/far', 'active', '[]', 10, 4, ?1, ?1),
                   ('w:ferryx/arch', 'ferryx', '/code/arch', 'archived', '[]', 0, 7, ?1, ?1)",
        )
        .bind(old_ts)
        .execute(&pool)
        .await
        .expect("seed extra");

        let offline_before = stored(&pool, "w:ferryx/offline").await;
        let far_before = stored(&pool, "w:ferryx/far").await;
        let arch_before = stored(&pool, "w:ferryx/arch").await;

        // Reorder mentions b, a, and duplicate b -> b must stay at 0, a at 1.
        reorder(
            &pool,
            "ferryx",
            &[
                "w:ferryx/b".into(),
                "w:ferryx/a".into(),
                "w:ferryx/b".into(),
            ],
            new_ts,
        )
        .await
        .expect("reorder");

        assert_eq!(stored(&pool, "w:ferryx/b").await.position, 0);
        assert_eq!(stored(&pool, "w:ferryx/a").await.position, 1);

        let offline_after = stored(&pool, "w:ferryx/offline").await;
        assert_eq!(
            offline_after.position, 2,
            "colliding unmentioned row pushed to >= n"
        );
        assert_eq!(
            offline_after.revision, offline_before.revision,
            "revision unchanged for 5s undo guard"
        );
        assert_eq!(
            offline_after.updated_at, offline_before.updated_at,
            "updated_at unchanged for 7-day auto-settle"
        );

        let far_after = stored(&pool, "w:ferryx/far").await;
        assert_eq!(
            far_after.position, far_before.position,
            "non-colliding row untouched"
        );

        let arch_after = stored(&pool, "w:ferryx/arch").await;
        assert_eq!(arch_after.state, "archived");
        assert_eq!(arch_after.position, arch_before.position);
        assert_eq!(arch_after.revision, arch_before.revision);
    }

    #[tokio::test]
    async fn ssh_managed_worktree_keys_stay_isolated_from_local_and_paired_rows() {
        let pool = crate::storage::memory().await.expect("memory database");
        written(
            &pool,
            "w:ferryx/feat",
            "ferryx",
            "/local/ferryx/.ferryx-worktrees/ferryx/feat",
            LifecycleOp::Pin { pinned: true },
        )
        .await;
        written(
            &pool,
            "p:mach-air~ferryx/code/ferryx",
            "mach-air~ferryx",
            "/code/ferryx",
            LifecycleOp::Activate,
        )
        .await;
        written(
            &pool,
            "w:ssh:box:ferryx/feat",
            "ssh:box:ferryx",
            "/code/ferryx",
            LifecycleOp::Activate,
        )
        .await;

        // Reconciling the SSH managed row at the same path `/code/ferryx` must NOT delete or
        // rename `p:mach-air~ferryx/code/ferryx` or touch local `w:ferryx/feat`.
        reconcile_identities(
            &pool,
            &[ListedIdentity {
                worktree_key: "w:ssh:box:ferryx/feat".into(),
                workspace_id: "ssh:box:ferryx".into(),
                path: "/code/ferryx".into(),
                legacy_key: None,
            }],
        )
        .await
        .expect("reconcile");

        assert_eq!(stored(&pool, "w:ferryx/feat").await.state, "pinned");
        assert_eq!(
            stored(&pool, "p:mach-air~ferryx/code/ferryx")
                .await
                .workspace_id,
            "mach-air~ferryx"
        );

        // Reordering both into the group section keeps all 3 rows distinct.
        reorder(
            &pool,
            "mach-air~ferryx",
            &[
                "w:ssh:box:ferryx/feat".into(),
                "p:mach-air~ferryx/code/ferryx".into(),
            ],
            "2026-01-03T00:00:00Z",
        )
        .await
        .expect("group reorder");

        let order = order_by_workspace(&pool, NOW).await.expect("order");
        assert_eq!(
            order["mach-air~ferryx"],
            ["w:ssh:box:ferryx/feat", "p:mach-air~ferryx/code/ferryx"]
        );
        assert_eq!(order["ferryx"], ["w:ferryx/feat"]);
        assert_eq!(
            count(&pool, "SELECT COUNT(*) FROM lane_lifecycles").await,
            3
        );
    }

    #[tokio::test]
    async fn windows_drive_paths_match_case_insensitively_across_reorder_and_reconcile() {
        let pool = crate::storage::memory().await.expect("memory database");
        written(
            &pool,
            "p:mach-win~ferryx/C:/Users/Dev/Repo",
            "mach-win~ferryx",
            "C:\\Users\\Dev\\Repo",
            LifecycleOp::Activate,
        )
        .await;
        written(
            &pool,
            "w:mach-win~ferryx/feat",
            "mach-win~ferryx",
            "C:\\Users\\Dev\\Repo\\.ferryx-worktrees\\ferryx\\feat",
            LifecycleOp::Activate,
        )
        .await;

        // Reorder using lowercase Windows drive & path segments: both must resolve to the existing
        // rows rather than creating duplicate rows.
        reorder(
            &pool,
            "mach-win~ferryx",
            &[
                "p:mach-win~ferryx/c:/users/dev/repo/.ferryx-worktrees/ferryx/feat".into(),
                "p:mach-win~ferryx/c:/users/dev/repo".into(),
            ],
            "2026-01-03T00:00:00Z",
        )
        .await
        .expect("win ci reorder");

        assert_eq!(
            count(&pool, "SELECT COUNT(*) FROM lane_lifecycles").await,
            2
        );
        let order = order_by_workspace(&pool, NOW).await.expect("order");
        assert_eq!(
            order["mach-win~ferryx"],
            [
                "w:mach-win~ferryx/feat",
                "p:mach-win~ferryx/C:/Users/Dev/Repo"
            ]
        );

        // Windows CI convergence via `reconcile_identities`: a lowercase provisional row
        // `p:mach-win~ferryx/c:/users/dev/other` converges cleanly onto `w:mach-win~ferryx/other`.
        written(
            &pool,
            "p:mach-win~ferryx/c:/users/dev/other",
            "mach-win~ferryx",
            "c:/users/dev/other",
            LifecycleOp::Pin { pinned: true },
        )
        .await;
        reconcile_identities(
            &pool,
            &[ListedIdentity {
                worktree_key: "w:mach-win~ferryx/other".into(),
                workspace_id: "mach-win~ferryx".into(),
                path: "C:\\Users\\Dev\\Other".into(),
                legacy_key: None,
            }],
        )
        .await
        .expect("win ci reconcile");
        assert_eq!(
            stored(&pool, "w:mach-win~ferryx/other").await.state,
            "pinned"
        );
        assert_eq!(
            count(&pool, "SELECT COUNT(*) FROM lane_lifecycles").await,
            3
        );
    }

    #[tokio::test]
    async fn windows_ci_managed_beats_stale_p_alias_and_single_reorder_dedupes_case_variants() {
        let pool = crate::storage::memory().await.expect("memory database");
        // Seed both a managed w: row (uppercase C:) and a stale p: alias (lowercase c:).
        written(
            &pool,
            "w:mach-win~ferryx/feat",
            "mach-win~ferryx",
            "C:\\Users\\Dev\\Repo\\feat",
            LifecycleOp::Activate,
        )
        .await;
        written(
            &pool,
            "p:mach-win~ferryx/c:/users/dev/repo/feat",
            "mach-win~ferryx",
            "c:/users/dev/repo/feat",
            LifecycleOp::Activate,
        )
        .await;

        // Reorder naming lowercase p: key must resolve to the managed w: row, NOT the stale p: alias.
        reorder(
            &pool,
            "mach-win~ferryx",
            &[
                "p:mach-win~ferryx/c:/users/dev/repo/feat".into(),
                "p:mach-win~ferryx/C:/Users/Dev/BrandNew".into(),
                "p:mach-win~ferryx/c:/users/dev/brandnew".into(),
            ],
            "2026-01-04T00:00:00Z",
        )
        .await
        .expect("reorder");

        let order = order_by_workspace(&pool, NOW).await.expect("order");
        assert_eq!(order["mach-win~ferryx"][0], "w:mach-win~ferryx/feat");
        assert_eq!(
            order["mach-win~ferryx"][1],
            "p:mach-win~ferryx/C:/Users/Dev/BrandNew"
        );
        // The stale lowercase `p:` alias was converged/removed and the case-variant duplicate
        // `c:/users/dev/brandnew` did NOT create a second row.
        assert_eq!(order["mach-win~ferryx"].len(), 2);
        assert_eq!(
            count(&pool, "SELECT COUNT(*) FROM lane_lifecycles").await,
            2
        );

        // Cross-section move of an unqualified Windows `p:` key with different casing moves the
        // existing row rather than inserting a duplicate.
        written(
            &pool,
            "p:plain/C:/Users/Dev/Cross",
            "plain",
            "C:\\Users\\Dev\\Cross",
            LifecycleOp::Activate,
        )
        .await;
        reorder(
            &pool,
            "group-plain",
            &["p:plain/c:/users/dev/cross".into()],
            "2026-01-04T00:00:00Z",
        )
        .await
        .expect("cross-section win ci reorder");
        assert_eq!(
            stored(&pool, "p:plain/C:/Users/Dev/Cross")
                .await
                .workspace_id,
            "group-plain"
        );
        assert_eq!(
            count(&pool, "SELECT COUNT(*) FROM lane_lifecycles").await,
            3
        );
    }

    #[test]
    fn identifier_reading_ssh_owner_recognizes_three_part_ssh_sortable_ids_without_misreading_two_part_ones(
    ) {
        let three_part =
            identifier_readings("sidebar-worktree:mach-air~ferryx:ssh:box:ferryx:/code/ferryx");
        assert_eq!(three_part[0].owner(), None);
        assert_eq!(three_part[0].ssh_owner(), Some("ssh:box:ferryx"));
        assert_eq!(three_part[0].path(), "/code/ferryx");

        let two_part = identifier_readings("sidebar-worktree:ssh:box:ferryx:/code/ferryx");
        assert_eq!(two_part[0].owner(), None);
        assert_eq!(two_part[0].ssh_owner(), None);
        assert_eq!(two_part[0].path(), "/code/ferryx");

        let member_key = identifier_readings("ssh:box:ferryx:/code/ferryx");
        assert_eq!(member_key[0].owner(), None);
        assert_eq!(member_key[0].ssh_owner(), Some("ssh:box:ferryx"));
    }
}
