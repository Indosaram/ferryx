    use ferryx_hub_engine::cron_presets::*;
    use chrono::DateTime;
    use chrono::Utc;
    use std::collections::HashSet;

    #[test]
    fn catalog_has_at_least_ten_unique_valid_presets() {
        let presets = list_presets();
        assert!(
            presets.len() >= 10,
            "expected at least 10 built-in presets, got {}",
            presets.len()
        );

        let required = [
            "pr-triage",
            "nightly-bug-review",
            "failing-ci-diagnosis",
            "dep-security-watch",
            "worktree-disk-hygiene",
            "daily-standup-digest",
            "test-flake-tracker",
            "docs-drift-check",
            "branch-cleanup-report",
            "oneshot-repo-audit",
        ];
        for id in required {
            assert!(
                find_preset(id).is_some(),
                "expected required built-in preset `{id}`"
            );
        }

        let now = Utc::now();
        let mut ids = HashSet::new();
        let mut has_one_shot = false;
        let mut has_recurring = false;

        for preset in presets {
            assert!(
                ids.insert(preset.id),
                "duplicate preset id detected: {}",
                preset.id
            );
            assert!(!preset.id.is_empty());
            assert!(!preset.name.trim().is_empty());
            assert!(!preset.description.trim().is_empty());
            assert!(!preset.category.trim().is_empty());
            assert!(!preset.prompt_template.trim().is_empty());

            let resolved = resolve_expression(preset, None, now)
                .unwrap_or_else(|err| panic!("preset {} failed to resolve: {err}", preset.id));
            let next = ferryx_hub_engine::schedule::next_run_tz(&resolved, now, None).unwrap_or_else(|err| {
                panic!(
                    "preset {} resolved expression `{resolved}` failed next_run_tz: {err}",
                    preset.id
                )
            });
            assert!(
                next >= now,
                "preset {} next run {next} must not be in the past ({now})",
                preset.id
            );

            if preset.one_shot {
                has_one_shot = true;
                assert!(
                    resolved.starts_with("once:"),
                    "one-shot preset {} should resolve to a `once:` expression, got `{resolved}`",
                    preset.id
                );
            } else {
                has_recurring = true;
                assert_eq!(
                    preset.default_schedule.split_whitespace().count(),
                    5,
                    "recurring preset {} must use a 5-field cron expression, got `{}`",
                    preset.id,
                    preset.default_schedule
                );
            }
        }

        assert!(
            has_one_shot,
            "catalog must include at least one one-shot preset"
        );
        assert!(has_recurring, "catalog must include recurring presets");
    }

    #[test]
    fn find_preset_handles_valid_missing_and_blank_ids() {
        assert!(find_preset("pr-triage").is_some());
        assert!(find_preset("oneshot-repo-audit").is_some());
        assert!(find_preset("nonexistent-preset").is_none());
        assert!(find_preset("").is_none());
        assert!(find_preset("   ").is_none());
    }

    #[test]
    fn resolve_expression_handles_overrides_and_rejects_malformed_relative_offsets() {
        let preset = find_preset("oneshot-repo-audit").expect("one-shot preset");
        let now = DateTime::parse_from_rfc3339("2026-12-19T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc);

        let default_expr = resolve_expression(preset, None, now).unwrap();
        assert_eq!(default_expr, "once:2026-12-19T00:05:00+00:00");

        let custom_cron = resolve_expression(preset, Some("0 12 * * *"), now).unwrap();
        assert_eq!(custom_cron, "0 12 * * *");

        assert!(resolve_expression(preset, Some("   "), now).is_err());
        assert!(resolve_expression(preset, Some("once:+0m"), now).is_err());
        assert!(resolve_expression(preset, Some("once:+5x"), now).is_err());
        assert!(resolve_expression(preset, Some("once:+abc"), now).is_err());
    }

    #[test]
    fn dedupe_job_id_is_deterministic_and_scoped() {
        assert_eq!(dedupe_job_id("pr-triage", None), "preset:pr-triage");
        assert_eq!(dedupe_job_id("pr-triage", Some("  ")), "preset:pr-triage");
        assert_eq!(
            dedupe_job_id("pr-triage", Some("repo-a")),
            "preset:pr-triage:repo-a"
        );
    }
