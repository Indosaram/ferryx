use std::sync::Mutex;

use super::*;

/// Records what remediation asked of the hub; reruns answer from a script.
#[derive(Default)]
struct RecordingFake {
    receipts: Mutex<Vec<RunReceipt>>,
    reruns: Mutex<Vec<(String, bool)>>,
    lanes: Mutex<Vec<LaneRequest>>,
    lane_updates: Mutex<Vec<LaneRequest>>,
    outcomes: Mutex<Vec<String>>,
    gate: tokio::sync::OnceCell<HubRuntime>,
}

async fn allocation_db() -> (SqlitePool, PathBuf) {
    let dir = std::env::temp_dir().join(format!("fx-cron-claims-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let pool = crate::storage::connect(&dir.join("hub.db")).await.unwrap();
    sqlx::query("INSERT INTO scheduled_jobs(id, expression, payload_json, enabled) VALUES('job', 'every 1h', '{}', 1), ('other', 'every 1h', '{}', 1)")
        .execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO cron_problems(id, job_id, summary, created_at, status, kind, signature, detail, run_id, updated_at) VALUES('1', 'job', 'timeout', ?, 'open', 'failed', 'sig', 'timeout', 'r0', ?)")
        .bind(now_rfc3339()).bind(now_rfc3339()).execute(&pool).await.unwrap();
    (pool, dir)
}

#[tokio::test]
async fn concurrent_job_claims_have_one_winner() {
    let (pool, dir) = allocation_db().await;
    sqlx::query("INSERT INTO cron_problems(id, job_id, summary, created_at, status, kind, signature, detail, run_id, updated_at) SELECT '2', job_id, summary, created_at, status, kind, 'sig2', detail, 'r1', updated_at FROM cron_problems WHERE id = '1'")
        .execute(&pool).await.unwrap();
    // Distinct incidents must contend: status='open' alone lets both win.
    for second in [2] {
        sqlx::query("UPDATE cron_problems SET status = 'open'").execute(&pool).await.unwrap();
        let (first, second) = tokio::time::timeout(std::time::Duration::from_secs(30), async {
            tokio::join!(
                claim_problem(&pool, 1, "timeout", None),
                claim_problem(&pool, second, "timeout", None),
            )
        }).await.unwrap();
        let results = [first, second];
        assert_eq!(results.iter().filter(|r| matches!(r, Ok(1))).count(), 1);
        assert_eq!(results.iter().filter(|r| matches!(r, Err(e) if sibling_claim_busy(e))).count(), 1);
        let claimed: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM cron_problems WHERE status = 'remediating'")
            .fetch_one(&pool).await.unwrap();
        assert_eq!(claimed, 1);
    }
    pool.close().await;
    // Windows may still hold the closed database's files for a moment; cleanup is best effort.
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn shared_lane_stays_open_until_all_jobs_are_fixed() {
    let (pool, dir) = allocation_db().await;
    crate::lanes::state::insert_lane(&pool, "shared-cron", "repair", "meta", "/tmp", "[]")
        .await.unwrap();
    sqlx::query("UPDATE cron_problems SET status = 'fixed', lane_key = 'shared-cron' WHERE id = '1'")
        .execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO cron_problems(id, job_id, summary, created_at, status, kind, signature, detail, run_id, updated_at, lane_key) SELECT '2', 'other', summary, created_at, 'remediating', kind, 'sig2', detail, 'r1', updated_at, lane_key FROM cron_problems WHERE id = '1'")
        .execute(&pool).await.unwrap();
    reconcile_fixed(&pool, &crate::supervisor::SupervisorRuntime::of_test_thread(), "job", None).await.unwrap();
    let state: String = sqlx::query_scalar("SELECT status FROM lanes WHERE key = 'shared-cron'")
        .fetch_one(&pool).await.unwrap();
    assert_eq!(state, "queued");
    let history: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM lane_history WHERE lane_key = 'shared-cron'")
        .fetch_one(&pool).await.unwrap();
    assert_eq!(history, 0);
    sqlx::query("UPDATE cron_problems SET status = 'fixed' WHERE id = '2'")
        .execute(&pool).await.unwrap();
    reconcile_fixed(&pool, &crate::supervisor::SupervisorRuntime::of_test_thread(), "job", None).await.unwrap();
    let state: String = sqlx::query_scalar("SELECT status FROM lanes WHERE key = 'shared-cron'")
        .fetch_one(&pool).await.unwrap();
    assert_eq!(state, "verified_done");
    pool.close().await;
    // Windows may still hold the closed database's files for a moment; cleanup is best effort.
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn dispatch_failure_leaves_delivered_at_null() {
    let (pool, dir) = allocation_db().await;
    let r = remediator(&pool, "unknown", Arc::new(RecordingFake::default()));
    // Malformed input fails handle_event before it can acknowledge the event.
    crate::lanes::dispatch::enqueue(&pool, "job", "meta", "cron_problem", "{invalid")
        .await.unwrap();
    assert_eq!(dispatch_once(&pool, &r).await.unwrap(), 0);
    let deliveries: Vec<Option<String>> = sqlx::query_scalar("SELECT delivered_at FROM lane_events WHERE kind = 'cron_problem'")
        .fetch_all(&pool).await.unwrap();
    assert_eq!(deliveries, vec![None]);
    pool.close().await;
    // Windows may still hold the closed database's files for a moment; cleanup is best effort.
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn sibling_loss_stays_queued_then_retries_after_settlement() {
    let (pool, dir) = allocation_db().await;
    sqlx::query("INSERT INTO cron_problems(id, job_id, summary, created_at, status, kind, signature, detail, run_id, updated_at) SELECT '2', job_id, summary, created_at, status, kind, 'sig2', detail, 'r1', updated_at FROM cron_problems WHERE id = '1'")
        .execute(&pool).await.unwrap();
    assert_eq!(claim_problem(&pool, 1, "timeout", None).await.unwrap(), 1);
    let fake = Arc::new(RecordingFake::default());
    let r = remediator(&pool, "transient_retry_once", fake.clone());
    crate::lanes::dispatch::enqueue(&pool, "job", "meta", "cron_problem", &json!({"problem_id": 2}).to_string())
        .await.unwrap();
    let before = chrono::Utc::now();
    assert_eq!(dispatch_once(&pool, &r).await.unwrap(), 0);
    let (delivered, release): (Option<String>, String) = sqlx::query_as("SELECT delivered_at, release_at FROM lane_events WHERE kind = 'cron_problem'")
        .fetch_one(&pool).await.unwrap();
    assert!(delivered.is_none());
    let release = chrono::DateTime::parse_from_rfc3339(&release).unwrap();
    assert!(release >= before + chrono::TimeDelta::seconds(30));
    assert!(release <= chrono::Utc::now() + chrono::TimeDelta::seconds(30));
    assert_eq!(status(&pool, 2).await.0, "open");
    assert!(fake.outcomes.lock().unwrap().is_empty());
    // A far-future release proves the dispatcher honors backoff without sleeping.
    sqlx::query("UPDATE lane_events SET release_at = '9999-01-01T00:00:00+00:00'")
        .execute(&pool).await.unwrap();
    assert_eq!(dispatch_once(&pool, &r).await.unwrap(), 0);
    sqlx::query("UPDATE cron_problems SET status = 'needs_owner' WHERE id = '1'")
        .execute(&pool).await.unwrap();
    sqlx::query("UPDATE lane_events SET release_at = '2000-01-01T00:00:00+00:00'")
        .execute(&pool).await.unwrap();
    assert_eq!(dispatch_once(&pool, &r).await.unwrap(), 1);
    assert_eq!(status(&pool, 2).await.0, "fixed");
    assert_eq!(fake.outcomes.lock().unwrap().len(), 1);
    let delivered: Option<String> = sqlx::query_scalar("SELECT delivered_at FROM lane_events WHERE kind = 'cron_problem'")
        .fetch_one(&pool).await.unwrap();
    assert!(delivered.is_some());
    assert_eq!(dispatch_once(&pool, &r).await.unwrap(), 0);
    assert_eq!(fake.outcomes.lock().unwrap().len(), 1);
    pool.close().await;
    // Windows may still hold the closed database's files for a moment; cleanup is best effort.
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn successful_claim_consumes_event_once() {
    let (pool, dir) = allocation_db().await;
    let fake = Arc::new(RecordingFake::default());
    let r = remediator(&pool, "transient_retry_once", fake.clone());
    crate::lanes::dispatch::enqueue(&pool, "job", "meta", "cron_problem", &json!({"problem_id": 1}).to_string())
        .await.unwrap();
    assert_eq!(dispatch_once(&pool, &r).await.unwrap(), 1);
    assert_eq!(status(&pool, 1).await.0, "fixed");
    let delivered: Option<String> = sqlx::query_scalar("SELECT delivered_at FROM lane_events WHERE kind = 'cron_problem'")
        .fetch_one(&pool).await.unwrap();
    assert!(delivered.is_some());
    assert_eq!(dispatch_once(&pool, &r).await.unwrap(), 0);
    assert_eq!(fake.outcomes.lock().unwrap().len(), 1);
    pool.close().await;
    // Windows may still hold the closed database's files for a moment; cleanup is best effort.
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn an_automatic_recovery_is_recorded_without_an_owner_post() {
    let (pool, id) = seeded("job", json!({"command":"true"}), "timeout").await;
    let runtime = HubRuntime::new(pool.clone(), Some("owner-dm".into()));
    let problem = problem(&pool, id).await.unwrap().unwrap();
    runtime.outcome(&problem, "검증한 자동 복구 결과입니다.").await.unwrap();
    let stored: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM cron_remediation_outcomes")
        .fetch_one(&pool).await.unwrap();
    let queued: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM chat_outbox")
        .fetch_one(&pool).await.unwrap();
    assert_eq!(stored, 1);
    assert_eq!(queued, 0);
}

#[tokio::test]
async fn a_collector_failure_preserves_one_new_approval_but_not_repeated_notices() {
    let (pool, id) = seeded("collect", json!({"command":"collect-projects"}), "LOGIN_FAILED").await;
    let initial = crate::report_gate::Report::new(
        "collector", "autopilot", "autopilot:collect-error",
        crate::report_gate::Salience::Action, "수집을 완료하지 못했습니다. 로그인 확인이 필요합니다.",
    ).with_state("LOGIN_FAILED");
    crate::report_gate::queue(&pool, "owner-dm", &initial, false).await.unwrap();
    let r = Remediator {
        pool: pool.clone(), judge: Judge::forced("unused"),
        runtime: Arc::new(HubRuntime::new(pool.clone(), Some("owner-dm".into()))),
    };
    let problem = problem(&pool, id).await.unwrap().unwrap();
    for _ in 0..2 {
        r.needs_owner(&problem, &Outcome::Unverified("수집 결과가 없습니다".into()), None).await.unwrap();
    }
    let reports: Vec<String> = sqlx::query_scalar("SELECT report_json FROM report_delivery_parts ORDER BY outbox_id")
        .fetch_all(&pool).await.unwrap();
    assert_eq!(reports.len(), 2);
    let notice: crate::report_gate::Report = serde_json::from_str(&reports[1]).unwrap();
    assert_eq!(notice.topic_key, "cron-remediation:collect");
    assert_eq!(notice.salience, crate::report_gate::Salience::Action);
    assert_eq!(crate::owner_alert::sweep(&pool, "owner-dm", chrono::Utc::now()).await.unwrap(), 0);
    let decisions: Vec<String> = sqlx::query_scalar("SELECT decision FROM report_suppressions ORDER BY id")
        .fetch_all(&pool).await.unwrap();
    assert_eq!(decisions, ["sent", "sent", "duplicate"]);
}

fn receipt(status: &str, output: &str) -> RunReceipt {
    RunReceipt {
        job_id: "job".into(),
        run_id: format!("run-{status}"),
        status: status.into(),
        output: Some(output.into()),
        last_delivery_error: None,
        error: (status != "succeeded").then(|| "boom".into()),
    }
}

#[async_trait]
impl Runtime for RecordingFake {
    async fn open_lane(&self, request: LaneRequest) -> Result<()> {
        self.lanes.lock().unwrap().push(request);
        Ok(())
    }
    async fn update_lane(&self, request: LaneRequest) -> Result<()> {
        self.lane_updates.lock().unwrap().push(request);
        Ok(())
    }
    async fn rerun(&self, job: &str, approved: bool) -> Result<RunReceipt> {
        self.reruns.lock().unwrap().push((job.into(), approved));
        let mut receipts = self.receipts.lock().unwrap();
        Ok(if receipts.len() > 1 {
            receipts.remove(0)
        } else {
            receipts
                .first()
                .cloned()
                .unwrap_or_else(|| receipt("succeeded", "ok"))
        })
    }
    async fn quota_check(&self) -> Result<Value> {
        Ok(json!({"http_status": 200, "body": "remaining 0"}))
    }
    async fn log_excerpt(&self, job: &str) -> Result<String> {
        Ok(format!("{job} Traceback: KeyError 'x'"))
    }
    fn records_obligations(&self) -> bool {
        true
    }
    async fn owner_notice_obligated(&self, problem: &Problem, message: &str, obligation: &str) -> Result<()> {
        let gate = self.gate.get_or_try_init(|| async {
            let pool = crate::storage::memory().await?;
            let mut hub = HubRuntime::new(pool, Some("fake-owner".into()));
            hub.transport = false;
            Ok::<_, HubError>(hub)
        }).await?;
        gate.owner_notice_obligated(problem, message, obligation).await?;
        self.outcome(problem, message).await
    }
    async fn outcome(&self, _problem: &Problem, message: &str) -> Result<()> {
        self.outcomes.lock().unwrap().push(message.to_owned());
        Ok(())
    }
}

async fn seeded(job: &str, payload: Value, detail: &str) -> (SqlitePool, i64) {
    let pool = crate::storage::memory().await.unwrap();
    sqlx::query("INSERT INTO scheduled_jobs(id, expression, payload_json, enabled) VALUES(?, 'every 1h', ?, 1)")
        .bind(job)
        .bind(payload.to_string())
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO cron_problems(id, job_id, summary, created_at, status, kind, signature, detail, run_id, updated_at) VALUES('1', ?, ?, ?, 'open', 'failed', 'sig', ?, 'r0', ?)")
        .bind(job)
        .bind(detail)
        .bind(now_rfc3339())
        .bind(detail)
        .bind(now_rfc3339())
        .execute(&pool)
        .await
        .unwrap();
    (pool, 1)
}

fn remediator(pool: &SqlitePool, cause: &str, fake: Arc<RecordingFake>) -> Remediator {
    let cause = cause.to_owned();
    Remediator {
        pool: pool.clone(),
        judge: Judge::scripted(move |purpose, _, _| match purpose {
            Purpose::CronOutcome => "completed".into(),
            _ => cause.clone(),
        }),
        runtime: fake,
    }
}

async fn status(pool: &SqlitePool, id: i64) -> (String, Detail) {
    let p = problem(pool, id).await.unwrap().unwrap();
    (p.status, Detail::parse(&p.detail))
}

#[tokio::test]
async fn a_transient_failure_gets_one_verified_rerun_and_is_fixed() {
    let (pool, id) = seeded("job", json!({"command": "true"}), "connection reset").await;
    let fake = Arc::new(RecordingFake::default());
    let r = remediator(&pool, "transient_retry_once", fake.clone());
    r.handle_event(&json!({"problem_id": id}).to_string(), "meta")
        .await
        .unwrap();
    let (state, detail) = status(&pool, id).await;
    assert_eq!(state, "fixed");
    assert_eq!(detail.reruns, 1);
    assert_eq!(detail.last_run_id.as_deref(), Some("run-succeeded"));
    assert_eq!(
        fake.reruns.lock().unwrap().as_slice(),
        &[("job".to_owned(), false)]
    );
    let outcomes = fake.outcomes.lock().unwrap().clone();
    assert_eq!(
        outcomes[0], "job: 재실행했고 결과를 확인했습니다: ok",
        "{outcomes:?}"
    );
    assert_eq!(detail.outcome.as_deref(), Some("verified"));
    // A second event for the same problem does nothing: it is no longer open.
    r.on_problem(id, "meta").await.unwrap();
    assert_eq!(fake.reruns.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn an_unverified_rerun_goes_to_the_owner_with_a_local_approval_command() {
    let (pool, id) = seeded(
        "job",
        json!({"command": "true", "expect": {"output_regex": "^sent \\d+"}}),
        "timeout",
    )
    .await;
    let fake = Arc::new(RecordingFake::default());
    // Succeeds but prints the wrong thing: not verified.
    fake.receipts
        .lock()
        .unwrap()
        .push(receipt("succeeded", "nothing to do"));
    let r = remediator(&pool, "transient_retry_once", fake.clone());
    r.on_problem(id, "meta").await.unwrap();
    let (state, detail) = status(&pool, id).await;
    assert_eq!(state, "needs_owner");
    let message = fake.outcomes.lock().unwrap().last().cloned().unwrap();
    assert!(
        message.starts_with("job: 재실행은 끝났지만 결과를 확인하지 못했습니다: 출력이 기대한 형식"),
        "{message}"
    );
    assert_eq!(detail.outcome.as_deref(), Some("unverified"));
    let gate = fake.gate.get().unwrap();
    let recorded: (String, bool) = sqlx::query_as(
        "SELECT o.state, EXISTS(SELECT 1 FROM report_delivery_parts p WHERE p.report_id = o.report_id) FROM delivery_obligations o WHERE o.id = ?",
    ).bind(format!("{}cron:job:job", crate::owner_alert::OBLIGATION_PREFIX))
        .fetch_one(&gate.pool).await.unwrap();
    assert_eq!(recorded, ("pending".to_owned(), true));
    // The notice names the command that exists in this build and carries no secret.
    assert!(
        message.ends_with(&format!("ferryx hub cron approve-rerun {id}")),
        "{message}"
    );
    assert!(!message.contains("--owner-token"), "{message}");
    assert!(!message.contains("omo-gateway"), "{message}");
    assert!(detail.approval_hash.is_none());
    let decision: (String, String) =
        sqlx::query_as("SELECT class, status FROM inbox_decisions WHERE item_id = 'cron:job:job'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(decision, ("owner".to_owned(), "open".to_owned()));

    // No token was minted, so a token approval (the chat-leakable path) matches nothing.
    assert!(r.approve_rerun_with_token(id, "anything").await.is_err());
    fake.receipts.lock().unwrap().clear();
    fake.receipts
        .lock()
        .unwrap()
        .push(receipt("succeeded", "sent 3"));
    // The owner's control-socket approval grants one more verified rerun.
    let approved = r.approve_rerun(id).await.unwrap().unwrap();
    assert_eq!(approved.output.as_deref(), Some("sent 3"));
    let (state, detail) = status(&pool, id).await;
    assert_eq!(state, "fixed");
    assert!(detail.owner_approved);
    assert!(detail.approval_hash.is_none());
    assert_eq!(
        fake.reruns.lock().unwrap().last(),
        Some(&("job".to_owned(), true))
    );
    assert!(
        r.approve_rerun(id).await.unwrap().is_none(),
        "approval is spent"
    );
    let decision: String =
        sqlx::query_scalar("SELECT status FROM inbox_decisions WHERE item_id = 'cron:job:job'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(decision, "done");
}

#[tokio::test]
async fn login_or_quota_trouble_is_the_owners_with_a_direct_quota_check() {
    let (pool, id) = seeded("job", json!({"command": "true"}), "HTTP 429 quota exceeded").await;
    let fake = Arc::new(RecordingFake::default());
    let r = remediator(&pool, "needs_owner_login_or_quota", fake.clone());
    r.on_problem(id, "meta").await.unwrap();
    assert_eq!(status(&pool, id).await.0, "needs_owner");
    assert!(fake.reruns.lock().unwrap().is_empty());
    let message = fake.outcomes.lock().unwrap()[0].clone();
    assert!(
        message.contains("할당량 직접 확인 결과: HTTP 200: remaining 0"),
        "{message}"
    );
    assert!(!message.contains('{'), "no raw JSON reaches the owner: {message}");
    let title: String =
        sqlx::query_scalar("SELECT title FROM inbox_items WHERE id = 'cron:job:job'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(
        title.starts_with("job: 모델 제공자 할당량·결제나 인증 정보를 확인해 주셔야 다시 돌 수 있습니다"),
        "{title}"
    );
}

/// Without a configured quota endpoint no probe runs and the owner text names no provider.
#[tokio::test]
async fn an_unconfigured_quota_endpoint_skips_the_probe_and_names_no_provider() {
    let (pool, id) = seeded("job", json!({"command": "true"}), "HTTP 429 quota exceeded").await;
    let mut hub = HubRuntime::new(pool.clone(), Some("owner-dm".into()));
    hub.quota_url = None;
    hub.transport = false;
    assert!(hub.quota_check().await.is_err());
    let r = Remediator {
        pool: pool.clone(),
        judge: Judge::forced("needs_owner_login_or_quota"),
        runtime: Arc::new(hub),
    };
    crate::locale::scope(crate::locale::OwnerLocale::english_utc(), r.on_problem(id, "meta"))
        .await
        .unwrap();
    let notice: String = sqlx::query_scalar("SELECT text FROM chat_outbox")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(
        notice.starts_with("job: it can run again once you check the model provider quota, billing or credentials"),
        "{notice}"
    );
    assert!(notice.contains("error: HTTP 429 quota exceeded"), "{notice}");
    assert!(!notice.to_ascii_lowercase().contains("mahoquot"), "{notice}");
    assert!(!notice.contains("127.0.0.1"), "{notice}");
    assert!(!notice.chars().any(crate::locale::is_hangul), "{notice}");
}

#[tokio::test]
async fn a_script_bug_opens_a_lane_that_settles_on_the_hubs_rerun() {
    let script = if cfg!(windows) { "C:/jobs/report.py" } else { "/opt/jobs/report.py" };
    let (pool, id) = seeded(
        "Daily Report",
        json!({"name": "daily", "script": format!("python3 {script}")}),
        "Traceback (most recent call last): KeyError 'x'",
    )
    .await;
    let fake = Arc::new(RecordingFake::default());
    let r = remediator(&pool, "script_bug_needs_fix", fake.clone());
    r.on_problem(id, "lead-1").await.unwrap();
    let (state, _) = status(&pool, id).await;
    assert_eq!(state, "remediating");
    let lane = fake.lanes.lock().unwrap()[0].clone();
    assert!(
        lane.key.starts_with("cron-fix-daily-report-"),
        "{}",
        lane.key
    );
    assert!(crate::lanes::state::valid_key(&lane.key));
    assert_eq!(lane.title, "Cron fix: Daily Report");
    assert_eq!(lane.cwd, PathBuf::from(script).parent().unwrap());
    assert_eq!(lane.lead, "lead-1");
    assert!(lane.brief.contains("Job: Daily Report / daily"));
    assert!(lane
        .brief
        .contains("Gateway log (UTC):\nDaily Report Traceback"));
    let signals = crate::lanes::signals::parse_signals(&lane.done).unwrap();
    assert!(
        matches!(&signals[0], crate::lanes::signals::DoneSignal::Command { argv, .. } if argv[..4] == ["ferryx-cli", "hub", "cron", "run-now"] && argv[4] == "Daily Report")
    );
    let stored_lane = problem(&pool, id).await.unwrap().unwrap().lane_key;
    assert_eq!(stored_lane.as_deref(), Some(lane.key.as_str()));
    assert!(
        fake.reruns.lock().unwrap().is_empty(),
        "the lane fixes first; nothing reruns yet"
    );
}

#[tokio::test]
async fn repeated_cron_failure_reuses_the_existing_active_lane() {
    let (pool, first_id) = seeded(
        "daily-report",
        json!({"script": "/opt/jobs/report.py"}),
        "first failure",
    )
    .await;
    let lane_key = "cron-fix-daily-report-live";
    crate::lanes::state::insert_lane(&pool, lane_key, "Cron root-cause remediation", "lead-1", "/opt/jobs", "command true")
        .await
        .unwrap();
    sqlx::query("UPDATE cron_problems SET status = 'remediating', lane_key = ? WHERE CAST(id AS INTEGER) = ?")
        .bind(lane_key)
        .bind(first_id)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO cron_problems(id, job_id, summary, created_at, status, kind, signature, detail, run_id, updated_at) VALUES('2', 'daily-report', 'second failure', ?, 'open', 'failed', 'sig-2', 'second failure', 'r2', ?)")
        .bind(now_rfc3339())
        .bind(now_rfc3339())
        .execute(&pool)
        .await
        .unwrap();

    let fake = Arc::new(RecordingFake::default());
    remediator(&pool, "script_bug_needs_fix", fake.clone())
        .on_problem(2, "lead-2")
        .await
        .unwrap();

    assert!(fake.lanes.lock().unwrap().is_empty(), "must not create a second lane");
    {
        let updates = fake.lane_updates.lock().unwrap();
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].key, lane_key);
        assert_eq!(updates[0].title, "Cron fix: daily-report");
    }
    assert_eq!(problem(&pool, 2).await.unwrap().unwrap().lane_key.as_deref(), Some(lane_key));
}

#[tokio::test]
async fn a_publishing_job_waits_for_the_owner_before_any_rerun() {
    let (pool, id) = seeded(
        "omon-playstore-daily-publish",
        json!({"command": "true"}),
        "connection reset",
    )
    .await;
    let fake = Arc::new(RecordingFake::default());
    let r = remediator(&pool, "transient_retry_once", fake.clone());
    r.on_problem(id, "meta").await.unwrap();
    assert_eq!(status(&pool, id).await.0, "needs_owner");
    let lane = fake.lanes.lock().unwrap()[0].clone();
    assert!(lane.done.contains(".omo/cron-fix/"), "{}", lane.done);
    assert!(fake.reruns.lock().unwrap().is_empty());
    let message = fake.outcomes.lock().unwrap()[0].clone();
    assert!(message.contains("게시 재실행을 명시적으로 승인해 주셔야 다시 돌 수 있습니다"));
    // Approval runs it as an approved (publishing) rerun; its output names the published item.
    fake.receipts
        .lock()
        .unwrap()
        .push(receipt("succeeded", "published https://play.google.com/store/apps/details?id=x"));
    r.approve_rerun(id).await.unwrap();
    assert_eq!(
        fake.reruns.lock().unwrap().as_slice(),
        &[("omon-playstore-daily-publish".to_owned(), true)]
    );
    assert_eq!(status(&pool, id).await.0, "fixed");
}

#[tokio::test]
async fn an_exhausted_budget_and_a_stale_row_both_reach_the_owner() {
    let detail = Detail {
        cause: "boom".into(),
        reruns: MAX_RERUNS,
        ..Detail::default()
    };
    let (pool, id) = seeded(
        "job",
        json!({"command": "true"}),
        &serde_json::to_string(&detail).unwrap(),
    )
    .await;
    sqlx::query("UPDATE cron_problems SET status = 'remediating'")
        .execute(&pool)
        .await
        .unwrap();
    let fake = Arc::new(RecordingFake::default());
    let r = remediator(&pool, "transient_retry_once", fake.clone());
    assert!(r.verify_once(id).await.unwrap().is_none());
    assert!(fake.reruns.lock().unwrap().is_empty());
    assert_eq!(status(&pool, id).await.0, "needs_owner");
    // Approval after an exhausted budget grants exactly one more attempt.
    r.approve_rerun(id).await.unwrap().unwrap();
    assert_eq!(status(&pool, id).await.1.reruns, MAX_RERUNS);

    let stale =
        (chrono::Utc::now() - chrono::TimeDelta::seconds(STALE_REMEDIATING_SECS + 60)).to_rfc3339();
    sqlx::query("UPDATE cron_problems SET status = 'remediating', updated_at = ?")
        .bind(stale)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(r.sweep_stale_remediating().await.unwrap(), 1);
    assert_eq!(status(&pool, id).await.0, "needs_owner");
    assert!(fake
        .outcomes
        .lock()
        .unwrap()
        .last()
        .unwrap()
        .contains("자동 복구가 진행 중 상태에서 멈췄습니다"));
}

#[tokio::test]
async fn the_hub_runtime_queues_lanes_reruns_and_redacted_outcomes() {
    let (pool, id) = seeded(
        "job",
        json!({"command": "printf 'sent 1'"}),
        "Traceback: boom",
    )
    .await;
    let dir = std::env::temp_dir().join(format!("fx-remediate-{}", uuid::Uuid::new_v4().simple()));
    let mut hub = HubRuntime::new(pool.clone(), None);
    hub.briefs = dir.clone();
    hub.log_paths = vec![dir.join("missing.log")];
    let r = Remediator {
        pool: pool.clone(),
        judge: Judge::scripted(|purpose, _, _| match purpose {
            Purpose::CronOutcome => "completed".into(),
            _ => "script_bug_needs_fix".into(),
        }),
        runtime: Arc::new(hub),
    };
    // The scheduler's queued event is what the dispatcher hands over.
    crate::lanes::dispatch::enqueue(
        &pool,
        "job",
        "meta",
        "cron_problem",
        &json!({"problem_id": id}).to_string(),
    )
    .await
    .unwrap();
    assert_eq!(dispatch_once(&pool, &r).await.unwrap(), 1);
    assert_eq!(
        dispatch_once(&pool, &r).await.unwrap(),
        0,
        "a handled event is delivered"
    );
    let key = problem(&pool, id).await.unwrap().unwrap().lane_key.unwrap();
    let (lane_status, brief_path): (String, String) =
        sqlx::query_as("SELECT status, brief_path FROM lanes WHERE key = ?")
            .bind(&key)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(lane_status, "queued");
    let brief = std::fs::read_to_string(&brief_path).unwrap();
    assert!(brief.contains("(gateway log not found; no excerpt)"));
    let question: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM lane_events WHERE kind = 'question' AND lane_key = ?",
    )
    .bind(&key)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(question, 1);

    // Settling the lane reruns the job natively; its real output verifies the fix.
    let remediator = Arc::new(r);
    let checks = {
        // settle_lane uses the installed remediator; call its parts directly.
        let receipt = remediator.verify_once(id).await.unwrap().unwrap();
        assert_eq!(receipt.status, "succeeded");
        assert_eq!(receipt.output.as_deref(), Some("sent 1"));
        receipt
    };
    assert!(verified(&checks, &json!({})).unwrap());
    assert_eq!(status(&pool, id).await.0, "fixed");
    let stored: Vec<String> = sqlx::query_scalar("SELECT message FROM cron_remediation_outcomes")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(
        stored[0], "job: 재실행했고 결과를 확인했습니다: sent 1",
        "{stored:?}"
    );
    let section = digest_section(&pool, chrono::Utc::now())
        .await
        .unwrap()
        .unwrap();
    assert!(
        section.starts_with("## Cron\n- job: failed / fixed (lane: cron-fix-job-"),
        "{section}"
    );
    // A clean success closes the remediation lane.
    reconcile_fixed(&pool, &crate::supervisor::SupervisorRuntime::of_test_thread(), "job", None).await.unwrap();
    let closed: String = sqlx::query_scalar("SELECT status FROM lanes WHERE key = ?")
        .bind(&key)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(closed, "verified_done");
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn owner_tokens_are_redacted_in_stored_copies() {
    assert_eq!(
        redact_token(
            "x\nrun: omo-gateway cron approve-rerun 4 --owner-approved --owner-token abc123"
        ),
        "x\nrun: omo-gateway cron approve-rerun 4 --owner-approved --owner-token <redacted>"
    );
    // Every occurrence, and a second pass changes nothing.
    let twice = redact_token("--owner-token a1 then --owner-token b2 end");
    assert_eq!(
        twice,
        "--owner-token <redacted> then --owner-token <redacted> end"
    );
    assert_eq!(redact_token(&twice), twice);
    assert_eq!(redact_token("no token"), "no token");
    let detail = Detail::parse("plain cause");
    assert_eq!(detail.cause, "plain cause");
    assert_eq!(detail.reruns, 0);
}

#[tokio::test]
async fn a_fixed_problem_reopens_when_a_new_run_fails_the_same_way() {
    let pool = crate::storage::memory().await.unwrap();
    sqlx::query("INSERT INTO scheduled_jobs(id, expression, payload_json, enabled) VALUES('job','every 1h','{}',1)")
        .execute(&pool)
        .await
        .unwrap();
    let fail = |run: &'static str| {
        let pool = pool.clone();
        async move {
            crate::schedule::note_run_health(
                &pool,
                "job",
                run,
                "failed",
                "",
                Some("disk full"),
                &json!({}),
            )
            .await
            .unwrap();
        }
    };
    fail("r1").await;
    fail("r2").await;
    let events = || async {
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM lane_events WHERE kind = 'cron_problem'")
            .fetch_one(&pool)
            .await
            .unwrap()
    };
    assert_eq!(
        events().await,
        1,
        "the same open problem is not queued twice"
    );
    crate::schedule::note_run_health(&pool, "job", "r3", "succeeded", "ok", None, &json!({}))
        .await
        .unwrap();
    let state: String = sqlx::query_scalar("SELECT status FROM cron_problems")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(state, "fixed");
    fail("r4").await;
    let (state, run): (String, String) = sqlx::query_as("SELECT status, run_id FROM cron_problems")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!((state.as_str(), run.as_str()), ("open", "r4"));
    assert_eq!(events().await, 2);
}

#[tokio::test]
async fn two_problems_of_one_job_share_one_open_owner_item() {
    let (pool, first) = seeded("job", json!({"command": "true"}), "HTTP 429 quota exceeded").await;
    sqlx::query("INSERT INTO cron_problems(id, job_id, summary, created_at, status, kind, signature, detail, run_id, updated_at) VALUES('2', 'job', 'disk full', ?, 'open', 'failed', 'sig2', 'disk full', 'r1', ?)")
        .bind(now_rfc3339())
        .bind(now_rfc3339())
        .execute(&pool)
        .await
        .unwrap();
    let fake = Arc::new(RecordingFake::default());
    let r = remediator(&pool, "needs_owner_login_or_quota", fake.clone());
    r.on_problem(first, "meta").await.unwrap();
    let opened: String =
        sqlx::query_scalar("SELECT decided_at FROM inbox_decisions WHERE item_id = 'cron:job:job'")
            .fetch_one(&pool)
            .await
            .unwrap();
    r.on_problem(2, "meta").await.unwrap();
    assert_eq!(status(&pool, 2).await.0, "needs_owner");
    let decisions: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT item_id, status, decided_at FROM inbox_decisions WHERE item_id LIKE 'cron:%'",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        decisions,
        vec![("cron:job:job".to_owned(), "open".to_owned(), opened)]
    );
    // Each escalation still tells the owner how to approve it.
    assert_eq!(fake.outcomes.lock().unwrap().len(), 2);
}

const LEAKED: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

/// 2026-10-29: the same freemoa login failure, first plain and then wrapped in a CDP timeout,
/// reached the owner twice. An unchanged ask is told once until a verified recovery ends it.
#[tokio::test]
async fn the_same_owner_ask_is_told_once_until_the_job_recovers() {
    let pool = crate::storage::memory().await.unwrap();
    sqlx::query("INSERT INTO scheduled_jobs(id, expression, payload_json, enabled) VALUES('collect', 'every 20m', '{\"command\":\"true\"}', 1)")
        .execute(&pool).await.unwrap();
    let hub = |pool: &SqlitePool| {
        let mut hub = HubRuntime::new(pool.clone(), Some("slack:DOWNER".into()));
        hub.transport = false;
        hub
    };
    let r = Remediator {
        pool: pool.clone(),
        judge: Judge::scripted(|purpose, _, _| match purpose {
            Purpose::CronOutcome => "completed".into(),
            _ => "needs_owner_login_or_quota".into(),
        }),
        runtime: Arc::new(hub(&pool)),
    };
    let fail = |id: &'static str, run: &'static str, cause: &'static str| {
        let pool = pool.clone();
        async move {
            sqlx::query("INSERT INTO cron_problems(id, job_id, summary, created_at, status, kind, signature, detail, run_id, updated_at) VALUES(?, 'collect', ?, ?, 'open', 'failed', ?, ?, ?, ?)")
                .bind(id).bind(cause).bind(now_rfc3339()).bind(format!("{id}:{cause}")).bind(cause).bind(run).bind(now_rfc3339())
                .execute(&pool).await.unwrap();
        }
    };
    let decisions = |pool: SqlitePool| async move {
        sqlx::query_scalar::<_, String>("SELECT decision FROM report_suppressions ORDER BY id").fetch_all(&pool).await.unwrap()
    };
    fail("1", "run-1", "freemoa: LOGIN_FAILED").await;
    r.on_problem(1, "meta").await.unwrap();
    fail("2", "run-2", "freemoa: LOGIN_FAILED Error: CDP command timeout").await;
    r.on_problem(2, "meta").await.unwrap();
    assert_eq!(decisions(pool.clone()).await, ["sent", "duplicate"]);
    // A verified recovery ends the ask: the next login failure is news again.
    let fake = Arc::new(RecordingFake::default());
    fake.receipts.lock().unwrap().push(receipt("succeeded", "saved items: 3 (ids 11, 12, 13)"));
    let healer = Remediator { runtime: fake, ..remediator(&pool, "transient_retry_once", Arc::new(RecordingFake::default())) };
    fail("3", "run-3", "connection reset").await;
    healer.on_problem(3, "meta").await.unwrap();
    fail("4", "run-4", "freemoa: LOGIN_FAILED").await;
    r.on_problem(4, "meta").await.unwrap();
    assert_eq!(decisions(pool.clone()).await, ["sent", "duplicate", "sent"]);
}

/// 2026-10-28: the owner notice went through `HubRuntime::outcome` to the owner session (the
/// public home channel) with the full approval token, and was kept in `chat_outbox`.
#[tokio::test]
async fn an_owner_escalation_never_puts_a_secret_in_chat_or_storage() {
    let (pool, id) = seeded("job", json!({"command": "true"}), "HTTP 401 login expired").await;
    let r = Remediator {
        pool: pool.clone(),
        judge: Judge::forced("needs_owner_login_or_quota"),
        runtime: Arc::new(HubRuntime::new(pool.clone(), Some("slack:CHOME".into()))),
    };
    r.on_problem(id, "meta").await.unwrap();
    assert_eq!(status(&pool, id).await.0, "needs_owner");
    let outbox: Vec<String> = sqlx::query_scalar("SELECT text FROM chat_outbox")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(outbox.len(), 1, "{outbox:?}");
    assert!(
        outbox[0].ends_with(&format!("ferryx hub cron approve-rerun {id}")),
        "{outbox:?}"
    );
    let outcomes: Vec<String> = sqlx::query_scalar("SELECT message FROM cron_remediation_outcomes")
        .fetch_all(&pool)
        .await
        .unwrap();
    let detail: String = sqlx::query_scalar("SELECT detail FROM cron_problems")
        .fetch_one(&pool)
        .await
        .unwrap();
    for text in outbox
        .iter()
        .chain(&outcomes)
        .chain(std::iter::once(&detail))
    {
        assert!(!text.contains("--owner-token"), "{text}");
        assert!(!text.contains("approval_hash\":\""), "{text}");
        assert!(
            !text
                .split(|c: char| !c.is_ascii_hexdigit())
                .any(|word| word.len() >= 32),
            "a long hex secret is stored: {text}"
        );
    }
}

/// The owner is told once, in the owner DM: the needs-you notice carries the owner item's alert
/// obligation, so the owner alert sweep does not post the item again. A verified fix is
/// informational and goes to the home channel only.
#[tokio::test]
async fn needs_you_reaches_the_owner_dm_once_and_a_fix_only_the_home_channel() {
    let (pool, id) = seeded("job", json!({"command": "true"}), "HTTP 401 login expired").await;
    let runtime = HubRuntime {
        home_session: Some("home".into()),
        ..HubRuntime::new(pool.clone(), Some("owner-dm".into()))
    };
    let r = Remediator {
        pool: pool.clone(),
        judge: Judge::forced("needs_owner_login_or_quota"),
        runtime: Arc::new(runtime),
    };
    r.on_problem(id, "meta").await.unwrap();
    assert_eq!(
        crate::owner_alert::sweep(&pool, "owner-dm", chrono::Utc::now())
            .await
            .unwrap(),
        0,
        "the cron owner item is not alerted a second time"
    );
    let posted: Vec<String> = sqlx::query_scalar("SELECT session_key FROM chat_outbox")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(posted, vec!["owner-dm".to_owned()]);

    let fixed = HubRuntime {
        home_session: Some("home".into()),
        ..HubRuntime::new(pool.clone(), Some("owner-dm".into()))
    };
    let problem = problem(&pool, id).await.unwrap().unwrap();
    fixed
        .outcome(&problem, "job: cause -> fixed")
        .await
        .unwrap();
    let last: String =
        sqlx::query_scalar("SELECT session_key FROM chat_outbox ORDER BY id DESC LIMIT 1")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(last, "home");
}

#[tokio::test]
async fn leaked_tokens_are_redacted_from_stored_chat_and_their_hashes_revoked() {
    let (pool, id) = seeded("job", json!({"command": "true"}), "timeout").await;
    let leaked = format!(
        "job: needs you - x\nTo approve a rerun, run: omo-gateway cron approve-rerun {id} --owner-approved --owner-token {LEAKED}"
    );
    sqlx::query("INSERT INTO chat_outbox(session_key, platform, text, created_at, delivered_at) VALUES('slack:CHOME', 'slack', ?, ?, ?), ('slack:CHOME', 'slack', 'unrelated', ?, ?)")
        .bind(&leaked)
        .bind(now_rfc3339())
        .bind(now_rfc3339())
        .bind(now_rfc3339())
        .bind(now_rfc3339())
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO messages(id, session_key, role, content) VALUES('m1', 'slack:CHOME', 'assistant', ?)")
        .bind(&leaked)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(crate::outbound_redact::scrub_stored(&pool).await.unwrap(), 2);
    assert_eq!(
        crate::outbound_redact::scrub_stored(&pool).await.unwrap(),
        0,
        "idempotent"
    );
    let texts: Vec<String> =
        sqlx::query_scalar("SELECT text FROM chat_outbox UNION ALL SELECT content FROM messages")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert!(texts.iter().all(|text| !text.contains(LEAKED)), "{texts:?}");
    assert!(texts.contains(&"unrelated".to_owned()));
    assert!(texts
        .iter()
        .any(|text| text.ends_with("--owner-token <redacted>")));

    // A hash minted before the fix is public now: migration 0020 clears it, so the leaked
    // token can no longer approve anything.
    let pre_fix = Detail {
        cause: "timeout".into(),
        approval_hash: Some(hash_owner_token(LEAKED)),
        ..Detail::default()
    };
    sqlx::query("UPDATE cron_problems SET status = 'needs_owner', detail = ?")
        .bind(serde_json::to_string(&pre_fix).unwrap())
        .execute(&pool)
        .await
        .unwrap();
    let r = remediator(&pool, "transient_retry_once", Arc::new(RecordingFake::default()));
    assert!(
        r.approve_rerun_with_token(id, LEAKED).await.is_ok(),
        "precondition: the leaked token works before the migration"
    );
    sqlx::query("UPDATE cron_problems SET status = 'needs_owner', detail = ?")
        .bind(serde_json::to_string(&pre_fix).unwrap())
        .execute(&pool)
        .await
        .unwrap();
    sqlx::raw_sql(include_str!(
        "../../migrations/0021_revoke_leaked_owner_tokens.sql"
    ))
    .execute(&pool)
    .await
    .unwrap();
    assert!(status(&pool, id).await.1.approval_hash.is_none());
    assert_eq!(status(&pool, id).await.1.cause, "timeout");
    assert!(r.approve_rerun_with_token(id, LEAKED).await.is_err());
}

#[tokio::test]
async fn a_delivered_digest_stops_repeating_its_cron_outcomes() {
    let pool = crate::storage::memory().await.unwrap();
    queue_outcome(&pool, 1, "job", "job: old needs you").await.unwrap();
    let digest = crate::inbox::DIGEST_JOB_ID;
    sqlx::query("INSERT INTO cron_runs(id, job_id, status, started_at, finished_at, output) VALUES('d1', ?, 'succeeded', ?, ?, 'digest')")
        .bind(digest)
        .bind(now_rfc3339())
        .bind(now_rfc3339())
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO cron_remediation_outcomes(problem_id, job_id, message, created_at) VALUES(2, 'job', 'job: after the digest', '2999-01-01T00:00:00Z')")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO scheduled_jobs(id, expression, payload_json) VALUES(?, '0 9 * * *', '{}')")
        .bind(digest)
        .execute(&pool)
        .await
        .unwrap();

    crate::schedule::remember_delivery(&pool, digest, Some("slack down")).await.unwrap();
    let pending = || async {
        sqlx::query_scalar::<_, String>("SELECT message FROM cron_remediation_outcomes WHERE delivered_at IS NULL ORDER BY id")
            .fetch_all(&pool)
            .await
            .unwrap()
    };
    assert_eq!(pending().await.len(), 2, "a failed delivery acknowledges nothing");

    crate::schedule::remember_delivery(&pool, digest, None).await.unwrap();
    assert_eq!(pending().await, vec!["job: after the digest".to_owned()]);
}

/// 2026-10-30: a rerun that exited 0 and printed nothing was reported to the owner as fixed.
#[tokio::test]
async fn exit_zero_without_output_is_unverified() {
    let empty = receipt("succeeded", "");
    assert_eq!(
        assess("job", &empty, &json!({})).unwrap().label(),
        "unverified"
    );
    assert!(!verified(&empty, &json!({})).unwrap());
    let silent = receipt("succeeded", "[SILENT]");
    assert_eq!(
        assess("job", &silent, &json!({})).unwrap().label(),
        "unverified"
    );
    let marked = receipt("succeeded", "Traceback (most recent call last):\n  KeyError 'x'");
    assert_eq!(assess("job", &marked, &json!({})).unwrap().label(), "failed");
    let published = json!({"external_effect": true});
    assert_eq!(
        assess("post", &receipt("succeeded", "done, posted"), &published)
            .unwrap()
            .label(),
        "unverified"
    );
    assert_eq!(
        assess("post", &receipt("succeeded", "posted id: 18231"), &published)
            .unwrap()
            .label(),
        "verified"
    );
    assert!(outcome_message("job", &empty, &json!({})).is_err());

    // Through the remediator: the problem goes to the owner, never to `fixed`.
    let (pool, id) = seeded("job", json!({"command": "true"}), "connection reset").await;
    let fake = Arc::new(RecordingFake::default());
    fake.receipts.lock().unwrap().push(receipt("succeeded", ""));
    let r = remediator(&pool, "transient_retry_once", fake.clone());
    r.on_problem(id, "meta").await.unwrap();
    let (state, detail) = status(&pool, id).await;
    assert_eq!(state, "needs_owner");
    assert_eq!(detail.outcome.as_deref(), Some("unverified"));
    let message = fake.outcomes.lock().unwrap().last().cloned().unwrap();
    assert!(
        message.starts_with("job: 재실행은 끝났지만 결과를 확인하지 못했습니다: 종료 코드는 0이지만"),
        "{message}"
    );
}

#[tokio::test]
async fn skipped_or_unassessable_output_never_closes_the_problem() {
    for verdict in ["unverified", "failed", "unavailable"] {
        let (pool, id) = seeded("collect", json!({"command":"true"}), "connection reset").await;
        let fake = Arc::new(RecordingFake::default());
        fake.receipts.lock().unwrap().push(receipt("succeeded", "프리모아 로그인이 필요해 수집을 건너뜁니다. Google 로그인을 해 주세요."));
        let r = Remediator {
            pool: pool.clone(), runtime: fake,
            judge: Judge::scripted(move |purpose, _, _| match purpose {
                Purpose::CronCause => "transient_retry_once".into(),
                Purpose::CronOutcome => verdict.into(),
                _ => panic!("unexpected judgment"),
            }),
        };
        r.on_problem(id, "meta").await.unwrap();
        let (state, detail) = status(&pool, id).await;
        assert_eq!(state, "needs_owner");
        assert_ne!(detail.outcome.as_deref(), Some("verified"));
    }
    assert_eq!(Purpose::CronOutcome.capped_choice(), "unverified");
    assert_eq!(Purpose::CronOutcome.conservative_choice(), "unverified");
}

#[tokio::test]
async fn unavailable_cause_judgment_neither_retries_nor_claims_login_failure() {
    let (pool, id) = seeded("collect", json!({"command":"true"}), "TimeoutError: The operation timed out").await;
    let fake = Arc::new(RecordingFake::default());
    let r = Remediator {
        pool: pool.clone(), runtime: fake.clone(),
        judge: Judge::bare().with_jev_enabled(false),
    };
    r.on_problem(id, "meta").await.unwrap();
    assert_eq!(status(&pool, id).await.0, "needs_owner");
    assert!(fake.reruns.lock().unwrap().is_empty());
    assert!(fake.lanes.lock().unwrap().is_empty());
    assert_eq!(fake.outcomes.lock().unwrap().len(), 1);
    assert_eq!(Purpose::CronCause.capped_choice(), "unknown");
    assert_eq!(Purpose::CronCause.conservative_choice(), "unknown");
}

#[test]
fn owner_text_is_korean() {
    let texts = [
        Outcome::Verified("sent 3".into()).owner_text("job"),
        Outcome::Unverified("출력이 비어 있습니다".into()).owner_text("job"),
        Outcome::NeedsOwner("로그인을 복구".into()).owner_text("job"),
        Outcome::Failed("timeout".into()).owner_text("job"),
        approval_instruction(7),
    ];
    assert_eq!(texts[0], "job: 재실행했고 결과를 확인했습니다: sent 3");
    assert_eq!(
        texts[1],
        "job: 재실행은 끝났지만 결과를 확인하지 못했습니다: 출력이 비어 있습니다"
    );
    assert_eq!(texts[2], "job: 로그인을 복구해 주셔야 다시 돌 수 있습니다");
    assert_eq!(texts[3], "job: 재실행도 실패했습니다: timeout");
    assert!(texts[4].ends_with("ferryx hub cron approve-rerun 7"));
    for text in &texts {
        assert!(
            text.chars().any(|c| ('\u{AC00}'..='\u{D7A3}').contains(&c)),
            "not Korean: {text}"
        );
        assert!(!text.contains("needs you"), "{text}");
        assert!(!text.contains("To approve"), "{text}");
    }
}

fn missing_dir() -> (PathBuf, crate::cron_exec::EnvironmentFault) {
    let root = std::env::temp_dir().join(format!("fx-env-{}", uuid::Uuid::new_v4().simple()));
    let fault = crate::cron_exec::EnvironmentFault {
        missing: crate::cron_exec::MissingKind::WorkingDirectory,
        path: root.to_string_lossy().into_owned(),
    };
    (root, fault)
}

async fn env_jobs(pool: &SqlitePool, fault: &crate::cron_exec::EnvironmentFault, jobs: &[&str]) {
    for job in jobs {
        sqlx::query("INSERT INTO scheduled_jobs(id, expression, payload_json, enabled) VALUES(?, 'every 1h', '{\"command\":\"true\"}', 1)")
            .bind(job).execute(pool).await.unwrap();
        crate::schedule::note_run_health(pool, job, &format!("run-{job}"), "failed", "", Some(fault.message().as_str()), &json!({}))
            .await
            .unwrap();
    }
}

fn env_remediator(pool: &SqlitePool) -> Remediator {
    let mut hub = HubRuntime::new(pool.clone(), Some("slack:DOWNER".into()));
    hub.home_session = Some("slack:CHOME".into());
    hub.transport = false;
    Remediator {
        pool: pool.clone(),
        // A deterministic environment fault never reaches the judge.
        judge: Judge::scripted(|purpose, _, _| panic!("unexpected judgment {purpose:?}")),
        runtime: Arc::new(hub),
    }
}

/// 2026-11-01 09:06-09:30: the cron working directory was deleted and four jobs each sent the
/// owner an English "restore the job's login/credentials" approve-rerun notice. One missing path
/// is one notice naming the path and the jobs, with no approval command and no login guess.
#[tokio::test]
async fn one_missing_path_is_one_owner_notice_for_every_job_it_fails() {
    let pool = crate::storage::memory().await.unwrap();
    let (root, fault) = missing_dir();
    env_jobs(&pool, &fault, &["calendar-alerts", "collect", "playstore"]).await;
    let ids: Vec<i64> = sqlx::query_scalar("SELECT CAST(id AS INTEGER) FROM cron_problems ORDER BY CAST(id AS INTEGER)")
        .fetch_all(&pool).await.unwrap();
    assert_eq!(ids.len(), 3);
    let r = env_remediator(&pool);
    for id in &ids {
        r.on_problem(*id, "meta").await.unwrap();
    }
    let states: Vec<String> = sqlx::query_scalar("SELECT status FROM cron_problems ORDER BY CAST(id AS INTEGER)")
        .fetch_all(&pool).await.unwrap();
    assert_eq!(states, ["needs_owner"; 3]);
    let detail = Detail::parse(&problem(&pool, ids[0]).await.unwrap().unwrap().detail);
    assert_eq!(detail.environment.as_deref(), Some(fault.message().as_str()));
    assert_eq!(detail.reruns, 0, "no rerun can help while the path is missing");
    let outbox: Vec<(String, String)> = sqlx::query_as("SELECT session_key, text FROM chat_outbox")
        .fetch_all(&pool).await.unwrap();
    assert_eq!(outbox.len(), 1, "{outbox:?}");
    let notice = &outbox[0].1;
    assert_eq!(outbox[0].0, "slack:DOWNER");
    assert!(notice.contains(&fault.path) || notice.contains('~'), "{notice}");
    for job in ["calendar-alerts", "collect", "playstore"] {
        assert!(notice.contains(job), "{notice}");
    }
    assert!(notice.contains("로그인이나 결제 문제가 아니라"), "{notice}");
    assert!(!notice.contains("approve-rerun"), "{notice}");
    let items: Vec<String> = sqlx::query_scalar("SELECT item_id FROM inbox_decisions WHERE status = 'open'")
        .fetch_all(&pool).await.unwrap();
    assert_eq!(items, [environment_item_id(&fault)]);
    let incident: String = sqlx::query_scalar("SELECT incident FROM report_suppressions WHERE decision = 'sent'")
        .fetch_one(&pool).await.unwrap();
    assert!(incident.starts_with(&format!("env:{}@", fault.path)), "{incident}");

    // The path is back: the next clean run closes the incident with one recovery result, and
    // the other jobs' clean runs add nothing.
    std::fs::create_dir_all(&root).unwrap();
    sqlx::query("INSERT INTO hub_meta(key, value) VALUES('slack_home_channel', 'CHOME')")
        .execute(&pool).await.unwrap();
    for job in ["collect", "playstore", "calendar-alerts"] {
        crate::schedule::note_run_health(&pool, job, &format!("ok-{job}"), "succeeded", "done 1", None, &json!({}))
            .await
            .unwrap();
    }
    let texts: Vec<String> = sqlx::query_scalar("SELECT text FROM chat_outbox ORDER BY id")
        .fetch_all(&pool).await.unwrap();
    assert_eq!(texts.len(), 2, "{texts:?}");
    assert!(texts[1].contains("다시 생겨 크론이 정상으로 실행됩니다"), "{texts:?}");
    for job in ["calendar-alerts", "collect", "playstore"] {
        assert!(texts[1].contains(job), "{texts:?}");
    }
    let open: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM inbox_decisions WHERE status = 'open'")
        .fetch_one(&pool).await.unwrap();
    assert_eq!(open, 0);
    let states: Vec<String> = sqlx::query_scalar("SELECT status FROM cron_problems")
        .fetch_all(&pool).await.unwrap();
    assert_eq!(states, ["fixed"; 3]);
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn an_english_owner_reads_the_environment_notice_in_english() {
    crate::locale::scope(crate::locale::OwnerLocale::english_utc(), async {
        let pool = crate::storage::memory().await.unwrap();
        let (_, fault) = missing_dir();
        env_jobs(&pool, &fault, &["alerts", "collect"]).await;
        let r = env_remediator(&pool);
        for id in [1, 2] {
            r.on_problem(id, "meta").await.unwrap();
        }
        let texts: Vec<String> = sqlx::query_scalar("SELECT text FROM chat_outbox")
            .fetch_all(&pool).await.unwrap();
        assert_eq!(texts.len(), 1, "{texts:?}");
        assert!(texts[0].starts_with("The cron working directory `"), "{texts:?}");
        assert!(texts[0].contains("is missing, so 2 cron job(s) could not run: alerts, collect"), "{texts:?}");
        assert!(texts[0].contains("not a login or billing problem"), "{texts:?}");
        assert!(!texts[0].chars().any(crate::locale::is_hangul), "{texts:?}");
    })
    .await;
}

/// The path came back before remediation looked: one verified rerun settles the job, no judge.
#[tokio::test]
async fn an_environment_fault_whose_path_is_back_gets_one_verified_rerun() {
    let (root, fault) = missing_dir();
    std::fs::create_dir_all(&root).unwrap();
    let (pool, id) = seeded("job", json!({"command": "true"}), &fault.message()).await;
    let fake = Arc::new(RecordingFake::default());
    fake.receipts.lock().unwrap().push(receipt("succeeded", "sent 2"));
    let r = Remediator {
        pool: pool.clone(),
        judge: Judge::scripted(|purpose, _, _| match purpose {
            Purpose::CronOutcome => "completed".into(),
            other => panic!("unexpected judgment {other:?}"),
        }),
        runtime: fake.clone(),
    };
    r.on_problem(id, "meta").await.unwrap();
    assert_eq!(status(&pool, id).await.0, "fixed");
    assert_eq!(fake.reruns.lock().unwrap().len(), 1);
    let _ = std::fs::remove_dir_all(&root);
}

/// 2026-11-01 12:22: a failed rerun posted "needs you - Verification failed ... {receipt JSON
/// with ANSI escapes}". The notice says what failed and what happens next, without either.
#[tokio::test]
async fn a_failed_verification_tells_what_failed_without_the_receipt_or_ansi() {
    let (pool, id) = seeded("collect", json!({"command": "true"}), "connection reset").await;
    let fake = Arc::new(RecordingFake::default());
    fake.receipts.lock().unwrap().push(RunReceipt {
        job_id: "collect".into(),
        run_id: "932f5e3c-4ba1-4cfd-8a21-aa6f3526fe75".into(),
        status: "failed".into(),
        output: None,
        last_delivery_error: None,
        error: Some("cron script failed with exit code 1: kmong: \u{1b}[31mError: at repl.js:7:56\u{1b}[0m".into()),
    });
    let r = remediator(&pool, "transient_retry_once", fake.clone());
    r.on_problem(id, "meta").await.unwrap();
    assert_eq!(status(&pool, id).await.0, "needs_owner");
    let message = fake.outcomes.lock().unwrap().last().cloned().unwrap();
    assert!(message.starts_with("collect: 재실행도 실패했습니다: cron script failed with exit code 1: kmong: Error: at repl.js:7:56"), "{message}");
    assert!(message.contains("근거: 원래 오류: connection reset"), "{message}");
    assert!(message.contains("다음 실행이 성공하면 이 건은 자동으로 닫힙니다"), "{message}");
    assert!(!message.contains('\u{1b}'), "{message}");
    assert!(!message.contains("[31m"), "{message}");
    assert!(!message.contains('{'), "{message}");
    assert!(!message.contains("932f5e3c"), "{message}");
    // The receipt stays in the problem's evidence for the digest and a remediation lane.
    assert!(status(&pool, id).await.1.evidence.unwrap().contains("932f5e3c"));
    // The rerun ran as part of the failing run's incident.
    assert_eq!(
        crate::cron_exec::with_incident("r0", async { crate::cron_exec::exported_run() }).await.as_deref(),
        Some("r0")
    );

    assert_eq!(strip_ansi("\u{1b}[31mError\u{1b}[0m \u{1b}]0;title\u{7}ok"), "Error ok");
}

/// The collector's own report about a failing run (FERRYX_CRON_RUN_ID) and remediation's
/// notice about the same run are one incident: the owner is told once.
#[tokio::test]
async fn a_collector_report_and_the_remediation_notice_of_one_run_are_told_once() {
    let (pool, id) = seeded("collect", json!({"command": "true"}), "kmong failed").await;
    let collector = crate::report_gate::Report::new(
        "collector", "autopilot", "autopilot:collect-error",
        crate::report_gate::Salience::Action, "외주 오토파일럿 수집 오류",
    ).with_incident(Some("r0".into()));
    crate::report_gate::queue(&pool, "slack:DOWNER", &collector, false).await.unwrap();
    let problem = problem(&pool, id).await.unwrap().unwrap();
    let report = remediation_report(&problem, "collect: 재실행도 실패했습니다: boom", false);
    assert_eq!(report.incident.as_deref(), Some("r0"));
    let (decision, _) = crate::report_gate::queue_delivery(&pool, "slack:DOWNER", &report, false, "x", None)
        .await
        .unwrap();
    assert_eq!(decision, crate::report_gate::Decision::Duplicate);
}

#[test]
fn owner_text_follows_an_english_owner() {
    crate::locale::with(crate::locale::OwnerLocale::english_utc(), || {
        assert_eq!(Outcome::Verified("sent 3".into()).owner_text("job"), "job: reran it and confirmed the result: sent 3");
        assert_eq!(
            Outcome::NeedsOwner("approve another rerun".into()).owner_text("job"),
            "job: it can run again once you approve another rerun"
        );
        assert_eq!(approval_instruction(7), "To approve a rerun, run this on the hub computer: ferryx hub cron approve-rerun 7");
        let report = remediation_report(
            &Problem { id: 1, job_id: "job".into(), kind: "failed".into(), detail: "x".into(),
                status: "needs_owner".into(), lane_key: None, run_id: Some("r1".into()) },
            "job: it can run again once you approve another rerun",
            false,
        );
        assert!(!report.body.chars().any(crate::locale::is_hangul), "{}", report.body);
    });
}

/// 2026-11-12: `needs_owner` committed a bare 'pending' obligation before the gate answered
/// Duplicate, so the item was never posted and the alert sweep skipped it forever.
#[tokio::test]
async fn a_repeated_owner_notice_never_leaves_a_pending_obligation_without_its_outbox_row() {
    let (pool, id) = seeded("collect", json!({"command":"collect-projects"}), "LOGIN_FAILED").await;
    let r = Remediator {
        pool: pool.clone(), judge: Judge::forced("unused"),
        runtime: Arc::new(HubRuntime { transport: false, ..HubRuntime::new(pool.clone(), Some("owner-dm".into())) }),
    };
    let problem = problem(&pool, id).await.unwrap().unwrap();
    for _ in 0..2 {
        r.needs_owner(&problem, &Outcome::Unverified("수집 결과가 없습니다".into()), None).await.unwrap();
    }
    let obligation = format!("{}{}", crate::owner_alert::OBLIGATION_PREFIX, crate::schedule::cron_owner_item_id("collect"));
    let bare: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM delivery_obligations o WHERE o.id = ? AND o.state = 'pending'
           AND NOT EXISTS (SELECT 1 FROM report_delivery_parts p WHERE p.report_id = o.report_id)",
    ).bind(&obligation).fetch_one(&pool).await.unwrap();
    assert_eq!(bare, 0);
    let state: String = sqlx::query_scalar("SELECT state FROM delivery_obligations WHERE id = ?")
        .bind(&obligation).fetch_one(&pool).await.unwrap();
    assert_eq!(state, "pending");
}

/// Seeds a `remediating` problem whose current verification attempt is `current`.
async fn claimed(current: &str) -> (SqlitePool, i64) {
    let detail = Detail {
        cause: "timeout".into(),
        reruns: 1,
        attempt: Some(current.into()),
        ..Detail::default()
    };
    let (pool, id) = seeded("job", json!({"command": "true"}), &detail.encode().unwrap()).await;
    sqlx::query("UPDATE cron_problems SET status = 'remediating' WHERE CAST(id AS INTEGER) = ?")
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
    (pool, id)
}

#[tokio::test]
async fn a_stale_verification_attempt_writes_no_row_and_keeps_the_status() {
    let (pool, id) = claimed("newer").await;
    let stale = Detail { cause: "timeout".into(), attempt: Some("older".into()), ..Detail::default() };
    let owned = record_attempt_outcome(&pool, id, "older", &stale.encode().unwrap(), "fixed")
        .await
        .unwrap();
    assert!(!owned);
    let (state, detail) = status(&pool, id).await;
    assert_eq!(state, "remediating");
    assert_eq!(detail.attempt.as_deref(), Some("newer"));
}

#[tokio::test]
async fn the_current_verification_attempt_writes_its_outcome() {
    let (pool, id) = claimed("current").await;
    let next = Detail {
        cause: "timeout".into(),
        reruns: 1,
        attempt: Some("current".into()),
        outcome: Some("verified".into()),
        ..Detail::default()
    };
    let owned = record_attempt_outcome(&pool, id, "current", &next.encode().unwrap(), "fixed")
        .await
        .unwrap();
    assert!(owned);
    let (state, detail) = status(&pool, id).await;
    assert_eq!(state, "fixed");
    assert_eq!(detail.outcome.as_deref(), Some("verified"));
    assert_eq!(detail.attempt, None);
}

async fn stored_detail(pool: &SqlitePool, id: i64) -> String {
    sqlx::query_scalar("SELECT detail FROM cron_problems WHERE CAST(id AS INTEGER) = ?")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

fn next_attempt(token: &str) -> String {
    Detail { cause: "timeout".into(), reruns: 2, attempt: Some(token.into()), ..Detail::default() }
        .encode()
        .unwrap()
}

#[tokio::test]
async fn two_verifiers_reading_the_same_detail_spend_exactly_one_rerun() {
    let (pool, id) = claimed("previous").await;
    let prior = stored_detail(&pool, id).await;
    let first = spend_attempt(&pool, id, "remediating", &prior, &next_attempt("a")).await.unwrap();
    let second = spend_attempt(&pool, id, "remediating", &prior, &next_attempt("b")).await.unwrap();
    assert!(first);
    assert!(!second);
    let (state, detail) = status(&pool, id).await;
    assert_eq!(state, "remediating");
    assert_eq!(detail.attempt.as_deref(), Some("a"));
    assert_eq!(detail.reruns, 2);
}

#[tokio::test]
async fn a_stale_verifier_cannot_overwrite_a_newer_attempts_detail() {
    let (pool, id) = claimed("previous").await;
    let stale_read = stored_detail(&pool, id).await;
    // A newer attempt claims the problem after the stale verifier read it.
    assert!(spend_attempt(&pool, id, "remediating", &stale_read, &next_attempt("newer")).await.unwrap());
    let newer = stored_detail(&pool, id).await;
    assert!(!spend_attempt(&pool, id, "remediating", &stale_read, &next_attempt("stale")).await.unwrap());
    assert_eq!(stored_detail(&pool, id).await, newer);
    let (state, detail) = status(&pool, id).await;
    assert_eq!(state, "remediating");
    assert_eq!(detail.attempt.as_deref(), Some("newer"));
}

#[tokio::test]
async fn two_outcome_writes_with_the_same_token_record_once() {
    let (pool, id) = claimed("current").await;
    // The first write leaves a nonterminal status, so only the consumed token can refuse the second.
    let first = Detail { cause: "timeout".into(), attempt: Some("current".into()), outcome: Some("rerun".into()), ..Detail::default() };
    let failed = Detail { cause: "timeout".into(), attempt: Some("current".into()), outcome: Some("failed".into()), ..Detail::default() };
    assert!(record_attempt_outcome(&pool, id, "current", &first.encode().unwrap(), "remediating").await.unwrap());
    assert!(!record_attempt_outcome(&pool, id, "current", &failed.encode().unwrap(), "needs_owner").await.unwrap());
    let (state, detail) = status(&pool, id).await;
    assert_eq!(state, "remediating");
    assert_eq!(detail.outcome.as_deref(), Some("rerun"));
    assert_eq!(detail.attempt, None);
}

#[tokio::test]
async fn an_escalation_that_lost_the_token_leaves_a_newer_attempt_untouched() {
    // Attempt A read the row, then an approval re-claimed it for attempt B.
    let (pool, id) = claimed("newer").await;
    let fake = Arc::new(RecordingFake::default());
    let r = remediator(&pool, "timeout", fake.clone());
    let problem = problem(&pool, id).await.unwrap().unwrap();
    let before = stored_detail(&pool, id).await;
    let stale = Detail { cause: "timeout".into(), evidence: Some("stale".into()), ..Detail::default() };
    let escalated = r
        .escalate(
            &problem,
            &Outcome::NeedsOwner("approve a retry".into()),
            Some("stale failure"),
            Some((&stale.encode().unwrap(), Some("older"))),
        )
        .await
        .unwrap();
    assert!(!escalated);
    let (state, detail) = status(&pool, id).await;
    assert_eq!(state, "remediating");
    assert_eq!(detail.attempt.as_deref(), Some("newer"));
    assert_eq!(stored_detail(&pool, id).await, before);
    assert!(fake.outcomes.lock().unwrap().is_empty());
}

#[tokio::test]
async fn the_current_attempts_failure_escalates_to_the_owner() {
    let (pool, id) = claimed("current").await;
    let fake = Arc::new(RecordingFake::default());
    let r = remediator(&pool, "timeout", fake.clone());
    let owned = r
        .record_failure(id, "verification", &HubError::message("rerun spawn failed"), Some("current"))
        .await
        .unwrap();
    assert!(owned);
    let (state, detail) = status(&pool, id).await;
    assert_eq!(state, "needs_owner");
    assert_eq!(detail.attempt, None);
    assert!(detail.evidence.as_deref().unwrap().contains("rerun spawn failed"));
    assert_eq!(fake.outcomes.lock().unwrap().len(), 1);
}

/// A rerun that is overtaken by a newer attempt and then errors.
struct OvertakenThenFails {
    pool: SqlitePool,
    id: i64,
    fake: RecordingFake,
}

#[async_trait]
impl Runtime for OvertakenThenFails {
    async fn open_lane(&self, request: LaneRequest) -> Result<()> {
        self.fake.open_lane(request).await
    }
    async fn rerun(&self, _job: &str, _approved: bool) -> Result<RunReceipt> {
        let (_, mut detail) = status(&self.pool, self.id).await;
        detail.attempt = Some("newer".into());
        sqlx::query("UPDATE cron_problems SET detail = ? WHERE CAST(id AS INTEGER) = ?")
            .bind(detail.encode().unwrap())
            .bind(self.id)
            .execute(&self.pool)
            .await
            .unwrap();
        Err(HubError::message("rerun spawn failed"))
    }
    async fn quota_check(&self) -> Result<Value> {
        self.fake.quota_check().await
    }
    async fn log_excerpt(&self, job: &str) -> Result<String> {
        self.fake.log_excerpt(job).await
    }
    async fn outcome(&self, problem: &Problem, message: &str) -> Result<()> {
        self.fake.outcome(problem, message).await
    }
}

#[tokio::test]
async fn a_superseded_attempt_that_errors_leaves_the_row_untouched() {
    let (pool, id) = claimed("previous").await;
    let runtime = Arc::new(OvertakenThenFails { pool: pool.clone(), id, fake: RecordingFake::default() });
    let r = Remediator {
        pool: pool.clone(),
        judge: Judge::scripted(|_, _, _| "completed".into()),
        runtime: runtime.clone(),
    };
    let before = stored_detail(&pool, id).await;
    assert!(r.verify_once(id).await.unwrap().is_none());
    let (state, detail) = status(&pool, id).await;
    assert_eq!(state, "remediating");
    assert_eq!(detail.attempt.as_deref(), Some("newer"));
    assert_eq!(detail.evidence, Detail::parse(&before).evidence);
    assert!(runtime.fake.outcomes.lock().unwrap().is_empty());
}

/// A rerun that finishes after a newer attempt claimed the problem must not close owner items.
struct Overtaken {
    pool: SqlitePool,
    id: i64,
    fake: RecordingFake,
}

#[async_trait]
impl Runtime for Overtaken {
    async fn open_lane(&self, request: LaneRequest) -> Result<()> {
        self.fake.open_lane(request).await
    }
    async fn rerun(&self, job: &str, approved: bool) -> Result<RunReceipt> {
        // A newer verifier claims the attempt while this rerun is still running.
        let (_, mut detail) = status(&self.pool, self.id).await;
        detail.attempt = Some("newer".into());
        sqlx::query("UPDATE cron_problems SET detail = ? WHERE CAST(id AS INTEGER) = ?")
            .bind(detail.encode().unwrap())
            .bind(self.id)
            .execute(&self.pool)
            .await
            .unwrap();
        self.fake.rerun(job, approved).await
    }
    async fn quota_check(&self) -> Result<Value> {
        self.fake.quota_check().await
    }
    async fn log_excerpt(&self, job: &str) -> Result<String> {
        self.fake.log_excerpt(job).await
    }
    async fn outcome(&self, problem: &Problem, message: &str) -> Result<()> {
        self.fake.outcome(problem, message).await
    }
}

#[tokio::test]
async fn a_superseded_verification_attempt_closes_no_owner_items() {
    let (pool, id) = seeded("job", json!({"command": "true"}), "connection reset").await;
    sqlx::query("UPDATE cron_problems SET status = 'remediating' WHERE CAST(id AS INTEGER) = ?")
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
    for item in [format!("cron:{id}"), "cron:job:job".to_owned()] {
        sqlx::query("INSERT INTO inbox_items(id, source, source_ref, snippet, received_at, raw_hash, collected_at) VALUES(?, 'cron', ?, 's', ?, 'h', ?)")
            .bind(&item)
            .bind(&item)
            .bind(now_rfc3339())
            .bind(now_rfc3339())
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO inbox_decisions(item_id, class, reason, proposed_action, status, decided_at) VALUES(?, 'owner', 'r', 'a', 'open', ?)")
            .bind(item)
            .bind(now_rfc3339())
            .execute(&pool)
            .await
            .unwrap();
    }
    let runtime = Arc::new(Overtaken { pool: pool.clone(), id, fake: RecordingFake::default() });
    let r = Remediator {
        pool: pool.clone(),
        judge: Judge::scripted(|_, _, _| "completed".into()),
        runtime: runtime.clone(),
    };
    assert!(r.verify_once(id).await.unwrap().is_none());
    let (state, detail) = status(&pool, id).await;
    assert_eq!(state, "remediating");
    assert_eq!(detail.attempt.as_deref(), Some("newer"));
    let open: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM inbox_decisions WHERE status = 'open'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(open, 2);
    assert!(runtime.fake.outcomes.lock().unwrap().is_empty());
}

#[tokio::test]
async fn abandoned_queued_remediation_lane_is_reaped_and_unblocks_new_remediation() {
    let (pool, id) = seeded("job-b", json!({"command": "echo hi"}), "KeyError: boom").await;
    let stale = (chrono::Utc::now() - chrono::TimeDelta::seconds(STALE_REMEDIATING_SECS + 120))
        .to_rfc3339();
    // Simulate a remediation lane orphaned in `queued` with 0 turns and its event already skipped.
    sqlx::query(
        "INSERT INTO lanes(key, title, lead_session_key, cwd, session_key, status, done_signals, turns_run, created_at, updated_at, last_activity_at)
         VALUES('cron-fix-old-job-dead', 'Cron fix: old-job', 'lead', '/tmp', 'lead', 'queued', '[]', 0, ?, ?, ?)",
    )
    .bind(&stale)
    .bind(&stale)
    .bind(&stale)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO lane_events(lane_key, lead_session_key, kind, body, created_at, delivered_at, delivery_reason)
         VALUES('cron-fix-old-job-dead', 'lead', 'question', '{\"action\":\"cron remediation lane queued\"}', ?, ?, 'jev_skip')",
    )
    .bind(&stale)
    .bind(&stale)
    .execute(&pool)
    .await
    .unwrap();

    let mut hub = HubRuntime::new(pool.clone(), Some("owner".into()));
    hub.transport = false;
    let r = Remediator {
        pool: pool.clone(),
        judge: Judge::forced("script_bug_needs_fix"),
        runtime: Arc::new(hub),
    };
    r.on_problem(id, "lead").await.unwrap();

    let old_status: String =
        sqlx::query_scalar("SELECT status FROM lanes WHERE key = 'cron-fix-old-job-dead'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(old_status, "closed");

    let new_lanes: Vec<(String, String)> = sqlx::query_as(
        "SELECT key, title FROM lanes WHERE key LIKE 'cron-fix-job-b-%' AND status = 'queued'",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(new_lanes.len(), 1);
    assert_eq!(new_lanes[0].1, "Cron fix: job-b");
}

#[tokio::test]
async fn remediation_brief_includes_aside_login_rule() {
    let (pool, id) = seeded("auth-job", json!({"script": "bun /tmp/collect.ts"}), "HTTP 401").await;
    let fake = Arc::new(RecordingFake::default());
    let r = remediator(&pool, "script_bug_needs_fix", fake.clone());
    r.on_problem(id, "lead-1").await.unwrap();
    let lane = fake.lanes.lock().unwrap()[0].clone();
    assert!(lane.brief.contains("aside repl --account u0"), "{}", lane.brief);
    assert!(lane.brief.contains("FERRYX_CRON_LLM_BIN"), "{}", lane.brief);
}

/// Deliberately gate-less runtime for the rejection contract in the parent test module.
#[derive(Default)]
struct Fake {
    outcomes: Mutex<Vec<String>>,
}

#[async_trait]
impl Runtime for Fake {
    async fn open_lane(&self, _: LaneRequest) -> Result<()> {
        Err(HubError::message("unexpected lane request"))
    }
    async fn rerun(&self, _: &str, _: bool) -> Result<RunReceipt> {
        Err(HubError::message("unexpected rerun"))
    }
    async fn quota_check(&self) -> Result<Value> {
        Err(HubError::message("unexpected quota check"))
    }
    async fn log_excerpt(&self, _: &str) -> Result<String> {
        Err(HubError::message("unexpected log read"))
    }
    async fn outcome(&self, _: &Problem, message: &str) -> Result<()> {
        self.outcomes.lock().unwrap().push(message.to_owned());
        Ok(())
    }
}

// Plan todo 14: a script bug's fix is one supervisor goal.

/// A checkout directory for a cron job: `<tmp>/<name>` with a `.git` directory unless `git` is
/// false. Removed by the caller.
pub(crate) fn job_checkout(git: bool) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("fx-cron-goal-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(dir.join("jobs")).unwrap();
    if git {
        std::fs::create_dir_all(dir.join(".git")).unwrap();
    }
    dir
}

/// A hub with one owner, one project mapped at `checkout` on this machine, and one open
/// problem of job `job` whose working directory is `cwd`.
pub(crate) async fn goal_hub(checkout: &Path, cwd: &Path, job: &str) -> (SqlitePool, i64) {
    let (pool, id) = seeded(
        job,
        json!({"name": "nightly", "workdir": cwd.to_string_lossy(), "command": "true"}),
        "Traceback (most recent call last): KeyError 'x'",
    )
    .await;
    let identity = crate::supervisor::ensure_identity(&pool, "desktop:owner").await.unwrap();
    let project = crate::supervisor::create_project(&pool, &identity.supervisor_id, "jobs", "github.com/example/jobs")
        .await
        .unwrap();
    crate::supervisor::bind_project_host(
        &pool,
        &project.project_id,
        crate::agent_control::LOCAL_HOST_ID,
        &checkout.join(".git").to_string_lossy(),
    )
    .await
    .unwrap();
    (pool, id)
}

/// The hub runtime with the owner DM set, posting nothing (its gate still records decisions).
pub(crate) fn quiet_hub(pool: &SqlitePool, dir: &Path) -> Remediator {
    let mut hub = HubRuntime::new(pool.clone(), Some("owner-dm".into()));
    hub.briefs = dir.join("briefs");
    hub.log_paths = vec![dir.join("missing.log")];
    hub.transport = false;
    Remediator {
        pool: pool.clone(),
        judge: Judge::scripted(|purpose, _, _| match purpose {
            Purpose::CronOutcome => "completed".into(),
            _ => "script_bug_needs_fix".into(),
        }),
        runtime: Arc::new(hub),
    }
}

async fn count(pool: &SqlitePool, sql: &str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
}

/// `(goal_id, lane_key, run_state, state_detail)` of the one goal.
async fn the_goal(pool: &SqlitePool) -> (String, String, String, Option<String>) {
    sqlx::query_as("SELECT goal_id, lane_key, run_state, state_detail FROM supervisor_goals")
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_cron_problem_yields_one_verified_supervisor_goal_and_no_lane() {
    let checkout = job_checkout(true);
    let cwd = checkout.join("jobs");
    let (pool, id) = goal_hub(&checkout, &cwd, "nightly-report").await;
    let r = quiet_hub(&pool, &checkout);
    crate::lanes::dispatch::enqueue(&pool, "nightly-report", "meta", "cron_problem", &json!({"problem_id": id}).to_string())
        .await
        .unwrap();
    assert_eq!(dispatch_once(&pool, &r).await.unwrap(), 1);

    assert_eq!(count(&pool, "SELECT COUNT(*) FROM supervisor_goals").await, 1);
    let (goal_id, lane_key, run_state, _) = the_goal(&pool).await;
    assert_eq!(run_state, "ready");
    let (adapter, source, principal): (String, String, String) = sqlx::query_as(
        "SELECT source_adapter, source_message_id, owner_principal FROM supervisor_requests",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        (adapter.as_str(), source.as_str(), principal.as_str()),
        ("system", format!("system:cron-problem-{id}").as_str(), "desktop:owner")
    );
    assert!(crate::supervisor::system_work::is_cron_goal(&pool, &goal_id).await.unwrap());
    // No legacy lane, and nothing tells a lead to drive one.
    assert_eq!(count(&pool, "SELECT COUNT(*) FROM lanes WHERE key LIKE 'cron-fix-%'").await, 0);
    assert_eq!(count(&pool, "SELECT COUNT(*) FROM lane_events WHERE body LIKE '%lane.drive%'").await, 0);
    let stored = problem(&pool, id).await.unwrap().unwrap();
    assert_eq!(stored.lane_key.as_deref(), Some(lane_key.as_str()));
    assert_eq!(stored.status, "remediating");
    // The goal: its title, the job's live checkout, an edit-and-test grant.
    let (title, lane_cwd): (String, String) = sqlx::query_as("SELECT title, cwd FROM lanes WHERE key = ?")
        .bind(&lane_key)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(title, "Fix cron nightly");
    assert_eq!(lane_cwd, cwd.to_string_lossy());
    let grant = crate::supervisor::admission::goal_grant(&pool, &goal_id).await.unwrap();
    assert_eq!(
        grant,
        vec![
            crate::supervisor::admission::OperationClass::Edit,
            crate::supervisor::admission::OperationClass::Test
        ]
    );
    // One requirement whose verifier Ferryx itself runs: the job's run-now, as this goal.
    let requirements: Vec<(String, String, String)> =
        sqlx::query_as("SELECT req_id, text, verifier FROM lane_goal_requirements WHERE lane_key = ?")
            .bind(&lane_key)
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(requirements.len(), 1);
    assert_eq!((requirements[0].0.as_str(), requirements[0].1.as_str()), ("r1", "the job's next run succeeds"));
    let signal = crate::goals::evidence::verifier_signal(&requirements[0].2);
    assert!(
        matches!(&signal, Some(crate::lanes::signals::DoneSignal::Command { argv, .. })
            if *argv == verifier_argv("nightly-report", &goal_id)
                && argv[argv.len() - 1] == format!("verifier:{goal_id}")),
        "{signal:?}"
    );
    // The brief is the worker's instruction, without the legacy lane's Done line.
    let instruction: String = sqlx::query_scalar("SELECT instruction FROM supervisor_dispatches WHERE goal_id = ?")
        .bind(&goal_id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(instruction.contains("Job: nightly-report / nightly"), "{instruction}");
    assert!(!instruction.contains("Done = "), "{instruction}");
    assert!(!instruction.contains("lane.drive") && !instruction.contains("omo-gateway"), "{instruction}");

    // A second failure of the same job joins the live goal: still one goal, no lane, no event.
    sqlx::query("INSERT INTO cron_problems(id, job_id, summary, created_at, status, kind, signature, detail, run_id, updated_at) VALUES('2', 'nightly-report', 'again', ?, 'open', 'failed', 'sig-2', 'again', 'r2', ?)")
        .bind(now_rfc3339())
        .bind(now_rfc3339())
        .execute(&pool)
        .await
        .unwrap();
    r.on_problem(2, "meta").await.unwrap();
    assert_eq!(count(&pool, "SELECT COUNT(*) FROM supervisor_goals").await, 1);
    assert_eq!(count(&pool, "SELECT COUNT(*) FROM lanes WHERE key LIKE 'cron-fix-%'").await, 0);
    assert_eq!(count(&pool, "SELECT COUNT(*) FROM lane_events WHERE kind = 'question'").await, 0);
    assert_eq!(problem(&pool, 2).await.unwrap().unwrap().lane_key.as_deref(), Some(lane_key.as_str()));
    let _ = std::fs::remove_dir_all(checkout);
}

#[tokio::test]
async fn on_an_upgraded_hub_a_cron_problem_is_a_supervisor_goal_not_a_legacy_lane() {
    // Legacy history (an omo import) once closed the unified intake and opened a cron-fix lane.
    let checkout = job_checkout(true);
    let cwd = checkout.join("jobs");
    let (pool, id) = goal_hub(&checkout, &cwd, "nightly-report").await;
    crate::supervisor::cutover::note_import(&pool).await.unwrap();
    let r = quiet_hub(&pool, &checkout);
    r.on_problem(id, "meta").await.unwrap();
    assert_eq!(count(&pool, "SELECT COUNT(*) FROM supervisor_goals").await, 1);
    assert_eq!(count(&pool, "SELECT COUNT(*) FROM lanes WHERE key LIKE 'cron-fix-%'").await, 0);
    let (_, lane_key, _, _) = the_goal(&pool).await;
    assert_eq!(problem(&pool, id).await.unwrap().unwrap().lane_key.as_deref(), Some(lane_key.as_str()));
    let _ = std::fs::remove_dir_all(checkout);
}

#[tokio::test]
async fn a_job_in_no_supervisor_project_needs_the_owner_and_admits_no_goal() {
    let checkout = job_checkout(true);
    let elsewhere = job_checkout(true);
    let (pool, id) = goal_hub(&checkout, &elsewhere.join("jobs"), "nightly-report").await;
    let r = quiet_hub(&pool, &checkout);
    r.on_problem(id, "meta").await.unwrap();
    assert_eq!(count(&pool, "SELECT COUNT(*) FROM supervisor_goals").await, 0);
    let stored = problem(&pool, id).await.unwrap().unwrap();
    assert_eq!(stored.status, "needs_owner");
    assert_eq!(stored.lane_key, None);
    assert_eq!(count(&pool, "SELECT COUNT(*) FROM lanes").await, 0);
    let told: Vec<String> = sqlx::query_scalar("SELECT message FROM cron_remediation_outcomes")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert!(told.iter().any(|message| message.contains(CRON_NO_PROJECT)), "{told:?}");
    let _ = std::fs::remove_dir_all(checkout);
    let _ = std::fs::remove_dir_all(elsewhere);
}

#[tokio::test]
async fn a_job_whose_cwd_is_not_a_git_checkout_is_held_for_the_owner() {
    let checkout = job_checkout(false);
    let cwd = checkout.join("jobs");
    let (pool, id) = goal_hub(&checkout, &cwd, "nightly-report").await;
    quiet_hub(&pool, &checkout).on_problem(id, "meta").await.unwrap();
    let (_, _, state, detail) = the_goal(&pool).await;
    assert_eq!(state, "awaiting_owner");
    assert!(detail.as_deref().is_some_and(|detail| detail.starts_with(CRON_CWD_NOT_GIT)), "{detail:?}");
    // The problem follows its goal: it waits for the owner with the goal's reason.
    follow_goals(&pool).await.unwrap();
    let (status, detail) = status(&pool, id).await;
    assert_eq!(status, "needs_owner");
    assert!(detail.evidence.as_deref().is_some_and(|evidence| evidence.contains(CRON_CWD_NOT_GIT)), "{detail:?}");
    let _ = std::fs::remove_dir_all(checkout);
}

#[tokio::test]
async fn a_job_too_slow_to_verify_is_held_for_the_owner() {
    let checkout = job_checkout(true);
    let cwd = checkout.join("jobs");
    let (pool, id) = goal_hub(&checkout, &cwd, "nightly-report").await;
    for (run, secs) in [("s1", 150), ("s2", 180), ("s3", 30)] {
        let started = chrono::Utc::now() - chrono::TimeDelta::hours(1);
        let finished = started + chrono::TimeDelta::seconds(secs);
        sqlx::query("INSERT INTO cron_runs(id, job_id, status, started_at, finished_at, output) VALUES(?, 'nightly-report', 'failed', ?, ?, '')")
            .bind(run)
            .bind(started.to_rfc3339())
            .bind(finished.to_rfc3339())
            .execute(&pool)
            .await
            .unwrap();
    }
    quiet_hub(&pool, &checkout).on_problem(id, "meta").await.unwrap();
    let (_, _, state, detail) = the_goal(&pool).await;
    assert_eq!(state, "awaiting_owner");
    assert!(detail.as_deref().is_some_and(|detail| detail.starts_with(CRON_VERIFY_TOO_SLOW)), "{detail:?}");
    let _ = std::fs::remove_dir_all(checkout);
}

/// Records one clean run of `job` started by `by`, then settles the job as the scheduler does.
pub(crate) async fn clean_run(pool: &SqlitePool, job: &str, run: &str, by: &str) {
    let at = now_rfc3339();
    sqlx::query("INSERT INTO cron_runs(id, job_id, status, started_at, finished_at, output, started_by) VALUES(?, ?, 'succeeded', ?, ?, 'ok', ?)")
        .bind(run)
        .bind(job)
        .bind(&at)
        .bind(&at)
        .bind(by)
        .execute(pool)
        .await
        .unwrap();
    crate::schedule::resolve_after_success(pool, job, &now_rfc3339(), Some(run)).await.unwrap();
}

#[tokio::test]
async fn only_a_natural_recovery_cancels_the_goal_and_it_posts_nothing() {
    let checkout = job_checkout(true);
    let cwd = checkout.join("jobs");
    let (pool, id) = goal_hub(&checkout, &cwd, "nightly-report").await;
    quiet_hub(&pool, &checkout).on_problem(id, "meta").await.unwrap();
    let (goal_id, _, _, _) = the_goal(&pool).await;
    // The goal's own verifier run succeeding is the goal's evidence, not a recovery.
    clean_run(&pool, "nightly-report", "v1", &format!("verifier:{goal_id}")).await;
    let (_, _, state, _) = the_goal(&pool).await;
    assert_eq!(state, "ready");
    assert_eq!(status(&pool, id).await.0, "fixed");
    // Once that run verified the fix, a later clean run is no recovery either: the goal's
    // completion decides.
    sqlx::query("UPDATE cron_problems SET status = 'remediating'").execute(&pool).await.unwrap();
    clean_run(&pool, "nightly-report", "s1", crate::schedule::STARTED_BY_SCHEDULED).await;
    let (_, _, state, _) = the_goal(&pool).await;
    assert_eq!(state, "ready");
    let _ = std::fs::remove_dir_all(checkout);

    // Another goal's verifier is not this goal's, whose fix nothing verified: it recovered.
    let checkout = job_checkout(true);
    let cwd = checkout.join("jobs");
    let (pool, id) = goal_hub(&checkout, &cwd, "nightly-report").await;
    quiet_hub(&pool, &checkout).on_problem(id, "meta").await.unwrap();
    let posted = count(&pool, "SELECT COUNT(*) FROM chat_outbox").await;
    clean_run(&pool, "nightly-report", "v2", "verifier:another-goal").await;
    let (_, _, state, detail) = the_goal(&pool).await;
    assert_eq!(state, "cancelled");
    assert!(detail.as_deref().is_some_and(|detail| detail.starts_with(CRON_RECOVERED)), "{detail:?}");
    assert_eq!(count(&pool, "SELECT COUNT(*) FROM chat_outbox").await, posted, "a recovery posts nothing");
    // A cancel that was not the owner's leaves the fixed problem fixed.
    follow_goals(&pool).await.unwrap();
    assert_eq!(status(&pool, id).await.0, "fixed");
    let _ = std::fs::remove_dir_all(checkout);
}

#[tokio::test]
async fn a_scheduled_success_cancels_the_goal_recovered() {
    let checkout = job_checkout(true);
    let cwd = checkout.join("jobs");
    let (pool, id) = goal_hub(&checkout, &cwd, "nightly-report").await;
    quiet_hub(&pool, &checkout).on_problem(id, "meta").await.unwrap();
    clean_run(&pool, "nightly-report", "s1", crate::schedule::STARTED_BY_SCHEDULED).await;
    let (_, lane_key, state, detail) = the_goal(&pool).await;
    assert_eq!(state, "cancelled");
    assert!(detail.as_deref().is_some_and(|detail| detail.starts_with(CRON_RECOVERED)), "{detail:?}");
    // The goal's lane is the supervisor's: the legacy close does not touch it.
    let history: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM lane_history WHERE lane_key = ? AND reason = 'cron natural clean success'")
        .bind(&lane_key)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(history, 0);
    let _ = std::fs::remove_dir_all(checkout);
}

/// A natural recovery recorded with no generation context at hand cancels the goal through
/// the running generation's runtime: a send of the goal it had already claimed is refused by
/// that generation's typing fence.
#[tokio::test]
async fn a_natural_recovery_revokes_a_claimed_send_in_the_running_generation() {
    let _current = crate::supervisor::runtime::CURRENT_TESTS.lock().await;
    let checkout = job_checkout(true);
    let cwd = checkout.join("jobs");
    let (pool, id) = goal_hub(&checkout, &cwd, "nightly-report").await;
    quiet_hub(&pool, &checkout).on_problem(id, "meta").await.unwrap();
    let (goal_id, ..) = the_goal(&pool).await;
    let (request_id, revision, generation): (String, i64, i64) = sqlx::query_as(
        "SELECT d.request_id, d.goal_revision, b.generation FROM supervisor_dispatches d
           JOIN supervisor_execution_bindings b ON b.goal_id = d.goal_id
          WHERE d.goal_id = ? ORDER BY d.id DESC LIMIT 1",
    )
    .bind(&goal_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    let live = crate::supervisor::SupervisorRuntime::new();
    crate::supervisor::claim_dispatch(&pool, &live, &request_id, revision, generation).await.unwrap();
    crate::supervisor::SupervisorRuntime::install_current(&live);
    clean_run(&pool, "nightly-report", "s1", crate::schedule::STARTED_BY_SCHEDULED).await;
    crate::supervisor::SupervisorRuntime::clear_current(live.id());
    assert_eq!(the_goal(&pool).await.2, "cancelled");
    assert!(
        live.revocations().check_before_typing(&request_id).is_err(),
        "the running generation's fence refuses the claimed send"
    );
    let _ = std::fs::remove_dir_all(checkout);
}

#[tokio::test]
async fn a_cron_problem_follows_its_goal() {
    let checkout = job_checkout(true);
    let cwd = checkout.join("jobs");
    let (pool, id) = goal_hub(&checkout, &cwd, "nightly-report").await;
    quiet_hub(&pool, &checkout).on_problem(id, "meta").await.unwrap();
    let set = |state: &'static str, detail: &'static str| {
        let pool = pool.clone();
        async move {
            // A goal ends only with its lane (migration 0067): close the lane first.
            if matches!(state, "completed" | "cancelled") {
                sqlx::query("UPDATE lanes SET status = 'closed' WHERE key IN (SELECT lane_key FROM supervisor_goals)")
                    .execute(&pool)
                    .await
                    .unwrap();
            }
            sqlx::query("UPDATE supervisor_goals SET run_state = ?, state_detail = ?")
                .bind(state)
                .bind(detail)
                .execute(&pool)
                .await
                .unwrap();
            follow_goals(&pool).await.unwrap();
        }
    };
    set("degraded", "LAUNCH_FAILED: no agent").await;
    let (state, detail) = status(&pool, id).await;
    assert_eq!(state, "needs_owner");
    assert!(detail.evidence.as_deref().is_some_and(|evidence| evidence.contains("LAUNCH_FAILED")), "{detail:?}");
    set("running", "").await;
    assert_eq!(status(&pool, id).await.0, "remediating");
    set("cancelled", "OWNER_CANCELLED: by desktop").await;
    assert_eq!(status(&pool, id).await.0, "ignored");
    sqlx::query("UPDATE cron_problems SET status = 'remediating'").execute(&pool).await.unwrap();
    set("completed", "VERIFIED: {}").await;
    assert_eq!(status(&pool, id).await.0, "fixed");
    // A problem following a goal is never swept as stale.
    sqlx::query("UPDATE cron_problems SET status = 'remediating', updated_at = '2000-01-01T00:00:00+00:00'")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(quiet_hub(&pool, &checkout).sweep_stale_remediating().await.unwrap(), 0);
    let _ = std::fs::remove_dir_all(checkout);
}

#[tokio::test]
async fn a_publishing_fix_waits_for_the_owner_after_its_staged_file_passes() {
    let checkout = job_checkout(true);
    let cwd = checkout.join("jobs");
    let (pool, id) = goal_hub(&checkout, &cwd, "omon-playstore-daily-publish").await;
    quiet_hub(&pool, &checkout).on_problem(id, "meta").await.unwrap();
    let (goal_id, lane_key, state, _) = the_goal(&pool).await;
    assert_eq!(state, "ready");
    // No immediate owner ask: the goal's staged-file check comes first.
    assert_eq!(status(&pool, id).await.0, "remediating");
    let verifier: String = sqlx::query_scalar("SELECT verifier FROM lane_goal_requirements WHERE lane_key = ?")
        .bind(&lane_key)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(
        matches!(crate::goals::evidence::verifier_signal(&verifier), Some(crate::lanes::signals::DoneSignal::File { .. })),
        "{verifier}"
    );
    assert!(verifier.contains(&format!(".omo/cron-fix/{goal_id}.ready")), "{verifier}");
    // Completion holds it for the owner until the approved rerun fixed the problem.
    let hold = publish_hold(&pool, &lane_key).await.unwrap().unwrap();
    assert!(hold.starts_with(CRON_PUBLISH_APPROVAL) && hold.contains(&format!("approve-rerun {id}")), "{hold}");
    sqlx::query("UPDATE cron_problems SET status = 'fixed'").execute(&pool).await.unwrap();
    assert_eq!(publish_hold(&pool, &lane_key).await.unwrap(), None);
    let _ = std::fs::remove_dir_all(checkout);
}

// A cron goal's worker leaves its fix uncommitted in the job's live checkout (its grant has no
// Commit or Push); the job's verified run decides done.

fn git_in(root: &Path, args: &[&str]) {
    let output = crate::child_env::std_command("git")
        .args(["-c", "user.name=qa", "-c", "user.email=qa@example.invalid", "-c", "commit.gpgsign=false", "-C"])
        .arg(root)
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&output.stderr));
}

/// A real git checkout for a cron job, a repository of its own wherever the temp dir is: the
/// job's `jobs/run.sh` (exits 1, the bug) committed, and with `remote` that commit on
/// `origin/main`. Removed by the caller.
fn git_job_checkout(remote: bool) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("fx-cron-goal-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(dir.join("jobs")).unwrap();
    git_in(&dir, &["init", "-q"]);
    std::fs::write(dir.join("jobs/run.sh"), "exit 1\n").unwrap();
    git_in(&dir, &["add", "jobs/run.sh"]);
    git_in(&dir, &["commit", "-q", "-m", "job"]);
    if remote {
        git_in(&dir, &["remote", "add", "origin", "https://example.invalid/jobs.git"]);
        git_in(&dir, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
    }
    dir
}

/// Answers the completion driver's judge turns in order: the assessment, then the blind check.
struct ScriptedTurns(Mutex<Vec<&'static str>>);

#[async_trait]
impl crate::lanes::kibitzer::ModelTurn for ScriptedTurns {
    async fn complete(&self, _prompt: &str) -> Result<String> {
        let mut answers = self.0.lock().unwrap();
        if answers.is_empty() {
            return Err(HubError::message("no scripted answer"));
        }
        Ok(answers.remove(0).to_owned())
    }
}

/// The worker fixes the job's tracked script in its live checkout and leaves it uncommitted:
/// the edit is evidence, not a refusal, and the job's verified run completes the goal and fixes
/// the problem, even when a scheduled run succeeded before the grading.
async fn an_uncommitted_cron_fix_completes_its_goal(remote: bool) {
    use crate::agent_control::{FixedLauncher, RecordingControl, LOCAL_HOST_ID};
    use crate::supervisor::completion::{CompletionDriver, CompletionHandler};
    let checkout = git_job_checkout(remote);
    let cwd = checkout.join("jobs");
    let (pool, id) = goal_hub(&checkout, &cwd, "nightly-report").await;
    quiet_hub(&pool, &checkout).on_problem(id, "meta").await.unwrap();
    let (goal_id, lane_key, _, _) = the_goal(&pool).await;
    // The test has no ferryx-cli: the verifier stands in as the job's own script run live
    // (`sh -c` names no script to pin), and its run-now's record is written below.
    sqlx::query("UPDATE lane_goal_requirements SET verifier = ? WHERE lane_key = ?")
        .bind(format!("command {}", json!(["sh", "-c", "sh run.sh"])))
        .bind(&lane_key)
        .execute(&pool)
        .await
        .unwrap();
    let control = Arc::new(RecordingControl::observing());
    *control.result.lock().unwrap() = json!({
        "session": {"state": "idle", "stateSource": "provider", "tier": "provider", "pending": null,
                    "screen": {"revision": "r1", "text": "fixed run.sh"}}
    });
    crate::supervisor::dispatcher::Dispatcher::new(
        pool.clone(), crate::supervisor::SupervisorRuntime::of_test_thread(),
        control.clone(),
        Arc::new(FixedLauncher::new("pane-cron")),
        LOCAL_HOST_ID,
    )
    .drain()
    .await;
    let lane_cwd: String = sqlx::query_scalar("SELECT cwd FROM lanes WHERE key = ?")
        .bind(&lane_key)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(lane_cwd, cwd.to_string_lossy(), "the worker runs in the live checkout");

    std::fs::write(cwd.join("run.sh"), "exit 0\n").unwrap();
    // The worker files its typed final report, then its run settles.
    let reporter = crate::lanes::evidence::Reporter { host_id: LOCAL_HOST_ID.into(), session_id: "pane-cron".into() };
    let report = crate::lanes::evidence::ReportInput {
        lane_key: &lane_key,
        kind: crate::lanes::evidence::ReportKind::Finished,
        text: "Result: run.sh exits 0\nChanges: jobs/run.sh\nChecks run: sh run.sh (exit 0)\nChecks not run: none\nHandoff: the fix stays uncommitted in the live checkout",
        files: &[],
        receipts: &[],
    };
    crate::lanes::evidence::report(&pool, &reporter, &crate::lanes::evidence::GitRemote, &report, chrono::Utc::now().timestamp_millis())
        .await
        .unwrap();
    let settled = crate::supervisor::receipts::record_pty_settle(&pool, &crate::supervisor::SupervisorRuntime::of_test_thread(), LOCAL_HOST_ID, "pane-cron", RecordingControl::EPOCH, 1_000)
        .await
        .unwrap();
    assert!(matches!(settled, crate::supervisor::receipts::PtySettle::Settled(_)), "{settled:?}");
    let bundle = crate::goals::evidence::collect_for_run(&pool, control.as_ref(), &lane_key, None, None, &[])
        .await
        .unwrap();
    let edit = bundle.get("git:dirty").unwrap_or_else(|| panic!("{bundle:?}"));
    assert_eq!(edit.passed, None, "{edit:?}");
    assert!(edit.detail.contains("jobs/run.sh"), "{edit:?}");

    // The verifier's run-now succeeded, then a scheduled run did: the verified fix is not
    // cancelled as a recovery.
    clean_run(&pool, "nightly-report", "v1", &format!("verifier:{goal_id}")).await;
    clean_run(&pool, "nightly-report", "s1", crate::schedule::STARTED_BY_SCHEDULED).await;
    assert_eq!(the_goal(&pool).await.2, "running", "a verified fix is not cancelled as a recovery");

    let model = Arc::new(ScriptedTurns(Mutex::new(vec![
        r#"{"gaps":[],"decision":{"decision":"complete"}}"#,
        r#"{"requirements":[{"req_id":"r1","met":true,"evidence_refs":["sig:req:r1"]}]}"#,
    ])));
    let judge = Arc::new(Judge::bare().with_pool(pool.clone()).with_fallback(model));
    let driver = CompletionDriver::new(pool.clone(), crate::supervisor::SupervisorRuntime::of_test_thread(), judge, control.clone(), LOCAL_HOST_ID);
    // The settle's wake moves the goal to verifying and grades it, as the daemon does.
    let tick = crate::supervisor::wakes::WakeScheduler::new(pool.clone(), crate::supervisor::SupervisorRuntime::of_test_thread(), Arc::new(CompletionHandler::new(pool.clone(), driver)))
        .tick(chrono::DateTime::parse_from_rfc3339("2026-10-27T12:00:00Z").unwrap().with_timezone(&chrono::Utc))
        .await
        .unwrap();
    assert_eq!(tick.delivered.len(), 1, "{tick:?}");
    // The converged grading is a done claim; its window closes on the job's verified run.
    assert_eq!(the_goal(&pool).await.2, "verifying");
    let after = chrono::Utc::now()
        + chrono::Duration::seconds(crate::lanes::settle::OBJECTION_WINDOW_SECS + 1);
    let settled = crate::lanes::settle::settle_claim(
        &pool, &crate::supervisor::SupervisorRuntime::of_test_thread(),
        crate::lanes::settle::SettleTarget { key: &lane_key, cwd: &lane_cwd },
        after,
    )
    .await
    .unwrap();
    assert!(settled.passed(), "{settled:?}");
    let (_, _, state, detail) = the_goal(&pool).await;
    assert_eq!(state, "completed", "{detail:?}");
    follow_goals(&pool).await.unwrap();
    assert_eq!(status(&pool, id).await.0, "fixed");
    assert_eq!(std::fs::read_to_string(cwd.join("run.sh")).unwrap(), "exit 0\n", "the fix stays in place");
    let _ = std::fs::remove_dir_all(checkout);
}

#[tokio::test]
async fn an_uncommitted_cron_fix_completes_with_a_remote() {
    an_uncommitted_cron_fix_completes_its_goal(true).await;
}

#[tokio::test]
async fn an_uncommitted_cron_fix_completes_without_a_remote() {
    an_uncommitted_cron_fix_completes_its_goal(false).await;
}

/// Todo 18: every collector error code outsourcing-autopilot prints maps to its owner action by
/// table, without a judge call.
#[test]
fn every_collector_error_code_maps_to_its_owner_action() {
    use FailureClass::*;
    let cases: [(&str, FailureClass, &str, &str); 11] = [
        ("kmong-messages: AMBIGUOUS_IDENTITY: 크몽 카카오 로그인이 회원가입 화면으로 이어져 중단했습니다", AmbiguousIdentity, "AMBIGUOUS_IDENTITY",
         "collect: it can run again once you choose which Kmong account the job should use in Aside (u0)"),
        ("freemoa: LOGIN_REQUIRED", LoginRequired, "LOGIN_REQUIRED", "collect: it can run again once you log in to Freemoa in Aside (u0)"),
        ("freemoa: LOGIN_FAILED", LoginRequired, "LOGIN_FAILED", "collect: it can run again once you log in to Freemoa in Aside (u0)"),
        ("fiverr: FIVERR_LOGIN_REQUIRED: sign in to Fiverr in Aside", LoginRequired, "FIVERR_LOGIN_REQUIRED", "collect: it can run again once you log in to Fiverr in Aside (u0)"),
        ("kmong-orders: ACCOUNT_LOGIN_REQUIRED", LoginRequired, "ACCOUNT_LOGIN_REQUIRED", "collect: it can run again once you log in to Kmong in Aside (u0)"),
        ("freemoa: PASSKEY_REQUIRED", PasskeyRequired, "PASSKEY_REQUIRED", "collect: it can run again once you approve the Freemoa passkey in Aside (u0)"),
        ("Error: CDP command timeout: Page.navigate", BrowserTimeout, "CDP timeout", "collect: the rerun failed too: browser did not respond"),
        // An explicit login failure decides even when a browser timeout is reported with it.
        ("freemoa: LOGIN_FAILED Error: CDP command timeout", LoginRequired, "LOGIN_FAILED", "collect: it can run again once you log in to Freemoa in Aside (u0)"),
        // Wishket and Freelancer report a missing login form when the session is gone.
        ("wishket: LOGIN_FORM_MISSING https://auth.wishket.com/login", LoginRequired, "LOGIN_FORM_MISSING", "collect: it can run again once you log in to Wishket in Aside (u0)"),
        ("freelancer: LOGIN_FORM_MISSING", LoginRequired, "LOGIN_FORM_MISSING", "collect: it can run again once you log in to Freelancer in Aside (u0)"),
        // No site named: the action still says what to do.
        ("LOGIN_REQUIRED", LoginRequired, "LOGIN_REQUIRED", "collect: it can run again once you log in to the site in Aside (u0)"),
    ];
    crate::locale::with(crate::locale::OwnerLocale::english_utc(), || {
        for (error, class, signal, owner) in cases {
            let classified =
                classify_failure(error).unwrap_or_else(|| panic!("{error} is not classified"));
            assert_eq!(
                (classified.class, classified.signal),
                (class, signal),
                "{error}"
            );
            assert_eq!(classified.retries(), class == BrowserTimeout, "{error}");
            assert_eq!(classified.outcome().owner_text("collect"), owner, "{error}");
            assert!(
                classified.cause().contains(signal),
                "{error}: {}",
                classified.cause()
            );
        }
        // A code is a whole token: neither a longer code nor prose matches it.
        assert_eq!(classify_failure("XLOGIN_REQUIRED_Y"), None);
        assert_eq!(
            classify_failure("login required, then the browser timed out"),
            None
        );
        assert_eq!(classify_failure("connection reset by peer"), None);
    });
}

#[test]
fn an_unclassified_cause_is_humanized_never_empty() {
    crate::locale::with(crate::locale::OwnerLocale::english_utc(), || {
        assert_eq!(
            humanize_cause(
                "Error: ENOSPC: no space left on device\n    at write (fs.js:1)",
                ""
            ),
            "Error: ENOSPC: no space left on device"
        );
        assert_eq!(
            humanize_cause("", "progress 1/3\nError: KeyError 'x'"),
            "Error: KeyError 'x'"
        );
        assert_eq!(
            humanize_cause("  ", ""),
            "it failed without printing an error"
        );
        assert_eq!(
            humanize_cause("freemoa: PASSKEY_REQUIRED", ""),
            "Freemoa is waiting for a passkey approval (PASSKEY_REQUIRED)"
        );
        assert_eq!(
            Outcome::Unclear("Error: ENOSPC".into()).owner_text("job"),
            "job: the cause of the failure is unclear: Error: ENOSPC"
        );
        assert_eq!(Outcome::Unclear(String::new()).label(), "unclear");
    });
}

/// A login code goes straight to the owner: no judge call, no rerun, no repair lane.
#[tokio::test]
async fn a_login_code_asks_the_owner_to_log_in_without_the_judge() {
    for (cause, action) in [
        ("freemoa: LOGIN_FAILED", "log in to Freemoa in Aside (u0)"),
        (
            "kmong-messages: AMBIGUOUS_IDENTITY: 크몽 카카오 로그인",
            "choose which Kmong account the job should use",
        ),
        (
            "freemoa: PASSKEY_REQUIRED",
            "approve the Freemoa passkey in Aside (u0)",
        ),
    ] {
        let (pool, id) = seeded("collect", json!({"command":"collect-projects"}), cause).await;
        let fake = Arc::new(RecordingFake::default());
        let r = Remediator {
            pool: pool.clone(),
            judge: Judge::scripted(|purpose, _, _| panic!("unexpected judgment {purpose:?}")),
            runtime: fake.clone(),
        };
        crate::locale::scope(
            crate::locale::OwnerLocale::english_utc(),
            r.on_problem(id, "meta"),
        )
        .await
        .unwrap();
        assert_eq!(status(&pool, id).await.0, "needs_owner", "{cause}");
        assert!(fake.reruns.lock().unwrap().is_empty(), "{cause}");
        assert!(fake.lanes.lock().unwrap().is_empty(), "{cause}");
        let notices = fake.outcomes.lock().unwrap().clone();
        assert_eq!(notices.len(), 1, "{notices:?}");
        assert!(notices[0].contains(action), "{notices:?}");
        assert!(!notices[0].contains("unclear"), "{notices:?}");
    }
}

/// A CDP timeout is retried automatically; a rerun that times out again tells the owner the
/// browser did not respond, quoting the humanized original cause.
#[tokio::test]
async fn a_cdp_timeout_is_rerun_and_a_repeat_says_the_browser_did_not_respond() {
    let judge = || {
        Judge::scripted(|purpose, _, _| match purpose {
            Purpose::CronOutcome => "completed".into(),
            _ => panic!("unexpected judgment {purpose:?}"),
        })
    };
    let (pool, id) = seeded(
        "collect",
        json!({"command":"collect-projects"}),
        "Error: CDP command timeout: Page.navigate",
    )
    .await;
    let fake = Arc::new(RecordingFake::default());
    fake.receipts
        .lock()
        .unwrap()
        .push(receipt("succeeded", "saved items: 3 (ids 11, 12, 13)"));
    let r = Remediator {
        pool: pool.clone(),
        judge: judge(),
        runtime: fake.clone(),
    };
    r.on_problem(id, "meta").await.unwrap();
    assert_eq!(fake.reruns.lock().unwrap().len(), 1);
    assert_eq!(status(&pool, id).await.0, "fixed");

    let (pool, id) = seeded(
        "collect",
        json!({"command":"collect-projects"}),
        "Error: CDP command timeout: Page.navigate",
    )
    .await;
    let fake = Arc::new(RecordingFake::default());
    let mut timeout = receipt("failed", "");
    timeout.error = Some("Error: CDP command timeout: Runtime.evaluate".into());
    fake.receipts.lock().unwrap().push(timeout);
    let r = Remediator {
        pool: pool.clone(),
        judge: judge(),
        runtime: fake.clone(),
    };
    crate::locale::scope(
        crate::locale::OwnerLocale::english_utc(),
        r.on_problem(id, "meta"),
    )
    .await
    .unwrap();
    assert_eq!(fake.reruns.lock().unwrap().len(), 1);
    let (state, detail) = status(&pool, id).await;
    assert_eq!(state, "needs_owner");
    assert_eq!(detail.outcome.as_deref(), Some("failed"));
    let notices = fake.outcomes.lock().unwrap().clone();
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert!(
        notices[0].starts_with("collect: the rerun failed too: browser did not respond"),
        "{notices:?}"
    );
    assert!(
        notices[0].contains("original error: the browser did not respond (CDP timeout)"),
        "{notices:?}"
    );
}

/// The judge's "unknown" quotes the humanized cause, never a bare "cause unclear" with an empty
/// detail; a rerun notice of an empty cause still says what happened.
#[tokio::test]
async fn an_unknown_cause_quotes_the_humanized_cause() {
    for (cause, expected) in [
        (
            "Error: ENOSPC: no space left on device\n    at write",
            "collect: the cause of the failure is unclear: Error: ENOSPC: no space left on device",
        ),
        (
            "",
            "collect: the cause of the failure is unclear: it failed without printing an error",
        ),
    ] {
        let (pool, id) = seeded("collect", json!({"command":"true"}), cause).await;
        let fake = Arc::new(RecordingFake::default());
        let r = remediator(&pool, "unknown", fake.clone());
        crate::locale::scope(
            crate::locale::OwnerLocale::english_utc(),
            r.on_problem(id, "meta"),
        )
        .await
        .unwrap();
        assert_eq!(status(&pool, id).await.0, "needs_owner");
        assert!(fake.reruns.lock().unwrap().is_empty());
        let notices = fake.outcomes.lock().unwrap().clone();
        assert_eq!(notices.len(), 1, "{notices:?}");
        assert!(notices[0].starts_with(expected), "{notices:?}");
    }
    let (pool, id) = seeded("collect", json!({"command":"true"}), "").await;
    let fake = Arc::new(RecordingFake::default());
    fake.receipts.lock().unwrap().push(receipt("failed", ""));
    let r = remediator(&pool, "transient_retry_once", fake.clone());
    crate::locale::scope(
        crate::locale::OwnerLocale::english_utc(),
        r.on_problem(id, "meta"),
    )
    .await
    .unwrap();
    let notices = fake.outcomes.lock().unwrap().clone();
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert!(
        notices[0].contains("original error: it failed without printing an error"),
        "{notices:?}"
    );
}

#[test]
fn humanized_cron_cause_reads_exit_code_and_legacy_some_formats() {
    let empty_legacy = humanize_cron_cause("cron script failed with Some(3): ");
    assert!(empty_legacy.contains("종료 코드 3"), "{empty_legacy}");
    assert!(empty_legacy.contains("비어 있습니다"), "{empty_legacy}");
    assert!(!empty_legacy.contains("Some("), "{empty_legacy}");

    let with_detail = humanize_cron_cause("cron script failed with exit code 3: GUARD_BLOCK: MIN_GAP");
    assert_eq!(with_detail, "스크립트 종료 코드 3: GUARD_BLOCK: MIN_GAP");

    let remote = humanize_cron_cause("cron script failed on maho-mac with exit code 2: no token");
    assert_eq!(remote, "스크립트 종료 코드 2: no token");
}
