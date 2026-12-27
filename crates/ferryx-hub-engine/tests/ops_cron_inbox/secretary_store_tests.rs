    use ferryx_hub_engine::secretary::store::*;
    use chrono::DateTime;
    use chrono::Utc;
    use ferryx_hub_engine::secretary::tools::unstamp;
    use ferryx_hub_core::storage::WriteTx as _;
    use ferryx_hub_engine::secretary::tools::{parse, plan};
    use serde_json::json;

    fn now() -> DateTime<Utc> {
        unstamp("2026-12-10T00:00:00Z").unwrap()
    }

    fn origin() -> Origin {
        Origin {
            principal: "slack:T1:U1".into(),
            adapter: "slack".into(),
            message_id: "C1/1.2".into(),
            binding_id: None,
        }
    }

    #[tokio::test]
    async fn a_replayed_job_is_stored_once_and_cancel_is_owner_scoped() {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        let call = parse("remind", json!({"text": "x", "inSeconds": 600})).unwrap();
        let job = plan(&call, "C1/1.2", now(), chrono_tz::Asia::Seoul)
            .unwrap()
            .unwrap();
        let (row, created) = insert(&pool, &job, &origin(), now()).await.unwrap();
        assert!(created);
        let (again, created) = insert(&pool, &job, &origin(), now()).await.unwrap();
        assert!(!created);
        assert_eq!(row, again);
        assert_eq!(next_due(&pool).await.unwrap(), Some(job.next_at));
        assert!(due(&pool, now()).await.unwrap().is_empty());
        assert_eq!(due(&pool, job.next_at).await.unwrap().len(), 1);
        assert!(
            !finish_owned(&pool, &job.job_id, "slack:T1:U2", "cancelled", None, now())
                .await
                .unwrap()
        );
        assert!(
            finish_owned(&pool, &job.job_id, "slack:T1:U1", "cancelled", None, now())
                .await
                .unwrap()
        );
        assert!(
            !finish_owned(&pool, &job.job_id, "slack:T1:U1", "cancelled", None, now())
                .await
                .unwrap()
        );
        assert_eq!(next_due(&pool).await.unwrap(), None);
        assert_eq!(list(&pool, "slack:T1:U1", false).await.unwrap().len(), 0);
        assert_eq!(list(&pool, "slack:T1:U1", true).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn an_occurrence_is_claimed_once() {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        assert!(claim(
            &pool,
            "rem-1",
            "2026-12-10T00:00:00.000Z",
            "delivered",
            None,
            now()
        )
        .await
        .unwrap());
        assert!(!claim(
            &pool,
            "rem-1",
            "2026-12-10T00:00:00.000Z",
            "failed",
            None,
            now()
        )
        .await
        .unwrap());
        assert_eq!(
            occurrence_outcome(&pool, "rem-1", "2026-12-10T00:00:00.000Z")
                .await
                .unwrap()
                .as_deref(),
            Some("delivered")
        );
        state_set(&pool, "k", "1", now()).await.unwrap();
        state_set(&pool, "k", "2", now()).await.unwrap();
        assert_eq!(state_get(&pool, "k").await.unwrap().as_deref(), Some("2"));
    }
