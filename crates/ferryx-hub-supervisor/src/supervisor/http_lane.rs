//! `POST /api/agent/lanes`: a tracker delegation is a goal of the installation's owner.
use std::path::{Path, PathBuf};

use sqlx::SqlitePool;

use super::admission::{self, AdmissionError, OperationClass, SubmitOutcome, SubmitWork};
use super::app_work::requirement_spec;
use super::system_work::{cron_project, SYSTEM_TURNS};
use super::SupervisorRuntime;
use crate::lanes::signals::{check_signals, parse_signals, DoneSignal};

/// Admits one goal with its queued lane for the installation's owner, links the brief file and
/// binds the requester's thread, and returns the lane key. The error is the conflict message;
/// nothing is written when a check, the brief, the thread or the owner is refused.
pub async fn admit_http_lane(
    pool: &SqlitePool,
    key_base: &str,
    title: &str,
    brief: &str,
    cwd: &str,
    done: &str,
    thread: Option<&str>,
) -> Result<String, String> {
    let signals = parse_signals(done).map_err(|error| error.to_string())?;
    if signals
        .iter()
        .all(|signal| matches!(signal, DoneSignal::File { .. }))
    {
        return Err("needs a verifiable done check".into());
    }
    // Every check is admitted on its own: a worker-creatable marker next to a real command is
    // still a check the worker can satisfy itself.
    for signal in &signals {
        crate::lanes::checks::admit_check(signal).map_err(|reason| {
            format!(
                "done check refused: {reason}. {}",
                crate::lanes::checks::CHECK_SYNTAX
            )
        })?;
    }
    let lower = brief.to_ascii_lowercase();
    if !lower.contains("source:") || !lower.contains("owner request:") {
        return Err(
            "brief must contain the owner's original request and source message reference".into(),
        );
    }
    let thread = thread
        .filter(|value| crate::lanes::threads::parse_ref(value).is_some())
        .ok_or("lane requires a valid thread binding")?;
    for signal in &signals {
        if matches!(signal, DoneSignal::Command { .. }) {
            let results = check_signals(std::slice::from_ref(signal), Path::new(cwd)).await;
            if let Some(passed) = results.first().filter(|result| result.passed) {
                return Err(format!(
                    "command done check already passes at open: {}",
                    passed.detail
                ));
            }
        }
    }
    let owner = admission::installation_owner(pool)
        .await
        .map_err(|error| match error {
            AdmissionError::Unauthorized(why) => format!("NO_SUPERVISOR_OWNER: {why}"),
            error => error.to_string(),
        })?;

    let request_id = format!("http-lane:{key_base}-{}", uuid::Uuid::new_v4());
    let mut actor = SYSTEM_TURNS.actor(&owner, &request_id, brief);
    // The authenticated caller named the directory; its project is the one that holds it.
    actor.choices.cwd = Some(cwd.to_owned());
    if let Some((project_id, host_id)) = cron_project(pool, cwd)
        .await
        .map_err(|error| error.to_string())?
    {
        actor.choices.project_id = Some(project_id);
        actor.choices.host_id = Some(host_id);
    }
    let count = signals.len();
    let work = SubmitWork {
        project_id: None,
        host_id: None,
        kind: None,
        title: title.to_owned(),
        instruction: title.to_owned(),
        requirements: signals
            .iter()
            .enumerate()
            .map(|(index, signal)| {
                let text = format!("Done check {} of {count} passes", index + 1);
                requirement_spec(index, &text, signal)
            })
            .collect(),
        cwd: None,
        operations: OperationClass::BASELINE.to_vec(),
        turn_limit: None,
    };
    let outcome = admission::submit_hub_work(
        pool,
        &SupervisorRuntime::current(),
        &actor,
        &work,
        uuid::Uuid::new_v4(),
        None,
    )
    .await
    .map_err(|error| error.to_string())?;
    let lane_key = match outcome {
        SubmitOutcome::Admitted(work) | SubmitOutcome::AwaitingOwner(work) => work.receipt.lane_key,
        SubmitOutcome::NeedsChoice { detail, .. } => return Err(detail),
        SubmitOutcome::Conversational { reason } => return Err(reason),
    };

    let brief_dir = crate::hub_env::var("OMON_TRACKER_BRIEF_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| std::env::temp_dir().join("ferryx-tracker-briefs"));
    let brief_path = brief_dir.join(format!("{lane_key}.md"));
    // The goal is admitted: from here a failure is logged, as an error would have the caller
    // submit it a second time.
    let mut written = tokio::fs::create_dir_all(&brief_dir).await;
    if written.is_ok() {
        written = tokio::fs::write(&brief_path, brief).await;
    }
    let brief_path = match written {
        Ok(()) => Some(brief_path.to_string_lossy().into_owned()),
        Err(error) => {
            tracing::warn!(%error, %lane_key, "the lane's brief file was not written");
            None
        }
    };
    let linked = sqlx::query(
        "UPDATE lanes SET brief_path = COALESCE(?, brief_path), thread_channel_id = ? WHERE key = ?",
    )
    .bind(brief_path)
    .bind(thread)
    .bind(&lane_key)
    .execute(pool)
    .await;
    if let Err(error) = linked {
        tracing::warn!(%error, %lane_key, "the lane's brief and thread were not linked");
    }
    Ok(lane_key)
}

#[cfg(test)]
mod tests {
    use super::*;

    const BRIEF: &str = "Owner request: import it\nSource: slack:C1:1.1";
    const DONE: &str = "merged acme/app#12";

    async fn count(pool: &SqlitePool, sql: &str) -> i64 {
        sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
    }

    async fn assert_nothing_admitted(pool: &SqlitePool) {
        assert_eq!(count(pool, "SELECT COUNT(*) FROM lanes").await, 0);
        assert_eq!(
            count(pool, "SELECT COUNT(*) FROM supervisor_goals").await,
            0
        );
    }

    async fn owned_pool() -> SqlitePool {
        let pool = crate::storage::memory().await.unwrap();
        crate::supervisor::provision_owner(&pool, "qa-owner", "qa", "qa:qa", "local", "/work/.git")
            .await
            .unwrap();
        pool
    }

    #[tokio::test]
    async fn a_delegation_admits_one_queued_goal_with_its_checks_and_thread() {
        let pool = owned_pool().await;
        let thread = "slack:C1:1.1";

        let key = admit_http_lane(&pool, "agt-7", "Import", BRIEF, "/work", DONE, Some(thread))
            .await
            .unwrap();

        let (status, done, bound): (String, String, String) = sqlx::query_as(
            "SELECT status, done_signals, thread_channel_id FROM lanes WHERE key = ?",
        )
        .bind(&key)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!((status.as_str(), bound.as_str()), ("queued", thread));
        assert!(done.contains("acme/app"), "{done}");
        assert_eq!(count(&pool, "SELECT COUNT(*) FROM lanes").await, 1);
        assert_eq!(
            count(&pool, "SELECT COUNT(*) FROM supervisor_goals").await,
            1
        );
    }

    #[tokio::test]
    async fn a_failed_thread_link_still_returns_the_admitted_lane() {
        let pool = owned_pool().await;
        sqlx::query(
            "CREATE TRIGGER refuse_link BEFORE UPDATE OF thread_channel_id ON lanes
             BEGIN SELECT RAISE(ABORT, 'refused'); END",
        )
        .execute(&pool)
        .await
        .unwrap();

        let key = admit_http_lane(
            &pool,
            "lane",
            "Import",
            BRIEF,
            "/work",
            DONE,
            Some("slack:C1:1.1"),
        )
        .await
        .unwrap();

        let admitted: String = sqlx::query_scalar("SELECT lane_key FROM supervisor_goals")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(key, admitted);
    }

    #[tokio::test]
    async fn an_invalid_thread_admits_nothing() {
        let pool = owned_pool().await;

        let error = admit_http_lane(
            &pool,
            "lane",
            "Import",
            BRIEF,
            "/work",
            DONE,
            Some("not-a-ref"),
        )
        .await
        .unwrap_err();

        assert!(error.contains("thread binding"), "{error}");
        assert_nothing_admitted(&pool).await;
    }

    #[tokio::test]
    async fn an_installation_without_an_owner_admits_nothing() {
        let pool = crate::storage::memory().await.unwrap();

        let error = admit_http_lane(
            &pool,
            "lane",
            "Import",
            BRIEF,
            "/work",
            DONE,
            Some("slack:C1:1.1"),
        )
        .await
        .unwrap_err();

        assert!(error.starts_with("NO_SUPERVISOR_OWNER: "), "{error}");
        assert_nothing_admitted(&pool).await;
    }
}
