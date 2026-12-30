//! origin/main behaviour of owner turns that the pane route restores (rows P1-P11 of the parity
//! audit), through the real route over the fake daemon.

use super::super::parity::{insert_fallback, kept_line, read_fallback, Fallback};
use super::*;
use crate::supervisor::core_agent::{save_settings, CoreChoice, CoreSettings};
use crate::supervisor::turns::TurnRecord;

/// The owner's learnable words queued for memory, by source id.
async fn taught(pool: &SqlitePool) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT source_id FROM supervisor_memory_sources WHERE action = 'ingest' ORDER BY rowid",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

/// (answered, turn status) of the owner's obligation for `source` on Slack.
async fn obligation(pool: &SqlitePool, source: &str) -> Option<(bool, String)> {
    sqlx::query_as(
        "SELECT answered_at IS NOT NULL, turn_status FROM owner_answer_obligations
          WHERE adapter = 'slack' AND source_message_id = ?",
    )
    .bind(source)
    .fetch_optional(pool)
    .await
    .unwrap()
}

/// P1: his own words teach owner memory from every surface; a quote, a resume, a repeated
/// request id, another person and a hub event never do.
#[tokio::test]
async fn only_the_owners_own_first_words_teach_his_memory() {
    let rig = rig(true).await;
    let route = route_of(&rig);
    route
        .submit(owner_says("o1", "I prefer pnpm for every project"))
        .await
        .unwrap();
    let repeated = route
        .submit(owner_says("o1", "I prefer pnpm for every project"))
        .await
        .unwrap();
    assert!(repeated.repeated);
    route
        .submit_quoted(owner_says("o2", "I prefer yarn for every project"))
        .await
        .unwrap();
    route
        .submit(owner_says("o1:resume:1", "I prefer bun for every project"))
        .await
        .unwrap();
    route
        .submit(in_thread_from(
            MEMBER,
            "m1",
            "I prefer npm for every project",
        ))
        .await
        .unwrap();
    route
        .submit(event("e1", None, "I prefer deno for every project"))
        .await
        .unwrap();

    let sources = taught(&rig.pool).await;
    assert_eq!(sources.len(), 1, "{sources:?}");
    assert!(sources[0].ends_with(":o1"), "{sources:?}");
}

/// P2: a messenger reply that claims work started while the turn's own tool calls stored nothing
/// is corrected; a failed turn that had already registered something says not to send it again.
#[tokio::test]
async fn a_claim_with_nothing_stored_is_corrected_and_a_failure_names_what_was_kept() {
    let rig = rig(true).await;
    let route = route_of(&rig);
    route
        .submit(in_thread_from(OWNER, "o1", "build the release"))
        .await
        .unwrap();
    route.tick().await.unwrap();
    settle(
        &route,
        &rig.host,
        "o1",
        finished("On it, I started work on the release."),
    )
    .await;
    let told = outbox(&rig.pool).await;
    assert!(
        told.iter()
            .any(|(_, text)| text.contains(crate::chat::owner_reply::NO_GOAL_NOTICE)),
        "{told:?}"
    );

    assert_eq!(kept_line(&TurnRecord::default()), None);
    let queued = TurnRecord {
        queued: true,
        ..TurnRecord::default()
    };
    assert!(kept_line(&queued).is_some());
    let corrected = TurnRecord {
        corrected: vec![("g1".to_owned(), 2)],
        ..TurnRecord::default()
    };
    assert!(kept_line(&corrected).is_some());
}

/// P3: quick owner messages, one steered into the running turn, each end with an answer or a
/// stated outcome, so no continuation turn is needed for them.
#[tokio::test]
async fn quick_owner_messages_each_end_answered_without_a_continuation() {
    let rig = rig(true).await;
    let route = route_of(&rig);
    route
        .submit(in_thread_from(OWNER, "o1", "build it"))
        .await
        .unwrap();
    route.tick().await.unwrap();
    route
        .steer(in_thread_from(OWNER, "o2", "and lint it"))
        .await
        .unwrap();
    route
        .submit(in_thread_from(OWNER, "o3", "then deploy it"))
        .await
        .unwrap();

    rig.host.set_result("o2", finished("built and linted"));
    route.tick().await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), route.wake.notified())
        .await
        .expect("the result task wakes the route");
    route.tick().await.unwrap();
    route.tick().await.unwrap();
    settle(&route, &rig.host, "o3", finished("deployed")).await;

    for id in ["o1", "o2", "o3"] {
        assert_eq!(state_of(&route, id).await, MessageState::Finished, "{id}");
    }
    let open: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM owner_answer_obligations WHERE answered_at IS NULL",
    )
    .fetch_one(&rig.pool)
    .await
    .unwrap();
    assert_eq!(open, 0, "no message is left for a continuation to answer");
    let told = outbox(&rig.pool).await;
    assert!(
        told.iter()
            .any(|(_, text)| text.contains("built and linted")),
        "{told:?}"
    );
    assert!(
        told.iter().any(|(_, text)| text.contains("deployed")),
        "{told:?}"
    );
}

/// P4: an owner messenger message opens its obligation (holding and progress lines), which runs
/// with the turn and is answered by the one reply the route posts.
#[tokio::test]
async fn an_owner_messenger_message_holds_an_obligation_answered_once() {
    let rig = rig(true).await;
    let route = route_of(&rig);
    route
        .submit(in_thread_from(OWNER, "o1", "check the deploy"))
        .await
        .unwrap();
    assert_eq!(
        obligation(&rig.pool, "o1")
            .await
            .map(|(answered, _)| answered),
        Some(false)
    );
    route.tick().await.unwrap();
    assert_eq!(
        obligation(&rig.pool, "o1")
            .await
            .map(|(_, status)| status)
            .as_deref(),
        Some("running")
    );
    settle(&route, &rig.host, "o1", finished("the deploy is green")).await;
    assert_eq!(
        obligation(&rig.pool, "o1")
            .await
            .map(|(answered, _)| answered),
        Some(true)
    );
    let told = outbox(&rig.pool).await;
    assert_eq!(
        told.iter()
            .filter(|(_, text)| text.contains("the deploy is green"))
            .count(),
        1,
        "{told:?}"
    );
    route
        .submit(in_thread_from(MEMBER, "m1", "and me?"))
        .await
        .unwrap();
    assert_eq!(
        obligation(&rig.pool, "m1").await,
        None,
        "another person's message holds none"
    );
}

/// The holding lines of one request, each check of the timer let through by the test.
struct Lines {
    texts: std::sync::Mutex<Vec<String>>,
    checks: std::sync::atomic::AtomicUsize,
    parked: tokio::sync::Notify,
    go: tokio::sync::Semaphore,
}

impl Default for Lines {
    fn default() -> Self {
        Self {
            texts: Default::default(),
            checks: Default::default(),
            parked: Default::default(),
            go: tokio::sync::Semaphore::new(0),
        }
    }
}

#[async_trait::async_trait]
impl crate::supervisor::obligations::ObligationNotifier for Lines {
    async fn send_holding(
        &self,
        _ob: &crate::supervisor::obligations::Obligation,
        text: &str,
    ) -> crate::error::Result<bool> {
        self.texts.lock().unwrap().push(text.to_owned());
        Ok(true)
    }

    async fn wait_for(&self, _duration: Duration) {
        self.checks
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.parked.notify_one();
        self.go.acquire().await.unwrap().forget();
    }
}

impl Lines {
    /// Lets the timer check once and returns when it waits for the next check.
    async fn check(&self) {
        // Wait until the timer has parked at `wait_for` before letting it run one check, so
        // `before` never observes 0 and returns while `send_holding` has not run yet.
        tokio::time::timeout(Duration::from_secs(10), async {
            while self.checks.load(std::sync::atomic::Ordering::SeqCst) == 0 {
                self.parked.notified().await;
            }
        })
        .await
        .expect("the timer parked before its first check");
        let before = self.checks.load(std::sync::atomic::Ordering::SeqCst);
        self.go.add_permits(1);
        tokio::time::timeout(Duration::from_secs(10), async {
            while self.checks.load(std::sync::atomic::Ordering::SeqCst) <= before {
                self.parked.notified().await;
            }
        })
        .await
        .expect("the timer checked and waits again");
    }

    fn texts(&self) -> Vec<String> {
        self.texts.lock().unwrap().clone()
    }
}

/// R10: while the owner's messenger message is not typed, its holding line says why in the app's
/// words (the agent starting, a screen it does not recognise), once per reason; "still thinking"
/// only once it is typed. The old line said "still thinking" every minute whatever held it.
#[tokio::test]
async fn a_holding_line_says_why_the_message_is_not_typed_once_per_reason() {
    use crate::supervisor::obligations::run_obligation_timer;
    let rig = rig(true).await;
    let route = route_of(&rig);
    rig.host.state().answers.push_back(Handover::Queued {
        reason: "AGENT_BOOTING".to_owned(),
    });
    route
        .submit(in_thread_from(OWNER, "o1", "check the deploy"))
        .await
        .unwrap();
    route.tick().await.unwrap();
    assert_eq!(state_of(&route, "o1").await, MessageState::Handed);
    let id: i64 = sqlx::query_scalar(
        "SELECT id FROM owner_answer_obligations WHERE source_message_id = 'o1'",
    )
    .fetch_one(&rig.pool)
    .await
    .unwrap();
    let lines = Arc::new(Lines::default());
    let timer = tokio::spawn(run_obligation_timer(rig.pool.clone(), id, lines.clone()));
    lines.check().await;
    // The app's words for AGENT_BOOTING and SCREEN_UNRECOGNIZED (ui/src/lib/queueReasons.json).
    let told = lines.texts();
    assert_eq!(told.len(), 1, "{told:?}");
    assert!(told[0].contains("The agent is starting"), "{told:?}");
    lines.check().await;
    assert_eq!(lines.texts().len(), 1, "the same reason is told once");

    rig.host.state().queue.get_mut("o1").unwrap().1 = Handover::Queued {
        reason: "SCREEN_UNRECOGNIZED".to_owned(),
    };
    route.tick().await.unwrap();
    lines.check().await;
    let told = lines.texts();
    assert_eq!(told.len(), 2, "{told:?}");
    assert!(told[1].contains("Open the pane and look"), "{told:?}");

    rig.host.type_queued("o1");
    route.tick().await.unwrap();
    assert_eq!(state_of(&route, "o1").await, MessageState::Typed);
    lines.go.add_permits(1);
    tokio::time::timeout(Duration::from_secs(10), timer)
        .await
        .expect("the third line ends the holding lines")
        .unwrap()
        .unwrap();
    let told = lines.texts();
    assert_eq!(told.len(), 3, "{told:?}");
    assert!(told[2].starts_with("Still thinking"), "{told:?}");
}

async fn drop_obligation(pool: &SqlitePool, source: &str) {
    sqlx::query("DELETE FROM owner_answer_obligations WHERE source_message_id = ?")
        .bind(source)
        .execute(pool)
        .await
        .unwrap();
}

/// P4: a message another task already ran and answered before its obligation opened gets an
/// answered obligation, so no holding line follows its answer.
#[tokio::test]
async fn an_obligation_opened_after_its_answer_is_answered_at_once() {
    let rig = rig(true).await;
    let route = route_of(&rig);
    route
        .submit(in_thread_from(OWNER, "o1", "check the deploy"))
        .await
        .unwrap();
    drop_obligation(&rig.pool, "o1").await;
    route.tick().await.unwrap();
    settle(&route, &rig.host, "o1", finished("the deploy is green")).await;
    let row = route.row("o1").await.unwrap().unwrap();
    route.open_obligation(&row).await;
    assert_eq!(
        obligation(&rig.pool, "o1")
            .await
            .map(|(answered, _)| answered),
        Some(true)
    );
}

/// P4: a crash between a message's store and its obligation does not lose the obligation.
#[tokio::test]
async fn an_obligation_a_crash_left_unopened_is_opened_by_the_next_pass() {
    let rig = rig(true).await;
    let route = route_of(&rig);
    route
        .submit(in_thread_from(OWNER, "o1", "check the deploy"))
        .await
        .unwrap();
    drop_obligation(&rig.pool, "o1").await;
    sqlx::query("UPDATE supervisor_messages SET accepted_at = '2000-01-01T00:00:00.000Z' WHERE request_id = 'o1'")
        .execute(&rig.pool)
        .await
        .unwrap();
    route.tick().await.unwrap();
    assert_eq!(
        obligation(&rig.pool, "o1")
            .await
            .map(|(answered, _)| answered),
        Some(false)
    );
    settle(&route, &rig.host, "o1", finished("the deploy is green")).await;
    assert_eq!(
        obligation(&rig.pool, "o1")
            .await
            .map(|(answered, _)| answered),
        Some(true)
    );
}

/// P5: each conversation turn is one model call, which role health reads.
#[tokio::test]
async fn each_conversation_turn_is_logged_as_one_model_call() {
    let rig = rig(true).await;
    let route = route_of(&rig);
    route.submit(owner_says("o1", "hello")).await.unwrap();
    route.tick().await.unwrap();
    settle(
        &route,
        &rig.host,
        "o1",
        TurnOutcome::Finished {
            text: "hi".to_owned(),
            truncated: false,
            usage: Some(1234),
        },
    )
    .await;
    let calls: Vec<(String, String, Option<i64>)> = sqlx::query_as(
        "SELECT role, outcome, total_tokens FROM supervisor_model_calls ORDER BY rowid",
    )
    .fetch_all(&rig.pool)
    .await
    .unwrap();
    assert_eq!(
        calls,
        vec![("conversation".to_owned(), "ok".to_owned(), Some(1234))]
    );
}

async fn set_fallback(pool: &SqlitePool, model: &str) {
    save_settings(
        pool,
        &CoreSettings {
            core: CoreChoice {
                harness: "mhc".to_owned(),
                model: None,
            },
            fallback: Some(CoreChoice {
                harness: "mhc".to_owned(),
                model: Some(model.to_owned()),
            }),
        },
    )
    .await
    .unwrap();
}

fn agent_failed() -> TurnOutcome {
    TurnOutcome::Failed {
        code: "AGENT_FAILED".to_owned(),
        message: "upstream 500".to_owned(),
    }
}

/// M-3: when the fallback fails too, the sender reads that neither answered, with both failures,
/// and never that the fallback answered. On the old code the note "X did not answer; Y answered."
/// was stored at hand-over and the post named only the fallback's own failure.
#[tokio::test]
async fn a_fallback_that_fails_too_says_both_failed_and_why() {
    let rig = rig(true).await;
    set_fallback(&rig.pool, "backup-model").await;
    let route = route_of(&rig);
    route
        .submit(in_thread_from(OWNER, "o1", "summarize the day"))
        .await
        .unwrap();
    route.tick().await.unwrap();
    settle(&route, &rig.host, "o1", agent_failed()).await;
    route.tick().await.unwrap();
    let failed_too = TurnOutcome::Failed {
        code: "AGENT_FAILED".to_owned(),
        message: "model offline".to_owned(),
    };
    settle(&route, &rig.host, "o1:fallback", failed_too).await;

    let told = outbox(&rig.pool).await;
    let both = told
        .iter()
        .find(|(_, text)| text.contains("model offline"))
        .unwrap_or_else(|| panic!("{told:?}"));
    let neither = crate::locale::text("아무도 답하지 못했습니다", "neither answered");
    assert!(both.1.contains("upstream 500"), "{both:?}");
    assert!(both.1.contains(&neither), "{both:?}");
    let claimed = crate::locale::text("대신 답했습니다", " answered.");
    assert!(
        !told.iter().any(|(_, text)| text.contains(&claimed)),
        "nobody is said to have answered: {told:?}"
    );
    let shown = route.message("o1").await.unwrap().unwrap();
    let reply = shown.reply.unwrap_or_default();
    assert!(reply.contains(&neither), "{reply}");
}

/// P7: when the configured agent fails and the owner set a fallback, the fallback answers, the
/// reply says so, and the session gets its own agent back.
#[tokio::test]
async fn the_owners_fallback_answers_a_failed_message_and_says_so() {
    let rig = rig(true).await;
    set_fallback(&rig.pool, "backup-model").await;
    let route = route_of(&rig);
    route
        .submit(in_thread_from(OWNER, "o1", "summarize the day"))
        .await
        .unwrap();
    route.tick().await.unwrap();
    settle(&route, &rig.host, "o1", agent_failed()).await;

    assert!(
        route.message("o1:fallback").await.unwrap().is_some(),
        "the fallback got the message"
    );
    route.tick().await.unwrap();
    assert!(handed_ids(&rig.host).contains(&"o1:fallback".to_owned()));
    let launched = rig.host.state().launches.last().cloned().unwrap();
    assert_eq!(launched.model.as_deref(), Some("backup-model"));
    settle(
        &route,
        &rig.host,
        "o1:fallback",
        finished("here is the summary"),
    )
    .await;

    let told = outbox(&rig.pool).await;
    let answer = told
        .iter()
        .find(|(_, text)| text.contains("here is the summary"))
        .unwrap_or_else(|| panic!("{told:?}"));
    assert!(answer.1.contains("backup-model"), "{answer:?}");
    assert!(
        !told.iter().any(|(_, text)| text.contains("upstream 500")),
        "the failure is not posted when the fallback answers: {told:?}"
    );
    let session = route.message("o1").await.unwrap().unwrap().session;
    let row = rig.sessions.load(&session).await.unwrap();
    assert_eq!(row.wanted.model, None, "the session's own choice is back");

    // The app and the phone show one message answered by the other agent, not a failure and a
    // second copy.
    let shown = route.recent(&session, 20).await.unwrap();
    let ids: Vec<&str> = shown
        .iter()
        .map(|message| message.request_id.as_str())
        .collect();
    assert_eq!(ids, ["o1"], "{ids:?}");
    assert_eq!(shown[0].state, MessageState::Finished);
    let reply = shown[0].reply.clone().unwrap_or_default();
    assert!(
        reply.contains("here is the summary") && reply.contains("backup-model"),
        "{reply}"
    );
    assert!(!reply.contains("upstream 500"), "{reply}");
    assert_eq!(
        route.message("o1").await.unwrap().unwrap().reply.as_deref(),
        Some(reply.as_str())
    );
}

/// A Retry pressed on a message whose failed agent passed it to the fallback runs nothing: the
/// fallback's answer is its only answer.
#[tokio::test]
async fn a_retry_of_a_message_the_fallback_answered_answers_nothing_more() {
    let rig = rig(true).await;
    set_fallback(&rig.pool, "backup-model").await;
    let route = route_of(&rig);
    route
        .submit(in_thread_from(OWNER, "o1", "summarize the day"))
        .await
        .unwrap();
    route.tick().await.unwrap();
    settle(&route, &rig.host, "o1", agent_failed()).await;
    route.tick().await.unwrap();
    settle(
        &route,
        &rig.host,
        "o1:fallback",
        finished("here is the summary"),
    )
    .await;
    for pressed in ["o1", "o1:fallback"] {
        assert!(
            !claim_retry(&rig.pool, pressed).await.unwrap(),
            "{pressed}: nothing waits for a retry"
        );
    }
    route.tick().await.unwrap();
    route.tick().await.unwrap();
    assert_eq!(ladder(&rig.pool, "o1").await, 0);
    assert_eq!(copies(&rig.pool, "o1").await, 1, "one fallback copy");
    let answers = outbox(&rig.pool)
        .await
        .into_iter()
        .filter(|(_, text)| text.contains("here is the summary"))
        .count();
    assert_eq!(answers, 1);
}

/// "Send now" of the owner's queued messenger message: it taught his memory and opened its
/// obligation once, when it was stored, joining adds neither again, and it gets its own answer.
/// The pane answers the running turn first, so the joined message is promoted to a turn of its
/// own (`finish_alone_and_promote`) and its obligation is answered when that turn settles.
#[tokio::test]
async fn a_queued_message_sent_now_teaches_and_is_owed_an_answer_once() {
    let rig = rig(true).await;
    let route = route_of(&rig);
    route
        .submit(in_thread_from(OWNER, "o1", "do the work"))
        .await
        .unwrap();
    route.tick().await.unwrap();
    route
        .submit(in_thread_from(
            OWNER,
            "o2",
            "I prefer pnpm for every project",
        ))
        .await
        .unwrap();
    let sent = route
        .steer_queued("o2", &SenderIn::Person(OWNER.to_owned()))
        .await
        .unwrap();
    assert_eq!(sent.joined.as_deref(), Some("o1"));
    settle(&route, &rig.host, "o1", finished("work done")).await;
    assert_eq!(
        obligation(&rig.pool, "o2").await,
        Some((false, "running".to_owned())),
        "the promoted message runs as its own turn"
    );
    settle(&route, &rig.host, "o2", finished("pnpm noted")).await;

    let taught = taught(&rig.pool).await;
    assert_eq!(
        taught
            .iter()
            .filter(|source| source.ends_with(":o2"))
            .count(),
        1,
        "{taught:?}"
    );
    let owed: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM owner_answer_obligations WHERE source_message_id = 'o2'",
    )
    .fetch_one(&rig.pool)
    .await
    .unwrap();
    assert_eq!(owed, 1);
    assert_eq!(
        obligation(&rig.pool, "o2")
            .await
            .map(|(answered, _)| answered),
        Some(true)
    );
    assert_eq!(
        route.message("o1").await.unwrap().unwrap().reply.as_deref(),
        Some("work done")
    );
    assert_eq!(
        route.message("o2").await.unwrap().unwrap().reply.as_deref(),
        Some("pnpm noted")
    );
    let answers = outbox(&rig.pool)
        .await
        .into_iter()
        .filter(|(_, text)| text.contains("pnpm noted"))
        .count();
    assert_eq!(answers, 1);
}

fn backup_choice() -> SessionChoice {
    SessionChoice {
        agent: ferryx_hub_proto::harness::pane_agent("mhc"),
        model: Some("backup-model".to_owned()),
        effort: None,
    }
}

/// Submits the owner's `id` and runs it to its turn; the message's row and its session's row.
async fn typed(rig: &Rig, route: &Messages, id: &str) -> (Row, SessionRow) {
    route
        .submit(in_thread_from(OWNER, id, "summarize the day"))
        .await
        .unwrap();
    route.tick().await.unwrap();
    let row = route.row(id).await.unwrap().unwrap();
    let session = rig.sessions.load(&row.session).await.unwrap();
    (row, session)
}

async fn copies(pool: &SqlitePool, id: &str) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM supervisor_messages WHERE request_id LIKE ?")
        .bind(format!("{id}:fallback%"))
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn ladder(pool: &SqlitePool, id: &str) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM owner_turn_attempts WHERE owner_turn = ?")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// P7: a restart after the fallback was handed over but before the failed message's settle
/// committed reuses that fallback: one answer, no resume, and the owner's own choice kept.
#[tokio::test]
async fn a_crash_after_the_fallback_was_handed_over_reuses_it() {
    let rig = rig(true).await;
    set_fallback(&rig.pool, "backup-model").await;
    let route = route_of(&rig);
    let (leader, session) = typed(&rig, &route, "o1").await;
    let original = session.wanted.clone();
    assert!(route
        .fall_back(&leader, &agent_failed(), None, Some(&session))
        .await
        .is_some());
    // The settle that handed it over never committed; the hub settles the turn again.
    settle(&route, &rig.host, "o1", agent_failed()).await;

    assert_eq!(copies(&rig.pool, "o1").await, 1);
    assert_eq!(
        ladder(&rig.pool, "o1").await,
        0,
        "no resume besides the fallback"
    );
    let kept = read_fallback(&rig.pool, "o1:fallback")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        kept.original, original,
        "the owner's choice is not replaced by the fallback's"
    );
    route.tick().await.unwrap();
    settle(
        &route,
        &rig.host,
        "o1:fallback",
        finished("here is the summary"),
    )
    .await;
    let told = outbox(&rig.pool).await;
    assert!(
        !told.iter().any(|(_, text)| text.contains("upstream 500")),
        "{told:?}"
    );
    assert_eq!(
        told.iter()
            .filter(|(_, text)| text.contains("here is the summary"))
            .count(),
        1,
        "{told:?}"
    );
    assert_eq!(
        rig.sessions.load(&leader.session).await.unwrap().wanted,
        original
    );
}

/// P7: a restart right after the fallback was recorded hands that record over and never writes
/// a new one, so the owner's choice it kept comes back.
#[tokio::test]
async fn a_crash_after_the_fallback_was_recorded_keeps_its_owners_choice() {
    let rig = rig(true).await;
    set_fallback(&rig.pool, "backup-model").await;
    let route = route_of(&rig);
    let (leader, session) = typed(&rig, &route, "o1").await;
    let his = SessionChoice {
        model: Some("owner-model".to_owned()),
        ..session.wanted.clone()
    };
    let recorded = Fallback {
        session: session.session.clone(),
        from: "maho".to_owned(),
        to: "maho (backup-model)".to_owned(),
        choice: backup_choice(),
        original: his.clone(),
        why: "AGENT_FAILED: upstream 500".to_owned(),
    };
    insert_fallback(&rig.pool, "o1:fallback", &recorded)
        .await
        .unwrap();
    settle(&route, &rig.host, "o1", agent_failed()).await;

    assert_eq!(copies(&rig.pool, "o1").await, 1);
    let kept = read_fallback(&rig.pool, "o1:fallback")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(kept.original, his);
    assert_eq!(
        rig.sessions.load(&leader.session).await.unwrap().wanted,
        backup_choice()
    );
    route.tick().await.unwrap();
    settle(
        &route,
        &rig.host,
        "o1:fallback",
        finished("here is the summary"),
    )
    .await;
    assert_eq!(
        rig.sessions.load(&leader.session).await.unwrap().wanted,
        his
    );
}

/// P7: a fallback cancelled before it ran puts the owner's choice back too.
#[tokio::test]
async fn a_fallback_cancelled_while_it_waits_puts_the_owners_choice_back() {
    let rig = rig(true).await;
    set_fallback(&rig.pool, "backup-model").await;
    let route = route_of(&rig);
    let (leader, session) = typed(&rig, &route, "o1").await;
    // A message queued behind o1 runs first, so the fallback waits.
    route
        .submit(in_thread_from(OWNER, "o2", "and tomorrow"))
        .await
        .unwrap();
    settle(&route, &rig.host, "o1", agent_failed()).await;
    assert_eq!(
        state_of(&route, "o1:fallback").await,
        MessageState::Accepted
    );
    assert_eq!(
        rig.sessions.load(&leader.session).await.unwrap().wanted,
        backup_choice()
    );
    route
        .cancel("o1:fallback", &SenderIn::Person(OWNER.to_owned()))
        .await
        .unwrap();
    assert_eq!(
        rig.sessions.load(&leader.session).await.unwrap().wanted,
        session.wanted
    );
    assert!(read_fallback(&rig.pool, "o1:fallback")
        .await
        .unwrap()
        .is_none());
}

/// P7: when the owner picks another agent while the fallback runs, his pick stays.
#[tokio::test]
async fn the_owners_own_change_during_a_fallback_wins() {
    let rig = rig(true).await;
    set_fallback(&rig.pool, "backup-model").await;
    let route = route_of(&rig);
    let (leader, session) = typed(&rig, &route, "o1").await;
    settle(&route, &rig.host, "o1", agent_failed()).await;
    let his = SessionChoice {
        model: Some("his-new-model".to_owned()),
        ..session.wanted.clone()
    };
    rig.sessions.choose(&leader.session, &his).await.unwrap();
    route.tick().await.unwrap();
    settle(
        &route,
        &rig.host,
        "o1:fallback",
        finished("here is the summary"),
    )
    .await;
    assert_eq!(
        rig.sessions.load(&leader.session).await.unwrap().wanted,
        his
    );
}

/// P7: a second message failing while the first one's fallback runs keeps the owner's own
/// choice as the one to put back, never the fallback agent.
#[tokio::test]
async fn a_second_fallback_keeps_the_owners_choice_not_the_first_fallbacks() {
    let rig = rig(true).await;
    set_fallback(&rig.pool, "backup-model").await;
    let route = route_of(&rig);
    let (_, session) = typed(&rig, &route, "o1").await;
    let original = session.wanted.clone();
    settle(&route, &rig.host, "o1", agent_failed()).await;
    route
        .submit(in_thread_from(OWNER, "o2", "and tomorrow"))
        .await
        .unwrap();
    let second = route.row("o2").await.unwrap().unwrap();
    // o2's turn ran on the owner's agent before the switch took effect.
    let mut ran = rig.sessions.load(&second.session).await.unwrap();
    assert_eq!(ran.wanted, backup_choice());
    ran.current = original.clone();
    assert!(route
        .fall_back(&second, &agent_failed(), None, Some(&ran))
        .await
        .is_some());
    let kept = read_fallback(&rig.pool, "o2:fallback")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(kept.original, original);
}

/// P7: no fallback for a turn whose outcome is unknown, and none when the owner set none: the
/// resume ladder answers as before.
#[tokio::test]
async fn an_unknown_outcome_or_no_setting_never_falls_back() {
    let rig = rig(true).await;
    let route = route_of(&rig);
    route
        .submit(in_thread_from(OWNER, "o1", "summarize the day"))
        .await
        .unwrap();
    route.tick().await.unwrap();
    settle(&route, &rig.host, "o1", agent_failed()).await;
    assert!(route.message("o1:fallback").await.unwrap().is_none());
    let ladder: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM owner_turn_attempts WHERE owner_turn = 'o1'")
            .fetch_one(&rig.pool)
            .await
            .unwrap();
    assert_eq!(ladder, 1, "the resume ladder takes it");

    set_fallback(&rig.pool, "backup-model").await;
    let held = TurnOutcome::Failed {
        code: MESSAGE_HELD.to_owned(),
        message: "held".to_owned(),
    };
    route
        .submit(in_thread_from(OWNER, "o2", "and tomorrow"))
        .await
        .unwrap();
    route.tick().await.unwrap();
    settle(&route, &rig.host, "o2", held).await;
    assert!(route.message("o2:fallback").await.unwrap().is_none());
    route
        .submit(in_thread_from(OWNER, "o3", "and next week"))
        .await
        .unwrap();
    route.tick().await.unwrap();
    settle(
        &route,
        &rig.host,
        "o3",
        TurnOutcome::Unknown { reason: None },
    )
    .await;
    assert!(
        route.message("o3:fallback").await.unwrap().is_none(),
        "a message whose outcome is unknown is never run again by the fallback"
    );
}

/// P9: a messenger exchange is written to the chat transcript, so history and retry read it.
#[tokio::test]
async fn a_messenger_exchange_is_written_to_the_transcript() {
    let rig = rig(true).await;
    let route = route_of(&rig);
    route
        .submit(in_thread_from(OWNER, "o1", "what changed today?"))
        .await
        .unwrap();
    route.tick().await.unwrap();
    settle(&route, &rig.host, "o1", finished("three merges")).await;
    let key = SessionKey::new("slack", Some("T1"), "C1", Some("1.1"), "").storage_key();
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT role, content FROM messages WHERE session_key = ? ORDER BY sequence",
    )
    .bind(key)
    .fetch_all(&rig.pool)
    .await
    .unwrap();
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert_eq!(
        rows[0],
        ("user".to_owned(), "what changed today?".to_owned())
    );
    assert_eq!(rows[1].0, "assistant");
    assert!(rows[1].1.contains("three merges"), "{rows:?}");
}

/// P11: when the owner's message answered an open question and its turn failed, the failure
/// shows the question again so his next message can answer it.
#[tokio::test]
async fn a_failed_answer_shows_the_open_question_again() {
    let rig = rig(true).await;
    let route = route_of(&rig);
    let supervisor: String = sqlx::query_scalar("SELECT supervisor_id FROM supervisor_identity")
        .fetch_one(&rig.pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO supervisor_questions
            (question_id, supervisor_id, owner_principal, adapter, conversation_id, channel_id,
             missing, options_json, draft_json, status, created_at)
         VALUES ('00000000-0000-4000-8000-000000000001', ?, ?, 'slack', 'slack:C1', 'C1', 'project',
                 '[{\"id\":\"p1\",\"name\":\"web\"},{\"id\":\"p2\",\"name\":\"api\"}]',
                 '{\"work\":{\"title\":\"Fix login\"}}', 'open', '2026-12-29T00:00:00Z')",
    )
    .bind(&supervisor)
    .bind(OWNER)
    .execute(&rig.pool)
    .await
    .unwrap();
    route
        .submit(in_thread_from(OWNER, "o1", "the web one"))
        .await
        .unwrap();
    sqlx::query(
        "UPDATE owner_answer_obligations SET answers_question = '00000000-0000-4000-8000-000000000001'
          WHERE adapter = 'slack' AND source_message_id = 'o1'",
    )
    .execute(&rig.pool)
    .await
    .unwrap();
    route.tick().await.unwrap();
    settle(&route, &rig.host, "o1", agent_failed()).await;
    let told = outbox(&rig.pool).await;
    let failure = told
        .iter()
        .find(|(_, text)| text.contains("upstream 500"))
        .unwrap_or_else(|| panic!("{told:?}"));
    assert!(
        failure.1.contains("web") && failure.1.contains("api"),
        "{failure:?}"
    );
}
