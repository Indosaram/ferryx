//! Which question an owner message answers after other posts, over the real send functions of
//! Telegram, Discord and Slack.
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use sqlx::SqlitePool;

use ferryx_hub_engine::chat::adapter::adapter_for;
use ferryx_hub_engine::chat::owner_turn::*;
use ferryx_hub_engine::chat::posts;
use ferryx_hub_engine::chat::submitting_engine::Submitting;
use ferryx_hub_engine::supervisor::app_work::{OwnerChannel, TurnOrigin};
use ferryx_hub_engine::supervisor::bind_project_host;
use ferryx_hub_engine::supervisor::obligations::{
    self, take_due, Obligation, ObligationNotifier as _, OwnerChatNotifier, Resume,
};
use ferryx_hub_engine::supervisor::system_work::tests::{
    goal_targets, open_questions, two_host_pool,
};
use ferryx_hub_engine::supervisor::{owner_commands, questions};

/// The owner's direct chat of one messenger, answered by [`Submitting`].
struct Chat {
    pool: SqlitePool,
    platform: &'static str,
    id: String,
    engine: Arc<Submitting>,
}

impl Chat {
    fn threaded(&self) -> bool {
        self.platform == ferryx_hub_engine::chat::slack::PLATFORM
    }

    /// From here on the model calls no work tool.
    fn quiet(&self) {
        self.engine.quiet.store(true, Ordering::SeqCst);
    }

    /// The owner writes `text`, as a reply to `reply_to` when given. A Slack reply is a message in
    /// the thread below it.
    async fn say(&self, message_id: &str, text: &str, reply_to: Option<&str>) {
        let chat = self.id.as_str();
        let thread = reply_to.filter(|_| self.threaded());
        let key = if self.threaded() {
            let place = thread.unwrap_or("dm");
            format!("{}:T1:UBOT:{chat}:{place}", self.platform)
        } else {
            format!("{}:{chat}", self.platform)
        };
        let channel = OwnerChannel {
            channel_key: key.clone().into(),
            adapter: self.platform.parse().unwrap(),
            owner_authored: true,
        };
        let adapter = adapter_for(self.platform).unwrap();
        let session = adapter.bound_session(chat, thread.map(str::to_owned), "UOWNER");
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
        let command = message.command(&request, Some(&*self.engine)).await;
        if command.is_none() {
            message.answer(&request, &*self.engine, None).await;
        }
    }

    /// Something else than an owner turn posts `text`, as a cron run delivers its output.
    async fn deliver(&self, text: &str) {
        let bot = ferryx_hub_engine::running_bot::BotScope::open(Default::default(), None);
        let posted = bot.scope(async {
            posts::install_pool(self.pool.clone());
            let adapter = adapter_for(self.platform).unwrap();
            adapter.deliver(&self.id, None, text).await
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
        .bind(&self.id)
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
    ferryx_hub_engine::running_bot::spawn(async move { axum::serve(listener, app).await });
    base
}

/// Runs `flow` in each messenger on a hub of its own: `ferryx` is on host-a and host-b, `other` on
/// host-a.
async fn on_each(flow: impl AsyncFn(&Chat)) {
    use ferryx_hub_engine::chat::{discord, slack, telegram};
    // The post rate of a chat is counted across the tests of this process.
    static CHATS: AtomicU64 = AtomicU64::new(4242);
    for platform in [telegram::PLATFORM, discord::PLATFORM, slack::PLATFORM] {
        let id = match platform {
            slack::PLATFORM => "D4242".to_owned(),
            _ => CHATS.fetch_add(1, Ordering::SeqCst).to_string(),
        };
        let pool = two_host_pool().await;
        let engine = Submitting::new(&pool);
        let chat = Chat {
            pool,
            platform,
            id,
            engine,
        };
        let (base, token) = (messenger_api().await, "123456:stub".to_owned());
        let flow = Box::pin(flow(&chat));
        match platform {
            telegram::PLATFORM => telegram::with_test_api(base, token, flow).await,
            discord::PLATFORM => discord::with_test_api(base, token, flow).await,
            _ => slack::with_test_api(base, token, flow).await,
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

/// A reply to a project question that was answered never picks the host its answer asked for, also
/// with words that are an option of the host question alone. A reply to the host question does.
#[tokio::test]
async fn a_reply_to_an_answered_question_never_answers_its_follow_up() {
    for reply in ["2", "other", "3", "host-b", "ok"] {
        on_each(async |chat| {
            let ferryx: String = sqlx::query_scalar(
                "SELECT project_id FROM supervisor_projects WHERE name = 'ferryx'",
            )
            .fetch_one(&chat.pool)
            .await
            .unwrap();
            bind_project_host(&chat.pool, &ferryx, "host-c", "/opt/ferryx/.git")
                .await
                .unwrap();
            chat.say("1", "고쳐줘", None).await;
            chat.quiet();
            chat.say("2", "1", None).await;
            assert_eq!(open_questions(&chat.pool, "host").await, 1);
            sqlx::query(
                "UPDATE supervisor_questions
                    SET recommended_index = 1, recommendation_reason = 'near'
                  WHERE missing = 'host'",
            )
            .execute(&chat.pool)
            .await
            .unwrap();

            let asking = chat.asking().await;
            chat.say("3", reply, Some(&asking[0])).await;
            assert!(chat.goals().await.is_empty(), "{} {reply}", chat.platform);
            assert_eq!(open_questions(&chat.pool, "host").await, 1);
            chat.say("4", "host-c", Some(&asking[1])).await;
            assert_eq!(chat.goals().await, [target("ferryx", "host-c")]);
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

/// "stop everything" and "resume" show the question before them again, so its number still answers
/// it.
#[tokio::test]
async fn a_number_after_a_stop_and_a_resume_answers_the_question_before_them() {
    on_each(async |chat| {
        chat.say("1", "고쳐줘", None).await;
        chat.quiet();
        chat.say("2", "stop everything", None).await;
        chat.say("3", "status", None).await;
        chat.say("4", "resume", None).await;
        assert!(chat.goals().await.is_empty(), "{}", chat.platform);
        chat.say("5", "2", None).await;
        let goals = chat.goals().await;
        assert_eq!(goals, [target("other", "host-a")], "{}", chat.platform);
    })
    .await;
}

impl Chat {
    /// The owner writes `text`, then "stop everything" once its turn is past its tool calls and
    /// `before` ran.
    async fn stop_during(&self, text: &str, before: impl std::future::Future<Output = ()>) {
        let held = Arc::new(tokio::sync::Notify::new());
        *self.engine.hold.lock().unwrap() = Some(held.clone());
        tokio::join!(self.say("2", text, None), async {
            held.notified().await;
            before.await;
            self.say("3", "stop everything", None).await;
        });
    }
}

/// "stop everything" while the turn of an answer is at work shows the question that turn answered,
/// open again, in place of the one it asked. After "resume" the same number answers it.
#[tokio::test]
async fn a_stop_shows_the_question_whose_answer_it_cut_off() {
    on_each(async |chat| {
        chat.say("1", "고쳐줘", None).await;
        chat.stop_during("1", async {
            assert_eq!(open_questions(&chat.pool, "host").await, 1);
        })
        .await;
        assert_eq!(open_questions(&chat.pool, "host").await, 0);
        assert_eq!(open_questions(&chat.pool, "project").await, 1);
        let shown = chat.asking().await;
        assert_eq!(shown.len(), 2, "the stop shows it: {}", chat.platform);

        chat.say("4", "resume", None).await;
        chat.quiet();
        chat.say("5", "1", None).await;
        assert_eq!(open_questions(&chat.pool, "host").await, 1);
        chat.say("6", "2", None).await;
        let goals = chat.goals().await;
        assert_eq!(goals, [target("ferryx", "host-b")], "{}", chat.platform);
    })
    .await;
}

/// A question below which something else was posted meanwhile is shown once by the stop that opens
/// it again, in the reply to that stop.
#[tokio::test]
async fn a_stop_shows_a_question_that_a_newer_post_hides_once() {
    on_each(async |chat| {
        chat.say("1", "고쳐줘", None).await;
        chat.stop_during("1", chat.deliver("All quiet.")).await;
        assert_eq!(open_questions(&chat.pool, "project").await, 1);
        assert_eq!(chat.asking().await.len(), 2, "{}", chat.platform);

        chat.quiet();
        chat.say("4", "resume", None).await;
        chat.say("5", "1", None).await;
        assert_eq!(open_questions(&chat.pool, "host").await, 1);
    })
    .await;
}

/// A pass that looks for hidden questions just before the reply to a stop is written leaves them to
/// that reply.
#[tokio::test]
async fn a_pass_before_the_reply_to_a_stop_posts_no_question_of_its_own() {
    on_each(async |chat| {
        chat.say("1", "고쳐줘", None).await;
        let stopped = chat.stop_during("1", chat.deliver("All quiet."));
        owner_commands::PASS_BEFORE_REPLY.scope((), stopped).await;
        assert_eq!(open_questions(&chat.pool, "project").await, 1);
        assert_eq!(chat.asking().await.len(), 2, "{}", chat.platform);
        obligations::show_reopened(&chat.pool).await;
        assert_eq!(chat.asking().await.len(), 2, "shown once");
    })
    .await;
}

/// A stopped turn that is settled only after "stop everything" and "resume" were answered shows the
/// question it gives back below them, once, and the same number answers it.
#[tokio::test]
async fn a_turn_settled_after_a_resume_shows_its_question_again() {
    on_each(async |chat| {
        chat.say("1", "고쳐줘", None).await;
        let held = Arc::new(tokio::sync::Notify::new());
        let ending = Arc::new(tokio::sync::Notify::new());
        *chat.engine.hold.lock().unwrap() = Some(held.clone());
        *chat.engine.ending.lock().unwrap() = Some(ending.clone());
        tokio::join!(chat.say("2", "1", None), async {
            held.notified().await;
            for (id, text) in [("3", "stop everything"), ("4", "resume")] {
                let said = chat.say(id, text, None);
                owner_commands::SETTLE_WITHIN
                    .scope(Duration::ZERO, said)
                    .await;
            }
            assert_eq!(open_questions(&chat.pool, "project").await, 0);
            assert_eq!(chat.asking().await.len(), 1, "{}", chat.platform);
            ending.notify_one();
        });
        assert_eq!(open_questions(&chat.pool, "project").await, 1);
        assert_eq!(chat.asking().await.len(), 2, "{}", chat.platform);
        obligations::show_reopened(&chat.pool).await;
        assert_eq!(chat.asking().await.len(), 2, "shown once");

        chat.quiet();
        chat.say("5", "1", None).await;
        assert_eq!(open_questions(&chat.pool, "host").await, 1);
        chat.say("6", "2", None).await;
        let goals = chat.goals().await;
        assert_eq!(goals, [target("ferryx", "host-b")], "{}", chat.platform);
    })
    .await;
}

/// The hub's line that it is still thinking hides no question, also when its send has no known
/// outcome.
#[tokio::test]
async fn a_holding_line_hides_no_question_from_a_stop() {
    for uncertain in [false, true] {
        on_each(async |chat| {
            chat.say("1", "고쳐줘", None).await;
            chat.quiet();
            chat.stop_during("2", async {
                let request: Obligation = sqlx::query_as(
                    "SELECT * FROM owner_answer_obligations ORDER BY id DESC LIMIT 1",
                )
                .fetch_one(&chat.pool)
                .await
                .unwrap();
                let notifier = OwnerChatNotifier(chat.pool.clone());
                assert!(notifier.send_holding(&request, "thinking").await.unwrap());
                if uncertain {
                    sqlx::query(
                        "UPDATE chat_outbox
                            SET send_uncertain_at = delivered_at, delivered_at = NULL
                          WHERE text = 'thinking'",
                    )
                    .execute(&chat.pool)
                    .await
                    .unwrap();
                }
            })
            .await;
            assert_eq!(chat.asking().await.len(), 2, "{}", chat.platform);
            chat.say("4", "resume", None).await;
            chat.say("5", "2", None).await;
            let goals = chat.goals().await;
            assert_eq!(goals, [target("other", "host-a")], "{}", chat.platform);
        })
        .await;
    }
}

/// A message whose send had no known outcome, found in the chat after a question was posted, was
/// sent before that question and does not hide it.
#[tokio::test]
async fn a_message_found_late_counts_from_when_it_was_sent() {
    on_each(async |chat| {
        let adapter = adapter_for(chat.platform).unwrap();
        let session = adapter.bound_session(&chat.id, None, "UOWNER");
        let sent = chrono::Utc::now().to_rfc3339();
        sqlx::query(
            "INSERT INTO chat_outbox(session_key, platform, text, created_at, send_uncertain_at)
             VALUES(?, ?, 'report', ?, ?)",
        )
        .bind(session.storage_key())
        .bind(chat.platform)
        .bind(&sent)
        .bind(&sent)
        .execute(&chat.pool)
        .await
        .unwrap();
        chat.say("1", "고쳐줘", None).await;
        chat.quiet();
        sqlx::query(
            "UPDATE chat_outbox SET delivered_at = ?, posted_channel = ?, posted_ts = 'found'
              WHERE text = 'report'",
        )
        .bind(chrono::Utc::now().to_rfc3339())
        .bind(&chat.id)
        .execute(&chat.pool)
        .await
        .unwrap();
        chat.say("2", "2", None).await;
        let goals = chat.goals().await;
        assert_eq!(goals, [target("other", "host-a")], "{}", chat.platform);
    })
    .await;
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
