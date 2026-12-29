//! The Discord owner conversation: routing to the supervisor's message route, lanes and
//! refusals, answered in the same channel.
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde_json::json;
use sqlx::SqlitePool;

use ferryx_hub_core::agent_control::{AgentOp, RecordingControl};
use ferryx_hub_engine::chat::discord_supervisor::*;
use ferryx_hub_engine::chat::intake::{refusal_text, SUPERVISOR_UNAVAILABLE};
use ferryx_hub_engine::chat::router::Inbound;
use ferryx_hub_engine::chat::router::{Outbound, ProfileRouter};
use ferryx_hub_engine::chat::session::SessionKey;
use ferryx_hub_engine::supervisor::messages::MessageError;
use ferryx_hub_engine::supervisor::obligations::OwnerLanguage;
use ferryx_hub_engine::supervisor::scope::ConversationScope;
use ferryx_hub_engine::supervisor::system_work::tests::owner_pool;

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
    let handled =
        ferryx_hub_engine::chat::reply::with_transport(posted.clone(), handle(pool, message))
            .await;
    (handled, posted.all(), control)
}

/// What the owner reads when no message route runs (none does in this test process).
fn unavailable() -> String {
    refusal_text(&MessageError::new(
        SUPERVISOR_UNAVAILABLE,
        "the supervisor is not running on this computer",
    ))
}

#[tokio::test]
async fn a_channel_message_is_the_supervisors_only_when_it_mentions_the_bot_or_is_bound() {
    let pool = owner_pool().await;
    let profiles = ProfileRouter::default();
    // Unaddressed in an unbound channel: the legacy routing keeps it.
    let (handled, posted, _) = run(
        &pool,
        &inbound(Some("G1"), "902", "m3", "just chatting"),
        MessageFacts::default(),
        &profiles,
    )
    .await;
    assert_eq!(handled, Handled::Legacy);
    assert!(posted.is_empty());
    // A mention binds the channel; the next unaddressed message there is the supervisor's.
    let mention = MessageFacts {
        mentions_bot: true,
        forwarded: false,
        replied: None,
    };
    let message = inbound(Some("G1"), "902", "m4", "look at this");
    assert_eq!(
        route(&pool, &message, mention, &profiles, META).await,
        Route::Supervisor
    );
    let next = inbound(Some("G1"), "902", "m5", "and this");
    assert_eq!(
        route(&pool, &next, MessageFacts::default(), &profiles, META).await,
        Route::Supervisor
    );
    let bindings: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM supervisor_channel_bindings WHERE provider = 'discord'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(bindings, 1);
    // Without a running supervisor the channel is told so in the channel, and nothing else
    // answers it.
    let (handled, posted, _) = run(&pool, &next, MessageFacts::default(), &profiles).await;
    assert_eq!(handled, Handled::Refused);
    assert_eq!(posted, [("902".to_owned(), unavailable())]);
}

#[tokio::test]
async fn an_upgraded_hub_routes_the_owner_to_the_supervisor_not_the_legacy_path() {
    // Legacy history (an omo import) once kept the owner on the legacy routing until a cutover.
    let pool = owner_pool().await;
    ferryx_hub_engine::supervisor::cutover::note_import(&pool)
        .await
        .unwrap();
    let message = inbound(None, "903", "m6", "how is it going?");
    assert_eq!(
        route(
            &pool,
            &message,
            MessageFacts::default(),
            &ProfileRouter::default(),
            META
        )
        .await,
        Route::Supervisor
    );
}

#[tokio::test]
async fn without_the_supervisor_the_owner_is_told_in_his_dm_and_a_forward_is_no_command() {
    let pool = owner_pool().await;
    let (handled, posted, _) = run(
        &pool,
        &inbound(None, "904", "m7", "hi"),
        MessageFacts::default(),
        &ProfileRouter::default(),
    )
    .await;
    assert_eq!(handled, Handled::Refused);
    assert_eq!(posted, [("904".to_owned(), unavailable())]);
    // Someone else's forwarded words never run as one of the owner's commands: they go to the
    // supervisor quoted (here refused, since none runs).
    let forwarded = MessageFacts {
        mentions_bot: false,
        forwarded: true,
        replied: None,
    };
    let (handled, posted, _) = run(
        &pool,
        &inbound(None, "904", "m8", "stop everything"),
        forwarded,
        &ProfileRouter::default(),
    )
    .await;
    assert_eq!(handled, Handled::Refused);
    assert_eq!(posted, [("904".to_owned(), unavailable())]);
}

#[tokio::test]
async fn a_message_addressed_to_a_lane_pane_keeps_its_routing_and_is_answered_with_where_it_went() {
    let pool = owner_pool().await;
    let profiles = ProfileRouter::from_json(
        r#"[{"name":"lane","channel":"905","pane_session_id":"pane-lane"}]"#,
    );
    let (handled, posted, control) = run(
        &pool,
        &inbound(Some("G1"), "905", "m9", "please rebase"),
        MessageFacts::default(),
        &profiles,
    )
    .await;
    assert_eq!(handled, Handled::Lane { delivered: true });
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
