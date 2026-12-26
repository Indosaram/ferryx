//! Which question an owner message answers after other posts, over the real send functions of
//! Telegram, Discord and Slack.
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::json;

use super::*;
use crate::chat::posts;
use crate::supervisor::obligations::take_due;
use crate::supervisor::system_work::tests::{
    goal_targets, open_questions, two_host_pool, Submitting,
};

/// The owner's direct chat of one messenger, answered by [`Submitting`].
struct Chat {
    pool: SqlitePool,
    platform: &'static str,
    engine: Arc<Submitting>,
}

impl Chat {
    fn threaded(&self) -> bool {
        self.platform == crate::chat::slack::PLATFORM
    }

    fn id(&self) -> &'static str {
        if self.threaded() {
            "D4242"
        } else {
            "4242"
        }
    }

    /// From here on the model calls no work tool.
    fn quiet(&self) {
        self.engine.quiet.store(true, Ordering::SeqCst);
    }

    /// The owner writes `text`, as a reply to `reply_to` when given. A Slack reply is a message in
    /// the thread below it.
    async fn say(&self, message_id: &str, text: &str, reply_to: Option<&str>) {
        let chat = self.id();
        let thread = reply_to.filter(|_| self.threaded());
        let key = if self.threaded() {
            format!("slack:T1:UBOT:{chat}:{}", thread.unwrap_or("dm"))
        } else {
            format!("{}:{chat}", self.platform)
        };
        let channel = OwnerChannel {
            channel_key: key.clone().into(),
            adapter: self.platform.parse().unwrap(),
            owner_authored: true,
        };
        let team = self.threaded().then_some("T1");
        let session = SessionKey::new(self.platform, team, chat, thread, "4242");
        let mut message = OwnerMessage::new(&self.pool, channel, session, message_id, chat, text)
            .replying_to(reply_to);
        message.exchange.thread_id = thread;
        if self.threaded() {
            message.origin = TurnOrigin {
                thread: Some((chat.to_owned(), thread.unwrap_or_default().to_owned())),
                conversation_id: Some(key),
                ..TurnOrigin::default()
            };
        }
        let resume = Resume::Messenger {
            adapter: self.platform.to_owned(),
            data: json!({}),
        };
        let request = message.exchange.open(Some(&resume)).await;
        message.answer(&request, &*self.engine, None).await;
    }

    /// Something else than an owner turn posts `text`, as a cron run delivers its output.
    async fn deliver(&self, text: &str) {
        let bot = crate::running_bot::BotScope::open(Default::default(), None);
        let posted = bot.scope(async {
            posts::install_pool(self.pool.clone());
            let adapter = adapter_for(self.platform).unwrap();
            adapter.deliver(self.id(), None, text).await
        });
        assert!(posted.await.unwrap(), "{}", self.platform);
    }

    /// The messages that show a question, oldest first.
    async fn asking(&self) -> Vec<String> {
        sqlx::query_scalar(
            "SELECT message_id FROM chat_posts
              WHERE platform = ? AND channel_id = ? AND asks_json <> '[]' ORDER BY id",
        )
        .bind(self.platform)
        .bind(self.id())
        .fetch_all(&self.pool)
        .await
        .unwrap()
    }

    async fn goals(&self) -> Vec<(String, String)> {
        goal_targets(&self.pool).await
    }
}

fn target(project: &str, host: &str) -> (String, String) {
    (project.to_owned(), host.to_owned())
}

/// The three messengers' APIs: every call succeeds and names a message of its own.
async fn messenger_api() -> String {
    let count = Arc::new(AtomicU64::new(1000));
    let app = axum::Router::new().fallback(move || {
        let id = count.fetch_add(1, Ordering::SeqCst);
        async move {
            axum::Json(json!({
                "ok": true, "id": id.to_string(), "result": {"message_id": id},
                "ts": format!("1700000000.{id:06}"), "channel": "D4242",
            }))
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await });
    base
}

/// Runs `flow` in each messenger on a hub of its own: `ferryx` is on host-a and host-b, `other` on
/// host-a.
async fn on_each(flow: impl AsyncFn(&Chat)) {
    for platform in ["telegram", "discord", "slack"] {
        let pool = two_host_pool().await;
        let engine = Submitting::new(&pool);
        let chat = Chat {
            pool,
            platform,
            engine,
        };
        let (base, token) = (messenger_api().await, "123456:stub".to_owned());
        let flow = Box::pin(flow(&chat));
        match platform {
            "telegram" => crate::chat::telegram::with_test_api(base, token, flow).await,
            "discord" => crate::chat::discord::with_test_api(base, token, flow).await,
            _ => crate::chat::slack::with_test_api(base, token, flow).await,
        }
    }
}

/// After a cron post, also one that lists the same projects, a number is no answer. A reply to the
/// question still is.
#[tokio::test]
async fn a_number_after_a_cron_post_is_not_for_the_question_before_it() {
    for output in ["1. merge\n2. wait", "Still open:\n1. ferryx\n2. other"] {
        on_each(async |chat| {
            chat.say("1", "고쳐줘", None).await;
            chat.quiet();
            chat.deliver(output).await;
            chat.say("2", "2", None).await;
            assert!(chat.goals().await.is_empty(), "{}", chat.platform);
            assert_eq!(open_questions(&chat.pool, "project").await, 1);

            let question = chat.asking().await.remove(0);
            chat.say("3", "2", Some(&question)).await;
            assert_eq!(chat.goals().await, [target("other", "host-a")]);
        })
        .await;
    }
}

/// A reply to a project question that was answered picks the host its answer asked for only with
/// words that are an option of the host question alone.
#[tokio::test]
async fn a_reply_to_an_answered_question_answers_its_follow_up_only_when_it_fits() {
    for (reply, goals) in [
        ("2", vec![]),
        ("other", vec![]),
        ("host-b", vec![target("ferryx", "host-b")]),
    ] {
        on_each(async |chat| {
            chat.say("1", "고쳐줘", None).await;
            chat.quiet();
            chat.say("2", "1", None).await;
            assert_eq!(open_questions(&chat.pool, "host").await, 1);

            let project = chat.asking().await.remove(0);
            chat.say("3", reply, Some(&project)).await;
            assert_eq!(chat.goals().await, goals, "{} {reply}", chat.platform);
            let open = i64::from(goals.is_empty());
            assert_eq!(open_questions(&chat.pool, "host").await, open);
        })
        .await;
    }
}

/// A question shown a second time is answered by a reply to either post, once.
#[tokio::test]
async fn a_reply_to_any_post_of_a_question_answers_it() {
    for post in [0, 1] {
        on_each(async |chat| {
            chat.say("1", "고쳐줘", None).await;
            chat.quiet();
            let question_id: String =
                sqlx::query_scalar("SELECT question_id FROM supervisor_questions")
                    .fetch_one(&chat.pool)
                    .await
                    .unwrap();
            let again = format!("Still open ({question_id}):\n1. ferryx\n2. other");
            chat.deliver(&again).await;
            chat.deliver("All quiet.").await;
            let shown = chat.asking().await;
            assert_eq!(shown.len(), 2, "{}", chat.platform);

            chat.say("2", "2", Some(&shown[post])).await;
            assert_eq!(chat.goals().await, [target("other", "host-a")]);
            chat.say("3", "2", Some(&shown[1 - post])).await;
            assert_eq!(chat.goals().await.len(), 1, "answered once");
        })
        .await;
    }
}

/// A reply names its question whatever was asked after it, also when the model calls no tool.
#[tokio::test]
async fn a_reply_to_the_older_of_two_questions_answers_that_one() {
    on_each(async |chat| {
        chat.say("1", "고쳐줘", None).await;
        chat.say("2", "고쳐줘", None).await;
        chat.quiet();
        let older: String =
            sqlx::query_scalar("SELECT question_id FROM supervisor_questions ORDER BY rowid")
                .fetch_one(&chat.pool)
                .await
                .unwrap();
        let shown = chat.asking().await;
        assert_eq!(shown.len(), 2, "{}", chat.platform);
        chat.say("3", "2", Some(&shown[0])).await;
        assert_eq!(chat.goals().await, [target("other", "host-a")]);
        let answered: String = sqlx::query_scalar(
            "SELECT question_id FROM supervisor_questions WHERE status <> 'open'",
        )
        .fetch_one(&chat.pool)
        .await
        .unwrap();
        assert_eq!(answered, older);
    })
    .await;
}

/// The notice that asks to send an answer again shows the question the answer was for: the number
/// sent again, plainly or as a reply to the notice, answers it.
#[tokio::test]
async fn a_number_sent_again_after_the_hub_gave_up_answers_its_question() {
    for reply in [false, true] {
        on_each(async |chat| {
            chat.say("1", "고쳐줘", None).await;
            chat.quiet();
            chat.engine.cut.store(true, Ordering::SeqCst);
            chat.say("2", "2", None).await;
            assert!(chat.goals().await.is_empty(), "{}", chat.platform);

            let later = chrono::Utc::now() + chrono::Duration::hours(25);
            assert!(take_due(&chat.pool, later).await.unwrap().is_empty());
            let shown = chat.asking().await;
            assert_eq!(shown.len(), 2, "the notice shows it: {}", chat.platform);
            let notice = reply.then_some(shown[1].as_str());
            chat.say("3", "2", notice).await;
            assert_eq!(chat.goals().await, [target("other", "host-a")]);
            assert_eq!(open_questions(&chat.pool, "project").await, 0);
        })
        .await;
    }
}

/// A question an older hub posted is linked to its message once, and a reply answers it.
#[tokio::test]
async fn a_question_an_older_hub_posted_takes_a_reply() {
    on_each(async |chat| {
        chat.say("1", "고쳐줘", None).await;
        chat.quiet();
        sqlx::query("DELETE FROM chat_posts")
            .execute(&chat.pool)
            .await
            .unwrap();
        assert_eq!(questions::link_older_posts(&chat.pool).await.unwrap(), 1);
        assert_eq!(questions::link_older_posts(&chat.pool).await.unwrap(), 0);
        let question = chat.asking().await.remove(0);
        chat.say("2", "2", Some(&question)).await;
        assert_eq!(chat.goals().await, [target("other", "host-a")]);
    })
    .await;
}
