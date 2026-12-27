    use ferryx_hub_engine::supervisor::rules::*;
    use ferryx_hub_engine::supervisor::panel_contract::StandingRule;
    use ferryx_hub_engine::supervisor::panel_contract::default_rules;
    use serde_json::json;
    use ferryx_hub_engine::supervisor::panel_contract::RuleStore as _;
    use ferryx_hub_core::storage::WriteTx as _;
    use ferryx_hub_engine::supervisor::panel_contract::{RuleKind, RuleScope};

    #[tokio::test]
    async fn defaults_are_present_on_an_empty_database_and_seeded_once() {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        let store = SqliteRuleStore::open(pool.clone(), 5_000).await.unwrap();
        let again = SqliteRuleStore::open(pool, 9_000).await.unwrap();

        let rules = again.list().await.unwrap();
        assert_eq!(rules, store.list().await.unwrap());
        let kinds: Vec<RuleKind> = rules.iter().map(|rule| rule.kind).collect();
        let expected: Vec<RuleKind> = default_rules().iter().map(|rule| rule.kind).collect();
        assert_eq!(kinds, expected);
        let params: Vec<_> = rules.iter().map(|rule| rule.params.clone()).collect();
        let expected: Vec<_> = default_rules()
            .into_iter()
            .map(|rule| rule.params)
            .collect();
        assert_eq!(params, expected);
        assert!(rules.iter().all(|rule| rule.created_at_ms == 5_000));
    }

    #[tokio::test]
    async fn rules_survive_reopening_the_database() {
        let dir = std::env::temp_dir().join(format!("ferryx-hub-rules-{}", uuid::Uuid::new_v4()));
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let path = dir.join("hub.sqlite");

        let pool = ferryx_hub_core::storage::connect(&path).await.unwrap();
        let store = SqliteRuleStore::open(pool.clone(), 1_000).await.unwrap();
        let added = store
            .upsert(StandingRule {
                id: 0,
                scope: RuleScope {
                    repo: Some("github.com/example/ferryx".to_string()),
                    ..RuleScope::default()
                },
                kind: RuleKind::StallRestart,
                params: serde_json::json!({"thresholdSecs": 900, "maxRestarts": 2}),
                created_from_message_id: Some("m1".to_string()),
                created_at_ms: 2_000,
            })
            .await
            .unwrap();
        assert_eq!(added.id, default_rules().len() as i64 + 1);
        let before = store.list().await.unwrap();
        pool.close().await;

        let reopened = ferryx_hub_core::storage::connect(&path).await.unwrap();
        let store = SqliteRuleStore::open(reopened, 3_000).await.unwrap();
        assert_eq!(store.list().await.unwrap(), before);
        assert!(before.contains(&added));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn upsert_with_an_existing_id_replaces_that_rule() {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        let store = SqliteRuleStore::open(pool, 1_000).await.unwrap();
        let mut first = store.list().await.unwrap().remove(0);
        first.params = serde_json::json!({"backoffSecs": [30], "thenEverySecs": 30});

        let stored = store.upsert(first.clone()).await.unwrap();

        assert_eq!(stored, first);
        let rules = store.list().await.unwrap();
        assert_eq!(rules.len(), default_rules().len());
        assert_eq!(rules[0], first);
    }
