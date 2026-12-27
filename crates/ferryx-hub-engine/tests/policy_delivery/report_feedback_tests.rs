    use ferryx_hub_engine::report_feedback::*;
    use chrono::DateTime;
    use chrono::Duration;
    use ferryx_hub_engine::report_rules::Effect;
    use ferryx_hub_engine::judge::Judge;
    use sqlx::SqlitePool;
    use chrono::Utc;
    use ferryx_hub_engine::report_rules;
    use serde_json::json;
    use ferryx_hub_engine::inbox::{classify_pending, Class};
    use ferryx_hub_core::storage::WriteTx;

    const DM: &str = "D0OWNER";
    const GITLAB: &str = "GitLab <gitlab@mg.gitlab.com>";
    const GITLAB_SIGN_IN: &str = "gitlab.com sign-in from new location";
    const GOOGLE: &str = "Google <no-reply@accounts.google.com>";

    async fn mail(pool: &SqlitePool, id: &str, sender: &str, subject: &str, at: DateTime<Utc>) {
        sqlx::query(
            "INSERT INTO inbox_items(id, source, source_ref, author, title, snippet, received_at, raw_hash, collected_at)
             VALUES(?, 'mail', ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(id)
        .bind(id)
        .bind(sender)
        .bind(subject)
        .bind(subject)
        .bind(at.to_rfc3339())
        .bind(id)
        .bind(at.to_rfc3339())
        .execute(pool)
        .await
        .unwrap();
    }

    async fn decision(pool: &SqlitePool, id: &str) -> (String, String, String) {
        sqlx::query_as("SELECT class, reason, status FROM inbox_decisions WHERE item_id = ?")
            .bind(id)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn triage(pool: &SqlitePool, judge: &Judge) -> usize {
        classify_pending(pool, judge, Utc::now(), "meta", |_id, _class| async move {
            Ok(None)
        })
        .await
        .unwrap()
    }

    /// A GitLab sign-in alert delivered to the owner DM as Slack message `100.1`.
    async fn delivered_gitlab(pool: &SqlitePool) {
        mail(
            pool,
            "r2",
            GITLAB,
            GITLAB_SIGN_IN,
            Utc::now() - Duration::minutes(30),
        )
        .await;
        assert_eq!(
            remember_delivered_items(pool, "slack", DM, "100.1", &["r2"])
                .await
                .unwrap(),
            1
        );
    }

    async fn rule_count(pool: &SqlitePool) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM owner_report_rules")
            .fetch_one(pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn owner_reply_to_alert_stores_a_mute_rule_and_confirms_in_korean() {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        delivered_gitlab(&pool).await;
        let alert = alert_for_thread(&pool, "slack", DM, "100.1")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(alert.alert_ref, "r2");
        let judge = Judge::forced("mute_kind");
        let reply =
            handle_owner_message(&pool, &judge, "slack", DM, Some("100.1"), "이거 그만 보내")
                .await
                .unwrap()
                .unwrap();
        assert_eq!(
            reply,
            "앞으로 gitlab@mg.gitlab.com의 'gitlab.com sign-in from new location' 메일 알림은 보내지 않습니다. 다시 받으시려면 '이건 다시 보내'라고 해 주세요."
        );
        let rules = report_rules::active_rules(&pool).await.unwrap();
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].effect, Effect::Mute);
        assert_eq!(rules[0].owner_words, "이거 그만 보내");
        assert_eq!(rules[0].origin_alert_ref.as_deref(), Some("r2"));
        assert_eq!(
            rules[0].scope.sender_key.as_deref(),
            Some("gitlab@mg.gitlab.com")
        );
    }

    #[tokio::test]
    async fn topic_feedback_survives_changed_wording_without_muting_other_topics() {
        use ferryx_hub_engine::report_gate::{queue, Decision, Report, Salience};
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        let first = Report::new(
            "first",
            "producer",
            "task:alpha",
            Salience::Result,
            "요청한 초안이 준비됐습니다.",
        )
        .with_state("draft");
        let (_, id) = queue(&pool, "owner", &first, false).await.unwrap();
        posted_from_outbox(
            &pool,
            id.unwrap(),
            &ferryx_hub_engine::chat::reply::PostedMessage {
                channel: DM.into(),
                ts: Some("100.1".into()),
            },
        )
        .await
        .unwrap();
        handle_owner_message(
            &pool,
            &Judge::forced("mute_kind"),
            "slack",
            DM,
            Some("100.1"),
            "이거 그만 보내",
        )
        .await
        .unwrap()
        .unwrap();

        let changed = Report::new(
            "changed",
            "producer",
            "task:alpha",
            Salience::Result,
            "검토를 마친 문서가 승인됐습니다.",
        )
        .with_state("reviewed");
        assert_eq!(
            queue(&pool, "owner", &changed, false).await.unwrap().0,
            Decision::Muted
        );
        let other = Report::new(
            "other",
            "producer",
            "task:beta",
            Salience::Result,
            &changed.body,
        )
        .with_state("reviewed");
        assert_eq!(
            queue(&pool, "owner", &other, false).await.unwrap().0,
            Decision::Sent
        );

        handle_owner_message(
            &pool,
            &Judge::forced("send_kind"),
            "slack",
            DM,
            Some("100.1"),
            "이건 다시 보내",
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(
            queue(&pool, "owner", &changed, false).await.unwrap().0,
            Decision::Sent
        );
    }

    #[tokio::test]
    async fn send_kind_reply_restores() {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        delivered_gitlab(&pool).await;
        let mute = handle_owner_message(
            &pool,
            &Judge::forced("mute_kind"),
            "slack",
            DM,
            Some("100.1"),
            "그만 보내",
        )
        .await
        .unwrap();
        assert!(mute.is_some());
        let reply = handle_owner_message(
            &pool,
            &Judge::forced("send_kind"),
            "slack",
            DM,
            Some("100.1"),
            "이건 다시 보내",
        )
        .await
        .unwrap()
        .unwrap();
        assert!(reply.contains("바로 보내 드립니다"), "{reply}");
        assert!(reply.contains("이전 규칙"), "{reply}");
        let rules = report_rules::active_rules(&pool).await.unwrap();
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].effect, Effect::Send);
        assert_eq!(rule_count(&pool).await, 2);
    }

    /// Hub-slack-reliability todo 23: an owner DM naming a collector's sign-in method writes the
    /// collectors' login.json before any engine turn, and the reply says what changed.
    #[tokio::test]
    async fn an_owner_dm_login_directive_writes_the_login_config() {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        let path = std::env::temp_dir()
            .join(format!("feedback-login-{}", uuid::Uuid::new_v4().simple()))
            .join("outsourcing-autopilot/login.json");
        // No judge may be asked: the directive is decided without a model.
        let judge = Judge::forced("not_an_option");
        let reply = ferryx_hub_engine::owner_directives::with_test_login_config(
            path.clone(),
            handle_owner_message(&pool, &judge, "slack", DM, None, "크몽은 카카오로 로그인해"),
        )
        .await
        .unwrap()
        .unwrap();
        let written = std::fs::read_to_string(&path).unwrap();
        eprintln!("reply: {reply}\nlogin.json: {written}");
        assert!(
            reply.contains("크몽 로그인 방식을 카카오로 바꿨습니다"),
            "{reply}"
        );
        let config: serde_json::Value = serde_json::from_str(&written).unwrap();
        assert_eq!(config, serde_json::json!({"kmong": "kakao"}));
        assert_eq!(rule_count(&pool).await, 0);
        // A message that also asks for work is never turned into a setting.
        let task = ferryx_hub_engine::owner_directives::with_test_login_config(
            path.clone(),
            handle_owner_message(
                &pool,
                &Judge::forced("not_feedback"),
                "slack",
                DM,
                None,
                "크몽 카카오로 로그인해서 메시지 확인해줘",
            ),
        )
        .await
        .unwrap();
        assert!(task.is_none(), "{task:?}");
        std::fs::remove_dir_all(path.parent().unwrap().parent().unwrap()).unwrap();
    }

    /// '메일 알림은 요약만 보내줘' in the owner DM sets a source-wide digest rule: the next mail
    /// report goes only to the digest, and other sources are untouched.
    #[tokio::test]
    async fn an_owner_dm_digest_directive_sets_the_digest_policy() {
        use ferryx_hub_engine::report_gate::{queue, Decision, Report, Salience};
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        let reply = handle_owner_message(
            &pool,
            &Judge::forced("not_an_option"),
            "slack",
            DM,
            None,
            "메일 알림은 요약만 보내줘",
        )
        .await
        .unwrap()
        .unwrap();
        eprintln!("reply: {reply}");
        assert!(reply.contains("하루 요약에만"), "{reply}");
        let rules = report_rules::active_rules(&pool).await.unwrap();
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].effect, Effect::Digest);
        assert_eq!(rules[0].scope.source, "mail");
        assert_eq!(rules[0].scope.sender_key, None);
        assert_eq!(rules[0].owner_words, "메일 알림은 요약만 보내줘");
        let mail = Report::new(
            "m1",
            "mail",
            "inbox:m1",
            Salience::Action,
            "확인이 필요한 메일입니다.",
        )
        .with_sender("a@b.test");
        let decision = queue(&pool, "owner", &mail, false).await.unwrap().0;
        eprintln!("mail report m1: {decision:?}");
        assert_ne!(decision, Decision::Sent);
        let kakao = Report::new(
            "k1",
            "kakao",
            "inbox:k1",
            Salience::Action,
            "답장이 필요한 카톡입니다.",
        )
        .with_sender("room-42");
        assert_eq!(
            queue(&pool, "owner", &kakao, false).await.unwrap().0,
            Decision::Sent
        );
    }

    #[tokio::test]
    async fn not_feedback_passes_through() {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        delivered_gitlab(&pool).await;
        let judge = Judge::forced("not_feedback");
        let reply = handle_owner_message(
            &pool,
            &judge,
            "slack",
            DM,
            Some("100.1"),
            "이거 누가 로그인한 거야?",
        )
        .await
        .unwrap();
        assert!(reply.is_none());
        // A judge that cannot answer is not feedback either.
        let broken = Judge::forced("not_an_option");
        let reply = handle_owner_message(&pool, &broken, "slack", DM, None, "그만 보내")
            .await
            .unwrap();
        assert!(reply.is_none());
        assert_eq!(Feedback::parse("none"), Feedback::NotFeedback);
        assert_eq!(rule_count(&pool).await, 0);
    }

    #[tokio::test]
    async fn once_reply_stores_nothing() {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        delivered_gitlab(&pool).await;
        ferryx_hub_engine::inbox::decide(&pool, "r2", Class::Owner, "owner_must_act", None)
            .await
            .unwrap();
        let judge = Judge::forced("mute_kind");
        let reply = handle_owner_message(
            &pool,
            &judge,
            "slack",
            DM,
            Some("100.1"),
            "이번만: 그만 보내",
        )
        .await
        .unwrap();
        assert_eq!(reply.as_deref(), Some(ONCE_REPLY));
        assert_eq!(rule_count(&pool).await, 0);
        assert_eq!(decision(&pool, "r2").await.2, "dismissed");
    }

    #[tokio::test]
    async fn feedback_without_alert_asks_once_and_stores_nothing() {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        let judge = Judge::forced("mute_kind");
        let empty = handle_owner_message(
            &pool,
            &judge,
            "slack",
            DM,
            None,
            "쓸데없는 메일 알림 하지마",
        )
        .await
        .unwrap()
        .unwrap();
        assert!(
            empty.starts_with("어떤 알림을 그만 보낼까요? 최근 24시간 동안 보낸 알림이 없습니다.")
        );
        delivered_gitlab(&pool).await;
        mail(&pool, "g1", GOOGLE, "Security alert", Utc::now()).await;
        remember_delivered_items(&pool, "slack", DM, "101.1", &["g1"])
            .await
            .unwrap();
        // A reply in a thread that is not an alert is the same as no thread.
        let reply = handle_owner_message(
            &pool,
            &judge,
            "slack",
            DM,
            Some("999.9"),
            "쓸데없는 메일 알림 하지마",
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(
            reply,
            "어떤 알림을 그만 보낼까요? 최근에 보낸 알림입니다.\n\
             1. [메일] Google <no-reply@accounts.google.com> — Security alert\n\
             2. [메일] GitLab <gitlab@mg.gitlab.com> — gitlab.com sign-in from new location\n\
             해당 알림 메시지에 '이거 그만 보내'라고 답장하시거나 :no_bell: 반응을 달아 주세요."
        );
        assert_eq!(rule_count(&pool).await, 0);
    }

    #[tokio::test]
    async fn an_english_owner_gets_feedback_replies_in_english() {
        use ferryx_hub_core::locale::{scope, OwnerLocale};
        scope(OwnerLocale::english_utc(), async {
            let pool = ferryx_hub_core::storage::memory().await.unwrap();
            let judge = Judge::forced("mute_kind");
            let empty = handle_owner_message(&pool, &judge, "slack", DM, None, "stop sending useless mail alerts")
                .await.unwrap().unwrap();
            assert_eq!(empty, "Which alerts should I stop sending? I haven't sent any alerts in the last 24 hours. \
                When one arrives, reply 'stop sending these' to that message.");
            delivered_gitlab(&pool).await;
            let once = handle_owner_message(&pool, &judge, "slack", DM, Some("100.1"), "once: stop sending these")
                .await.unwrap();
            assert_eq!(once.as_deref(), Some("I'll skip just this alert."));
            let confirmed = handle_owner_message(&pool, &judge, "slack", DM, Some("100.1"), "stop sending these")
                .await.unwrap().unwrap();
            assert!(confirmed.starts_with("I won't send mail alerts from gitlab@mg.gitlab.com"), "{confirmed}");
            assert_eq!(rule_count(&pool).await, 1);
        }).await;
    }

    #[tokio::test]
    async fn a_no_bell_reaction_mutes_the_alert_kind() {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        delivered_gitlab(&pool).await;
        assert!(handle_reaction(
            &pool,
            &Judge::forced("no_lesson"),
            "slack",
            DM,
            "100.1",
            "eyes"
        )
        .await
        .unwrap()
        .is_none());
        assert!(handle_reaction(
            &pool,
            &Judge::forced("no_lesson"),
            "slack",
            DM,
            "555.5",
            MUTE_REACTION
        )
        .await
        .unwrap()
        .is_none());
        let reply = handle_reaction(
            &pool,
            &Judge::forced("no_lesson"),
            "slack",
            DM,
            "100.1",
            "no_bell::skin-tone-2",
        )
        .await
        .unwrap()
        .unwrap();
        assert!(reply.contains("보내지 않습니다"), "{reply}");
        let rules = report_rules::active_rules(&pool).await.unwrap();
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].owner_words, ":no_bell:");
    }

    #[tokio::test]
    async fn lessons_report_hurt_on_mute() {
        use ferryx_hub_engine::supervisor::lessons::{self, LessonDomain, LessonDraft};
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        delivered_gitlab(&pool).await;
        let lesson = lessons::record(
            &pool,
            LessonDraft {
                domain: LessonDomain::Report,
                project: LESSON_PROJECT,
                rule: "Security notices from GitLab are owner items.",
                rationale: "seed",
                keywords: "",
                evidence_ref: "rule:seed",
            },
            |_| true,
        )
        .await
        .unwrap()
        .unwrap();
        // Triage injected the lesson into the alert's report.
        lessons::note_injected(&pool, "report:inbox:r2", std::slice::from_ref(&lesson.id))
            .await
            .unwrap();
        // A :no_bell: mute needs no feedback judge, so the judge here is the reflection's.
        let reply = handle_reaction(
            &pool,
            &Judge::forced("lesson"),
            "slack",
            DM,
            "100.1",
            MUTE_REACTION,
        )
        .await
        .unwrap()
        .unwrap();
        assert!(reply.contains("보내지 않습니다"), "{reply}");
        let hurt = lessons::get(&pool, &lesson.id).await.unwrap().unwrap().hurt;
        assert_eq!(hurt, 1);
        let outcome: String = sqlx::query_scalar(
            "SELECT outcome FROM supervisor_memory_injections WHERE subject_ref = 'report:inbox:r2'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(outcome, "hurt");
        let rule = report_rules::active_rules(&pool).await.unwrap().remove(0);
        let reflected: Vec<(String, String)> = sqlx::query_as(
            "SELECT project_id, source_ref FROM supervisor_memory
              WHERE domain = 'report' AND memory_id != ?",
        )
        .bind(&lesson.id)
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(
            reflected,
            vec![(LESSON_PROJECT.to_owned(), format!("rule:{}", rule.id))]
        );
    }

    #[tokio::test]
    async fn real_outbox_feedback_applies_to_new_items_and_can_be_restored() {
        use ferryx_hub_engine::owner_alert::{alert_report, PendingAlert};
        use ferryx_hub_engine::report_gate::{queue, Decision};
        for source in ["mail", "kakao", "imessage"] {
            let pool = ferryx_hub_core::storage::memory().await.unwrap();
            let alert = PendingAlert {
                item_id: "first".into(),
                source: source.into(),
                author: Some("Service <Notify@Example.com>".into()),
                title: Some("Your code 483920 for sign-in".into()),
                snippet: "Your code 483920 for sign-in".into(),
                link: None,
                room_type: Some("DirectChat".into()),
                ..Default::default()
            };
            let prefilter = ferryx_hub_engine::inbox_prefilter::PrefilterRules::default();
            // Mail reads the brief; a brief with an action keeps the mail alert a live alert.
            let brief = ferryx_hub_engine::mail_brief::Brief {
                summary: "a sign-in code".into(),
                action: Some("use the code".into()),
            };
            let report = alert_report(&alert, Some(&brief), &prefilter);
            let (decision, id) = queue(&pool, "owner", &report, false).await.unwrap();
            assert_eq!(decision, Decision::Sent);
            posted_from_outbox(
                &pool,
                id.unwrap(),
                &ferryx_hub_engine::chat::reply::PostedMessage {
                    channel: DM.into(),
                    ts: Some("100.1".into()),
                },
            )
            .await
            .unwrap();
            handle_owner_message(
                &pool,
                &Judge::forced("mute_kind"),
                "slack",
                DM,
                Some("100.1"),
                "이거 그만 보내",
            )
            .await
            .unwrap()
            .unwrap();
            let rules = report_rules::active_rules(&pool).await.unwrap();
            assert_eq!(rules.len(), 1);
            assert_eq!(rules[0].scope.topic_key, None);
            let next = PendingAlert {
                item_id: "second".into(),
                title: Some("Your code 791362 for sign-in".into()),
                ..alert.clone()
            };
            let next_report = alert_report(&next, Some(&brief), &prefilter);
            assert!(report_rules::matching_rule(
                &pool,
                source,
                next.author.as_deref(),
                next.title.as_deref(),
                Some(&next_report.topic_key)
            )
            .await
            .unwrap()
            .is_some());
            assert_eq!(
                queue(&pool, "owner", &next_report, false).await.unwrap().0,
                Decision::Muted
            );
            let other = PendingAlert {
                item_id: "other".into(),
                title: Some("Payment approval required".into()),
                ..alert.clone()
            };
            assert_eq!(
                queue(
                    &pool,
                    "owner",
                    &alert_report(&other, Some(&brief), &prefilter),
                    false
                )
                .await
                .unwrap()
                .0,
                Decision::Sent
            );
            handle_owner_message(
                &pool,
                &Judge::forced("send_kind"),
                "slack",
                DM,
                Some("100.1"),
                "이건 다시 보내",
            )
            .await
            .unwrap()
            .unwrap();
            assert_eq!(
                queue(&pool, "owner", &next_report, false).await.unwrap().0,
                Decision::Sent
            );
        }
    }

    fn watch_notice(kind: &str, question: &str) -> ferryx_hub_engine::sessions::watch::Notice {
        ferryx_hub_engine::sessions::watch::Notice {
            dedupe_key: format!("q:local:pane:{kind}"),
            target: "local:pane".into(),
            kind: kind.into(),
            text: question.into(),
            approval: Some(ferryx_hub_engine::sessions::watch::ApprovalCard {
                session_id: "pane".into(),
                prompt_id: "prompt-1".into(),
                screen_revision: "r9".into(),
                options: vec!["Proceed".into(), "Stop".into()],
            }),
        }
    }

    #[tokio::test]
    async fn a_watch_notice_binds_its_pane_to_the_message_that_carried_it() {
        use ferryx_hub_engine::report_gate::{queue, Decision};
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        let notice = watch_notice("question", "❓ local · pane: Proceed?");
        let report = ferryx_hub_engine::report_gate::notice_report(&notice);
        let (decision, id) = queue(&pool, "owner", &report, false).await.unwrap();
        assert_eq!(decision, Decision::Sent);
        let id = id.unwrap();
        let mut tx = pool.begin_write().await.unwrap();
        bind_notice(&mut tx, "slack", &report, id, &notice)
            .await
            .unwrap();
        tx.commit().await.unwrap();

        // Before the post is known there is no thread to look up yet.
        assert!(binding_for_thread(&pool, "slack", DM, "100.1")
            .await
            .unwrap()
            .is_none());

        posted_from_outbox(
            &pool,
            id,
            &ferryx_hub_engine::chat::reply::PostedMessage {
                channel: DM.into(),
                ts: Some("100.1".into()),
            },
        )
        .await
        .unwrap();
        let binding = binding_for_thread(&pool, "slack", DM, "100.1")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(binding.machine.as_deref(), Some("local"));
        assert_eq!(binding.session_id.as_deref(), Some("pane"));
        assert_eq!(binding.prompt_id.as_deref(), Some("prompt-1"));
        assert_eq!(binding.screen_revision.as_deref(), Some("r9"));
        assert_eq!(
            binding.options,
            vec!["Proceed".to_owned(), "Stop".to_owned()]
        );
        assert_eq!(
            binding.question.as_deref(),
            Some("❓ local · pane: Proceed?")
        );
        assert!(
            bindings_for_thread(&pool, "slack", DM, "100.1")
                .await
                .unwrap()
                .len()
                == 1
        );
    }

    #[tokio::test]
    async fn a_message_that_carried_two_notices_names_none_of_them() {
        use ferryx_hub_engine::report_gate::queue;
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        let mut queued = Vec::new();
        for kind in ["question", "blocked"] {
            let notice = watch_notice(kind, "waiting");
            let report = ferryx_hub_engine::report_gate::notice_report(&notice);
            let (_, id) = queue(&pool, "owner", &report, false).await.unwrap();
            queued.push((report, id.unwrap(), notice));
        }
        let mut tx = pool.begin_write().await.unwrap();
        for (report, id, notice) in &queued {
            bind_notice(&mut tx, "slack", report, *id, notice)
                .await
                .unwrap();
        }
        tx.commit().await.unwrap();
        sqlx::query(
            "UPDATE watch_notice_bindings SET platform = 'slack', channel = ?, message_id = ?",
        )
        .bind(DM)
        .bind("100.1")
        .execute(&pool)
        .await
        .unwrap();
        assert_eq!(
            bindings_for_thread(&pool, "slack", DM, "100.1")
                .await
                .unwrap()
                .len(),
            2
        );
        assert!(binding_for_thread(&pool, "slack", DM, "100.1")
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn incident_2026_10_30_feedback_loop() {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        // The GitLab sign-in alert was delivered to the owner as Slack message 100.1.
        delivered_gitlab(&pool).await;
        // The owner replies in its thread.
        let reply = handle_owner_message(
            &pool,
            &Judge::forced("mute_kind"),
            "slack",
            DM,
            Some("100.1"),
            "이거 그만 보내",
        )
        .await
        .unwrap()
        .unwrap();
        assert!(reply.starts_with("앞으로 gitlab@mg.gitlab.com"), "{reply}");
        let rule = report_rules::active_rules(&pool).await.unwrap().remove(0);
        // r2 itself was never triaged in this test; settle it so only new mail is pending.
        ferryx_hub_engine::inbox::decide(&pool, "r2", Class::Owner, "owner_must_act", None)
            .await
            .unwrap();

        // The next GitLab new-location mail: a judge that errors when asked proves the rule
        // decided it with no model call.
        mail(
            &pool,
            "n1",
            "GitLab <gitlab@mg.gitlab.com>",
            "gitlab.com sign-in from new location",
            Utc::now() - Duration::minutes(5),
        )
        .await;
        assert_eq!(triage(&pool, &Judge::forced("not_an_option")).await, 1);
        let (class, reason, _) = decision(&pool, "n1").await;
        assert_eq!(class, Class::Ignore.as_str());
        assert_eq!(reason, format!("muted:{}", rule.id));

        // The Google security alert is still delivered as the judge says.
        mail(
            &pool,
            "n2",
            GOOGLE,
            "Security alert",
            Utc::now() - Duration::minutes(4),
        )
        .await;
        assert_eq!(triage(&pool, &Judge::forced("owner_must_act")).await, 1);
        let (class, reason, _) = decision(&pool, "n2").await;
        assert_eq!(class, Class::Owner.as_str());
        assert_eq!(reason, "owner_must_act");
    }
