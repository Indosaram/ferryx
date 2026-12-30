//! Waiting for the reply of a message a surface submitted and shows or speaks itself (live
//! voice, Discord voice, the app composer).
//!
//! A steered message shares the running turn, so several messages of one surface can get the
//! same reply. The first one waiting for a turn's reply at a place takes it; the others answer
//! `None`, so the reply is shown or spoken once.

use std::collections::HashSet;
use std::sync::{LazyLock, Mutex, PoisonError};
use std::time::Duration;

use tokio::sync::broadcast;

use super::messages::{
    Accepted, Message, MessageError, MessageEvent, Messages, Origin, MESSAGE_UNKNOWN,
};

/// A settled message without a delivery (a steer whose outcome is unknown) is still noticed.
const RECHECK: Duration = Duration::from_secs(2);

/// The turns (leading request id) and places somebody is waiting for.
static WAITING: LazyLock<Mutex<HashSet<(String, String)>>> = LazyLock::new(Mutex::default);

struct Claim((String, String));

impl Claim {
    fn take(turn: &str, place: String) -> Option<Self> {
        let key = (turn.to_owned(), place);
        WAITING
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(key.clone())
            .then(|| Self(key))
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        WAITING
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.0);
    }
}

/// The settled message `accepted`, or `None` when an earlier message of `origin`'s place already
/// waits for the reply of the same turn. `results` is subscribed before the message was submitted.
pub async fn reply(
    messages: &Messages,
    mut results: broadcast::Receiver<MessageEvent>,
    accepted: &Accepted,
    origin: &Origin,
) -> Result<Option<Message>, MessageError> {
    let turn = accepted.joined.as_deref().unwrap_or(&accepted.request_id);
    let Some(_claim) = Claim::take(turn, origin.address()) else {
        return Ok(None);
    };
    loop {
        let message = messages
            .message(&accepted.request_id)
            .await?
            .ok_or_else(|| {
                MessageError::new(
                    MESSAGE_UNKNOWN,
                    format!("message {} is gone", accepted.request_id),
                )
            })?;
        if message.state.is_final() {
            return Ok(Some(message));
        }
        // Any delivery, a missed one or the timer: read the message again.
        tokio::select! {
            _ = results.recv() => {}
            () = tokio::time::sleep(RECHECK) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::supervisor::core_tools::Registry;
    use crate::supervisor::messages::{Place, Reply, SenderIn, SessionDefaults, Submission};
    use crate::supervisor::pane_host::tests::{launcher, FakeHost, TempDir};
    use crate::supervisor::pane_host::TurnOutcome;
    use crate::supervisor::pane_session::{PaneSessions, SessionChoice};
    use crate::supervisor::pane_tools::{install, PaneTools, PaneWorkTools};
    use crate::supervisor::transcript::{converse, Converse, ConverseInput, Flights, RouteAppTurn};
    use crate::supervisor::work_router::{WorkScopeKind, WorkToolRouter};
    use crate::supervisor::{ensure_identity, ChannelProvider, SupervisorRuntime};

    const OWNER: &str = "desktop:owner";

    struct Hub {
        pool: sqlx::SqlitePool,
        messages: Arc<Messages>,
        host: Arc<FakeHost>,
        _dir: TempDir,
    }

    async fn hub() -> Hub {
        let pool = crate::storage::memory().await.unwrap();
        ensure_identity(&pool, OWNER).await.unwrap();
        let dir = TempDir::new("spoken");
        let host = Arc::new(FakeHost::default());
        let runtime = SupervisorRuntime::new();
        let registry: &'static Registry = Box::leak(Box::default());
        let mut router = WorkToolRouter::default();
        router.register(
            WorkScopeKind::PaneSession,
            Arc::new(PaneWorkTools::new(pool.clone(), Arc::clone(&runtime))),
        );
        registry.install(Arc::new(router));
        let tools = PaneTools::new(
            pool.clone(),
            Arc::clone(&runtime),
            registry,
            dir.0.join("tools"),
        );
        let (tools, _) = install(tools).await.unwrap();
        let sessions = PaneSessions::new(
            pool.clone(),
            runtime,
            Arc::new(launcher(&pool, &dir, Arc::clone(&host))),
            tools,
            dir.0.clone(),
            "owner".to_owned(),
        );
        let messages = Arc::new(Messages::new(
            pool.clone(),
            Arc::new(sessions),
            None,
            SessionDefaults {
                cwd: dir.0.to_string_lossy().into_owned(),
                choice: SessionChoice::agent("maho"),
            },
        ));
        Hub {
            pool,
            messages,
            host,
            _dir: dir,
        }
    }

    fn said(request_id: &str, text: &str) -> Submission {
        Submission {
            request_id: request_id.to_owned(),
            sender: SenderIn::Person(OWNER.to_owned()),
            origin: Origin {
                surface: ChannelProvider::DESKTOP,
                place: Place::Private,
                reply: Reply::App {
                    client: "voice".to_owned(),
                },
            },
            text: text.to_owned(),
            session: None,
            cwd: None,
            title: None,
        }
    }

    fn finished(text: &str) -> TurnOutcome {
        TurnOutcome::Finished {
            text: text.to_owned(),
            truncated: false,
            usage: None,
        }
    }

    /// Speech during a running turn is typed into it without an interrupt (C1-09): the turn is
    /// shared, its answer is read by the newest steered message and spoken once.
    #[tokio::test]
    async fn speech_during_a_turn_is_steered_and_its_reply_is_spoken_once() {
        let hub = hub().await;
        let first = said("voice:1", "run the tests");
        let origin = first.origin.clone();
        let results = hub.messages.subscribe();
        let first = hub.messages.steer(first).await.unwrap();
        hub.messages.tick().await.unwrap();

        // The call drops: the waiter goes, the turn does not.
        let dropped = {
            let mut waiting = Box::pin(reply(&hub.messages, results, &first, &origin));
            tokio::select! {
                biased;
                _ = &mut waiting => panic!("the turn has not ended"),
                () = tokio::task::yield_now() => {}
            }
            drop(waiting);
            hub.messages.message("voice:1").await.unwrap().unwrap()
        };
        assert!(!dropped.state.is_final());

        let results = hub.messages.subscribe();
        let second = hub
            .messages
            .steer(said("voice:2", "and lint"))
            .await
            .unwrap();
        assert_eq!(second.joined.as_deref(), Some("voice:1"));
        let later = hub.messages.subscribe();
        let third = hub
            .messages
            .steer(said("voice:3", "quickly"))
            .await
            .unwrap();
        assert!(
            hub.host.state().interrupts.is_empty(),
            "a steer never interrupts"
        );
        assert_eq!(hub.host.state().steered.len(), 2);
        hub.host.set_result("voice:3", finished("All green."));
        let running = tokio::spawn(Arc::clone(&hub.messages).run());
        let (spoken, again) = tokio::join!(
            reply(&hub.messages, results, &second, &origin),
            reply(&hub.messages, later, &third, &origin),
        );
        running.abort();
        assert_eq!(
            spoken.unwrap().unwrap().reply.as_deref(),
            Some("All green.")
        );
        assert!(again.unwrap().is_none(), "one reply is spoken once");
    }

    #[tokio::test]
    async fn an_app_message_is_answered_with_the_turn_result() {
        let hub = hub().await;
        hub.host
            .state()
            .results
            .insert("app-1".to_owned(), finished("All green."));
        let running = tokio::spawn(Arc::clone(&hub.messages).run());
        let input = ConverseInput {
            text: "is the build green?".to_owned(),
            mentions: Vec::new(),
            request_id: "app-1".to_owned(),
            question_id: None,
        };
        let engine = RouteAppTurn {
            messages: Arc::clone(&hub.messages),
            pool: hub.pool.clone(),
            input: input.clone(),
            adapter: ChannelProvider::DESKTOP,
        };
        let flights = Flights::default();
        let done = converse(
            &Converse {
                pool: &hub.pool,
                engine: &engine,
                adapter: ChannelProvider::DESKTOP,
                rules: None,
                flights: &flights,
                now: &|| 7_i64,
                changed: &|| {},
                learning: None,
            },
            &input,
        )
        .await
        .unwrap();
        running.abort();
        assert_eq!(done["reply"]["text"], "All green.", "{done}");
    }

    /// b-m1: the holder's converse future is dropped while its turn runs (a standby's handover
    /// gate ended the forwarded converse and dropped its connection). The turn goes on, so no
    /// "did not finish, send again" line is written; the same request id collects the one reply.
    /// On the old code the drop wrote that line under `failed:<id>` while the turn still ran.
    #[tokio::test]
    async fn a_dropped_wait_on_a_running_turn_writes_no_failure_line() {
        let hub = hub().await;
        let (typed_tx, mut typed) = tokio::sync::mpsc::unbounded_channel();
        hub.host.state().scripted = Some(Arc::new(move |_: &str| {
            let _ = typed_tx.send(());
            None
        }));
        let running = tokio::spawn(Arc::clone(&hub.messages).run());
        let input = ConverseInput {
            text: "is the build green?".to_owned(),
            mentions: Vec::new(),
            request_id: "app-d1".to_owned(),
            question_id: None,
        };
        let engine = RouteAppTurn {
            messages: Arc::clone(&hub.messages),
            pool: hub.pool.clone(),
            input: input.clone(),
            adapter: ChannelProvider::DESKTOP,
        };
        let flights = Flights::default();
        let ctx = Converse {
            pool: &hub.pool,
            engine: &engine,
            adapter: ChannelProvider::DESKTOP,
            rules: None,
            flights: &flights,
            now: &|| 7_i64,
            changed: &|| {},
            learning: None,
        };
        let bound = std::time::Duration::from_secs(10);

        {
            let asking = converse(&ctx, &input);
            tokio::pin!(asking);
            tokio::time::timeout(bound, async {
                tokio::select! {
                    biased;
                    answer = &mut asking => panic!("answered before its turn ended: {answer:?}"),
                    Some(()) = typed.recv() => {}
                }
            })
            .await
            .expect("the message is typed into the supervisor's pane");
        }
        flights.settle().await;
        let marked: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM supervisor_app_transcript WHERE request_id = 'failed:app-d1'",
        )
        .fetch_one(&hub.pool)
        .await
        .unwrap();
        assert_eq!(marked, 0, "the turn still runs: nothing failed");

        hub.host.set_result("app-d1", finished("All green."));
        let again = tokio::time::timeout(bound, converse(&ctx, &input))
            .await
            .expect("the same request id collects the reply")
            .unwrap();
        running.abort();
        assert_eq!(again["reply"]["text"], "All green.", "{again}");
        assert_eq!(hub.host.state().handed.len(), 1, "typed once");
    }

    /// D-1: a daemon handover ends the app's wait for the reply at once, not the turn. The
    /// answer is typed and leaves no failure in the transcript; asked again with the same
    /// request id, the caller gets the reply of the one turn, never a second one.
    #[tokio::test]
    async fn a_handover_ends_the_reply_wait_and_the_same_request_id_gets_the_one_reply() {
        use crate::supervisor::transcript::REPLY_HANDED_OVER;
        let hub = hub().await;
        let (typed_tx, mut typed) = tokio::sync::mpsc::unbounded_channel();
        hub.host.state().scripted = Some(Arc::new(move |_: &str| {
            let _ = typed_tx.send(());
            None
        }));
        let running = tokio::spawn(Arc::clone(&hub.messages).run());
        let input = ConverseInput {
            text: "is the build green?".to_owned(),
            mentions: Vec::new(),
            request_id: "app-h1".to_owned(),
            question_id: None,
        };
        let engine = RouteAppTurn {
            messages: Arc::clone(&hub.messages),
            pool: hub.pool.clone(),
            input: input.clone(),
            adapter: ChannelProvider::DESKTOP,
        };
        let flights = Flights::default();
        let ctx = Converse {
            pool: &hub.pool,
            engine: &engine,
            adapter: ChannelProvider::DESKTOP,
            rules: None,
            flights: &flights,
            now: &|| 7_i64,
            changed: &|| {},
            learning: None,
        };
        let bound = std::time::Duration::from_secs(10);

        let asking = converse(&ctx, &input);
        tokio::pin!(asking);
        tokio::time::timeout(bound, async {
            tokio::select! {
                biased;
                answer = &mut asking => panic!("answered before its turn ended: {answer:?}"),
                Some(()) = typed.recv() => {}
            }
        })
        .await
        .expect("the message is typed into the supervisor's pane");

        flights.release_for_handover(true);
        let ended = tokio::time::timeout(bound, &mut asking)
            .await
            .expect("a handover ends the wait without waiting for the turn");
        let failure = ended.expect_err("the turn has not answered yet");
        assert_eq!(failure.code, REPLY_HANDED_OVER, "{failure:?}");
        flights.settle().await;
        let marked: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM supervisor_app_transcript WHERE request_id = 'failed:app-h1'",
        )
        .fetch_one(&hub.pool)
        .await
        .unwrap();
        assert_eq!(marked, 0, "an ended wait is not a failed request");

        // The handover aborted (or the caller reached the successor): the turn went on.
        flights.release_for_handover(false);
        hub.host.set_result("app-h1", finished("All green."));
        let again = tokio::time::timeout(bound, converse(&ctx, &input))
            .await
            .expect("the same request id collects the reply")
            .unwrap();
        running.abort();
        assert_eq!(again["reply"]["text"], "All green.", "{again}");
        assert_eq!(
            hub.host.state().handed.len(),
            1,
            "the message was typed once: no second turn"
        );
    }
}
