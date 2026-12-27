use ferryx_hub_engine::cron_pin::*;
use serde_json::Value;
use sqlx::SqlitePool;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;

struct ScratchDir(PathBuf);

impl ScratchDir {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("ferryx-cron-pin-{}", uuid::Uuid::new_v4()));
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
    (
        ferryx_hub_core::storage::connect(&path).await.unwrap(),
        path,
    )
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
    sqlx::query_as("SELECT next_run_at, machine_id, payload_json FROM scheduled_jobs WHERE id = ?")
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
    let mut ids: Vec<String> = ferryx_hub_engine::schedule::claim_due_as(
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
    ferryx_hub_core::storage::close_fully(&previous).await;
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
    ferryx_hub_core::storage::close_fully(&imported).await;

    // A standby's pull: the holder's model edit of its stale copy, and an owner pause.
    let (holder, holder_path) = file_db(&dir.0, "holder.sqlite").await;
    for id in ["retired", "paused-there", "untouched"] {
        job(&holder, id, Some("m-s"), T0, T0).await;
        enabled(&holder, id, true, Some(T0)).await;
    }
    ferryx_hub_engine::cron_exec::set_model_override(&holder, "retired", Some("p/model-x"))
        .await
        .unwrap();
    enabled(&holder, "paused-there", false, Some(T2)).await;
    sqlx::query("UPDATE scheduled_jobs SET defined_at = ? WHERE id = 'paused-there'")
        .bind(T2)
        .execute(&holder)
        .await
        .unwrap();
    ferryx_hub_core::storage::close_fully(&holder).await;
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
    ferryx_hub_core::storage::close_fully(&local).await;
}

/// Fences `harness` on `pool`'s computer as a run that failed at `at` does.
async fn fence(pool: &SqlitePool, harness: &str, at: i64) -> bool {
    ferryx_hub_engine::spend_guard::fence_overage(
        pool,
        &format!("harness:{harness}"),
        "overage",
        at,
    )
    .await
    .unwrap()
}

async fn is_held(pool: &SqlitePool, harness: &str) -> bool {
    ferryx_hub_engine::spend_guard::hold(pool, harness, None)
        .await
        .unwrap()
        .is_some()
}

/// Hands the lines `standby` keeps to `holder`, which has them delivered.
async fn deliver_lines(standby: &SqlitePool, holder: &SqlitePool) {
    for (key, text) in ferryx_hub_engine::spend_guard::waiting_notices(standby)
        .await
        .unwrap()
    {
        ferryx_hub_engine::spend_guard::take_notice(holder, &key, &text)
            .await
            .unwrap();
        for pool in [standby, holder] {
            ferryx_hub_engine::spend_guard::notice_sent(pool, &key)
                .await
                .unwrap();
        }
    }
}

/// The owner says "resume" to the holder after he was told of a standby's fence: the next pull
/// lifts it, whatever the two clocks say and whatever the fenced harness asked or failed with
/// in between. A fence he was not told of yet stays.
#[tokio::test]
async fn the_owners_resume_lifts_the_fences_of_a_standby_it_knew() {
    use ferryx_hub_engine::spend_guard::{record_offer, waiting_notices, Refusal};
    let dir = ScratchDir::new();
    let (holder, holder_path) = file_db(&dir.0, "holder.sqlite").await;
    let (local, _) = file_db(&dir.0, "local.sqlite").await;
    let ahead = chrono::Utc::now().timestamp_millis() + 60_000;
    assert!(fence(&local, "omo", ahead).await);
    deliver_lines(&local, &holder).await;
    assert!(
        ferryx_hub_engine::supervisor::owner_commands::resume(&holder)
            .await
            .unwrap()
    );
    ferryx_hub_core::storage::close_fully(&holder).await;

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
    ferryx_hub_core::storage::close_fully(&local).await;
}

/// A harness fenced here stays fenced when this machine takes over, also when that is done
/// again, unless the checkpoint knows a "resume" said after the fence. A "resume" said there
/// without knowing of the fence does not lift it, and the owner, who was told of the fence
/// before, hears that once. His next "resume" lifts it for good.
#[tokio::test]
async fn a_take_over_keeps_a_harness_fenced_until_a_resume_that_knew_it() {
    use ferryx_hub_engine::spend_guard::waiting_notices;
    use ferryx_hub_engine::supervisor::owner_commands::resume;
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
        ferryx_hub_core::storage::close_fully(&elsewhere).await;
        ferryx_hub_core::storage::close_fully(&previous).await;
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
        ferryx_hub_core::storage::close_fully(&live).await;
    }
}

/// The fence of a computer that hands the bot on goes along with its database and stands on
/// both; a "resume" said to the one that took over lifts it on both, also when the first takes
/// the bot back.
#[tokio::test]
async fn a_resume_after_a_hand_over_lifts_the_fence_on_both_computers() {
    use ferryx_hub_engine::supervisor::owner_commands::resume;
    let dir = ScratchDir::new();
    let (former, former_path) = file_db(&dir.0, "former.sqlite").await;
    assert!(fence(&former, "omo", 1).await);
    let checkpoint = copy(&former, &dir.0, "checkpoint.sqlite").await;
    ferryx_hub_core::storage::close_fully(&former).await;
    let holder = ferryx_hub_core::storage::connect(&checkpoint)
        .await
        .unwrap();
    // A checkpoint leaves out whose it is.
    sqlx::query("DELETE FROM supervisor_computer")
        .execute(&holder)
        .await
        .unwrap();
    assert!(is_held(&holder, "omo").await);
    assert!(resume(&holder).await.unwrap());
    let back = copy(&holder, &dir.0, "back.sqlite").await;
    ferryx_hub_core::storage::close_fully(&holder).await;
    let live = ferryx_hub_core::storage::connect(&back).await.unwrap();
    settle_opened(&live, Some(&former_path), &Pinning::of(Some("m-h")))
        .await
        .unwrap();
    assert!(!is_held(&live, "omo").await);
    assert!(fence(&live, "omo", 1).await, "a new one is a new fence");
    assert!(is_held(&live, "omo").await);
    ferryx_hub_core::storage::close_fully(&live).await;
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
    ferryx_hub_core::storage::close_fully(&holder).await;
    path
}

/// A holder of a build without the decision record: a standby's jobs follow its stop and its
/// resume. A resume said here lifts the stop it knew; against another stop of that holder it
/// does not count, and the owner is told once.
#[tokio::test]
async fn a_standby_follows_the_owners_stop_and_resume_on_the_holder() {
    use ferryx_hub_engine::supervisor::owner_commands::{is_stopped, resume};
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
        let told = ferryx_hub_engine::spend_guard::waiting_notices(&local)
            .await
            .unwrap();
        assert_eq!(told.len(), 1);
    }
    assert_eq!(merge(&resumed).await, 1);
    assert!(!is_stopped(&local).await.unwrap());
    ferryx_hub_core::storage::close_fully(&local).await;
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
    use ferryx_hub_engine::supervisor::owner_commands::{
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
    ferryx_hub_core::storage::close_fully(&holder).await;
    ferryx_hub_core::storage::close_fully(&local).await;
}

/// A take-over replaces this machine's database with the last checkpoint the relay knows: the
/// owner's last decision of the two stays, whichever has it.
#[tokio::test]
async fn a_take_over_keeps_the_owners_last_decision() {
    use ferryx_hub_engine::supervisor::owner_commands::{is_stopped, resume, stop_all};
    let dir = ScratchDir::new();
    let (holder, _) = file_db(&dir.0, "holder.sqlite").await;
    let mut said = vec![copy(&holder, &dir.0, "never.sqlite").await];
    stop_all(&holder).await.unwrap();
    said.push(copy(&holder, &dir.0, "stop.sqlite").await);
    resume(&holder).await.unwrap();
    said.push(copy(&holder, &dir.0, "resume.sqlite").await);
    ferryx_hub_core::storage::close_fully(&holder).await;
    for (checkpoint, imported) in said.iter().enumerate() {
        for (heard, previous) in said.iter().enumerate() {
            let live = dir.0.join(format!("hub-{checkpoint}-{heard}.sqlite"));
            std::fs::copy(imported, &live).unwrap();
            let pool = ferryx_hub_core::storage::connect(&live).await.unwrap();
            settle_opened(&pool, Some(previous), &Pinning::of(Some("m-s")))
                .await
                .unwrap();
            let last_is_stop = checkpoint.max(heard) == 1;
            assert_eq!(
                is_stopped(&pool).await.unwrap(),
                last_is_stop,
                "checkpoint {checkpoint}, heard {heard}"
            );
            ferryx_hub_core::storage::close_fully(&pool).await;
        }
    }
}

/// The imported checkpoint and this machine's database each have a decision that did not know
/// the other's: the stop stays whichever has it, and a resume it wins over is told once. The
/// times on their stops, each by its own clock, say nothing.
#[tokio::test]
async fn a_take_over_keeps_a_stop_said_apart_from_a_resume() {
    use ferryx_hub_engine::supervisor::owner_commands::{is_stopped, resume, stop_all};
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
        ferryx_hub_core::storage::close_fully(&one).await;
        let (other, _) = file_db(&dir.0, &format!("resumed-{nth}.sqlite")).await;
        stop_all(&other).await.unwrap();
        resume(&other).await.unwrap();
        let resumed = copy(&other, &dir.0, &format!("resume-{nth}.sqlite")).await;
        ferryx_hub_core::storage::close_fully(&other).await;
        let (previous, live) = if stop_is_here {
            (stopped, resumed)
        } else {
            (resumed, stopped)
        };
        let pool = ferryx_hub_core::storage::connect(&live).await.unwrap();
        for _ in 0..2 {
            settle_opened(&pool, Some(&previous), &Pinning::of(Some("m-s")))
                .await
                .unwrap();
            assert!(is_stopped(&pool).await.unwrap(), "{stop_at} {stop_is_here}");
            let told = ferryx_hub_engine::spend_guard::waiting_notices(&pool)
                .await
                .unwrap();
            assert_eq!(told.len(), 1);
        }
        ferryx_hub_core::storage::close_fully(&pool).await;
    }
}

/// The lines this machine still has for the owner are taken along by its take-over and sent
/// once, also when it is done again; one sent before stays sent.
#[tokio::test]
async fn a_take_over_keeps_the_unsent_lines_for_the_owner() {
    use ferryx_hub_engine::spend_guard::{notice_sent, send_notices, take_notice, waiting_notices};
    use ferryx_hub_engine::supervisor::owner_commands::{resume, stop_all};
    let dir = ScratchDir::new();
    let (previous, previous_path) = file_db(&dir.0, "previous.sqlite").await;
    stop_all(&previous).await.unwrap();
    for key in ["cut-job:r1", "sent-here", "sent-there", "fence:omo:m-s:1"] {
        take_notice(&previous, key, key).await.unwrap();
    }
    notice_sent(&previous, "sent-here").await.unwrap();
    ferryx_hub_core::storage::close_fully(&previous).await;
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
    ferryx_hub_core::storage::close_fully(&live).await;
}

/// A line in the outbox of the replaced database is sent by the take-over unless its message
/// was delivered or may have been.
#[tokio::test]
async fn a_take_over_sends_the_queued_lines_that_were_not_delivered() {
    use ferryx_hub_engine::spend_guard::{send_notices, tell_job_cut_short, waiting_notices};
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
    ferryx_hub_core::storage::close_fully(&previous).await;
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
    ferryx_hub_core::storage::close_fully(&live).await;
}

/// Marks every message queued in `pool` delivered.
async fn deliver_all(pool: &SqlitePool) {
    sqlx::query("UPDATE chat_outbox SET delivered_at = ? WHERE cancelled_at IS NULL")
        .bind(T2)
        .execute(pool)
        .await
        .unwrap();
    ferryx_hub_engine::spend_guard::send_notices(pool, "slack:C:U")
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
    use ferryx_hub_engine::spend_guard::{
        send_notices, take_notice, tell_job_cut_short, waiting_notices,
    };
    let dir = ScratchDir::new();
    let (standby, standby_path) = file_db(&dir.0, "standby.sqlite").await;
    let (lost, _) = file_db(&dir.0, "lost.sqlite").await;
    tell_job_cut_short(&standby, "digest", "r", "out of quota")
        .await
        .unwrap();
    for (key, text) in waiting_notices(&standby).await.unwrap() {
        assert!(!take_notice(&lost, &key, &text).await.unwrap());
    }
    ferryx_hub_core::storage::close_fully(&standby).await;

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
    ferryx_hub_core::storage::close_fully(&live).await;
    ferryx_hub_core::storage::close_fully(&lost).await;
}

/// The holder said a line is delivered and is lost; its last checkpoint still has the line in
/// the outbox. The standby that takes over from it does not send the line again.
#[tokio::test]
async fn a_line_known_to_be_delivered_is_not_sent_from_an_older_checkpoint() {
    use ferryx_hub_engine::spend_guard::{notice_sent, send_notices, take_notice, waiting_notices};
    let dir = ScratchDir::new();
    let (standby, standby_path) = file_db(&dir.0, "standby.sqlite").await;
    let (live, _) = file_db(&dir.0, "hub.sqlite").await;
    for key in ["cut-job:digest:r", "fence:omo:m-s:1"] {
        take_notice(&standby, key, key).await.unwrap();
        notice_sent(&standby, key).await.unwrap();
        take_notice(&live, key, key).await.unwrap();
    }
    ferryx_hub_core::storage::close_fully(&standby).await;
    assert_eq!(send_notices(&live, "slack:C:U").await.unwrap(), 2);
    settle_opened(&live, Some(&standby_path), &Pinning::of(Some("m-s")))
        .await
        .unwrap();
    assert_eq!(queued(&live).await, 0);
    assert!(waiting_notices(&live).await.unwrap().is_empty());
    assert_eq!(send_notices(&live, "slack:C:U").await.unwrap(), 0);
    ferryx_hub_core::storage::close_fully(&live).await;
}

/// After a take-over this machine counts its decisions under its own name still, not under the
/// one of the holder whose database it runs on.
#[tokio::test]
async fn a_take_over_keeps_the_name_this_computer_counts_under() {
    use ferryx_hub_engine::supervisor::owner_commands::{resume, stop_all, stop_state};
    let dir = ScratchDir::new();
    let (previous, previous_path) = file_db(&dir.0, "previous.sqlite").await;
    stop_all(&previous).await.unwrap();
    let mut expected = stop_state(&previous).await.unwrap().known;
    ferryx_hub_core::storage::close_fully(&previous).await;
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
    ferryx_hub_core::storage::close_fully(&live).await;
}

/// The relay's lease answer survives a restart of the daemon (it is in the database).
#[tokio::test]
async fn the_relay_lease_answer_is_kept_for_the_next_boot() {
    let pool = ferryx_hub_core::storage::memory().await.unwrap();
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
    ferryx_hub_core::storage::close_fully(&y).await;
    ferryx_hub_core::storage::close_fully(&pro).await;
}

/// A merge that starts while a scheduler claim holds the write lock waits for it and then
/// leaves the claimed run state alone: a job it does not take is not written at all, and a
/// definition it takes keeps this machine's `next_run_at`.
#[tokio::test]
async fn a_merge_does_not_undo_an_interleaved_claim() {
    use ferryx_hub_core::storage::WriteTx;
    let dir = ScratchDir::new();
    let (holder, holder_path) = file_db(&dir.0, "holder.sqlite").await;
    job(&holder, "same", Some("m-s"), T0, T0).await;
    job(&holder, "edited", Some("m-s"), T1, T0).await;
    ferryx_hub_core::storage::close_fully(&holder).await;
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
    ferryx_hub_core::storage::close_fully(&local).await;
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
    ferryx_hub_core::storage::close_fully(&holder).await;
    let (local, _) = file_db(&dir.0, "hub.sqlite").await;
    let merge = tokio::spawn({
        let local = local.clone();
        async move {
            let standby = Pinning::of(Some("m-s"));
            merge_database(&local, &holder_path, &standby, Authority::Definitions, None).await
        }
    });
    tokio::task::yield_now().await;
    ferryx_hub_core::storage::close_fully(&local).await;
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
    ferryx_hub_core::storage::close_fully(&pool).await;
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
    ferryx_hub_core::storage::close_fully(&previous).await;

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
    ferryx_hub_core::storage::close_fully(&imported).await;
}

/// This machine's deletion wins over a copy defined before it, never over one recreated
/// after it.
#[tokio::test]
async fn a_deletion_wins_only_over_an_older_definition() {
    let dir = ScratchDir::new();
    let (previous, previous_path) = file_db(&dir.0, "hub.sqlite.pre-move-1").await;
    tombstone(&previous, "gone", T1).await;
    tombstone(&previous, "recreated", T1).await;
    ferryx_hub_core::storage::close_fully(&previous).await;
    let (imported, _) = file_db(&dir.0, "hub.sqlite").await;
    job(&imported, "gone", Some("m-s"), T0, T0).await;
    job(&imported, "recreated", Some("m-s"), T2, T2).await;

    settle_opened(&imported, Some(&previous_path), &Pinning::of(Some("m-s")))
        .await
        .unwrap();
    assert!(row(&imported, "gone").await.is_none());
    assert!(row(&imported, "recreated").await.is_some());
    ferryx_hub_core::storage::close_fully(&imported).await;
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
    ferryx_hub_core::storage::close_fully(&holder).await;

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
    ferryx_hub_core::storage::close_fully(&local).await;
}
