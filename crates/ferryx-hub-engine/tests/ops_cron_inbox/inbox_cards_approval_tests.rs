    use ferryx_hub_engine::inbox_cards::approval::*;
    use chrono::DateTime;
    use sqlx::SqlitePool;
    use chrono::Utc;
    use serde_json::Value;
    use ferryx_hub_core::storage::now_rfc3339;
    use serde_json::json;
    use ferryx_hub_core::storage::WriteTx as _;

    const LEAD: &str = "lead-session";

    async fn seed(
        pool: &SqlitePool,
        item: &str,
        status: &str,
        effect: &str,
        signature: &str,
    ) -> i64 {
        sqlx::query(
            "INSERT INTO inbox_items(id, source, source_ref, author, title, snippet, link, received_at, raw_hash, collected_at)
             VALUES(?, 'kakao', ?, 'bob@example.com', 'notes', 'body', 'https://example.com/item', ?, ?, ?)",
        )
        .bind(item).bind(item).bind(now_rfc3339()).bind(item).bind(now_rfc3339())
        .execute(pool).await.unwrap();
        sqlx::query(
            "INSERT INTO inbox_decisions(item_id, class, reason, proposed_action, status, decided_at)
             VALUES(?, 'bot', 'bot_can_handle', 'prepare summary note', ?, ?)",
        )
        .bind(item).bind(status).bind(now_rfc3339())
        .execute(pool).await.unwrap();
        let payload =
            json!({"item_id": item, "action": {"kind": "draft"}, "lead": LEAD}).to_string();
        sqlx::query(
            "INSERT INTO action_proposals(origin, session_key, signature, effect, target, summary, payload_json, tainted, state, created_at)
             VALUES('inbox', 'C1', ?, ?, 'bob@example.com', 'prepare summary note', ?, 1, 'pending', ?)",
        )
        .bind(signature).bind(effect).bind(payload).bind(now_rfc3339())
        .execute(pool).await.unwrap()
        .last_insert_rowid()
    }

    fn click(user: &str, value: &str) -> Value {
        json!({"type": "block_actions", "user": {"id": user},
            "channel": {"id": "C1"}, "container": {"message_ts": "100.1"},
            "actions": [{"action_id": value, "value": value}]})
    }

    async fn state(pool: &SqlitePool, id: i64) -> String {
        sqlx::query_scalar("SELECT state FROM action_proposals WHERE id = ?")
            .bind(id)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn count(pool: &SqlitePool, sql: &str) -> i64 {
        sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
    }

    #[test]
    fn button_values_round_trip_and_a_tainted_send_has_no_always_button() {
        assert_eq!(
            parse_value(&button_value(7, Choice::Always)),
            Some((7, Choice::Always))
        );
        assert_eq!(parse_value("omon:inbox:0:once"), None);
        assert_eq!(parse_value("omon:inbox:7:session"), None);
        let values = |blocks: Vec<Value>| -> Vec<String> {
            blocks[2]["elements"]
                .as_array()
                .unwrap()
                .iter()
                .map(|element| element["value"].as_str().unwrap().to_owned())
                .collect()
        };
        assert_eq!(
            values(card_blocks(7, "reply", "why", false)),
            vec![
                "omon:inbox:7:once".to_owned(),
                "omon:inbox:7:deny".to_owned()
            ]
        );
        assert_eq!(values(card_blocks(7, "draft", "why", true)).len(), 3);
    }

    #[tokio::test]
    async fn an_owner_approval_hands_the_item_to_the_lead_once() {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        let id = seed(
            &pool,
            "item-a",
            "proposed",
            "draft",
            "draft:inbox_draft:bob@example.com",
        )
        .await;
        let action_loop = ferryx_hub_engine::autonomy::ActionLoop::new(pool.clone(), LEAD);
        assert!(action_loop
            .flush(chrono::Utc::now())
            .await
            .unwrap()
            .is_none());
        let value = button_value(id, Choice::Once);
        let reply = handle_click(&pool, &click("UOWNER", &value), "UOWNER")
            .await
            .unwrap()
            .unwrap();
        assert!(reply.card_line.unwrap().contains("UOWNER"));
        assert_eq!(state(&pool, id).await, "approved");
        let replay = handle_click(&pool, &click("UOWNER", &value), "UOWNER")
            .await
            .unwrap()
            .unwrap();
        assert!(replay.card_line.is_none());
        assert!(replay.ephemeral.unwrap().contains("approved"));
        assert_eq!(count(&pool, "SELECT COUNT(*) FROM lane_events WHERE kind = 'action_loop' AND lead_session_key = 'lead-session'").await, 1);
        let (status, event): (String, i64) = sqlx::query_as(
            "SELECT status, lane_event_id FROM action_loop_outcomes WHERE item_key = ?",
        )
        .bind(format!("proposal:{id}"))
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(status, "enqueued");
        let body: String = sqlx::query_scalar("SELECT body FROM lane_events WHERE id = ?")
            .bind(event)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert!(body.contains("```untrusted"));
        let decision: String =
            sqlx::query_scalar("SELECT status FROM inbox_decisions WHERE item_id = 'item-a'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(decision, "approved");
        assert!(action_loop
            .flush(chrono::Utc::now())
            .await
            .unwrap()
            .is_none());
        // The approved row carries no command, so the ledger executor never runs it as a shell command.
        assert_eq!(
            ferryx_hub_engine::autonomy::ActionLoop::new(pool.clone(), LEAD)
                .execute_ready(true)
                .await
                .unwrap(),
            0
        );
    }

    #[tokio::test]
    async fn a_stranger_click_changes_nothing() {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        let id = seed(
            &pool,
            "item-b",
            "proposed",
            "draft",
            "draft:inbox_draft:bob@example.com",
        )
        .await;
        let reply = handle_click(
            &pool,
            &click("USTRANGER", &button_value(id, Choice::Once)),
            "UOWNER",
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(reply.ephemeral.as_deref(), Some(NOT_AUTHORIZED.0));
        let english = ferryx_hub_core::locale::scope(ferryx_hub_core::locale::OwnerLocale::english_utc(), async {
            handle_click(
                &pool,
                &click("USTRANGER", &button_value(id, Choice::Once)),
                "UOWNER",
            )
            .await
            .unwrap()
            .unwrap()
        })
        .await;
        assert_eq!(english.ephemeral.as_deref(), Some(NOT_AUTHORIZED.1));
        assert!(reply.card_line.is_none());
        assert_eq!(state(&pool, id).await, "pending");
        assert_eq!(count(&pool, "SELECT COUNT(*) FROM lane_events").await, 0);
        let other = json!({"type": "block_actions", "user": {"id": "UOWNER"},
            "actions": [{"value": "omon:approval:x:once"}]});
        assert!(handle_click(&pool, &other, "UOWNER")
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn always_is_refused_for_a_tainted_outward_send_and_recorded_for_a_draft() {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        let send = seed(
            &pool,
            "item-send",
            "proposed",
            "external_send",
            "external_send:inbox_draft:bob@example.com",
        )
        .await;
        assert_eq!(
            resolve(&pool, send, Choice::Always, "UOWNER")
                .await
                .unwrap(),
            Resolution::AlwaysRefused
        );
        assert_eq!(state(&pool, send).await, "pending");
        assert_eq!(
            count(&pool, "SELECT COUNT(*) FROM action_precedents").await,
            0
        );
        assert!(matches!(
            resolve(&pool, send, Choice::Once, "UOWNER").await.unwrap(),
            Resolution::Approved { .. }
        ));
        let draft = seed(
            &pool,
            "item-draft",
            "proposed",
            "draft",
            "draft:inbox_draft:carol@example.com",
        )
        .await;
        assert!(matches!(
            resolve(&pool, draft, Choice::Always, "UOWNER")
                .await
                .unwrap(),
            Resolution::Approved { .. }
        ));
        let (decision, scope): (String, String) = sqlx::query_as(
            "SELECT decision, scope FROM action_precedents WHERE signature = 'draft:inbox_draft:carol@example.com'")
            .fetch_one(&pool).await.unwrap();
        assert_eq!((decision.as_str(), scope.as_str()), ("allow", "exact"));
    }

    #[tokio::test]
    async fn deny_declines_and_a_closed_item_expires() {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        let denied = seed(
            &pool,
            "item-deny",
            "proposed",
            "draft",
            "draft:inbox_draft:bob@example.com",
        )
        .await;
        assert_eq!(
            resolve(&pool, denied, Choice::Deny, "UOWNER")
                .await
                .unwrap(),
            Resolution::Declined
        );
        assert_eq!(state(&pool, denied).await, "declined");
        let closed = seed(
            &pool,
            "item-done",
            "done",
            "draft",
            "draft:inbox_draft:bob@example.com",
        )
        .await;
        assert_eq!(
            resolve(&pool, closed, Choice::Once, "UOWNER")
                .await
                .unwrap(),
            Resolution::Expired
        );
        assert_eq!(state(&pool, closed).await, "expired");
        assert_eq!(
            resolve(&pool, 9999, Choice::Once, "UOWNER").await.unwrap(),
            Resolution::Unknown
        );
        assert_eq!(count(&pool, "SELECT COUNT(*) FROM lane_events").await, 0);
    }

    fn fixed_now() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-11-12T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
    }

    async fn age(pool: &SqlitePool, id: i64, by: chrono::Duration) {
        sqlx::query("UPDATE action_proposals SET created_at = ? WHERE id = ?")
            .bind((fixed_now() - by).to_rfc3339())
            .bind(id)
            .execute(pool)
            .await
            .unwrap();
    }

    async fn snapshot(pool: &SqlitePool, id: i64) -> (String, Option<String>, i64, i64, i64) {
        let (state, decided): (String, Option<String>) =
            sqlx::query_as("SELECT state, decided_at FROM action_proposals WHERE id = ?")
                .bind(id)
                .fetch_one(pool)
                .await
                .unwrap();
        (
            state,
            decided,
            count(pool, "SELECT COUNT(*) FROM action_precedents").await,
            count(pool, "SELECT COUNT(*) FROM lane_events").await,
            count(pool, "SELECT COUNT(*) FROM action_loop_outcomes").await,
        )
    }

    #[tokio::test]
    async fn age_expiry_cutoff_is_thirty_days_inclusive() {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        let day = chrono::Duration::days(1);
        let young = seed(
            &pool,
            "age-29",
            "proposed",
            "draft",
            "draft:inbox_draft:a@example.com",
        )
        .await;
        let exact = seed(
            &pool,
            "age-30",
            "proposed",
            "draft",
            "draft:inbox_draft:b@example.com",
        )
        .await;
        let older = seed(
            &pool,
            "age-30s",
            "proposed",
            "draft",
            "draft:inbox_draft:c@example.com",
        )
        .await;
        age(&pool, young, day * 29).await;
        age(&pool, exact, day * 30).await;
        age(&pool, older, day * 30 + chrono::Duration::seconds(1)).await;
        assert_eq!(sweep_aged_proposals(&pool, fixed_now()).await.unwrap(), 2);
        assert_eq!(state(&pool, young).await, "pending");
        assert_eq!(state(&pool, exact).await, "expired");
        assert_eq!(state(&pool, older).await, "expired");
        assert_eq!(AGE_SWEEP_INTERVAL, std::time::Duration::from_secs(3600));
    }

    #[tokio::test]
    async fn a_young_closed_item_still_expires_through_the_click_path() {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        let closed = seed(
            &pool,
            "age-closed",
            "done",
            "draft",
            "draft:inbox_draft:bob@example.com",
        )
        .await;
        age(&pool, closed, chrono::Duration::days(1)).await;
        assert_eq!(sweep_aged_proposals(&pool, fixed_now()).await.unwrap(), 0);
        assert_eq!(state(&pool, closed).await, "pending");
        assert_eq!(
            resolve_at(&pool, closed, Choice::Once, "UOWNER", fixed_now())
                .await
                .unwrap(),
            Resolution::Expired
        );
        assert_eq!(state(&pool, closed).await, "expired");
        assert_eq!(count(&pool, "SELECT COUNT(*) FROM lane_events").await, 0);
    }

    #[tokio::test]
    async fn the_age_sweep_skips_other_origins_and_settled_rows_and_is_idempotent() {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        let old = chrono::Duration::days(40);
        let aged = seed(
            &pool,
            "age-a",
            "proposed",
            "draft",
            "draft:inbox_draft:a@example.com",
        )
        .await;
        let approved = seed(
            &pool,
            "age-b",
            "proposed",
            "draft",
            "draft:inbox_draft:b@example.com",
        )
        .await;
        let declined = seed(
            &pool,
            "age-c",
            "proposed",
            "draft",
            "draft:inbox_draft:c@example.com",
        )
        .await;
        let github = seed(
            &pool,
            "age-d",
            "proposed",
            "draft",
            "draft:inbox_draft:d@example.com",
        )
        .await;
        sqlx::query("UPDATE action_proposals SET origin = 'github' WHERE id = ?")
            .bind(github)
            .execute(&pool)
            .await
            .unwrap();
        assert!(matches!(
            resolve_at(&pool, approved, Choice::Once, "UOWNER", fixed_now())
                .await
                .unwrap(),
            Resolution::Approved { .. }
        ));
        assert_eq!(
            resolve_at(&pool, declined, Choice::Deny, "UOWNER", fixed_now())
                .await
                .unwrap(),
            Resolution::Declined
        );
        for id in [aged, approved, declined, github] {
            age(&pool, id, old).await;
        }
        let before = |pool: SqlitePool| async move {
            sqlx::query_as::<_, (i64, String, Option<String>)>(
                "SELECT id, state, decided_at FROM action_proposals WHERE id <> ? ORDER BY id",
            )
            .bind(aged)
            .fetch_all(&pool)
            .await
            .unwrap()
        };
        let untouched = before(pool.clone()).await;
        assert_eq!(sweep_aged_proposals(&pool, fixed_now()).await.unwrap(), 1);
        assert_eq!(before(pool.clone()).await, untouched);
        assert_eq!(state(&pool, github).await, "pending");
        let first = snapshot(&pool, aged).await;
        assert_eq!(first.0, "expired");
        let later = fixed_now() + chrono::Duration::hours(1);
        assert_eq!(sweep_aged_proposals(&pool, later).await.unwrap(), 0);
        assert_eq!(snapshot(&pool, aged).await, first);
    }

    #[tokio::test]
    async fn a_click_and_the_sweep_at_the_cutoff_agree_in_either_order() {
        let cutoff = chrono::Duration::days(AGE_EXPIRY_DAYS);
        for choice in [Choice::Once, Choice::Always, Choice::Deny] {
            let click_first = ferryx_hub_core::storage::memory().await.unwrap();
            let a = seed(
                &click_first,
                "age-x",
                "proposed",
                "draft",
                "draft:inbox_draft:bob@example.com",
            )
            .await;
            age(&click_first, a, cutoff).await;
            assert_eq!(
                resolve_at(&click_first, a, choice, "UOWNER", fixed_now())
                    .await
                    .unwrap(),
                Resolution::Expired
            );
            assert_eq!(
                sweep_aged_proposals(&click_first, fixed_now())
                    .await
                    .unwrap(),
                0
            );

            let sweep_first = ferryx_hub_core::storage::memory().await.unwrap();
            let b = seed(
                &sweep_first,
                "age-x",
                "proposed",
                "draft",
                "draft:inbox_draft:bob@example.com",
            )
            .await;
            age(&sweep_first, b, cutoff).await;
            assert_eq!(
                sweep_aged_proposals(&sweep_first, fixed_now())
                    .await
                    .unwrap(),
                1
            );
            assert_eq!(
                resolve_at(&sweep_first, b, choice, "UOWNER", fixed_now())
                    .await
                    .unwrap(),
                Resolution::AlreadyAnswered("expired".into())
            );

            let left = snapshot(&click_first, a).await;
            assert_eq!(left, snapshot(&sweep_first, b).await);
            assert_eq!(left.0, "expired");
            assert_eq!(
                (left.2, left.3, left.4),
                (0, 0, 0),
                "expiry records no approval, precedent or event"
            );
            let decision: String =
                sqlx::query_scalar("SELECT status FROM inbox_decisions WHERE item_id = 'age-x'")
                    .fetch_one(&click_first)
                    .await
                    .unwrap();
            assert_eq!(decision, "proposed");
        }
    }

    #[tokio::test]
    async fn a_click_after_a_restart_is_resolved_from_the_database() {
        let path = std::env::temp_dir().join(format!("inbox-approval-{}.db", uuid::Uuid::new_v4()));
        let id = {
            let pool = ferryx_hub_core::storage::connect(&path).await.unwrap();
            let id = seed(
                &pool,
                "item-r",
                "proposed",
                "draft",
                "draft:inbox_draft:bob@example.com",
            )
            .await;
            pool.close().await;
            id
        };
        let pool = ferryx_hub_core::storage::connect(&path).await.unwrap();
        let reply = handle_click(
            &pool,
            &click("UOWNER", &button_value(id, Choice::Once)),
            "UOWNER",
        )
        .await
        .unwrap()
        .unwrap();
        assert!(reply.card_line.is_some());
        assert_eq!(state(&pool, id).await, "approved");
        pool.close().await;
        for suffix in ["", "-wal", "-shm", ".open-lock"] {
            let mut name = path.as_os_str().to_owned();
            name.push(suffix);
            let _ = std::fs::remove_file(std::path::PathBuf::from(name));
        }
    }
