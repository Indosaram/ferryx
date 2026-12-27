//! omo-gateway's lane owner replies (lanes/slack_threads.rs intercept_owner_reply,
//! storage/lanes.rs record_owner_reply, runner.rs apply_owner_replies): when the owner
//! replies in the Slack thread of a closed, failed or verified-done lane, the reply is
//! consumed before chat routing, the lane is reopened, and the text goes to its pane.
//! A reply that cannot be applied stays recorded with its error and the lead is told once.
//!
//! A lane the supervisor owns ([`crate::supervisor::supervisor_owns_lane`], e.g. an adopted
//! legacy lane) is never reopened or sent to here: its work continues in the supervisor goal,
//! so the owner's reply is left to normal routing, the one conversation, instead of reaching
//! the legacy pane as a second worker or being swallowed into the fenced lane's history.
//!
//! A lane that is legacy history ([`super::runner::legacy_history`]: legacy origin and not
//! adopted) is never reopened or sent to either: the legacy intake that ran it is gone. The reply
//! is consumed, recorded `refused` with a `LEGACY_LANE_HISTORICAL` error, and the owner is told
//! once, through the lane-event delivery, to adopt the lane or submit the work anew.
use sqlx::SqlitePool;

use super::state::reopen_unless_supervised;
use crate::agent_control::{AgentControl, AgentOp};
use crate::error::Result;
use crate::storage::now_rfc3339;

pub struct OwnerReply<'a> {
    pub channel: &'a str,
    pub thread_ts: &'a str,
    pub author: &'a str,
    pub owner: &'a str,
    pub message_id: &'a str,
    pub text: &'a str,
}

/// True when the message was an owner reply to a finished lane and has been consumed
/// (including a redelivered duplicate). False leaves the message to normal routing.
/// A lane the supervisor owns is skipped, also when it was adopted during this call.
pub async fn intercept(
    pool: &SqlitePool,
    control: &dyn AgentControl,
    reply: &OwnerReply<'_>,
) -> Result<bool> {
    let text = reply.text.trim();
    if reply.owner.is_empty()
        || reply.author != reply.owner
        || text.is_empty()
        || text.eq_ignore_ascii_case("/stop")
        || reply.message_id.is_empty()
    {
        return Ok(false);
    }
    // A redelivered reply was consumed the first time, whatever the lane is doing now.
    let seen: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM lane_owner_replies WHERE message_id = ?)")
            .bind(reply.message_id)
            .fetch_one(pool)
            .await?;
    if seen {
        return Ok(true);
    }
    let thread = super::threads::thread_ref(reply.channel, reply.thread_ts);
    let lane: Option<(String, String, Option<String>, String)> = sqlx::query_as(
        "SELECT key, status, omo_thread_id, lead_session_key FROM lanes WHERE thread_channel_id = ?
         AND (status IN ('closed', 'failed', 'verified_done')
              OR EXISTS(SELECT 1 FROM lane_owner_replies r WHERE r.lane_key = lanes.key AND r.state = 'pending'))
         AND NOT EXISTS(SELECT 1 FROM supervisor_goals g WHERE g.lane_key = lanes.key)
         AND NOT EXISTS(SELECT 1 FROM supervisor_requests q WHERE q.source_message_id = ? || lanes.key)
         LIMIT 1",
    )
    .bind(&thread)
    .bind(crate::supervisor::ADOPT_MESSAGE_PREFIX)
    .fetch_optional(pool)
    .await?;
    let Some((key, status, pane, lead)) = lane else {
        return Ok(false);
    };
    if super::runner::legacy_history(pool, &key).await? {
        return refuse_historical(pool, reply, &key, &lead, text).await;
    }
    let inserted = sqlx::query(
        "INSERT OR IGNORE INTO lane_owner_replies(message_id, lane_key, author_id, text, created_at) VALUES (?, ?, ?, ?, ?)",
    )
    .bind(reply.message_id)
    .bind(&key)
    .bind(reply.author)
    .bind(text)
    .bind(now_rfc3339())
    .execute(pool)
    .await?;
    if inserted.rows_affected() == 0 {
        return Ok(true);
    }
    match apply(
        pool,
        control,
        &key,
        &status,
        pane.as_deref(),
        reply.message_id,
        text,
    )
    .await
    {
        Ok(true) => {
            sqlx::query("UPDATE lane_owner_replies SET state = 'applied', error = NULL WHERE message_id = ?")
                .bind(reply.message_id)
                .execute(pool)
                .await?;
        }
        Ok(false) => {
            // Adopted after the lookup: nothing was reopened or sent. Forget the claim so the
            // reply, and a redelivery of it, takes normal routing.
            sqlx::query("DELETE FROM lane_owner_replies WHERE message_id = ?")
                .bind(reply.message_id)
                .execute(pool)
                .await?;
            return Ok(false);
        }
        Err(error) => {
            tracing::warn!(%key, %error, "owner reply remains pending");
            sqlx::query("UPDATE lane_owner_replies SET error = ? WHERE message_id = ?")
                .bind(error.to_string())
                .bind(reply.message_id)
                .execute(pool)
                .await?;
            let body: String = format!("owner reply to {key} could not be applied: {error}")
                .chars()
                .take(2000)
                .collect();
            let now = now_rfc3339();
            sqlx::query(
                "INSERT INTO lane_events(lane_key, lead_session_key, kind, body, created_at, release_at) VALUES(?,?,'owner_reply_failed',?,?,?)",
            )
            .bind(&key)
            .bind(&lead)
            .bind(body)
            .bind(&now)
            .bind(&now)
            .execute(pool)
            .await?;
        }
    }
    Ok(true)
}

/// Consumes an owner reply to a lane that is legacy history without reopening or sending
/// anything: the reply is recorded `refused` and the owner is told once, as a lane event.
async fn refuse_historical(
    pool: &SqlitePool,
    reply: &OwnerReply<'_>,
    key: &str,
    lead: &str,
    text: &str,
) -> Result<bool> {
    let refusal = crate::error::HubError::LegacyLaneHistorical(format!(
        "lane {key} is legacy history and was not reopened; adopt it to continue, or submit the work as a new request"
    ))
    .to_string();
    let now = now_rfc3339();
    // The claim commits first, as [`intercept`]'s does for a reply it applies: an adoption that
    // committed after the lookup is seen by the check below, and then the reply belongs to the
    // supervisor goal, not to the history refusal.
    let inserted = sqlx::query(
        "INSERT OR IGNORE INTO lane_owner_replies(message_id, lane_key, author_id, text, state, error, created_at)
         VALUES (?, ?, ?, ?, 'refused', ?, ?)",
    )
    .bind(reply.message_id)
    .bind(key)
    .bind(reply.author)
    .bind(text)
    .bind(&refusal)
    .bind(&now)
    .execute(pool)
    .await?;
    if inserted.rows_affected() == 0 {
        return Ok(true);
    }
    if crate::supervisor::supervisor_owns_lane(pool, key).await? {
        // Adopted after the lookup: forget the claim so the reply, and a redelivery of it,
        // takes normal routing.
        sqlx::query("DELETE FROM lane_owner_replies WHERE message_id = ?")
            .bind(reply.message_id)
            .execute(pool)
            .await?;
        return Ok(false);
    }
    sqlx::query(
        "INSERT INTO lane_events(lane_key, lead_session_key, kind, body, created_at, release_at) VALUES(?,?,'owner_reply_failed',?,?,?)",
    )
    .bind(key)
    .bind(lead)
    .bind(&refusal)
    .bind(&now)
    .bind(&now)
    .execute(pool)
    .await?;
    Ok(true)
}

/// False when the supervisor owns the lane and nothing was reopened or sent.
async fn apply(
    pool: &SqlitePool,
    control: &dyn AgentControl,
    key: &str,
    status: &str,
    pane: Option<&str>,
    message_id: &str,
    text: &str,
) -> Result<bool> {
    // omo closes a verified-done lane before reopening it from the owner's reply.
    if status == "verified_done" {
        // An adopted lane's worktree may host its supervisor worker: never close it here.
        if crate::supervisor::supervisor_owns_lane(pool, key).await? {
            return Ok(false);
        }
        // The close claims each tree in a statement that refuses an adopted lane, so an
        // adoption that committed after this check keeps the worktree and lands here too.
        if let Err(error) = super::worktree::close(pool, key, None).await {
            if crate::supervisor::supervisor_owns_lane(pool, key).await? {
                return Ok(false);
            }
            return Err(error);
        }
    }
    if matches!(status, "closed" | "failed" | "verified_done") {
        // The reopen refuses an adopted lane in the same statement, so an adoption that
        // committed after the lookup leaves the lane ended and its pane untouched.
        let reopened = reopen_unless_supervised(pool, key, Some("note: reopened"))
            .await
            .map_err(|error| crate::error::HubError::message(error.to_string()))?;
        if !reopened {
            return Ok(false);
        }
        super::worktree::restore(pool, key).await?;
    }
    if let Some(session_id) = pane.filter(|pane| !pane.is_empty()) {
        let host = super::state::lane_host(pool, key)
            .await
            .map_err(|error| crate::error::HubError::message(error.to_string()))?;
        control
            .execute(
                host.as_deref(),
                AgentOp::Send {
                    session_id: session_id.to_owned(),
                    text: format!(
                        "The owner replied in this lane's thread and the lane was reopened:\n\n{text}"
                    ),
                    request_id: format!("lane-{key}-owner-{message_id}"),
                },
            )
            .await?;
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_control::RecordingControl;
    use crate::lanes::state::{insert_lane, set_pane, transition, LaneStatus};

    async fn finished_lane(pool: &SqlitePool, key: &str, to: LaneStatus) {
        insert_lane(pool, key, "Ledger", "lead-key", "/tmp", "file marker")
            .await
            .unwrap();
        set_pane(pool, key, "pane-7").await.unwrap();
        transition(pool, key, LaneStatus::Working, Some("launched"))
            .await
            .unwrap();
        if to != LaneStatus::Working {
            transition(pool, key, to, Some("forced: test"))
                .await
                .unwrap();
        }
        sqlx::query("UPDATE lanes SET thread_channel_id = 'slack:C1:111.1' WHERE key = ?")
            .bind(key)
            .execute(pool)
            .await
            .unwrap();
    }

    fn reply<'a>(author: &'a str, id: &'a str, text: &'a str) -> OwnerReply<'a> {
        OwnerReply {
            channel: "C1",
            thread_ts: "111.1",
            author,
            owner: "UOWNER",
            message_id: id,
            text,
        }
    }

    #[tokio::test]
    async fn an_owner_reply_in_a_closed_lane_thread_reopens_it_and_reaches_the_pane_once() {
        let pool = crate::storage::memory().await.unwrap();
        finished_lane(&pool, "ledger", LaneStatus::Failed).await;
        let control = RecordingControl::default();

        // Someone else, or /stop, is left to normal routing.
        assert!(!intercept(&pool, &control, &reply("UOTHER", "m0", "again"))
            .await
            .unwrap());
        assert!(!intercept(&pool, &control, &reply("UOWNER", "m0", "/stop"))
            .await
            .unwrap());

        assert!(intercept(
            &pool,
            &control,
            &reply("UOWNER", "m1", "also fix the footer")
        )
        .await
        .unwrap());
        // Slack redelivery is consumed without a second send.
        assert!(intercept(
            &pool,
            &control,
            &reply("UOWNER", "m1", "also fix the footer")
        )
        .await
        .unwrap());
        let status: String = sqlx::query_scalar("SELECT status FROM lanes WHERE key = 'ledger'")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(status, "working");
        let sends: Vec<String> = control
            .ops()
            .into_iter()
            .filter_map(|(_, op)| match op {
                AgentOp::Send {
                    session_id, text, ..
                } => {
                    assert_eq!(session_id, "pane-7");
                    Some(text)
                }
                _ => None,
            })
            .collect();
        assert_eq!(sends.len(), 1);
        assert!(sends[0].contains("also fix the footer"));
        let state: String =
            sqlx::query_scalar("SELECT state FROM lane_owner_replies WHERE message_id = 'm1'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(state, "applied");
        let reasons: Vec<Option<String>> = sqlx::query_scalar(
            "SELECT reason FROM lane_history WHERE lane_key = 'ledger' ORDER BY id",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(reasons.last().unwrap().as_deref(), Some("note: reopened"));

        // Now working: a further owner message is the lane's normal chat, not a reopen.
        assert!(
            !intercept(&pool, &control, &reply("UOWNER", "m2", "status?"))
                .await
                .unwrap()
        );
    }

    /// A closed lane of legacy origin (it existed when the startup conversion marked the history)
    /// is never reopened or sent to: the reply is consumed, recorded refused with the typed code,
    /// and the owner is told once; a redelivery adds nothing. Once adopted, the lane is the
    /// supervisor's and the reply takes normal routing.
    #[tokio::test]
    async fn an_owner_reply_in_a_closed_legacy_lane_is_a_typed_refusal_that_revives_nothing() {
        let pool = crate::storage::memory().await.unwrap();
        finished_lane(&pool, "ledger", LaneStatus::Closed).await;
        sqlx::query(
            "INSERT OR IGNORE INTO supervisor_legacy_history(id, source, detected_at) VALUES(1, 'upgrade', ?)",
        )
        .bind(now_rfc3339())
        .execute(&pool)
        .await
        .unwrap();
        crate::supervisor::cutover::convert_at_startup(&pool, std::time::Duration::from_secs(5))
            .await
            .unwrap();
        let control = RecordingControl::default();
        for _ in 0..2 {
            assert!(intercept(
                &pool,
                &control,
                &reply("UOWNER", "m1", "pick this up again")
            )
            .await
            .unwrap());
        }
        assert!(
            control.ops().is_empty(),
            "nothing was sent to the legacy pane"
        );
        let status: String = sqlx::query_scalar("SELECT status FROM lanes WHERE key = 'ledger'")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(status, "closed");
        let (state, error): (String, Option<String>) =
            sqlx::query_as("SELECT state, error FROM lane_owner_replies WHERE message_id = 'm1'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(state, "refused");
        assert!(error
            .unwrap()
            .starts_with(crate::lanes::runner::LEGACY_LANE_HISTORICAL));
        let told: Vec<String> = sqlx::query_scalar(
            "SELECT body FROM lane_events WHERE lane_key = 'ledger' AND kind = 'owner_reply_failed'",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(told.len(), 1, "the owner is told once");
        assert!(told[0].starts_with(crate::lanes::runner::LEGACY_LANE_HISTORICAL));

        // A lane created after the conversion is not history: the owner's reply reopens it.
        finished_lane(&pool, "fresh", LaneStatus::Failed).await;
        sqlx::query("UPDATE lanes SET thread_channel_id = 'slack:C1:222.2' WHERE key = 'fresh'")
            .execute(&pool)
            .await
            .unwrap();
        let fresh = OwnerReply {
            thread_ts: "222.2",
            ..reply("UOWNER", "m2", "again")
        };
        assert!(intercept(&pool, &control, &fresh).await.unwrap());
        let status: String = sqlx::query_scalar("SELECT status FROM lanes WHERE key = 'fresh'")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(status, "working");
    }

    /// An adoption that commits between intercept's lookup and its claim, on both paths: a lane
    /// that is not history (the reopen in `apply` refuses it, so the claim is deleted) and a lane
    /// under a legacy goal (the history refusal re-checks ownership after its claim). The race is
    /// driven deterministically: the adoption's `adopt:` row is hidden from the lookup and a
    /// trigger restores it in the claim's own insert. Each reply, and its redelivery, is left to
    /// normal routing; nothing is reopened, sent, refused or announced.
    #[tokio::test]
    async fn a_reply_racing_an_adoption_is_left_to_normal_routing_on_both_paths() {
        use crate::supervisor::admission::{adopt_work, ActorContext, AdoptWork, OwnerChoices};
        use crate::supervisor::{
            bind_project_host, create_project, ensure_identity, ChannelProvider,
        };
        const OWNER: &str = "slack:T1:UOWNER";
        let pool = crate::storage::memory().await.unwrap();
        let identity = ensure_identity(&pool, OWNER).await.unwrap();
        let project = create_project(
            &pool,
            &identity.supervisor_id,
            "ledger",
            "github.com/example/ledger",
        )
        .await
        .unwrap();
        bind_project_host(&pool, &project.project_id, "host-a", "/tmp/.git")
            .await
            .unwrap();
        let runtime = crate::supervisor::SupervisorRuntime::of_test_thread();
        for (key, thread) in [("plain", "1.1"), ("goal", "2.2")] {
            insert_lane(
                &pool,
                key,
                "Ledger",
                "lead-key",
                "/tmp",
                "merged acme/app#12",
            )
            .await
            .unwrap();
            set_pane(&pool, key, "pane-7").await.unwrap();
            sqlx::query("UPDATE lanes SET status = 'failed', thread_channel_id = ? WHERE key = ?")
                .bind(format!("slack:C1:{thread}"))
                .bind(key)
                .execute(&pool)
                .await
                .unwrap();
        }
        crate::goals::contract::set_contract(
            &pool,
            "goal",
            &[crate::goals::contract::RequirementSpec {
                id: "r1".into(),
                text: "ship".into(),
                verifier: "cargo test".into(),
            }],
            crate::goals::types::GoalMode::Full,
            5,
        )
        .await
        .unwrap();
        assert!(!crate::lanes::runner::legacy_history(&pool, "plain")
            .await
            .unwrap());
        assert!(crate::lanes::runner::legacy_history(&pool, "goal")
            .await
            .unwrap());
        for key in ["plain", "goal"] {
            let actor = ActorContext {
                principal: OWNER.into(),
                source_adapter: ChannelProvider::messenger("slack"),
                source_message_id: format!("m-{key}"),
                source_body: "adopt it".into(),
                original_body: None,
                channel_binding_id: None,
                choices: OwnerChoices::default(),
            };
            let adopt = AdoptWork {
                lane_key: key.into(),
                project_id: None,
                host_id: None,
                requirements: Vec::new(),
            };
            adopt_work(&pool, &runtime, &actor, &adopt).await.unwrap();
            sqlx::query("UPDATE supervisor_requests SET source_message_id = 'hidden:' || ? WHERE source_message_id = 'adopt:' || ?")
                .bind(key)
                .bind(key)
                .execute(&pool)
                .await
                .unwrap();
            assert!(!crate::supervisor::supervisor_owns_lane(&pool, key)
                .await
                .unwrap());
        }
        sqlx::query(
            "CREATE TRIGGER adoption_after_lookup AFTER INSERT ON lane_owner_replies BEGIN
               UPDATE supervisor_requests SET source_message_id = 'adopt:' || NEW.lane_key
                WHERE source_message_id = 'hidden:' || NEW.lane_key;
             END",
        )
        .execute(&pool)
        .await
        .unwrap();
        let control = RecordingControl::default();
        for (key, thread) in [("plain", "1.1"), ("goal", "2.2")] {
            let race = OwnerReply {
                thread_ts: thread,
                ..reply("UOWNER", key, "keep going")
            };
            for attempt in ["first", "redelivered"] {
                assert!(
                    !intercept(&pool, &control, &race).await.unwrap(),
                    "{key} {attempt}"
                );
            }
            assert!(
                crate::supervisor::supervisor_owns_lane(&pool, key)
                    .await
                    .unwrap(),
                "{key}"
            );
            let status: String = sqlx::query_scalar("SELECT status FROM lanes WHERE key = ?")
                .bind(key)
                .fetch_one(&pool)
                .await
                .unwrap();
            assert_eq!(status, "failed", "{key}: not reopened");
        }
        assert!(control.ops().is_empty(), "nothing reached a legacy pane");
        let left: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM lane_owner_replies")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(left, 0, "the claims are forgotten");
        let told: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM lane_events WHERE kind = 'owner_reply_failed'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(told, 0, "no history refusal was announced");
    }

    #[tokio::test]
    async fn an_owner_reply_to_a_verified_lane_closes_then_reopens_it() {
        let pool = crate::storage::memory().await.unwrap();
        insert_lane(&pool, "gate", "Gate", "lead-key", "/tmp", "file marker")
            .await
            .unwrap();
        for (to, reason) in [
            (LaneStatus::Working, "launched"),
            (LaneStatus::DoneClaimed, "claim"),
            (LaneStatus::VerifiedDone, "verified"),
        ] {
            transition(&pool, "gate", to, Some(reason)).await.unwrap();
        }
        sqlx::query("UPDATE lanes SET thread_channel_id = 'slack:C1:111.1' WHERE key = 'gate'")
            .execute(&pool)
            .await
            .unwrap();
        let control = RecordingControl::default();
        assert!(
            intercept(&pool, &control, &reply("UOWNER", "m9", "one more check"))
                .await
                .unwrap()
        );
        let path: Vec<String> = sqlx::query_scalar(
            "SELECT to_status FROM lane_history WHERE lane_key = 'gate' ORDER BY id",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(&path[path.len() - 2..], ["closed", "working"]);
        // No pane yet: nothing to send, the reopened lane is driven by the runner.
        assert!(control.ops().is_empty());
    }
}
