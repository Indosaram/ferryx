    use ferryx_hub_engine::ledger::*;
    use sqlx::SqlitePool;

    #[tokio::test]
    async fn allowlist_and_yolo_skip_the_owner_and_taint_does_not() {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        allow(&pool, "git status").await.unwrap();
        let allowed = propose(&pool, "loop", "s", "git status", "read", false)
            .await
            .unwrap();
        let state: String = sqlx::query_scalar("SELECT state FROM action_proposals WHERE id = ?")
            .bind(allowed)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(state, "auto_allowed");
        set_yolo(&pool, "s", true).await.unwrap();
        let clean = propose(&pool, "loop", "s", "cargo test", "test", false)
            .await
            .unwrap();
        let clean_state: String =
            sqlx::query_scalar("SELECT state FROM action_proposals WHERE id = ?")
                .bind(clean)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(clean_state, "auto_allowed");
        let tainted = propose(&pool, "loop", "s", "rm -rf", "delete", true)
            .await
            .unwrap();
        let tainted_state: String =
            sqlx::query_scalar("SELECT state FROM action_proposals WHERE id = ?")
                .bind(tainted)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(tainted_state, "pending");
        resolve(&pool, tainted, false, Some("no")).await.unwrap();
        remember(&pool, "rm -rf", "exact", "deny").await.unwrap();
        remember(&pool, "rm -rf", "exact", "deny").await.unwrap();
        let precedents: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM action_precedents")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(precedents, 1);
    }

    async fn state(pool: &SqlitePool, id: i64) -> String {
        sqlx::query_scalar("SELECT state FROM action_proposals WHERE id = ?")
            .bind(id)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn destructive_signatures_are_never_stored_listed_or_yolo_allowed() {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        let logout = "unknown:gh:/repo|gh auth logout --hostname github.com";
        let error = allow(&pool, logout).await.unwrap_err();
        assert!(error.to_string().contains("logout"), "{error}");
        for signature in [
            "spend:xenoci spend:/repo",
            "external_send:zele mail send:a@b.c|zele mail send --to a@b.c",
            "vcs_protected:git push:/repo|git push --force origin feature",
            "unknown:pkill:/repo|pkill -f node",
        ] {
            assert!(allow(&pool, signature).await.is_err(), "{signature}");
        }
        let stored: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM approval_allowlist")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(stored, 0);
        // A row stored before this rule (or imported) is ignored.
        sqlx::query("INSERT INTO approval_allowlist(pattern_key, created_at) VALUES(?, '')")
            .bind(logout)
            .execute(&pool)
            .await
            .unwrap();
        assert!(!is_allowed(&pool, logout).await.unwrap());
        set_yolo(&pool, "s", true).await.unwrap();
        let held = propose(&pool, "loop", "s", logout, "unknown", false)
            .await
            .unwrap();
        assert_eq!(state(&pool, held).await, "pending");
        // Non-destructive approvals are unchanged.
        let push = "vcs_remote:git push:/repo";
        allow(&pool, push).await.unwrap();
        assert!(is_allowed(&pool, push).await.unwrap());
        let edit = "write_local:sed -i:/repo/a.rs";
        let clean = propose(&pool, "loop", "s", edit, "write_local", false)
            .await
            .unwrap();
        assert_eq!(state(&pool, clean).await, "auto_allowed");
    }

    #[tokio::test]
    async fn migration_disables_stored_destructive_allows() {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        let disabled: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM pragma_table_info('approval_allowlist') WHERE name = 'disabled_at'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(disabled, 1);
        let migration = ferryx_hub_core::storage::migrator()
            .iter()
            .find(|m| m.description == "disable destructive allows")
            .expect("the migration is embedded")
            .sql
            .to_string();
        sqlx::query("UPDATE approval_allowlist SET disabled_at = NULL")
            .execute(&pool)
            .await
            .unwrap();
        for key in [
            "git status",
            "vcs_remote:git push:/repo",
            "unknown:gh:/repo|gh auth logout",
            "spend:xenoci spend:/repo",
            "vcs_protected:git push:/repo|git push --force origin x",
            "external_send:imsg:+1|imsg send",
            "unknown:pkill:/repo|pkill -f node",
        ] {
            sqlx::query("INSERT INTO approval_allowlist(pattern_key, created_at) VALUES(?, '')")
                .bind(key)
                .execute(&pool)
                .await
                .unwrap();
        }
        // Re-run only the UPDATE statements of the migration against the seeded rows.
        for statement in migration.split(';').filter(|s| s.contains("UPDATE")) {
            sqlx::query(statement).execute(&pool).await.unwrap();
        }
        let live: Vec<String> = sqlx::query_scalar(
            "SELECT pattern_key FROM approval_allowlist WHERE disabled_at IS NULL ORDER BY pattern_key",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(live, vec!["git status", "vcs_remote:git push:/repo"]);
    }
