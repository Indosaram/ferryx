    use ferryx_hub_engine::report_rules::*;
    use sqlx::SqlitePool;
    use ferryx_hub_core::storage::WriteTx as _;
    use ferryx_hub_engine::inbox::{classify_pending, Class};
    use chrono::{DateTime, TimeDelta, Utc};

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

    async fn decision(pool: &SqlitePool, id: &str) -> (String, String) {
        sqlx::query_as("SELECT class, reason FROM inbox_decisions WHERE item_id = ?")
            .bind(id)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn triage(pool: &SqlitePool, judge: &ferryx_hub_engine::judge::Judge) -> usize {
        classify_pending(pool, judge, Utc::now(), "meta", |_id, _class| async move {
            Ok(None)
        })
        .await
        .unwrap()
    }

    const GITLAB: &str = "GitLab <gitlab@mg.gitlab.com>";
    const GITLAB_SIGN_IN: &str = "gitlab.com sign-in from new location";

    #[test]
    fn a_subject_stem_drops_digits_ids_and_urls() {
        assert_eq!(
            subject_stem("Your code 483920 for https://x.y/z ref 3f9a0c1d22 ").as_deref(),
            Some("your code for ref")
        );
        assert_eq!(
            normalize_sender("GitLab <GitLab@MG.gitlab.com>").as_deref(),
            Some("gitlab@mg.gitlab.com")
        );
    }

    #[tokio::test]
    async fn a_mute_rule_skips_the_judge() {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        let scope = scope_from_alert("mail", Some(GITLAB), Some(GITLAB_SIGN_IN), None);
        let rule = record(&pool, &scope, Effect::Mute, "이건 이제 그만 보내", None)
            .await
            .unwrap();
        mail(
            &pool,
            "m1",
            GITLAB,
            GITLAB_SIGN_IN,
            Utc::now() - TimeDelta::minutes(1),
        )
        .await;
        // A judge that errors when asked: the mute rule must decide without it.
        let judge = ferryx_hub_engine::judge::Judge::forced("not_an_option");
        assert_eq!(triage(&pool, &judge).await, 1);
        let (class, reason) = decision(&pool, "m1").await;
        assert_eq!(class, Class::Ignore.as_str());
        assert_eq!(reason, format!("muted:{}", rule.id));
    }

    #[tokio::test]
    async fn send_kind_supersedes_mute() {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        let scope = scope_from_alert("mail", Some(GITLAB), Some(GITLAB_SIGN_IN), None);
        let mute = record(&pool, &scope, Effect::Mute, "그만 보내", Some("m1"))
            .await
            .unwrap();
        let send = record(&pool, &scope, Effect::Send, "이건 다시 보내", Some("m2"))
            .await
            .unwrap();
        let active = active_rules(&pool).await.unwrap();
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].id, send.id);
        let closed = superseded(&pool, &send.id).await.unwrap();
        assert_eq!(closed.len(), 1);
        assert_eq!(closed[0].id, mute.id);
        assert!(closed[0].closed_at.is_some());
        let found = matching_rule(&pool, "mail", Some(GITLAB), Some(GITLAB_SIGN_IN), None)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(found.effect, Effect::Send);
        let text = confirmation_ko(&send, Some(&closed[0]));
        assert!(text.starts_with(
            "앞으로 gitlab@mg.gitlab.com의 'gitlab.com sign-in from new location' 메일 알림은 바로"
        ));
        assert!(text.contains("이전 규칙"));
        let muted = confirmation_ko(&mute, None);
        assert!(muted.contains("보내지 않습니다. 다시 받으시려면 '이건 다시 보내'라고 해 주세요."));
        assert!(!muted.contains("이전 규칙"));
        ferryx_hub_core::locale::with(ferryx_hub_core::locale::OwnerLocale::english_utc(), || {
            let text = confirmation_ko(&send, Some(&closed[0]));
            assert!(text.starts_with("From now on I'll send mail alerts from gitlab@mg.gitlab.com matching 'gitlab.com sign-in from new location' right away."), "{text}");
            assert!(text.contains("This replaces the earlier rule for mail alerts"));
            let muted = confirmation_ko(&mute, None);
            assert!(muted.starts_with("I won't send mail alerts"), "{muted}");
            assert!(!muted.chars().any(ferryx_hub_core::locale::is_hangul));
        });
        assert!(close(&pool, &send.id).await.unwrap());
        assert!(!close(&pool, &send.id).await.unwrap());
        assert!(active_rules(&pool).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn distinct_subject_rules_survive_and_latest_matching_scope_wins() {
        use ferryx_hub_engine::report_gate::{queue, Decision, Report, Salience};
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        let login = scope_from_alert("mail", Some(GITLAB), Some(GITLAB_SIGN_IN), None);
        let expiry = scope_from_alert("mail", Some(GITLAB), Some("Token expires"), None);
        record(&pool, &login, Effect::Mute, "stop login", None)
            .await
            .unwrap();
        record(&pool, &expiry, Effect::Mute, "stop expiry", None)
            .await
            .unwrap();
        assert_eq!(active_rules(&pool).await.unwrap().len(), 2);
        for subject in [GITLAB_SIGN_IN, "Token expires"] {
            assert_eq!(
                matching_rule(&pool, "mail", Some(GITLAB), Some(subject), None)
                    .await
                    .unwrap()
                    .unwrap()
                    .effect,
                Effect::Mute
            );
        }
        let all_mail = Scope {
            source: "mail".into(),
            sender_key: None,
            topic_key: None,
            pattern: None,
        };
        record(&pool, &all_mail, Effect::Mute, "stop mail", None)
            .await
            .unwrap();
        let exception = record(&pool, &login, Effect::Send, "send login", None)
            .await
            .unwrap();
        assert_eq!(active_rules(&pool).await.unwrap().len(), 2);
        let report = Report::new(
            "first",
            "mail",
            "inbox:first",
            Salience::Action,
            "확인이 필요한 메일입니다.",
        )
        .with_sender(GITLAB)
        .with_quote(GITLAB_SIGN_IN);
        assert_eq!(
            queue(&pool, "owner", &report, false).await.unwrap().0,
            Decision::Sent
        );
        assert_eq!(
            matching_rule(&pool, "mail", Some(GITLAB), Some(GITLAB_SIGN_IN), None)
                .await
                .unwrap()
                .unwrap()
                .id,
            exception.id
        );
        let other = Report::new(
            "other",
            "mail",
            "inbox:other",
            Salience::Action,
            "확인이 필요한 메일입니다.",
        )
        .with_sender(GITLAB)
        .with_quote("Token expires");
        assert_eq!(
            queue(&pool, "owner", &other, false).await.unwrap().0,
            Decision::Muted
        );
        let newest = record(&pool, &all_mail, Effect::Mute, "stop all again", None)
            .await
            .unwrap();
        assert_eq!(active_rules(&pool).await.unwrap().len(), 1);
        let later = Report::new(
            "later",
            "mail",
            "inbox:later",
            Salience::Action,
            "확인이 필요한 메일입니다.",
        )
        .with_sender(GITLAB)
        .with_quote(GITLAB_SIGN_IN);
        assert_eq!(
            queue(&pool, "owner", &later, false).await.unwrap().0,
            Decision::Muted
        );
        assert_eq!(
            matching_rule(&pool, "mail", Some(GITLAB), Some(GITLAB_SIGN_IN), None)
                .await
                .unwrap()
                .unwrap()
                .id,
            newest.id
        );
    }

    #[tokio::test]
    async fn once_objection_stores_no_rule() {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        assert!(is_task_only("이번만: 그만 보내"));
        assert!(is_task_only("once: stop sending this"));
        assert!(!is_task_only("이건 이제 그만 보내"));
        let scope = scope_from_alert("mail", Some(GITLAB), Some(GITLAB_SIGN_IN), None);
        let stored = object(
            &pool,
            &scope,
            Effect::Mute,
            "이번만: 그만 보내",
            Some("m1"),
            None,
        )
        .await
        .unwrap();
        assert!(stored.is_none());
        assert!(active_rules(&pool).await.unwrap().is_empty());
        let stored = object(
            &pool,
            &scope,
            Effect::Mute,
            "그만 보내",
            Some("m1"),
            Some("mhc_receipt_1"),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(stored.mhc_receipt.as_deref(), Some("mhc_receipt_1"));
    }

    #[tokio::test]
    async fn incident_2026_10_30() {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        let judge = ferryx_hub_engine::judge::Judge::forced("owner_must_act");
        let at = Utc::now() - TimeDelta::minutes(10);
        let google = ("Google <no-reply@accounts.google.com>", "Security alert");
        let gitlab_sign_in = (GITLAB, GITLAB_SIGN_IN);
        let gitlab_tokens = (
            GITLAB,
            "Your personal access tokens will expire in 30 days or less",
        );
        let namecheap = (
            "Namecheap <renewals@namecheap.com>",
            "indo, add funds before your auto-renewal fails",
        );
        let ferryx = ("Ferryx <login@mahobrowser.com>", "Sign in to Ferryx");
        let first = [
            ("r1", google),
            ("r2", gitlab_sign_in),
            ("r3", gitlab_tokens),
            ("r4", namecheap),
            ("r5", ferryx),
        ];
        for (id, (sender, subject)) in first {
            mail(&pool, id, sender, subject, at).await;
        }
        // No rules: every mail is delivered as the judge classified it.
        assert_eq!(triage(&pool, &judge).await, 5);
        for (id, _) in first {
            assert_eq!(
                decision(&pool, id).await,
                (String::from("owner"), String::from("owner_must_act"))
            );
        }

        // The owner mutes the GitLab sign-in kind on the delivered r2 alert.
        let scope = scope_from_alert("mail", Some(GITLAB), Some(GITLAB_SIGN_IN), None);
        let mute = record(
            &pool,
            &scope,
            Effect::Mute,
            "이건 이제 그만 보내",
            Some("r2"),
        )
        .await
        .unwrap();
        let at = Utc::now() - TimeDelta::minutes(5);
        mail(&pool, "n1", GITLAB, GITLAB_SIGN_IN, at).await;
        mail(&pool, "n2", google.0, google.1, at).await;
        mail(&pool, "n3", namecheap.0, namecheap.1, at).await;
        assert_eq!(triage(&pool, &judge).await, 3);
        assert_eq!(
            decision(&pool, "n1").await,
            (String::from("ignore"), format!("muted:{}", mute.id))
        );
        assert_eq!(decision(&pool, "n2").await.0, "owner");
        assert_eq!(decision(&pool, "n3").await.0, "owner");

        // "이건 다시 보내" restores GitLab.
        let send = record(&pool, &scope, Effect::Send, "이건 다시 보내", Some("n1"))
            .await
            .unwrap();
        mail(
            &pool,
            "s1",
            GITLAB,
            GITLAB_SIGN_IN,
            Utc::now() - TimeDelta::minutes(1),
        )
        .await;
        assert_eq!(triage(&pool, &judge).await, 1);
        let (class, reason) = decision(&pool, "s1").await;
        assert_eq!(class, "owner");
        assert!(reason.ends_with(&format!("send:{}", send.id)), "{reason}");
        assert_eq!(superseded(&pool, &send.id).await.unwrap()[0].id, mute.id);
    }
