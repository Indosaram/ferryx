//! Supervisor lease with a monotonic fence, one per (account, supervisor bot).
//!
//! One machine holds each bot's supervisor lease; different bots of one account are leased
//! independently. Every grant to a new holder mints a fence `(relay_epoch << 32) | counter` that
//! never decreases for the (account, bot) pair: `supervisor_lease_fences` keeps its high-water
//! mark, and `supervisor_relay_epoch` is bumped by every standby
//! promotion so a relay restored from a lagging replica can neither reissue a used fence nor
//! revive an old holder. Lease rows are never deleted, only marked released.
//!
//! The rule functions take a connection (normally the `BEGIN IMMEDIATE` transaction from
//! [`lease_transaction`]) and touch only the lease tables, so a renew never loads or saves the
//! whole account store. All times are the relay's own clock, passed in by the caller.

use std::path::Path;

use rusqlite::{params, Connection, OptionalExtension};

use crate::account::relay_routes::{reissue_routes, RouteError};
use crate::account::store::store_sqlite::codec::{
    column_exists, supervisor_lease_from_row, table_exists, SUPERVISOR_LEASE_SELECT,
    SUPERVISOR_LEASE_SELECT_UNKEYED,
};
use crate::account::store::SupervisorLeaseRecord;
use crate::account::supervisor_bots;
pub use crate::account::supervisor_bots::DEFAULT_SUPERVISOR_ID;
use crate::remote::protocol::{SupervisorLeaseNoHolder, SupervisorLeaseReleased};

pub use crate::account::store::store_sqlite::{lease_read, lease_transaction};

/// Lease lifetime granted by every acquire and renew.
pub const TTL_SECS: u64 = 120;
/// How often a holder is expected to renew.
pub const RENEW_SECS: u64 = 20;
/// Extra time after expiry during which another machine still cannot take the lease.
pub const GRACE_SECS: u64 = 30;
/// How long after a move release (`release_to`) only the reserved target may acquire: the
/// releasing machine (e.g. its daemon restarted with auto-acquire on) and every other machine
/// are refused until then, so the move cannot be taken back before the target redeems it.
pub const RESERVATION_SECS: u64 = TTL_SECS;

pub const LEASE_UNSUPPORTED: &str = "LEASE_UNSUPPORTED";
/// The supervisor id names no live bot of the account (never created, or deleted).
pub const SUPERVISOR_UNKNOWN: &str = "SUPERVISOR_UNKNOWN";

const LEASES_TABLE: &str = "supervisor_leases";
const FENCES_TABLE: &str = "supervisor_lease_fences";
const EPOCH_TABLE: &str = "supervisor_relay_epoch";
/// Schema v8: who told the owner about the account's current span without a holder. A store
/// without it (a replica that predates v8) records nobody and reads nobody.
const NO_HOLDER_REPORTS_TABLE: &str = "supervisor_lease_no_holder_reports";
const COUNTER_MASK: u64 = 0xFFFF_FFFF;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LeaseError {
    /// The store has no lease tables (a read-only replica that predates schema v3).
    Unsupported,
    /// The machine is not enrolled to this account.
    NotEnrolled,
    /// The supervisor id names no live bot of the account.
    UnknownSupervisor,
    /// Another machine holds a live (or in-grace) lease.
    Held {
        holder_machine_id: String,
        expires_at: u64,
    },
    /// The released lease is reserved for another machine until `until` (a move in flight).
    Reserved {
        reserved_for: String,
        until: u64,
    },
    /// The lease is free but the candidate's checkpoint is not the last recorded one.
    CheckpointMismatch {
        expected: Option<String>,
    },
    /// Renew refused: wrong holder or fence, released row, or a fence from an older epoch.
    NotHolder,
    /// The fence space cannot advance (recorded fence from a later epoch, or counter exhausted).
    FenceExhausted,
    Store(String),
}

impl LeaseError {
    pub fn code(&self) -> &'static str {
        match self {
            LeaseError::Unsupported => LEASE_UNSUPPORTED,
            LeaseError::NotEnrolled => "LEASE_MACHINE_NOT_ENROLLED",
            LeaseError::UnknownSupervisor => SUPERVISOR_UNKNOWN,
            LeaseError::Held { .. } => "LEASE_HELD",
            LeaseError::Reserved { .. } => "LEASE_RESERVED",
            LeaseError::CheckpointMismatch { .. } => "LEASE_CHECKPOINT_MISMATCH",
            LeaseError::NotHolder => "LEASE_NOT_HOLDER",
            LeaseError::FenceExhausted => "LEASE_FENCE_EXHAUSTED",
            LeaseError::Store(_) => "LEASE_STORE_ERROR",
        }
    }
}

impl std::fmt::Display for LeaseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LeaseError::Store(message) => write!(f, "{}: {message}", self.code()),
            LeaseError::Held {
                holder_machine_id,
                expires_at,
            } => write!(
                f,
                "{}: held by {holder_machine_id} until {expires_at}",
                self.code()
            ),
            LeaseError::Reserved {
                reserved_for,
                until,
            } => {
                write!(
                    f,
                    "{}: reserved for {reserved_for} until {until}",
                    self.code()
                )
            }
            _ => f.write_str(self.code()),
        }
    }
}

impl From<String> for LeaseError {
    fn from(message: String) -> Self {
        LeaseError::Store(message)
    }
}

fn sql_error(context: &str) -> impl Fn(rusqlite::Error) -> LeaseError + '_ {
    move |error| LeaseError::Store(format!("{context}: {error}"))
}

/// The relay epoch a fence was minted in.
pub fn fence_epoch(fence: u64) -> u64 {
    fence >> 32
}

fn ensure_lease_tables(conn: &Connection) -> Result<(), LeaseError> {
    for table in [LEASES_TABLE, FENCES_TABLE, EPOCH_TABLE] {
        if !table_exists(conn, table)? {
            return Err(LeaseError::Unsupported);
        }
    }
    Ok(())
}

/// Current relay epoch (0 until the first standby promotion).
pub fn relay_epoch(conn: &Connection) -> Result<u64, LeaseError> {
    ensure_lease_tables(conn)?;
    let epoch: Option<i64> = conn
        .query_row("SELECT MAX(epoch) FROM supervisor_relay_epoch", [], |row| {
            row.get(0)
        })
        .map_err(sql_error("Failed to read relay epoch"))?;
    Ok(epoch.unwrap_or(0) as u64)
}

/// Advances the relay epoch by one, reissues every stored machine route in the new epoch inside
/// the same transaction, and returns the new relay epoch. Called by a standby promotion.
pub fn bump_relay_epoch(conn: &Connection) -> Result<u64, LeaseError> {
    let next = relay_epoch(conn)? + 1;
    conn.execute("DELETE FROM supervisor_relay_epoch", [])
        .map_err(sql_error("Failed to clear relay epoch"))?;
    conn.execute(
        "INSERT INTO supervisor_relay_epoch (epoch) VALUES (?1)",
        params![next as i64],
    )
    .map_err(sql_error("Failed to write relay epoch"))?;
    reissue_routes(conn, crate::account::store::now_secs()).map_err(|error| match error {
        RouteError::EpochExhausted => LeaseError::FenceExhausted,
        other => LeaseError::Store(other.to_string()),
    })?;
    Ok(next)
}

/// True when `table` carries the `supervisor_id` key column (schema v9). Only a read-only
/// replica that predates v9 lacks it; its rows all belong to bot `default`.
fn keyed(conn: &Connection, table: &str) -> Result<bool, LeaseError> {
    Ok(column_exists(conn, table, "supervisor_id")?)
}

/// The bot's lease row, released or not.
pub fn current(
    conn: &Connection,
    user_id: &str,
    supervisor_id: &str,
) -> Result<Option<SupervisorLeaseRecord>, LeaseError> {
    ensure_lease_tables(conn)?;
    let row = if keyed(conn, LEASES_TABLE)? {
        conn.query_row(
            &format!("{SUPERVISOR_LEASE_SELECT} WHERE user_id = ?1 AND supervisor_id = ?2"),
            params![user_id, supervisor_id],
            supervisor_lease_from_row,
        )
    } else if supervisor_id == DEFAULT_SUPERVISOR_ID {
        conn.query_row(
            &format!("{SUPERVISOR_LEASE_SELECT_UNKEYED} WHERE user_id = ?1"),
            params![user_id],
            supervisor_lease_from_row,
        )
    } else {
        return Ok(None);
    };
    row.optional()
        .map_err(sql_error("Failed to read supervisor lease"))
}

fn last_fence(conn: &Connection, user_id: &str, supervisor_id: &str) -> Result<u64, LeaseError> {
    let fence: Option<i64> = conn
        .query_row(
            "SELECT last_fence FROM supervisor_lease_fences \
             WHERE user_id = ?1 AND supervisor_id = ?2",
            params![user_id, supervisor_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(sql_error("Failed to read last fence"))?;
    Ok(fence.unwrap_or(0) as u64)
}

/// Same lookup as `account::service::enrolled_machine_by_id` plus the owner check, read inside
/// the lease transaction instead of loading the whole store.
fn ensure_enrolled(conn: &Connection, user_id: &str, machine_id: &str) -> Result<(), LeaseError> {
    let count: i64 = conn
        .query_row(
            "SELECT count(*) FROM machines WHERE machine_id = ?1 AND user_id = ?2",
            params![machine_id, user_id],
            |row| row.get(0),
        )
        .map_err(sql_error("Failed to check machine enrollment"))?;
    if count == 0 {
        return Err(LeaseError::NotEnrolled);
    }
    Ok(())
}

/// Next fence for the (account, bot) pair in the current epoch: above every fence recorded for it.
fn next_fence(high_water: u64, epoch: u64) -> Result<u64, LeaseError> {
    let counter = match fence_epoch(high_water).cmp(&epoch) {
        std::cmp::Ordering::Equal => high_water & COUNTER_MASK,
        std::cmp::Ordering::Less => 0,
        // A fence from a later epoch than this relay's: granting here would go backwards.
        std::cmp::Ordering::Greater => return Err(LeaseError::FenceExhausted),
    };
    if counter >= COUNTER_MASK || epoch > (i64::MAX as u64) >> 32 {
        return Err(LeaseError::FenceExhausted);
    }
    Ok((epoch << 32) | (counter + 1))
}

fn write_lease(conn: &Connection, lease: &SupervisorLeaseRecord) -> Result<(), LeaseError> {
    conn.execute(
        "INSERT INTO supervisor_leases (user_id, holder_machine_id, fence, expires_at, \
         checkpoint_id, checkpoint_at, released, reserved_for, reserved_fence, updated_at, \
         supervisor_id) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11) \
         ON CONFLICT(user_id, supervisor_id) DO UPDATE SET \
         holder_machine_id=excluded.holder_machine_id, fence=excluded.fence, \
         expires_at=excluded.expires_at, checkpoint_id=excluded.checkpoint_id, \
         checkpoint_at=excluded.checkpoint_at, released=excluded.released, \
         reserved_for=excluded.reserved_for, reserved_fence=excluded.reserved_fence, \
         updated_at=excluded.updated_at",
        params![
            lease.user_id,
            lease.holder_machine_id,
            lease.fence as i64,
            lease.expires_at as i64,
            lease.checkpoint_id,
            lease.checkpoint_at.map(|v| v as i64),
            i64::from(lease.released),
            lease.reserved_for,
            lease.reserved_fence.map(|v| v as i64),
            lease.updated_at as i64,
            lease.supervisor_id
        ],
    )
    .map_err(sql_error("Failed to write supervisor lease"))?;
    conn.execute(
        "INSERT INTO supervisor_lease_fences (user_id, supervisor_id, last_fence) \
         VALUES (?1, ?2, ?3) \
         ON CONFLICT(user_id, supervisor_id) DO UPDATE SET \
         last_fence = MAX(supervisor_lease_fences.last_fence, excluded.last_fence)",
        params![lease.user_id, lease.supervisor_id, lease.fence as i64],
    )
    .map_err(sql_error("Failed to write supervisor lease fence"))?;
    Ok(())
}

/// A held lease for `machine_id` with `fence`, valid `TTL_SECS` from `now`, no reservation.
/// A `checkpoint` of `None` keeps `previous`.
fn granted(
    user_id: &str,
    supervisor_id: &str,
    machine_id: &str,
    fence: u64,
    now: u64,
    checkpoint: Option<&str>,
    previous: Option<&SupervisorLeaseRecord>,
) -> SupervisorLeaseRecord {
    let (checkpoint_id, checkpoint_at) = match checkpoint {
        Some(checkpoint) => (Some(checkpoint.to_string()), Some(now)),
        None => previous.map_or((None, None), |row| {
            (row.checkpoint_id.clone(), row.checkpoint_at)
        }),
    };
    SupervisorLeaseRecord {
        user_id: user_id.to_string(),
        supervisor_id: supervisor_id.to_string(),
        holder_machine_id: machine_id.to_string(),
        fence,
        expires_at: now + TTL_SECS,
        checkpoint_id,
        checkpoint_at,
        released: false,
        reserved_for: None,
        reserved_fence: None,
        updated_at: now,
    }
}

/// Grants (or extends) the lease of the account's bot `supervisor_id` to `machine_id`.
/// Refused with [`LeaseError::UnknownSupervisor`] when the bot was never created or was
/// deleted.
///
/// Refused with [`LeaseError::Reserved`], even forced, while a same-epoch move release reserves
/// the row for another machine and `RESERVATION_SECS` since the release have not passed.
/// Otherwise granted iff there is no row; or the row's holder is this machine and its fence is
/// from the current epoch (same fence, extended, un-released); or the row's holder is this
/// machine and its fence is from an older epoch (a new fence in the current epoch, no
/// checkpoint check: a replica restored before the holder's newest checkpoint must not strand
/// it); or the row is free (released, past `expires_at + GRACE_SECS`, or from an older epoch)
/// and the checkpoint rule holds: no recorded checkpoint, the candidate matches it, a
/// same-epoch release reserved it for this machine, or `force`. Every other grant mints a new
/// fence above every fence recorded for the bot.
pub fn acquire(
    conn: &Connection,
    user_id: &str,
    supervisor_id: &str,
    machine_id: &str,
    now: u64,
    candidate_checkpoint: Option<&str>,
    force: bool,
) -> Result<SupervisorLeaseRecord, LeaseError> {
    let epoch = relay_epoch(conn)?;
    ensure_enrolled(conn, user_id, machine_id)?;
    if !supervisor_bots::is_live(conn, user_id, supervisor_id)? {
        return Err(LeaseError::UnknownSupervisor);
    }
    let existing = current(conn, user_id, supervisor_id)?;

    if let Some(row) = &existing {
        if let Some((target, until)) = reservation(row).filter(|(target, _)| *target != machine_id)
        {
            if fence_epoch(row.fence) == epoch && now < until {
                return Err(LeaseError::Reserved {
                    reserved_for: target.to_string(),
                    until,
                });
            }
        }
        if row.holder_machine_id == machine_id && fence_epoch(row.fence) == epoch {
            let lease = granted(
                user_id,
                supervisor_id,
                machine_id,
                row.fence,
                now,
                candidate_checkpoint,
                Some(row),
            );
            write_lease(conn, &lease)?;
            if row.released {
                end_no_holder_span(conn, user_id, supervisor_id)?;
            }
            return Ok(lease);
        }

        // The row's own holder across a promotion: the restored row may lag its checkpoint.
        let own_older_epoch = row.holder_machine_id == machine_id && fence_epoch(row.fence) < epoch;
        let free = row.released
            || now >= row.expires_at.saturating_add(GRACE_SECS)
            || fence_epoch(row.fence) < epoch;
        if !free {
            return Err(LeaseError::Held {
                holder_machine_id: row.holder_machine_id.clone(),
                expires_at: row.expires_at,
            });
        }
        let reserved_here = reservation(row).is_some_and(|(target, _)| target == machine_id)
            && fence_epoch(row.fence) == epoch;
        let checkpoint_ok = own_older_epoch
            || row.checkpoint_id.is_none()
            || candidate_checkpoint == row.checkpoint_id.as_deref()
            || reserved_here
            || force;
        if !checkpoint_ok {
            return Err(LeaseError::CheckpointMismatch {
                expected: row.checkpoint_id.clone(),
            });
        }
    }

    let high_water =
        last_fence(conn, user_id, supervisor_id)?.max(existing.as_ref().map_or(0, |row| row.fence));
    let fence = next_fence(high_water, epoch)?;
    let lease = granted(
        user_id,
        supervisor_id,
        machine_id,
        fence,
        now,
        candidate_checkpoint,
        existing.as_ref(),
    );
    write_lease(conn, &lease)?;
    end_no_holder_span(conn, user_id, supervisor_id)?;
    Ok(lease)
}

/// A machine holds the bot's lease again: its no-holder span and that span's report end.
fn end_no_holder_span(
    conn: &Connection,
    user_id: &str,
    supervisor_id: &str,
) -> Result<(), LeaseError> {
    if table_exists(conn, NO_HOLDER_REPORTS_TABLE)? {
        conn.execute(
            "DELETE FROM supervisor_lease_no_holder_reports \
             WHERE user_id = ?1 AND supervisor_id = ?2",
            params![user_id, supervisor_id],
        )
        .map_err(sql_error("Failed to clear the no-holder report"))?;
    }
    Ok(())
}

/// A move's reservation of `row` (a [`release_to`] at the row's own fence): the target and the
/// relay time it lapses at. It binds only in the epoch of the row's fence. `None` for any other
/// row.
pub fn reservation(row: &SupervisorLeaseRecord) -> Option<(&str, u64)> {
    let target = row.reserved_for.as_deref()?;
    (row.released && row.reserved_fence == Some(row.fence))
        .then(|| (target, row.expires_at.saturating_add(RESERVATION_SECS)))
}

/// What a lease ack reports about a released `row` at relay time `now` in `epoch`: the move
/// target it is reserved for, if any, and the seconds left of that reservation (0 once lapsed).
/// A row from an older epoch reports no target: a restored or replicated row may lag what its
/// holder ran, so it must never read as a move's final checkpoint. `None` for a row that is not
/// released.
///
/// The row tells a final checkpoint by its times: [`release_inner`] stamps the release, the row
/// and the checkpoint it records alike. A release without a checkpoint, and the removal of the
/// holder from the account, leave the checkpoint of an earlier report.
pub fn release_report(
    row: &SupervisorLeaseRecord,
    epoch: u64,
    now: u64,
) -> Option<SupervisorLeaseReleased> {
    if !row.released {
        return None;
    }
    let current_epoch = fence_epoch(row.fence) == epoch;
    let plain = SupervisorLeaseReleased {
        final_checkpoint: Some(
            current_epoch
                && row.checkpoint_id.is_some()
                && row.checkpoint_at == Some(row.expires_at)
                && row.updated_at == row.expires_at,
        ),
        ..SupervisorLeaseReleased::default()
    };
    let Some((target, until)) = reservation(row).filter(|_| current_epoch) else {
        return Some(plain);
    };
    Some(SupervisorLeaseReleased {
        reserved_for: Some(target.to_string()),
        reservation_expires_in_secs: Some(until.saturating_sub(now)),
        ..plain
    })
}

/// Extends the lease by `TTL_SECS` from `now`. Granted iff holder and fence match, the row is
/// not released and the fence is from the current epoch; within one epoch, expiry alone does
/// not block a renew. A `checkpoint_id` of `None` keeps the recorded checkpoint.
pub fn renew(
    conn: &Connection,
    user_id: &str,
    supervisor_id: &str,
    machine_id: &str,
    fence: u64,
    now: u64,
    checkpoint_id: Option<&str>,
) -> Result<SupervisorLeaseRecord, LeaseError> {
    let epoch = relay_epoch(conn)?;
    ensure_enrolled(conn, user_id, machine_id)?;
    let Some(row) = current(conn, user_id, supervisor_id)? else {
        return Err(LeaseError::NotHolder);
    };
    if row.holder_machine_id != machine_id
        || row.fence != fence
        || row.released
        || fence_epoch(fence) != epoch
    {
        return Err(LeaseError::NotHolder);
    }
    let lease = granted(
        user_id,
        supervisor_id,
        machine_id,
        fence,
        now,
        checkpoint_id,
        Some(&row),
    );
    write_lease(conn, &lease)?;
    Ok(lease)
}

/// Marks the lease released when `machine_id` and `fence` match the row; anything else is
/// ignored and returns `Ok(false)`. The row keeps its holder, fence and checkpoint (a
/// `checkpoint_id` of `None` keeps the recorded one) for the checkpoint rule.
pub fn release(
    conn: &Connection,
    user_id: &str,
    supervisor_id: &str,
    machine_id: &str,
    fence: u64,
    now: u64,
    checkpoint_id: Option<&str>,
) -> Result<bool, LeaseError> {
    release_inner(
        conn,
        LeaseKey {
            user_id,
            supervisor_id,
        },
        machine_id,
        fence,
        now,
        checkpoint_id,
        None,
    )
}

/// [`release`] that also reserves the released fence for `target_machine_id`, which may then
/// acquire without presenting the checkpoint while the relay stays in the same epoch.
#[allow(clippy::too_many_arguments)]
pub fn release_to(
    conn: &Connection,
    user_id: &str,
    supervisor_id: &str,
    machine_id: &str,
    fence: u64,
    now: u64,
    checkpoint_id: Option<&str>,
    target_machine_id: &str,
) -> Result<bool, LeaseError> {
    release_inner(
        conn,
        LeaseKey {
            user_id,
            supervisor_id,
        },
        machine_id,
        fence,
        now,
        checkpoint_id,
        Some(target_machine_id),
    )
}

/// The (account, bot) pair a lease row belongs to.
#[derive(Clone, Copy)]
struct LeaseKey<'a> {
    user_id: &'a str,
    supervisor_id: &'a str,
}

fn release_inner(
    conn: &Connection,
    key: LeaseKey<'_>,
    machine_id: &str,
    fence: u64,
    now: u64,
    checkpoint_id: Option<&str>,
    target_machine_id: Option<&str>,
) -> Result<bool, LeaseError> {
    let Some(row) = current(conn, key.user_id, key.supervisor_id)? else {
        return Ok(false);
    };
    if row.holder_machine_id != machine_id || row.fence != fence {
        return Ok(false);
    }
    if row.released
        && row.reserved_for.is_none()
        && checkpoint_id.is_none()
        && target_machine_id.is_none()
    {
        // Released already, and this repeat says nothing new: what the first one recorded stands.
        return Ok(true);
    }
    let (checkpoint_id, checkpoint_at) = match checkpoint_id {
        Some(checkpoint) => (Some(checkpoint.to_string()), Some(now)),
        // A report made this very second must not read as this release's ([`release_report`]).
        None => (
            row.checkpoint_id,
            row.checkpoint_at.map(|at| at.min(now.saturating_sub(1))),
        ),
    };
    let lease = SupervisorLeaseRecord {
        user_id: key.user_id.to_string(),
        supervisor_id: key.supervisor_id.to_string(),
        holder_machine_id: row.holder_machine_id,
        fence: row.fence,
        expires_at: now,
        checkpoint_id,
        checkpoint_at,
        released: true,
        reserved_for: target_machine_id.map(str::to_string),
        reserved_fence: target_machine_id.map(|_| row.fence),
        updated_at: now,
    };
    write_lease(conn, &lease)?;
    Ok(true)
}

/// Marks a deleted bot's lease row released at `now` whoever held it; the row keeps its
/// holder, fence and checkpoint and is never deleted. The caller has already refused a live
/// lease. Returns false when the bot never had a row or it was already released.
pub(crate) fn release_for_deleted_bot(
    conn: &Connection,
    user_id: &str,
    supervisor_id: &str,
    now: u64,
) -> Result<bool, LeaseError> {
    let Some(row) = current(conn, user_id, supervisor_id)? else {
        return Ok(false);
    };
    if row.released {
        return Ok(false);
    }
    write_lease(
        conn,
        &SupervisorLeaseRecord {
            released: true,
            expires_at: now.min(row.expires_at),
            updated_at: now,
            ..row
        },
    )?;
    Ok(true)
}

/// When the free lease `row` went free, relay time: its release, or its expiry plus grace.
fn free_since(row: &SupervisorLeaseRecord) -> u64 {
    if row.released {
        row.expires_at
    } else {
        row.expires_at.saturating_add(GRACE_SECS)
    }
}

/// What a query answer that shows the bot's lease free reports about the span: how long
/// `row` has been free and the first machine that told the owner. A span is the free row as
/// it stands (fence and expiry); a grant ends it ([`acquire`] drops the report), and a report
/// recorded for another row never counts. `report` names the asking machine when it told the
/// owner: recorded unless another machine already did for this span. Read-only stores
/// (`report` `None`) and stores that predate the report table record nothing.
pub fn no_holder_span(
    conn: &Connection,
    user_id: &str,
    supervisor_id: &str,
    row: Option<&SupervisorLeaseRecord>,
    now: u64,
    report: Option<&str>,
) -> Result<SupervisorLeaseNoHolder, LeaseError> {
    let since = row.map(free_since);
    let span_fence = row.map(|row| row.fence);
    let free_for_secs = since.map(|since| now.saturating_sub(since));
    if !table_exists(conn, NO_HOLDER_REPORTS_TABLE)? {
        return Ok(SupervisorLeaseNoHolder {
            free_for_secs,
            since,
            fence: span_fence,
            reported_by: None,
        });
    }
    let (fence, expires_at) = row.map_or((0, 0), |row| (row.fence as i64, row.expires_at as i64));
    let read = || {
        let found = if keyed(conn, NO_HOLDER_REPORTS_TABLE)? {
            conn.query_row(
                "SELECT machine_id FROM supervisor_lease_no_holder_reports \
                 WHERE user_id = ?1 AND supervisor_id = ?2 AND fence = ?3 AND expires_at = ?4",
                params![user_id, supervisor_id, fence, expires_at],
                |row| row.get::<_, String>(0),
            )
        } else if supervisor_id == DEFAULT_SUPERVISOR_ID {
            conn.query_row(
                "SELECT machine_id FROM supervisor_lease_no_holder_reports \
                 WHERE user_id = ?1 AND fence = ?2 AND expires_at = ?3",
                params![user_id, fence, expires_at],
                |row| row.get::<_, String>(0),
            )
        } else {
            return Ok(None);
        };
        found
            .optional()
            .map_err(sql_error("Failed to read the no-holder report"))
    };
    let mut reported_by = read()?;
    if let (None, Some(machine_id)) = (&reported_by, report) {
        conn.execute(
            "INSERT INTO supervisor_lease_no_holder_reports \
             (user_id, supervisor_id, machine_id, reported_at, fence, expires_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6) \
             ON CONFLICT(user_id, supervisor_id) DO UPDATE SET \
             machine_id = excluded.machine_id, reported_at = excluded.reported_at, \
             fence = excluded.fence, expires_at = excluded.expires_at",
            params![
                user_id,
                supervisor_id,
                machine_id,
                now as i64,
                fence,
                expires_at
            ],
        )
        .map_err(sql_error("Failed to record the no-holder report"))?;
        reported_by = Some(machine_id.to_owned());
    }
    Ok(SupervisorLeaseNoHolder {
        free_for_secs,
        since,
        fence: span_fence,
        reported_by,
    })
}

/// Reads the bot's lease from the store in `dir`; works on a read-only replica and reports
/// [`LeaseError::Unsupported`] when the replica predates the lease tables.
pub fn current_in(
    dir: &Path,
    user_id: &str,
    supervisor_id: &str,
) -> Result<Option<SupervisorLeaseRecord>, LeaseError> {
    lease_read(dir, |conn| current(conn, user_id, supervisor_id))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::account::store::store_sqlite::{STANDBY_MARKER_FILENAME, STORE_SQLITE_FILENAME};
    use crate::account::store::{AccountStore, MachineRecord, UserRecord};

    const USER: &str = "u1";
    const BOT: &str = DEFAULT_SUPERVISOR_ID;
    const A: &str = "mach-a";
    const B: &str = "mach-b";
    const T0: u64 = 1_000_000;

    fn machine(machine_id: &str) -> MachineRecord {
        MachineRecord {
            machine_record_id: format!("rec-{machine_id}"),
            owner_user_id: USER.into(),
            machine_id: machine_id.into(),
            display_name: machine_id.into(),
            public_key: format!("pk-{machine_id}"),
            attach_public_key: format!("apk-{machine_id}"),
            relay_origin: "https://relay.test".into(),
            platform: "linux".into(),
            enrollment_epoch: 1,
            enrolled_at: 1,
            last_seen_at: 0,
            device_key: None,
        }
    }

    fn seeded() -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("temp");
        let mut store = AccountStore::default();
        store.users.insert(
            USER.into(),
            UserRecord {
                user_id: USER.into(),
                email: "u1@test.local".into(),
                created_at: 1,
            },
        );
        for id in [A, B] {
            let record = machine(id);
            store
                .machines
                .insert(record.machine_record_id.clone(), record);
        }
        store.save(dir.path()).expect("seed store");
        dir
    }

    fn acq(
        dir: &Path,
        machine_id: &str,
        now: u64,
        checkpoint: Option<&str>,
        force: bool,
    ) -> Result<SupervisorLeaseRecord, LeaseError> {
        lease_transaction(dir, |tx| {
            acquire(tx, USER, BOT, machine_id, now, checkpoint, force)
        })
    }

    fn ren(
        dir: &Path,
        machine_id: &str,
        fence: u64,
        now: u64,
        checkpoint: Option<&str>,
    ) -> Result<SupervisorLeaseRecord, LeaseError> {
        lease_transaction(dir, |tx| {
            renew(tx, USER, BOT, machine_id, fence, now, checkpoint)
        })
    }

    fn rel(
        dir: &Path,
        machine_id: &str,
        fence: u64,
        now: u64,
        checkpoint: Option<&str>,
    ) -> Result<bool, LeaseError> {
        lease_transaction(dir, |tx| {
            release(tx, USER, BOT, machine_id, fence, now, checkpoint)
        })
    }

    fn rel_to(dir: &Path, machine_id: &str, fence: u64, now: u64, target: &str) -> bool {
        lease_transaction(dir, |tx| {
            release_to(tx, USER, BOT, machine_id, fence, now, None, target)
        })
        .expect("release_to")
    }

    fn bump(dir: &Path) -> u64 {
        lease_transaction(dir, |tx| bump_relay_epoch(tx)).expect("bump epoch")
    }

    fn row(dir: &Path) -> SupervisorLeaseRecord {
        current_in(dir, USER, BOT)
            .expect("read lease")
            .expect("lease row")
    }

    fn past_grace(lease: &SupervisorLeaseRecord) -> u64 {
        lease.expires_at + GRACE_SECS
    }

    #[test]
    fn first_acquire_gets_fence_one() {
        let dir = seeded();
        let lease = acq(dir.path(), A, T0, None, false).expect("first acquire");
        assert_eq!(lease.fence, 1);
        assert_eq!(lease.expires_at, T0 + TTL_SECS);
        assert_eq!(row(dir.path()), lease);
    }

    #[test]
    fn unenrolled_machine_is_refused() {
        let dir = seeded();
        assert_eq!(
            acq(dir.path(), "mach-unknown", T0, None, false),
            Err(LeaseError::NotEnrolled)
        );
        assert_eq!(current_in(dir.path(), USER, BOT), Ok(None));
    }

    #[test]
    fn second_machine_refused_while_live_and_within_grace() {
        let dir = seeded();
        let lease = acq(dir.path(), A, T0, Some("ck1"), false).expect("A acquires");
        assert!(matches!(
            acq(dir.path(), B, T0 + 10, Some("ck1"), false),
            Err(LeaseError::Held { .. })
        ));
        // Expired but still inside the grace window.
        assert!(matches!(
            acq(
                dir.path(),
                B,
                lease.expires_at + GRACE_SECS - 1,
                Some("ck1"),
                false
            ),
            Err(LeaseError::Held { .. })
        ));
    }

    #[test]
    fn after_grace_stale_checkpoint_refused_matching_granted_force_granted() {
        let dir = seeded();
        let lease = acq(dir.path(), A, T0, Some("ck1"), false).expect("A acquires");
        let after = past_grace(&lease);
        assert_eq!(
            acq(dir.path(), B, after, Some("ck0"), false),
            Err(LeaseError::CheckpointMismatch {
                expected: Some("ck1".into())
            })
        );
        assert!(matches!(
            acq(dir.path(), B, after, None, false),
            Err(LeaseError::CheckpointMismatch { .. })
        ));
        let taken = acq(dir.path(), B, after, Some("ck1"), false).expect("matching checkpoint");
        assert_eq!(taken.fence, 2);
        assert_eq!(taken.holder_machine_id, B);

        let forced = acq(dir.path(), A, past_grace(&taken), Some("stale"), true).expect("force");
        assert_eq!(forced.fence, 3);
        assert_eq!(forced.checkpoint_id.as_deref(), Some("stale"));
    }

    #[test]
    fn old_fence_renew_refused_after_takeover() {
        let dir = seeded();
        let lease = acq(dir.path(), A, T0, Some("ck1"), false).expect("A acquires");
        let taken = acq(dir.path(), B, past_grace(&lease), Some("ck1"), false).expect("B takes");
        assert_eq!(
            ren(dir.path(), A, lease.fence, past_grace(&lease) + 1, None),
            Err(LeaseError::NotHolder)
        );
        assert_eq!(row(dir.path()), taken);
    }

    #[test]
    fn renew_extends_even_after_expiry_within_epoch_and_keeps_checkpoint() {
        let dir = seeded();
        let lease = acq(dir.path(), A, T0, Some("ck1"), false).expect("A acquires");
        let late = past_grace(&lease) + 100;
        let renewed = ren(dir.path(), A, lease.fence, late, None).expect("renew");
        assert_eq!(renewed.fence, lease.fence);
        assert_eq!(renewed.expires_at, late + TTL_SECS);
        assert_eq!(renewed.checkpoint_id.as_deref(), Some("ck1"));
    }

    #[test]
    fn release_by_non_holder_is_ignored() {
        let dir = seeded();
        let lease = acq(dir.path(), A, T0, Some("ck1"), false).expect("A acquires");
        assert_eq!(rel(dir.path(), B, lease.fence, T0 + 1, None), Ok(false));
        assert_eq!(rel(dir.path(), A, lease.fence + 1, T0 + 1, None), Ok(false));
        assert_eq!(row(dir.path()), lease);
    }

    #[test]
    fn fence_never_decreases_after_release_and_reacquire() {
        let dir = seeded();
        let first = acq(dir.path(), A, T0, None, false).expect("A acquires");
        assert_eq!(rel(dir.path(), A, first.fence, T0 + 5, None), Ok(true));
        let released = row(dir.path());
        assert!(released.released);
        assert_eq!(released.fence, first.fence);
        assert_eq!(released.expires_at, T0 + 5);

        // Same holder re-acquires its own released row: same fence, un-released.
        let again = acq(dir.path(), A, T0 + 6, None, false).expect("A re-acquires");
        assert_eq!(again.fence, first.fence);
        assert!(!again.released);

        assert_eq!(rel(dir.path(), A, again.fence, T0 + 7, None), Ok(true));
        let other = acq(dir.path(), B, T0 + 8, None, false).expect("B acquires released row");
        assert!(other.fence > again.fence);
        assert_eq!(rel(dir.path(), B, other.fence, T0 + 9, None), Ok(true));
        let back = acq(dir.path(), A, T0 + 10, None, false).expect("A acquires again");
        assert!(back.fence > other.fence);
    }

    #[test]
    fn released_row_needs_checkpoint_unless_reserved() {
        let dir = seeded();
        let lease = acq(dir.path(), A, T0, Some("ck1"), false).expect("A acquires");
        assert_eq!(rel(dir.path(), A, lease.fence, T0 + 1, None), Ok(true));
        assert!(matches!(
            acq(dir.path(), B, T0 + 2, None, false),
            Err(LeaseError::CheckpointMismatch { .. })
        ));

        let again = acq(dir.path(), A, T0 + 3, None, false).expect("A re-acquires");
        assert!(rel_to(dir.path(), A, again.fence, T0 + 4, B));
        let reserved = row(dir.path());
        assert_eq!(reserved.reserved_for.as_deref(), Some(B));
        assert_eq!(reserved.reserved_fence, Some(again.fence));
        let granted = acq(dir.path(), B, T0 + 5, None, false).expect("reserved machine");
        assert!(granted.fence > again.fence);
        assert_eq!(granted.reserved_for, None);
        assert_eq!(granted.reserved_fence, None);
        assert_eq!(granted.checkpoint_id.as_deref(), Some("ck1"));
    }

    #[test]
    fn reservation_dropped_when_previous_holder_reacquires_with_newer_checkpoint() {
        let dir = seeded();
        let lease = acq(dir.path(), A, T0, Some("ck1"), false).expect("A acquires");
        assert!(rel_to(dir.path(), A, lease.fence, T0 + 1, B));
        let lapsed = T0 + 1 + RESERVATION_SECS;
        let again = acq(dir.path(), A, lapsed, None, false).expect("A re-acquires");
        assert_eq!(again.fence, lease.fence);
        let renewed = ren(dir.path(), A, again.fence, lapsed + 1, Some("ck2")).expect("renew ck2");
        assert_eq!(
            acq(dir.path(), B, past_grace(&renewed), Some("ck1"), false),
            Err(LeaseError::CheckpointMismatch {
                expected: Some("ck2".into())
            })
        );
    }

    /// A move release reserves the row: until the reservation lapses, the releasing machine (a
    /// daemon restarted with auto-acquire on) cannot take its own row back, not even forced or
    /// with the recorded checkpoint, and neither can any other non-target; the target can.
    #[test]
    fn a_live_reservation_refuses_every_machine_but_its_target() {
        let dir = seeded();
        let lease = acq(dir.path(), A, T0, Some("ck1"), false).expect("A acquires");
        assert!(rel_to(dir.path(), A, lease.fence, T0 + 1, B));
        let until = T0 + 1 + RESERVATION_SECS;
        let reserved = Err(LeaseError::Reserved {
            reserved_for: B.into(),
            until,
        });
        assert_eq!(acq(dir.path(), A, T0 + 2, None, false), reserved);
        assert_eq!(acq(dir.path(), A, T0 + 2, Some("ck1"), false), reserved);
        assert_eq!(acq(dir.path(), A, until - 1, None, true), reserved);
        let untouched = row(dir.path());
        assert!(untouched.released);
        assert_eq!(untouched.reserved_for.as_deref(), Some(B));
        assert_eq!(untouched.fence, lease.fence);

        let granted = acq(dir.path(), B, until - 1, None, false).expect("the target acquires");
        assert_eq!(granted.holder_machine_id, B);
        assert!(granted.fence > lease.fence);
        assert_eq!(granted.reserved_for, None);
    }

    /// Once the reservation lapses unredeemed, the normal rules apply again: the releasing
    /// machine re-acquires its own row (same fence) and the reservation is cleared.
    #[test]
    fn a_lapsed_reservation_lets_the_normal_rules_apply() {
        let dir = seeded();
        let lease = acq(dir.path(), A, T0, Some("ck1"), false).expect("A acquires");
        assert!(rel_to(dir.path(), A, lease.fence, T0 + 1, B));
        let again = acq(dir.path(), A, T0 + 1 + RESERVATION_SECS, None, false).expect("own row");
        assert_eq!(again.fence, lease.fence);
        assert!(!again.released);
        assert_eq!(again.reserved_for, None);
        assert_eq!(again.reserved_fence, None);
    }

    #[test]
    fn release_without_checkpoint_keeps_stored_checkpoint() {
        let dir = seeded();
        let lease = acq(dir.path(), A, T0, Some("ck1"), false).expect("A acquires");
        assert_eq!(rel(dir.path(), A, lease.fence, T0 + 1, None), Ok(true));
        assert_eq!(row(dir.path()).checkpoint_id.as_deref(), Some("ck1"));
        let again = acq(dir.path(), A, T0 + 2, None, false).expect("A re-acquires");
        assert_eq!(
            rel(dir.path(), A, again.fence, T0 + 3, Some("ck2")),
            Ok(true)
        );
        assert_eq!(row(dir.path()).checkpoint_id.as_deref(), Some("ck2"));
    }

    #[test]
    fn same_holder_across_epoch_bump_gets_new_epoch_fence_and_old_fence_cannot_renew() {
        let dir = seeded();
        let lease = acq(dir.path(), A, T0, Some("ck1"), false).expect("A acquires");
        assert_eq!(bump(dir.path()), 1);
        assert_eq!(
            ren(dir.path(), A, lease.fence, T0 + 1, None),
            Err(LeaseError::NotHolder)
        );
        let again = acq(dir.path(), A, T0 + 2, Some("ck1"), false).expect("A re-acquires");
        assert_eq!(again.fence, (1 << 32) | 1);
        assert_eq!(fence_epoch(again.fence), 1);
        let renewed = ren(dir.path(), A, again.fence, T0 + 3, None).expect("new fence renews");
        assert_eq!(renewed.fence, again.fence);
    }

    #[test]
    fn reservation_from_older_epoch_is_not_honored() {
        let dir = seeded();
        let lease = acq(dir.path(), A, T0, Some("ck1"), false).expect("A acquires");
        assert!(rel_to(dir.path(), A, lease.fence, T0 + 1, B));
        bump(dir.path());
        assert!(matches!(
            acq(dir.path(), B, T0 + 2, None, false),
            Err(LeaseError::CheckpointMismatch { .. })
        ));
        let granted = acq(dir.path(), B, T0 + 3, Some("ck1"), false).expect("matching checkpoint");
        assert_eq!(granted.fence, (1 << 32) | 1);
    }

    /// A relay restored from a lagging replica, then promoted (epoch bump), must never grant a
    /// fence at or below any fence the old primary issued, and the restored old-epoch row must
    /// not be renewable once it has expired.
    #[test]
    fn restored_replica_after_epoch_bump_never_reissues_a_used_fence() {
        let primary = seeded();
        let first = acq(primary.path(), A, T0, Some("ck1"), false).expect("A acquires");
        let replica = tempfile::tempdir().expect("replica dir");
        let snapshot = replica.path().join(STORE_SQLITE_FILENAME);
        let snapshot_path = snapshot.to_str().expect("utf8 path").to_string();
        lease_read(primary.path(), |conn| {
            conn.execute("VACUUM INTO ?1", params![snapshot_path])
                .map_err(sql_error("Failed to snapshot primary"))
        })
        .expect("snapshot the lagging replica");

        // The primary keeps issuing fences after the snapshot.
        let mut max_issued = first.fence;
        let mut holder = first.clone();
        for machine_id in [B, A, B] {
            holder = acq(
                primary.path(),
                machine_id,
                past_grace(&holder),
                Some("ck1"),
                false,
            )
            .expect("takeover on primary");
            assert!(holder.fence > max_issued);
            max_issued = holder.fence;
        }

        // Promotion of the restored replica bumps the epoch.
        assert_eq!(bump(replica.path()), 1);
        let restored = row(replica.path());
        assert_eq!(restored.fence, first.fence);
        assert_eq!(
            ren(
                replica.path(),
                A,
                restored.fence,
                past_grace(&restored) + 1,
                None
            ),
            Err(LeaseError::NotHolder)
        );
        let mut holder = restored;
        for machine_id in [B, A, B] {
            holder = acq(
                replica.path(),
                machine_id,
                past_grace(&holder),
                Some("ck1"),
                false,
            )
            .expect("grant on promoted replica");
            assert!(
                holder.fence > max_issued,
                "fence {} must exceed every pre-restore fence {max_issued}",
                holder.fence
            );
        }
    }

    /// A copy of `primary`'s store as a lagging replica would restore it.
    fn snapshot_of(primary: &Path) -> tempfile::TempDir {
        let replica = tempfile::tempdir().expect("replica dir");
        let snapshot = replica.path().join(STORE_SQLITE_FILENAME);
        let snapshot_path = snapshot.to_str().expect("utf8 path").to_string();
        lease_read(primary, |conn| {
            conn.execute("VACUUM INTO ?1", params![snapshot_path])
                .map_err(sql_error("Failed to snapshot primary"))
        })
        .expect("snapshot the lagging replica");
        replica
    }

    /// The replica was restored before the holder's newest checkpoint reached it, then promoted.
    /// The row's own holder re-acquires without the checkpoint check, whatever checkpoint it
    /// presents, and gets a fence in the new epoch above every fence the old primary issued;
    /// another machine still has to present the recorded checkpoint.
    #[test]
    fn own_holder_reacquires_across_epoch_bump_on_lagging_replica_without_checkpoint_match() {
        let primary = seeded();
        let first = acq(primary.path(), A, T0, Some("ck1"), false).expect("A acquires");
        let lagging = snapshot_of(primary.path());
        let lagging_older = snapshot_of(primary.path());
        // The primary records a newer checkpoint the replicas never see.
        ren(primary.path(), A, first.fence, T0 + 20, Some("ck2")).expect("renew ck2");

        // Newer checkpoint than the replica's record.
        assert_eq!(bump(lagging.path()), 1);
        assert_eq!(row(lagging.path()).checkpoint_id.as_deref(), Some("ck1"));
        assert!(matches!(
            acq(lagging.path(), B, T0 + 21, Some("ck2"), false),
            Err(LeaseError::CheckpointMismatch { expected }) if expected.as_deref() == Some("ck1")
        ));
        let again = acq(lagging.path(), A, T0 + 22, Some("ck2"), false).expect("A re-acquires");
        assert_eq!(again.fence, (1 << 32) | 1);
        assert!(again.fence > first.fence);
        assert_eq!(again.holder_machine_id, A);
        assert_eq!(again.checkpoint_id.as_deref(), Some("ck2"));
        let renewed = ren(lagging.path(), A, again.fence, T0 + 23, None).expect("new fence renews");
        assert_eq!(renewed.fence, again.fence);
        // B is checkpoint-gated against what A recorded in the new epoch.
        assert!(matches!(
            acq(lagging.path(), B, past_grace(&renewed), Some("ck1"), false),
            Err(LeaseError::CheckpointMismatch { expected }) if expected.as_deref() == Some("ck2")
        ));

        // Older (unknown) checkpoint and no checkpoint at all: still the row's own holder.
        assert_eq!(bump(lagging_older.path()), 1);
        let older = acq(lagging_older.path(), A, T0 + 22, Some("ck0"), false).expect("older ck");
        assert_eq!(older.fence, (1 << 32) | 1);
        let none = acq(lagging_older.path(), A, T0 + 23, None, false).expect("same fence again");
        assert_eq!(none.fence, older.fence);
    }

    /// The own-holder exemption covers an older-epoch row only: in the same epoch a different
    /// machine keeps needing the checkpoint, and after a takeover the old holder does too.
    #[test]
    fn checkpoint_exemption_is_only_for_the_row_holder_across_an_epoch_change() {
        let dir = seeded();
        let lease = acq(dir.path(), A, T0, Some("ck1"), false).expect("A acquires");
        bump(dir.path());
        let taken = acq(dir.path(), B, T0 + 1, Some("ck1"), false).expect("B with checkpoint");
        assert!(taken.fence > lease.fence);
        assert_eq!(
            acq(dir.path(), A, past_grace(&taken), Some("stale"), false),
            Err(LeaseError::CheckpointMismatch {
                expected: Some("ck1".into())
            })
        );
    }

    #[test]
    fn read_only_v2_replica_reports_lease_unsupported_and_is_not_migrated() {
        let dir = tempfile::tempdir().expect("temp");
        std::fs::write(dir.path().join(STANDBY_MARKER_FILENAME), b"").expect("marker");
        assert_eq!(
            current_in(dir.path(), USER, BOT),
            Err(LeaseError::Unsupported)
        );
        assert_eq!(LeaseError::Unsupported.code(), LEASE_UNSUPPORTED);
        let version: u32 = lease_read(dir.path(), |conn| {
            conn.query_row("PRAGMA user_version", [], |version| version.get(0))
                .map_err(sql_error("Failed to read user_version"))
        })
        .expect("version");
        assert_eq!(version, 2);
        let store = AccountStore::load(dir.path()).expect("load v2 replica");
        assert!(store.supervisor_leases.is_empty());
        assert!(matches!(
            acq(dir.path(), A, T0, None, false),
            Err(LeaseError::Store(message)) if message.starts_with("ACCOUNT_STORE_READ_ONLY")
        ));
    }

    #[test]
    fn whole_store_save_does_not_roll_back_a_lease() {
        let dir = seeded();
        let stale_store = AccountStore::load(dir.path()).expect("load before lease");
        let first = acq(dir.path(), A, T0, Some("ck1"), false).expect("A acquires");
        let snapshot = AccountStore::load(dir.path()).expect("load with lease");
        assert_eq!(
            snapshot
                .supervisor_leases
                .get(USER)
                .and_then(|bots| bots.get(BOT)),
            Some(&first)
        );
        let renewed = ren(dir.path(), A, first.fence, T0 + 20, Some("ck2")).expect("renew");
        snapshot.save(dir.path()).expect("save older snapshot");
        stale_store
            .save(dir.path())
            .expect("save store without lease");
        assert_eq!(row(dir.path()), renewed);
    }

    fn span(dir: &std::path::Path, now: u64, report: Option<&str>) -> SupervisorLeaseNoHolder {
        lease_transaction(dir, |tx| {
            let row = current(tx, USER, BOT)?;
            no_holder_span(tx, USER, BOT, row.as_ref(), now, report)
        })
        .expect("span")
    }

    /// The first machine that reports a free span is kept for that span (a later reporter does
    /// not replace it), the span's age runs from the release on the relay's clock, and the
    /// next grant ends the span: a later free span starts with nobody reported.
    #[test]
    fn a_no_holder_span_keeps_its_first_reporter_until_a_grant() {
        let dir = seeded();
        assert_eq!(
            span(dir.path(), T0, Some(A)),
            SupervisorLeaseNoHolder {
                free_for_secs: None,
                since: None,
                fence: None,
                reported_by: Some(A.into()),
            },
            "an account that never had a holder"
        );
        let first = acq(dir.path(), A, T0, Some("ck1"), false).expect("A acquires");
        assert!(rel(dir.path(), A, first.fence, T0 + 10, None).unwrap());
        let free = span(dir.path(), T0 + 40, None);
        assert_eq!(free.free_for_secs, Some(30));
        assert_eq!(free.since, Some(T0 + 10), "the span's anchor: its release");
        assert_eq!(free.fence, Some(first.fence));
        assert_eq!(free.reported_by, None, "the grant ended the earlier span");
        assert_eq!(
            span(dir.path(), T0 + 300, Some(B)).reported_by,
            Some(B.into())
        );
        assert_eq!(
            span(dir.path(), T0 + 400, Some(A)).reported_by,
            Some(B.into()),
            "the first reporter stays"
        );
        assert_eq!(span(dir.path(), T0 + 500, None).free_for_secs, Some(490));

        acq(dir.path(), B, T0 + 600, Some("ck1"), false).expect("B takes it");
        // B lapses: a new span (expiry plus grace) that nobody has reported yet.
        let lapsed = past_grace(&row(dir.path()));
        let next = span(dir.path(), lapsed + 5, None);
        assert_eq!(next.free_for_secs, Some(5));
        assert_eq!(next.reported_by, None);
    }

    fn create_bot(dir: &Path, name: &str) -> String {
        lease_transaction(dir, |tx| supervisor_bots::create(tx, USER, name, T0))
            .expect("create bot")
            .supervisor_id
    }

    fn acq_bot(
        dir: &Path,
        bot: &str,
        machine_id: &str,
        now: u64,
    ) -> Result<SupervisorLeaseRecord, LeaseError> {
        lease_transaction(dir, |tx| {
            acquire(tx, USER, bot, machine_id, now, None, false)
        })
    }

    /// Two bots of one account are leased independently: each machine holds its own bot, the
    /// fences count per bot, and releasing one leaves the other held.
    #[test]
    fn two_supervisors_of_one_user_both_acquire() {
        let dir = seeded();
        let work = create_bot(dir.path(), "work");
        assert_eq!(work, "work");
        let home = acq_bot(dir.path(), BOT, A, T0).expect("A holds default");
        let office = acq_bot(dir.path(), &work, B, T0).expect("B holds work");
        assert_eq!(home.fence, 1);
        assert_eq!(office.fence, 1, "fences are per bot");
        assert_eq!(home.supervisor_id, DEFAULT_SUPERVISOR_ID);
        assert_eq!(office.supervisor_id, "work");
        assert_eq!(
            current_in(dir.path(), USER, BOT).unwrap(),
            Some(home.clone())
        );
        assert_eq!(
            current_in(dir.path(), USER, &work).unwrap(),
            Some(office.clone())
        );

        assert_eq!(rel(dir.path(), A, home.fence, T0 + 1, None), Ok(true));
        let still = current_in(dir.path(), USER, &work).unwrap().unwrap();
        assert!(!still.released, "releasing default leaves work held");
        let renewed = lease_transaction(dir.path(), |tx| {
            renew(tx, USER, &work, B, office.fence, T0 + 2, None)
        })
        .expect("B renews work");
        assert_eq!(renewed.fence, office.fence);
        // A renew aimed at the other bot's row is refused, even with a matching fence number.
        assert_eq!(
            lease_transaction(dir.path(), |tx| renew(
                tx,
                USER,
                BOT,
                B,
                office.fence,
                T0 + 3,
                None
            )),
            Err(LeaseError::NotHolder)
        );
    }

    /// The one-holder rule stays per bot: a second machine on the same bot is refused `Held`.
    #[test]
    fn second_machine_on_the_same_supervisor_gets_held() {
        let dir = seeded();
        let work = create_bot(dir.path(), "work");
        let lease = acq_bot(dir.path(), &work, A, T0).expect("A holds work");
        assert_eq!(
            acq_bot(dir.path(), &work, B, T0 + 1),
            Err(LeaseError::Held {
                holder_machine_id: A.into(),
                expires_at: lease.expires_at,
            })
        );
        acq_bot(dir.path(), BOT, B, T0 + 1).expect("B still takes default");
    }

    /// A bot id that was never created, or was deleted, is refused with the typed code and
    /// writes no row.
    #[test]
    fn acquire_for_an_unknown_or_deleted_bot_is_supervisor_unknown() {
        let dir = seeded();
        assert_eq!(
            acq_bot(dir.path(), "ghost", A, T0),
            Err(LeaseError::UnknownSupervisor)
        );
        assert_eq!(LeaseError::UnknownSupervisor.code(), SUPERVISOR_UNKNOWN);
        assert_eq!(current_in(dir.path(), USER, "ghost"), Ok(None));

        let work = create_bot(dir.path(), "work");
        let lease = acq_bot(dir.path(), &work, A, T0).expect("A holds work");
        assert!(lease_transaction(dir.path(), |tx| release(
            tx,
            USER,
            &work,
            A,
            lease.fence,
            T0 + 1,
            None
        ))
        .unwrap());
        lease_transaction(dir.path(), |tx| {
            supervisor_bots::delete(tx, USER, &work, T0 + 2)
        })
        .expect("delete work");
        assert_eq!(
            acq_bot(dir.path(), &work, A, T0 + 3),
            Err(LeaseError::UnknownSupervisor)
        );
        let kept = current_in(dir.path(), USER, &work)
            .unwrap()
            .expect("row kept");
        assert!(kept.released);
        assert_eq!(kept.fence, lease.fence);
    }

    #[test]
    fn bump_relay_epoch_reissues_all_stored_routes_in_one_transaction() {
        use crate::account::relay_routes::{
            assign_machine_in, build_route_epoch, get_route_in, register_node_in,
            route_epoch_relay, CONTROL_NODE_ID,
        };

        let dir = seeded();
        register_node_in(dir.path(), "node-1", "https://node-1.example.com").unwrap();
        let r1 = assign_machine_in(dir.path(), "m1", "node-1", T0 + 1).unwrap();
        let r2 = assign_machine_in(dir.path(), "m2", CONTROL_NODE_ID, T0 + 2).unwrap();
        assert_eq!(r1.route_epoch, build_route_epoch(0, 1).unwrap());
        assert_eq!(r2.route_epoch, build_route_epoch(0, 2).unwrap());

        let epoch = bump(dir.path());
        assert_eq!(epoch, 1);

        let after_1 = get_route_in(dir.path(), "m1").unwrap().unwrap();
        let after_2 = get_route_in(dir.path(), "m2").unwrap().unwrap();
        assert_eq!(route_epoch_relay(after_1.route_epoch), 1);
        assert_eq!(route_epoch_relay(after_2.route_epoch), 1);
        assert_eq!(after_1.node_id, "node-1");
        assert_eq!(after_2.node_id, CONTROL_NODE_ID);
        assert!(after_1.route_epoch > r1.route_epoch);
        assert!(after_2.route_epoch > r2.route_epoch);
    }
}
