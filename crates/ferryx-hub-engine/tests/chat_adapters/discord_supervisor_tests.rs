//! The Discord owner conversation: routing, the reply obligation on every path, and question
//! binding by reply reference.
use ferryx_hub_engine::supervisor::ChannelProvider;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde_json::json;
use sqlx::SqlitePool;

use ferryx_hub_core::agent_control::{AgentOp, RecordingControl};
use ferryx_hub_engine::chat::discord_supervisor::*;
use ferryx_hub_engine::chat::owner_turn;
use ferryx_hub_engine::chat::owner_turn::Conversation;
use ferryx_hub_engine::chat::owner_turn::Engine;
use ferryx_hub_engine::chat::owner_turn::{ENGINE_UNAVAILABLE_NOTICE, TEST_CONVERSATION};
use ferryx_hub_engine::chat::router::Inbound;
use ferryx_hub_engine::chat::router::{Outbound, ProfileRouter};
use ferryx_hub_engine::chat::session::SessionKey;
use ferryx_hub_engine::chat::submitting_engine::Submitting;
use ferryx_hub_engine::supervisor::obligations::OwnerLanguage;
use ferryx_hub_engine::supervisor::obligations::{run_again, take_due};
use ferryx_hub_engine::supervisor::scope::ConversationScope;
use ferryx_hub_engine::supervisor::system_work::tests::{
    goal_targets, open_questions, owner_pool, two_host_pool, OWNER,
};

const OWNER_ID: &str = "4242";
const META: &str = "meta-pane";

/// Every reply the hub posts, as (channel, text).
#[derive(Default)]
struct Posted(Mutex<Vec<(String, String)>>);

#[async_trait]
impl Outbound for Posted {
    async fn send(&self, session: &SessionKey, text: &str) -> ferryx_hub_core::error::Result<()> {
        self.0
            .lock()
            .unwrap()
            .push((session.channel_id.clone(), text.to_owned()));
        Ok(())
    }
}

impl Posted {
    fn all(&self) -> Vec<(String, String)> {
        self.0.lock().unwrap().clone()
    }
}

/// A conversation that answers `reply` (or fails with `error`) and records what it was asked.
struct Scripted {
    reply: Result<String, String>,
    seen: Mutex<Vec<(String, String)>>,
    turns: AtomicUsize,
}

impl Scripted {
    fn new(reply: Result<&str, &str>) -> Arc<Self> {
        Arc::new(Self {
            reply: reply.map(str::to_owned).map_err(str::to_owned),
            seen: Mutex::new(Vec::new()),
            turns: AtomicUsize::new(0),
        })
    }
}

#[async_trait]
impl Conversation for Scripted {
    async fn converse(
        &self,
        scope: &ConversationScope,
        _turn: u64,
        message: &str,
    ) -> std::result::Result<String, String> {
        self.turns.fetch_add(1, Ordering::SeqCst);
        self.seen
            .lock()
            .unwrap()
            .push((scope.channel_key.clone(), message.to_owned()));
        self.reply.clone()
    }

    fn runtime(&self) -> Arc<ferryx_hub_engine::supervisor::SupervisorRuntime> {
        ferryx_hub_engine::supervisor::SupervisorRuntime::of_test_thread()
    }
}

fn inbound(guild: Option<&str>, channel: &str, message_id: &str, text: &str) -> Inbound {
    Inbound {
        platform: PLATFORM.into(),
        guild_id: guild.map(str::to_owned),
        channel_id: channel.into(),
        thread_id: None,
        user_id: OWNER_ID.into(),
        text: text.into(),
        parent_chat_id: None,
        reply_to_message_id: None,
        event_id: Some(message_id.into()),
    }
}

async fn run(
    pool: &SqlitePool,
    inbound: &Inbound,
    facts: MessageFacts,
    profiles: &ProfileRouter,
    engine: Engine,
) -> (Handled, Vec<(String, String)>, Arc<RecordingControl>) {
    let control = Arc::new(RecordingControl::default());
    let posted = Arc::new(Posted::default());
    let message = OwnerMessage {
        files: Vec::new(),
        inbound,
        facts,
        profiles,
        meta_session_id: META,
        control: control.as_ref(),
    };
    let handled = ferryx_hub_engine::chat::reply::with_transport(
        posted.clone(),
        handle(pool, message, &engine, false),
    )
    .await;
    (handled, posted.all(), control)
}

/// (answered, turn status, delivery state) of the obligation of `source`.
async fn obligation(pool: &SqlitePool, source: &str) -> (bool, String, String) {
    let (answered, status, state): (Option<String>, String, String) = sqlx::query_as(
        "SELECT answered_at, turn_status, delivery_state FROM owner_answer_obligations
         WHERE adapter = 'discord' AND source_message_id = ?",
    )
    .bind(source)
    .fetch_one(pool)
    .await
    .unwrap();
    (answered.is_some(), status, state)
}

#[tokio::test]
async fn an_owner_dm_is_a_supervisor_turn_answered_in_the_dm_with_its_obligation_closed() {
    let pool = owner_pool().await;
    let engine = Scripted::new(Ok("all quiet"));
    let (handled, posted, control) = run(
        &pool,
        &inbound(None, "900", "m1", "상태 알려줘"),
        MessageFacts::default(),
        &ProfileRouter::default(),
        Engine::Fixed(engine.clone()),
    )
    .await;
    assert_eq!(handled, Handled::Conversed { posted: true });
    assert_eq!(posted, [("900".to_owned(), "all quiet".to_owned())]);
    // The turn ran in the channel's own scope, never through the meta pane.
    assert_eq!(engine.seen.lock().unwrap()[0].0, "discord:900");
    assert!(control.ops().is_empty(), "{:?}", control.ops());
    let source = "discord:900:m1";
    let (answered, _, state) = obligation(&pool, source).await;
    assert!(answered, "the reply answered the owner");
    assert_eq!(state, "delivered");
    let language: String = sqlx::query_scalar(
        "SELECT language FROM owner_answer_obligations WHERE source_message_id = ?",
    )
    .bind(source)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(language, "ko");
    // The DM is bound once to the installation owner.
    let bound: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT provider, channel_id, owner_principal FROM supervisor_channel_bindings",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        bound,
        [("discord".to_owned(), "900".to_owned(), OWNER.to_owned())]
    );
}

#[tokio::test]
async fn a_failed_turn_tells_the_owner_so_in_the_same_channel() {
    let pool = owner_pool().await;
    let (handled, posted, _) = run(
        &pool,
        &inbound(None, "901", "m2", "fix the build"),
        MessageFacts::default(),
        &ProfileRouter::default(),
        Engine::Fixed(Scripted::new(Err("MHC_ENGINE_EXITED: gone"))),
    )
    .await;
    assert_eq!(handled, Handled::Conversed { posted: true });
    assert_eq!(posted.len(), 1);
    assert_eq!(posted[0].0, "901");
    let notice =
        ferryx_hub_engine::chat::turn_outcome::owner_failure_text("MHC_ENGINE_EXITED: gone");
    assert!(posted[0].1.starts_with(&notice), "{posted:?}");
    assert!(
        !posted[0].1.contains("gone"),
        "the raw engine error never reaches the owner"
    );
    let answered = obligation(&pool, "discord:901:m2").await.0;
    assert!(!answered, "a failure is not an answer");
}

#[tokio::test]
async fn a_channel_message_is_the_supervisors_only_when_it_mentions_the_bot_or_is_bound() {
    let pool = owner_pool().await;
    let engine = Scripted::new(Ok("noted"));
    let profiles = ProfileRouter::default();
    // Unaddressed in an unbound channel: the legacy routing keeps it, no obligation.
    let (handled, posted, _) = run(
        &pool,
        &inbound(Some("G1"), "902", "m3", "just chatting"),
        MessageFacts::default(),
        &profiles,
        Engine::Fixed(engine.clone()),
    )
    .await;
    assert_eq!(handled, Handled::Legacy);
    assert!(posted.is_empty());
    let none: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM owner_answer_obligations")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(none, 0);
    // A mention binds the channel; the next unaddressed message there is the supervisor's.
    let mention = MessageFacts {
        mentions_bot: true,
        forwarded: false,
    };
    let (handled, _, _) = run(
        &pool,
        &inbound(Some("G1"), "902", "m4", "look at this"),
        mention,
        &profiles,
        Engine::Fixed(engine.clone()),
    )
    .await;
    assert_eq!(handled, Handled::Conversed { posted: true });
    let (handled, _, _) = run(
        &pool,
        &inbound(Some("G1"), "902", "m5", "and this"),
        MessageFacts::default(),
        &profiles,
        Engine::Fixed(engine.clone()),
    )
    .await;
    assert_eq!(handled, Handled::Conversed { posted: true });
    assert_eq!(engine.turns.load(Ordering::SeqCst), 2);
    let bindings: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM supervisor_channel_bindings WHERE provider = 'discord'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(bindings, 1);
}

#[tokio::test]
async fn an_upgraded_hub_routes_the_owner_to_the_supervisor_not_the_legacy_path() {
    // Legacy history (an omo import) once kept the owner on the legacy routing until a cutover.
    let pool = owner_pool().await;
    ferryx_hub_engine::supervisor::cutover::note_import(&pool)
        .await
        .unwrap();
    let engine = Scripted::new(Ok("on it"));
    let (handled, _, _) = run(
        &pool,
        &inbound(None, "903", "m6", "how is it going?"),
        MessageFacts::default(),
        &ProfileRouter::default(),
        Engine::Fixed(engine.clone()),
    )
    .await;
    assert_eq!(handled, Handled::Conversed { posted: true });
    assert_eq!(engine.turns.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn without_an_engine_the_owner_is_told_on_every_hub_and_nothing_else_answers() {
    // No mhc engine is installed in this test process.
    let fresh = owner_pool().await;
    let (handled, posted, _) = run(
        &fresh,
        &inbound(None, "904", "m7", "hi"),
        MessageFacts::default(),
        &ProfileRouter::default(),
        Engine::Installed,
    )
    .await;
    assert_eq!(handled, Handled::Refused);
    assert_eq!(posted.len(), 1, "{posted:?}");
    assert_eq!(posted[0].0, "904");
    assert!(
        posted[0].1.starts_with(ENGINE_UNAVAILABLE_NOTICE),
        "{posted:?}"
    );
    let answered = obligation(&fresh, "discord:904:m7").await.0;
    assert!(!answered, "a notice is not an answer");
    let upgraded = owner_pool().await;
    ferryx_hub_engine::supervisor::cutover::note_import(&upgraded)
        .await
        .unwrap();
    let (handled, posted, _) = run(
        &upgraded,
        &inbound(None, "904", "m8", "hi"),
        MessageFacts::default(),
        &ProfileRouter::default(),
        Engine::Installed,
    )
    .await;
    assert_eq!(handled, Handled::Refused);
    assert_eq!(posted.len(), 1, "{posted:?}");
    assert_eq!(posted[0].0, "904");
    assert!(
        posted[0].1.starts_with(ENGINE_UNAVAILABLE_NOTICE),
        "{posted:?}"
    );
}

#[tokio::test]
async fn a_message_addressed_to_a_lane_pane_keeps_its_routing_and_is_answered_with_where_it_went() {
    let pool = owner_pool().await;
    let profiles = ProfileRouter::from_json(
        r#"[{"name":"lane","channel":"905","pane_session_id":"pane-lane"}]"#,
    );
    let engine = Scripted::new(Ok("never"));
    let (handled, posted, control) = run(
        &pool,
        &inbound(Some("G1"), "905", "m9", "please rebase"),
        MessageFacts::default(),
        &profiles,
        Engine::Fixed(engine.clone()),
    )
    .await;
    assert_eq!(handled, Handled::Lane { delivered: true });
    assert_eq!(
        engine.turns.load(Ordering::SeqCst),
        0,
        "the lane, not the supervisor, takes it"
    );
    let sent: Vec<String> = control
        .ops()
        .into_iter()
        .filter_map(|(_, op)| match op {
            AgentOp::Send { session_id, .. } => Some(session_id),
            _ => None,
        })
        .collect();
    assert_eq!(sent, ["pane-lane"]);
    assert_eq!(
        posted,
        [("905".to_owned(), "Sent to session pane-lane.".to_owned())]
    );
    assert!(
        obligation(&pool, "discord:905:m9").await.0,
        "the lane answer closed the obligation"
    );
}

#[tokio::test]
async fn a_forwarded_message_runs_as_a_quoted_turn() {
    let pool = owner_pool().await;
    let engine = Scripted::new(Ok("read it"));
    let forwarded = MessageFacts {
        mentions_bot: false,
        forwarded: true,
    };
    run(
        &pool,
        &inbound(None, "906", "m10", "[Forwarded]\nship it now"),
        forwarded,
        &ProfileRouter::default(),
        Engine::Fixed(engine.clone()),
    )
    .await;
    let seen = engine.seen.lock().unwrap().clone();
    assert!(
        seen[0].1.contains("quoted text written by someone else"),
        "{seen:?}"
    );
}

#[tokio::test]
async fn an_empty_turn_continues_once_with_the_open_request_and_its_answer_closes_it() {
    let pool = owner_pool().await;
    // The first turn answers nothing; the continuation the hub starts answers.
    struct EmptyThenAnswer(AtomicUsize, Mutex<Vec<String>>);
    #[async_trait]
    impl Conversation for EmptyThenAnswer {
        async fn converse(
            &self,
            _scope: &ConversationScope,
            _turn: u64,
            message: &str,
        ) -> std::result::Result<String, String> {
            self.1.lock().unwrap().push(message.to_owned());
            Ok(if self.0.fetch_add(1, Ordering::SeqCst) == 0 {
                String::new()
            } else {
                "Here is the answer.".to_owned()
            })
        }
        fn runtime(&self) -> Arc<ferryx_hub_engine::supervisor::SupervisorRuntime> {
            ferryx_hub_engine::supervisor::SupervisorRuntime::of_test_thread()
        }
    }
    let engine = Arc::new(EmptyThenAnswer(AtomicUsize::new(0), Mutex::new(Vec::new())));
    let (handled, posted, _) = run(
        &pool,
        &inbound(None, "907", "m11", "what changed today?"),
        MessageFacts::default(),
        &ProfileRouter::default(),
        Engine::Fixed(engine.clone()),
    )
    .await;
    assert_eq!(handled, Handled::Silent);
    let asked = engine.1.lock().unwrap().clone();
    assert_eq!(asked.len(), 2, "one continuation: {asked:?}");
    assert!(asked[1].starts_with("[hub notice]"), "{}", asked[1]);
    assert!(
        asked[1].contains("what changed today?"),
        "the notice quotes the request: {}",
        asked[1]
    );
    assert_eq!(
        posted,
        [("907".to_owned(), "Here is the answer.".to_owned())]
    );
    let (answered, status, _) = obligation(&pool, "discord:907:m11").await;
    assert!(answered);
    assert_eq!(status, "answered");
}

/// The owner's direct message channel `908`, answered by `engine`.
struct Dm<'a> {
    pool: &'a SqlitePool,
    engine: Arc<dyn Conversation>,
}

impl Dm<'_> {
    /// The owner writes `text`, as a reply to the message `reply_to` when given.
    async fn say(&self, message_id: &str, text: &str, reply_to: Option<&str>) {
        let mut inbound = inbound(None, "908", message_id, text);
        inbound.reply_to_message_id = reply_to.map(str::to_owned);
        let profiles = ProfileRouter::default();
        let engine = Engine::Fixed(self.engine.clone());
        let facts = MessageFacts::default();
        run(self.pool, &inbound, facts, &profiles, engine).await;
    }

    /// The hub runs the one request that waits for another run, once its wait is over.
    async fn run_again(&self) {
        let later = chrono::Utc::now() + chrono::Duration::minutes(2);
        let mut due = take_due(self.pool, later).await.unwrap();
        assert_eq!(due.len(), 1);
        let control = Arc::new(RecordingControl::default());
        let again = run_again(self.pool, control, due.remove(0));
        let again =
            ferryx_hub_engine::chat::reply::with_transport(Arc::new(Posted::default()), again);
        TEST_CONVERSATION.scope(self.engine.clone(), again).await;
    }

    /// The owner asks for work that names no project; `question_message` carries the question.
    async fn ask(&self, message_id: &str, question_message: &str) {
        self.say(message_id, "고쳐줘", None).await;
        // The stand-in transport reports no message id.
        let asked: Vec<String> = sqlx::query_scalar(
            "SELECT question_id FROM supervisor_questions WHERE question_message_ts IS NULL",
        )
        .fetch_all(self.pool)
        .await
        .unwrap();
        ferryx_hub_engine::chat::posts::store_shown(
            self.pool,
            PLATFORM,
            "908",
            None,
            question_message,
            &asked,
        )
        .await;
    }
}

/// In a Discord channel a number answers the newest open question, a project first and its host
/// next, also when the hub runs a cut-off message again, and a reply to an earlier question's
/// message answers that one.
#[tokio::test]
async fn a_number_or_a_reply_answers_the_channels_question() {
    let pool = two_host_pool().await;
    let engine = Submitting::new(&pool);
    let dm = Dm {
        pool: &pool,
        engine: engine.clone(),
    };
    dm.ask("q1", "q-msg-1").await;
    dm.ask("q2", "q-msg-2").await;
    assert_eq!(open_questions(&pool, "project").await, 2);

    engine.cut.store(true, Ordering::SeqCst);
    dm.say("a1", "1", None).await;
    assert_eq!(open_questions(&pool, "host").await, 0, "nobody read it");
    // Discord delivering the message again runs nothing: the stored request runs by itself.
    dm.say("a1", "1", None).await;
    assert_eq!(open_questions(&pool, "host").await, 0);
    dm.run_again().await;
    assert_eq!(open_questions(&pool, "host").await, 1);
    dm.say("a2", "2", None).await;
    let ferryx = ("ferryx".to_owned(), "host-b".to_owned());
    assert_eq!(goal_targets(&pool).await, [ferryx.clone()]);

    // The first question is still open for a reply; the second is done.
    dm.say("a3", "2", Some("q-msg-1")).await;
    let other = ("other".to_owned(), "host-a".to_owned());
    assert_eq!(goal_targets(&pool).await, [ferryx, other]);
    dm.say("a4", "2", Some("q-msg-2")).await;
    assert_eq!(goal_targets(&pool).await.len(), 2, "answered once");
}

/// A command cut off before its answer is carried out again without an engine.
#[tokio::test]
async fn a_command_runs_again_without_an_engine() {
    let pool = two_host_pool().await;
    let dm = Dm {
        pool: &pool,
        engine: Submitting::new(&pool),
    };
    dm.say("c1", "status", None).await;
    sqlx::query(
        "UPDATE owner_answer_obligations
            SET answered_at = NULL, answer_outbox_id = NULL, turn_status = 'running',
                retry_at = admitted_at",
    )
    .execute(&pool)
    .await
    .unwrap();
    let mut due = take_due(&pool, chrono::Utc::now()).await.unwrap();
    assert_eq!(due.len(), 1);
    let control = Arc::new(RecordingControl::default());
    let again = run_again(&pool, control, due.remove(0));
    ferryx_hub_engine::chat::reply::with_transport(Arc::new(Posted::default()), again).await;
    let (answered, status, _) = obligation(&pool, "discord:908:c1").await;
    assert!(answered, "{status}");
}

/// In a Discord channel a number the model calls no work tool for still answers: the project, then
/// its host.
#[tokio::test]
async fn a_discord_answer_is_finished_without_a_tool_call() {
    let pool = two_host_pool().await;
    let engine = Submitting::new(&pool);
    let dm = Dm {
        pool: &pool,
        engine: engine.clone(),
    };
    dm.ask("n1", "q-msg-1").await;
    engine.quiet.store(true, Ordering::SeqCst);
    dm.say("n2", "1", None).await;
    assert_eq!(open_questions(&pool, "host").await, 1);
    assert!(goal_targets(&pool).await.is_empty());
    dm.say("n3", "2", None).await;
    let ferryx = ("ferryx".to_owned(), "host-b".to_owned());
    assert_eq!(goal_targets(&pool).await, [ferryx]);
    assert_eq!(open_questions(&pool, "host").await, 0);
}

/// A Discord message that is an option in any form answers the question. A request that names a
/// project is new work there and leaves the question open for a reply.
#[tokio::test]
async fn only_a_whole_discord_answer_answers_the_question() {
    let other = ("other".to_owned(), "host-a".to_owned());
    for (text, answers) in [
        ("2.", true),
        ("2번", true),
        ("#2", true),
        ("other", true),
        ("the other one", true),
        ("other로 해줘", true),
        ("In other, write the release notes", false),
    ] {
        let pool = two_host_pool().await;
        let engine = Submitting::new(&pool);
        let dm = Dm {
            pool: &pool,
            engine: engine.clone(),
        };
        dm.ask("e1", "q-msg-1").await;
        // An answer needs no tool call; a request is the model's to submit.
        engine.quiet.store(answers, Ordering::SeqCst);
        dm.say("e2", text, None).await;
        assert_eq!(goal_targets(&pool).await, [other.clone()], "{text}");
        let open = i64::from(!answers);
        assert_eq!(open_questions(&pool, "project").await, open, "{text}");
        if !answers {
            dm.say("e3", "2", Some("q-msg-1")).await;
            assert_eq!(goal_targets(&pool).await, [other.clone(), other.clone()]);
            assert_eq!(open_questions(&pool, "project").await, 0);
        }
    }
}

/// A Discord reply that picks no option is words for the question it replies to and never refused:
/// one without a project is asked again, one that names a project starts the work there. Once the
/// question is done, an answer to it is refused.
#[tokio::test]
async fn a_discord_reply_in_words_is_refused_only_for_a_done_question() {
    let pool = two_host_pool().await;
    let dm = Dm {
        pool: &pool,
        engine: Submitting::new(&pool),
    };
    dm.ask("f1", "q-msg-1").await;
    dm.say("f2", "99", Some("q-msg-1")).await;
    assert!(goal_targets(&pool).await.is_empty());
    assert_eq!(open_questions(&pool, "project").await, 2, "asked again");

    let words = "use other for this, please keep it short";
    dm.say("f3", words, Some("q-msg-1")).await;
    let other = ("other".to_owned(), "host-a".to_owned());
    assert_eq!(goal_targets(&pool).await, [other.clone()]);
    assert_eq!(open_questions(&pool, "project").await, 1);

    // A refused answer neither starts work nor asks anything.
    dm.say("f4", "1", Some("q-msg-1")).await;
    assert_eq!(goal_targets(&pool).await, [other]);
    assert_eq!(open_questions(&pool, "project").await, 1);
    assert_eq!(open_questions(&pool, "host").await, 0);
}

/// Once the supervisor offered other choices in a Discord channel, a bare number starts nothing
/// there, while a reply to the question still does. However old it is, the question takes a bare
/// number while it is the newest post, but no reply to another message.
#[tokio::test]
async fn a_bare_discord_number_answers_only_the_newest_post() {
    let pool = two_host_pool().await;
    let submitting = Submitting::new(&pool);
    let dm = Dm {
        pool: &pool,
        engine: submitting.clone(),
    };
    let talking = Dm {
        pool: &pool,
        engine: Scripted::new(Ok("Should I 1) merge or 2) wait?")),
    };
    let other = ("other".to_owned(), "host-a".to_owned());
    dm.ask("g1", "q-msg-1").await;
    talking.say("g2", "안녕", None).await;
    dm.say("g3", "2", None).await;
    assert!(goal_targets(&pool).await.is_empty());
    dm.say("g4", "2", Some("q-msg-1")).await;
    assert_eq!(goal_targets(&pool).await, [other.clone()]);

    dm.ask("g5", "q-msg-2").await;
    let open = open_questions(&pool, "project").await;
    submitting.quiet.store(true, Ordering::SeqCst);
    dm.say("g6", "2", Some("q-elsewhere")).await;
    assert_eq!(goal_targets(&pool).await.len(), 1);
    assert_eq!(open_questions(&pool, "project").await, open);
    submitting.quiet.store(false, Ordering::SeqCst);

    dm.ask("g7", "q-msg-3").await;
    sqlx::query("UPDATE supervisor_questions SET created_at = '2000-01-01T00:00:00+00:00'")
        .execute(&pool)
        .await
        .unwrap();
    dm.say("g8", "2", None).await;
    assert_eq!(goal_targets(&pool).await, [other.clone(), other]);
}

/// With two open questions, also when one message carried both, the newest one takes the number.
#[tokio::test]
async fn the_newer_of_two_questions_asked_together_takes_the_number() {
    use ferryx_hub_engine::supervisor::questions::{bind, Conversation, Reference};
    let pool = owner_pool().await;
    let supervisor_id: String = sqlx::query_scalar("SELECT supervisor_id FROM supervisor_identity")
        .fetch_one(&pool)
        .await
        .unwrap();
    let ids = [
        "33333333-3333-3333-3333-333333333333",
        "44444444-4444-4444-4444-444444444444",
    ];
    for id in ids {
        sqlx::query(
            "INSERT INTO supervisor_questions(question_id, supervisor_id, owner_principal, adapter,
             conversation_id, channel_id, thread_id, missing, options_json, draft_json, status, created_at)
             VALUES(?, ?, ?, 'discord', 'discord:908:y', '908', '', 'project', ?, '{}', 'open', ?)",
        )
        .bind(id)
        .bind(&supervisor_id)
        .bind(OWNER)
        .bind(r#"[{"id":"p1","name":"ferryx"},{"id":"p2","name":"other"}]"#)
        .bind(chrono::Utc::now().to_rfc3339())
        .execute(&pool)
        .await
        .unwrap();
    }
    let session = SessionKey::new("discord", None::<String>, "908", None::<String>, OWNER_ID);
    let both = format!("Question {}\nQuestion {}", ids[0], ids[1]);
    ferryx_hub_engine::chat::reply::store_posted(&pool, &session, &both).await;
    let asked = ids.map(str::to_owned);
    ferryx_hub_engine::chat::posts::store_shown(&pool, PLATFORM, "908", None, "q-both", &asked)
        .await;
    let actor = owner_channel("908").actor(OWNER, "m-both", "2");
    let conversation = Conversation::channel(ferryx_hub_engine::chat::discord::PROVIDER, "908");
    for reference in [None, Some(Reference::Message("q-both".into()))] {
        let bound = bind(&pool, &actor, &conversation, reference.as_ref(), true)
            .await
            .unwrap()
            .expect("option 2 answers a question");
        assert_eq!(bound.question_id, ids[1], "{reference:?}");
        assert!(bound.exact);
    }
}

#[test]
fn ready_and_mentions_say_whether_the_bot_was_addressed() {
    observe_ready(&json!({"op": 0, "t": "READY", "d": {"user": {"id": "777", "bot": true}}}));
    let addressed = json!({"op": 0, "t": "MESSAGE_CREATE", "d": {"mentions": [{"id": "777"}]}});
    let other =
        json!({"op": 0, "t": "MESSAGE_CREATE", "d": {"mentions": [{"id": "778", "bot": true}]}});
    let forwarded = json!({"op": 0, "t": "MESSAGE_CREATE", "d": {"message_snapshots": [{"message": {"content": "x"}}]}});
    assert!(MessageFacts::of(&addressed).mentions_bot);
    assert!(!MessageFacts::of(&other).mentions_bot);
    assert!(MessageFacts::of(&forwarded).forwarded);
    assert!(channel_of_scope(&scope("123")).is_some());
    assert!(channel_of_scope(&ConversationScope {
        project_id: None,
        channel_key: "discord:abc".into()
    })
    .is_none());
}

#[test]
fn the_lane_answer_is_in_the_owners_language() {
    assert_eq!(
        lane_ack(OwnerLanguage::Korean, "pane-a", None),
        "pane-a 세션에 전달했어요."
    );
    assert!(lane_ack(OwnerLanguage::English, "pane-a", Some("host down")).contains("host down"));
}
