use super::*;

#[tokio::test]
async fn a_cron_briefing_rides_on_one_successful_supervisor_turn_and_is_marked() {
    let (pool, _, _) = owner_pool().await;
    let config = slack_config(false);
    let fake = FakeConversation::new(&pool, false, "Thanks.");
    let conversation: Arc<dyn Conversation> = fake.clone();
    let event = |ts: &str| {
        admit(
            &config,
            &dm("UOWNER", "D6", ts, "how did it go?"),
            "UBOT",
            false,
        )
        .unwrap()
    };
    let first = event("7701.000001");
    let storage_key = first.key.storage_key();
    let (base, _calls) = serve_scripted("UBOT", Vec::new()).await;
    with_test_api(base, "xoxb-test".into(), async {
        TEST_CONVERSATION
            .scope(conversation, async {
                // The first turn creates the session the cron delivery is mirrored into.
                assert!(handle(&config, &pool, first).await);
                assert!(crate::mirror::mirror_to_session(
                    &pool,
                    &storage_key,
                    "assistant",
                    "Nightly build: green",
                    Some("cron:nightly"),
                )
                .await
                .unwrap());
                // A failed turn does not consume it.
                fake.fail.store(true, Ordering::SeqCst);
                assert!(handle(&config, &pool, event("7701.000002")).await);
                fake.fail.store(false, Ordering::SeqCst);
                assert!(handle(&config, &pool, event("7701.000003")).await);
                assert!(handle(&config, &pool, event("7701.000004")).await);
            })
            .await
    })
    .await;
    let messages = fake.messages();
    assert_eq!(messages.len(), 4);
    assert!(!messages[0].contains("Nightly build"));
    assert!(
        messages[1].contains("Nightly build: green"),
        "{}",
        messages[1]
    );
    assert!(
        messages[2].contains("Nightly build: green"),
        "retried after the failure"
    );
    assert!(!messages[3].contains("Nightly build"), "injected once");
    let pending = crate::mirror::peek_pending_cron_briefings(&pool, &storage_key)
        .await
        .unwrap();
    assert_eq!(pending, None, "marked injected after the successful turn");
}

/// A turn whose conversation failed still answers the owner in its own thread, and that
/// failure reply closes the obligation: a failed turn is an answered message, not a silent
/// one.
#[tokio::test]
async fn a_failed_turn_posts_its_failure_in_the_same_thread() {
    let (pool, _, _) = owner_pool().await;
    let config = slack_config(false);
    let fake = FakeConversation::new(&pool, false, "never posted");
    fake.fail.store(true, Ordering::SeqCst);
    let conversation: Arc<dyn Conversation> = fake.clone();
    let admitted = admit(
        &config,
        &mention("UOWNER", "CFAIL", "7951.000001", WORK),
        "UBOT",
        false,
    )
    .expect("the owner DM is admitted");
    let source_message_id = format!("{}/{}", admitted.channel, admitted.message_ts);
    let (base, calls) = serve_scripted("UBOT", Vec::new()).await;
    with_test_api(base, "xoxb-test".into(), async {
        TEST_CONVERSATION
            .scope(conversation, async {
                try_handle(&config, &pool, &admitted, WORK, None, fake.as_ref()).await
            })
            .await
    })
    .await
    .expect("supervised");
    let replies = posted(&calls);
    assert_eq!(replies.len(), 1, "{replies:?}");
    assert_eq!(replies[0]["channel"], "CFAIL");
    assert_eq!(
        replies[0]["thread_ts"], "7951.000001",
        "the failure lands in the owner's own thread"
    );
    assert!(
        replies[0]["text"]
            .as_str()
            .unwrap_or("")
            .contains("\u{26a0}\u{fe0f}"),
        "{replies:?}"
    );
    let (answered_at, delivery_state): (Option<String>, String) = sqlx::query_as(
        "SELECT answered_at, delivery_state FROM owner_answer_obligations
             WHERE adapter = 'slack' AND source_message_id = ?",
    )
    .bind(&source_message_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(answered_at.is_none(), "a failure is not an answer");
    assert_ne!(delivery_state, "delivered");
}

/// A supervised failure is the supervisor's own answer, so it never queues the legacy
/// `owner_reply_failed` resume event: that would answer the same message twice.
#[tokio::test]
async fn no_owner_reply_failed_event_for_a_supervised_message() {
    let (pool, _, _) = owner_pool().await;
    let config = slack_config(false);
    let fake = FakeConversation::new(&pool, false, "never posted");
    fake.fail.store(true, Ordering::SeqCst);
    let conversation: Arc<dyn Conversation> = fake.clone();
    let admitted = admit(
        &config,
        &dm("UOWNER", "DFAIL2", "7961.000001", WORK),
        "UBOT",
        false,
    )
    .expect("the owner DM is admitted");
    let (base, _calls) = serve_scripted("UBOT", Vec::new()).await;
    with_test_api(base, "xoxb-test".into(), async {
        TEST_CONVERSATION
            .scope(conversation, async {
                try_handle(&config, &pool, &admitted, WORK, None, fake.as_ref()).await
            })
            .await
    })
    .await
    .expect("supervised");
    let queued: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM lane_events WHERE kind='owner_reply_failed'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(queued, 0, "the supervised turn answers the failure itself");
}

#[tokio::test]
async fn omo_stop_interrupts_a_supervisor_turn_and_posts_no_reply() {
    let (pool, _, _) = owner_pool().await;
    let config = slack_config(false);
    let started = Arc::new(tokio::sync::Notify::new());
    let fake = FakeConversation::blocking(&pool, started.clone());
    let admitted = admit(
        &config,
        &dm("UOWNER", "D7", "7801.000001", WORK),
        "UBOT",
        false,
    )
    .unwrap();
    let storage_key = admitted.key.storage_key();
    let (base, calls) = serve_scripted("UBOT", Vec::new()).await;
    let (shown, stopped) = with_test_api(base, "xoxb-test".into(), async {
        tokio::join!(
            try_handle(&config, &pool, &admitted, WORK, None, fake.as_ref()),
            async {
                started.notified().await;
                crate::chat::turns::stop(&storage_key)
            }
        )
    })
    .await;
    assert!(stopped, "the supervisor turn was registered for /omo-stop");
    assert_eq!(shown.as_deref(), Some(""), "handled, nothing shown");
    assert!(!crate::chat::turns::is_active(&storage_key));
    assert!(posted(&calls).is_empty(), "{:?}", calls.lock().unwrap());
    assert_eq!(goals(&pool).await, 0);
}

/// Whether a post is the engine-unavailable notice, followed by when the hub tries again.
fn is_unavailable_notice(post: &Value) -> bool {
    post["text"]
        .as_str()
        .is_some_and(|text| text.starts_with(ENGINE_UNAVAILABLE_NOTICE))
}

#[tokio::test]
async fn without_an_engine_the_owner_gets_the_notice_on_every_hub_and_a_stranger_keeps_omo() {
    let (pool, _, _) = owner_pool().await;
    let config = slack_config(false);
    let owner = |ts: &str| {
        let message = dm("UOWNER", "D8", ts, WORK);
        admit(&config, &message, "UBOT", false).unwrap()
    };
    let (base, calls) = serve_scripted("UBOT", Vec::new()).await;
    let (fresh, upgraded) = with_test_api(base, "xoxb-test".into(), async {
        // A fresh hub: the owner's message is the supervisor's, so he gets the notice.
        let fresh = refuse_without_engine(&pool, &owner("7901.000001")).await;
        // An upgraded hub (legacy history) is the same: no legacy turn answers the owner.
        crate::supervisor::cutover::note_import(&pool)
            .await
            .unwrap();
        let upgraded = refuse_without_engine(&pool, &owner("7901.000003")).await;
        (fresh, upgraded)
    })
    .await;
    assert!(fresh && upgraded, "the owner always gets the notice");
    let posts = posted(&calls);
    assert_eq!(posts.len(), 2, "{posts:?}");
    assert!(posts.iter().all(is_unavailable_notice), "{posts:?}");
    assert_eq!(unanswered(&pool).await, 2, "a notice is not an answer");
    assert_eq!(goals(&pool).await, 0);
    let first: Vec<(String, String)> = sqlx::query_as(
        "SELECT role, content FROM messages WHERE session_key = ? ORDER BY sequence",
    )
    .bind(owner("7901.000001").key.storage_key())
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(first[0], ("user".to_owned(), WORK.to_owned()));
    assert_eq!(first[1].0, "assistant");

    // A stranger is never answered by the supervisor: their message keeps its omo turn.
    let stranger_config = slack_config(true);
    let stranger = admit(
        &stranger_config,
        &dm("USTRANGER", "D9", "7901.000002", WORK),
        "UBOT",
        false,
    )
    .unwrap();
    assert!(!refuse_without_engine(&pool, &stranger).await);
}

/// The owner's slash-command turn (`/omo-thread` with a starter, `/omo-steer`) has no Slack
/// event; it starts in his supervisor conversation and the core answers it.
#[tokio::test]
async fn an_owner_slash_turn_is_answered_by_the_core() {
    let (pool, _, _) = owner_pool().await;
    let fake: Arc<dyn Conversation> = FakeConversation::new(&pool, false, "the core's answer");
    let key = crate::chat::session::SessionKey::new(
        "slack",
        Some("T1"),
        "C-slash",
        Some("8101.000001"),
        "UOWNER",
    );
    let turn = crate::chat::slack_turn::run_dashboard_turn(&pool, key, WORK.into());
    let answer = TEST_CONVERSATION.scope(fake, turn).await;
    assert_eq!(answer, "the core's answer");
}

/// An installation set up before the hub knew its Slack owner has a `local:<account>` owner
/// identity, which no Slack message matches. Once setup or the next hub start moved it to the
/// Slack owner, the owner's DM is his supervisor's turn; while the Slack team or owner is
/// unknown nothing moves and the DM still gets the setup notice. Slack is a scripted stand-in.
#[tokio::test]
async fn a_local_owner_identity_takes_the_owner_dm_once_it_moved_to_the_slack_owner() {
    let config = slack_config(false);
    for (team, user, channel, moves) in [
        (None, Some("UOWNER"), "D-local-1", false),
        (Some("T1"), None, "D-local-2", false),
        (Some("T1"), Some("UOWNER"), "D-local-3", true),
    ] {
        let (pool, supervisor_id, _) = owner_pool_of("local:tester").await;
        let moved = crate::supervisor::rekey_local_owner(&pool, team, user)
            .await
            .unwrap();
        assert_eq!(moved.is_some(), moves, "{channel}");
        if let Some(identity) = &moved {
            assert_eq!(identity.supervisor_id, supervisor_id);
            assert_eq!(identity.owner_principal, OWNER);
        }
        let fake = FakeConversation::new(&pool, false, "Thanks.");
        let conversation: Arc<dyn Conversation> = fake.clone();
        let admitted = admit(
            &config,
            &dm("UOWNER", channel, "8201.000001", "how did it go?"),
            "UBOT",
            false,
        )
        .expect("the owner DM is admitted");
        let (base, calls) = serve_scripted("UBOT", Vec::new()).await;
        let turn = handle(&config, &pool, admitted);
        let handled = with_test_api(base, "xoxb-test".into(), async {
            TEST_CONVERSATION.scope(conversation, turn).await
        })
        .await;
        assert!(handled, "{channel}");
        let posts = posted(&calls);
        if moves {
            assert_eq!(fake.turns(), 1, "the supervisor takes the owner's DM");
            assert!(
                posts
                    .iter()
                    .all(|post| post["text"] != OWNER_NOT_SET_UP_NOTICE),
                "{posts:?}"
            );
        } else {
            assert_eq!(fake.turns(), 0, "{channel}");
            assert_eq!(posts.len(), 1, "only the setup notice: {posts:?}");
            assert_eq!(posts[0]["text"], OWNER_NOT_SET_UP_NOTICE, "{channel}");
        }
    }
}

#[tokio::test]
async fn a_hub_without_a_running_core_refuses_the_owner_with_the_notice() {
    let (pool, _, _) = owner_pool().await;
    let config = slack_config(false);
    let owner = admit(
        &config,
        &dm("UOWNER", "D10", "8001.000001", WORK),
        "UBOT",
        false,
    )
    .unwrap();
    let (base, calls) = serve_scripted("UBOT", Vec::new()).await;
    let refused = with_test_api(
        base,
        "xoxb-test".into(),
        refuse_without_engine(&pool, &owner),
    )
    .await;
    assert!(
        refused,
        "a hub without a core refuses the owner with the notice"
    );
    let posts = posted(&calls);
    assert_eq!(posts.len(), 1, "{posts:?}");
    assert!(is_unavailable_notice(&posts[0]), "{posts:?}");
    assert_eq!(goals(&pool).await, 0);
}

/// Numbered question is recorded and rendered on Slack when project is ambiguous.
#[tokio::test]
async fn slack_numbered_question_recorded_and_rendered() {
    let (pool, _, _ferryx, _other) = multi_project_pool().await;
    let config = slack_config(false);
    let admitted = admit(
        &config,
        &dm("UOWNER", "D4", "7601.000001", "오타 고쳐줘"),
        "UBOT",
        false,
    )
    .unwrap();
    let fake = FakeConversation::new(&pool, true, "Which project?");
    let (base, _calls) = serve_scripted("UBOT", Vec::new()).await;
    let reply = with_test_api(base, "xoxb-test".into(), async {
        try_handle(
            &config,
            &pool,
            &admitted,
            "오타 고쳐줘",
            None,
            fake.as_ref(),
        )
        .await
    })
    .await
    .expect("supervised");

    assert_eq!(goals(&pool).await, 0);
    assert!(reply.contains("ferryx"), "{reply}");
    assert!(reply.contains("other"), "{reply}");
    assert!(reply.contains("1."), "{reply}");
    assert!(reply.contains("2."), "{reply}");

    let q: (String, String, Option<String>) = sqlx::query_as(
        "SELECT question_id, missing, question_message_ts FROM supervisor_questions WHERE owner_principal = ? AND status = 'open'",
    )
    .bind(OWNER)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(q.1, "project");
    assert!(q.2.is_some(), "question_message_ts must be stored");
}

/// Reply referencing the question message re-submits the stored draft and admits the goal.
#[tokio::test]
async fn slack_reply_reference_re_submits_the_draft() {
    let (pool, _, _ferryx, _other) = multi_project_pool().await;
    let config = slack_config(false);

    // Turn 1: Ask question
    let admitted = admit(
        &config,
        &dm("UOWNER", "D5", "7701.000001", "오타 고쳐줘"),
        "UBOT",
        false,
    )
    .unwrap();
    let fake1 = FakeConversation::new(&pool, true, "Pick one");
    let (base, _calls) = serve_scripted("UBOT", Vec::new()).await;
    with_test_api(base.clone(), "xoxb-test".into(), async {
        try_handle(
            &config,
            &pool,
            &admitted,
            "오타 고쳐줘",
            None,
            fake1.as_ref(),
        )
        .await
    })
    .await;

    let q_ts: String = sqlx::query_scalar(
        "SELECT question_message_ts FROM supervisor_questions WHERE owner_principal = ? AND status = 'open'",
    )
    .bind(OWNER)
    .fetch_one(&pool)
    .await
    .unwrap();

    // Turn 2: Reply referencing q_ts with option "1"
    let reply_event = thread_message("UOWNER", "D5", "7701.000002", &q_ts, "1");
    let admitted_reply = admit(&config, &reply_event, "UBOT", true).unwrap();
    let fake2 = FakeConversation::new(&pool, true, "Got it, starting.");
    with_test_api(base, "xoxb-test".into(), async {
        try_handle(&config, &pool, &admitted_reply, "1", None, fake2.as_ref()).await
    })
    .await
    .expect("supervised");

    assert_eq!(goals(&pool).await, 1);
    let q_status: String =
        sqlx::query_scalar("SELECT status FROM supervisor_questions WHERE owner_principal = ?")
            .bind(OWNER)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(q_status, "answered");
}

/// A bare number at the top level of the DM answers its open question, also when the model calls no
/// work tool; the same number in another DM answers nothing.
#[tokio::test]
async fn slack_top_level_number_answers_the_dms_question() {
    let (pool, _, ferryx, _) = multi_project_pool().await;
    let asking = FakeConversation::new(&pool, true, "Pick one");
    let quiet = FakeConversation::new(&pool, false, "Just a message");
    let (base, _) = serve_scripted("UBOT", Vec::new()).await;
    with_test_api(base, "xoxb-test".into(), async {
        let ask = dm("UOWNER", "D6", "7801.000001", "오타 고쳐줘");
        t21_turn(&pool, &asking, &ask).await;
        let elsewhere = dm("UOWNER", "D6B", "7801.000002", "1");
        t21_turn(&pool, &quiet, &elsewhere).await;
        assert_eq!(goals(&pool).await, 0);
        let answer = dm("UOWNER", "D6", "7801.000003", "1");
        t21_turn(&pool, &quiet, &answer).await;
    })
    .await;
    let projects: Vec<String> = sqlx::query_scalar("SELECT project_id FROM supervisor_goals")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(projects, [ferryx]);
}

/// A number in the thread of a question that picks none of its options is refused by nobody. Once
/// the question is done, a number below the supervisor's later words there is ordinary text, and
/// only an answer that names the question receives a one-line refusal.
#[tokio::test]
async fn slack_refuses_only_an_answer_to_a_done_question() {
    let (pool, _, _, _) = multi_project_pool().await;
    let config = slack_config(false);

    let admitted = admit(
        &config,
        &dm("UOWNER", "D7", "7901.000001", "오타 고쳐줘"),
        "UBOT",
        false,
    )
    .unwrap();
    let fake1 = FakeConversation::new(&pool, true, "Pick one");
    let (base, _) = serve_scripted("UBOT", Vec::new()).await;
    with_test_api(base.clone(), "xoxb-test".into(), async {
        try_handle(
            &config,
            &pool,
            &admitted,
            "오타 고쳐줘",
            None,
            fake1.as_ref(),
        )
        .await
    })
    .await;

    let (question_id, q_ts): (String, String) = sqlx::query_as(
        "SELECT question_id, question_message_ts FROM supervisor_questions WHERE status = 'open'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();

    // 1. "99" is no option: ordinary text while the question is open
    let invalid_reply = thread_message("UOWNER", "D7", "7901.000002", &q_ts, "99");
    let admitted_invalid = admit(&config, &invalid_reply, "UBOT", true).unwrap();
    let fake2 = FakeConversation::new(&pool, false, "There is no 99.");
    let reply = with_test_api(base.clone(), "xoxb-test".into(), async {
        try_handle(
            &config,
            &pool,
            &admitted_invalid,
            "99",
            None,
            fake2.as_ref(),
        )
        .await
    })
    .await
    .unwrap();
    assert!(!reply.contains("SUPERVISOR_QUESTION_INVALID"), "{reply}");
    assert_eq!(goals(&pool).await, 0);

    // 2. An option's name answers it once it names the question
    let answer = format!("{question_id} ferryx");
    let answer = answer.as_str();
    let valid_reply = thread_message("UOWNER", "D7", "7901.000003", &q_ts, answer);
    let admitted_valid = admit(&config, &valid_reply, "UBOT", true).unwrap();
    let fake3 = FakeConversation::new(&pool, true, "OK");
    with_test_api(base.clone(), "xoxb-test".into(), async {
        try_handle(
            &config,
            &pool,
            &admitted_valid,
            answer,
            None,
            fake3.as_ref(),
        )
        .await
    })
    .await;
    assert_eq!(goals(&pool).await, 1);

    // 3. A number below the question answers nothing: the receipt was posted there since
    let quiet = FakeConversation::new(&pool, false, "One of what?");
    let submits = FakeConversation::new(&pool, true, "Again");
    let (number, stale) = with_test_api(base, "xoxb-test".into(), async {
        let number = dm_in_thread("D7", &q_ts, "7901.000004", "1");
        let number = t21_turn(&pool, &quiet, &number).await;
        // 4. An answer that names the done question is stale
        let stale = format!("{question_id} 1");
        let stale = dm_in_thread("D7", &q_ts, "7901.000005", &stale);
        (number, t21_turn(&pool, &submits, &stale).await)
    })
    .await;
    assert!(!number.contains("SUPERVISOR_QUESTION_INVALID"), "{number}");
    assert!(stale.contains("SUPERVISOR_QUESTION_INVALID"), "{stale}");
    assert_eq!(goals(&pool).await, 1, "neither adds a second goal");
}

/// Makes `message` of the direct chat `channel` the one that shows every question asked so far.
async fn show_questions_as(pool: &SqlitePool, channel: &str, message: &str) {
    let asked: Vec<String> = sqlx::query_scalar(
        "UPDATE supervisor_questions SET question_message_ts = NULL RETURNING question_id",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    crate::chat::posts::store_shown(pool, "slack", channel, None, message, &asked).await;
}

/// With two open questions in one DM a number answers the newer one, and a reply below the older
/// one answers that.
#[tokio::test]
async fn slack_two_open_questions_are_answered_newest_first_or_by_reply() {
    use crate::supervisor::system_work::tests::open_questions;
    let (pool, _, ferryx, other) = multi_project_pool().await;
    let fake = FakeConversation::new(&pool, true, "Pick one");
    let (base, _) = serve_scripted("UBOT", Vec::new()).await;
    with_test_api(base, "xoxb-test".into(), async {
        let first = dm("UOWNER", "D8", "7951.000001", "오타 고쳐줘");
        t21_turn(&pool, &fake, &first).await;
        show_questions_as(&pool, "D8", "7951.000009").await;
        let second = dm("UOWNER", "D8", "7951.000002", "문서 고쳐줘");
        t21_turn(&pool, &fake, &second).await;
        assert_eq!(open_questions(&pool, "project").await, 2);

        let number = dm("UOWNER", "D8", "7951.000003", "1");
        t21_turn(&pool, &fake, &number).await;
        let older_open: String = sqlx::query_scalar(
            "SELECT question_message_ts FROM supervisor_questions WHERE status = 'open'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(older_open, "7951.000009");
        let reply = dm_in_thread("D8", "7951.000009", "7951.000010", "2");
        t21_turn(&pool, &fake, &reply).await;
    })
    .await;
    let projects: Vec<String> =
        sqlx::query_scalar("SELECT project_id FROM supervisor_goals ORDER BY rowid")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(projects, [ferryx, other]);
}

/// In the thread below a question a newer question was asked. A number there answers the newer one,
/// also when the model calls no work tool, and then neither a number nor an option's name answers
/// anything more; the older one still takes an answer that names it.
#[tokio::test]
async fn a_slack_thread_reply_answers_the_newest_question_of_the_thread() {
    use crate::supervisor::system_work::tests::open_questions;
    let (pool, _, ferryx, other) = multi_project_pool().await;
    let asking = FakeConversation::new(&pool, true, "Pick one");
    let quiet = FakeConversation::new(&pool, false, "Just a message");
    let (base, _) = serve_scripted("UBOT", Vec::new()).await;
    let root = "7985.000009";
    with_test_api(base, "xoxb-test".into(), async {
        let first = dm("UOWNER", "D27", "7985.000001", "오타 고쳐줘");
        t21_turn(&pool, &asking, &first).await;
        show_questions_as(&pool, "D27", root).await;
        let second = dm_in_thread("D27", root, "7985.000010", "문서도 고쳐줘");
        t21_turn(&pool, &asking, &second).await;
        assert_eq!(open_questions(&pool, "project").await, 2);

        let number = dm_in_thread("D27", root, "7985.000011", "2");
        t21_turn(&pool, &quiet, &number).await;
        let (older, message): (String, String) = sqlx::query_as(
            "SELECT question_id, question_message_ts FROM supervisor_questions
              WHERE status = 'open'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(message, root);
        for (ts, text) in [("7985.000012", "2"), ("7985.000013", "ferryx")] {
            let again = dm_in_thread("D27", root, ts, text);
            t21_turn(&pool, &quiet, &again).await;
            assert_eq!(goals(&pool).await, 1, "{text}");
        }
        let named = dm_in_thread("D27", root, "7985.000014", &format!("{older} ferryx"));
        t21_turn(&pool, &quiet, &named).await;
    })
    .await;
    let projects: Vec<String> =
        sqlx::query_scalar("SELECT project_id FROM supervisor_goals ORDER BY rowid")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(projects, [other, ferryx]);
}

/// In a real Slack thread the question is a reply, not the root, so the owner's answer
/// references the thread root. It still answers the thread's open question, with or without
/// the question id in front of the option.
#[tokio::test]
async fn a_thread_reply_with_the_question_id_answers_the_threads_question() {
    let (pool, _, _, _) = multi_project_pool().await;
    let config = slack_config(false);
    let (base, _) = serve_scripted("UBOT", Vec::new()).await;
    let root = "8101.000001";
    let ask = thread_message("UOWNER", "D10", "8101.000002", root, "오타 고쳐줘");
    let admitted = admit(&config, &ask, "UBOT", true).unwrap();
    let fake1 = FakeConversation::new(&pool, true, "Pick one");
    with_test_api(base.clone(), "xoxb-test".into(), async {
        try_handle(
            &config,
            &pool,
            &admitted,
            "오타 고쳐줘",
            None,
            fake1.as_ref(),
        )
        .await
    })
    .await;
    let (question_id, thread_id, question_ts): (String, String, Option<String>) = sqlx::query_as(
        "SELECT question_id, thread_id, question_message_ts FROM supervisor_questions WHERE status = 'open'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(thread_id, root);
    assert_ne!(
        question_ts.as_deref(),
        Some(root),
        "the question is a reply in the thread"
    );

    let answer = format!("{question_id} 2");
    let reply = thread_message("UOWNER", "D10", "8101.000003", root, &answer);
    let admitted_reply = admit(&config, &reply, "UBOT", true).unwrap();
    let fake2 = FakeConversation::new(&pool, true, "Starting.");
    let text = with_test_api(base, "xoxb-test".into(), async {
        try_handle(
            &config,
            &pool,
            &admitted_reply,
            &answer,
            None,
            fake2.as_ref(),
        )
        .await
    })
    .await
    .expect("supervised");

    assert_eq!(goals(&pool).await, 1, "{text}");
    assert!(!text.contains("No work was registered"), "{text}");
    let status: String =
        sqlx::query_scalar("SELECT status FROM supervisor_questions WHERE question_id = ?")
            .bind(&question_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(status, "answered");
}

/// Slack runs a cut-off turn again with the same message (`Resume::Slack`). One that stopped
/// after marking the question answered finishes that answer once, whether it replied to the
/// question message or in its thread and whether it submits or only asks for its status; another
/// message's answer to it stays refused.
#[tokio::test]
async fn a_slack_answer_cut_off_before_admission_is_finished_once() {
    for (channel, to_question, submits, reads) in [
        ("D12", true, true, false),
        ("D13", false, true, false),
        ("D14", true, false, true),
        ("D15", false, false, true),
        // The model calls no work tool at all.
        ("D16", true, false, false),
    ] {
        let (pool, _, _, _) = multi_project_pool().await;
        let config = slack_config(false);
        let (base, _) = serve_scripted("UBOT", Vec::new()).await;
        let root = "8301.000001";
        let turn = |ts: &'static str, thread: String, text: &'static str, submit: bool| {
            let event = thread_message("UOWNER", channel, ts, &thread, text);
            let admitted = admit(&config, &event, "UBOT", true).unwrap();
            let fake = FakeConversation {
                status: !submit && reads,
                ..Arc::into_inner(FakeConversation::new(&pool, submit, "Starting.")).unwrap()
            };
            let (base, pool, config) = (base.clone(), &pool, &config);
            async move {
                with_test_api(base, "xoxb-test".into(), async {
                    try_handle(config, pool, &admitted, text, None, &fake).await
                })
                .await
                .expect("supervised")
            }
        };
        turn("8301.000002", root.to_owned(), "오타 고쳐줘", true).await;
        let (question_id, question_ts): (String, String) = sqlx::query_as(
            "SELECT question_id, question_message_ts FROM supervisor_questions WHERE status = 'open'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        let thread = if to_question {
            question_ts
        } else {
            root.to_owned()
        };

        // The first run got as far as marking the question answered.
        let actor = ActorContext {
            principal: OWNER.into(),
            source_adapter: crate::chat::slack::PROVIDER,
            source_message_id: format!("{channel}/8301.000003"),
            source_body: "1".into(),
            original_body: None,
            channel_binding_id: None,
            choices: OwnerChoices::default(),
        };
        let answered =
            crate::supervisor::questions::answer_question(&pool, &actor, &question_id, "1")
                .await
                .unwrap()
                .expect("option 1 answers the question");
        assert_eq!(goals(&pool).await, 0);

        if to_question {
            let other = turn("8301.000004", thread.clone(), "2", true).await;
            assert!(other.contains("SUPERVISOR_QUESTION_INVALID"), "{other}");
            assert_eq!(goals(&pool).await, 0);
        }
        for _ in 0..2 {
            let text = turn("8301.000003", thread.clone(), "1", submits).await;
            assert!(!text.contains("SUPERVISOR_QUESTION_INVALID"), "{text}");
            assert_eq!(goals(&pool).await, 1, "{text}");
        }
        let project: String = sqlx::query_scalar("SELECT project_id FROM supervisor_goals")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(project, answered.selected);
    }
}

/// A question the turn asked and the model recommended an option for is not sent to the
/// owner: the recommendation is taken, the work registered, and the reply names the pick.
#[tokio::test]
async fn a_recommendation_in_the_asking_turn_registers_the_work_with_that_choice() {
    let (pool, _, _, _) = multi_project_pool().await;
    let config = slack_config(false);
    let (base, _) = serve_scripted("UBOT", Vec::new()).await;
    let admitted = admit(
        &config,
        &dm("UOWNER", "D11", "8201.000001", "오타 고쳐줘"),
        "UBOT",
        false,
    )
    .unwrap();
    let fake = Arc::new(FakeConversation {
        recommend: Some(2),
        ..Arc::into_inner(FakeConversation::new(&pool, true, "On it.")).unwrap()
    });
    let text = with_test_api(base, "xoxb-test".into(), async {
        try_handle(
            &config,
            &pool,
            &admitted,
            "오타 고쳐줘",
            None,
            fake.as_ref(),
        )
        .await
    })
    .await
    .expect("supervised");

    assert_eq!(goals(&pool).await, 1, "{text}");
    let (project, second): (String, String) = sqlx::query_as(
        "SELECT g.project_id, json_extract(q.options_json, '$[1].id')
         FROM supervisor_goals g, supervisor_questions q",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(project, second, "the work runs in the recommended option");
    assert!(text.contains("Picked the project 2. "), "{text}");
    assert!(!text.contains("Not registered yet"), "{text}");
    assert!(!text.contains("No work was registered"), "{text}");
    let open: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM supervisor_questions WHERE status = 'open'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(open, 0);
}

/// The model, not the hub, recommends an option: a question asks with none, a valid
/// recommendation marks its option and shows the reason, and a bad index, a multi-line
/// reason or another owner's question is refused.
#[tokio::test]
async fn only_the_models_validated_recommendation_marks_a_question_option() {
    use crate::supervisor::questions::{
        ask, recommend, QuestionDraft, QuestionOption, RecommendError,
    };
    let (pool, supervisor_id, _, _) = multi_project_pool().await;
    let actor = ActorContext {
        principal: OWNER.into(),
        source_adapter: crate::chat::slack::PROVIDER,
        source_message_id: "slack:D9/1".into(),
        source_body: WORK.into(),
        original_body: None,
        channel_binding_id: None,
        choices: OwnerChoices::default(),
    };
    let draft = QuestionDraft {
        work: crate::supervisor::app_work::submit_from_call(
            "t",
            &[],
            &[],
            WorkerPreference::Any,
            &actor,
        )
        .unwrap(),
        supervisor_id,
        owner_principal: OWNER.into(),
        adapter: crate::chat::slack::PROVIDER,
        conversation_id: "slack:T1:UBOT:D9:".into(),
        channel_id: "D9".into(),
        thread_id: "".into(),
        missing: "project".into(),
        parts: Vec::new(),
        asked_by: None,
        follows: None,
    };
    let options = [
        QuestionOption {
            id: "p1".into(),
            name: "ferryx".into(),
            path: None,
        },
        QuestionOption {
            id: "p2".into(),
            name: "site".into(),
            path: None,
        },
    ];
    let (question, asked) = ask(&pool, &draft, &options).await.unwrap();
    assert!(!asked.contains("(recommended)"), "{asked}");
    for (option, reason) in [(0, "fine"), (3, "fine"), (2, ""), (2, "two\nlines")] {
        let refused = recommend(&pool, OWNER, &question, option, reason)
            .await
            .unwrap_err();
        assert!(
            matches!(
                refused,
                RecommendError::OptionOutOfRange { options: 2 } | RecommendError::Reason
            ),
            "{option} {reason:?}: {refused:?}"
        );
    }
    assert_eq!(
        recommend(&pool, "someone-else", &question, 2, "fine")
            .await
            .unwrap_err(),
        RecommendError::NotFound
    );
    let (shown, now) = recommend(&pool, OWNER, &question, 2, "it has the failing test")
        .await
        .unwrap();
    assert_eq!(shown, asked);
    assert!(now.contains("2. site (recommended)"), "{now}");
    assert!(!now.contains("1. ferryx (recommended)"), "{now}");
    assert!(now.contains("it has the failing test"), "{now}");
    let stored: (Option<i64>, Option<String>) = sqlx::query_as(
        "SELECT recommended_index, recommendation_reason FROM supervisor_questions WHERE question_id = ?",
    )
    .bind(&question)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        stored,
        (Some(2), Some("it has the failing test".to_owned()))
    );
    // A reply that already carries the question shows the recommendation instead.
    let mut outcomes = vec![SubmitOutcome::NeedsChoice {
        missing: "project".into(),
        detail: asked.clone(),
    }];
    assert!(crate::supervisor::questions::show_recommendation(
        &mut outcomes,
        &shown,
        &now
    ));
    assert!(matches!(&outcomes[0], SubmitOutcome::NeedsChoice { detail, .. } if detail == &now));
}

#[tokio::test]
async fn written_turn_engine_exit_fault_posts_interruption_notice_to_slack_thread() {
    let (pool, supervisor_id, project_id) = owner_pool().await;
    bind_channel(
        &pool,
        &supervisor_id,
        &ChannelAddress {
            provider: crate::chat::slack::PROVIDER,
            workspace_id: "T1".into(),
            account_id: "UBOT".into(),
            channel_id: "C_WORK".into(),
            thread_id: String::new(),
            owner_principal: OWNER.into(),
        },
        Some(&project_id),
        None,
    )
    .await
    .unwrap();

    let config = slack_config(false);
    let fault = crate::supervisor::fault::SupervisorFault::engine_exited(
        "엔진이 재시작되어 작업이 중단됐습니다: process terminated by SIGKILL",
    );
    let fake = FakeConversation::with_error(&pool, &format!("{}: {fault}", fault.code()));

    let msg = json!({
        "team_id": "T1",
        "authorizations": [{"user_id": "UBOT"}],
        "event": {
            "type": "message",
            "team": "T1",
            "user": "UOWNER",
            "channel": "C_WORK",
            "ts": "1700.000002",
            "thread_ts": "1700.000001",
            "text": "restart service",
        }
    });
    let admitted = admit(&config, &msg, "UBOT", true).unwrap();
    assert_eq!(admitted.channel, "C_WORK");
    assert_eq!(admitted.reply_thread.as_deref(), Some("1700.000001"));

    let (base, calls) = serve_scripted("UBOT", Vec::new()).await;
    with_test_api(base, "xoxb-test".into(), async {
        let handled = try_handle(
            &config,
            &pool,
            &admitted,
            "restart service",
            None,
            fake.as_ref(),
        )
        .await;
        assert!(handled.is_some());
    })
    .await;

    let posts = posted(&calls);
    assert_eq!(posts.len(), 1, "posted one reply to slack");
    assert_eq!(posts[0]["channel"], "C_WORK");
    assert_eq!(
        posts[0]["thread_ts"], "1700.000001",
        "posted into the message thread"
    );
    let text = posts[0]["text"].as_str().unwrap();
    assert!(
        text.contains("엔진이 재시작되어 작업이 중단됐습니다: process terminated by SIGKILL"),
        "posted reply must contain the interruption notice and restart reason, got: {text}"
    );
}

/// Plan todo 15: `NO_REPLY` from the supervisor posts nothing in Slack, and a turn that
/// must still report something (a refused submit) shows that note without the token.
#[tokio::test]
async fn a_no_reply_turn_posts_nothing_in_slack() {
    let (pool, _, _) = owner_pool().await;
    let config = slack_config(false);
    let fake = FakeConversation::new(&pool, false, "NO_REPLY");
    let conversation: Arc<dyn Conversation> = fake.clone();
    let admitted = admit(
        &config,
        &dm("UOWNER", "D15", "7115.000001", "ok thanks"),
        "UBOT",
        false,
    )
    .expect("the owner DM is admitted");
    let (base, calls) = serve_scripted("UBOT", Vec::new()).await;
    let handled = with_test_api(base, "xoxb-test".into(), async {
        TEST_CONVERSATION
            .scope(conversation, async {
                handle(&config, &pool, admitted.clone()).await
            })
            .await
    })
    .await;
    assert!(handled, "the supervisor owned the message");
    assert_eq!(fake.turns(), 1);
    assert!(posted(&calls).is_empty(), "{:?}", posted(&calls));
    let unanswered: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM owner_answer_obligations WHERE answered_at IS NULL",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(unanswered, 0, "a silence answers the owner");

    assert_eq!(render_reply("NO_REPLY", &TurnRecord::default()), "");
    let refused = TurnRecord {
        rejected: vec!["SUPERVISOR_GOAL_LIVE".into()],
        ..TurnRecord::default()
    };
    let shown = render_reply("NO_REPLY", &refused);
    assert!(!shown.contains("NO_REPLY"), "{shown}");
    assert!(shown.contains("refused (SUPERVISOR_GOAL_LIVE)"), "{shown}");
}

/// Plan todo 15: the owner's follow-up in a Slack thread corrects the running goal through
/// the same request service as the app (`correct_goal`): the revision moves, the record
/// names the correction, and the reply says where it went instead of claiming nothing ran.
#[tokio::test]
async fn a_slack_follow_up_corrects_the_running_goal() {
    let (pool, _, _) = owner_pool().await;
    let tools = ChatWorkTools::new(
        pool.clone(),
        crate::supervisor::SupervisorRuntime::of_test_thread(),
    );
    let scope = ConversationScope {
        project_id: None,
        channel_key: "slack:T1:UBOT:D16:".into(),
    };
    let actor = |id: &str, body: &str| ActorContext {
        principal: OWNER.into(),
        source_adapter: crate::chat::slack::PROVIDER,
        source_message_id: id.into(),
        source_body: body.into(),
        original_body: None,
        channel_binding_id: None,
        choices: OwnerChoices::default(),
    };
    let first = slack_turn(&scope, actor("D16/1.1", WORK), None);
    let submitted = tools
        .handle(WorkToolRequest {
            engine_corrects: false,
            request_id: "req-w".into(),
            scope: scope.clone(),
            turn: Some(first.token()),
            call: WorkToolCall::Submit {
                title: "Write result.txt".into(),
                requirements: vec![
                    "result.txt contains READY | check: command [\"cargo\",\"test\"]".into(),
                ],
                worker: WorkerPreference::Any,
                project: None,
                cwd: None,
                checks: Vec::new(),
            },
        })
        .await
        .unwrap();
    drop(first);
    let goal_id = submitted["receipt"]["goal_id"].as_str().unwrap().to_owned();
    let follow = slack_turn(&scope, actor("D16/1.2", "Use DONE instead of READY"), None);
    let corrected = tools
        .handle(WorkToolRequest {
            engine_corrects: false,
            request_id: "req-c".into(),
            scope: scope.clone(),
            turn: Some(follow.token()),
            call: WorkToolCall::Correct {
                goal_id: goal_id.clone(),
                text: "Use DONE instead of READY".into(),
            },
        })
        .await
        .unwrap();
    assert_eq!(corrected["revision"], 2);
    let record = follow.record();
    assert_eq!(record.corrected, vec![(goal_id.clone(), 2)]);
    assert_eq!(goals(&pool).await, 1);
    let shown = render_reply("Passed it on.", &record);
    assert!(shown.starts_with("Passed it on."), "{shown}");
    assert!(
        shown.contains(&format!(
            "Sent to goal {goal_id} as a correction (revision 2)."
        )),
        "{shown}"
    );
    assert!(!shown.contains(NO_GOAL_NOTICE), "{shown}");
    drop(follow);

    // A refused correction reached no goal: the record keeps its code, so the reply shows
    // the refusal instead of the model's claim alone.
    let refused_turn = slack_turn(&scope, actor("D16/1.3", "Also log it"), None);
    let refused = tools
        .handle(WorkToolRequest {
            engine_corrects: false,
            request_id: "req-n".into(),
            scope: scope.clone(),
            turn: Some(refused_turn.token()),
            call: WorkToolCall::Correct {
                goal_id: "goal-missing".into(),
                text: "Also log it".into(),
            },
        })
        .await
        .unwrap_err();
    let record = refused_turn.record();
    assert_eq!(record.rejected, vec![refused.code.clone()]);
    assert!(record.corrected.is_empty());
    let shown = render_reply("Sent it to the running work.", &record);
    assert!(
        shown.contains(&format!("refused ({})", refused.code)),
        "{shown}"
    );
    assert_eq!(goal_of(&pool, &goal_id).await.unwrap().unwrap().revision, 2);
}

fn slack_actor(id: &str, body: &str) -> ActorContext {
    ActorContext {
        principal: OWNER.into(),
        source_adapter: crate::chat::slack::PROVIDER,
        source_message_id: id.into(),
        source_body: body.into(),
        original_body: None,
        channel_binding_id: None,
        choices: OwnerChoices::default(),
    }
}

/// The message and the thread of the question [`ask_for_project`] asks.
const QUESTION_TS: &str = "9.2";
const QUESTION_THREAD: &str = "9.1";

/// Asks which project "Write done.txt" belongs to, with `project_id` as option 1.
async fn ask_for_project(
    pool: &SqlitePool,
    supervisor_id: String,
    project_id: String,
    scope: &ConversationScope,
) -> String {
    use crate::chat::session::SessionKey;
    use crate::supervisor::questions::{ask, QuestionDraft, QuestionOption};
    let requirements = ["done.txt contains DONE | check: command [\"cargo\",\"test\"]".to_owned()];
    let draft = QuestionDraft {
        work: crate::supervisor::app_work::submit_from_call(
            "Write done.txt",
            &requirements,
            &[],
            WorkerPreference::Any,
            &slack_actor("D17/9.1", WORK),
        )
        .unwrap(),
        supervisor_id,
        owner_principal: OWNER.into(),
        adapter: crate::chat::slack::PROVIDER,
        conversation_id: scope.key(),
        channel_id: "D17".into(),
        thread_id: QUESTION_THREAD.into(),
        missing: "project".into(),
        parts: Vec::new(),
        asked_by: None,
        follows: None,
    };
    let options = [QuestionOption {
        id: project_id,
        name: "ferryx".into(),
        path: None,
    }];
    let (question_id, shown) = ask(pool, &draft, &options).await.unwrap();
    let thread = Some(QUESTION_THREAD);
    let session = SessionKey::new("slack", Some("T1"), "D17", thread, "UOWNER");
    crate::chat::reply::store_posted(pool, &session, &shown).await;
    let asked = std::slice::from_ref(&question_id);
    crate::chat::posts::store_shown(pool, "slack", "D17", thread, QUESTION_TS, asked).await;
    question_id
}

async fn question_status(pool: &SqlitePool, question_id: &str) -> String {
    sqlx::query_scalar("SELECT status FROM supervisor_questions WHERE question_id = ?")
        .bind(question_id)
        .fetch_one(pool)
        .await
        .unwrap()
}

fn work_call(scope: &ConversationScope, turn: u64, call: WorkToolCall) -> WorkToolRequest {
    WorkToolRequest {
        engine_corrects: false,
        request_id: "req-w".into(),
        scope: scope.clone(),
        turn: Some(turn),
        call,
    }
}

fn submit_result() -> WorkToolCall {
    WorkToolCall::Submit {
        title: "Write result.txt".into(),
        requirements: vec![
            "result.txt contains READY | check: command [\"cargo\",\"test\"]".to_owned(),
        ],
        worker: WorkerPreference::Any,
        project: None,
        cwd: None,
        checks: Vec::new(),
    }
}

/// A run cut off after it marked a question answered, whose next run calls `correct` first. A
/// message that did not reply to the question goes to the running goal, and the work the question
/// held is not admitted on top of it. A reply to the question, or in its thread, starts that work
/// as the first run would have.
#[tokio::test]
async fn a_cut_off_slack_answer_that_corrects_first_is_finished_only_for_a_reply() {
    for (reference, starts) in [
        (None, false),
        (Some("8.1"), false),
        (Some(QUESTION_TS), true),
        (Some(QUESTION_THREAD), true),
    ] {
        let (pool, supervisor_id, project_id) = owner_pool().await;
        let tools = ChatWorkTools::new(
            pool.clone(),
            crate::supervisor::SupervisorRuntime::of_test_thread(),
        );
        let scope = ConversationScope {
            project_id: None,
            channel_key: "slack:T1:UBOT:D17:cut".into(),
        };
        let first = slack_turn(&scope, slack_actor("D17/1.1", WORK), None);
        let submitted = tools
            .handle(work_call(&scope, first.token(), submit_result()))
            .await
            .unwrap();
        drop(first);
        let goal_id = submitted["receipt"]["goal_id"].as_str().unwrap().to_owned();

        let question_id = ask_for_project(&pool, supervisor_id, project_id, &scope).await;
        let answer = slack_actor("D17/1.2", "1");
        crate::supervisor::questions::answer_question(&pool, &answer, &question_id, "1")
            .await
            .unwrap()
            .expect("option 1 answers the question");

        let again = slack_turn(&scope, answer, reference.map(str::to_owned));
        let correct = WorkToolCall::Correct {
            goal_id: goal_id.clone(),
            text: "Take option 1".into(),
        };
        let reply = tools
            .handle(work_call(&scope, again.token(), correct))
            .await
            .unwrap();
        // A later call of the turn changes nothing.
        let status = WorkToolCall::Status { goal_id: None };
        tools
            .handle(work_call(&scope, again.token(), status))
            .await
            .unwrap();
        tools.finish_turn(&scope, again.token()).await;
        let revision = goal_of(&pool, &goal_id).await.unwrap().unwrap().revision;
        let status = question_status(&pool, &question_id).await;
        if starts {
            assert_eq!(reply["outcome"], "admitted", "{reference:?}: {reply}");
            assert_eq!(again.record().outcomes.len(), 1);
            assert_eq!(goals(&pool).await, 2);
            assert_eq!((revision, status.as_str()), (1, "answered"));
        } else {
            assert_eq!(reply["revision"], 2, "{reference:?}: {reply}");
            assert!(again.record().outcomes.is_empty());
            assert_eq!(goals(&pool).await, 1);
            assert_eq!((revision, status.as_str()), (2, "superseded"));
        }
    }
}

/// A stop that lands after a Slack answer is marked and before its goal is admitted opens the
/// question again: that answer starts no goal, whether it replied to the question, was written in
/// its thread or is a bare number the submit reads. The owner's next answer starts it once.
#[tokio::test]
async fn a_stop_between_a_slack_answer_and_its_admission_starts_no_goal() {
    for reference in [Some(QUESTION_TS), Some(QUESTION_THREAD), None] {
        let (pool, supervisor_id, project_id) = owner_pool().await;
        let tools = ChatWorkTools::new(
            pool.clone(),
            crate::supervisor::SupervisorRuntime::of_test_thread(),
        );
        let scope = ConversationScope {
            project_id: None,
            channel_key: format!("slack:T1:UBOT:D17:{QUESTION_THREAD}"),
        };
        let question_id = ask_for_project(&pool, supervisor_id, project_id, &scope).await;
        // The stop's write follows the mark at once.
        sqlx::query(
            "CREATE TRIGGER stop_after_answer AFTER UPDATE ON supervisor_questions
             WHEN NEW.status = 'answered'
             BEGIN
                 UPDATE supervisor_questions SET status = 'open', answered_at = NULL,
                        answered_by = NULL, answered_body = NULL, answered_option = NULL
                  WHERE question_id = NEW.question_id;
             END",
        )
        .execute(&pool)
        .await
        .unwrap();
        let stopped = slack_turn(
            &scope,
            slack_actor("D17/2.1", "1"),
            reference.map(str::to_owned),
        );
        let refused = tools
            .handle(work_call(&scope, stopped.token(), submit_result()))
            .await
            .unwrap_err();
        assert_eq!(refused.code, "SUPERVISOR_WORK_STALE", "{reference:?}");
        assert_eq!(goals(&pool).await, 0);
        assert_eq!(question_status(&pool, &question_id).await, "open");
        drop(stopped);

        sqlx::query("DROP TRIGGER stop_after_answer")
            .execute(&pool)
            .await
            .unwrap();
        let next = slack_turn(
            &scope,
            slack_actor("D17/2.2", "1"),
            Some(QUESTION_TS.to_owned()),
        );
        let admitted = tools
            .handle(work_call(&scope, next.token(), submit_result()))
            .await
            .unwrap();
        assert_eq!(admitted["outcome"], "admitted", "{admitted}");
        assert_eq!(goals(&pool).await, 1);
    }
}

/// Where the owner writes in [`a_slack_project_and_its_host_are_picked_by_two_numbers`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Place {
    /// At the top level of the DM.
    TopLevel,
    /// In the thread below the question the DM was asked.
    BelowQuestion,
    /// The project below its question, the host at the top level.
    ThenTopLevel,
    /// In a channel thread.
    ChannelThread,
}

/// Wherever the owner answers, a project on two hosts is picked by number and its host by the next
/// one. `/omo-stop` after the host question was stored takes it back and opens the project question
/// again, and the message run again after a failure asks for the host once.
#[tokio::test]
async fn a_slack_project_and_its_host_are_picked_by_two_numbers() {
    use crate::supervisor::system_work::tests::{goal_targets, open_questions};
    for (place, channel) in [
        (Place::TopLevel, "D41"),
        (Place::BelowQuestion, "D42"),
        (Place::ThenTopLevel, "D43"),
        (Place::ChannelThread, "C44"),
    ] {
        let (pool, _, ferryx, _) = multi_project_pool().await;
        bind_project_host(&pool, &ferryx, "host-b", "/srv/ferryx/.git")
            .await
            .unwrap();
        let config = slack_config(false);
        let fake = FakeConversation::new(&pool, true, "On it.");
        let root = "8401.000001";
        let write = |ts: &str, text: &str, below: &str| match place {
            Place::ChannelThread => thread_message("UOWNER", channel, ts, root, text),
            _ if below.is_empty() => dm("UOWNER", channel, ts, text),
            _ => dm_in_thread(channel, below, ts, text),
        };
        let turn = |event: Value, fake: Arc<FakeConversation>| {
            let (pool, config) = (&pool, &config);
            async move {
                let admitted = admit(config, &event, "UBOT", true).unwrap();
                let text = event["event"]["text"].as_str().unwrap();
                try_handle(config, pool, &admitted, text, None, fake.as_ref())
                    .await
                    .expect("supervised")
            }
        };
        let (base, _) = serve_scripted("UBOT", Vec::new()).await;
        with_test_api(base, "xoxb-test".into(), async {
            let ask = match place {
                Place::ChannelThread => mention("UOWNER", channel, root, "오타 고쳐줘"),
                _ => write("8401.000002", "오타 고쳐줘", ""),
            };
            turn(ask, fake.clone()).await;
            let asked: String =
                sqlx::query_scalar("SELECT question_message_ts FROM supervisor_questions")
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            let below = match place {
                Place::TopLevel => "",
                _ => asked.as_str(),
            };

            // Stopped once its host question is stored.
            let stored = Arc::new(tokio::sync::Notify::new());
            let blocking = Arc::new(FakeConversation {
                hold: Some(stored.clone()),
                ..Arc::into_inner(FakeConversation::new(&pool, true, "")).unwrap()
            });
            let event = write("8401.000003", "1", below);
            let key = admit(&config, &event, "UBOT", true)
                .unwrap()
                .key
                .storage_key();
            let (_, stopped) = tokio::join!(turn(event, blocking), async {
                stored.notified().await;
                assert_eq!(open_questions(&pool, "host").await, 1, "{place:?}");
                crate::chat::turns::stop(&key)
            });
            assert!(stopped, "{place:?}");
            assert_eq!(open_questions(&pool, "host").await, 0, "{place:?}");
            assert_eq!(open_questions(&pool, "project").await, 1, "{place:?}");
            assert_eq!(goals(&pool).await, 0);

            // Its engine fails after the host question, then the message runs again.
            let failing = Arc::new(FakeConversation {
                fail_after: true,
                ..Arc::into_inner(FakeConversation::new(&pool, true, "")).unwrap()
            });
            let event = write("8401.000004", "1", below);
            turn(event.clone(), failing).await;
            assert_eq!(open_questions(&pool, "host").await, 0, "{place:?}");
            let reply = turn(event, fake.clone()).await;
            assert!(reply.contains("2. host-b"), "{place:?}: {reply}");
            assert_eq!(open_questions(&pool, "host").await, 1, "{place:?}");
            assert_eq!(goals(&pool).await, 0);

            let below = match place {
                Place::ThenTopLevel => "",
                _ => below,
            };
            let pick = write("8401.000005", "2", below);
            for _ in 0..2 {
                turn(pick.clone(), fake.clone()).await;
                let target = ("ferryx".to_owned(), "host-b".to_owned());
                assert_eq!(goal_targets(&pool).await, [target], "{place:?}");
            }
        })
        .await;
    }
}

/// A Slack turn stopped before its answer is recorded, while its tool call runs on, starts no goal
/// and leaves its question open, for a reply, a message in the thread and a bare number.
#[tokio::test]
async fn a_stop_before_a_slack_answer_is_recorded_starts_no_goal() {
    for reference in [Some(QUESTION_TS), Some(QUESTION_THREAD), None] {
        let (pool, supervisor_id, project_id) = owner_pool().await;
        let tools = ChatWorkTools::new(
            pool.clone(),
            crate::supervisor::SupervisorRuntime::of_test_thread(),
        );
        let scope = ConversationScope {
            project_id: None,
            channel_key: format!("slack:T1:UBOT:D17:{QUESTION_THREAD}"),
        };
        let question_id = ask_for_project(&pool, supervisor_id, project_id, &scope).await;
        let reference = reference.map(str::to_owned);
        let turn = slack_turn(&scope, slack_actor("D17/4.1", "1"), reference.clone());
        let generation = turn.token();
        // The turn is gone by the time the call's first write to the question returns.
        let mut stopped = Some(turn);
        {
            let mut conn = pool.acquire().await.unwrap();
            let mut handle = conn.lock_handle().await.unwrap();
            handle.set_update_hook(move |change| {
                if change.table == "supervisor_questions" {
                    drop(stopped.take());
                }
            });
        }
        let refused = tools
            .handle(work_call(&scope, generation, submit_result()))
            .await
            .unwrap_err();
        assert_eq!(refused.code, "SUPERVISOR_WORK_STALE", "{reference:?}");
        assert_eq!(goals(&pool).await, 0);
        assert_eq!(question_status(&pool, &question_id).await, "open");

        let next = slack_turn(
            &scope,
            slack_actor("D17/4.2", "1"),
            Some(QUESTION_TS.to_owned()),
        );
        let admitted = tools
            .handle(work_call(&scope, next.token(), submit_result()))
            .await
            .unwrap();
        assert_eq!(admitted["outcome"], "admitted", "{admitted}");
        assert_eq!(goals(&pool).await, 1);
    }
}

/// The owner's message the supervisor owns but whose thread cannot be bound gets the bind
/// failure in its own thread; neither the engine nor the legacy persona answers it.
#[tokio::test]
async fn an_unbindable_owner_thread_gets_the_failure_in_its_thread() {
    let (pool, _, _) = owner_pool().await;
    sqlx::query(
        "CREATE TRIGGER refuse_binding BEFORE INSERT ON supervisor_channel_bindings
             BEGIN SELECT RAISE(ABORT, 'refused'); END",
    )
    .execute(&pool)
    .await
    .unwrap();
    let config = slack_config(false);
    let fake = FakeConversation::new(&pool, true, "On it.");
    let admitted = admit(
        &config,
        &mention("UOWNER", "CNOBIND", "7931.000001", WORK),
        "UBOT",
        false,
    )
    .expect("owner mention");
    assert!(matches!(
        route_owner(&pool, &admitted).await,
        SlackRoute::BindFailed { .. }
    ));
    assert_eq!(route(&pool, &admitted).await, None);
    let (base, calls) = serve_scripted("UBOT", Vec::new()).await;
    let shown = with_test_api(base, "xoxb-test".into(), async {
        try_handle(&config, &pool, &admitted, WORK, None, fake.as_ref()).await
    })
    .await;
    assert_eq!(shown.as_deref(), Some(BIND_FAILED_NOTICE));
    assert_eq!(fake.turns(), 0, "the engine never saw it");
    assert_eq!(goals(&pool).await, 0);
    let replies = posted(&calls);
    assert_eq!(replies.len(), 1, "{replies:?}");
    assert_eq!(replies[0]["channel"], "CNOBIND");
    assert_eq!(replies[0]["thread_ts"], "7931.000001");
    assert_eq!(unanswered(&pool).await, 1, "a failure is not an answer");
}

/// Cataly's stop gate: a lead turn that settles without an answer is continued once with
/// the open request, and the request counts that continuation.
#[tokio::test]
async fn an_unanswered_lead_turn_is_continued_once_with_the_open_request() {
    let (pool, _, _) = owner_pool().await;
    let config = slack_config(false);
    let fake = FakeConversation::new(&pool, false, "");
    let conversation: Arc<dyn Conversation> = fake.clone();
    let admitted = admit(
        &config,
        &dm("UOWNER", "D17", "7117.000001", "what is running?"),
        "UBOT",
        false,
    )
    .expect("the owner DM is admitted");
    let (base, calls) = serve_scripted("UBOT", Vec::new()).await;
    let handled = with_test_api(base, "xoxb-test".into(), async {
        TEST_CONVERSATION
            .scope(conversation, async {
                handle(&config, &pool, admitted.clone()).await
            })
            .await
    })
    .await;
    assert!(handled);
    assert_eq!(fake.turns(), 2, "the owner turn and one continuation");
    assert!(
        fake.messages()[1].contains("what is running?"),
        "{:?}",
        fake.messages()
    );
    assert!(posted(&calls).is_empty(), "{:?}", posted(&calls));
    let (continuations, status): (i64, String) =
        sqlx::query_as("SELECT continuations, turn_status FROM owner_answer_obligations")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(continuations, 1);
    assert_eq!(status, crate::supervisor::obligations::UNANSWERED);
    assert_eq!(unanswered(&pool).await, 1, "nothing answered it yet");
}

/// The owner's message a profile routes to a lane pane keeps that routing, and it gets a
/// read receipt, an obligation and an answer in its thread.
#[tokio::test]
async fn an_owner_message_routed_to_a_lane_is_acknowledged_and_answered() {
    let (pool, _, _) = owner_pool().await;
    let frame = json!({"payload": {"team_id": "T1", "event": {
        "type": "message", "team": "T1", "user": "UOWNER", "channel": "CLANE",
        "ts": "7941.000001", "text": "run the tests"}}});
    let inbound = |user: &str| super::super::router::Inbound {
        platform: "slack".into(),
        guild_id: None,
        channel_id: "CLANE".into(),
        thread_id: None,
        user_id: user.into(),
        text: "run the tests".into(),
        parent_chat_id: None,
        reply_to_message_id: None,
        event_id: None,
    };
    let (base, calls) = serve_scripted("UBOT", Vec::new()).await;
    let (stranger, failed) = with_test_api(base, "xoxb-test".into(), async {
        let stranger = begin_lane_message(&pool, &frame, &inbound("UOTHER"), "lane-1").await;
        let lane = begin_lane_message(&pool, &frame, &inbound("UOWNER"), "lane-1")
            .await
            .expect("the owner's lane message");
        assert_eq!(
            unanswered(&pool).await,
            1,
            "an obligation is open while it is routed"
        );
        finish_lane_message(&lane, Some("pane gone")).await;
        (stranger.is_none(), unanswered(&pool).await)
    })
    .await;
    assert!(stranger, "another author gets nothing");
    assert_eq!(failed, 1, "a message that reached no pane is not answered");
    let replies = posted(&calls);
    assert_eq!(replies.len(), 1, "{replies:?}");
    assert_eq!(replies[0]["thread_ts"], "7941.000001");
    assert!(
        replies[0]["text"].as_str().unwrap().contains("pane gone"),
        "{replies:?}"
    );
    let reactions: Vec<String> = calls
        .lock()
        .unwrap()
        .iter()
        .filter(|(method, _)| method == "reactions.add")
        .filter_map(|(_, body)| body["name"].as_str().map(str::to_owned))
        .collect();
    assert_eq!(reactions, ["eyes", "x"]);

    // An upgraded hub (legacy history) acknowledges the owner's lane message the same way.
    crate::supervisor::cutover::note_import(&pool)
        .await
        .unwrap();
    let (base, _calls) = serve_scripted("UBOT", Vec::new()).await;
    let upgraded = with_test_api(base, "xoxb-test".into(), async {
        begin_lane_message(&pool, &frame, &inbound("UOWNER"), "lane-1").await
    })
    .await;
    assert!(
        upgraded.is_some(),
        "the owner's lane message is still acknowledged"
    );
}

/// Without a ready engine the dashboard chat gets the notice and its request stays open for the
/// next engine, on an upgraded hub too: no legacy session turn answers the owner.
#[tokio::test]
async fn without_an_engine_the_dashboard_chat_answers_with_the_notice() {
    let (pool, _, _) = owner_pool().await;
    crate::supervisor::cutover::note_import(&pool)
        .await
        .unwrap();
    let key = crate::chat::session::SessionKey::new(
        "web",
        None::<String>,
        "dash",
        None::<String>,
        "UOWNER",
    );
    let shown = try_dashboard(&pool, &key, "how is it going?").await;
    assert!(shown.starts_with(ENGINE_UNAVAILABLE_NOTICE), "{shown}");
    assert_eq!(unanswered(&pool).await, 1, "a notice is not an answer");
}

/// The last failure of a dashboard message shows the question it was for in the session, whether
/// its retries are used up or its time is: the number sent again answers that question.
#[tokio::test]
async fn the_last_failure_of_a_dashboard_answer_shows_its_question() {
    use crate::chat::slack_supervisor::run_dashboard;
    use crate::supervisor::obligations::take_due;
    for retried in [true, false] {
        let (pool, _, _) = owner_pool().await;
        let owner = crate::chat::owner_turn::owner_principal(&pool)
            .await
            .unwrap();
        let identity = crate::supervisor::identity_of(&pool, &owner).await.unwrap();
        let question = uuid::Uuid::new_v4().to_string();
        sqlx::query(
            "INSERT INTO supervisor_questions(question_id, supervisor_id, owner_principal, adapter,
                    conversation_id, channel_id, missing, options_json, draft_json, status,
                    created_at)
             VALUES(?, ?, ?, 'desktop', 'app', 'app', 'project', ?, '{}', 'open',
                    '2026-12-16T00:00:00Z')",
        )
        .bind(&question)
        .bind(identity.unwrap().supervisor_id)
        .bind(&owner)
        .bind(r#"[{"id":"p","name":"ferryx"},{"id":"q","name":"other"}]"#)
        .execute(&pool)
        .await
        .unwrap();
        let key = crate::chat::session::SessionKey::new(
            "web",
            None::<String>,
            "dash",
            None::<String>,
            "UOWNER",
        );
        let session = key.storage_key();
        let asked = format!("Which project? {question}");
        crate::chat::transcript::record(&pool, &session, "assistant", &asked)
            .await
            .unwrap();
        let newest = || async {
            sqlx::query_scalar::<_, String>(
                "SELECT content FROM messages WHERE session_key = ? AND role = 'assistant'
                  ORDER BY sequence DESC LIMIT 1",
            )
            .bind(&session)
            .fetch_one(&pool)
            .await
            .unwrap()
        };

        // No engine takes a turn here, so every run fails.
        let request = format!("dashboard:{}", uuid::Uuid::new_v4());
        run_dashboard(&pool, &key, &request, "2").await;
        let told = newest().await;
        assert!(!told.contains(&question), "it runs again: {told}");
        let mut now = chrono::Utc::now();
        if retried {
            for attempt in 1..=5 {
                now += chrono::Duration::hours(2);
                let due = take_due(&pool, now).await.unwrap();
                assert_eq!(due.len(), 1, "attempt {attempt}");
                run_dashboard(&pool, &key, &request, "2").await;
            }
        } else {
            now += chrono::Duration::hours(25);
            assert!(take_due(&pool, now).await.unwrap().is_empty());
        }
        let told = newest().await;
        assert!(told.contains(&question), "retried {retried}: {told}");

        let again = format!("dashboard:{}", uuid::Uuid::new_v4());
        run_dashboard(&pool, &key, &again, "2").await;
        let answers: Option<String> = sqlx::query_scalar(
            "SELECT answers_question FROM owner_answer_obligations WHERE source_message_id = ?",
        )
        .bind(&again)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(answers, Some(question), "retried {retried}");
    }
}

/// The dashboard chat is a supervisor turn with an obligation, answered into the session
/// transcript.
#[tokio::test]
async fn the_dashboard_chat_is_a_supervisor_turn() {
    let (pool, _, _) = owner_pool().await;
    let fake = FakeConversation::new(&pool, false, "Two goals are running.");
    let conversation: Arc<dyn Conversation> = fake.clone();
    let key = crate::chat::session::SessionKey::new(
        "web",
        None::<String>,
        "dash",
        None::<String>,
        "UOWNER",
    );
    let reply = TEST_CONVERSATION
        .scope(conversation, async {
            try_dashboard(&pool, &key, "how is it going?").await
        })
        .await;
    assert_eq!(reply, "Two goals are running.");
    assert_eq!(fake.turns(), 1);
    assert_eq!(
        unanswered(&pool).await,
        0,
        "the transcript reply answered the owner"
    );
    let adapter: String = sqlx::query_scalar("SELECT adapter FROM owner_answer_obligations")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(adapter, ChannelProvider::DESKTOP.as_str());
}

/// The dashboard chat is the owner's own words: naming a record item with a dismiss word
/// closes it and the turn is told so, as in the app transcript; a question closes nothing.
#[tokio::test]
async fn the_dashboard_chat_closes_the_record_items_the_owner_names() {
    use crate::supervisor::project_record::{self, NewEntry, Origin};
    let (pool, _, project) = owner_pool().await;
    let entry = NewEntry {
        project_id: &project,
        kind: "risk",
        text: "Disk filling",
        source: "observed",
        evidence: &[],
        follow_up_at: None,
    };
    let id = project_record::add(&pool, &entry, Origin::Hub, chrono::Utc::now())
        .await
        .unwrap();
    let fake = FakeConversation::new(&pool, false, "Noted.");
    let conversation: Arc<dyn Conversation> = fake.clone();
    let key = crate::chat::session::SessionKey::new(
        "web",
        None::<String>,
        "dash",
        None::<String>,
        "UOWNER",
    );
    let question = format!("R{id} 어떻게 됐어?");
    let dismiss = format!("R{id} 무시해");
    TEST_CONVERSATION
        .scope(conversation, async {
            try_dashboard(&pool, &key, &question).await;
            assert_eq!(
                project_record::open_entries(&pool, &project)
                    .await
                    .unwrap()
                    .len(),
                1
            );
            try_dashboard(&pool, &key, &dismiss).await;
        })
        .await;
    assert!(project_record::open_entries(&pool, &project)
        .await
        .unwrap()
        .is_empty());
    assert_eq!(
        fake.messages(),
        [
            question,
            format!("Owner closed R{id} (declined).\n\n{dismiss}")
        ]
    );
}

/// One owner DM in thread `root` of channel `channel` (todo 21 tests).
fn dm_in_thread(channel: &str, root: &str, ts: &str, text: &str) -> Value {
    let mut event = dm("UOWNER", channel, ts, text);
    event["event"]["thread_ts"] = json!(root);
    event
}

/// One supervised turn for `event`, as the Slack ingress runs it; the reply it posts.
async fn t21_turn(pool: &SqlitePool, fake: &FakeConversation, event: &Value) -> String {
    let config = slack_config(false);
    let admitted = admit(&config, event, "UBOT", false).unwrap();
    let text = event["event"]["text"].as_str().unwrap();
    try_handle(&config, pool, &admitted, text, None, fake)
        .await
        .expect("supervised")
}

/// Todo 21 (verify attempt 2): a Slack project question arms the owner's next message as its
/// answer only in the question's own conversation (thread), however old it is, and a typo answer
/// is named in the reply.
#[tokio::test]
async fn slack_answers_only_the_newest_question_of_the_same_thread() {
    let (pool, _, ferryx, _) = multi_project_pool().await;
    let fake = FakeConversation::new(&pool, true, "Which project?");
    let (base, _calls) = serve_scripted("UBOT", Vec::new()).await;
    with_test_api(base, "xoxb-test".into(), async {
        let ask = dm("UOWNER", "D21", "7901.000001", "오타 고쳐줘");
        let asked = t21_turn(&pool, &fake, &ask).await;
        assert!(asked.contains("1. ferryx"), "{asked}");

        // Another thread of the same DM does not answer that question.
        let elsewhere = dm_in_thread("D21", "7850.000001", "7901.000002", "ferryxx");
        let reply = t21_turn(&pool, &fake, &elsewhere).await;
        assert_eq!(goals(&pool).await, 0, "{reply}");

        // The question's own conversation does, and the typo is named.
        let answer = dm("UOWNER", "D21", "7901.000003", "ferryxx");
        let reply = t21_turn(&pool, &fake, &answer).await;
        assert_eq!(goals(&pool).await, 1, "{reply}");
        assert!(reply.contains("프로젝트: ferryx로 진행"), "{reply}");
        let project: String = sqlx::query_scalar("SELECT project_id FROM supervisor_goals")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(project, ferryx);

        // The age of a question that is still the newest post does not matter.
        let again = dm("UOWNER", "D21", "7901.000004", "오타 고쳐줘");
        t21_turn(&pool, &fake, &again).await;
        sqlx::query("UPDATE supervisor_questions SET created_at = '2000-01-01T00:00:00+00:00'")
            .execute(&pool)
            .await
            .unwrap();
        let number = dm("UOWNER", "D21", "7901.000005", "2");
        let reply = t21_turn(&pool, &fake, &number).await;
        assert_eq!(goals(&pool).await, 2, "{reply}");
    })
    .await;
}

/// Whatever the hub posted in the direct message after the question (a report, a cron line, a
/// notice), a number and an option's name are no longer for the question; one that names it is.
#[tokio::test]
async fn a_slack_post_of_any_writer_takes_the_unnamed_answer() {
    use crate::chat::session::SessionKey;
    let (pool, _, _, _) = multi_project_pool().await;
    let asking = FakeConversation::new(&pool, true, "Which project?");
    let quiet = FakeConversation::new(&pool, false, "Noted.");
    let (base, _calls) = serve_scripted("UBOT", Vec::new()).await;
    with_test_api(base, "xoxb-test".into(), async {
        for (ts, text, asked_ts) in [
            ("7962.000002", "2", "7962.000001"),
            ("7962.000004", "other", "7962.000003"),
        ] {
            let ask = dm("UOWNER", "D61", asked_ts, "오타 고쳐줘");
            t21_turn(&pool, &asking, &ask).await;
            let session = SessionKey::new("slack", Some("T1"), "D61", None::<String>, "UOWNER");
            let report = "1. merged 2. released";
            crate::chat::reply::store_posted(&pool, &session, report).await;
            let unnamed = dm("UOWNER", "D61", ts, text);
            t21_turn(&pool, &quiet, &unnamed).await;
            assert_eq!(goals(&pool).await, 0, "{text}");
        }
        let question_id: String = sqlx::query_scalar(
            "SELECT question_id FROM supervisor_questions ORDER BY rowid DESC LIMIT 1",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        let named = dm("UOWNER", "D61", "7962.000005", &format!("{question_id} 2"));
        t21_turn(&pool, &quiet, &named).await;
        assert_eq!(goals(&pool).await, 1);
    })
    .await;
}

/// A question whose first post failed is linked to the message the outbox posts later, so an
/// answer below that message is its answer.
#[tokio::test]
async fn a_slack_question_posted_late_is_answered_below_its_message() {
    let (pool, _, _, _) = multi_project_pool().await;
    let asking = FakeConversation::new(&pool, true, "Which project?");
    let quiet = FakeConversation::new(&pool, false, "Noted.");
    let busy = json!({"ok": false, "error": "ratelimited"});
    let taken = json!({"ok": true, "channel": "D62", "ts": "7963.000009"});
    let script = vec![("chat.postMessage", vec![busy, taken])];
    let (base, _calls) = serve_scripted("UBOT", script).await;
    with_test_api(base, "xoxb-test".into(), async {
        let ask = dm("UOWNER", "D62", "7963.000001", "오타 고쳐줘");
        t21_turn(&pool, &asking, &ask).await;
        assert_eq!(crate::chat::reply::flush_pending(&pool).await.unwrap(), 1);
        let message: Option<String> =
            sqlx::query_scalar("SELECT question_message_ts FROM supervisor_questions")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(message.as_deref(), Some("7963.000009"));
        let below = dm_in_thread("D62", "7963.000009", "7963.000010", "2");
        t21_turn(&pool, &quiet, &below).await;
        assert_eq!(goals(&pool).await, 1);
    })
    .await;
}

/// A Slack turn that fails after it started work answers with that work and does not run again.
#[tokio::test]
async fn a_failed_slack_turn_names_the_work_it_started() {
    let (pool, _, _) = owner_pool().await;
    let failing = FakeConversation {
        fail_after: true,
        ..Arc::into_inner(FakeConversation::new(&pool, true, "")).unwrap()
    };
    let (base, calls) = serve_scripted("UBOT", Vec::new()).await;
    with_test_api(base, "xoxb-test".into(), async {
        let message = dm("UOWNER", "D63", "7964.000001", WORK);
        t21_turn(&pool, &failing, &message).await;
    })
    .await;
    let goal_id: String = sqlx::query_scalar("SELECT goal_id FROM supervisor_goals")
        .fetch_one(&pool)
        .await
        .unwrap();
    let posts = posted(&calls);
    assert_eq!(posts.len(), 1, "{posts:?}");
    let text = posts[0]["text"].as_str().unwrap();
    assert!(text.contains(&goal_id), "{text}");
    assert_eq!(unanswered(&pool).await, 0);
}

/// Once the supervisor said something else in a direct message, or in a channel thread, a bare
/// number there answers no earlier question. The thread below the question still answers it, until
/// the supervisor offers other choices in that thread as well.
#[tokio::test]
async fn a_slack_number_after_other_words_answers_nothing() {
    let other_choices = "Should I 1) merge or 2) wait?";
    for (channel, in_thread, below) in [
        ("D23", false, false),
        ("D24", false, true),
        ("C25", true, false),
    ] {
        let (pool, _, _, _) = multi_project_pool().await;
        let asking = FakeConversation::new(&pool, true, "Which project?");
        let talking = FakeConversation::new(&pool, false, other_choices);
        let (base, _calls) = serve_scripted("UBOT", Vec::new()).await;
        let root = "7960.000001";
        let config = slack_config(false);
        let turn = |event: Value, fake: Arc<FakeConversation>| {
            let (pool, config) = (&pool, &config);
            async move {
                let admitted = admit(config, &event, "UBOT", true).unwrap();
                let text = event["event"]["text"].as_str().unwrap();
                try_handle(config, pool, &admitted, text, None, fake.as_ref())
                    .await
                    .expect("supervised")
            }
        };
        let write = |ts: &str, text: &str| match in_thread {
            true => thread_message("UOWNER", channel, ts, root, text),
            false => dm("UOWNER", channel, ts, text),
        };
        with_test_api(base, "xoxb-test".into(), async {
            let ask = match in_thread {
                true => mention("UOWNER", channel, root, "오타 고쳐줘"),
                false => write("7960.000002", "오타 고쳐줘"),
            };
            turn(ask, asking.clone()).await;
            let asked: String =
                sqlx::query_scalar("SELECT question_message_ts FROM supervisor_questions")
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            turn(write("7960.000003", "안녕"), talking.clone()).await;
            turn(write("7960.000004", "2"), talking.clone()).await;
            assert_eq!(goals(&pool).await, 0, "{channel}");
            if in_thread {
                return;
            }
            if below {
                let hello = dm_in_thread(channel, &asked, "7960.000005", "안녕");
                turn(hello, talking.clone()).await;
            }
            let number = dm_in_thread(channel, &asked, "7960.000006", "2");
            turn(number, talking.clone()).await;
            assert_eq!(goals(&pool).await, i64::from(!below), "{channel}");
        })
        .await;
    }
}

/// A reply below a question in the owner's own words is no refusal: its status call answers, and
/// the project it names takes the work. A new request at the top level that names a project leaves
/// the question to a reply.
#[tokio::test]
async fn slack_words_answer_only_as_a_reply() {
    use crate::supervisor::system_work::tests::open_questions;
    for (text, as_reply) in [
        ("use other for this, please keep it short", true),
        ("the other one", true),
        ("In other, write the release notes", false),
    ] {
        let (pool, _, _, other) = multi_project_pool().await;
        let fake = FakeConversation {
            status: true,
            ..Arc::into_inner(FakeConversation::new(&pool, true, "On it.")).unwrap()
        };
        let (base, _calls) = serve_scripted("UBOT", Vec::new()).await;
        with_test_api(base, "xoxb-test".into(), async {
            let ask = dm("UOWNER", "D26", "7970.000001", "오타 고쳐줘");
            t21_turn(&pool, &fake, &ask).await;
            let asked: String =
                sqlx::query_scalar("SELECT question_message_ts FROM supervisor_questions")
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            let event = match as_reply {
                true => dm_in_thread("D26", &asked, "7970.000002", text),
                false => dm("UOWNER", "D26", "7970.000002", text),
            };
            let reply = t21_turn(&pool, &fake, &event).await;
            assert!(!reply.contains("SUPERVISOR_QUESTION_INVALID"), "{reply}");
            let project: String = sqlx::query_scalar("SELECT project_id FROM supervisor_goals")
                .fetch_one(&pool)
                .await
                .unwrap();
            assert_eq!(project, other, "{text}");
            let open = i64::from(!as_reply);
            assert_eq!(open_questions(&pool, "project").await, open, "{text}");
            if !as_reply {
                let number = dm_in_thread("D26", &asked, "7970.000003", "1");
                let submitting = FakeConversation::new(&pool, true, "On it.");
                t21_turn(&pool, &submitting, &number).await;
                assert_eq!(goals(&pool).await, 2);
            }
        })
        .await;
    }
}

/// Todo 21 (verify attempt 2): a destructive request in a thread whose lane belongs to a goal on
/// `other` is not run on the inferred project: it is asked with `other` as option 1, marked
/// recommended, and `네` confirms it.
#[tokio::test]
async fn slack_confirms_a_thread_inferred_project_before_a_destructive_request() {
    let (pool, _, _, other) = multi_project_pool().await;
    let fake = FakeConversation::new(&pool, true, "On it.");
    let (base, _calls) = serve_scripted("UBOT", Vec::new()).await;
    with_test_api(base, "xoxb-test".into(), async {
        let first = dm("UOWNER", "D22", "7950.000001", "other 고쳐줘");
        t21_turn(&pool, &fake, &first).await;
        let lane_key: String = sqlx::query_scalar("SELECT lane_key FROM supervisor_goals")
            .fetch_one(&pool)
            .await
            .unwrap();
        let thread = crate::lanes::threads::thread_ref("D22", "7950.000001");
        crate::lanes::threads::remember_thread_ref(&pool, &lane_key, &thread)
            .await
            .unwrap();

        let risky = dm_in_thread("D22", "7950.000001", "7950.000002", "npm publish 해줘");
        let asked = t21_turn(&pool, &fake, &risky).await;
        assert_eq!(goals(&pool).await, 1, "ran before confirming: {asked}");
        assert!(asked.contains("1. other"), "{asked}");
        assert!(asked.contains("(recommended)"), "{asked}");

        let yes = dm_in_thread("D22", "7950.000001", "7950.000003", "네");
        let reply = t21_turn(&pool, &fake, &yes).await;
        assert_eq!(goals(&pool).await, 2, "{reply}");
        let projects: Vec<String> = sqlx::query_scalar("SELECT project_id FROM supervisor_goals")
            .fetch_all(&pool)
            .await
            .unwrap();
        assert!(
            projects.iter().all(|project| *project == other),
            "{projects:?}"
        );
    })
    .await;
}
