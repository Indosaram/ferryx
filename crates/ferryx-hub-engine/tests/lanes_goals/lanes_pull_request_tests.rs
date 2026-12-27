    use ferryx_hub_engine::lanes::pull_request::*;
    use std::collections::HashMap;
    use sqlx::SqlitePool;
    use ferryx_hub_engine::lanes::state::insert_lane;

    fn pr(lane_key: &str, state: &str) -> LanePullRequest {
        LanePullRequest {
            lane_key: lane_key.to_string(),
            repo: "acme/widgets".to_string(),
            pr_number: 12,
            state: state.to_string(),
            url: "https://github.com/acme/widgets/pull/12".to_string(),
            title: "Fix the parser".to_string(),
            head_branch: "lane/ledger".to_string(),
            observed_at: "2026-11-15T00:00:00+00:00".to_string(),
            head_sha: None,
            checks_state: None,
        }
    }

    async fn lane(pool: &SqlitePool, key: &str) {
        insert_lane(pool, key, "Ledger", "lead", "/tmp", "file marker")
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_lane_without_a_link_has_none() {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        lane(&pool, "ledger").await;
        assert_eq!(for_lane(&pool, "ledger").await.unwrap(), None);
    }

    #[tokio::test]
    async fn a_recorded_pull_request_reads_back() {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        lane(&pool, "ledger").await;
        record(&pool, &pr("ledger", "open")).await.unwrap();
        let linked = for_lane(&pool, "ledger").await.unwrap().unwrap();
        assert_eq!(linked.pr_number, 12);
        assert_eq!(linked.head_branch, "lane/ledger");
        assert!(!linked.is_merged());
    }

    /// The done-when for T7: a merge performed outside Ferryx flips the link on one record.
    #[tokio::test]
    async fn one_record_flips_a_merged_pull_request() {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        lane(&pool, "ledger").await;
        record(&pool, &pr("ledger", "open")).await.unwrap();
        record(&pool, &pr("ledger", "merged")).await.unwrap();
        let linked = for_lane(&pool, "ledger").await.unwrap().unwrap();
        assert!(linked.is_merged());
        assert_eq!(all(&pool).await.unwrap().len(), 1, "one row per lane");
    }

    #[tokio::test]
    async fn an_unknown_state_and_a_bad_key_are_refused() {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        lane(&pool, "ledger").await;
        assert!(record(&pool, &pr("ledger", "draft")).await.is_err());
        assert!(record(&pool, &pr("Ledger!", "open")).await.is_err());
    }

    /// Idempotence, asserted on the row itself: re-recording identical state writes nothing, so
    /// `observed_at` keeps meaning "this state has been true since".
    ///
    /// Fails if the conditional upsert is replaced by an unconditional one: the second record
    /// answers `true`, the third re-stamps `observed_at`, and both assertions below break.
    #[tokio::test]
    async fn re_recording_identical_state_writes_nothing() {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        lane(&pool, "ledger").await;
        let first = pr("ledger", "open");
        assert!(
            record(&pool, &first).await.unwrap(),
            "the first record inserts"
        );
        // A later read that observed the same state: a different observation time, nothing else.
        let mut again = pr("ledger", "open");
        again.observed_at = "2026-11-15T06:00:00+00:00".to_string();
        assert!(
            !record(&pool, &again).await.unwrap(),
            "identical state writes nothing"
        );
        let stored = for_lane(&pool, "ledger").await.unwrap().unwrap();
        assert_eq!(
            stored.observed_at, first.observed_at,
            "observed_at is unchanged"
        );
        // A change still lands, and stamps the read that saw it.
        let mut merged = pr("ledger", "merged");
        merged.observed_at = "2026-11-15T07:00:00+00:00".to_string();
        assert!(
            record(&pool, &merged).await.unwrap(),
            "a new state is written"
        );
        let stored = for_lane(&pool, "ledger").await.unwrap().unwrap();
        assert!(stored.is_merged());
        assert_eq!(stored.observed_at, "2026-11-15T07:00:00+00:00");
    }

    /// A push or a CI result is stored and reported as a change, but is not a new PR state.
    #[tokio::test]
    async fn a_new_head_or_check_state_is_stored_without_restamping_the_state() {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        lane(&pool, "ledger").await;
        let first = pr("ledger", "open");
        record(&pool, &first).await.unwrap();
        let mut pushed = pr("ledger", "open");
        pushed.observed_at = "2026-11-15T06:00:00+00:00".to_string();
        pushed.head_sha = Some("abcdef1234567890".to_string());
        pushed.checks_state = Some("pending".to_string());
        assert!(record(&pool, &pushed).await.unwrap());
        assert!(
            !record(&pool, &pushed).await.unwrap(),
            "a repeat writes nothing"
        );
        let stored = for_lane(&pool, "ledger").await.unwrap().unwrap();
        assert_eq!(stored.head_sha, pushed.head_sha);
        assert_eq!(stored.checks_state, pushed.checks_state);
        assert_eq!(stored.observed_at, first.observed_at);
    }

    /// The join rule: a `w:` row finds the PR through its slug, a `p:` row through its path, and a
    /// row that claims neither finds nothing.
    ///
    /// Fails if `candidates_of` stops deriving the slug or the path owner: `for_row` and
    /// `linked_by_row` would both answer `None` for rows that do carry a linked PR.
    #[tokio::test]
    async fn a_row_finds_its_lanes_pull_request_by_slug_and_by_path() {
        let pool = ferryx_hub_core::storage::memory().await.unwrap();
        insert_lane(
            &pool,
            "ledger",
            "Ledger",
            "lead",
            "/code/ledger",
            "file marker",
        )
        .await
        .unwrap();
        insert_lane(
            &pool,
            "other",
            "Other",
            "lead",
            "/code/other",
            "file marker",
        )
        .await
        .unwrap();
        record(&pool, &pr("ledger", "merged")).await.unwrap();

        // (a) the managed-worktree row: `w:<ws>/<slug>` -> slug `ledger`.
        let by_slug = for_row(&pool, "w:ferryx/ledger", "/somewhere/else")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(by_slug.lane_key, "ledger");
        // (b) a path-keyed row whose path a lane runs in.
        let by_path = for_row(&pool, "p:ferryx/code/ledger", "/code/ledger")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(by_path.lane_key, "ledger");
        // (c) a row naming neither a linked lane nor a claimed path.
        assert_eq!(
            for_row(&pool, "p:ferryx/code/mine", "/code/mine")
                .await
                .unwrap(),
            None
        );

        // The batched read answers the same as the single-row one.
        let rows = vec![
            ("w:ferryx/ledger".to_string(), "/somewhere/else".to_string()),
            ("p:ferryx/code/mine".to_string(), "/code/mine".to_string()),
        ];
        let linked = linked_by_row(&pool, &rows).await.unwrap();
        assert_eq!(linked.len(), 1);
        assert_eq!(linked["w:ferryx/ledger"].lane_key, "ledger");
    }

    /// A machine-qualified key (key format 2) names the same lane slug as its legacy form, so the
    /// PR join and the settle sweep keep working after the migration.
    #[test]
    fn candidates_of_parses_the_slug_of_a_machine_qualified_key() {
        let owners = HashMap::new();
        assert_eq!(
            candidates_of("w:mach-pro~ferryx/ledger", "", &owners),
            candidates_of("w:ferryx/ledger", "", &owners)
        );
        assert_eq!(
            candidates_of("w:mach-pro~ferryx/ledger", "", &owners),
            ["ledger"]
        );
        assert!(candidates_of("p:mach-pro~ferryx/code/ledger", "", &owners).is_empty());
    }

    #[test]
    fn a_lane_branch_is_the_documented_convention() {
        assert_eq!(lane_branch("ledger"), "lane/ledger");
    }
