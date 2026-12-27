    use ferryx_hub_engine::inbox_mail::*;

    fn message(email_id: &str, at: &str, category: Option<&str>) -> MailMessage {
        MailMessage {
            account_id: "acc".into(),
            account_email: "me@example.com".into(),
            email_id: email_id.into(),
            message_id: format!("<{email_id}@x>"),
            sender: "Sender <s@example.com>".into(),
            subject: "Subject".into(),
            snippet: "body".into(),
            received_at: DateTime::parse_from_rfc3339(at)
                .unwrap()
                .with_timezone(&Utc),
            category: category.map(str::to_owned),
            seq: email_id.trim_start_matches('e').parse().unwrap_or(0),
        }
    }

    #[test]
    fn items_carry_the_account_in_their_ref_and_advance_the_cursor() {
        let (items, cursor) = items_from(
            &[
                message("e1", "2026-12-01T10:00:00Z", None),
                message("e2", "2026-12-01T11:00:00Z", Some("promotion")),
            ],
            Some("2026-11-30T00:00:00Z"),
        );
        assert_eq!(items[0].source_ref, "acc:e1");
        assert_eq!(items[0].thread_ref.as_deref(), Some("<e1@x>"));
        assert_eq!(items[1].mail_categories, ["promotions"]);
        // A legacy date cursor becomes a sequence cursor.
        assert_eq!(cursor, "seq:2");
    }

    #[test]
    fn the_cursor_is_the_insert_sequence_not_the_date() {
        // e7 is future-dated and e9 is a late arrival dated before it: neither freezes nor
        // hides anything, and a later tie at the same second is not lost.
        let (items, cursor) = items_from(
            &[
                message("e7", "2099-01-01T00:00:00Z", None),
                message("e9", "2026-01-01T00:00:00Z", None),
            ],
            Some("seq:5"),
        );
        assert_eq!(cursor, "seq:9");
        assert!(
            items[0].received_at <= Utc::now(),
            "a future date is clamped"
        );
        assert_eq!(
            items_from(
                &[message("e3", "2026-01-01T00:00:00Z", None)],
                Some("seq:9")
            )
            .1,
            "seq:9"
        );
    }

    #[test]
    fn stored_cursors_parse_in_every_format() {
        assert_eq!(mail_cursor(None), MailCursor::Start);
        assert_eq!(mail_cursor(Some("")), MailCursor::Start);
        assert_eq!(mail_cursor(Some("seq:42")), MailCursor::Seq(42));
        assert_eq!(mail_cursor(Some("seq:x")), MailCursor::Start);
        assert_eq!(
            mail_cursor(Some("2026-12-01T11:00:00Z")),
            MailCursor::LegacyDate(
                DateTime::parse_from_rfc3339("2026-12-01T11:00:00Z")
                    .unwrap()
                    .with_timezone(&Utc)
            )
        );
        // A legacy cursor frozen in the future (a future-dated message) is pulled back to now.
        match mail_cursor(Some("2999-01-01T00:00:00Z")) {
            MailCursor::LegacyDate(at) => assert!(at <= Utc::now()),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn an_empty_batch_keeps_the_cursor() {
        assert_eq!(
            items_from(&[], Some("2026-11-30T00:00:00Z")).1,
            "2026-11-30T00:00:00Z"
        );
        assert_eq!(items_from(&[], Some("seq:4")).1, "seq:4");
        assert_eq!(items_from(&[], None).1, "");
    }

    #[tokio::test]
    async fn purging_an_account_removes_its_items_and_decisions_only() {
        let pool = ferryx_hub_engine::storage::memory().await.unwrap();
        let now = Utc::now().to_rfc3339();
        for (id, source, source_ref) in [
            ("mail:a:1", "mail", "a:1"),
            ("mail:ab:2", "mail", "ab:2"),
            ("mail:b:3", "mail", "b:3"),
            ("kakao:a:4", "kakao", "a:4"),
        ] {
            sqlx::query(
                "INSERT INTO inbox_items(id, source, source_ref, snippet, received_at, raw_hash, collected_at)
                 VALUES(?, ?, ?, 'x', ?, 'h', ?)",
            )
            .bind(id)
            .bind(source)
            .bind(source_ref)
            .bind(&now)
            .bind(&now)
            .execute(&pool)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO inbox_decisions(item_id, class, reason, status, decided_at) VALUES(?, 'fyi', 'r', 'open', ?)",
            )
            .bind(id)
            .bind(&now)
            .execute(&pool)
            .await
            .unwrap();
        }
        assert_eq!(purge_accounts(&pool, &["a".to_string()]).await.unwrap(), 1);
        let left: Vec<String> = sqlx::query_scalar("SELECT id FROM inbox_items ORDER BY id")
            .fetch_all(&pool)
            .await
            .unwrap();
        assert_eq!(left, ["kakao:a:4", "mail:ab:2", "mail:b:3"]);
        let decisions: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM inbox_decisions")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(decisions, 3);
    }

    #[test]
    fn item_ids_name_their_email() {
        assert_eq!(email_id_of("mail:acc:e1"), Some("e1"));
        assert_eq!(email_id_of("mail:legacy-thread"), None);
        assert_eq!(email_id_of("kakao:1"), None);
    }

    fn sample(email_id: &str, sender: &str, subject: &str, category: Option<&str>) -> MailMessage {
        MailMessage {
            sender: sender.into(),
            subject: subject.into(),
            snippet: "see the message".into(),
            ..message(email_id, "2026-12-14T01:00:00Z", category)
        }
    }

    async fn decision_of(pool: &sqlx::SqlitePool, id: &str) -> Option<(String, String)> {
        sqlx::query_as("SELECT class, reason FROM inbox_decisions WHERE item_id = ?")
            .bind(id)
            .fetch_optional(pool)
            .await
            .unwrap()
    }

    /// Collected mail with real sender and subject headers: a security or billing notice is an
    /// owner item, filed with no judge call; a newsletter is fyi; a mail the owner muted is left
    /// for triage, which applies his rule.
    #[tokio::test]
    async fn collected_security_mail_is_an_owner_item_and_a_newsletter_is_fyi() {
        let pool = ferryx_hub_engine::storage::memory().await.unwrap();
        let rules = ferryx_hub_engine::inbox_prefilter::PrefilterRules::default();
        let notification = Some("notification");
        let muted = "Muted Vendor <billing@vendor.example>";
        let (items, _) = items_from(
            &[
                sample(
                    "e1",
                    "Railway <team@railway.app>",
                    "Security Incident Notification",
                    notification,
                ),
                sample(
                    "e2",
                    "GitHub <noreply@github.com>",
                    "[GitHub] Payment failed for your account",
                    notification,
                ),
                sample(
                    "e3",
                    "Weekly <newsletter@brand.example>",
                    "This week in tools",
                    None,
                ),
                sample("e4", muted, "Invoice 42", None),
            ],
            None,
        );
        ferryx_hub_engine::report_rules::record(
            &pool,
            &ferryx_hub_engine::report_rules::scope_from_alert("mail", Some(muted), None, None),
            ferryx_hub_engine::report_rules::Effect::Mute,
            "stop these",
            None,
        )
        .await
        .unwrap();
        let committed = ferryx_hub_engine::inbox_sources::commit_with_rules(&pool, &items, &rules)
            .await
            .unwrap();
        assert_eq!(committed, 4);
        let owner = Some(("owner".to_owned(), "account-critical mail".to_owned()));
        assert_eq!(decision_of(&pool, "mail:acc:e1").await, owner);
        assert_eq!(decision_of(&pool, "mail:acc:e2").await, owner);
        assert_eq!(
            decision_of(&pool, "mail:acc:e3").await,
            Some(("fyi".to_owned(), "direct notification mail".to_owned()))
        );
        assert_eq!(
            decision_of(&pool, "mail:acc:e4").await,
            None,
            "the owner's mute decides in triage"
        );
    }

    /// "Surfaced to the owner" is recorded only once his alert went out: not while the item is
    /// only an owner decision, not when the report gate held the alert back, only after the
    /// transport delivered it.
    #[tokio::test]
    async fn a_vendor_reply_is_recorded_surfaced_only_after_its_alert_was_delivered() {
        let pool = ferryx_hub_engine::storage::memory().await.unwrap();
        let now = ferryx_hub_engine::storage::now_rfc3339();
        sqlx::query(
            "INSERT INTO inbox_items(id, source, source_ref, author, title, snippet, received_at, raw_hash, collected_at)
             VALUES('mail:acc:v1', 'mail', 'acc:v1', 'Vendor <sales@vendor.example>', 'Re: purchase order', 'we can ship', ?, 'h', ?)",
        )
        .bind(&now)
        .bind(&now)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO action_loop_outcomes(item_key, kind, source, line, status, attempts, enqueued_at, updated_at)
             VALUES('inbox:mail:acc:v1', 'inbox', 'mail', 'Vendor reply', 'enqueued', 1, ?, ?)",
        )
        .bind(&now)
        .bind(&now)
        .execute(&pool)
        .await
        .unwrap();
        let record = |status: &'static str, detail: &'static str, told_owner: bool| {
            let pool = pool.clone();
            async move {
                ferryx_hub_engine::autonomy::record_outcome(
                    &pool,
                    "inbox:mail:acc:v1",
                    status,
                    None,
                    Some(detail),
                    told_owner,
                    &ferryx_hub_engine::autonomy::Readback::from_env(),
                )
                .await
            }
        };
        let set_state = |state: &'static str| {
            let pool = pool.clone();
            let now = now.clone();
            async move {
                sqlx::query(
                    "INSERT INTO delivery_obligations(id, state, body, updated_at)
                     VALUES(?, ?, 'held', ?) ON CONFLICT(id) DO UPDATE SET state = excluded.state",
                )
                .bind(format!(
                    "{}mail:acc:v1",
                    ferryx_hub_engine::owner_alert::OBLIGATION_PREFIX
                ))
                .bind(state)
                .bind(now)
                .execute(&pool)
                .await
                .unwrap();
            }
        };
        let told = |status| record(status, "surfaced to owner", true);
        assert!(told("executed").await.is_err(), "no alert at all");
        assert!(
            told("failed").await.is_err(),
            "the claim is checked whatever the status"
        );
        set_state("suppressed").await;
        assert!(told("executed").await.is_err(), "the gate held it back");
        set_state("pending").await;
        assert!(told("executed").await.is_err(), "queued, not delivered");
        // An honest outcome that does not claim the owner was told passes.
        record("failed", "owner not told: alert still queued", false)
            .await
            .unwrap();
        set_state("delivered").await;
        told("executed").await.unwrap();
        let detail: String = sqlx::query_scalar(
            "SELECT detail FROM action_loop_outcomes WHERE item_key = 'inbox:mail:acc:v1'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(detail, "surfaced to owner");
    }

    #[test]
    fn a_zele_cursor_reads_as_unix_seconds() {
        assert_eq!(
            cursor_instant(Some("1764583200")).unwrap().to_rfc3339(),
            "2025-12-01T10:00:00+00:00"
        );
        assert_eq!(
            cursor_instant(Some("2026-12-01T11:00:00+00:00"))
                .unwrap()
                .to_rfc3339(),
            "2026-12-01T11:00:00+00:00"
        );
        assert!(cursor_instant(None).is_none());
    }
