//! The app transcript (todo 7): append and cursor-paged reads, idempotent request ids, and a
//! converse turn that stores the owner text and the reply with empty evidence, concurrent
//! duplicates that share one turn, a dropped request that leaves a failure marker, and the
//! plain-language "retry every 5 min" rule change. The engine is a fake that counts its turns
//! and, when gated, parks inside the turn until the test releases it; nothing waits on time.
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde_json::Value;
use sqlx::SqlitePool;
use tokio::sync::Notify;

use ferryx_hub::error::Result as HubResult;
use ferryx_hub::supervisor::fault::SupervisorFault;
use ferryx_hub::supervisor::memory::{IngestOutcome, MemoryRequestError, OwnerMemory};
use ferryx_hub::supervisor::panel_contract::{
    EvidenceRef, RuleKind, RuleScope, RuleStore, StandingRule,
};
use ferryx_hub::supervisor::request::{RequestContext, RequestFailure};
use ferryx_hub::supervisor::scope::ConversationScope;
use ferryx_hub::supervisor::transcript::{
    app_scope, append, by_request, converse, page, store_report, AppConversation, Converse,
    ConverseInput, Flights, Role, REPORT_PREFIX,
};
use ferryx_hub::supervisor::ChannelProvider;

struct FakeEngine {
    reply: Result<String, SupervisorFault>,
    turns: Mutex<Vec<(ConversationScope, String)>>,
    /// When set, a turn parks here until the test notifies it.
    gate: Option<Notify>,
    /// Notified each time a turn has started.
    entered: Notify,
}

impl FakeEngine {
    fn replying(text: &str) -> Self {
        Self {
            reply: Ok(text.to_owned()),
            turns: Mutex::new(Vec::new()),
            gate: None,
            entered: Notify::new(),
        }
    }

    fn gated(text: &str) -> Self {
        Self {
            gate: Some(Notify::new()),
            ..Self::replying(text)
        }
    }

    fn release(&self) {
        self.gate.as_ref().expect("gated engine").notify_one();
    }

    fn turns(&self) -> Vec<(ConversationScope, String)> {
        self.turns.lock().unwrap().clone()
    }
}

#[async_trait]
impl AppConversation for FakeEngine {
    async fn converse(
        &self,
        scope: &ConversationScope,
        message: &str,
    ) -> Result<String, SupervisorFault> {
        self.turns
            .lock()
            .unwrap()
            .push((scope.clone(), message.to_owned()));
        self.entered.notify_one();
        if let Some(gate) = &self.gate {
            gate.notified().await;
        }
        self.reply.clone()
    }
}

fn input(text: &str, request_id: &str) -> ConverseInput {
    ConverseInput {
        text: text.into(),
        mentions: Vec::new(),
        request_id: request_id.into(),
        question_id: None,
    }
}

/// In-memory standing rules with the real store's insert-or-replace contract.
#[derive(Default)]
struct FakeRules(Mutex<Vec<StandingRule>>);

#[async_trait]
impl RuleStore for FakeRules {
    async fn list(&self) -> HubResult<Vec<StandingRule>> {
        Ok(self.0.lock().unwrap().clone())
    }

    async fn upsert(&self, mut rule: StandingRule) -> HubResult<StandingRule> {
        let mut rules = self.0.lock().unwrap();
        if rule.id == 0 {
            rule.id = rules.iter().map(|rule| rule.id).max().unwrap_or(0) + 1;
            rules.push(rule.clone());
        } else if let Some(slot) = rules.iter_mut().find(|slot| slot.id == rule.id) {
            *slot = rule.clone();
        }
        Ok(rule)
    }
}

/// One request on fresh flights, at clock value `at`.
async fn converse_at(
    pool: &SqlitePool,
    engine: &dyn AppConversation,
    input: &ConverseInput,
    at: i64,
) -> Result<Value, RequestFailure> {
    let flights = Flights::default();
    let now = move || at;
    let changed = || {};
    converse(
        &Converse {
            pool,
            engine,
            adapter: ChannelProvider::DESKTOP,
            rules: None,
            flights: &flights,
            now: &now,
            changed: &changed,
            learning: None,
        },
        input,
    )
    .await
}

const NOW: &(dyn Fn() -> i64 + Send + Sync) = &|| 7;
const NOTHING: &(dyn Fn() + Send + Sync) = &|| {};

fn ctx<'a>(
    pool: &'a SqlitePool,
    engine: &'a dyn AppConversation,
    rules: Option<&'a dyn RuleStore>,
    flights: &'a Flights,
) -> Converse<'a> {
    Converse {
        pool,
        engine,
        adapter: ChannelProvider::DESKTOP,
        rules,
        flights,
        now: NOW,
        changed: NOTHING,
        learning: None,
    }
}

#[test]
fn a_converse_body_with_a_misspelled_field_is_refused() {
    let body = |question: &str| {
        serde_json::from_value::<ConverseInput>(serde_json::json!({
            "text": "yes",
            "requestId": "r1",
            question: "q1",
        }))
    };
    assert_eq!(
        body("questionId").unwrap().question_id.as_deref(),
        Some("q1")
    );
    // Read as a plain message, it would leave the question unanswered.
    assert!(body("questionID").is_err());
}

#[tokio::test]
async fn append_then_read_pages_by_cursor_in_order() {
    let pool = ferryx_hub::storage::memory().await.unwrap();
    for (index, id) in ["a", "b", "c"].into_iter().enumerate() {
        let role = if index % 2 == 0 {
            Role::Owner
        } else {
            Role::Supervisor
        };
        append(
            &pool,
            role,
            &format!("text {id}"),
            &[],
            id,
            1_000 + index as i64,
        )
        .await
        .unwrap();
    }

    let first = page(&pool, 0, 2).await.unwrap();
    assert_eq!(first["messages"].as_array().unwrap().len(), 2);
    assert_eq!(first["messages"][0]["text"], "text a");
    assert_eq!(first["messages"][0]["role"], "owner");
    assert_eq!(first["messages"][1]["role"], "supervisor");
    assert_eq!(first["hasMore"], true);

    let cursor = first["nextCursor"].as_i64().unwrap();
    let second = page(&pool, cursor, 2).await.unwrap();
    assert_eq!(second["messages"].as_array().unwrap().len(), 1);
    assert_eq!(second["messages"][0]["text"], "text c");
    assert_eq!(second["messages"][0]["createdAtMs"], 1_002);
    assert_eq!(second["hasMore"], false);

    let end = second["nextCursor"].as_i64().unwrap();
    let empty = page(&pool, end, 2).await.unwrap();
    assert!(empty["messages"].as_array().unwrap().is_empty());
    assert_eq!(empty["nextCursor"], end);
}

#[tokio::test]
async fn a_repeated_request_id_stores_one_row_and_keeps_the_first() {
    let pool = ferryx_hub::storage::memory().await.unwrap();
    let evidence = [EvidenceRef {
        kind: "receipt".into(),
        id: "r1".into(),
    }];
    let (first, fresh) = append(&pool, Role::Owner, "first", &evidence, "req-1", 5)
        .await
        .unwrap();
    assert!(fresh);
    let (again, fresh) = append(&pool, Role::Owner, "second", &[], "req-1", 9)
        .await
        .unwrap();
    assert!(!fresh);
    assert_eq!(again, first);
    assert_eq!(again.evidence, evidence);
    assert_eq!(
        page(&pool, 0, 10).await.unwrap()["messages"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn converse_stores_the_owner_text_and_an_unverified_reply_on_channel_app() {
    let pool = ferryx_hub::storage::memory().await.unwrap();
    let engine = FakeEngine::replying("I restarted the build.");

    let done = converse_at(&pool, &engine, &input("  restart the build  ", "req-1"), 42)
        .await
        .unwrap();

    assert_eq!(done["replayed"], false);
    assert_eq!(done["owner"]["text"], "restart the build");
    assert_eq!(done["reply"]["text"], "I restarted the build.");
    assert_eq!(done["reply"]["role"], "supervisor");
    // A claim of action with nothing attesting it carries no evidence: the UI shows Unverified.
    assert_eq!(done["reply"]["evidence"], serde_json::json!([]));
    let turns = engine.turns();
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].0, app_scope());
    assert_eq!(turns[0].0.channel_key, "app");
    assert_eq!(turns[0].1, "restart the build");
    let stored = page(&pool, 0, 10).await.unwrap();
    assert_eq!(stored["messages"].as_array().unwrap().len(), 2);
    assert_eq!(stored["messages"][0]["createdAtMs"], 42);
}

#[tokio::test]
async fn a_retried_request_id_replays_the_stored_reply_without_a_second_turn() {
    let pool = ferryx_hub::storage::memory().await.unwrap();
    let engine = FakeEngine::replying("done");
    let first = converse_at(&pool, &engine, &input("hello", "req-1"), 1)
        .await
        .unwrap();

    let again = converse_at(&pool, &engine, &input("hello", "req-1"), 2)
        .await
        .unwrap();

    assert_eq!(again["replayed"], true);
    assert_eq!(again["reply"], first["reply"]);
    assert_eq!(engine.turns().len(), 1);
    assert_eq!(
        page(&pool, 0, 10).await.unwrap()["messages"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
}

#[tokio::test]
async fn a_failed_turn_keeps_the_owner_text_and_a_retry_stores_the_reply() {
    let pool = ferryx_hub::storage::memory().await.unwrap();
    let broken = FakeEngine {
        reply: Err(SupervisorFault::not_running("no engine")),
        ..FakeEngine::replying("")
    };
    let failure = converse_at(&pool, &broken, &input("hello", "req-1"), 1)
        .await
        .unwrap_err();
    assert_eq!(failure.code, "MHC_NOT_RUNNING");
    assert_eq!(failure.status, 503);
    assert_eq!(
        by_request(&pool, "req-1").await.unwrap().unwrap().text,
        "hello"
    );
    assert!(by_request(&pool, "reply:req-1").await.unwrap().is_none());

    let engine = FakeEngine::replying("back");
    let done = converse_at(&pool, &engine, &input("hello", "req-1"), 2)
        .await
        .unwrap();
    assert_eq!(done["reply"]["text"], "back");
    assert_eq!(engine.turns().len(), 1);
}

#[tokio::test]
async fn mentions_reach_the_turn_and_bad_input_is_refused_before_any_write() {
    let pool = ferryx_hub::storage::memory().await.unwrap();
    let engine = FakeEngine::replying("ok");
    let mut mentioned = input("stop it", "req-1");
    mentioned.mentions = vec!["host-a:pty-1".into()];
    converse_at(&pool, &engine, &mentioned, 1).await.unwrap();
    assert!(engine.turns()[0].1.contains("host-a:pty-1"));

    let mut bad_ref = input("hi", "req-2");
    bad_ref.mentions = vec!["no-colon".into()];
    let report_id = format!("{REPORT_PREFIX}lane_event:1");
    for bad in [
        bad_ref,
        input("   ", "req-3"),
        input("hi", ""),
        input("hi", "reply:x"),
        input("hi", "failed:x"),
        input("hi", &report_id),
    ] {
        let failure = converse_at(&pool, &engine, &bad, 1).await.unwrap_err();
        assert_eq!(failure.code, "INVALID_REQUEST");
    }
    assert_eq!(
        page(&pool, 0, 10).await.unwrap()["messages"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert_eq!(engine.turns().len(), 1);
}

#[tokio::test]
async fn a_worker_report_is_one_supervisor_row_and_a_replay_stores_nothing_more() {
    let pool = ferryx_hub::storage::memory().await.unwrap();
    let (first, inserted) = store_report(&pool, "lane_event:7", "# Report\n\nEnd of report", 10)
        .await
        .unwrap();
    assert!(inserted);
    assert_eq!(first.role, Role::Supervisor);
    assert_eq!(first.request_id, "report:lane_event:7");
    assert!(first.evidence.is_empty());

    let (again, inserted) = store_report(&pool, "lane_event:7", "a different body", 99)
        .await
        .unwrap();
    assert!(!inserted, "a replay is not stored again");
    assert_eq!(again.id, first.id);
    assert_eq!(again.text, "# Report\n\nEnd of report");

    let (other, inserted) = store_report(&pool, "lane_event:8", "next report", 11)
        .await
        .unwrap();
    assert!(inserted);
    assert_ne!(other.id, first.id);
    assert_eq!(
        page(&pool, 0, 10).await.unwrap()["messages"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
}

#[tokio::test]
async fn an_owner_cannot_take_a_report_row_before_the_report_arrives() {
    let pool = ferryx_hub::storage::memory().await.unwrap();
    let engine = FakeEngine::replying("ok");
    let squat = input("squatting", "report:lane_event:7");
    assert_eq!(
        converse_at(&pool, &engine, &squat, 1)
            .await
            .unwrap_err()
            .code,
        "INVALID_REQUEST"
    );
    let (stored, inserted) = store_report(&pool, "lane_event:7", "the real report", 2)
        .await
        .unwrap();
    assert!(inserted, "the report row was never suppressed");
    assert_eq!(stored.text, "the real report");
}

#[tokio::test]
async fn concurrent_duplicates_share_one_turn_and_only_the_follower_is_replayed() {
    let pool = ferryx_hub::storage::memory().await.unwrap();
    let engine = FakeEngine::gated("done once");
    let flights = Flights::default();
    let context = ctx(&pool, &engine, None, &flights);
    let request = input("restart the build", "req-1");

    let (first, second, ()) = tokio::join!(
        converse(&context, &request),
        converse(&context, &request),
        async {
            // The leader is inside its turn; the duplicate is now parked behind it.
            engine.entered.notified().await;
            engine.release();
        },
    );
    let (first, second) = (first.unwrap(), second.unwrap());

    assert_eq!(
        engine.turns().len(),
        1,
        "a duplicate must not run the engine again"
    );
    assert_eq!(first["replayed"], false);
    assert_eq!(second["replayed"], true);
    assert_eq!(first["reply"], second["reply"]);
    assert_eq!(first["reply"]["text"], "done once");
    assert_eq!(
        page(&pool, 0, 10).await.unwrap()["messages"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
}

#[tokio::test]
async fn a_duplicate_of_a_failed_turn_gets_the_same_failure_and_no_second_turn() {
    let pool = ferryx_hub::storage::memory().await.unwrap();
    let engine = FakeEngine {
        reply: Err(SupervisorFault::not_running("no engine")),
        ..FakeEngine::gated("")
    };
    let flights = Flights::default();
    let context = ctx(&pool, &engine, None, &flights);
    let request = input("hello", "req-1");

    let (first, second, ()) = tokio::join!(
        converse(&context, &request),
        converse(&context, &request),
        async {
            engine.entered.notified().await;
            engine.release();
        },
    );

    assert_eq!(first.unwrap_err().code, "MHC_NOT_RUNNING");
    assert_eq!(second.unwrap_err().code, "MHC_NOT_RUNNING");
    assert_eq!(engine.turns().len(), 1);
}

#[tokio::test]
async fn the_owner_row_is_announced_while_the_turn_is_still_running() {
    let pool = ferryx_hub::storage::memory().await.unwrap();
    let engine = FakeEngine::gated("later");
    let flights = Flights::default();
    let announced = AtomicUsize::new(0);
    let changed = || {
        announced.fetch_add(1, Ordering::SeqCst);
    };
    let context = Converse {
        changed: &changed,
        ..ctx(&pool, &engine, None, &flights)
    };
    let request = input("hello", "req-1");

    let (done, ()) = tokio::join!(converse(&context, &request), async {
        engine.entered.notified().await;
        // The turn has not answered, yet the owner message is stored and announced.
        assert_eq!(announced.load(Ordering::SeqCst), 1);
        assert_eq!(
            by_request(&pool, "req-1").await.unwrap().unwrap().text,
            "hello"
        );
        assert!(by_request(&pool, "reply:req-1").await.unwrap().is_none());
        engine.release();
    });
    done.unwrap();

    assert_eq!(announced.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn a_dropped_request_leaves_a_failure_marker_and_a_retry_runs_the_turn() {
    let pool = ferryx_hub::storage::memory().await.unwrap();
    let stuck = FakeEngine::gated("never");
    let flights = Flights::default();
    let request = input("restart the build", "req-1");

    // The HTTP request goes away mid-turn: its future is dropped; a duplicate is waiting on it.
    let context = ctx(&pool, &stuck, None, &flights);
    let mut leader = Box::pin(converse(&context, &request));
    tokio::select! {
        _ = &mut leader => unreachable!("the gated turn cannot finish"),
        () = stuck.entered.notified() => {}
    }
    let mut follower = Box::pin(converse(&context, &request));
    tokio::select! {
        _ = &mut follower => unreachable!("the follower waits for the leader"),
        () = tokio::task::yield_now() => {}
    }
    drop(leader);
    flights.settle().await;

    let refused = follower.await.unwrap_err();
    assert_eq!(refused.code, "SUPERVISOR_UNAVAILABLE");
    assert_eq!(stuck.turns().len(), 1);
    let marker = by_request(&pool, "failed:req-1")
        .await
        .unwrap()
        .expect("failure marker");
    assert_eq!(marker.role, Role::Supervisor);
    assert!(marker.text.contains("did not finish"), "{}", marker.text);
    assert_eq!(
        by_request(&pool, "req-1").await.unwrap().unwrap().text,
        "restart the build"
    );
    assert!(by_request(&pool, "reply:req-1").await.unwrap().is_none());

    // Sending the same request id again runs the turn: the abandoned flight is not a replay.
    let engine = FakeEngine::replying("restarted");
    let done = converse(&ctx(&pool, &engine, None, &flights), &request)
        .await
        .unwrap();
    assert_eq!(done["replayed"], false);
    assert_eq!(done["reply"]["text"], "restarted");
    assert_eq!(engine.turns().len(), 1);
}

#[tokio::test]
async fn retry_every_5_min_creates_a_300_second_rule_and_replies_with_it_as_evidence() {
    let pool = ferryx_hub::storage::memory().await.unwrap();
    let engine = FakeEngine::replying("the engine must not answer a rule change");
    let rules = FakeRules::default();
    let flights = Flights::default();
    let context = ctx(&pool, &engine, Some(&rules), &flights);

    let done = converse(&context, &input("retry every 5 min", "req-1"))
        .await
        .unwrap();

    let stored = rules.list().await.unwrap();
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].kind, RuleKind::UpstreamRetry);
    assert_eq!(stored[0].scope, RuleScope::default());
    assert_eq!(stored[0].params["thenEverySecs"], 300);
    assert_eq!(stored[0].params["backoffSecs"], serde_json::json!([300]));
    assert_eq!(
        stored[0].created_from_message_id.as_deref(),
        Some(done["owner"]["id"].to_string().as_str())
    );
    assert_eq!(done["replayed"], false);
    assert_eq!(done["reply"]["role"], "supervisor");
    assert_eq!(
        done["reply"]["evidence"],
        serde_json::json!([{"kind": "rule", "id": stored[0].id.to_string()}])
    );
    let text = done["reply"]["text"].as_str().unwrap();
    assert!(text.contains("5 min") && text.contains("300 s"), "{text}");
    assert!(
        engine.turns().is_empty(),
        "a rule change is not an engine turn"
    );

    // The evidence is stored with the reply, so a replay carries it too.
    let again = converse(&context, &input("retry every 5 min", "req-1"))
        .await
        .unwrap();
    assert_eq!(again["replayed"], true);
    assert_eq!(again["reply"]["evidence"], done["reply"]["evidence"]);
    assert_eq!(rules.list().await.unwrap().len(), 1);
}

#[tokio::test]
async fn rule_changes_replace_in_place_per_scope_and_scope_names_the_repo() {
    let pool = ferryx_hub::storage::memory().await.unwrap();
    let engine = FakeEngine::replying("unused");
    let rules = FakeRules::default();
    let flights = Flights::default();
    let context = ctx(&pool, &engine, Some(&rules), &flights);

    converse(&context, &input("Retry every 5 min.", "a"))
        .await
        .unwrap();
    converse(&context, &input("please retry every 2 minutes", "b"))
        .await
        .unwrap();
    converse(
        &context,
        &input("retry every 90 seconds in mahoquot projects", "c"),
    )
    .await
    .unwrap();
    converse(&context, &input("retry every 1 hour", "d"))
        .await
        .unwrap();

    let stored = rules.list().await.unwrap();
    assert_eq!(stored.len(), 2, "one global rule, one for mahoquot");
    let global = stored
        .iter()
        .find(|rule| rule.scope == RuleScope::default())
        .unwrap();
    assert_eq!(global.params["thenEverySecs"], 3_600);
    let scoped = stored
        .iter()
        .find(|rule| rule.scope.repo.as_deref() == Some("mahoquot"))
        .unwrap();
    assert_eq!(scoped.params["thenEverySecs"], 90);
    assert!(engine.turns().is_empty());
}

#[tokio::test]
async fn a_rule_change_without_a_rule_store_or_with_a_bad_interval_is_refused_not_faked() {
    let pool = ferryx_hub::storage::memory().await.unwrap();
    let engine = FakeEngine::replying("unused");
    let flights = Flights::default();

    let failure = converse(
        &ctx(&pool, &engine, None, &flights),
        &input("retry every 5 min", "req-1"),
    )
    .await
    .unwrap_err();
    assert_eq!(failure.code, "SUPERVISOR_UNAVAILABLE");
    assert_eq!(failure.status, 503);
    assert_eq!(
        by_request(&pool, "req-1").await.unwrap().unwrap().text,
        "retry every 5 min"
    );
    assert!(by_request(&pool, "reply:req-1").await.unwrap().is_none());

    let rules = FakeRules::default();
    for bad in [
        "retry every 1 second",
        "retry every 25 hours",
        "retry every 99999999999999999999 s",
    ] {
        let failure = converse(
            &ctx(&pool, &engine, Some(&rules), &flights),
            &input(bad, "bad"),
        )
        .await
        .unwrap_err();
        assert_eq!(failure.code, "INVALID_REQUEST", "{bad}");
    }
    assert!(rules.list().await.unwrap().is_empty());
    assert!(engine.turns().is_empty());
}

#[tokio::test]
async fn text_that_is_not_a_rule_change_or_addresses_sessions_goes_to_the_engine() {
    let pool = ferryx_hub::storage::memory().await.unwrap();
    let engine = FakeEngine::replying("ok");
    let rules = FakeRules::default();
    let flights = Flights::default();
    let context = ctx(&pool, &engine, Some(&rules), &flights);

    converse(
        &context,
        &input("can you retry the build every so often?", "a"),
    )
    .await
    .unwrap();
    let mut mentioned = input("retry every 5 min", "b");
    mentioned.mentions = vec!["host-a:pty-1".into()];
    let done = converse(&context, &mentioned).await.unwrap();

    assert_eq!(engine.turns().len(), 2);
    assert_eq!(done["reply"]["evidence"], serde_json::json!([]));
    assert!(rules.list().await.unwrap().is_empty());
}

/// Owner memory as the app chat reaches it: records every direct ingest, so a test can prove
/// an owner message made none.
#[derive(Default)]
struct FakeOwnerMemory {
    ingests: Mutex<Vec<(String, String)>>,
}

impl FakeOwnerMemory {
    fn ingests(&self) -> Vec<(String, String)> {
        self.ingests.lock().unwrap().clone()
    }
}

/// Waits until `count` owner messages are on the owner-message log (queued in their own task),
/// without waiting on time to pass.
async fn wait_queued(pool: &SqlitePool, count: usize) -> Vec<(String, String)> {
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let queued = ferryx_hub::supervisor::memory::queued_owner_text(pool)
                .await
                .unwrap();
            if queued.len() >= count {
                return queued;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the owner message never reached the owner-message log")
}

#[async_trait]
impl OwnerMemory for FakeOwnerMemory {
    async fn memory_request(&self, name: &str, _data: Value) -> Result<Value, MemoryRequestError> {
        Err(MemoryRequestError::Refused {
            code: "unsupported".into(),
            message: name.into(),
        })
    }

    async fn ingest_owner_text(
        &self,
        source_message_id: &str,
        text: &str,
    ) -> Result<IngestOutcome, SupervisorFault> {
        self.ingests
            .lock()
            .unwrap()
            .push((source_message_id.to_owned(), text.to_owned()));
        Ok(IngestOutcome::Learned {
            reply: "noted".into(),
        })
    }
}

const OWNER: &str = "desktop:owner";

/// A pool with this installation's owner provisioned, plus the memory the app chat teaches.
async fn learn_fixture() -> (SqlitePool, Arc<FakeOwnerMemory>) {
    let pool = ferryx_hub::storage::memory().await.unwrap();
    ferryx_hub::supervisor::ensure_identity(&pool, OWNER)
        .await
        .unwrap();
    (pool, Arc::new(FakeOwnerMemory::default()))
}

/// The learning context of an app chat turn, as the daemon builds it for `caller`.
fn learning_context(
    owner: &str,
    adapter: ChannelProvider,
    memory: &Arc<FakeOwnerMemory>,
) -> RequestContext {
    RequestContext {
        principal: owner.to_owned(),
        adapter,
        channel_binding_id: None,
        control: None,
        memory: Some(Arc::clone(memory) as Arc<dyn OwnerMemory>),
        runtime: ferryx_hub::supervisor::SupervisorRuntime::of_test_thread(),
    }
}

#[tokio::test]
async fn a_fresh_owner_app_turn_is_learned_once_and_a_replay_learns_nothing() {
    let (pool, memory) = learn_fixture().await;
    let engine = FakeEngine::replying("noted");
    let flights = Flights::default();
    let learning = learning_context(OWNER, ChannelProvider::DESKTOP, &memory);
    let context = Converse {
        learning: Some(&learning),
        ..ctx(&pool, &engine, None, &flights)
    };

    let done = converse(&context, &input("앞으로 커밋 메시지는 영어로", "req-1"))
        .await
        .unwrap();

    let queued = wait_queued(&pool, 1).await;
    assert_eq!(
        queued,
        vec![(
            "desktop:req-1".to_owned(),
            "앞으로 커밋 메시지는 영어로".to_owned()
        )]
    );
    assert_eq!(done["learning"]["state"], "queued");
    assert_eq!(done["learning"]["sourceId"], "desktop:req-1");

    // The same request id is the same source: nothing is learned twice.
    let again = converse(&context, &input("앞으로 커밋 메시지는 영어로", "req-1"))
        .await
        .unwrap();
    assert_eq!(again["replayed"], true);
    assert!(again.get("learning").is_none());
    assert_eq!(wait_queued(&pool, 1).await.len(), 1);
    assert!(
        memory.ingests().is_empty(),
        "no engine turn per owner message"
    );
}

#[tokio::test]
async fn a_phone_app_turn_is_learned_as_the_phone_surface() {
    let (pool, memory) = learn_fixture().await;
    let engine = FakeEngine::replying("noted");
    let flights = Flights::default();
    let learning = learning_context(OWNER, ChannelProvider::PHONE, &memory);
    let context = Converse {
        learning: Some(&learning),
        ..ctx(&pool, &engine, None, &flights)
    };

    converse(&context, &input("prefers small commits", "req-1"))
        .await
        .unwrap();

    let queued = wait_queued(&pool, 1).await;
    assert_eq!(
        queued,
        vec![("phone:req-1".to_owned(), "prefers small commits".to_owned())]
    );
    assert!(memory.ingests().is_empty());
}

#[tokio::test]
async fn mention_instruction_and_rule_change_turns_teach_nothing() {
    let (pool, memory) = learn_fixture().await;
    let engine = FakeEngine::replying("ok");
    let rules = FakeRules::default();
    let flights = Flights::default();
    let learning = learning_context(OWNER, ChannelProvider::DESKTOP, &memory);
    let context = Converse {
        learning: Some(&learning),
        ..ctx(&pool, &engine, Some(&rules), &flights)
    };

    let mut mentioned = input("stop the build", "req-mention");
    mentioned.mentions = vec!["host-a:pty-1".into()];
    let ordered = converse(&context, &mentioned).await.unwrap();
    let ruled = converse(&context, &input("retry every 5 min", "req-rule"))
        .await
        .unwrap();

    // The answer carries `learning` only when this turn queued an ingest, so its absence is
    // the proof: neither the @-instruction nor the rule change reached owner memory.
    assert!(ordered.get("learning").is_none());
    assert!(ruled.get("learning").is_none());

    // A plain turn on the same context does, and it is the only thing learned.
    converse(&context, &input("prefers squash merges", "req-plain"))
        .await
        .unwrap();
    let queued = wait_queued(&pool, 1).await;
    assert_eq!(
        queued,
        vec![(
            "desktop:req-plain".to_owned(),
            "prefers squash merges".to_owned()
        )]
    );
    assert!(memory.ingests().is_empty());
}

#[tokio::test]
async fn without_a_learning_context_nothing_is_learned() {
    let (pool, memory) = learn_fixture().await;
    let engine = FakeEngine::replying("ok");
    let flights = Flights::default();

    let done = converse(
        &ctx(&pool, &engine, None, &flights),
        &input("hello", "req-1"),
    )
    .await
    .unwrap();

    assert!(done.get("learning").is_none());
    assert!(memory.ingests().is_empty());
}

/// Plan todo 15: a `NO_REPLY` answer in the app stores the owner's message and no reply row,
/// returns no reply, and a retry of the same request answers from that silence instead of
/// running a second turn.
#[tokio::test]
async fn a_no_reply_answer_stores_and_shows_nothing_and_a_retry_runs_no_second_turn() {
    let pool = ferryx_hub::storage::memory().await.unwrap();
    let engine = FakeEngine::replying("NO_REPLY");
    let done = converse_at(&pool, &engine, &input("thanks", "req-silent"), 7)
        .await
        .unwrap();
    assert_eq!(done["silent"], true);
    assert!(done["reply"].is_null(), "{done}");
    assert_eq!(done["owner"]["text"], "thanks");
    let messages = page(&pool, 0, 10).await.unwrap()["messages"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(messages.len(), 1, "only the owner's row: {messages:?}");
    assert_eq!(messages[0]["role"], "owner");

    let again = converse_at(&pool, &engine, &input("thanks", "req-silent"), 8)
        .await
        .unwrap();
    assert_eq!(again["replayed"], true);
    assert!(again["reply"].is_null(), "{again}");
    assert_eq!(engine.turns().len(), 1, "a retry never runs the turn again");
    assert_eq!(
        page(&pool, 0, 10).await.unwrap()["messages"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

/// How a [`SubmittingApp`] turn ends.
#[derive(Clone, Copy, PartialEq)]
enum AppTurnEnd {
    /// With what the hub said to the submit.
    Answered,
    Failed,
    /// It works on until it is stopped.
    Stopped,
    /// As [`Self::Stopped`], and it ends only once it may close.
    StoppedLate,
}

/// An app turn whose model submits work.
struct SubmittingApp {
    tools: ferryx_hub::supervisor::app_work::AppWorkTools,
    request: ConverseInput,
    end: AppTurnEnd,
    submitted: Notify,
    close: Notify,
}

#[async_trait]
impl AppConversation for SubmittingApp {
    async fn converse(
        &self,
        scope: &ConversationScope,
        _: &str,
    ) -> Result<String, SupervisorFault> {
        use ferryx_hub::supervisor::app_work::AppTurnGuard;
        use ferryx_hub::supervisor::work_call::{
            WorkToolCall, WorkToolHandler, WorkToolRequest, WorkerPreference,
        };
        let runtime = ferryx_hub::supervisor::SupervisorRuntime::of_test_thread();
        let request_id = self.request.request_id.as_str();
        let turn = AppTurnGuard::begin(runtime.turns(), request_id, &self.request.text);
        let submit = WorkToolRequest {
            engine_corrects: false,
            request_id: "app-submit".into(),
            scope: scope.clone(),
            turn: Some(turn.token()),
            call: WorkToolCall::Submit {
                title: "Write notes.txt".into(),
                requirements: vec![
                    "notes.txt contains READY | check: command [\"cargo\",\"test\"]".into(),
                ],
                worker: WorkerPreference::Any,
                project: None,
                cwd: None,
                checks: Vec::new(),
            },
        };
        let done = self.tools.handle(submit).await.unwrap();
        self.submitted.notify_one();
        if self.end == AppTurnEnd::Answered {
            return Ok(done["detail"].as_str().unwrap().to_owned());
        }
        if matches!(self.end, AppTurnEnd::Stopped | AppTurnEnd::StoppedLate) {
            let stop = ferryx_hub::chat::turns::cancelled(&format!("app:{request_id}"));
            let mut stop = stop.expect("the turn is registered");
            stop.wait_for(|stop| *stop).await.expect("a stop");
        }
        if self.end == AppTurnEnd::StoppedLate {
            self.close.notified().await;
        }
        Err(SupervisorFault::provider("the turn was stopped"))
    }
}

/// "Stop everything" while the app works on an answer shows the question it was for, open again;
/// so does the notice in place of a turn that failed before the stop and would have run again.
/// After "resume" the same number answers it.
#[tokio::test]
async fn a_stop_in_the_app_shows_the_question_whose_answer_it_cut_off() {
    use ferryx_hub::supervisor::app_work::AppWorkTools;
    use ferryx_hub::supervisor::owner_commands::PASS_BEFORE_REPLY;
    use ferryx_hub::supervisor::system_work::tests::{open_questions, two_host_pool};
    for end in [AppTurnEnd::Stopped, AppTurnEnd::Failed] {
        let stop = end == AppTurnEnd::Stopped;
        let pool = two_host_pool().await;
        let runtime = ferryx_hub::supervisor::SupervisorRuntime::of_test_thread();
        let app = |text: &str, request_id: &str, end| SubmittingApp {
            tools: AppWorkTools::new(pool.clone(), Arc::clone(&runtime)),
            request: input(text, request_id),
            end,
            submitted: Notify::new(),
            close: Notify::new(),
        };
        let ask = app("고쳐줘", "req-ask", AppTurnEnd::Answered);
        converse_at(&pool, &ask, &ask.request, 1).await.unwrap();
        let question: String = sqlx::query_scalar("SELECT question_id FROM supervisor_questions")
            .fetch_one(&pool)
            .await
            .unwrap();

        let answer = app("1", "req-answer", end);
        let quiet = FakeEngine::replying("noted");
        let stopping = input("stop everything", "req-stop");
        let (ended, stopped) =
            tokio::join!(converse_at(&pool, &answer, &answer.request, 2), async {
                answer.submitted.notified().await;
                if stop {
                    assert_eq!(open_questions(&pool, "host").await, 1);
                    // A newer post hides the question until the reply to the stop shows it.
                    append(&pool, Role::Supervisor, "All quiet.", &[], "report", 2)
                        .await
                        .unwrap();
                    // A pass just before that reply is written leaves it to the reply.
                    let said = converse_at(&pool, &quiet, &stopping, 3);
                    let said = PASS_BEFORE_REPLY.scope((), said);
                    return said.await.unwrap();
                }
                Value::Null
            });
        ended.unwrap_err();
        let said = if stop {
            stopped
        } else {
            let elsewhere =
                ferryx_hub::supervisor::owner_commands::handle(&pool, "stop everything");
            assert!(elsewhere.await.is_some());
            converse_at(&pool, &quiet, &answer.request, 3)
                .await
                .unwrap()
        };
        let said = said["reply"]["text"].as_str().unwrap();
        assert!(said.contains(&question), "{said}");
        if stop {
            let shown: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM supervisor_app_transcript
                  WHERE role = 'supervisor' AND instr(text, ?) > 0",
            )
            .bind(&question)
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(shown, 2, "asked, then shown once more");
        }
        assert_eq!(open_questions(&pool, "host").await, 0);
        assert_eq!(open_questions(&pool, "project").await, 1);
        assert!(quiet.turns().is_empty(), "the hub answered itself");

        converse_at(&pool, &quiet, &input("resume", "req-resume"), 4)
            .await
            .unwrap();
        let again = app("1", "req-again", AppTurnEnd::Answered);
        converse_at(&pool, &again, &again.request, 5).await.unwrap();
        assert_eq!(open_questions(&pool, "host").await, 1, "it was answered");
        assert_eq!(open_questions(&pool, "project").await, 0);
    }
}

/// An app turn that is settled only after "stop everything" and "resume" were answered shows the
/// question it gives back below them, once, and the same number answers it.
#[tokio::test]
async fn an_app_turn_settled_after_a_resume_shows_its_question_again() {
    use ferryx_hub::supervisor::app_work::AppWorkTools;
    use ferryx_hub::supervisor::obligations::show_reopened;
    use ferryx_hub::supervisor::owner_commands::SETTLE_WITHIN;
    use ferryx_hub::supervisor::system_work::tests::{open_questions, two_host_pool};
    let pool = two_host_pool().await;
    let runtime = ferryx_hub::supervisor::SupervisorRuntime::of_test_thread();
    let app = |text: &str, request_id: &str, end| SubmittingApp {
        tools: AppWorkTools::new(pool.clone(), Arc::clone(&runtime)),
        request: input(text, request_id),
        end,
        submitted: Notify::new(),
        close: Notify::new(),
    };
    let ask = app("고쳐줘", "req-ask", AppTurnEnd::Answered);
    converse_at(&pool, &ask, &ask.request, 1).await.unwrap();
    let question: String = sqlx::query_scalar("SELECT question_id FROM supervisor_questions")
        .fetch_one(&pool)
        .await
        .unwrap();
    let shown = async || {
        sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM supervisor_app_transcript
              WHERE role = 'supervisor' AND instr(text, ?) > 0",
        )
        .bind(&question)
        .fetch_one(&pool)
        .await
        .unwrap()
    };

    let answer = app("1", "req-answer", AppTurnEnd::StoppedLate);
    let quiet = FakeEngine::replying("noted");
    let (ended, ()) = tokio::join!(converse_at(&pool, &answer, &answer.request, 2), async {
        answer.submitted.notified().await;
        for (at, text) in [(3, "stop everything"), (4, "resume")] {
            let message = input(text, &format!("req-{at}"));
            let said = converse_at(&pool, &quiet, &message, at);
            let said = SETTLE_WITHIN.scope(std::time::Duration::ZERO, said);
            said.await.unwrap();
        }
        assert_eq!(open_questions(&pool, "project").await, 0);
        assert_eq!(shown().await, 1);
        answer.close.notify_one();
    });
    ended.unwrap_err();
    assert_eq!(open_questions(&pool, "project").await, 1);
    assert_eq!(shown().await, 2);
    show_reopened(&pool).await;
    assert_eq!(shown().await, 2, "it is shown once");

    let again = app("1", "req-again", AppTurnEnd::Answered);
    converse_at(&pool, &again, &again.request, 5).await.unwrap();
    assert_eq!(open_questions(&pool, "host").await, 1, "it was answered");
}

/// An answer in the app whose turn fails for good, at its last attempt or when the hub gives up on
/// it, gives its question back below what was said since, once, and the same number answers it.
#[tokio::test]
async fn an_app_answer_that_fails_for_good_shows_its_question_again() {
    use ferryx_hub::supervisor::app_work::AppWorkTools;
    use ferryx_hub::supervisor::obligations::{show_reopened, take_due};
    use ferryx_hub::supervisor::system_work::tests::{open_questions, two_host_pool};
    for last_attempt in [true, false] {
        let pool = two_host_pool().await;
        let runtime = ferryx_hub::supervisor::SupervisorRuntime::of_test_thread();
        let app = |text: &str, request_id: &str, end| SubmittingApp {
            tools: AppWorkTools::new(pool.clone(), Arc::clone(&runtime)),
            request: input(text, request_id),
            end,
            submitted: Notify::new(),
            close: Notify::new(),
        };
        let ask = app("고쳐줘", "req-ask", AppTurnEnd::Answered);
        converse_at(&pool, &ask, &ask.request, 1).await.unwrap();
        let question: String = sqlx::query_scalar("SELECT question_id FROM supervisor_questions")
            .fetch_one(&pool)
            .await
            .unwrap();
        let shown = async || {
            sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM supervisor_app_transcript
                  WHERE role = 'supervisor' AND instr(text, ?) > 0",
            )
            .bind(&question)
            .fetch_one(&pool)
            .await
            .unwrap()
        };

        let answer = app("1", "req-answer", AppTurnEnd::Failed);
        converse_at(&pool, &answer, &answer.request, 2)
            .await
            .unwrap_err();
        append(&pool, Role::Supervisor, "a report", &[], "report:other", 3)
            .await
            .unwrap();
        show_reopened(&pool).await;
        assert_eq!(open_questions(&pool, "project").await, 0, "it runs again");
        assert_eq!(shown().await, 1);
        if last_attempt {
            sqlx::query(
                "UPDATE owner_answer_obligations SET attempts = 99
                  WHERE source_message_id = 'req-answer'",
            )
            .execute(&pool)
            .await
            .unwrap();
            converse_at(&pool, &answer, &answer.request, 4)
                .await
                .unwrap_err();
        } else {
            let later = chrono::Utc::now() + chrono::Duration::hours(25);
            assert!(take_due(&pool, later).await.unwrap().is_empty());
        }
        assert_eq!(open_questions(&pool, "project").await, 1);
        assert_eq!(shown().await, 2, "last attempt: {last_attempt}");
        show_reopened(&pool).await;
        assert_eq!(shown().await, 2, "it is shown once");

        let again = app("1", "req-again", AppTurnEnd::Answered);
        converse_at(&pool, &again, &again.request, 5).await.unwrap();
        assert_eq!(open_questions(&pool, "host").await, 1, "it was answered");
    }
}

/// A holding line in the app is not the newest thing said, so it hides no question.
#[tokio::test]
async fn a_holding_line_in_the_app_hides_no_question() {
    use ferryx_hub::supervisor::obligations::{
        open_obligation, AppTranscriptNotifier, Obligation, ObligationNotifier as _,
    };
    let pool = ferryx_hub::storage::memory().await.unwrap();
    append(&pool, Role::Supervisor, "which one?", &[], "reply:ask", 1)
        .await
        .unwrap();
    let id = open_obligation(&pool, "desktop", "app", "req-slow", None, None)
        .await
        .unwrap();
    let request: Obligation = sqlx::query_as("SELECT * FROM owner_answer_obligations WHERE id = ?")
        .bind(id)
        .fetch_one(&pool)
        .await
        .unwrap();
    let notifier = AppTranscriptNotifier(pool.clone());
    assert!(notifier.send_holding(&request, "thinking").await.unwrap());
    let newest = ferryx_hub::supervisor::transcript::newest_said(&pool, i64::MAX)
        .await
        .unwrap();
    assert_eq!(newest.as_deref(), Some("which one?"));
}

/// An app message whose first run started a goal and then failed is run again under a stop: the
/// notice names that goal, as sending the message again would start it twice.
#[tokio::test]
async fn a_rerun_under_a_stop_names_the_goal_the_message_already_started() {
    use ferryx_hub::supervisor::app_work::AppWorkTools;
    use ferryx_hub::supervisor::system_work::tests::two_host_pool;
    let pool = two_host_pool().await;
    let runtime = ferryx_hub::supervisor::SupervisorRuntime::of_test_thread();
    let app = |text: &str, request_id: &str, end| SubmittingApp {
        tools: AppWorkTools::new(pool.clone(), Arc::clone(&runtime)),
        request: input(text, request_id),
        end,
        submitted: Notify::new(),
        close: Notify::new(),
    };
    let ask = app("고쳐줘", "req-ask", AppTurnEnd::Answered);
    converse_at(&pool, &ask, &ask.request, 1).await.unwrap();
    // `other` is on one host only, so its number starts the goal.
    let answer = app("2", "req-answer", AppTurnEnd::Failed);
    converse_at(&pool, &answer, &answer.request, 2)
        .await
        .unwrap_err();
    let goal: String = sqlx::query_scalar("SELECT goal_id FROM supervisor_requests")
        .fetch_one(&pool)
        .await
        .unwrap();

    let stop = ferryx_hub::supervisor::owner_commands::handle(&pool, "stop everything");
    assert!(stop.await.is_some());
    let quiet = FakeEngine::replying("noted");
    let said = converse_at(&pool, &quiet, &answer.request, 3)
        .await
        .unwrap();
    let said = said["reply"]["text"].as_str().unwrap();
    assert!(said.contains(&goal), "{said}");
    assert!(quiet.turns().is_empty(), "the hub answered itself");
}

/// The owner stops everything after a question in the app, sends its number, resumes and sends it
/// again: the hub asked for it, so it answers, wherever he stopped and resumed.
#[tokio::test]
async fn a_number_sent_again_after_resume_answers_the_question_before_the_stop() {
    use ferryx_hub::supervisor::app_work::{AppTurnGuard, AppWorkTools};
    use ferryx_hub::supervisor::owner_commands;
    use ferryx_hub::supervisor::system_work::tests::{goal_targets, two_host_pool};
    use ferryx_hub::supervisor::work_call::{
        WorkToolCall, WorkToolHandler, WorkToolRequest, WorkerPreference,
    };
    for elsewhere in [false, true] {
        let pool = two_host_pool().await;
        let runtime = ferryx_hub::supervisor::SupervisorRuntime::of_test_thread();
        let app = AppWorkTools::new(pool.clone(), Arc::clone(&runtime));
        let submit = |turn: &AppTurnGuard| WorkToolRequest {
            engine_corrects: false,
            request_id: "app-submit".into(),
            scope: app_scope(),
            turn: Some(turn.token()),
            call: WorkToolCall::Submit {
                title: "Write notes.txt".into(),
                requirements: vec![
                    "notes.txt contains READY | check: command [\"cargo\",\"test\"]".into(),
                ],
                worker: WorkerPreference::Any,
                project: None,
                cwd: None,
                checks: Vec::new(),
            },
        };
        let turn = AppTurnGuard::begin(runtime.turns(), "ask", "고쳐줘");
        let question = app.handle(submit(&turn)).await.unwrap();
        drop(turn);
        let shown = question["detail"].as_str().unwrap();
        append(&pool, Role::Supervisor, shown, &[], "reply:ask", 1)
            .await
            .unwrap();

        let engine = FakeEngine::replying("noted");
        for (at, text) in [(2, "stop everything"), (3, "2"), (4, "resume")] {
            if elsewhere && text != "2" {
                assert!(owner_commands::handle(&pool, text).await.is_some());
                continue;
            }
            let message = input(text, &format!("req-{at}"));
            converse_at(&pool, &engine, &message, at).await.unwrap();
        }
        assert!(engine.turns().is_empty(), "the hub answered each itself");
        assert!(goal_targets(&pool).await.is_empty());

        let turn = AppTurnGuard::begin(runtime.turns(), "again", "2");
        app.handle(submit(&turn)).await.unwrap();
        let other = ("other".to_owned(), "host-a".to_owned());
        assert_eq!(goal_targets(&pool).await, [other]);
    }
}
