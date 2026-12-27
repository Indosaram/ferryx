    use ferryx_hub_engine::cron_pin::*;
    use std::time::Duration;
    use std::path::Path;
    use sqlx::SqlitePool;
    use serde_json::Value;
    use std::path::PathBuf;

    struct ScratchDir(PathBuf);

    impl ScratchDir {
        fn new() -> Self {
            let dir =
                std::env::temp_dir().join(format!("ferryx-cron-pin-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for ScratchDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    const T0: &str = "2026-01-01T00:00:00Z";
    const T1: &str = "2026-01-02T00:00:00Z";
    const T2: &str = "2026-01-03T00:00:00Z";

    async fn file_db(dir: &Path, name: &str) -> (SqlitePool, PathBuf) {
        let path = dir.join(name);
        (ferryx_hub_core::storage::connect(&path).await.unwrap(), path)
    }

    async fn job(pool: &SqlitePool, id: &str, machine: Option<&str>, defined: &str, next: &str) {
        sqlx::query(
            "INSERT INTO scheduled_jobs(id, expression, payload_json, enabled, next_run_at, machine_id, defined_at)
             VALUES(?, 'every 1h', '{}', 1, ?, ?, ?)",
        )
        .bind(id)
        .bind(next)
        .bind(machine)
        .bind(defined)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn tombstone(pool: &SqlitePool, id: &str, deleted: &str) {
        sqlx::query(
            "INSERT INTO cron_job_tombstones(job_id, machine_id, deleted_at) VALUES(?, NULL, ?)",
        )
        .bind(id)
        .bind(deleted)
        .execute(pool)
        .await
        .unwrap();
    }

    type Row = (Option<String>, Option<String>, String);

    async fn row(pool: &SqlitePool, id: &str) -> Option<Row> {
        sqlx::query_as(
            "SELECT next_run_at, machine_id, payload_json FROM scheduled_jobs WHERE id = ?",
        )
        .bind(id)
        .fetch_optional(pool)
        .await
        .unwrap()
    }

    async fn pin(pool: &SqlitePool, id: &str) -> Option<String> {
        row(pool, id).await.unwrap().1
    }

    async fn next(pool: &SqlitePool, id: &str) -> Option<String> {
        row(pool, id).await.unwrap().0
    }

    async fn claimed(pool: &SqlitePool, pinning: &Pinning) -> Vec<String> {
        let mut ids: Vec<String> = ferryx_hub_engine::schedule::claim_due_as(
            pool,
            "2027-01-01T00:00:00Z".parse().unwrap(),
            std::process::id(),
            pinning,
        )
        .await
        .unwrap()
        .into_iter()
        .map(|job| job.id)
        .collect();
        ids.sort_unstable();
        ids
    }

    async fn legacy_job(pool: &SqlitePool, id: &str, machine: Option<&str>) {
        sqlx::query(
            "INSERT INTO scheduled_jobs(id, expression, payload_json, enabled, next_run_at, machine_id, created_at, defined_at)
             VALUES(?, 'every 1h', '{}', 1, '2026-01-01T00:00:00Z', ?, '2025-06-01 00:00:00', NULL)",
        )
        .bind(id)
        .bind(machine)
        .execute(pool)
        .await
        .unwrap();
    }

    /// Sets `enabled` and the owner's `enabled_at` (`None`: the scheduler turned it, not the owner).
    async fn enabled(pool: &SqlitePool, id: &str, on: bool, owner_at: Option<&str>) {
        sqlx::query(
            "UPDATE scheduled_jobs SET enabled = ?, enabled_at = COALESCE(?, enabled_at),
                 next_run_at = CASE WHEN ? THEN next_run_at END WHERE id = ?",
        )
        .bind(i64::from(on))
        .bind(owner_at)
        .bind(on)
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn is_enabled(pool: &SqlitePool, id: &str) -> bool {
        sqlx::query_scalar::<_, i64>("SELECT enabled FROM scheduled_jobs WHERE id = ?")
            .bind(id)
            .fetch_one(pool)
            .await
            .unwrap()
            == 1
    }

    /// A job this machine's scheduler turned off (breaker, retirement, repeat limit) stays off
    /// across a holder swap, a pulled merge and a holder model edit of its stale copy; only the
    /// owner's later pause or resume carries `enabled`.
    #[tokio::test]
    async fn a_job_the_scheduler_turned_off_stays_off_across_merges() {
        let dir = ScratchDir::new();
        // Holder swap: the imported holder checkpoint still has the job on.
        let (previous, previous_path) = file_db(&dir.0, "hub.sqlite.pre-move-1").await;
        for id in ["tripped", "owner-resumed"] {
            job(&previous, id, Some("m-a"), T0, T0).await;
            enabled(&previous, id, true, Some(T0)).await;
            enabled(&previous, id, false, None).await;
        }
        ferryx_hub_core::storage::close_fully(&previous).await;
        let (imported, _) = file_db(&dir.0, "hub.sqlite").await;
        job(&imported, "tripped", Some("m-a"), T0, T0).await;
        enabled(&imported, "tripped", true, Some(T0)).await;
        job(&imported, "owner-resumed", Some("m-a"), T2, T2).await;
        enabled(&imported, "owner-resumed", true, Some(T2)).await;
        let here = Pinning::of(Some("m-a"));
        settle_opened(&imported, Some(&previous_path), &here)
            .await
            .unwrap();
        assert!(!is_enabled(&imported, "tripped").await);
        assert_eq!(next(&imported, "tripped").await, None, "no stale run fires");
        assert!(is_enabled(&imported, "owner-resumed").await);
        assert_eq!(next(&imported, "owner-resumed").await.as_deref(), Some(T2));
        assert!(claimed(&imported, &here).await == ["owner-resumed"]);
        ferryx_hub_core::storage::close_fully(&imported).await;

        // A standby's pull: the holder's model edit of its stale copy, and an owner pause.
        let (holder, holder_path) = file_db(&dir.0, "holder.sqlite").await;
        for id in ["retired", "paused-there", "untouched"] {
            job(&holder, id, Some("m-s"), T0, T0).await;
            enabled(&holder, id, true, Some(T0)).await;
        }
        ferryx_hub_engine::cron_exec::set_model_override(&holder, "retired", Some("p/model-x"))
            .await
            .unwrap();
        enabled(&holder, "paused-there", false, Some(T2)).await;
        sqlx::query("UPDATE scheduled_jobs SET defined_at = ? WHERE id = 'paused-there'")
            .bind(T2)
            .execute(&holder)
            .await
            .unwrap();
        ferryx_hub_core::storage::close_fully(&holder).await;
        let (local, _) = file_db(&dir.0, "local.sqlite").await;
        for id in ["retired", "paused-there", "untouched"] {
            job(&local, id, Some("m-s"), T0, T1).await;
            enabled(&local, id, true, Some(T0)).await;
        }
        enabled(&local, "retired", false, None).await;
        enabled(&local, "untouched", false, None).await;
        let standby = Pinning::of(Some("m-s"));
        merge_database(
            &local,
            &holder_path,
            &standby,
            Authority::Definitions,
            Some("m-h"),
        )
        .await
        .unwrap();
        let (retired_next, _, payload) = row(&local, "retired").await.unwrap();
        assert!(
            !is_enabled(&local, "retired").await,
            "a model edit is not a resume"
        );
        assert_eq!(retired_next, None);
        assert!(payload.contains("p/model-x"), "the edit itself applies");
        assert!(!is_enabled(&local, "untouched").await);
        assert!(
            !is_enabled(&local, "paused-there").await,
            "the owner's pause applies"
        );
        assert!(claimed(&local, &standby).await.is_empty());
        ferryx_hub_core::storage::close_fully(&local).await;
    }

    /// The relay's lease answer survives a restart of the daemon (it is in the database).
    #[tokio::test]
    async fn the_relay_lease_answer_is_kept_for_the_next_boot() {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        assert_eq!(relay_lease_answer(&pool).await.unwrap(), None);
        remember_relay_lease(&pool, false).await.unwrap();
        assert_eq!(relay_lease_answer(&pool).await.unwrap(), Some(false));
        remember_relay_lease(&pool, true).await.unwrap();
        assert_eq!(relay_lease_answer(&pool).await.unwrap(), Some(true));
    }

    /// Unpinned rows start a clock when first seen; it resets once none are left.
    #[test]
    fn the_unsettled_clock_reports_how_long_rows_waited() {
        let clock = UnsettledClock::default();
        let t0 = std::time::Instant::now();
        assert_eq!(clock.observe(3, t0), Some(Duration::ZERO));
        let late = clock.observe(3, t0 + UNSETTLED_GRACE).unwrap();
        assert!(unsettled_line(3, late).0, "past the grace it is a problem");
        assert!(!unsettled_line(3, Duration::from_secs(60)).0);
        assert_eq!(clock.observe(0, t0 + UNSETTLED_GRACE), None);
        assert_eq!(
            clock.observe(1, t0 + UNSETTLED_GRACE * 2),
            Some(Duration::ZERO)
        );
    }

    /// The round-3 scenario: standby Y promoted on the Pro's old checkpoint, so Y's copy pins
    /// the Pro's jobs to the Pro, while the Pro (now a standby under Y) still has them unpinned,
    /// or already wrongly pinned to Y, all from before `defined_at`. Merging Y's copy settles
    /// every one on the Pro; Y claims none, the Pro claims all; an id Y lacks goes to Y.
    #[tokio::test]
    async fn the_pros_jobs_settle_on_the_pro_from_the_holders_copy() {
        let dir = ScratchDir::new();
        let (y, y_path) = file_db(&dir.0, "y.sqlite").await;
        for index in 0..26 {
            legacy_job(&y, &format!("pro-{index}"), Some("m-pro")).await;
        }
        let (pro, _) = file_db(&dir.0, "hub.sqlite").await;
        for index in 0..24 {
            legacy_job(&pro, &format!("pro-{index}"), None).await;
        }
        legacy_job(&pro, "pro-24", Some("m-y")).await;
        legacy_job(&pro, "pro-25", Some("m-y")).await;
        legacy_job(&pro, "only-here", None).await;

        let here = Pinning::of(Some("m-pro"));
        merge_database(&pro, &y_path, &here, Authority::Definitions, Some("m-y"))
            .await
            .unwrap();
        let mine: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM scheduled_jobs WHERE machine_id = 'm-pro'")
                .fetch_one(&pro)
                .await
                .unwrap();
        assert_eq!(mine, 26);
        assert_eq!(pin(&pro, "only-here").await.as_deref(), Some("m-y"));
        assert_eq!(claimed(&pro, &here).await.len(), 26);
        assert!(claimed(&y, &Pinning::of(Some("m-y"))).await.is_empty());
        ferryx_hub_core::storage::close_fully(&y).await;
        ferryx_hub_core::storage::close_fully(&pro).await;
    }

    /// A merge that starts while a scheduler claim holds the write lock waits for it and then
    /// leaves the claimed run state alone: a job it does not take is not written at all, and a
    /// definition it takes keeps this machine's `next_run_at`.
    #[tokio::test]
    async fn a_merge_does_not_undo_an_interleaved_claim() {
        use ferryx_hub_core::storage::WriteTx;
        let dir = ScratchDir::new();
        let (holder, holder_path) = file_db(&dir.0, "holder.sqlite").await;
        job(&holder, "same", Some("m-s"), T0, T0).await;
        job(&holder, "edited", Some("m-s"), T1, T0).await;
        ferryx_hub_core::storage::close_fully(&holder).await;
        let (local, _) = file_db(&dir.0, "hub.sqlite").await;
        job(&local, "same", Some("m-s"), T0, T0).await;
        job(&local, "edited", Some("m-s"), T0, T0).await;

        let mut claim = local.begin_write().await.unwrap();
        sqlx::query("UPDATE scheduled_jobs SET next_run_at = NULL")
            .execute(&mut *claim)
            .await
            .unwrap();
        let merge = tokio::spawn({
            let (local, holder_path) = (local.clone(), holder_path.clone());
            async move {
                let standby = Pinning::of(Some("m-s"));
                merge_database(&local, &holder_path, &standby, Authority::Definitions, None).await
            }
        });
        tokio::task::yield_now().await;
        claim.commit().await.unwrap();
        assert_eq!(merge.await.unwrap().unwrap(), 1);
        assert_eq!(next(&local, "same").await, None);
        assert_eq!(
            next(&local, "edited").await,
            None,
            "the claimed run is not replayed"
        );
        ferryx_hub_core::storage::close_fully(&local).await;
    }

    /// Closing the pool for a staged swap waits for a merge in flight: the merge holds a pooled
    /// connection, so it has finished when the close returns.
    #[tokio::test]
    async fn closing_the_pool_waits_for_a_merge() {
        let dir = ScratchDir::new();
        let (holder, holder_path) = file_db(&dir.0, "holder.sqlite").await;
        for index in 0..50 {
            job(&holder, &format!("job-{index}"), Some("m-s"), T1, T1).await;
        }
        ferryx_hub_core::storage::close_fully(&holder).await;
        let (local, _) = file_db(&dir.0, "hub.sqlite").await;
        let merge = tokio::spawn({
            let local = local.clone();
            async move {
                let standby = Pinning::of(Some("m-s"));
                merge_database(&local, &holder_path, &standby, Authority::Definitions, None).await
            }
        });
        tokio::task::yield_now().await;
        ferryx_hub_core::storage::close_fully(&local).await;
        assert_eq!(local.size(), 0);
        assert!(merge.is_finished(), "the close waited for the merge");
        match merge.await.unwrap() {
            Ok(merged) => assert_eq!(merged, 50),
            Err(error) => assert!(error.to_string().contains("closed"), "{error}"),
        }
    }

    #[test]
    fn a_pinned_job_is_owned_only_by_its_machine() {
        let here = Pinning::of(Some("m-a"));
        assert!(here.owns(Some("m-a")));
        assert!(!here.owns(Some("m-b")));
        assert!(!here.owns(Some(UNKNOWN_MACHINE)));
        assert!(!here.owns(None), "an unpinned row waits for the lease");
        assert!(Pinning::default().owns(None));
        assert!(here.refusal("j", Some("m-b")).is_some());
        assert!(here.refusal("j", Some(UNKNOWN_MACHINE)).is_some());
        assert!(here.refusal("j", None).is_none());
        assert!(here.refusal("j", Some("m-a")).is_none());
        assert_eq!(here.pin_for(None).as_deref(), Some("m-a"));
        assert_eq!(here.pin_for(Some(" m-b ")).as_deref(), Some("m-b"));
        assert_eq!(here.pin_for(Some("  ")).as_deref(), Some("m-a"));
        assert_eq!(Pinning::default().pin_for(None), None);
    }

    /// A former holder reopening its stale copy of the holder's jobs pins and runs none of
    /// them; they are settled only to the machine the lease names.
    #[tokio::test]
    async fn opening_settles_no_unpinned_row() {
        let dir = ScratchDir::new();
        let (pool, _) = file_db(&dir.0, "hub.sqlite").await;
        for index in 0..26 {
            job(&pool, &format!("pro-{index}"), None, T0, T0).await;
        }
        let former = Pinning::of(Some("m-s"));
        settle_opened(&pool, None, &former).await.unwrap();
        assert_eq!(pin(&pool, "pro-0").await, None);
        assert!(claimed(&pool, &former).await.is_empty());
        assert!(has_unpinned(&pool).await.unwrap());

        assert_eq!(settle_unpinned(&pool, "m-pro").await.unwrap(), 26);
        assert!(!has_unpinned(&pool).await.unwrap());
        assert!(claimed(&pool, &former).await.is_empty());
        assert_eq!(claimed(&pool, &Pinning::of(Some("m-pro"))).await.len(), 26);
        ferryx_hub_core::storage::close_fully(&pool).await;
    }

    /// A promotion imported the holder's copy. This machine's run state, its job the holder
    /// does not know and its newer edit are kept; the holder's re-pin and deletion win; an old
    /// unpinned copy of the holder's jobs is not carried.
    #[tokio::test]
    async fn an_import_keeps_this_machines_run_state() {
        let dir = ScratchDir::new();
        let (previous, previous_path) = file_db(&dir.0, "hub.sqlite.pre-move-1").await;
        job(&previous, "mine", Some("m-a"), T0, "2026-02-01T10:00:00Z").await;
        job(&previous, "local-only", Some("m-a"), T1, T1).await;
        job(&previous, "moved", Some("m-a"), T0, T0).await;
        job(&previous, "deleted-there", Some("m-a"), T0, T0).await;
        job(&previous, "pro-legacy", None, T0, T0).await;
        sqlx::query("INSERT INTO cron_runs(id, job_id, status, started_at) VALUES('r-mine', 'mine', 'succeeded', '2026-02-01T09:00:00Z')")
            .execute(&previous)
            .await
            .unwrap();
        ferryx_hub_core::storage::close_fully(&previous).await;

        let (imported, _) = file_db(&dir.0, "hub.sqlite").await;
        job(&imported, "mine", Some("m-a"), T0, "2026-02-01T09:00:00Z").await;
        job(&imported, "moved", Some("m-b"), T1, T1).await;
        job(&imported, "pro-legacy", Some("m-pro"), T0, T2).await;
        tombstone(&imported, "deleted-there", T1).await;

        let here = Pinning::of(Some("m-a"));
        settle_opened(&imported, Some(&previous_path), &here)
            .await
            .unwrap();
        assert_eq!(
            next(&imported, "mine").await.as_deref(),
            Some("2026-02-01T10:00:00Z"),
            "the occurrence this machine ran is not replayed"
        );
        assert!(row(&imported, "local-only").await.is_some());
        assert_eq!(pin(&imported, "moved").await.as_deref(), Some("m-b"));
        assert!(row(&imported, "deleted-there").await.is_none());
        assert_eq!(pin(&imported, "pro-legacy").await.as_deref(), Some("m-pro"));
        assert_eq!(next(&imported, "pro-legacy").await.as_deref(), Some(T2));
        let runs: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM cron_runs WHERE id = 'r-mine'")
            .fetch_one(&imported)
            .await
            .unwrap();
        assert_eq!(runs, 1, "the run history is carried");
        let attached: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM pragma_database_list WHERE name = 'other'")
                .fetch_one(&imported)
                .await
                .unwrap();
        assert_eq!(attached, 0, "no pooled connection keeps it attached");
        ferryx_hub_core::storage::close_fully(&imported).await;
    }

    /// This machine's deletion wins over a copy defined before it, never over one recreated
    /// after it.
    #[tokio::test]
    async fn a_deletion_wins_only_over_an_older_definition() {
        let dir = ScratchDir::new();
        let (previous, previous_path) = file_db(&dir.0, "hub.sqlite.pre-move-1").await;
        tombstone(&previous, "gone", T1).await;
        tombstone(&previous, "recreated", T1).await;
        ferryx_hub_core::storage::close_fully(&previous).await;
        let (imported, _) = file_db(&dir.0, "hub.sqlite").await;
        job(&imported, "gone", Some("m-s"), T0, T0).await;
        job(&imported, "recreated", Some("m-s"), T2, T2).await;

        settle_opened(&imported, Some(&previous_path), &Pinning::of(Some("m-s")))
            .await
            .unwrap();
        assert!(row(&imported, "gone").await.is_none());
        assert!(row(&imported, "recreated").await.is_some());
        ferryx_hub_core::storage::close_fully(&imported).await;
    }

    /// A standby merging the holder's checkpoint: a job created or re-pinned for it arrives,
    /// one re-pinned away stops here, the holder's edit and deletion apply, an older holder
    /// copy changes nothing, and this machine keeps its run state.
    #[tokio::test]
    async fn a_standby_takes_the_holders_definitions_and_keeps_its_run_state() {
        let dir = ScratchDir::new();
        let (holder, holder_path) = file_db(&dir.0, "holder.sqlite").await;
        job(&holder, "created-for-me", Some("m-s"), T1, T2).await;
        job(&holder, "re-pinned-to-me", Some("m-s"), T1, T2).await;
        job(&holder, "re-pinned-away", Some("m-x"), T1, T2).await;
        job(&holder, "edited", Some("m-s"), T1, T2).await;
        job(&holder, "stale-there", Some("m-s"), T0, T0).await;
        job(&holder, "legacy-there", None, T1, T2).await;
        sqlx::query(
            "UPDATE scheduled_jobs SET payload_json = '{\"prompt\":\"new\"}' WHERE id = 'edited'",
        )
        .execute(&holder)
        .await
        .unwrap();
        tombstone(&holder, "deleted-there", T1).await;
        ferryx_hub_core::storage::close_fully(&holder).await;

        let (local, _) = file_db(&dir.0, "hub.sqlite").await;
        job(&local, "re-pinned-to-me", Some("m-h"), T0, T0).await;
        job(
            &local,
            "re-pinned-away",
            Some("m-s"),
            T0,
            "2026-01-05T00:00:00Z",
        )
        .await;
        job(&local, "edited", Some("m-s"), T0, "2026-01-05T00:00:00Z").await;
        job(
            &local,
            "stale-there",
            Some("m-s"),
            T1,
            "2026-01-06T00:00:00Z",
        )
        .await;
        job(&local, "deleted-there", Some("m-s"), T0, T0).await;
        sqlx::query("UPDATE scheduled_jobs SET payload_json = '{\"prompt\":\"old\",\"last_status\":\"succeeded\"}' WHERE id = 'edited'")
            .execute(&local)
            .await
            .unwrap();

        let standby = Pinning::of(Some("m-s"));
        merge_database(
            &local,
            &holder_path,
            &standby,
            Authority::Definitions,
            Some("m-h"),
        )
        .await
        .unwrap();
        assert_eq!(pin(&local, "created-for-me").await.as_deref(), Some("m-s"));
        assert_eq!(
            row(&local, "re-pinned-to-me").await.unwrap().0.as_deref(),
            Some(T2),
            "a job new to this machine starts on the holder's schedule"
        );
        assert_eq!(pin(&local, "re-pinned-away").await.as_deref(), Some("m-x"));
        let (next_edited, _, payload) = row(&local, "edited").await.unwrap();
        assert_eq!(next_edited.as_deref(), Some("2026-01-05T00:00:00Z"));
        let payload: Value = serde_json::from_str(&payload).unwrap();
        assert_eq!(payload["prompt"], "new");
        assert_eq!(payload["last_status"], "succeeded");
        assert_eq!(
            next(&local, "stale-there").await.as_deref(),
            Some("2026-01-06T00:00:00Z")
        );
        assert!(row(&local, "deleted-there").await.is_none());
        assert_eq!(pin(&local, "legacy-there").await.as_deref(), Some("m-h"));
        assert_eq!(
            claimed(&local, &standby).await,
            ["created-for-me", "edited", "re-pinned-to-me", "stale-there"]
        );
        ferryx_hub_core::storage::close_fully(&local).await;
    }
