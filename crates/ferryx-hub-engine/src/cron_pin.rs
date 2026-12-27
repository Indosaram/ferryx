//! Which machine runs a scheduled job, and which copy of a job wins.
//!
//! Every `scheduled_jobs` row names the machine that runs it (`machine_id`, the account machine
//! id the supervisor lease uses). Each daemon runs the rows pinned to itself on every lease role
//! (holder, standby, provisional), so uniqueness comes from the pin, not from the lease: a job
//! never runs on two machines and never moves to another machine by itself. A job whose machine
//! is offline is not run anywhere; its machine records the missed occurrences when it is back
//! (`cron_missed`). Only an explicit re-pin by the owner moves a job.
//!
//! A NULL pin is a row from before pinning. No enrolled machine runs it until it is settled
//! from relay-confirmed facts: the holder (granted a fenced lease) pins its own to itself
//! ([`settle_unpinned`]); a standby settles each from the holder's copy of that job when it
//! merges the holder's checkpoint ([`merge_database`]), and the ones the holder lacks to the
//! holder. A machine with no account machine id has nothing to pin to and runs its unpinned
//! rows itself.
//!
//! Definitions and run state have different authorities. The lease holder's database is the
//! authority for a job's definition (schedule, payload, the owner's enabled setting, pin,
//! deletion); each machine is the authority for the run state (`next_run_at`, failures,
//! scheduler payload keys, a job its scheduler turned off, `cron_runs`, `cron_missed`) of the
//! jobs pinned to it. Only the relay-confirmed holder (or a machine no relay arbitrates) writes
//! definitions ([`definition_refusal`]): no transport carries a standby's edit to the holder,
//! and a provisional holder may turn out to be a standby, so an edit there would fork from the
//! holder's copy. [`merge_database`] applies that rule both ways: a
//! standby merges every checkpoint it pulls from the holder ([`merge_checkpoint`]), and a
//! promotion that imports the holder's checkpoint takes this machine's run state along from the
//! database the import replaces ([`settle_opened`]). Definitions are ordered by `defined_at`
//! (owner writes only; `updated_at` also moves on every run), the owner's enabled setting by
//! `enabled_at`, and a deletion
//! (`cron_job_tombstones`) wins over a copy defined no later than it.
use std::collections::{BTreeSet, HashMap};
use std::path::Path;
use std::sync::RwLock;
use std::time::Duration;

use chrono::{DateTime, NaiveDateTime, Utc};
use serde_json::Value;
use sqlx::SqlitePool;

use crate::error::{HubError, Result};
use crate::running_bot::BotSlot;
use crate::supervisor::owner_decision;

/// The pin of a job whose machine is not known: no machine runs it until the owner re-pins it.
pub const UNKNOWN_MACHINE: &str = "unknown";

/// `hub_meta` key holding the machine whose checkpoint was imported into this database.
pub const IMPORT_SOURCE_KEY: &str = "cron_import_source";

/// How long a job definition can take to reach another machine: a standby merges the holder's
/// definitions from each checkpoint it pulls, and the holder publishes one and each standby
/// pulls one every `PUBLISH_EVERY` (300 s, `supervisor_checkpoint`), plus a margin. A job
/// re-pinned away from another machine first runs on its new machine no earlier than this
/// after the re-pin, so the two never both run it.
pub const DEFINITION_PROPAGATION: Duration = Duration::from_secs(2 * 300 + 60);

/// Columns a merged definition never carries: the key and the run state, owned by the machine
/// the job is pinned to.
const RUN_COLUMNS: [&str; 4] = ["id", "next_run_at", "consecutive_failures", "updated_at"];

/// Owner-facing text of a job definition write on a lease standby.
pub const STANDBY_DEFINITION_REFUSAL: &str = "this machine is on lease standby: create, edit, \
     pause, re-pin and delete cron jobs on the lease holder, whose job definitions every \
     machine merges (an edit here would never reach it)";

/// Owner-facing text of a job definition write while the relay has not confirmed this
/// machine's lease (provisional, or not answered yet).
pub const UNCONFIRMED_DEFINITION_REFUSAL: &str = "the relay has not confirmed this machine's \
     supervisor lease yet: cron job definitions are written only on a confirmed lease holder, \
     so an edit here could fork from the holder's; try again once the lease is confirmed";

/// The daemon's answer to [`definition_refusal`], from its lease role.
pub type DefinitionGate = std::sync::Arc<dyn Fn() -> Option<&'static str> + Send + Sync>;

static DEFINITION_GATE: RwLock<Option<DefinitionGate>> = RwLock::new(None);

/// Installs the daemon's [`DefinitionGate`].
pub fn install_definition_gate(gate: Option<DefinitionGate>) {
    *DEFINITION_GATE.write().unwrap_or_else(|e| e.into_inner()) = gate;
}

/// Why this process may not write a job definition: the daemon's [`DefinitionGate`] when
/// installed (only a relay-confirmed holder, or a machine no relay arbitrates, writes), else a
/// lease standby (or a process serving beside one) refuses.
pub fn definition_refusal() -> Option<&'static str> {
    let gate = DEFINITION_GATE
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    if let Some(gate) = gate {
        return gate();
    }
    let standby = crate::holder::standby_refusal().is_some() || !crate::holder::is_holder_now();
    standby.then_some(STANDBY_DEFINITION_REFUSAL)
}

static CLAIM_HOLD: BotSlot<Option<&'static str>> = BotSlot::new();

/// Records why this machine's scheduler claims no job right now (`None`: it claims).
pub fn set_claim_hold(hold: Option<&'static str>) {
    CLAIM_HOLD.set(hold);
}

/// Why this machine's scheduler claims no job right now, for `hub status`.
pub fn claim_hold() -> Option<&'static str> {
    CLAIM_HOLD.get().flatten()
}

static DEFINITIONS_STALE: BotSlot<Option<String>> = BotSlot::new();

/// Records why this machine runs its jobs on definitions that may be stale, and which double
/// run that leaves possible: its hold timed out before a fresh holder checkpoint arrived
/// (`None`: they are current).
pub fn set_definitions_stale(stale: Option<String>) {
    DEFINITIONS_STALE.set(stale);
}

/// Why this machine's job definitions may be stale, for `hub status`.
pub fn definitions_stale() -> Option<String> {
    DEFINITIONS_STALE.get().flatten()
}

/// `hub_meta` key holding the last relay session's lease answer (`capable` or `unsupported`).
pub const RELAY_LEASE_KEY: &str = "cron_relay_lease";

/// The relay's lease answer this machine stored last: `Some(false)` when its relay never
/// arbitrates the lease, `None` before any answer.
pub async fn relay_lease_answer(pool: &SqlitePool) -> Result<Option<bool>> {
    let value: Option<String> = sqlx::query_scalar("SELECT value FROM hub_meta WHERE key = ?")
        .bind(RELAY_LEASE_KEY)
        .fetch_optional(pool)
        .await?;
    Ok(match value.as_deref() {
        Some("capable") => Some(true),
        Some("unsupported") => Some(false),
        _ => None,
    })
}

/// Stores the relay's lease answer for the next boot ([`relay_lease_answer`]).
pub async fn remember_relay_lease(pool: &SqlitePool, capable: bool) -> Result<()> {
    sqlx::query(
        "INSERT INTO hub_meta(key, value) VALUES(?, ?)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
    )
    .bind(RELAY_LEASE_KEY)
    .bind(if capable { "capable" } else { "unsupported" })
    .execute(pool)
    .await?;
    Ok(())
}

/// How long unpinned rows may wait for a relay-granted lease before `hub status` reports them
/// as a problem rather than a warning.
pub const UNSETTLED_GRACE: Duration = Duration::from_secs(10 * 60);

/// Since when this process has seen unpinned rows it does not run (one per process).
#[derive(Debug, Default)]
pub struct UnsettledClock(std::sync::Mutex<Option<std::time::Instant>>);

impl UnsettledClock {
    /// Records `count` unpinned rows seen at `now`; how long they have waited, `None` at 0.
    pub fn observe(&self, count: u64, now: std::time::Instant) -> Option<Duration> {
        let mut since = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if count == 0 {
            *since = None;
            return None;
        }
        Some(now.saturating_duration_since(*since.get_or_insert(now)))
    }
}

static UNSETTLED: BotSlot<UnsettledClock> = BotSlot::new();

/// Unpinned rows on a machine with an account machine id, and how long this process has seen
/// them waiting: no enrolled machine runs them until a relay-granted lease or the owner's
/// re-pin settles them. `None` when there are none (or this machine runs them itself).
pub async fn unsettled(pool: &SqlitePool) -> Result<Option<(u64, Duration)>> {
    if current().machine.is_none() {
        return Ok(None);
    }
    observe_unpinned(pool).await
}

async fn observe_unpinned(pool: &SqlitePool) -> Result<Option<(u64, Duration)>> {
    let count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM scheduled_jobs WHERE machine_id IS NULL")
            .fetch_one(pool)
            .await?;
    let count = u64::try_from(count).unwrap_or(0);
    Ok(UNSETTLED
        .with(|clock| clock.observe(count, std::time::Instant::now()))
        .map(|age| (count, age)))
}

/// The `hub status` line for `count` unpinned rows waiting `age`, and whether it is a problem
/// (past [`UNSETTLED_GRACE`]) rather than a warning.
pub fn unsettled_line(count: u64, age: Duration) -> (bool, String) {
    let minutes = age.as_secs() / 60;
    (
        age >= UNSETTLED_GRACE,
        format!(
            "{count} cron job(s) from before machine pinning run on no machine: no relay-granted \
             lease has settled them for {minutes} min (a relay without lease support never \
             will); re-pin each on the lease holder with machine_id \
             (PUT /api/cron/jobs/<id> {{\"machine_id\": \"<machine>\"}})"
        ),
    )
}

/// The machine this process runs jobs for.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Pinning {
    /// This machine's account machine id; `None` without an enrollment.
    pub machine: Option<String>,
}

impl Pinning {
    pub fn of(machine: Option<&str>) -> Self {
        Self {
            machine: machine.map(str::to_owned),
        }
    }

    /// Whether a job pinned to `machine_id` runs here. An unpinned row runs only on a machine
    /// without an account machine id.
    pub fn owns(&self, machine_id: Option<&str>) -> bool {
        self.machine.as_deref() == machine_id
    }

    /// The machine a job is pinned to: `requested` when the caller named one, else this one.
    pub fn pin_for(&self, requested: Option<&str>) -> Option<String> {
        requested
            .map(str::trim)
            .filter(|machine| !machine.is_empty())
            .map(str::to_owned)
            .or_else(|| self.machine.clone())
    }

    /// Why a job pinned to `machine_id` is not this machine's to run or edit. An unpinned row
    /// is not refused: it waits for its pin, and the owner may still edit or re-pin it.
    pub fn refusal(&self, job_id: &str, machine_id: Option<&str>) -> Option<String> {
        match machine_id {
            None => None,
            _ if self.owns(machine_id) => None,
            Some(UNKNOWN_MACHINE) => Some(format!(
                "cron job {job_id} is pinned to no known machine; re-pin it with machine_id"
            )),
            Some(machine) => Some(format!(
                "cron job {job_id} is pinned to machine {machine}; run or edit it on that machine, or re-pin it with machine_id"
            )),
        }
    }
}

static CURRENT: RwLock<Option<Pinning>> = RwLock::new(None);

/// Installs this process's pinning (the daemon, before it opens the hub database).
pub fn install(pinning: Pinning) {
    *CURRENT.write().unwrap_or_else(|e| e.into_inner()) = Some(pinning);
}

/// This process's pinning, [`Pinning::default`] (no machine) until one was installed.
pub fn current() -> Pinning {
    CURRENT
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
        .unwrap_or_default()
}

/// Whether a stop the owner said to a computer of the bot (and not one left by an older build)
/// keeps scheduled jobs of this machine from running.
pub async fn held_by_stop(pool: &SqlitePool, pinning: &Pinning) -> Result<bool> {
    let last = crate::supervisor::owner_commands::stop_state(pool).await?;
    if !last.recorded_stop() {
        return Ok(false);
    }
    Ok(sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM scheduled_jobs WHERE enabled = 1 AND machine_id IS ?)",
    )
    .bind(&pinning.machine)
    .fetch_one(pool)
    .await?)
}

/// The machine `job_id` is pinned to: `None` when there is no such job, `Some(None)` for an
/// unpinned row.
pub async fn job_machine(pool: &SqlitePool, job_id: &str) -> Result<Option<Option<String>>> {
    Ok(sqlx::query_scalar::<_, Option<String>>(
        "SELECT machine_id FROM scheduled_jobs WHERE id = ?",
    )
    .bind(job_id)
    .fetch_optional(pool)
    .await?)
}

/// Why this process may not run or edit `job_id`; `None` when it may (or there is no such job,
/// which the caller reports itself).
pub async fn refusal_for(pool: &SqlitePool, job_id: &str) -> Result<Option<String>> {
    Ok(match job_machine(pool, job_id).await? {
        Some(machine) => current().refusal(job_id, machine.as_deref()),
        None => None,
    })
}

/// Records that `job_id` (pinned to `machine_id`) was deleted, so a merge of a copy defined
/// before the deletion does not bring it back.
pub async fn record_tombstone(
    pool: &SqlitePool,
    job_id: &str,
    machine_id: Option<&str>,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO cron_job_tombstones(job_id, machine_id, deleted_at) VALUES(?, ?, ?)
         ON CONFLICT(job_id) DO UPDATE SET machine_id = excluded.machine_id, deleted_at = excluded.deleted_at",
    )
    .bind(job_id)
    .bind(machine_id)
    .bind(crate::storage::now_rfc3339())
    .execute(pool)
    .await?;
    Ok(())
}

/// Forgets the deletion of `job_id`: a job created again under that id is live.
pub async fn forget_tombstone(pool: &SqlitePool, job_id: &str) -> Result<()> {
    sqlx::query("DELETE FROM cron_job_tombstones WHERE job_id = ?")
        .bind(job_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Pins every unpinned row to `machine`. `updated_at` is left alone: a pin is not an edit. A
/// database from before pinning (an imported copy not migrated yet) has nothing to pin.
/// Returns the rows pinned.
pub async fn adopt_unpinned(
    conn: &mut sqlx::SqliteConnection,
    machine: &str,
) -> std::result::Result<u64, sqlx::Error> {
    if !shared_table_has(conn, "main", "scheduled_jobs", "machine_id").await? {
        return Ok(0);
    }
    Ok(
        sqlx::query("UPDATE scheduled_jobs SET machine_id = ? WHERE machine_id IS NULL")
            .bind(machine)
            .execute(&mut *conn)
            .await?
            .rows_affected(),
    )
}

/// Pins the unpinned rows to `owner`, the machine relay-confirmed lease facts name (the
/// scheduler's caller decides). Returns the rows pinned.
pub async fn settle_unpinned(pool: &SqlitePool, owner: &str) -> Result<u64> {
    let mut conn = pool.acquire().await?;
    Ok(adopt_unpinned(&mut conn, owner).await?)
}

/// Whether any row still waits for its pin (also starts [`unsettled`]'s clock).
pub async fn has_unpinned(pool: &SqlitePool) -> Result<bool> {
    Ok(observe_unpinned(pool).await?.is_some())
}

/// Records in a staged import which machine's checkpoint it is ([`IMPORT_SOURCE_KEY`]).
pub async fn record_import_source(
    conn: &mut sqlx::SqliteConnection,
    source: &str,
) -> std::result::Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO hub_meta(key, value) VALUES(?, ?)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
    )
    .bind(IMPORT_SOURCE_KEY)
    .bind(source)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// What a staged import gets before it becomes this machine's hub database, once its copy `pool`
/// is opened and migrated. `previous` is the database it replaces: this machine's run state, its
/// own jobs the holder does not know yet, its deletions, its lines for the owner and his stop or
/// resume are taken from it ([`merge_database`] with the replaced database as the run-state
/// authority). Unpinned rows stay unpinned: only the lease settles them.
pub async fn settle_opened(
    pool: &SqlitePool,
    previous: Option<&Path>,
    pinning: &Pinning,
) -> Result<()> {
    if let Some(previous) = previous {
        let carried = merge_database(pool, previous, pinning, Authority::RunState, None).await?;
        tracing::info!(carried, previous = %previous.display(), "this machine's cron jobs were kept across the imported database");
    }
    crate::spend_guard::forget_holds(pool).await?;
    Ok(())
}

/// Merges the job definitions of the holder checkpoint `archive` (stored by a standby's pull)
/// into this machine's live database. Blocking work runs off the runtime. Returns the jobs
/// added, changed or deleted, and when the holder created the checkpoint.
pub async fn merge_checkpoint(
    pool: &SqlitePool,
    archive: &Path,
    pinning: &Pinning,
) -> Result<(u64, Option<std::time::SystemTime>)> {
    let dir = std::env::temp_dir().join(format!("ferryx-cron-defs-{}", uuid::Uuid::new_v4()));
    let (archive, db) = (archive.to_owned(), dir.join("hub.sqlite"));
    let extracted = {
        let (dir, db) = (dir.clone(), db.clone());
        crate::running_bot::spawn_blocking(move || {
            std::fs::create_dir_all(&dir)?;
            crate::archive::extract_database_raw(&archive, &db)
        })
        .await
        .map_err(|error| HubError::message(format!("checkpoint read: {error}")))?
    };
    let merged = match extracted {
        Ok(manifest) => {
            let source = Some(manifest.source_machine_id.trim())
                .filter(|source| !source.is_empty())
                .unwrap_or(UNKNOWN_MACHINE);
            let created = instant(&manifest.created_at).map(std::time::SystemTime::from);
            merge_database(pool, &db, pinning, Authority::Definitions, Some(source))
                .await
                .map(|changed| (changed, created))
        }
        Err(error) => Err(HubError::message(format!("checkpoint read: {error}"))),
    };
    let _ = crate::running_bot::spawn_blocking(move || std::fs::remove_dir_all(dir)).await;
    merged
}

/// Which side of a merge [`merge_database`] treats as more than a source of definitions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Authority {
    /// The other database is the holder's: it brings definitions, this one keeps run state.
    Definitions,
    /// The other database is this machine's previous one: it brings the run state of the jobs
    /// pinned here (and their definitions where newer), and only for those jobs.
    RunState,
}

/// Merges the jobs of the database file `other` into `pool`'s database. For each job the newer
/// definition (`defined_at`) wins, with its pin; a tombstone on either side deletes a copy
/// defined no later than it. Under [`Authority::Definitions`] the holder's copy (`other`) also
/// wins a pin disagreement between equally old copies, settles each unpinned row of this
/// database from the holder's copy of that job, and pins the unpinned rows the holder lacks to
/// the holder (`other_unpinned`); the run state of a job not taken is never written. For the
/// jobs pinned to this machine the run state comes from this machine's side (`pool` for
/// [`Authority::Definitions`], `other` for [`Authority::RunState`]), `enabled` included unless
/// the defining copy is newer and the owner set `enabled` after this machine's copy did
/// (`enabled_at`); a newer definition that changed the schedule or pin, or set `enabled`,
/// takes the defining side's next run. A row `other` leaves
/// unpinned gets `other_unpinned`. The stop or resume that counts of the two databases
/// ([`owner_decision::merge`]) holds or frees this machine's jobs under either authority, and a
/// resume of either lifts the harness fences it knew; [`Authority::RunState`] keeps the others.
/// Returns the jobs added, changed or deleted, one more when the stop changed, a fence was lifted
/// or a line was left for the owner.
///
/// The merge holds a pooled connection (never a detached one) and the write lock from before it
/// reads, so a scheduler claim cannot interleave and closing the pool for a staged swap waits
/// for it.
pub async fn merge_database(
    pool: &SqlitePool,
    other: &Path,
    pinning: &Pinning,
    authority: Authority,
    other_unpinned: Option<&str>,
) -> Result<u64> {
    let mut conn = pool.acquire().await?;
    sqlx::query("ATTACH DATABASE ? AS other")
        .bind(other.to_string_lossy().into_owned())
        .execute(&mut *conn)
        .await?;
    let merged = match sqlx::query("BEGIN IMMEDIATE").execute(&mut *conn).await {
        Ok(_) => {
            let merged = merge_attached(&mut conn, pinning, authority, other_unpinned).await;
            let end = if merged.is_ok() { "COMMIT" } else { "ROLLBACK" };
            match sqlx::query(end).execute(&mut *conn).await {
                Ok(_) => merged,
                Err(error) => merged.and(Err(error.into())),
            }
        }
        Err(error) => Err(error.into()),
    };
    if sqlx::query("DETACH DATABASE other")
        .execute(&mut *conn)
        .await
        .is_err()
    {
        // Never hand a connection with the other database attached back to the pool.
        conn.close_on_drop();
    }
    if authority == Authority::Definitions && merged.as_ref().is_ok_and(|changed| *changed > 0) {
        // The merge may have brought the owner's stop, which ends the jobs running here.
        crate::supervisor::owner_commands::announce_stop_change();
    }
    merged
}

#[derive(Debug, Clone)]
struct JobState {
    defined: Option<DateTime<Utc>>,
    expression: String,
    enabled: i64,
    /// When the owner last set `enabled`; `None` for a row from before it was recorded.
    enabled_at: Option<String>,
    next: Option<String>,
    payload: String,
    machine: Option<String>,
    failures: i64,
}

/// Parses a stored timestamp: RFC 3339, or SQLite's `CURRENT_TIMESTAMP` form.
fn instant(text: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(text)
        .map(|at| at.with_timezone(&Utc))
        .ok()
        .or_else(|| {
            NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M:%S")
                .ok()
                .map(|at| at.and_utc())
        })
}

async fn load_jobs(
    conn: &mut sqlx::SqliteConnection,
    schema: &str,
) -> Result<HashMap<String, JobState>> {
    let defined = if shared_table_has(conn, schema, "scheduled_jobs", "defined_at").await? {
        "COALESCE(defined_at, created_at)"
    } else {
        "created_at"
    };
    let machine = if shared_table_has(conn, schema, "scheduled_jobs", "machine_id").await? {
        "machine_id"
    } else {
        "NULL"
    };
    let enabled_at = if shared_table_has(conn, schema, "scheduled_jobs", "enabled_at").await? {
        "enabled_at"
    } else {
        "NULL"
    };
    type Row = (
        String,
        Option<String>,
        String,
        i64,
        Option<String>,
        Option<String>,
        String,
        Option<String>,
        i64,
    );
    let rows: Vec<Row> = sqlx::query_as(&format!(
        "SELECT id, {defined}, expression, enabled, {enabled_at}, next_run_at, payload_json,
                {machine}, consecutive_failures FROM {schema}.scheduled_jobs"
    ))
    .fetch_all(&mut *conn)
    .await?;
    Ok(rows
        .into_iter()
        .map(
            |(id, defined, expression, enabled, enabled_at, next, payload, machine, failures)| {
                let job = JobState {
                    defined: defined.as_deref().and_then(instant),
                    expression,
                    enabled,
                    enabled_at,
                    next,
                    payload,
                    machine,
                    failures,
                };
                (id, job)
            },
        )
        .collect())
}

async fn load_tombstones(
    conn: &mut sqlx::SqliteConnection,
    schema: &str,
) -> Result<HashMap<String, Option<DateTime<Utc>>>> {
    if !table_exists(conn, schema, "cron_job_tombstones").await? {
        return Ok(HashMap::new());
    }
    let rows: Vec<(String, String)> = sqlx::query_as(&format!(
        "SELECT job_id, deleted_at FROM {schema}.cron_job_tombstones"
    ))
    .fetch_all(&mut *conn)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(id, deleted)| (id, instant(&deleted)))
        .collect())
}

/// Whether a deletion at `deleted` wins over a copy defined at `defined`.
fn deleted_after(deleted: Option<&Option<DateTime<Utc>>>, defined: Option<DateTime<Utc>>) -> bool {
    deleted.is_some_and(|deleted| *deleted >= defined)
}

fn instant_of(text: &Option<String>) -> Option<DateTime<Utc>> {
    text.as_deref().and_then(instant)
}

/// The next occurrence of an enabled job from now, for a merged job whose next run neither side
/// can keep (`None` when the expression has none).
fn next_from_now(expression: &str, payload: &str) -> Option<String> {
    let payload: Value = serde_json::from_str(payload).unwrap_or(Value::Null);
    crate::schedule::next_run_tz(
        expression,
        chrono::Utc::now(),
        crate::schedule::payload_timezone(&payload),
    )
    .map(|next| next.to_rfc3339())
    .ok()
}

/// `defining`'s payload with this machine's scheduler keys (and repeat count) from `local`.
fn local_payload(local: &str, defining: &str) -> String {
    let (Ok(local), Ok(mut merged)) = (
        serde_json::from_str::<Value>(local),
        serde_json::from_str::<Value>(defining),
    ) else {
        return defining.to_owned();
    };
    let (Some(local), Some(fields)) = (local.as_object(), merged.as_object_mut()) else {
        return defining.to_owned();
    };
    for key in crate::runtime_signals::SCHEDULER_OWNED_PAYLOAD_KEYS {
        match local.get(key) {
            Some(value) => fields.insert(key.to_owned(), value.clone()),
            None => fields.remove(key),
        };
    }
    let done = local
        .get("repeat")
        .and_then(|repeat| repeat.get("completed"));
    if let Some(repeat) = fields.get_mut("repeat").and_then(Value::as_object_mut) {
        match done {
            Some(done) => repeat.insert("completed".to_owned(), done.clone()),
            None => repeat.remove("completed"),
        };
    }
    merged.to_string()
}

/// The owner's last stop or resume in `other`; none in one older than the stop itself.
async fn others_decision(
    conn: &mut sqlx::SqliteConnection,
) -> Result<Option<owner_decision::OwnerDecision>> {
    if table_exists(conn, "other", "supervisor_stop_decision").await? {
        return Ok(Some(owner_decision::read(conn, "other").await?));
    }
    if table_exists(conn, "other", "supervisor_stop").await? {
        return Ok(Some(owner_decision::read_unrecorded_other(conn).await?));
    }
    Ok(None)
}

async fn merge_attached(
    conn: &mut sqlx::SqliteConnection,
    pinning: &Pinning,
    authority: Authority,
    other_unpinned: Option<&str>,
) -> Result<u64> {
    let mut changed = 0;
    let definitions = authority == Authority::Definitions;
    if !definitions {
        // Before the decision, which may keep or take back a line.
        crate::spend_guard::carry_notices(conn).await?;
        if table_exists(conn, "other", "supervisor_computer").await? {
            owner_decision::keep_computer(conn).await?;
        }
    }
    let decision = others_decision(conn).await?;
    if let Some(decision) = &decision {
        let merged = owner_decision::merge(conn, decision, definitions).await?;
        changed += u64::from(merged.moved || merged.wake);
    }
    if !definitions {
        let named = shared_table_has(conn, "other", "spend_guard_sessions", "fenced_by").await?;
        crate::spend_guard::carry_fences(conn, named, decision.as_ref()).await?;
    }
    let job_columns = shared_columns(conn, "scheduled_jobs").await?;
    if job_columns.is_empty() {
        return Ok(changed);
    }
    let machine = pinning.machine.as_deref();
    let others = load_jobs(conn, "other").await?;
    let mains = load_jobs(conn, "main").await?;
    let other_tombstones = load_tombstones(conn, "other").await?;
    let main_tombstones = load_tombstones(conn, "main").await?;
    let quote = |columns: &[&String]| {
        columns
            .iter()
            .map(|column| format!("\"{column}\""))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let all = quote(&job_columns.iter().collect::<Vec<_>>());
    let definition = quote(
        &job_columns
            .iter()
            .filter(|column| !RUN_COLUMNS.contains(&column.as_str()))
            .collect::<Vec<_>>(),
    );
    let ids: BTreeSet<&String> = others.keys().chain(mains.keys()).collect();
    let mut runs_from_other = Vec::new();
    let tx = &mut *conn;
    for id in ids {
        let (other, main) = (others.get(id), mains.get(id));
        let other_pin = other.map(|job| job.machine.as_deref().or(other_unpinned));
        let take = match (other, main) {
            (Some(other), None) => !deleted_after(main_tombstones.get(id), other.defined),
            (Some(other), Some(main)) => {
                other.defined > main.defined
                    || (definitions && main.machine.is_none())
                    || (definitions
                        && other.defined == main.defined
                        && other_pin.flatten() != main.machine.as_deref())
            }
            _ => false,
        } && (definitions || other_pin == Some(machine));
        if !take {
            if let Some(main) = main {
                if deleted_after(other_tombstones.get(id), main.defined) {
                    sqlx::query("DELETE FROM main.scheduled_jobs WHERE id = ?")
                        .bind(id)
                        .execute(&mut *tx)
                        .await?;
                    changed += 1;
                    continue;
                }
            }
        }
        if take {
            let statement = if main.is_some() {
                format!(
                    "UPDATE main.scheduled_jobs SET ({definition}) =
                        (SELECT {definition} FROM other.scheduled_jobs WHERE id = ?1)
                     WHERE id = ?1"
                )
            } else {
                format!(
                    "INSERT INTO main.scheduled_jobs({all})
                     SELECT {all} FROM other.scheduled_jobs WHERE id = ?1"
                )
            };
            sqlx::query(&statement).bind(id).execute(&mut *tx).await?;
            if other.is_some_and(|job| job.machine.is_none()) && other_unpinned.is_some() {
                sqlx::query("UPDATE main.scheduled_jobs SET machine_id = ? WHERE id = ?")
                    .bind(other_unpinned)
                    .bind(id)
                    .execute(&mut *tx)
                    .await?;
            }
            changed += 1;
        }
        let (pin, defining) = match (take, other, main) {
            (true, Some(other), _) => (other_pin.flatten(), other),
            (false, _, Some(main)) if !definitions => (main.machine.as_deref(), main),
            _ => continue,
        };
        if !pinning.owns(pin) {
            continue;
        }
        let local = match authority {
            Authority::Definitions => main,
            Authority::RunState => other,
        };
        let Some(local) = local else {
            continue;
        };
        // The defining copy carries `enabled` only when it is a newer definition in which the
        // owner set it after this machine's copy did; otherwise a job this machine's scheduler
        // turned off (breaker, retirement, repeat limit) stays off with its next run.
        let newer = defining.defined > local.defined;
        let owner_set = newer && instant_of(&defining.enabled_at) > instant_of(&local.enabled_at);
        let (enabled, enabled_at) = if owner_set {
            (defining.enabled, &defining.enabled_at)
        } else {
            (local.enabled, &local.enabled_at)
        };
        let same_schedule = !newer
            || ((local.machine.as_deref() == pin || local.machine.is_none())
                && local.expression == defining.expression);
        let payload = local_payload(&local.payload, &defining.payload);
        // A kept schedule keeps this machine's next run, NULL included: that is a run in
        // flight, whose end schedules the next one.
        let next = if enabled == 0 {
            None
        } else if same_schedule && !owner_set {
            local.next.clone()
        } else {
            defining
                .next
                .clone()
                .or_else(|| next_from_now(&defining.expression, &payload))
        };
        sqlx::query(
            "UPDATE main.scheduled_jobs SET next_run_at = ?, payload_json = ?,
                 consecutive_failures = ?, enabled = ? WHERE id = ?",
        )
        .bind(&next)
        .bind(&payload)
        .bind(local.failures)
        .bind(enabled)
        .bind(id)
        .execute(&mut *tx)
        .await?;
        if job_columns.iter().any(|column| column == "enabled_at") {
            sqlx::query("UPDATE main.scheduled_jobs SET enabled_at = ? WHERE id = ?")
                .bind(enabled_at)
                .bind(id)
                .execute(&mut *tx)
                .await?;
        }
        if authority == Authority::RunState {
            runs_from_other.push(id.clone());
        }
    }
    for table in ["cron_runs", "cron_missed"] {
        let columns = shared_columns(&mut *tx, table).await?;
        if columns.is_empty() {
            continue;
        }
        let columns = quote(&columns.iter().collect::<Vec<_>>());
        for id in &runs_from_other {
            sqlx::query(&format!(
                "INSERT OR REPLACE INTO main.{table}({columns})
                 SELECT {columns} FROM other.{table} WHERE job_id = ?"
            ))
            .bind(id)
            .execute(&mut *tx)
            .await?;
        }
    }
    if !other_tombstones.is_empty() {
        sqlx::query(
            "INSERT INTO main.cron_job_tombstones(job_id, machine_id, deleted_at)
             SELECT job_id, machine_id, deleted_at FROM other.cron_job_tombstones WHERE true
             ON CONFLICT(job_id) DO UPDATE SET machine_id = excluded.machine_id,
                 deleted_at = excluded.deleted_at
             WHERE excluded.deleted_at > cron_job_tombstones.deleted_at",
        )
        .execute(&mut *tx)
        .await?;
    }
    match other_unpinned {
        Some(holder) if definitions && holder != UNKNOWN_MACHINE => {
            changed += sqlx::query(
                "UPDATE main.scheduled_jobs SET machine_id = ? WHERE machine_id IS NULL",
            )
            .bind(holder)
            .execute(&mut *tx)
            .await?
            .rows_affected();
        }
        _ => {}
    }
    Ok(changed)
}

async fn table_exists(
    conn: &mut sqlx::SqliteConnection,
    schema: &str,
    table: &str,
) -> std::result::Result<bool, sqlx::Error> {
    sqlx::query_scalar(&format!(
        "SELECT EXISTS(SELECT 1 FROM {schema}.sqlite_master WHERE type = 'table' AND name = ?)"
    ))
    .bind(table)
    .fetch_one(&mut *conn)
    .await
}

async fn shared_table_has(
    conn: &mut sqlx::SqliteConnection,
    schema: &str,
    table: &str,
    column: &str,
) -> std::result::Result<bool, sqlx::Error> {
    sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pragma_table_info(?, ?) WHERE name = ?)")
        .bind(table)
        .bind(schema)
        .bind(column)
        .fetch_one(&mut *conn)
        .await
}

/// The columns `table` has in both `main` and `other`, so a database one migration behind
/// still merges what it has.
async fn shared_columns(conn: &mut sqlx::SqliteConnection, table: &str) -> Result<Vec<String>> {
    let main: Vec<String> = sqlx::query_scalar("SELECT name FROM pragma_table_info(?, 'main')")
        .bind(table)
        .fetch_all(&mut *conn)
        .await?;
    let other: Vec<String> = sqlx::query_scalar("SELECT name FROM pragma_table_info(?, 'other')")
        .bind(table)
        .fetch_all(&mut *conn)
        .await?;
    Ok(main
        .into_iter()
        .filter(|column| other.contains(column))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    struct ScratchDir(PathBuf);

    impl ScratchDir {
        fn new() -> Self {
            let dir =
                std::env::temp_dir().join(format!("ferryx-cron-pin-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for ScratchDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    const T0: &str = "2026-01-01T00:00:00Z";
    const T1: &str = "2026-01-02T00:00:00Z";
    const T2: &str = "2026-01-03T00:00:00Z";

    async fn file_db(dir: &Path, name: &str) -> (SqlitePool, PathBuf) {
        let path = dir.join(name);
        (crate::storage::connect(&path).await.unwrap(), path)
    }

    async fn job(pool: &SqlitePool, id: &str, machine: Option<&str>, defined: &str, next: &str) {
        sqlx::query(
            "INSERT INTO scheduled_jobs(id, expression, payload_json, enabled, next_run_at, machine_id, defined_at)
             VALUES(?, 'every 1h', '{}', 1, ?, ?, ?)",
        )
        .bind(id)
        .bind(next)
        .bind(machine)
        .bind(defined)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn tombstone(pool: &SqlitePool, id: &str, deleted: &str) {
        sqlx::query(
            "INSERT INTO cron_job_tombstones(job_id, machine_id, deleted_at) VALUES(?, NULL, ?)",
        )
        .bind(id)
        .bind(deleted)
        .execute(pool)
        .await
        .unwrap();
    }

    type Row = (Option<String>, Option<String>, String);

    async fn row(pool: &SqlitePool, id: &str) -> Option<Row> {
        sqlx::query_as(
            "SELECT next_run_at, machine_id, payload_json FROM scheduled_jobs WHERE id = ?",
        )
        .bind(id)
        .fetch_optional(pool)
        .await
        .unwrap()
    }

    async fn pin(pool: &SqlitePool, id: &str) -> Option<String> {
        row(pool, id).await.unwrap().1
    }

    async fn next(pool: &SqlitePool, id: &str) -> Option<String> {
        row(pool, id).await.unwrap().0
    }

    async fn claimed(pool: &SqlitePool, pinning: &Pinning) -> Vec<String> {
        let mut ids: Vec<String> = crate::schedule::claim_due_as(
            pool,
            "2027-01-01T00:00:00Z".parse().unwrap(),
            std::process::id(),
            pinning,
        )
        .await
        .unwrap()
        .into_iter()
        .map(|job| job.id)
        .collect();
        ids.sort_unstable();
        ids
    }

    async fn legacy_job(pool: &SqlitePool, id: &str, machine: Option<&str>) {
        sqlx::query(
            "INSERT INTO scheduled_jobs(id, expression, payload_json, enabled, next_run_at, machine_id, created_at, defined_at)
             VALUES(?, 'every 1h', '{}', 1, '2026-01-01T00:00:00Z', ?, '2025-06-01 00:00:00', NULL)",
        )
        .bind(id)
        .bind(machine)
        .execute(pool)
        .await
        .unwrap();
    }

    /// Sets `enabled` and the owner's `enabled_at` (`None`: the scheduler turned it, not the owner).
    async fn enabled(pool: &SqlitePool, id: &str, on: bool, owner_at: Option<&str>) {
        sqlx::query(
            "UPDATE scheduled_jobs SET enabled = ?, enabled_at = COALESCE(?, enabled_at),
                 next_run_at = CASE WHEN ? THEN next_run_at END WHERE id = ?",
        )
        .bind(i64::from(on))
        .bind(owner_at)
        .bind(on)
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn is_enabled(pool: &SqlitePool, id: &str) -> bool {
        sqlx::query_scalar::<_, i64>("SELECT enabled FROM scheduled_jobs WHERE id = ?")
            .bind(id)
            .fetch_one(pool)
            .await
            .unwrap()
            == 1
    }

    /// A job this machine's scheduler turned off (breaker, retirement, repeat limit) stays off
    /// across a holder swap, a pulled merge and a holder model edit of its stale copy; only the
    /// owner's later pause or resume carries `enabled`.
    #[tokio::test]
    async fn a_job_the_scheduler_turned_off_stays_off_across_merges() {
        let dir = ScratchDir::new();
        // Holder swap: the imported holder checkpoint still has the job on.
        let (previous, previous_path) = file_db(&dir.0, "hub.sqlite.pre-move-1").await;
        for id in ["tripped", "owner-resumed"] {
            job(&previous, id, Some("m-a"), T0, T0).await;
            enabled(&previous, id, true, Some(T0)).await;
            enabled(&previous, id, false, None).await;
        }
        crate::storage::close_fully(&previous).await;
        let (imported, _) = file_db(&dir.0, "hub.sqlite").await;
        job(&imported, "tripped", Some("m-a"), T0, T0).await;
        enabled(&imported, "tripped", true, Some(T0)).await;
        job(&imported, "owner-resumed", Some("m-a"), T2, T2).await;
        enabled(&imported, "owner-resumed", true, Some(T2)).await;
        let here = Pinning::of(Some("m-a"));
        settle_opened(&imported, Some(&previous_path), &here)
            .await
            .unwrap();
        assert!(!is_enabled(&imported, "tripped").await);
        assert_eq!(next(&imported, "tripped").await, None, "no stale run fires");
        assert!(is_enabled(&imported, "owner-resumed").await);
        assert_eq!(next(&imported, "owner-resumed").await.as_deref(), Some(T2));
        assert!(claimed(&imported, &here).await == ["owner-resumed"]);
        crate::storage::close_fully(&imported).await;

        // A standby's pull: the holder's model edit of its stale copy, and an owner pause.
        let (holder, holder_path) = file_db(&dir.0, "holder.sqlite").await;
        for id in ["retired", "paused-there", "untouched"] {
            job(&holder, id, Some("m-s"), T0, T0).await;
            enabled(&holder, id, true, Some(T0)).await;
        }
        crate::cron_exec::set_model_override(&holder, "retired", Some("p/model-x"))
            .await
            .unwrap();
        enabled(&holder, "paused-there", false, Some(T2)).await;
        sqlx::query("UPDATE scheduled_jobs SET defined_at = ? WHERE id = 'paused-there'")
            .bind(T2)
            .execute(&holder)
            .await
            .unwrap();
        crate::storage::close_fully(&holder).await;
        let (local, _) = file_db(&dir.0, "local.sqlite").await;
        for id in ["retired", "paused-there", "untouched"] {
            job(&local, id, Some("m-s"), T0, T1).await;
            enabled(&local, id, true, Some(T0)).await;
        }
        enabled(&local, "retired", false, None).await;
        enabled(&local, "untouched", false, None).await;
        let standby = Pinning::of(Some("m-s"));
        merge_database(
            &local,
            &holder_path,
            &standby,
            Authority::Definitions,
            Some("m-h"),
        )
        .await
        .unwrap();
        let (retired_next, _, payload) = row(&local, "retired").await.unwrap();
        assert!(
            !is_enabled(&local, "retired").await,
            "a model edit is not a resume"
        );
        assert_eq!(retired_next, None);
        assert!(payload.contains("p/model-x"), "the edit itself applies");
        assert!(!is_enabled(&local, "untouched").await);
        assert!(
            !is_enabled(&local, "paused-there").await,
            "the owner's pause applies"
        );
        assert!(claimed(&local, &standby).await.is_empty());
        crate::storage::close_fully(&local).await;
    }

    /// Fences `harness` on `pool`'s computer as a run that failed at `at` does.
    async fn fence(pool: &SqlitePool, harness: &str, at: i64) -> bool {
        crate::spend_guard::fence_overage(pool, &format!("harness:{harness}"), "overage", at)
            .await
            .unwrap()
    }

    async fn is_held(pool: &SqlitePool, harness: &str) -> bool {
        crate::spend_guard::hold(pool, harness, None)
            .await
            .unwrap()
            .is_some()
    }

    /// Hands the lines `standby` keeps to `holder`, which has them delivered.
    async fn deliver_lines(standby: &SqlitePool, holder: &SqlitePool) {
        for (key, text) in crate::spend_guard::waiting_notices(standby).await.unwrap() {
            crate::spend_guard::take_notice(holder, &key, &text)
                .await
                .unwrap();
            for pool in [standby, holder] {
                crate::spend_guard::notice_sent(pool, &key).await.unwrap();
            }
        }
    }

    /// The owner says "resume" to the holder after he was told of a standby's fence: the next pull
    /// lifts it, whatever the two clocks say and whatever the fenced harness asked or failed with
    /// in between. A fence he was not told of yet stays.
    #[tokio::test]
    async fn the_owners_resume_lifts_the_fences_of_a_standby_it_knew() {
        use crate::spend_guard::{record_offer, waiting_notices, Refusal};
        let dir = ScratchDir::new();
        let (holder, holder_path) = file_db(&dir.0, "holder.sqlite").await;
        let (local, _) = file_db(&dir.0, "local.sqlite").await;
        let ahead = chrono::Utc::now().timestamp_millis() + 60_000;
        assert!(fence(&local, "omo", ahead).await);
        deliver_lines(&local, &holder).await;
        assert!(crate::supervisor::owner_commands::resume(&holder)
            .await
            .unwrap());
        crate::storage::close_fully(&holder).await;

        let credit = Refusal::CreditPurchase;
        for at in 1..=4 {
            let offer = record_offer(&local, "harness:omo", credit, None, "", ahead + at);
            assert!(!offer.await.unwrap());
        }
        assert!(!fence(&local, "omo", ahead + 5).await);
        assert!(fence(&local, "later", 1).await);
        let here = Pinning::of(Some("m-s"));
        let definitions = Authority::Definitions;
        merge_database(&local, &holder_path, &here, definitions, Some("m-h"))
            .await
            .unwrap();
        assert!(!is_held(&local, "omo").await);
        assert!(is_held(&local, "later").await);
        let waiting = waiting_notices(&local).await.unwrap();
        assert_eq!(waiting.len(), 1, "{waiting:?}");
        assert!(waiting[0].0.starts_with("fence:later:"));
        crate::storage::close_fully(&local).await;
    }

    /// A harness fenced here stays fenced when this machine takes over, also when that is done
    /// again, unless the checkpoint knows a "resume" said after the fence. A "resume" said there
    /// without knowing of the fence does not lift it, and the owner, who was told of the fence
    /// before, hears that once. His next "resume" lifts it for good.
    #[tokio::test]
    async fn a_take_over_keeps_a_harness_fenced_until_a_resume_that_knew_it() {
        use crate::spend_guard::waiting_notices;
        use crate::supervisor::owner_commands::resume;
        #[derive(Clone, Copy, PartialEq, Debug)]
        enum Resume {
            None,
            Unaware,
            Aware,
        }
        for said in [Resume::None, Resume::Unaware, Resume::Aware] {
            let dir = ScratchDir::new();
            let (previous, previous_path) = file_db(&dir.0, "previous.sqlite").await;
            let (live, _) = file_db(&dir.0, "hub.sqlite").await;
            assert!(fence(&previous, "omo", 1).await);
            let (elsewhere, _) = file_db(&dir.0, "elsewhere.sqlite").await;
            let teller = if said == Resume::Aware {
                &live
            } else {
                &elsewhere
            };
            deliver_lines(&previous, teller).await;
            crate::storage::close_fully(&elsewhere).await;
            crate::storage::close_fully(&previous).await;
            if said != Resume::None {
                assert_eq!(resume(&live).await.unwrap(), said == Resume::Aware);
            }
            let here = Pinning::of(Some("m-s"));
            for _ in 0..2 {
                settle_opened(&live, Some(&previous_path), &here)
                    .await
                    .unwrap();
                assert_eq!(is_held(&live, "omo").await, said != Resume::Aware);
                let waiting = waiting_notices(&live).await.unwrap();
                let told = usize::from(said == Resume::Unaware);
                assert_eq!(waiting.len(), told, "{said:?} {waiting:?}");
            }
            assert_eq!(resume(&live).await.unwrap(), said != Resume::Aware);
            settle_opened(&live, Some(&previous_path), &here)
                .await
                .unwrap();
            assert!(!is_held(&live, "omo").await);
            assert!(waiting_notices(&live).await.unwrap().is_empty());
            crate::storage::close_fully(&live).await;
        }
    }

    /// The fence of a computer that hands the bot on goes along with its database and stands on
    /// both; a "resume" said to the one that took over lifts it on both, also when the first takes
    /// the bot back.
    #[tokio::test]
    async fn a_resume_after_a_hand_over_lifts_the_fence_on_both_computers() {
        use crate::supervisor::owner_commands::resume;
        let dir = ScratchDir::new();
        let (former, former_path) = file_db(&dir.0, "former.sqlite").await;
        assert!(fence(&former, "omo", 1).await);
        let checkpoint = copy(&former, &dir.0, "checkpoint.sqlite").await;
        crate::storage::close_fully(&former).await;
        let holder = crate::storage::connect(&checkpoint).await.unwrap();
        // A checkpoint leaves out whose it is.
        sqlx::query("DELETE FROM supervisor_computer")
            .execute(&holder)
            .await
            .unwrap();
        assert!(is_held(&holder, "omo").await);
        assert!(resume(&holder).await.unwrap());
        let back = copy(&holder, &dir.0, "back.sqlite").await;
        crate::storage::close_fully(&holder).await;
        let live = crate::storage::connect(&back).await.unwrap();
        settle_opened(&live, Some(&former_path), &Pinning::of(Some("m-h")))
            .await
            .unwrap();
        assert!(!is_held(&live, "omo").await);
        assert!(fence(&live, "omo", 1).await, "a new one is a new fence");
        assert!(is_held(&live, "omo").await);
        crate::storage::close_fully(&live).await;
    }

    /// The database of a holder on a released build, which keeps the stop but no decision.
    async fn released_holder(dir: &Path, name: &str, stopped_at: Option<&str>) -> PathBuf {
        let (holder, path) = file_db(dir, name).await;
        sqlx::query("DROP TABLE supervisor_stop_decision")
            .execute(&holder)
            .await
            .unwrap();
        if let Some(at) = stopped_at {
            sqlx::query("INSERT INTO supervisor_stop(id, stopped_at) VALUES(1, ?)")
                .bind(at)
                .execute(&holder)
                .await
                .unwrap();
        }
        crate::storage::close_fully(&holder).await;
        path
    }

    /// A holder of a build without the decision record: a standby's jobs follow its stop and its
    /// resume. A resume said here lifts the stop it knew; against another stop of that holder it
    /// does not count, and the owner is told once.
    #[tokio::test]
    async fn a_standby_follows_the_owners_stop_and_resume_on_the_holder() {
        use crate::supervisor::owner_commands::{is_stopped, resume};
        let dir = ScratchDir::new();
        let (local, _) = file_db(&dir.0, "local.sqlite").await;
        let standby = Pinning::of(Some("m-s"));
        let merge = async |holder: &Path| {
            let definitions = Authority::Definitions;
            merge_database(&local, holder, &standby, definitions, Some("m-h"))
                .await
                .unwrap()
        };
        let stop = released_holder(&dir.0, "stop.sqlite", Some(T0)).await;
        let resumed = released_holder(&dir.0, "resume.sqlite", None).await;
        // The same state again is no change, so the scheduler is not woken for it.
        for (holder, stopped) in [(&stop, true), (&resumed, false)] {
            for changed in [1, 0] {
                assert_eq!(merge(holder).await, changed);
                assert_eq!(is_stopped(&local).await.unwrap(), stopped);
            }
        }
        assert!(!resume(&local).await.unwrap());
        assert_eq!(merge(&stop).await, 0, "the resume knew that stop");
        let another = released_holder(&dir.0, "another.sqlite", Some(T1)).await;
        for changed in [1, 0] {
            assert_eq!(merge(&another).await, changed);
            assert!(is_stopped(&local).await.unwrap());
            let told = crate::spend_guard::waiting_notices(&local).await.unwrap();
            assert_eq!(told.len(), 1);
        }
        assert_eq!(merge(&resumed).await, 1);
        assert!(!is_stopped(&local).await.unwrap());
        crate::storage::close_fully(&local).await;
    }

    async fn copy(pool: &SqlitePool, dir: &Path, name: &str) -> PathBuf {
        let path = dir.join(name);
        sqlx::query("VACUUM INTO ?")
            .bind(path.to_string_lossy().into_owned())
            .execute(pool)
            .await
            .unwrap();
        path
    }

    /// A checkpoint made before the owner's last "stop" or "resume" does not undo what the standby
    /// already heard over the holder's link; one made after it brings it.
    #[tokio::test]
    async fn an_older_checkpoint_does_not_undo_a_stop_taken_over_the_link() {
        use crate::supervisor::owner_commands::{
            is_stopped, resume, stop_all, stop_state, take_holder_stop,
        };
        let dir = ScratchDir::new();
        let (local, _) = file_db(&dir.0, "local.sqlite").await;
        let (holder, _) = file_db(&dir.0, "holder.sqlite").await;
        let merge = async |checkpoint: &Path| {
            let here = Pinning::of(Some("m-s"));
            let definitions = Authority::Definitions;
            merge_database(&local, checkpoint, &here, definitions, Some("m-h"))
                .await
                .unwrap();
            is_stopped(&local).await.unwrap()
        };
        let before = copy(&holder, &dir.0, "before.sqlite").await;
        stop_all(&holder).await.unwrap();
        let stopped = stop_state(&holder).await.unwrap();
        let stop = copy(&holder, &dir.0, "stop.sqlite").await;
        assert!(resume(&holder).await.unwrap());
        let resumed = stop_state(&holder).await.unwrap();
        let resume = copy(&holder, &dir.0, "resume.sqlite").await;

        let newer = take_holder_stop(&local, &stopped).await.unwrap();
        assert_eq!(newer, None);
        assert!(merge(&before).await, "the checkpoint is older than it");
        assert!(!merge(&resume).await);
        assert!(!merge(&stop).await, "the checkpoint is older than it");
        let newer = take_holder_stop(&local, &stopped).await.unwrap();
        assert_eq!(newer, Some(resumed), "an older answer changes nothing");
        assert!(!is_stopped(&local).await.unwrap());
        crate::storage::close_fully(&holder).await;
        crate::storage::close_fully(&local).await;
    }

    /// A take-over replaces this machine's database with the last checkpoint the relay knows: the
    /// owner's last decision of the two stays, whichever has it.
    #[tokio::test]
    async fn a_take_over_keeps_the_owners_last_decision() {
        use crate::supervisor::owner_commands::{is_stopped, resume, stop_all};
        let dir = ScratchDir::new();
        let (holder, _) = file_db(&dir.0, "holder.sqlite").await;
        let mut said = vec![copy(&holder, &dir.0, "never.sqlite").await];
        stop_all(&holder).await.unwrap();
        said.push(copy(&holder, &dir.0, "stop.sqlite").await);
        resume(&holder).await.unwrap();
        said.push(copy(&holder, &dir.0, "resume.sqlite").await);
        crate::storage::close_fully(&holder).await;
        for (checkpoint, imported) in said.iter().enumerate() {
            for (heard, previous) in said.iter().enumerate() {
                let live = dir.0.join(format!("hub-{checkpoint}-{heard}.sqlite"));
                std::fs::copy(imported, &live).unwrap();
                let pool = crate::storage::connect(&live).await.unwrap();
                settle_opened(&pool, Some(previous), &Pinning::of(Some("m-s")))
                    .await
                    .unwrap();
                let last_is_stop = checkpoint.max(heard) == 1;
                assert_eq!(
                    is_stopped(&pool).await.unwrap(),
                    last_is_stop,
                    "checkpoint {checkpoint}, heard {heard}"
                );
                crate::storage::close_fully(&pool).await;
            }
        }
    }

    /// The imported checkpoint and this machine's database each have a decision that did not know
    /// the other's: the stop stays whichever has it, and a resume it wins over is told once. The
    /// times on their stops, each by its own clock, say nothing.
    #[tokio::test]
    async fn a_take_over_keeps_a_stop_said_apart_from_a_resume() {
        use crate::supervisor::owner_commands::{is_stopped, resume, stop_all};
        let dir = ScratchDir::new();
        for (nth, (stop_at, stop_is_here)) in [(T0, true), (T0, false), (T2, true), (T2, false)]
            .into_iter()
            .enumerate()
        {
            let (one, _) = file_db(&dir.0, &format!("stopped-{nth}.sqlite")).await;
            stop_all(&one).await.unwrap();
            sqlx::query("UPDATE supervisor_stop SET stopped_at = ?")
                .bind(stop_at)
                .execute(&one)
                .await
                .unwrap();
            let stopped = copy(&one, &dir.0, &format!("stop-{nth}.sqlite")).await;
            crate::storage::close_fully(&one).await;
            let (other, _) = file_db(&dir.0, &format!("resumed-{nth}.sqlite")).await;
            stop_all(&other).await.unwrap();
            resume(&other).await.unwrap();
            let resumed = copy(&other, &dir.0, &format!("resume-{nth}.sqlite")).await;
            crate::storage::close_fully(&other).await;
            let (previous, live) = if stop_is_here {
                (stopped, resumed)
            } else {
                (resumed, stopped)
            };
            let pool = crate::storage::connect(&live).await.unwrap();
            for _ in 0..2 {
                settle_opened(&pool, Some(&previous), &Pinning::of(Some("m-s")))
                    .await
                    .unwrap();
                assert!(is_stopped(&pool).await.unwrap(), "{stop_at} {stop_is_here}");
                let told = crate::spend_guard::waiting_notices(&pool).await.unwrap();
                assert_eq!(told.len(), 1);
            }
            crate::storage::close_fully(&pool).await;
        }
    }

    /// The lines this machine still has for the owner are taken along by its take-over and sent
    /// once, also when it is done again; one sent before stays sent.
    #[tokio::test]
    async fn a_take_over_keeps_the_unsent_lines_for_the_owner() {
        use crate::spend_guard::{notice_sent, send_notices, take_notice, waiting_notices};
        use crate::supervisor::owner_commands::{resume, stop_all};
        let dir = ScratchDir::new();
        let (previous, previous_path) = file_db(&dir.0, "previous.sqlite").await;
        stop_all(&previous).await.unwrap();
        for key in ["cut-job:r1", "sent-here", "sent-there", "fence:omo:m-s:1"] {
            take_notice(&previous, key, key).await.unwrap();
        }
        notice_sent(&previous, "sent-here").await.unwrap();
        crate::storage::close_fully(&previous).await;
        let (live, _) = file_db(&dir.0, "hub.sqlite").await;
        resume(&live).await.unwrap();
        take_notice(&live, "sent-there", "sent-there")
            .await
            .unwrap();
        notice_sent(&live, "sent-there").await.unwrap();

        let here = Pinning::of(Some("m-s"));
        for _ in 0..2 {
            settle_opened(&live, Some(&previous_path), &here)
                .await
                .unwrap();
            let mut waiting = waiting_notices(&live).await.unwrap();
            waiting.sort_unstable();
            assert_eq!(waiting.len(), 3, "{waiting:?}");
            assert_eq!(waiting[0].0, "cut-job:r1");
            assert_eq!(waiting[1].0, "fence:omo:m-s:1");
            assert!(waiting[2].0.starts_with("resume-overruled:"));
        }
        assert_eq!(send_notices(&live, "slack:C:U").await.unwrap(), 3);
        settle_opened(&live, Some(&previous_path), &here)
            .await
            .unwrap();
        assert!(waiting_notices(&live).await.unwrap().is_empty());
        crate::storage::close_fully(&live).await;
    }

    /// A line in the outbox of the replaced database is sent by the take-over unless its message
    /// was delivered or may have been.
    #[tokio::test]
    async fn a_take_over_sends_the_queued_lines_that_were_not_delivered() {
        use crate::spend_guard::{send_notices, tell_job_cut_short, waiting_notices};
        let dir = ScratchDir::new();
        let (previous, previous_path) = file_db(&dir.0, "previous.sqlite").await;
        for job in ["queued", "delivered", "uncertain"] {
            tell_job_cut_short(&previous, job, "r", "out of quota")
                .await
                .unwrap();
        }
        assert_eq!(send_notices(&previous, "slack:C:U").await.unwrap(), 3);
        for (column, job) in [
            ("delivered_at", "delivered"),
            ("send_uncertain_at", "uncertain"),
        ] {
            let sql = format!("UPDATE chat_outbox SET {column} = 'x' WHERE instr(text, ?) > 0");
            let ended = sqlx::query(&sql).bind(job).execute(&previous).await;
            assert_eq!(ended.unwrap().rows_affected(), 1);
        }
        crate::storage::close_fully(&previous).await;
        let (live, _) = file_db(&dir.0, "hub.sqlite").await;
        let here = Pinning::of(Some("m-s"));
        settle_opened(&live, Some(&previous_path), &here)
            .await
            .unwrap();
        let waiting = waiting_notices(&live).await.unwrap();
        assert_eq!(waiting.len(), 1, "{waiting:?}");
        assert_eq!(waiting[0].0, "cut-job:queued:r");
        assert_eq!(send_notices(&live, "slack:C:U").await.unwrap(), 1);
        settle_opened(&live, Some(&previous_path), &here)
            .await
            .unwrap();
        assert!(waiting_notices(&live).await.unwrap().is_empty());
        crate::storage::close_fully(&live).await;
    }

    /// Marks every message queued in `pool` delivered.
    async fn deliver_all(pool: &SqlitePool) {
        sqlx::query("UPDATE chat_outbox SET delivered_at = ? WHERE cancelled_at IS NULL")
            .bind(T2)
            .execute(pool)
            .await
            .unwrap();
        crate::spend_guard::send_notices(pool, "slack:C:U")
            .await
            .unwrap();
    }

    async fn queued(pool: &SqlitePool) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM chat_outbox WHERE cancelled_at IS NULL")
            .fetch_one(pool)
            .await
            .unwrap()
    }

    /// The holder is lost after it took a standby's line and before it posted it. The standby takes
    /// over from an older checkpoint and sends the line; the lost holder, back as a standby, offers
    /// the same line and it is not sent again.
    #[tokio::test]
    async fn a_line_handed_to_a_lost_holder_is_sent_by_the_take_over_once() {
        use crate::spend_guard::{send_notices, take_notice, tell_job_cut_short, waiting_notices};
        let dir = ScratchDir::new();
        let (standby, standby_path) = file_db(&dir.0, "standby.sqlite").await;
        let (lost, _) = file_db(&dir.0, "lost.sqlite").await;
        tell_job_cut_short(&standby, "digest", "r", "out of quota")
            .await
            .unwrap();
        for (key, text) in waiting_notices(&standby).await.unwrap() {
            assert!(!take_notice(&lost, &key, &text).await.unwrap());
        }
        crate::storage::close_fully(&standby).await;

        let (live, _) = file_db(&dir.0, "hub.sqlite").await;
        settle_opened(&live, Some(&standby_path), &Pinning::of(Some("m-s")))
            .await
            .unwrap();
        assert_eq!(send_notices(&live, "slack:C:U").await.unwrap(), 1);
        let offered = waiting_notices(&lost).await.unwrap();
        assert_eq!(offered.len(), 1);
        let (key, text) = &offered[0];
        assert!(!take_notice(&live, key, text).await.unwrap());
        deliver_all(&live).await;
        // The answer that says so may be lost: the next one says it again.
        for _ in 0..2 {
            assert!(take_notice(&live, key, text).await.unwrap());
            assert_eq!(send_notices(&live, "slack:C:U").await.unwrap(), 0);
        }
        assert_eq!(queued(&live).await, 1);
        crate::storage::close_fully(&live).await;
        crate::storage::close_fully(&lost).await;
    }

    /// The holder said a line is delivered and is lost; its last checkpoint still has the line in
    /// the outbox. The standby that takes over from it does not send the line again.
    #[tokio::test]
    async fn a_line_known_to_be_delivered_is_not_sent_from_an_older_checkpoint() {
        use crate::spend_guard::{notice_sent, send_notices, take_notice, waiting_notices};
        let dir = ScratchDir::new();
        let (standby, standby_path) = file_db(&dir.0, "standby.sqlite").await;
        let (live, _) = file_db(&dir.0, "hub.sqlite").await;
        for key in ["cut-job:digest:r", "fence:omo:m-s:1"] {
            take_notice(&standby, key, key).await.unwrap();
            notice_sent(&standby, key).await.unwrap();
            take_notice(&live, key, key).await.unwrap();
        }
        crate::storage::close_fully(&standby).await;
        assert_eq!(send_notices(&live, "slack:C:U").await.unwrap(), 2);
        settle_opened(&live, Some(&standby_path), &Pinning::of(Some("m-s")))
            .await
            .unwrap();
        assert_eq!(queued(&live).await, 0);
        assert!(waiting_notices(&live).await.unwrap().is_empty());
        assert_eq!(send_notices(&live, "slack:C:U").await.unwrap(), 0);
        crate::storage::close_fully(&live).await;
    }

    /// After a take-over this machine counts its decisions under its own name still, not under the
    /// one of the holder whose database it runs on.
    #[tokio::test]
    async fn a_take_over_keeps_the_name_this_computer_counts_under() {
        use crate::supervisor::owner_commands::{resume, stop_all, stop_state};
        let dir = ScratchDir::new();
        let (previous, previous_path) = file_db(&dir.0, "previous.sqlite").await;
        stop_all(&previous).await.unwrap();
        let mut expected = stop_state(&previous).await.unwrap().known;
        crate::storage::close_fully(&previous).await;
        let (live, _) = file_db(&dir.0, "hub.sqlite").await;
        stop_all(&live).await.unwrap();
        for count in expected.values_mut() {
            *count += 1;
        }
        expected.extend(stop_state(&live).await.unwrap().known);
        settle_opened(&live, Some(&previous_path), &Pinning::of(Some("m-s")))
            .await
            .unwrap();
        assert!(resume(&live).await.unwrap());
        let last = stop_state(&live).await.unwrap();
        assert_eq!((last.stopped(), last.known), (false, expected));
        crate::storage::close_fully(&live).await;
    }

    /// The relay's lease answer survives a restart of the daemon (it is in the database).
    #[tokio::test]
    async fn the_relay_lease_answer_is_kept_for_the_next_boot() {
        let pool = crate::storage::memory().await.unwrap();
        assert_eq!(relay_lease_answer(&pool).await.unwrap(), None);
        remember_relay_lease(&pool, false).await.unwrap();
        assert_eq!(relay_lease_answer(&pool).await.unwrap(), Some(false));
        remember_relay_lease(&pool, true).await.unwrap();
        assert_eq!(relay_lease_answer(&pool).await.unwrap(), Some(true));
    }

    /// Unpinned rows start a clock when first seen; it resets once none are left.
    #[test]
    fn the_unsettled_clock_reports_how_long_rows_waited() {
        let clock = UnsettledClock::default();
        let t0 = std::time::Instant::now();
        assert_eq!(clock.observe(3, t0), Some(Duration::ZERO));
        let late = clock.observe(3, t0 + UNSETTLED_GRACE).unwrap();
        assert!(unsettled_line(3, late).0, "past the grace it is a problem");
        assert!(!unsettled_line(3, Duration::from_secs(60)).0);
        assert_eq!(clock.observe(0, t0 + UNSETTLED_GRACE), None);
        assert_eq!(
            clock.observe(1, t0 + UNSETTLED_GRACE * 2),
            Some(Duration::ZERO)
        );
    }

    /// The round-3 scenario: standby Y promoted on the Pro's old checkpoint, so Y's copy pins
    /// the Pro's jobs to the Pro, while the Pro (now a standby under Y) still has them unpinned,
    /// or already wrongly pinned to Y, all from before `defined_at`. Merging Y's copy settles
    /// every one on the Pro; Y claims none, the Pro claims all; an id Y lacks goes to Y.
    #[tokio::test]
    async fn the_pros_jobs_settle_on_the_pro_from_the_holders_copy() {
        let dir = ScratchDir::new();
        let (y, y_path) = file_db(&dir.0, "y.sqlite").await;
        for index in 0..26 {
            legacy_job(&y, &format!("pro-{index}"), Some("m-pro")).await;
        }
        let (pro, _) = file_db(&dir.0, "hub.sqlite").await;
        for index in 0..24 {
            legacy_job(&pro, &format!("pro-{index}"), None).await;
        }
        legacy_job(&pro, "pro-24", Some("m-y")).await;
        legacy_job(&pro, "pro-25", Some("m-y")).await;
        legacy_job(&pro, "only-here", None).await;

        let here = Pinning::of(Some("m-pro"));
        merge_database(&pro, &y_path, &here, Authority::Definitions, Some("m-y"))
            .await
            .unwrap();
        let mine: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM scheduled_jobs WHERE machine_id = 'm-pro'")
                .fetch_one(&pro)
                .await
                .unwrap();
        assert_eq!(mine, 26);
        assert_eq!(pin(&pro, "only-here").await.as_deref(), Some("m-y"));
        assert_eq!(claimed(&pro, &here).await.len(), 26);
        assert!(claimed(&y, &Pinning::of(Some("m-y"))).await.is_empty());
        crate::storage::close_fully(&y).await;
        crate::storage::close_fully(&pro).await;
    }

    /// A merge that starts while a scheduler claim holds the write lock waits for it and then
    /// leaves the claimed run state alone: a job it does not take is not written at all, and a
    /// definition it takes keeps this machine's `next_run_at`.
    #[tokio::test]
    async fn a_merge_does_not_undo_an_interleaved_claim() {
        use crate::storage::WriteTx;
        let dir = ScratchDir::new();
        let (holder, holder_path) = file_db(&dir.0, "holder.sqlite").await;
        job(&holder, "same", Some("m-s"), T0, T0).await;
        job(&holder, "edited", Some("m-s"), T1, T0).await;
        crate::storage::close_fully(&holder).await;
        let (local, _) = file_db(&dir.0, "hub.sqlite").await;
        job(&local, "same", Some("m-s"), T0, T0).await;
        job(&local, "edited", Some("m-s"), T0, T0).await;

        let mut claim = local.begin_write().await.unwrap();
        sqlx::query("UPDATE scheduled_jobs SET next_run_at = NULL")
            .execute(&mut *claim)
            .await
            .unwrap();
        let merge = tokio::spawn({
            let (local, holder_path) = (local.clone(), holder_path.clone());
            async move {
                let standby = Pinning::of(Some("m-s"));
                merge_database(&local, &holder_path, &standby, Authority::Definitions, None).await
            }
        });
        tokio::task::yield_now().await;
        claim.commit().await.unwrap();
        assert_eq!(merge.await.unwrap().unwrap(), 1);
        assert_eq!(next(&local, "same").await, None);
        assert_eq!(
            next(&local, "edited").await,
            None,
            "the claimed run is not replayed"
        );
        crate::storage::close_fully(&local).await;
    }

    /// Closing the pool for a staged swap waits for a merge in flight: the merge holds a pooled
    /// connection, so it has finished when the close returns.
    #[tokio::test]
    async fn closing_the_pool_waits_for_a_merge() {
        let dir = ScratchDir::new();
        let (holder, holder_path) = file_db(&dir.0, "holder.sqlite").await;
        for index in 0..50 {
            job(&holder, &format!("job-{index}"), Some("m-s"), T1, T1).await;
        }
        crate::storage::close_fully(&holder).await;
        let (local, _) = file_db(&dir.0, "hub.sqlite").await;
        let merge = tokio::spawn({
            let local = local.clone();
            async move {
                let standby = Pinning::of(Some("m-s"));
                merge_database(&local, &holder_path, &standby, Authority::Definitions, None).await
            }
        });
        tokio::task::yield_now().await;
        crate::storage::close_fully(&local).await;
        assert_eq!(local.size(), 0);
        assert!(merge.is_finished(), "the close waited for the merge");
        match merge.await.unwrap() {
            Ok(merged) => assert_eq!(merged, 50),
            Err(error) => assert!(error.to_string().contains("closed"), "{error}"),
        }
    }

    #[test]
    fn a_pinned_job_is_owned_only_by_its_machine() {
        let here = Pinning::of(Some("m-a"));
        assert!(here.owns(Some("m-a")));
        assert!(!here.owns(Some("m-b")));
        assert!(!here.owns(Some(UNKNOWN_MACHINE)));
        assert!(!here.owns(None), "an unpinned row waits for the lease");
        assert!(Pinning::default().owns(None));
        assert!(here.refusal("j", Some("m-b")).is_some());
        assert!(here.refusal("j", Some(UNKNOWN_MACHINE)).is_some());
        assert!(here.refusal("j", None).is_none());
        assert!(here.refusal("j", Some("m-a")).is_none());
        assert_eq!(here.pin_for(None).as_deref(), Some("m-a"));
        assert_eq!(here.pin_for(Some(" m-b ")).as_deref(), Some("m-b"));
        assert_eq!(here.pin_for(Some("  ")).as_deref(), Some("m-a"));
        assert_eq!(Pinning::default().pin_for(None), None);
    }

    /// A former holder reopening its stale copy of the holder's jobs pins and runs none of
    /// them; they are settled only to the machine the lease names.
    #[tokio::test]
    async fn opening_settles_no_unpinned_row() {
        let dir = ScratchDir::new();
        let (pool, _) = file_db(&dir.0, "hub.sqlite").await;
        for index in 0..26 {
            job(&pool, &format!("pro-{index}"), None, T0, T0).await;
        }
        let former = Pinning::of(Some("m-s"));
        settle_opened(&pool, None, &former).await.unwrap();
        assert_eq!(pin(&pool, "pro-0").await, None);
        assert!(claimed(&pool, &former).await.is_empty());
        assert!(has_unpinned(&pool).await.unwrap());

        assert_eq!(settle_unpinned(&pool, "m-pro").await.unwrap(), 26);
        assert!(!has_unpinned(&pool).await.unwrap());
        assert!(claimed(&pool, &former).await.is_empty());
        assert_eq!(claimed(&pool, &Pinning::of(Some("m-pro"))).await.len(), 26);
        crate::storage::close_fully(&pool).await;
    }

    /// A promotion imported the holder's copy. This machine's run state, its job the holder
    /// does not know and its newer edit are kept; the holder's re-pin and deletion win; an old
    /// unpinned copy of the holder's jobs is not carried.
    #[tokio::test]
    async fn an_import_keeps_this_machines_run_state() {
        let dir = ScratchDir::new();
        let (previous, previous_path) = file_db(&dir.0, "hub.sqlite.pre-move-1").await;
        job(&previous, "mine", Some("m-a"), T0, "2026-02-01T10:00:00Z").await;
        job(&previous, "local-only", Some("m-a"), T1, T1).await;
        job(&previous, "moved", Some("m-a"), T0, T0).await;
        job(&previous, "deleted-there", Some("m-a"), T0, T0).await;
        job(&previous, "pro-legacy", None, T0, T0).await;
        sqlx::query("INSERT INTO cron_runs(id, job_id, status, started_at) VALUES('r-mine', 'mine', 'succeeded', '2026-02-01T09:00:00Z')")
            .execute(&previous)
            .await
            .unwrap();
        crate::storage::close_fully(&previous).await;

        let (imported, _) = file_db(&dir.0, "hub.sqlite").await;
        job(&imported, "mine", Some("m-a"), T0, "2026-02-01T09:00:00Z").await;
        job(&imported, "moved", Some("m-b"), T1, T1).await;
        job(&imported, "pro-legacy", Some("m-pro"), T0, T2).await;
        tombstone(&imported, "deleted-there", T1).await;

        let here = Pinning::of(Some("m-a"));
        settle_opened(&imported, Some(&previous_path), &here)
            .await
            .unwrap();
        assert_eq!(
            next(&imported, "mine").await.as_deref(),
            Some("2026-02-01T10:00:00Z"),
            "the occurrence this machine ran is not replayed"
        );
        assert!(row(&imported, "local-only").await.is_some());
        assert_eq!(pin(&imported, "moved").await.as_deref(), Some("m-b"));
        assert!(row(&imported, "deleted-there").await.is_none());
        assert_eq!(pin(&imported, "pro-legacy").await.as_deref(), Some("m-pro"));
        assert_eq!(next(&imported, "pro-legacy").await.as_deref(), Some(T2));
        let runs: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM cron_runs WHERE id = 'r-mine'")
            .fetch_one(&imported)
            .await
            .unwrap();
        assert_eq!(runs, 1, "the run history is carried");
        let attached: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM pragma_database_list WHERE name = 'other'")
                .fetch_one(&imported)
                .await
                .unwrap();
        assert_eq!(attached, 0, "no pooled connection keeps it attached");
        crate::storage::close_fully(&imported).await;
    }

    /// This machine's deletion wins over a copy defined before it, never over one recreated
    /// after it.
    #[tokio::test]
    async fn a_deletion_wins_only_over_an_older_definition() {
        let dir = ScratchDir::new();
        let (previous, previous_path) = file_db(&dir.0, "hub.sqlite.pre-move-1").await;
        tombstone(&previous, "gone", T1).await;
        tombstone(&previous, "recreated", T1).await;
        crate::storage::close_fully(&previous).await;
        let (imported, _) = file_db(&dir.0, "hub.sqlite").await;
        job(&imported, "gone", Some("m-s"), T0, T0).await;
        job(&imported, "recreated", Some("m-s"), T2, T2).await;

        settle_opened(&imported, Some(&previous_path), &Pinning::of(Some("m-s")))
            .await
            .unwrap();
        assert!(row(&imported, "gone").await.is_none());
        assert!(row(&imported, "recreated").await.is_some());
        crate::storage::close_fully(&imported).await;
    }

    /// A standby merging the holder's checkpoint: a job created or re-pinned for it arrives,
    /// one re-pinned away stops here, the holder's edit and deletion apply, an older holder
    /// copy changes nothing, and this machine keeps its run state.
    #[tokio::test]
    async fn a_standby_takes_the_holders_definitions_and_keeps_its_run_state() {
        let dir = ScratchDir::new();
        let (holder, holder_path) = file_db(&dir.0, "holder.sqlite").await;
        job(&holder, "created-for-me", Some("m-s"), T1, T2).await;
        job(&holder, "re-pinned-to-me", Some("m-s"), T1, T2).await;
        job(&holder, "re-pinned-away", Some("m-x"), T1, T2).await;
        job(&holder, "edited", Some("m-s"), T1, T2).await;
        job(&holder, "stale-there", Some("m-s"), T0, T0).await;
        job(&holder, "legacy-there", None, T1, T2).await;
        sqlx::query(
            "UPDATE scheduled_jobs SET payload_json = '{\"prompt\":\"new\"}' WHERE id = 'edited'",
        )
        .execute(&holder)
        .await
        .unwrap();
        tombstone(&holder, "deleted-there", T1).await;
        crate::storage::close_fully(&holder).await;

        let (local, _) = file_db(&dir.0, "hub.sqlite").await;
        job(&local, "re-pinned-to-me", Some("m-h"), T0, T0).await;
        job(
            &local,
            "re-pinned-away",
            Some("m-s"),
            T0,
            "2026-01-05T00:00:00Z",
        )
        .await;
        job(&local, "edited", Some("m-s"), T0, "2026-01-05T00:00:00Z").await;
        job(
            &local,
            "stale-there",
            Some("m-s"),
            T1,
            "2026-01-06T00:00:00Z",
        )
        .await;
        job(&local, "deleted-there", Some("m-s"), T0, T0).await;
        sqlx::query("UPDATE scheduled_jobs SET payload_json = '{\"prompt\":\"old\",\"last_status\":\"succeeded\"}' WHERE id = 'edited'")
            .execute(&local)
            .await
            .unwrap();

        let standby = Pinning::of(Some("m-s"));
        merge_database(
            &local,
            &holder_path,
            &standby,
            Authority::Definitions,
            Some("m-h"),
        )
        .await
        .unwrap();
        assert_eq!(pin(&local, "created-for-me").await.as_deref(), Some("m-s"));
        assert_eq!(
            row(&local, "re-pinned-to-me").await.unwrap().0.as_deref(),
            Some(T2),
            "a job new to this machine starts on the holder's schedule"
        );
        assert_eq!(pin(&local, "re-pinned-away").await.as_deref(), Some("m-x"));
        let (next_edited, _, payload) = row(&local, "edited").await.unwrap();
        assert_eq!(next_edited.as_deref(), Some("2026-01-05T00:00:00Z"));
        let payload: Value = serde_json::from_str(&payload).unwrap();
        assert_eq!(payload["prompt"], "new");
        assert_eq!(payload["last_status"], "succeeded");
        assert_eq!(
            next(&local, "stale-there").await.as_deref(),
            Some("2026-01-06T00:00:00Z")
        );
        assert!(row(&local, "deleted-there").await.is_none());
        assert_eq!(pin(&local, "legacy-there").await.as_deref(), Some("m-h"));
        assert_eq!(
            claimed(&local, &standby).await,
            ["created-for-me", "edited", "re-pinned-to-me", "stale-there"]
        );
        crate::storage::close_fully(&local).await;
    }
}
