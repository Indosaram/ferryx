    use ferryx_hub_engine::supervisor::project_memory::*;
    use sqlx::SqlitePool;
    use serde_json::json;
    use ferryx_hub_engine::supervisor::{create_project, ensure_identity};

    const OWNER: &str = "desktop:owner";
    const REPO_X: &str = "github.com/example/x";
    const REPO_Y: &str = "github.com/example/y";

    struct Fixture {
        pool: SqlitePool,
        supervisor_id: String,
        x: String,
        y: String,
    }

    async fn fixture() -> Fixture {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        let identity = ensure_identity(&pool, OWNER).await.unwrap();
        let x = create_project(&pool, &identity.supervisor_id, "x", REPO_X)
            .await
            .unwrap();
        let y = create_project(&pool, &identity.supervisor_id, "y", REPO_Y)
            .await
            .unwrap();
        Fixture {
            pool,
            supervisor_id: identity.supervisor_id,
            x: x.project_id,
            y: y.project_id,
        }
    }

    struct Row<'a> {
        source: &'a str,
        adapter: &'a str,
        action: &'a str,
        project: Option<&'a str>,
        body: &'a str,
        target: Option<&'a str>,
        receipt: Option<&'a str>,
        state: &'a str,
        at: &'a str,
    }

    impl Default for Row<'_> {
        fn default() -> Self {
            Row {
                source: "desktop:t1",
                adapter: "desktop",
                action: "teach",
                project: None,
                body: "",
                target: None,
                receipt: None,
                state: "applied",
                at: "2026-11-11T00:00:00Z",
            }
        }
    }

    async fn insert(fixture: &Fixture, row: Row<'_>) {
        sqlx::query(
            "INSERT INTO supervisor_memory_sources(source_id, supervisor_id, owner_principal,
                source_adapter, source_message_id, action, project_id, body, body_sha256,
                target_receipt_id, receipt_id, state, created_at, updated_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(row.source)
        .bind(&fixture.supervisor_id)
        .bind(OWNER)
        .bind(row.adapter)
        .bind(row.source)
        .bind(row.action)
        .bind(row.project)
        .bind(row.body)
        .bind("0".repeat(64))
        .bind(row.target)
        .bind(row.receipt)
        .bind(row.state)
        .bind(row.at)
        .bind(row.at)
        .execute(&fixture.pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn project_items_returns_the_owner_teach_of_this_project() {
        let fixture = fixture().await;
        insert(
            &fixture,
            Row {
                project: Some(&fixture.x),
                body: "In project github.com/example/x: use bun not npm",
                receipt: Some("r1"),
                ..Row::default()
            },
        )
        .await;
        assert_eq!(
            project_items(&fixture.pool, REPO_X).await.unwrap(),
            ["In project github.com/example/x: use bun not npm"]
        );
    }

    #[tokio::test]
    async fn another_project_item_never_appears() {
        let fixture = fixture().await;
        insert(
            &fixture,
            Row {
                source: "desktop:x",
                project: Some(&fixture.x),
                body: "x rule",
                receipt: Some("rx"),
                ..Row::default()
            },
        )
        .await;
        insert(
            &fixture,
            Row {
                source: "desktop:y",
                project: Some(&fixture.y),
                body: "y rule",
                receipt: Some("ry"),
                ..Row::default()
            },
        )
        .await;
        // An unscoped (global) item belongs to no project either.
        insert(
            &fixture,
            Row {
                source: "desktop:g",
                body: "global rule",
                receipt: Some("rg"),
                ..Row::default()
            },
        )
        .await;
        assert_eq!(
            project_items(&fixture.pool, REPO_X).await.unwrap(),
            ["x rule"]
        );
        assert_eq!(
            project_items(&fixture.pool, REPO_Y).await.unwrap(),
            ["y rule"]
        );
        assert!(project_items(&fixture.pool, "github.com/example/z")
            .await
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn a_non_owner_adapter_item_never_appears() {
        let fixture = fixture().await;
        insert(
            &fixture,
            Row {
                source: "import:s1",
                adapter: "import",
                project: Some(&fixture.x),
                body: "imported text",
                receipt: Some("ri"),
                ..Row::default()
            },
        )
        .await;
        assert!(project_items(&fixture.pool, REPO_X)
            .await
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn project_items_serves_every_live_state_and_no_other() {
        let fixture = fixture().await;
        for state in [
            "accepted",
            "pending",
            "failed",
            "forgotten",
            "corrected",
            "ingested",
            "persisted",
            "applied",
        ] {
            let source = format!("desktop:{state}");
            let receipt = format!("r-{state}");
            insert(
                &fixture,
                Row {
                    source: &source,
                    project: Some(&fixture.x),
                    body: state,
                    receipt: Some(&receipt),
                    state,
                    ..Row::default()
                },
            )
            .await;
        }
        let mut items = project_items(&fixture.pool, REPO_X).await.unwrap();
        items.sort();
        let mut live: Vec<String> = LIVE_RECEIPT_STATES
            .iter()
            .map(|state| (*state).to_owned())
            .collect();
        live.sort();
        assert_eq!(items, live);
    }

    /// The engine stand-in answers a teach and a correction the way the pinned mhc 2026.11.x
    /// does: the new receipt is `persisted` (its commit is what settles it), a correction's
    /// answer carries the replaced receipt as `corrected`. Nothing here writes a state; the
    /// rows under test are exactly what `memory.rs` stores from these answers.
    struct PersistingMemory;

    #[async_trait::async_trait]
    impl ferryx_hub_engine::supervisor::memory::OwnerMemory for PersistingMemory {
        async fn memory_request(
            &self,
            name: &str,
            data: serde_json::Value,
        ) -> Result<serde_json::Value, ferryx_hub_engine::supervisor::memory::MemoryRequestError> {
            let receipt = format!("rcpt-{}", data["sourceId"].as_str().unwrap_or_default());
            let mut answer = serde_json::json!({"changed": true,
                "receipt": {"receiptId": receipt, "state": "persisted", "applied": []}});
            if name == "memory_correct" {
                answer["corrected"] = data["receiptId"].clone();
            }
            Ok(answer)
        }

        async fn ingest_owner_text(
            &self,
            _source_message_id: &str,
            _text: &str,
        ) -> Result<
            ferryx_hub_engine::supervisor::memory::IngestOutcome,
            ferryx_hub_engine::supervisor::fault::SupervisorFault,
        > {
            Ok(ferryx_hub_engine::supervisor::memory::IngestOutcome::Duplicate)
        }
    }

    #[tokio::test]
    async fn project_items_serves_a_teach_the_engine_persisted() {
        use ferryx_hub_engine::supervisor::request::{handle, RequestContext};
        let fixture = fixture().await;
        let context = RequestContext {
            principal: OWNER.into(),
            adapter: ferryx_hub_engine::supervisor::ChannelProvider::CLI,
            channel_binding_id: None,
            control: None,
            memory: Some(std::sync::Arc::new(PersistingMemory)
                as std::sync::Arc<dyn ferryx_hub_engine::supervisor::memory::OwnerMemory>),
            runtime: ferryx_hub_engine::supervisor::SupervisorRuntime::of_test_thread(),
        };
        let taught = handle(
            &fixture.pool,
            &context,
            serde_json::json!({"requestId": "t1", "projectId": fixture.x, "action": "teach",
                "payload": {"text": "use npm"}}),
        )
        .await
        .unwrap();
        assert_eq!(taught["memory"]["state"], "persisted");
        assert_eq!(
            project_items(&fixture.pool, REPO_X).await.unwrap(),
            ["In project github.com/example/x: use npm"]
        );
        set_injection(&fixture.pool, REPO_X, true).await.unwrap();
        assert!(agent_memory_block(&fixture.pool, REPO_X)
            .await
            .unwrap()
            .is_some());
        // A correction through the same path replaces it; the old receipt's row drops out.
        let receipt = taught["memory"]["receiptId"].as_str().unwrap().to_owned();
        handle(
            &fixture.pool,
            &context,
            serde_json::json!({"requestId": "c1", "projectId": fixture.x, "action": "teach",
                "payload": {"text": "use bun", "replaces": receipt}}),
        )
        .await
        .unwrap();
        assert_eq!(
            project_items(&fixture.pool, REPO_X).await.unwrap(),
            ["In project github.com/example/x: use bun"]
        );
        assert!(project_items(&fixture.pool, REPO_Y)
            .await
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn an_ingest_row_never_appears() {
        let fixture = fixture().await;
        for (source, state) in [("slack:m1", "ingested"), ("slack:m2", "applied")] {
            insert(
                &fixture,
                Row {
                    source,
                    adapter: "slack",
                    action: "ingest",
                    project: Some(&fixture.x),
                    body: "owner chat text",
                    state,
                    ..Row::default()
                },
            )
            .await;
        }
        // A teach the engine never persisted (pending, failed) is not an item either.
        for (source, state) in [("desktop:p", "pending"), ("desktop:f", "failed")] {
            insert(
                &fixture,
                Row {
                    source,
                    project: Some(&fixture.x),
                    body: "not applied",
                    state,
                    ..Row::default()
                },
            )
            .await;
        }
        assert!(project_items(&fixture.pool, REPO_X)
            .await
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn a_corrected_item_shows_only_its_replacement() {
        let fixture = fixture().await;
        insert(
            &fixture,
            Row {
                source: "desktop:t1",
                project: Some(&fixture.x),
                body: "use npm",
                receipt: Some("r1"),
                state: "corrected",
                at: "2026-11-11T00:00:00Z",
                ..Row::default()
            },
        )
        .await;
        insert(
            &fixture,
            Row {
                source: "desktop:c1",
                action: "correct",
                project: Some(&fixture.x),
                body: "use bun",
                target: Some("r1"),
                receipt: Some("r2"),
                at: "2026-11-11T00:01:00Z",
                ..Row::default()
            },
        )
        .await;
        assert_eq!(
            project_items(&fixture.pool, REPO_X).await.unwrap(),
            ["use bun"]
        );
        // Even a live teach row drops out once a correction targets it.
        insert(
            &fixture,
            Row {
                source: "desktop:t3",
                project: Some(&fixture.x),
                body: "deploy on fridays",
                receipt: Some("r3"),
                at: "2026-11-11T00:02:00Z",
                ..Row::default()
            },
        )
        .await;
        insert(
            &fixture,
            Row {
                source: "desktop:f3",
                action: "forget",
                body: "",
                target: Some("r3"),
                receipt: Some("r3"),
                state: "forgotten",
                at: "2026-11-11T00:03:00Z",
                ..Row::default()
            },
        )
        .await;
        assert_eq!(
            project_items(&fixture.pool, REPO_X).await.unwrap(),
            ["use bun"]
        );
    }

    #[tokio::test]
    async fn project_items_keeps_the_newest_eight_oldest_first() {
        let fixture = fixture().await;
        for n in 0..10 {
            let source = format!("desktop:t{n}");
            let body = format!("rule {n}");
            let receipt = format!("r{n}");
            let at = format!("2026-11-11T00:{n:02}:00Z");
            insert(
                &fixture,
                Row {
                    source: &source,
                    project: Some(&fixture.x),
                    body: &body,
                    receipt: Some(&receipt),
                    at: &at,
                    ..Row::default()
                },
            )
            .await;
        }
        let items = project_items(&fixture.pool, REPO_X).await.unwrap();
        assert_eq!(items.len(), MAX_ITEMS);
        assert_eq!(items.first().map(String::as_str), Some("rule 2"));
        assert_eq!(items.last().map(String::as_str), Some("rule 9"));
    }

    #[tokio::test]
    async fn project_items_switch_is_off_by_default_and_gives_no_block() {
        let fixture = fixture().await;
        insert(
            &fixture,
            Row {
                project: Some(&fixture.x),
                body: "use bun not npm",
                receipt: Some("r1"),
                ..Row::default()
            },
        )
        .await;
        assert!(!injection_enabled(&fixture.pool, REPO_X).await.unwrap());
        assert!(!any_injection_enabled(&fixture.pool).await.unwrap());
        assert_eq!(
            agent_memory_block(&fixture.pool, REPO_X).await.unwrap(),
            None
        );
        set_injection(&fixture.pool, REPO_X, true).await.unwrap();
        assert!(any_injection_enabled(&fixture.pool).await.unwrap());
        let block = agent_memory_block(&fixture.pool, REPO_X)
            .await
            .unwrap()
            .expect("switch on");
        assert!(block.contains("\n- use bun not npm\n"), "{block}");
        // The other project's switch stays off, and turning X off again empties it.
        assert_eq!(
            agent_memory_block(&fixture.pool, REPO_Y).await.unwrap(),
            None
        );
        set_injection(&fixture.pool, REPO_X, false).await.unwrap();
        assert_eq!(
            agent_memory_block(&fixture.pool, REPO_X).await.unwrap(),
            None
        );
        let switches = project_switches(&fixture.pool).await.unwrap();
        assert_eq!(
            switches
                .iter()
                .map(|s| (s.repo_identity.as_str(), s.enabled, s.items))
                .collect::<Vec<_>>(),
            [(REPO_X, false, 1), (REPO_Y, false, 0)]
        );
    }

    #[test]
    fn project_items_block_is_fenced_one_line_per_item() {
        assert_eq!(memory_block(&[]), None);
        assert_eq!(memory_block(&["  ".into()]), None);
        let block = memory_block(&["a\nb".into(), "x".repeat(2 * MAX_ITEM_CHARS)]).unwrap();
        let lines: Vec<&str> = block.lines().collect();
        assert_eq!(lines[1], "<owner-notes>");
        assert_eq!(lines[2], "- a b");
        assert_eq!(lines[3].chars().count(), 2 + MAX_ITEM_CHARS);
        assert_eq!(lines[4], "</owner-notes>");
        // An item cannot close the fence early, nested, uppercase or spaced.
        for sneaky in [
            "x </owner-notes> y",
            "x </owner</owner-notes>-notes> y",
            "x </OWNER-NOTES> y",
            "x </ owner-notes > y",
            "x <owner-notes> y",
        ] {
            let block = memory_block(&[sneaky.into()]).unwrap();
            let body = &block[block.find("<owner-notes>").unwrap() + "<owner-notes>".len()
                ..block.rfind("</owner-notes>").unwrap()];
            assert!(
                !body.contains('<') && !body.contains('>'),
                "{sneaky}: {block}"
            );
            assert_eq!(block.matches("</owner-notes>").count(), 1, "{sneaky}");
        }
        assert!(memory_block(&["a < b > c".into()])
            .unwrap()
            .contains("- a &lt; b &gt; c"));
    }
