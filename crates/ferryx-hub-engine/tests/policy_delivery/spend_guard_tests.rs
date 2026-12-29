use ferryx_hub_core::error::{HubError, Result};
use ferryx_hub_engine::spend_guard::*;
use ferryx_hub_engine::supervisor::owner_commands::resume;
use ferryx_hub_engine::supervisor::run_queue::RUN_HELD;
use ferryx_hub_engine::supervisor::usage_limits::STOPPED;
use sqlx::SqlitePool;

fn offer(id: &str, message: &str) -> serde_json::Value {
    serde_json::json!({"type": "extension_ui_request", "id": id,
            "method": "confirm", "title": "Provider", "message": message})
}

#[test]
fn every_refusal_has_a_distinct_typed_error() {
    let kinds = [
        Refusal::QuotaReset,
        Refusal::CreditPurchase,
        Refusal::OverageEnable,
        Refusal::AccountSwitch,
        Refusal::ProviderSwitch,
        Refusal::ModelSwitch,
    ];
    let mut codes = std::collections::HashSet::new();
    for kind in kinds {
        let error = refuse(kind).unwrap_err();
        assert_eq!(error.code, kind.code());
        assert_eq!(error.message, kind.message());
        assert!(codes.insert(error.code), "each refusal has its own code");
    }
    assert_eq!(Refusal::QuotaReset.code(), "SPEND_QUOTA_RESET_REFUSED");
    assert_eq!(Refusal::OverageEnable.code(), "SPEND_OVERAGE_REFUSED");
}

#[test]
fn a_spend_offer_dialog_is_detected_and_cancelled() {
    for (message, expected) in [
        ("Reset your quota now?", Refusal::QuotaReset),
        ("Buy credit to keep working", Refusal::CreditPurchase),
        ("Enable overage billing", Refusal::OverageEnable),
        ("Switch account to continue", Refusal::AccountSwitch),
        ("Switch provider to continue", Refusal::ProviderSwitch),
        ("Switch model to continue", Refusal::ModelSwitch),
    ] {
        let dialog = offer("d-1", message);
        assert_eq!(classify(&dialog), Some(expected), "{message}");
        let reply = cancel_reply(dialog.get("id"));
        assert_eq!(reply["cancelled"], true);
        assert_eq!(reply["id"], "d-1");
    }
    assert_eq!(
        classify(&serde_json::json!({"type": "message_end", "message": "hello"})),
        None
    );
}

#[test]
fn an_overage_signal_is_recognized_only_when_explicit() {
    assert!(is_overage_signal(&serde_json::json!({
            "type": "provider_overage", "message": "overage billing enabled"})));
    assert!(!is_overage_signal(&serde_json::json!({
            "type": "message_end", "message": "overage billing enabled"})));
    assert!(!is_overage_signal(&serde_json::json!({
            "type": "provider_overage", "message": "rate limited"})));
}

#[test]
fn two_offers_do_not_fence_but_three_do() {
    let t = 1_000_000i64;
    assert!(!fence_after(&[t, t + 1000], Some(t + 2000)));
    assert!(fence_after(&[t, t + 1000, t + 2000], Some(t + 2000)));
    // Outside the ten-minute window the oldest offer no longer counts.
    assert!(!fence_after(
        &[t, t + 1000, t + FENCE_WINDOW_MS],
        Some(t + FENCE_WINDOW_MS)
    ));
    assert!(fence_after(&[t, t + 1000, t + 2000], None));
}

#[tokio::test]
async fn recorded_offers_fence_only_at_the_third_distinct_offer() {
    let pool = ferryx_hub_core::storage::memory().await.unwrap();
    let t = 1_000_000i64;
    let dialog = |id: &str| offer(id, "Buy credit to keep working");
    for (id, expected) in [("1", false), ("2", false), ("3", true)] {
        let event = dialog(id);
        let identity = offer_id(&event);
        let fenced = record_offer(
            &pool,
            "session-1",
            Refusal::CreditPurchase,
            identity.as_deref(),
            "credit",
            t + id.parse::<i64>().unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(fenced, expected, "offer {id}");
    }
    assert_eq!(
        guard_request(&pool, "session-1").await,
        Guard::Fenced {
            reason: "credit purchase offer fence"
        }
    );
    // One more offer finds it fenced: the owner is not told of a second fence.
    let further = offer_id(&dialog("4"));
    let credit = Refusal::CreditPurchase;
    let again = record_offer(&pool, "session-1", credit, further.as_deref(), "", t + 4);
    assert!(!again.await.unwrap());
    // A replay of the third offer is not a fourth.
    let replay = dialog("3");
    let identity = offer_id(&replay);
    assert!(!record_offer(
        &pool,
        "session-1",
        Refusal::CreditPurchase,
        identity.as_deref(),
        "credit",
        t + 4
    )
    .await
    .unwrap());
    assert!(guard_request(&pool, "other-session").await.allow());
}

#[tokio::test]
async fn overage_fences_before_the_next_request_and_is_idempotent() {
    let pool = ferryx_hub_core::storage::memory().await.unwrap();
    assert!(guard_request(&pool, "s").await.allow());
    assert!(fence_overage(&pool, "s", "overage", 10).await.unwrap());
    assert!(!fence_overage(&pool, "s", "overage", 20).await.unwrap());
    assert_eq!(
        guard_request(&pool, "s").await,
        Guard::Fenced {
            reason: "provider overage fence"
        }
    );
    // Only harness fences are the owner's "resume" to lift.
    assert!(!resume(&pool).await.unwrap());
    assert!(!guard_request(&pool, "s").await.allow());
    observe_failure(&pool, "h", None, "extra usage billing is active")
        .await
        .unwrap();
    assert!(hold(&pool, "h", None).await.unwrap().is_some());
    assert_eq!(hold(&pool, "other", None).await.unwrap(), None);
    assert!(resume(&pool).await.unwrap());
    assert_eq!(hold(&pool, "h", None).await.unwrap(), None);
}

/// A used-up quota is a limit also when it only blocks the lane of its task, which holds no
/// other run. An ordinary failure is none.
#[tokio::test]
async fn a_failed_run_says_whether_it_met_a_limit() {
    let pool = ferryx_hub_core::storage::memory().await.unwrap();
    let goal = pinned_goal(&pool, "provider/large").await;
    for (goal, message, limit) in [
        (Some(goal.as_str()), "no answer", false),
        (Some(goal.as_str()), "429 quota exceeded", true),
        (None, "no answer", false),
        (None, "429 quota exceeded", true),
        (None, "Credit balance is too low", true),
        (None, "RESOURCE_EXHAUSTED: try again later", true),
    ] {
        let met = observe_failure(&pool, "h", goal, message).await.unwrap();
        assert_eq!(met, limit, "{goal:?} {message}");
        let fenced = !guard_request(&pool, &harness_session("h")).await.allow();
        assert_eq!(fenced, limit && goal.is_none(), "{goal:?} {message}");
        resume(&pool).await.unwrap();
    }
}

/// A fence an earlier build raised under the agent host's harness id still holds the pane agent
/// that id now runs as (a resume lifts it by its computer and count, whatever its key).
#[tokio::test]
async fn a_fence_on_an_earlier_harness_id_holds_its_pane_agent() {
    let pool = ferryx_hub_core::storage::memory().await.unwrap();
    sqlx::query(
        "INSERT INTO spend_guard_sessions(session_key, fenced, reason, updated_at_ms)
         VALUES('harness:claude-acp', 1, 'overage', 1)",
    )
    .execute(&pool)
    .await
    .unwrap();
    let held = hold(&pool, "claude", None).await.unwrap();
    assert!(held.is_some_and(|why| why.contains("fenced")));
    assert!(hold(&pool, "codex", None).await.unwrap().is_none());
    // A new fence is kept under the agent, so both ids read it.
    assert_eq!(harness_session("claude-acp"), harness_session("claude"));
    // `codex-app` is the earlier agent host's id of the codex agent (profiles.json paneAgents);
    // no build ever ran a `codex-acp` harness.
    let pool = ferryx_hub_core::storage::memory().await.unwrap();
    assert!(
        observe_failure(&pool, "codex-app", None, "extra usage billing is active")
            .await
            .unwrap()
    );
    assert!(hold(&pool, "codex", None).await.unwrap().is_some());
    assert!(hold(&pool, "codex-app", None).await.unwrap().is_some());
}

/// Only repeated offers fence a harness: neither one question with such words nor any number
/// of requests to run something does.
#[tokio::test]
async fn a_harness_is_fenced_by_repeated_offers_and_not_by_permission_requests() {
    let pool = ferryx_hub_core::storage::memory().await.unwrap();
    for (id, kind) in [
        ("p1", "permission"),
        ("p2", "approval"),
        ("p3", "permission"),
    ] {
        let prompt = serde_json::json!({
            "request_kind": kind,
            "title": "Run: rg \"switch account\"",
        });
        let refusal = observe_question(&pool, "h", id, &prompt).await.unwrap();
        assert_eq!(refusal, None, "{kind}");
    }
    let prompt = serde_json::json!({
        "request_kind": "question",
        "title": "Buy credits to continue?",
    });
    for (id, fenced) in [("q1", false), ("q2", false), ("q3", true)] {
        let refusal = observe_question(&pool, "h", id, &prompt).await.unwrap();
        assert_eq!(refusal, Some(Refusal::CreditPurchase));
        let held = hold(&pool, "h", None).await.unwrap();
        assert_eq!(held.is_some(), fenced, "{id}");
    }
}

/// A job cut short ends without another wake of the scheduler, which forwards the line.
#[tokio::test]
async fn a_line_for_the_owner_wakes_the_scheduler() {
    let pool = ferryx_hub_core::storage::memory().await.unwrap();
    tell_job_cut_short(&pool, "digest", "run-1", "out of quota")
        .await
        .unwrap();
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        ferryx_hub_engine::schedule::scheduler_wake().notified(),
    )
    .await
    .expect("the scheduler is woken");
}

#[tokio::test]
async fn a_standby_keeps_its_lines_for_the_holder() {
    let pool = ferryx_hub_core::storage::memory().await.unwrap();
    tell_job_held(&pool, "digest", "over the limit", true)
        .await
        .unwrap();
    let standby: ferryx_hub_core::holder::HolderGate = std::sync::Arc::new(|| false);
    let sent = ferryx_hub_core::holder::scope(standby, send_notices(&pool, "slack:C:U")).await;
    assert_eq!(sent.unwrap(), 0);
    assert_eq!(waiting_notices(&pool).await.unwrap().len(), 1);
    assert_eq!(send_notices(&pool, "slack:C:U").await.unwrap(), 1);
    assert!(waiting_notices(&pool).await.unwrap().is_empty());
}

/// A line in the outbox of a holder that lost its place is handed on as long as nothing of it
/// was posted, and goes back to that outbox when the place returns. The language of the error
/// it quotes withholds it from nobody.
#[tokio::test]
async fn a_queued_line_is_kept_until_its_message_is_delivered() {
    let pool = ferryx_hub_core::storage::memory().await.unwrap();
    let why = "the model stream ended before the reply was complete because the network \
               connection to the provider was lost and could not be opened again in time";
    tell_job_cut_short(&pool, "digest", "run-1", why)
        .await
        .unwrap();
    let live = async || {
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM chat_outbox WHERE cancelled_at IS NULL")
            .fetch_one(&pool)
            .await
            .unwrap()
    };
    for _ in 0..2 {
        assert_eq!(send_notices(&pool, "slack:C:U").await.unwrap(), 1);
        assert_eq!(send_notices(&pool, "slack:C:U").await.unwrap(), 0);
        assert!(waiting_notices(&pool).await.unwrap().is_empty());
        assert_eq!(live().await, 1, "it is queued once");
        assert!(!withdraw_notices(&pool).await.unwrap());
        assert_eq!(waiting_notices(&pool).await.unwrap().len(), 1);
        assert_eq!(live().await, 0);
    }
    send_notices(&pool, "slack:C:U").await.unwrap();
    sqlx::query("UPDATE chat_outbox SET delivered_at = ?")
        .bind(ferryx_hub_core::storage::now_rfc3339())
        .execute(&pool)
        .await
        .unwrap();
    assert!(!withdraw_notices(&pool).await.unwrap());
    assert!(waiting_notices(&pool).await.unwrap().is_empty());
    assert_eq!(send_notices(&pool, "slack:C:U").await.unwrap(), 0);
    assert_eq!(live().await, 1);
}

/// Two events are told in the same words, whether the first message is delivered yet or not:
/// two runs cut short, two fences of a harness, two resumes that did not count. Each event is
/// told once.
#[tokio::test]
async fn two_events_with_the_same_words_are_both_told() {
    for deliver_first in [false, true] {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        let queued = async || {
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM chat_outbox")
                .fetch_one(&pool)
                .await
                .unwrap()
        };
        for (event, again) in [(1, false), (2, false), (2, true)] {
            if !again {
                resume(&pool).await.unwrap();
            }
            let run = format!("run-{event}");
            tell_job_cut_short(&pool, "digest", &run, "out of quota")
                .await
                .unwrap();
            let fenced = fence_overage(&pool, "harness:omo", "overage", event).await;
            assert_eq!(fenced.unwrap(), !again);
            let mut conn = pool.acquire().await.unwrap();
            tell_resume_overruled(&mut conn, &format!("a:{event}"))
                .await
                .unwrap();
            drop(conn);
            send_notices(&pool, "slack:C:U").await.unwrap();
            assert_eq!(queued().await, event * 3);
            if deliver_first {
                sqlx::query("UPDATE chat_outbox SET delivered_at = ?")
                    .bind(ferryx_hub_core::storage::now_rfc3339())
                    .execute(&pool)
                    .await
                    .unwrap();
            }
        }
    }
}

/// A messenger that refuses every post for good while `refusing`.
#[derive(Default)]
struct Blocked {
    refusing: std::sync::atomic::AtomicBool,
    asked: std::sync::atomic::AtomicUsize,
}

#[async_trait::async_trait]
impl ferryx_hub_engine::chat::router::Outbound for Blocked {
    async fn send(
        &self,
        _session: &ferryx_hub_engine::chat::session::SessionKey,
        _text: &str,
    ) -> Result<()> {
        use std::sync::atomic::Ordering::SeqCst;
        self.asked.fetch_add(1, SeqCst);
        if self.refusing.load(SeqCst) {
            return Err(HubError::TelegramRefused {
                code: 403,
                description: "bot was blocked by the user".to_owned(),
            });
        }
        Ok(())
    }
}

/// A line whose message the messenger refused, or that found no messenger until its time was
/// up, is posted again after a pause, until it is delivered and never after that.
#[tokio::test]
async fn a_line_whose_post_failed_for_good_is_posted_again_later() {
    use ferryx_hub_engine::chat::reply::{
        drain, note_owner_address, with_transport, OUTBOX_MAX_AGE,
    };
    use ferryx_hub_engine::chat::session::SessionKey;
    use std::sync::atomic::Ordering::SeqCst;
    let chat = SessionKey::new("slack", None::<String>, "U", None::<String>, "U");
    let chat = chat.storage_key();
    let ago = |minutes| (chrono::Utc::now() - chrono::Duration::minutes(minutes)).to_rfc3339();
    for refused in [true, false] {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        let messenger = std::sync::Arc::new(Blocked::default());
        messenger.refusing.store(refused, SeqCst);
        // One pass of the watch, which queues, and one of the outbox, which posts.
        let pass = async || {
            with_transport(messenger.clone(), async {
                send_notices(&pool, "owner").await.unwrap();
                drain(&pool, None, chrono::Duration::zero(), OUTBOX_MAX_AGE)
                    .await
                    .unwrap();
            })
            .await;
            messenger.asked.load(SeqCst)
        };
        let failed_since = async |minutes| {
            let failed = "UPDATE chat_outbox SET failed_at = ? WHERE failed_at IS NOT NULL";
            let failed = sqlx::query(failed)
                .bind(ago(minutes))
                .execute(&pool)
                .await
                .unwrap();
            assert_eq!(failed.rows_affected(), 1);
        };
        tell_job_cut_short(&pool, "digest", "run-1", "out of quota")
            .await
            .unwrap();
        let mut asked = 0;
        if refused {
            note_owner_address(&pool, &chat).await.unwrap();
            asked += 1;
            assert_eq!(pass().await, asked);
            failed_since(61).await;
            pass().await;
            asked += 1;
            assert_eq!(pass().await, asked, "still refused, it fails again");
        } else {
            assert_eq!(pass().await, asked, "no messenger knows the owner yet");
            sqlx::query("UPDATE chat_outbox SET created_at = ?1, report_not_before = ?1")
                .bind(ago(8 * 24 * 60))
                .execute(&pool)
                .await
                .unwrap();
            assert_eq!(pass().await, asked, "its time is up");
            note_owner_address(&pool, &chat).await.unwrap();
        }
        messenger.refusing.store(false, SeqCst);
        failed_since(59).await;
        for _ in 0..2 {
            assert_eq!(pass().await, asked, "the pause is not over");
        }
        failed_since(61).await;
        pass().await;
        for _ in 0..3 {
            assert_eq!(pass().await, asked + 1, "it is posted once");
        }
        assert!(is_delivered(&pool, "cut-job:digest:run-1").await.unwrap());
    }
}

/// A line that has yet to be posted goes to the chat the owner has now, once, whatever became of
/// its post to the one before. One that is being posted there, or may have been, stays.
#[tokio::test]
async fn an_undelivered_line_follows_the_owner_to_his_new_chat() {
    use ferryx_hub_engine::chat::reply::with_transport;
    use ferryx_hub_engine::chat::session::SessionKey;
    use std::sync::atomic::Ordering::SeqCst;
    let chat = |platform: &str| {
        SessionKey::new(platform, None::<String>, "U", None::<String>, "U").storage_key()
    };
    let (before, now) = (chat("slack"), chat("telegram"));
    for (post, follows) in [
        ("failed", true),
        ("withdrawn", true),
        ("failure = 'no transport', failed_at = NULL", true),
        ("failed_at = NULL, rerouted_from = 'owner'", true),
        ("failed_at = NULL, send_uncertain_at = 'x'", false),
        (
            "failed_at = NULL, send_claim = 'c', send_claim_until = '2999-01-01T00:00:00Z'",
            false,
        ),
    ] {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        let messenger = std::sync::Arc::new(Blocked::default());
        messenger.refusing.store(true, SeqCst);
        tell_job_cut_short(&pool, "digest", "run-1", "out of quota")
            .await
            .unwrap();
        with_transport(messenger.clone(), send_notices(&pool, &before))
            .await
            .unwrap();
        assert_eq!(messenger.asked.load(SeqCst), 1);
        match post {
            "failed" => {}
            "withdrawn" => assert!(!withdraw_notices(&pool).await.unwrap()),
            state => {
                sqlx::query(&format!("UPDATE chat_outbox SET {state}"))
                    .execute(&pool)
                    .await
                    .unwrap();
            }
        }
        messenger.refusing.store(false, SeqCst);
        for _ in 0..2 {
            with_transport(messenger.clone(), send_notices(&pool, &now))
                .await
                .unwrap();
            let asked = messenger.asked.load(SeqCst);
            assert_eq!(asked, 1 + usize::from(follows), "{post}");
        }
        let live: Vec<(String, String)> = sqlx::query_as(
            "SELECT session_key, platform FROM chat_outbox WHERE cancelled_at IS NULL",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        let (chat, platform) = if follows {
            (&now, "telegram")
        } else {
            (&before, "slack")
        };
        assert_eq!(live, [(chat.clone(), platform.to_owned())], "{post}");
    }
}

/// The reason the lane of [`pinned_goal`] waits.
async fn goal_waits(pool: &SqlitePool, reason: Option<&str>) {
    let reason = reason.map(|why| format!("{RUN_HELD}{why}"));
    ferryx_hub_engine::lanes::guard::set_queued_reason(pool, "ledger", reason.as_deref())
        .await
        .unwrap();
}

/// The lines of what waits here now.
async fn waiting_here(pool: &SqlitePool) -> Vec<(String, String)> {
    waits(&mut pool.acquire().await.unwrap()).await.unwrap()
}

/// The messages in the outbox that are neither cancelled nor delivered.
async fn unposted(pool: &SqlitePool) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT text FROM chat_outbox
          WHERE cancelled_at IS NULL AND delivered_at IS NULL ORDER BY id",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

/// A waiting task has one line, with the reason it waits now, whichever agent it waits for. It
/// is sent only while the task waits: not once it runs, is paused or is over.
#[tokio::test]
async fn a_waiting_task_is_told_only_while_it_waits() {
    for over in [
        "UPDATE supervisor_goals SET run_state = 'running'",
        "UPDATE lanes SET status = 'closed';
         UPDATE supervisor_goals SET run_state = 'completed'",
        "UPDATE supervisor_goals SET run_state = 'paused'",
        "UPDATE lanes SET queued_reason = NULL",
        "UPDATE lanes SET queued_reason = 'RUN_QUEUED: no slot is free'",
    ] {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        pinned_goal(&pool, "provider/large").await;
        for why in ["harness omo is not installed", "harness claude is fenced"] {
            goal_waits(&pool, Some(why)).await;
            for _ in 0..2 {
                send_notices(&pool, "slack:C:U").await.unwrap();
            }
            let posts = unposted(&pool).await;
            assert_eq!(posts.len(), 1, "{posts:?}");
            assert!(posts[0].contains(why), "{posts:?}");
        }
        sqlx::raw_sql(over).execute(&pool).await.unwrap();
        // The outbox asks before it posts, also between two passes that queue.
        drop_ended_waits(&pool).await.unwrap();
        assert!(unposted(&pool).await.is_empty(), "{over}");
        assert_eq!(send_notices(&pool, "slack:C:U").await.unwrap(), 0, "{over}");
    }
}

/// The goal of a delivery is completed already; its held review is told all the same.
#[tokio::test]
async fn a_held_delivery_review_is_told_while_it_waits() {
    let pool = ferryx_hub_core::storage::memory().await.unwrap();
    let goal = pinned_goal(&pool, "provider/large").await;
    goal_waits(&pool, Some("over the limit")).await;
    sqlx::raw_sql(
        "UPDATE lanes SET status = 'verified_done';
         UPDATE supervisor_goals SET run_state = 'completed'",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO supervisor_deliveries(goal_id, mode, state, head, created_at, updated_at)
         VALUES(?, 'local', 'reviewing', 'abc', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
    )
    .bind(&goal)
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(waiting_here(&pool).await.len(), 1);
    sqlx::query("UPDATE supervisor_deliveries SET state = 'landing'")
        .execute(&pool)
        .await
        .unwrap();
    assert!(waiting_here(&pool).await.is_empty());
}

/// Only a delivered line counts as told: a wait whose message was taken back is told when it
/// comes again on the same day, one that was told is not, also after a run in between.
#[tokio::test]
async fn a_wait_is_told_once_a_day_and_only_its_delivery_counts() {
    let pool = ferryx_hub_core::storage::memory().await.unwrap();
    pinned_goal(&pool, "provider/large").await;
    let day = chrono::Utc::now().date_naive();
    for _ in 0..2 {
        goal_waits(&pool, Some("over the limit")).await;
        assert_eq!(send_notices(&pool, "slack:C:U").await.unwrap(), 1);
        goal_waits(&pool, None).await;
        assert_eq!(send_notices(&pool, "slack:C:U").await.unwrap(), 0);
        assert!(unposted(&pool).await.is_empty());
    }
    goal_waits(&pool, Some("over the limit")).await;
    send_notices(&pool, "slack:C:U").await.unwrap();
    sqlx::query("UPDATE chat_outbox SET delivered_at = 'x' WHERE cancelled_at IS NULL")
        .execute(&pool)
        .await
        .unwrap();
    send_notices(&pool, "slack:C:U").await.unwrap();
    goal_waits(&pool, None).await;
    send_notices(&pool, "slack:C:U").await.unwrap();
    goal_waits(&pool, Some("another limit")).await;
    send_notices(&pool, "slack:C:U").await.unwrap();
    let posts = unposted(&pool).await;
    // Midnight may fall in between.
    assert!(
        posts.is_empty() || chrono::Utc::now().date_naive() != day,
        "{posts:?}"
    );
}

/// Asks for a check as `cause` and `purpose` do; `why` no core could do it, or `None`.
async fn ask_check(
    pool: &SqlitePool,
    cause: ferryx_hub_engine::usage::CallCause,
    purpose: ferryx_hub_engine::judge::Purpose,
    why: Option<&str>,
) {
    let asked = ferryx_hub_engine::usage::with_purpose(purpose.as_str(), note_check(pool, why));
    ferryx_hub_engine::usage::with_cause(cause, asked)
        .await
        .unwrap();
}

/// The grading of a task is repeated by itself: the line names the task and is true only while
/// the grading waits. Nothing is kept as missed.
#[tokio::test]
async fn a_held_grading_waits_with_its_task() {
    use ferryx_hub_engine::judge::Purpose;
    let pool = ferryx_hub_core::storage::memory().await.unwrap();
    let goal = pinned_goal(&pool, "provider/large").await;
    let cause = ferryx_hub_engine::usage::CallCause::new("wake:turn_settled").goal(&goal, None);
    let held = |why| ask_check(&pool, cause.clone(), Purpose::GapAssess, why);
    for over in [
        None,
        Some("UPDATE supervisor_goals SET verify_judge_retry_at_ms = NULL"),
        Some("UPDATE supervisor_goals SET run_state = 'running'"),
    ] {
        sqlx::raw_sql(
            "UPDATE supervisor_goals SET run_state = 'verifying';
             UPDATE supervisor_goals SET verify_judge_retry_at_ms = 1",
        )
        .execute(&pool)
        .await
        .unwrap();
        held(Some("over the limit")).await;
        let waiting = waiting_here(&pool).await;
        assert_eq!(waiting.len(), 1, "{waiting:?}");
        assert!(waiting[0].0.starts_with(&format!("wait:goal:{goal}:")));
        assert!(waiting[0].1.contains("ledger"), "{waiting:?}");
        assert!(waiting[0].1.contains("over the limit"), "{waiting:?}");
        assert!(waiting_notices(&pool).await.unwrap().is_empty());
        match over {
            None => held(None).await,
            Some(over) => {
                sqlx::raw_sql(over).execute(&pool).await.unwrap();
            }
        }
        assert!(waiting_here(&pool).await.is_empty(), "{over:?}");
    }
}

/// A check that nobody repeats is an event even when it was asked for a task. The owner's own
/// question is answered with the error.
#[tokio::test]
async fn only_a_check_that_is_not_repeated_is_kept_as_missed() {
    use ferryx_hub_engine::judge::Purpose;
    use ferryx_hub_engine::usage::CallCause;
    let pool = ferryx_hub_core::storage::memory().await.unwrap();
    let goal = pinned_goal(&pool, "provider/large").await;
    let why = Some("over the limit");
    for cause in ["owner_assess", "owner_probe"] {
        let cause = CallCause::new(cause).goal(&goal, None);
        ask_check(&pool, cause, Purpose::GapAssess, why).await;
    }
    assert!(waiting_here(&pool).await.is_empty());
    let inbox = || CallCause::new("judge:inbox_class");
    ask_check(&pool, inbox(), Purpose::InboxClass, why).await;
    assert_eq!(waiting_here(&pool).await.len(), 1);
    assert!(waiting_notices(&pool).await.unwrap().is_empty());
    let wake = CallCause::new("wake:turn_settled").goal(&goal, None);
    ask_check(&pool, wake, Purpose::LessonAuthor, why).await;
    ask_check(&pool, inbox(), Purpose::InboxClass, None).await;
    assert!(waiting_here(&pool).await.is_empty());
    let missed = waiting_notices(&pool).await.unwrap();
    assert_eq!(missed.len(), 1, "{missed:?}");
    assert!(missed[0].0.starts_with("held-check:"), "{missed:?}");
}

/// Of tasks and checks a standby hands over events only. The holder tells what waits on
/// itself; what the database it took over says of the other computer is forgotten until it
/// finds out itself.
#[tokio::test]
async fn what_waits_on_a_standby_is_not_told() {
    let pool = ferryx_hub_core::storage::memory().await.unwrap();
    pinned_goal(&pool, "provider/large").await;
    goal_waits(&pool, Some("harness omo is not installed")).await;
    let cause = ferryx_hub_engine::usage::CallCause::new(ferryx_hub_engine::lanes::kibitzer::CAUSE);
    let held = note_check(&pool, Some("signed out"));
    ferryx_hub_engine::usage::with_cause(cause, held)
        .await
        .unwrap();
    assert!(waiting_notices(&pool).await.unwrap().is_empty());
    assert_eq!(send_notices(&pool, "slack:C:U").await.unwrap(), 2);
    assert!(!withdraw_notices(&pool).await.unwrap());
    assert!(unposted(&pool).await.is_empty());
    assert!(waiting_notices(&pool).await.unwrap().is_empty());
    forget_holds(&pool).await.unwrap();
    assert_eq!(send_notices(&pool, "slack:C:U").await.unwrap(), 0);
}

/// A stop is the owner's own: nothing that waits is told while it stands.
#[tokio::test]
async fn nothing_that_waits_is_told_under_a_stop() {
    let pool = ferryx_hub_core::storage::memory().await.unwrap();
    pinned_goal(&pool, "provider/large").await;
    goal_waits(&pool, Some("over the limit")).await;
    assert_eq!(waiting_here(&pool).await.len(), 1);
    ferryx_hub_engine::supervisor::owner_commands::stop_all(&pool)
        .await
        .unwrap();
    assert!(waiting_here(&pool).await.is_empty());
    resume(&pool).await.unwrap();
    goal_waits(&pool, Some(STOPPED)).await;
    assert!(waiting_here(&pool).await.is_empty());
}

/// Each chat with a message that got no answer has a line of its own, kept until it is
/// delivered. What the owner stopped himself is not reported back.
#[tokio::test]
async fn each_unanswered_chat_is_kept_until_it_is_told() {
    use ferryx_hub_engine::chat::session::SessionKey;
    let pool = ferryx_hub_core::storage::memory().await.unwrap();
    let chat = |channel: &str| SessionKey::new("slack", Some("T1"), channel, None::<&str>, "U");
    for channel in ["C1", "C2"] {
        tell_chat_unanswered(&pool, &chat(channel), "over the limit")
            .await
            .unwrap();
    }
    tell_chat_unanswered(&pool, &chat("C3"), STOPPED)
        .await
        .unwrap();
    assert!(waiting_here(&pool).await.is_empty());
    assert_eq!(waiting_notices(&pool).await.unwrap().len(), 2);
    assert_eq!(send_notices(&pool, "slack:C:U").await.unwrap(), 2);
    drop_ended_waits(&pool).await.unwrap();
    let posts = unposted(&pool).await;
    assert_eq!(posts.len(), 2, "{posts:?}");
    assert!(posts[0].contains("C1") && posts[1].contains("C2"));
}

/// The day's end of a job that was to be tried again is told besides, not taken for the same.
#[tokio::test]
async fn that_a_held_job_is_over_is_told_after_that_it_waits() {
    let pool = ferryx_hub_core::storage::memory().await.unwrap();
    for again in [true, true, false] {
        tell_job_held(&pool, "digest", "over the limit", again)
            .await
            .unwrap();
    }
    let lines = waiting_notices(&pool).await.unwrap();
    let over = |key: &str| key.ends_with(":over");
    assert_eq!(lines.iter().filter(|(key, _)| over(key)).count(), 1);
    assert!(lines.iter().any(|(key, _)| !over(key)), "{lines:?}");
}

/// The skipped runs of a recurring job are events: each is kept and sent, however late.
#[tokio::test]
async fn each_skipped_run_is_sent_however_late() {
    let pool = ferryx_hub_core::storage::memory().await.unwrap();
    for day in ["01", "03", "02"] {
        let key = format!("held-job:digest:2026-01-{day}");
        assert!(!take_notice(&pool, &key, "held").await.unwrap());
        assert_eq!(send_notices(&pool, "slack:C:U").await.unwrap(), 1, "{key}");
        assert_eq!(send_notices(&pool, "slack:C:U").await.unwrap(), 0, "{key}");
    }
    assert_eq!(unposted(&pool).await.len(), 3);
}

/// An event is told however late, with its time.
#[tokio::test]
async fn a_line_about_an_event_names_its_time() {
    let pool = ferryx_hub_core::storage::memory().await.unwrap();
    let day = || ferryx_hub_core::locale::current().format(chrono::Utc::now(), "%Y-%m-%d");
    let date = |day: String| day.split(' ').next().unwrap().to_owned();
    let before = date(day());
    tell_job_cut_short(&pool, "digest", "run-1", "out of quota")
        .await
        .unwrap();
    fence_overage(&pool, "harness:omo", "overage", 1)
        .await
        .unwrap();
    let after = date(day());
    let waiting = waiting_notices(&pool).await.unwrap();
    assert_eq!(waiting.len(), 2);
    for (_, text) in waiting {
        assert!(text.contains(&before) || text.contains(&after), "{text}");
        assert!(!undated(&text).contains(&before), "{text}");
    }
    assert_eq!(send_notices(&pool, "slack:C:U").await.unwrap(), 2);
}

/// The withdrawn message of a line may be pruned before this computer holds the bot again: the
/// line is queued anew.
#[tokio::test]
async fn a_line_whose_withdrawn_message_was_pruned_is_still_sent() {
    let pool = ferryx_hub_core::storage::memory().await.unwrap();
    tell_job_cut_short(&pool, "digest", "run-1", "out of quota")
        .await
        .unwrap();
    send_notices(&pool, "slack:C:U").await.unwrap();
    assert!(!withdraw_notices(&pool).await.unwrap());
    sqlx::query("DELETE FROM chat_outbox")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(send_notices(&pool, "slack:C:U").await.unwrap(), 1);
    let queued: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM chat_outbox")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(queued, 1);
}

/// A line that is being posted, or whose post has no known outcome, is not handed on.
#[tokio::test]
async fn a_line_that_may_be_posted_is_not_handed_on() {
    let pool = ferryx_hub_core::storage::memory().await.unwrap();
    tell_job_cut_short(&pool, "digest", "run-1", "out of quota")
        .await
        .unwrap();
    send_notices(&pool, "slack:C:U").await.unwrap();
    for (year, posting) in [(2999, true), (2020, false)] {
        sqlx::query(
            "UPDATE chat_outbox SET send_claim = 'c', send_inflight = 0, send_claim_until = ?",
        )
        .bind(format!("{year}-01-01T00:00:00Z"))
        .execute(&pool)
        .await
        .unwrap();
        assert_eq!(withdraw_notices(&pool).await.unwrap(), posting);
        assert!(waiting_notices(&pool).await.unwrap().is_empty());
    }
}

#[tokio::test]
async fn a_line_of_a_standby_is_kept_once_and_its_fence_is_lifted_once() {
    let pool = ferryx_hub_core::storage::memory().await.unwrap();
    for _ in 0..2 {
        let told = take_notice(&pool, "fence:omo:m-s:1", "fenced").await;
        assert!(!told.unwrap());
    }
    assert_eq!(waiting_notices(&pool).await.unwrap().len(), 1);
    assert!(harness_fenced(&pool).await.unwrap());
    assert!(resume(&pool).await.unwrap());
    // The same line offered again is no new fence, and nobody is told of a lifted one.
    let told = take_notice(&pool, "fence:omo:m-s:1", "fenced").await;
    assert!(told.unwrap());
    assert!(waiting_notices(&pool).await.unwrap().is_empty());
    assert!(!harness_fenced(&pool).await.unwrap());
    assert!(!resume(&pool).await.unwrap());
    // Another harness of that computer, fenced later.
    take_notice(&pool, "fence:claude:m-s:2", "fenced")
        .await
        .unwrap();
    assert!(resume(&pool).await.unwrap());
}

/// A messenger that takes a post once `open` lets it.
struct Messenger {
    asked: tokio::sync::Notify,
    open: tokio::sync::Semaphore,
    taken: std::sync::atomic::AtomicUsize,
}

impl Messenger {
    fn new(open: usize) -> std::sync::Arc<Self> {
        std::sync::Arc::new(Self {
            asked: tokio::sync::Notify::new(),
            open: tokio::sync::Semaphore::new(open),
            taken: std::sync::atomic::AtomicUsize::new(0),
        })
    }
}

#[async_trait::async_trait]
impl ferryx_hub_engine::chat::router::Outbound for Messenger {
    async fn send(
        &self,
        _session: &ferryx_hub_engine::chat::session::SessionKey,
        _text: &str,
    ) -> Result<()> {
        self.asked.notify_one();
        self.open.acquire().await.unwrap().forget();
        self.taken.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }
}

/// The answer that takes a standby's line says that it is delivered as soon as the messenger
/// took it. One that takes too long is answered "not yet" and still posted, once.
#[tokio::test]
async fn a_standby_hears_of_the_delivery_with_the_answer_that_takes_its_line() {
    use ferryx_hub_engine::chat::session::SessionKey;
    use std::time::Duration;
    const LONG: Duration = Duration::from_secs(30);
    let owner = SessionKey::new("slack", None::<String>, "U", None::<String>, "U");
    let owner = owner.storage_key();
    for slow in [false, true] {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        let messenger = Messenger::new(usize::from(!slow));
        let offer = async |within: Duration| {
            let taken = take_notice(&pool, "cut-job:digest:r", "cut short").await;
            if taken.unwrap() {
                return true;
            }
            let answer = deliver_notice(&pool, &owner, "cut-job:digest:r", within);
            let answer =
                ferryx_hub_engine::chat::reply::with_transport(messenger.clone(), answer).await;
            answer.unwrap()
        };
        if slow {
            assert!(!offer(Duration::ZERO).await);
            let asked = tokio::time::timeout(LONG, messenger.asked.notified());
            asked.await.expect("the line is posted all the same");
            messenger.open.add_permits(1);
        }
        for _ in 0..2 {
            assert!(offer(LONG).await);
        }
        let taken = messenger.taken.load(std::sync::atomic::Ordering::SeqCst);
        assert_eq!(taken, 1);
        assert!(waiting_notices(&pool).await.unwrap().is_empty());
    }
}

#[tokio::test]
async fn quota_block_emits_one_lead_notice_and_marks_the_lane() {
    let pool = ferryx_hub_core::storage::memory().await.unwrap();
    ferryx_hub_engine::lanes::state::insert_lane(&pool, "ledger", "ledger", "lead", "/tmp", "done")
        .await
        .unwrap();
    assert!(mark_quota_blocked(&pool, "ledger", "429", 10)
        .await
        .unwrap());
    assert!(!mark_quota_blocked(&pool, "ledger", "429", 20)
        .await
        .unwrap());
    assert!(lane_quota_blocked(&pool, "ledger").await);
    assert!(session_quota_blocked(&pool, "lead").await);
    let kind: Vec<String> =
        sqlx::query_scalar("SELECT kind FROM lane_events WHERE lane_key = 'ledger'")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(kind, vec![QUOTA_NOTICE_EVENT.to_owned()]);
}

/// How many times the lead was told of a used-up quota.
async fn quota_notices(pool: &SqlitePool) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM lane_events WHERE kind = ?")
        .bind(QUOTA_NOTICE_EVENT)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// The owner's "resume" lifts the block of a lane and says so. A block after it is told again.
#[tokio::test]
async fn a_resume_lifts_the_quota_block_of_a_lane() {
    let pool = ferryx_hub_core::storage::memory().await.unwrap();
    let goal = pinned_goal(&pool, "provider/large").await;
    for told in [1, 2] {
        observe_failure(&pool, "h", Some(&goal), "Credit balance is too low")
            .await
            .unwrap();
        assert!(lane_quota_blocked(&pool, "ledger").await);
        assert_eq!(quota_notices(&pool).await, told);
        assert!(resume(&pool).await.unwrap());
        assert!(!lane_quota_blocked(&pool, "ledger").await);
        assert!(!session_quota_blocked(&pool, "lead").await);
        assert!(!resume(&pool).await.unwrap());
    }
}

/// A later check of the task that succeeds lifts the block of its lane; one of no task does
/// not.
#[tokio::test]
async fn a_later_check_that_succeeds_lifts_the_quota_block_of_its_lane() {
    use ferryx_hub_engine::supervisor::core_agent::SupervisorCore;
    use ferryx_hub_engine::usage::CallCause;
    let pool = ferryx_hub_core::storage::memory().await.unwrap();
    let goal = pinned_goal(&pool, "provider/large").await;
    set_pinned_model(&pool, "ledger", None).await.unwrap();
    let (core, _, _data) = ferryx_hub_engine::supervisor::fake_core_host::core(&pool).await;
    let check = async |cause: CallCause, prompt: &str| {
        let asked = core.decide(prompt, std::time::Duration::from_secs(30));
        ferryx_hub_engine::usage::with_cause(cause, asked)
            .await
            .is_ok()
    };
    let graded = || CallCause::new("wake:turn_settled").goal(&goal, None);
    assert!(!check(graded(), "OVER_QUOTA").await);
    assert!(lane_quota_blocked(&pool, "ledger").await);
    assert!(check(CallCause::new("judge:inbox_class"), "sort").await);
    assert!(lane_quota_blocked(&pool, "ledger").await);
    assert!(check(graded(), "grade").await);
    assert!(!lane_quota_blocked(&pool, "ledger").await);
    assert!(!session_quota_blocked(&pool, "lead").await);
}

/// A lane whose checks the fallback does after the core met its limit is not blocked, and its
/// lead is told of the limit once, until a check meets none.
#[tokio::test]
async fn a_fallback_lifts_the_quota_block_without_a_notice_for_each_check() {
    let pool = ferryx_hub_core::storage::memory().await.unwrap();
    let goal = pinned_goal(&pool, "provider/large").await;
    for (met_limit, told) in [(true, 1), (true, 1), (false, 1), (true, 2)] {
        observe_failure(&pool, "h", Some(&goal), "429 quota exceeded")
            .await
            .unwrap();
        assert_eq!(quota_notices(&pool).await, told);
        observe_success(&pool, &goal, met_limit).await.unwrap();
        assert!(!lane_quota_blocked(&pool, "ledger").await);
    }
}

/// A goal in a lane pinned to `model`; its id is the same in every database.
async fn pinned_goal(pool: &SqlitePool, model: &str) -> String {
    let identity = ferryx_hub_engine::supervisor::ensure_identity(pool, "owner")
        .await
        .unwrap();
    ferryx_hub_engine::supervisor::create_project(
        pool,
        &identity.supervisor_id,
        "repo",
        "git:repo",
    )
    .await
    .unwrap();
    ferryx_hub_engine::lanes::state::insert_lane(pool, "ledger", "ledger", "lead", "/tmp", "done")
        .await
        .unwrap();
    set_pinned_model(pool, "ledger", Some(model)).await.unwrap();
    sqlx::query(
        "INSERT INTO lane_goal(lane_key, updated_at) VALUES('ledger', '2026-01-01T00:00:00Z')",
    )
    .execute(pool)
    .await
    .unwrap();
    let goal = "5b0e4c1e-7a2f-4d0c-9a53-0c1d2e3f4a5b".to_owned();
    sqlx::query(
            "INSERT INTO supervisor_goals(goal_id, supervisor_id, project_id, lane_key, owner_principal, run_state, created_at, updated_at)
             SELECT ?, i.supervisor_id, p.project_id, 'ledger', i.owner_principal, 'ready', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z'
             FROM supervisor_identity i JOIN supervisor_projects p ON p.supervisor_id = i.supervisor_id",
        )
        .bind(&goal)
        .execute(pool)
        .await
        .unwrap();
    goal
}

#[tokio::test]
async fn a_pinned_lane_requests_its_model_or_does_not_run() {
    let pool = ferryx_hub_core::storage::memory().await.unwrap();
    const PIN: &str = "provider/large";
    assert_eq!(model_for(&pool, None, "h", &[]).await.unwrap(), Ok(None));
    let goal = pinned_goal(&pool, PIN).await;
    let model = |listed: Vec<String>| {
        let (pool, goal) = (pool.clone(), goal.clone());
        async move { model_for(&pool, Some(&goal), "h", &listed).await.unwrap() }
    };
    assert_eq!(model(vec![PIN.into()]).await, Ok(Some(PIN.to_owned())));
    let refused = model(vec!["provider/small".into()]).await.unwrap_err();
    assert!(refused.starts_with("MODEL_PIN_MISMATCH"), "{refused}");
}

#[tokio::test]
async fn a_lane_pin_is_persisted_and_read_back() {
    let pool = ferryx_hub_core::storage::memory().await.unwrap();
    ferryx_hub_engine::lanes::state::insert_lane(&pool, "ledger", "ledger", "lead", "/tmp", "done")
        .await
        .unwrap();
    assert_eq!(pinned_model(&pool, "ledger").await.unwrap(), None);
    set_pinned_model(&pool, "ledger", Some("mahoquot/gpt-6-astra"))
        .await
        .unwrap();
    assert_eq!(
        pinned_model(&pool, "ledger").await.unwrap().as_deref(),
        Some("mahoquot/gpt-6-astra")
    );
    set_pinned_model(&pool, "ledger", None).await.unwrap();
    assert_eq!(pinned_model(&pool, "ledger").await.unwrap(), None);
}

#[test]
fn free_text_spend_offers_are_recognized() {
    assert!(text_offers_spend("please Enable overage billing now"));
    assert!(text_offers_spend("buy credit to continue"));
    assert!(!text_offers_spend("the model answered with a summary"));
}

/// m2: a buying verb and the word "credit" offer a purchase only with money or what the credits
/// pay for in the same sentence; "top up" is a phrase. On the old rule "add" and "credit" alone
/// were a purchase, so a README question stopped the worker that asked it.
#[test]
fn only_an_offer_of_paid_credits_is_a_purchase() {
    for words in [
        "Extra usage is exhausted. Buy $20 of usage credits now?",
        "Add $10 credit to your account?",
        "Top up your balance to keep working?",
        "Purchase 500 API credits?",
    ] {
        assert_eq!(
            classify(&offer("d-2", words)),
            Some(Refusal::CreditPurchase),
            "{words}"
        );
    }
    for words in [
        "Should I add a Credits section to the README?",
        "Add credits to the footer of the page?",
        "Which credit card form should I add a field to?",
    ] {
        assert_eq!(classify(&offer("d-3", words)), None, "{words}");
    }
}

#[test]
fn account_switch_requires_owner_chain_or_manual_launch() {
    let chain = vec!["primary".to_owned(), "secondary".to_owned()];
    assert_eq!(
        authorize_account_switch("unit-test-provider", "secondary", &[], false),
        Err(Refusal::AccountSwitch)
    );
    assert_eq!(account_fallback_chain("unit-test-provider", &chain), chain);
    assert_eq!(
        authorize_account_switch("unit-test-provider", "secondary", &chain, false),
        Ok(())
    );
    assert_eq!(
        authorize_account_switch("unit-test-provider", "other", &chain, false),
        Err(Refusal::AccountSwitch)
    );
    assert_eq!(
        authorize_account_switch("unit-test-provider", "other", &[], true),
        Ok(())
    );
    assert!(refuse(Refusal::CreditPurchase).is_err());
    assert!(refuse(Refusal::QuotaReset).is_err());
    assert!(refuse(Refusal::OverageEnable).is_err());
}

#[tokio::test]
async fn summary_and_account_migrations_upgrade_from_0074() {
    let pool = ferryx_hub_core::storage::memory().await.unwrap();
    for table in [
        "session_summaries",
        "summary_spend_ledger",
        "account_routing_state",
        "account_routing_events",
    ] {
        sqlx::query(&format!("DROP TABLE {table}"))
            .execute(&pool)
            .await
            .unwrap();
    }
    // A database migrated by a build without 0075/0076 already ran every later migration
    // (0077+ ship on both lines): only these two are missing, and sqlx applies them out of
    // order without re-running the later ones.
    sqlx::query("DELETE FROM _sqlx_migrations WHERE version IN (75, 76)")
        .execute(&pool)
        .await
        .unwrap();
    ferryx_hub_core::storage::migrator()
        .run(&pool)
        .await
        .unwrap();
    let count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM _sqlx_migrations WHERE version IN (75,76)")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(count, 2);
    assert!(sqlx::query(
        "INSERT INTO summary_spend_ledger VALUES ('bad','2026-12-10','s',1,NULL,'invalid',0)"
    )
    .execute(&pool)
    .await
    .is_err());
    sqlx::query("INSERT INTO account_routing_state(provider, updated_at_ms) VALUES ('test',0)")
        .execute(&pool)
        .await
        .unwrap();
    let cursor: i64 = sqlx::query_scalar("SELECT round_robin_cursor FROM account_routing_state")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(cursor, 0);
}

#[tokio::test]
async fn concurrent_summary_reservations_cannot_exceed_daily_cap() {
    let pool = ferryx_hub_core::storage::memory().await.unwrap();
    let (a, b) = tokio::join!(
        reserve_summary_budget(&pool, "a", "2026-12-10", "s", 600_000, 0, None),
        reserve_summary_budget(&pool, "b", "2026-12-10", "s", 600_000, 0, None),
    );
    assert_eq!(usize::from(a.is_ok()) + usize::from(b.is_ok()), 1);
    assert!(
        matches!(a, Err(SummaryBudgetError::DailyCapExceeded))
            || matches!(b, Err(SummaryBudgetError::DailyCapExceeded))
    );
    let total: i64 = sqlx::query_scalar("SELECT SUM(reserved_microusd) FROM summary_spend_ledger")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(total, 600_000);
}

#[tokio::test]
async fn summary_judge_cap_counts_outstanding_reservations() {
    let pool = ferryx_hub_core::storage::memory().await.unwrap();
    reserve_summary_budget(&pool, "a", "day", "s", 300_000, 0, Some(500_000))
        .await
        .unwrap();
    assert!(matches!(
        reserve_summary_budget(&pool, "b", "day", "s", 300_000, 0, Some(500_000)).await,
        Err(SummaryBudgetError::JudgeCapExceeded)
    ));
    release_summary_budget(&pool, "a").await.unwrap();
    reserve_summary_budget(&pool, "b", "day", "s", 300_000, 0, Some(500_000))
        .await
        .unwrap();
    assert!(matches!(
        settle_summary_budget(&pool, "b", 300_001).await,
        Err(SummaryBudgetError::InvalidReservation)
    ));
    settle_summary_budget(&pool, "b", 200_000).await.unwrap();
    release_summary_budget(&pool, "b").await.unwrap();
    let row: (String, i64) = sqlx::query_as(
        "SELECT status, settled_microusd FROM summary_spend_ledger WHERE reservation_id = 'b'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(row, ("settled".to_owned(), 200_000));
    assert!(matches!(
        reserve_summary_budget(&pool, "c", "day", "s", 800_001, 0, None).await,
        Err(SummaryBudgetError::DailyCapExceeded)
    ));
    reserve_summary_budget(&pool, "c", "tomorrow", "s", 800_001, 0, None)
        .await
        .unwrap();
}

#[tokio::test]
async fn unknown_summary_pricing_leaves_no_reservation() {
    let pool = ferryx_hub_core::storage::memory().await.unwrap();
    let dispatch = async {
        let estimate = estimate_summary_cost_microusd("unknown/model", 10, 10)?;
        reserve_summary_budget(&pool, "unknown", "day", "s", estimate, 0, None).await
    }
    .await;
    assert!(matches!(
        dispatch,
        Err(SummaryBudgetError::UnknownModelPricing)
    ));
    assert_eq!(
        estimate_summary_cost_microusd("openai/gpt-4o-mini", 1_000_000, 1_000_000).unwrap(),
        750_000
    );
    assert_eq!(
        estimate_summary_cost_microusd("openai/gpt-4o-mini", 1, 0).unwrap(),
        1
    );
    assert!(matches!(
        estimate_summary_cost_microusd("openai/gpt-4o-mini", u64::MAX, u64::MAX),
        Err(SummaryBudgetError::InvalidCost)
    ));
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM summary_spend_ledger")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, 0);
}

#[tokio::test]
async fn the_hub_wide_model_is_kept_from_a_harness_that_does_not_take_it() {
    let pool = ferryx_hub_core::storage::memory().await.unwrap();
    let listed = ["gemini-4-neon-high".to_owned()];
    let model = |name: &str| Some(name.to_owned());
    for _ in 0..2 {
        let given = hub_model_for(&pool, "agy", &listed, model("claude-opus-5-5"));
        assert_eq!(given.await.unwrap(), None);
    }
    let given = hub_model_for(&pool, "claude", &[], model("claude-opus-5-5"));
    assert_eq!(given.await.unwrap(), model("claude-opus-5-5"));
    assert_eq!(
        hub_model_for(&pool, "agy", &listed, None).await.unwrap(),
        None
    );
    let told: Vec<String> =
        sqlx::query_scalar("SELECT value FROM hub_meta WHERE instr(key, 'hub-model:') > 0")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(told.len(), 1, "{told:?}");
}

#[tokio::test]
async fn failed_reservation_rolls_back_and_releases_connection() {
    let pool = ferryx_hub_core::storage::memory().await.unwrap();
    reserve_summary_budget(&pool, "a", "day", "s", 1, 0, None)
        .await
        .unwrap();
    assert!(matches!(
        reserve_summary_budget(&pool, "a", "day", "s", 1, 0, None).await,
        Err(SummaryBudgetError::Database(_))
    ));
    assert!(matches!(
        reserve_summary_budget(&pool, "negative", "day", "s", -1, 0, None).await,
        Err(SummaryBudgetError::InvalidCost)
    ));
    reserve_summary_budget(&pool, "b", "day", "s", 1, 0, None)
        .await
        .unwrap();
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM summary_spend_ledger")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, 2);
}
