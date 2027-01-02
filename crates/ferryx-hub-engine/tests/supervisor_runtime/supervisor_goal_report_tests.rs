use sqlx::SqlitePool;

use ferryx_hub_core::storage::now_rfc3339;
use ferryx_hub_engine::goals::contract::RequirementSpec;
use ferryx_hub_engine::goals::types::GoalMode;
use ferryx_hub_engine::supervisor::admission::OperationClass;
use ferryx_hub_engine::supervisor::goal_report::*;
use ferryx_hub_engine::supervisor::notice_relay::deliver_due;
use ferryx_hub_engine::supervisor::ChannelProvider;
use ferryx_hub_engine::supervisor::RunState;
use ferryx_hub_engine::supervisor::{
    admit_request_bound, bind_channel, bind_project_host, create_project, ensure_identity,
    AdmitRequest, AdmitTerms, ChannelAddress, ExecutionKind, ExecutionTarget, SupervisorRuntime,
};
use ferryx_hub_work::store::{self, Context};
use ferryx_hub_work::{Attempt, BlockKind, Command, RunOutcome, Work};

const OWNER: &str = "slack:T1:U-owner";
const HOST: &str = "host-a";
const REPO: &str = "/home/owner/code/ferryx";

struct Fixture {
    pool: SqlitePool,
    rt: std::sync::Arc<ferryx_hub_engine::supervisor::SupervisorRuntime>,
    supervisor_id: String,
    project_id: String,
}

async fn fixture() -> Fixture {
    let pool = ferryx_hub_core::storage::memory().await.unwrap();
    let identity = ensure_identity(&pool, OWNER).await.unwrap();
    let project = create_project(
        &pool,
        &identity.supervisor_id,
        "ferryx",
        "github.com/example/ferryx",
    )
    .await
    .unwrap();
    bind_project_host(&pool, &project.project_id, HOST, &format!("{REPO}/.git"))
        .await
        .unwrap();
    Fixture {
        pool,
        rt: ferryx_hub_engine::supervisor::SupervisorRuntime::of_test_thread(),
        supervisor_id: identity.supervisor_id,
        project_id: project.project_id,
    }
}

impl Fixture {
    fn request(&self, adapter: ChannelProvider, binding: Option<String>) -> AdmitRequest {
        AdmitRequest {
            supervisor_id: self.supervisor_id.clone(),
            owner_principal: OWNER.into(),
            source_adapter: adapter,
            source_message_id: format!("{}:goal-report-1", adapter.as_str()),
            body: "Finish the fetch cache".into(),
            project_id: self.project_id.clone(),
            channel_binding_id: binding,
            target: ExecutionTarget {
                kind: ExecutionKind::Pty,
                host_id: HOST.into(),
            },
            title: "Finish the fetch cache".into(),
            cwd: REPO.into(),
            instruction: "Finish the fetch cache and run the verifier.".into(),
            requirements: vec![RequirementSpec {
                id: "r1".into(),
                text: "the fetch cache is wired".into(),
                verifier: "cargo test -p ferryx-hub passes".into(),
            }],
            mode: GoalMode::Supervised,
            turn_limit: 5,
            operation_grant: vec![OperationClass::Edit],
        }
    }

    async fn goal(&self, request: AdmitRequest) -> String {
        let admission =
            admit_request_bound(&self.pool, &self.rt, &request, &AdmitTerms::default(), None)
                .await
                .unwrap();
        admission.receipt.goal_id
    }
}

async fn load(pool: &SqlitePool, goal_id: &str) -> Work {
    let mut conn = pool.acquire().await.unwrap();
    store::load(&mut conn, goal_id).await.unwrap()
}

impl Fixture {
    async fn command(&self, goal_id: &str, command: Command, now_ms: i64) {
        let context = Context {
            revocations: self.rt.revocations(),
            now_ms,
            delivery: None,
        };
        store::apply(&self.pool, &context, goal_id, command)
            .await
            .unwrap();
    }

    async fn hold(&self, goal_id: &str, kind: BlockKind, detail: &str) {
        let hold = Command::OpenBlock {
            kind,
            reference: None,
            detail: Some(detail.to_owned()),
        };
        self.command(goal_id, hold, now_ms()).await;
    }

    /// Claims the ready request and records that a worker started it.
    async fn start(&self, goal_id: &str) -> Attempt {
        let claim = Command::Claim {
            run_id: format!("run-{goal_id}"),
            harness_id: String::new(),
            account_id: String::new(),
        };
        self.command(goal_id, claim, now_ms()).await;
        let work = load(&self.pool, goal_id).await;
        let dispatch = work.attempt().expect("an attempt in flight");
        let attempt = Attempt {
            request: dispatch.request,
            generation: dispatch.generation,
            run_id: dispatch
                .run_id
                .clone()
                .expect("a claimed attempt names its run"),
        };
        let started = Command::Started {
            attempt: attempt.clone(),
            session: "pane-report".to_owned(),
        };
        self.command(goal_id, started, now_ms()).await;
        attempt
    }

    /// Runs the goal to the end: the run succeeds, the check passes and the window runs out.
    async fn complete(&self, goal_id: &str) {
        let ended = Command::RunEnded {
            attempt: self.start(goal_id).await,
            outcome: RunOutcome::Ok {
                response: "done".to_owned(),
                waits: Vec::new(),
            },
            usage: None,
        };
        self.command(goal_id, ended, now_ms()).await;
        let request_revision = load(&self.pool, goal_id).await.request_revision;
        let passed = Command::CheckPassed {
            request_revision,
            evidence_id: "evidence".to_owned(),
        };
        self.command(goal_id, passed, now_ms()).await;
        let finish = Command::Finish { request_revision };
        self.command(goal_id, finish, now_ms() + WEEK_MS).await;
    }

    async fn deliver(&self) -> usize {
        deliver_due(&self.pool, &self.rt, later()).await.unwrap()
    }
}

const WEEK_MS: i64 = 7 * 24 * 60 * 60 * 1000;

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// A time at which every notice written so far is due, one of a finished goal included.
fn later() -> i64 {
    now_ms() + WEEK_MS + 60_000
}

/// The transcript id and chat topic of the only notice of `goal_id`.
async fn notice_key(pool: &SqlitePool, goal_id: &str) -> String {
    sqlx::query_scalar("SELECT notice_key FROM work_outbox WHERE goal_id = ?")
        .bind(goal_id)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn transcripts(pool: &SqlitePool) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM supervisor_app_transcript")
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn transcript_text(pool: &SqlitePool, request_id: &str) -> String {
    sqlx::query_scalar("SELECT text FROM supervisor_app_transcript WHERE request_id = ?")
        .bind(request_id)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_completed_desktop_goal_is_reported_in_the_app_transcript_once() {
    let fx = fixture().await;
    let goal_id = fx.goal(fx.request(ChannelProvider::DESKTOP, None)).await;
    fx.complete(&goal_id).await;
    assert_eq!(fx.deliver().await, 1);
    assert_eq!(transcripts(&fx.pool).await, 1);
    let text = transcript_text(&fx.pool, &notice_key(&fx.pool, &goal_id).await).await;
    assert!(text.starts_with("완료: Finish the fetch cache\n"), "{text}");
    // Five parts; requirements nobody ran are not listed as checked.
    for part in [
        "결과: Ferryx가 모든 요구사항을 직접 확인했습니다.",
        "바뀐 것:",
        "확인한 것: 없음",
        "확인하지 못한 것: ",
        "다음:",
    ] {
        assert!(text.contains(part), "{part} missing from {text}");
    }
    assert!(!text.contains("전달:"), "a goal with no delivery: {text}");
    // The same pass again writes nothing.
    assert_eq!(fx.deliver().await, 0);
    assert_eq!(transcripts(&fx.pool).await, 1);
}

#[tokio::test]
async fn a_failed_phone_goal_is_reported_in_the_app_transcript() {
    let fx = fixture().await;
    let goal_id = fx.goal(fx.request(ChannelProvider::PHONE, None)).await;
    fx.hold(&goal_id, BlockKind::RunFailed, "the verifier failed")
        .await;
    assert_eq!(fx.deliver().await, 1);
    assert_eq!(transcripts(&fx.pool).await, 1);
    let text = transcript_text(&fx.pool, &notice_key(&fx.pool, &goal_id).await).await;
    assert!(
        text.starts_with("실행에 실패했어요: Finish the fetch cache\n"),
        "{text}"
    );
}

/// A goal the owner asked for in his Telegram chat reports back in that chat, posted at
/// settle through `reply.rs` (the test transport stands in for the Bot API), not left for
/// the outbox retry.
#[tokio::test]
async fn a_telegram_goal_is_reported_in_its_private_chat_at_once() {
    struct Sent(std::sync::Mutex<Vec<(String, String)>>);
    #[async_trait::async_trait]
    impl ferryx_hub_engine::chat::router::Outbound for Sent {
        async fn send(
            &self,
            session: &ferryx_hub_engine::chat::session::SessionKey,
            text: &str,
        ) -> ferryx_hub_core::error::Result<()> {
            self.0
                .lock()
                .unwrap()
                .push((session.storage_key(), text.to_owned()));
            Ok(())
        }
    }
    let fx = fixture().await;
    let address = ChannelAddress {
        provider: ferryx_hub_engine::chat::telegram::PROVIDER,
        workspace_id: String::new(),
        account_id: String::new(),
        channel_id: "4242".into(),
        thread_id: String::new(),
        owner_principal: OWNER.into(),
    };
    let binding = bind_channel(&fx.pool, &fx.supervisor_id, &address, None, None)
        .await
        .unwrap();
    let goal_id = fx
        .goal(fx.request(
            ferryx_hub_engine::chat::telegram::PROVIDER,
            Some(binding.binding_id),
        ))
        .await;
    fx.complete(&goal_id).await;
    let sent = std::sync::Arc::new(Sent(std::sync::Mutex::new(Vec::new())));
    let reported = ferryx_hub_engine::chat::reply::with_transport(sent.clone(), fx.deliver()).await;
    assert_eq!(reported, 1);
    let session = session_of(
        ferryx_hub_engine::chat::telegram::PROVIDER,
        "4242",
        "",
        OWNER,
    );
    assert_eq!(
        (
            session.platform.as_str(),
            session.channel_id.as_str(),
            session.user_id.as_str()
        ),
        ("telegram", "4242", "4242")
    );
    let posted = sent.0.lock().unwrap().clone();
    assert_eq!(posted.len(), 1, "{posted:?}");
    assert_eq!(posted[0].0, session.storage_key());
    assert!(
        posted[0].1.starts_with("완료: Finish the fetch cache\n"),
        "{}",
        posted[0].1
    );
    let (platform, delivered): (String, Option<String>) =
        sqlx::query_as("SELECT platform, delivered_at FROM chat_outbox WHERE session_key = ?")
            .bind(session.storage_key())
            .fetch_one(&fx.pool)
            .await
            .unwrap();
    assert_eq!(platform, "telegram");
    assert!(
        delivered.is_some(),
        "posted at settle, not left for the retry"
    );
    assert_eq!(transcripts(&fx.pool).await, 0);
}

#[tokio::test]
async fn a_running_goal_reports_nothing() {
    let fx = fixture().await;
    let goal_id = fx.goal(fx.request(ChannelProvider::DESKTOP, None)).await;
    fx.start(&goal_id).await;
    assert_eq!(fx.deliver().await, 0);
    assert_eq!(transcripts(&fx.pool).await, 0);
}

#[tokio::test]
async fn a_credential_line_never_reaches_the_report() {
    let fx = fixture().await;
    let goal_id = fx.goal(fx.request(ChannelProvider::DESKTOP, None)).await;
    fx.hold(
        &goal_id,
        BlockKind::RunFailed,
        "the verifier failed\n-----BEGIN PRIVATE KEY-----\nabc123",
    )
    .await;
    assert_eq!(fx.deliver().await, 1);
    let text = transcript_text(&fx.pool, &notice_key(&fx.pool, &goal_id).await).await;
    assert!(text.contains("the verifier failed"), "{text}");
    assert!(!text.contains("BEGIN"), "{text}");
}

async fn slack_goal(fx: &Fixture) -> (String, String) {
    let address = ChannelAddress {
        provider: ferryx_hub_engine::chat::slack::PROVIDER,
        workspace_id: "T1".into(),
        account_id: "B1".into(),
        channel_id: "C1".into(),
        thread_id: "111.222".into(),
        owner_principal: OWNER.into(),
    };
    let binding = bind_channel(&fx.pool, &fx.supervisor_id, &address, None, None)
        .await
        .unwrap();
    let goal_id = fx
        .goal(fx.request(
            ferryx_hub_engine::chat::slack::PROVIDER,
            Some(binding.binding_id),
        ))
        .await;
    let session = session_of(
        ferryx_hub_engine::chat::slack::PROVIDER,
        "C1",
        "111.222",
        OWNER,
    )
    .storage_key();
    (goal_id, session)
}

async fn outbox_texts(pool: &SqlitePool, session: &str) -> Vec<String> {
    sqlx::query_scalar("SELECT text FROM chat_outbox WHERE session_key = ? ORDER BY id")
        .bind(session)
        .fetch_all(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_phone_goal_reports_in_the_app_transcript_and_raises_one_push_notice() {
    let fx = fixture().await;
    let goal_id = fx.goal(fx.request(ChannelProvider::PHONE, None)).await;
    let mut notices = fx.rt.reports().subscribe();
    fx.complete(&goal_id).await;
    assert_eq!(fx.deliver().await, 1);
    assert_eq!(fx.deliver().await, 0);
    let mut mine = Vec::new();
    while let Ok(notice) = notices.try_recv() {
        if notice.goal_id == goal_id {
            mine.push(notice);
        }
    }
    assert_eq!(mine.len(), 1, "one notice, none on replay: {mine:?}");
    assert_eq!(mine[0].state, RunState::Completed);
    assert_eq!(transcripts(&fx.pool).await, 1);
}

/// A push forwarder started with a later hub generation hears that generation's reports; the
/// forwarder of an ended generation hears none of them.
#[tokio::test]
async fn a_report_notice_reaches_only_its_own_generations_forwarder() {
    let fx = fixture().await;
    let ended = SupervisorRuntime::new();
    let current = SupervisorRuntime::new();
    let mut ended_notices = ended.reports().subscribe();
    let mut current_notices = current.reports().subscribe();
    let goal_id = fx.goal(fx.request(ChannelProvider::PHONE, None)).await;
    fx.complete(&goal_id).await;
    assert_eq!(deliver_due(&fx.pool, &current, later()).await.unwrap(), 1);
    let notice = tokio::time::timeout(std::time::Duration::from_secs(5), current_notices.recv())
        .await
        .expect("the current generation's notice arrives")
        .expect("the channel is open");
    assert_eq!(
        (notice.goal_id.as_str(), notice.state),
        (goal_id.as_str(), RunState::Completed)
    );
    assert!(
        ended_notices.try_recv().is_err(),
        "the ended generation's forwarder heard nothing"
    );
}

/// With no generation running, a report is written through the fallback runtime, whose
/// notices the daemon forwards for its whole life: the phone push is not lost.
#[tokio::test]
async fn a_report_written_between_generations_reaches_the_fallback_forwarder() {
    let _current = ferryx_hub_engine::supervisor::runtime::CURRENT_TESTS
        .lock()
        .await;
    let fx = fixture().await;
    let mut forwarded = SupervisorRuntime::fallback().reports().subscribe();
    let goal_id = fx.goal(fx.request(ChannelProvider::PHONE, None)).await;
    fx.complete(&goal_id).await;
    let between = SupervisorRuntime::current();
    assert_eq!(between.id(), SupervisorRuntime::fallback().id());
    assert_eq!(deliver_due(&fx.pool, &between, later()).await.unwrap(), 1);
    let notice = loop {
        let notice = tokio::time::timeout(std::time::Duration::from_secs(5), forwarded.recv())
            .await
            .expect("the notice reaches the fallback forwarder")
            .expect("the channel is open");
        if notice.goal_id == goal_id {
            break notice;
        }
    };
    assert_eq!(notice.state, RunState::Completed);
}

#[tokio::test]
async fn a_desktop_goal_raises_no_push_notice() {
    let fx = fixture().await;
    let goal_id = fx.goal(fx.request(ChannelProvider::DESKTOP, None)).await;
    let mut notices = fx.rt.reports().subscribe();
    fx.hold(&goal_id, BlockKind::RunFailed, "failed").await;
    assert_eq!(fx.deliver().await, 1);
    while let Ok(notice) = notices.try_recv() {
        assert_ne!(notice.goal_id, goal_id);
    }
}

#[tokio::test]
async fn each_settle_kind_of_a_slack_goal_is_queued_in_its_thread_once() {
    for (failed, headline) in [
        (false, "완료: Finish the fetch cache"),
        (true, "실행에 실패했어요: Finish the fetch cache"),
    ] {
        let fx = fixture().await;
        let (goal_id, session) = slack_goal(&fx).await;
        if failed {
            fx.hold(&goal_id, BlockKind::RunFailed, "detail").await;
        } else {
            fx.complete(&goal_id).await;
        }
        assert_eq!(fx.deliver().await, 1);
        assert_eq!(fx.deliver().await, 0, "replay after a restart");
        let texts = outbox_texts(&fx.pool, &session).await;
        assert_eq!(texts.len(), 1, "{texts:?}");
        assert!(texts[0].starts_with(headline), "{}", texts[0]);
        assert_eq!(
            transcripts(&fx.pool).await,
            0,
            "the report goes to the thread, not the app"
        );
    }
}

#[tokio::test]
async fn a_second_owner_hold_of_a_new_revision_is_a_new_report() {
    let fx = fixture().await;
    let (goal_id, session) = slack_goal(&fx).await;
    fx.hold(&goal_id, BlockKind::OwnerDecision, "which project?")
        .await;
    assert_eq!(fx.deliver().await, 1);
    let approve = Command::Approve {
        revision: load(&fx.pool, &goal_id).await.revision,
        grant_present: true,
    };
    fx.command(&goal_id, approve, now_ms()).await;
    fx.hold(&goal_id, BlockKind::OwnerDecision, "which project?")
        .await;
    assert_eq!(fx.deliver().await, 1);
    assert_eq!(outbox_texts(&fx.pool, &session).await.len(), 2);
}

#[cfg(feature = "hub-slack")]
async fn uncertain_report(fx: &Fixture) -> (String, i64) {
    let (goal_id, session) = slack_goal(fx).await;
    fx.complete(&goal_id).await;
    assert_eq!(fx.deliver().await, 1);
    let outbox: i64 = sqlx::query_scalar("SELECT id FROM chat_outbox WHERE session_key = ?")
        .bind(&session)
        .fetch_one(&fx.pool)
        .await
        .unwrap();
    // Slack accepted the post, the hub died before it wrote the receipt.
    sqlx::query("UPDATE chat_outbox SET send_uncertain_at = ?, send_inflight = 0 WHERE id = ?")
        .bind(now_rfc3339())
        .bind(outbox)
        .execute(&fx.pool)
        .await
        .unwrap();
    (goal_id, outbox)
}

#[cfg(feature = "hub-slack")]
fn posted(calls: &ferryx_hub_engine::chat::slack_web::mock::Calls) -> usize {
    calls
        .lock()
        .unwrap()
        .iter()
        .filter(|(method, _)| method == "chat.postMessage")
        .count()
}

#[cfg(feature = "hub-slack")]
#[tokio::test]
async fn an_uncertain_report_found_in_the_thread_is_recorded_and_never_reposted() {
    let fx = fixture().await;
    let (_, outbox) = uncertain_report(&fx).await;
    let replies = serde_json::json!({"ok": true, "messages": [
            {"ts": "111.222", "text": "Finish the fetch cache"},
            {"ts": "111.333", "text": "완료: Finish the fetch cache\n결과: wired"}]});
    let (base, calls) = ferryx_hub_engine::chat::slack_web::mock::serve_scripted(
        "B1",
        vec![("conversations.replies", vec![replies])],
    )
    .await;
    ferryx_hub_engine::chat::slack::with_test_api(base, "xoxb-test".into(), async {
        assert_eq!(reconcile_uncertain(&fx.pool).await.unwrap(), 1);
        assert_eq!(reconcile_uncertain(&fx.pool).await.unwrap(), 0);
    })
    .await;
    let (delivered, ts): (bool, Option<String>) =
        sqlx::query_as("SELECT delivered_at IS NOT NULL, posted_ts FROM chat_outbox WHERE id = ?")
            .bind(outbox)
            .fetch_one(&fx.pool)
            .await
            .unwrap();
    assert_eq!((delivered, ts.as_deref()), (true, Some("111.333")));
    assert_eq!(
        posted(&calls),
        0,
        "reconciliation reads the thread and never posts"
    );
}

#[cfg(feature = "hub-slack")]
#[tokio::test]
async fn an_uncertain_report_missing_from_the_thread_stays_uncertain_and_is_not_reposted() {
    let fx = fixture().await;
    let (_, outbox) = uncertain_report(&fx).await;
    let replies = serde_json::json!({"ok": true, "messages": [{"ts": "111.222", "text": "Finish the fetch cache"}]});
    let (base, calls) = ferryx_hub_engine::chat::slack_web::mock::serve_scripted(
        "B1",
        vec![("conversations.replies", vec![replies])],
    )
    .await;
    ferryx_hub_engine::chat::slack::with_test_api(base, "xoxb-test".into(), async {
        assert_eq!(reconcile_uncertain(&fx.pool).await.unwrap(), 0);
        let sent = ferryx_hub_engine::chat::reply::flush_stale(
            &fx.pool,
            chrono::Duration::zero(),
            chrono::Duration::days(1),
        )
        .await
        .unwrap();
        assert_eq!(sent, 0, "an uncertain row is excluded from the retry");
    })
    .await;
    let status = ferryx_hub_engine::control::report_status_reply(&fx.pool, outbox).await;
    assert_eq!(status["delivery"], "uncertain");
    assert_eq!(posted(&calls), 0);
}

#[tokio::test]
async fn a_phone_needs_owner_hold_posts_one_report_and_one_push_notice_and_a_replay_adds_none() {
    let fx = fixture().await;
    let goal_id = fx.goal(fx.request(ChannelProvider::PHONE, None)).await;
    let mut notices = fx.rt.reports().subscribe();
    fx.hold(&goal_id, BlockKind::OwnerDecision, "which project?")
        .await;
    assert_eq!(fx.deliver().await, 1);
    assert_eq!(fx.deliver().await, 0);
    let text = transcript_text(&fx.pool, &notice_key(&fx.pool, &goal_id).await).await;
    assert!(
        text.starts_with("승인이 필요해요: Finish the fetch cache\n"),
        "{text}"
    );
    assert!(text.contains("which project?"), "{text}");
    assert_eq!(transcripts(&fx.pool).await, 1);
    let mut mine = Vec::new();
    while let Ok(notice) = notices.try_recv() {
        if notice.goal_id == goal_id {
            mine.push(notice.state);
        }
    }
    assert_eq!(
        mine,
        vec![RunState::AwaitingOwner],
        "one push notice, none on replay"
    );
}
