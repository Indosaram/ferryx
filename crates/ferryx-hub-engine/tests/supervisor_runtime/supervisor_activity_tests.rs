    use ferryx_hub_engine::supervisor::activity::*;
    use ferryx_hub_engine::supervisor::panel_contract::ActionEntry;
    use ferryx_hub_engine::supervisor::panel_contract::SessionRef;
    use sqlx::SqlitePool;
    use serde_json::json;
    use ferryx_hub_engine::supervisor::panel_contract::ActionLog as _;
    use ferryx_hub_core::storage::WriteTx as _;
    use ferryx_hub_engine::supervisor::panel_contract::{ActionKind, EvidenceRef, UndoHandle};

    fn entry(summary: &str, live: bool, at_ms: i64) -> ActionEntry {
        ActionEntry {
            id: 0,
            incident_key: "retry:h1:s1:42".to_string(),
            session_ref: Some(SessionRef::new("h1", "s1")),
            kind: ActionKind::Retried,
            summary: summary.to_string(),
            basis: "upstream 529".to_string(),
            evidence: vec![EvidenceRef {
                kind: "receipt".to_string(),
                id: "r1".to_string(),
            }],
            undo: Some(UndoHandle {
                kind: "stop".to_string(),
                payload: serde_json::json!({"sessionRef": "h1:s1"}),
            }),
            live,
            created_at_ms: at_ms,
            updated_at_ms: at_ms,
        }
    }

    async fn log() -> (SqliteActionLog, SqlitePool) {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        (SqliteActionLog::new(pool.clone()), pool)
    }

    #[tokio::test]
    async fn three_upserts_of_one_incident_leave_one_row_with_the_latest_summary() {
        let (log, pool) = log().await;
        let first = log
            .upsert_incident(entry("retrying in 1m", true, 1_000))
            .await
            .unwrap();
        log.upsert_incident(entry("retrying in 2m", true, 2_000))
            .await
            .unwrap();
        let last = log
            .upsert_incident(entry("resumed after retry", false, 3_000))
            .await
            .unwrap();

        let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM supervisor_actions")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(rows, 1);
        assert_eq!(last.id, first.id);
        assert_eq!(last.summary, "resumed after retry");
        assert!(!last.live);
        assert_eq!(last.created_at_ms, 1_000);
        assert_eq!(last.updated_at_ms, 3_000);
        assert_eq!(last.kind, ActionKind::Retried);
        assert_eq!(last.session_ref, Some(SessionRef::new("h1", "s1")));
        assert_eq!(last.evidence.len(), 1);
        assert_eq!(log.list_today(0).await.unwrap(), vec![last]);
    }

    #[tokio::test]
    async fn list_today_is_newest_first_and_bounded_by_since() {
        let (log, _pool) = log().await;
        log.upsert_incident(entry("old", false, 1_000))
            .await
            .unwrap();
        let mut newer = entry("newer", false, 5_000);
        newer.incident_key = "other".to_string();
        log.upsert_incident(newer).await.unwrap();

        let all = log.list_today(0).await.unwrap();
        let summaries: Vec<&str> = all.iter().map(|e| e.summary.as_str()).collect();
        assert_eq!(summaries, ["newer", "old"]);
        assert_eq!(log.list_today(2_000).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn mark_undone_sets_undone_at_and_clears_the_undo_handle() {
        let (log, pool) = log().await;
        let stored = log
            .upsert_incident(entry("retrying", true, 1_000))
            .await
            .unwrap();
        assert!(stored.undo.is_some());

        log.mark_undone(stored.id, 9_000).await.unwrap();

        let undone_at: Option<i64> =
            sqlx::query_scalar("SELECT undone_at FROM supervisor_actions WHERE id = ?")
                .bind(stored.id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(undone_at, Some(9_000));
        let listed = log.list_today(0).await.unwrap();
        assert_eq!(listed[0].undo, None);
        assert!(log.mark_undone(stored.id + 100, 9_000).await.is_err());
    }
