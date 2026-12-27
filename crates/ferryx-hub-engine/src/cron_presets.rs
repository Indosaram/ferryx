//! Built-in versioned catalog of practical coding-agent cron automation presets.
//!
//! Exposed via `GET /api/cron/presets` and installed into `scheduled_jobs` via
//! `POST /api/cron/presets/{preset_id}/install`.

use chrono::{DateTime, TimeDelta, Utc};
use serde::Serialize;

/// Monotonic schema/content version of the built-in preset catalog.
pub const CATALOG_VERSION: u32 = 1;

/// One built-in coding-agent automation preset.
#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
pub struct CronPreset {
    pub id: &'static str,
    pub name: &'static str,
    pub description: &'static str,
    pub category: &'static str,
    /// Default 5-field cron expression or `once:` schedule template (e.g. `once:+5m`).
    pub default_schedule: &'static str,
    pub prompt_template: &'static str,
    pub one_shot: bool,
}

/// Built-in catalog of coding-agent automation presets.
pub const PRESETS: &[CronPreset] = &[
    CronPreset {
        id: "pr-triage",
        name: "PR Triage & Stale PR Summary",
        description: "Summarize open pull requests, flag PRs awaiting review or inactive for >48h, and highlight merge conflicts.",
        category: "git",
        default_schedule: "0 9 * * 1-5",
        prompt_template: "Review all open pull requests in this repository. Group them by ready-to-merge, waiting-on-review, failing-checks, and stale (>48h without activity). Flag merge conflicts and recommend top 3 actions.",
        one_shot: false,
    },
    CronPreset {
        id: "nightly-bug-review",
        name: "Nightly Commit Bug Review",
        description: "Audit commits landed in the last 24 hours for regressions, unhandled errors, edge cases, and missing tests.",
        category: "review",
        default_schedule: "0 2 * * *",
        prompt_template: "Inspect all commits merged in the last 24 hours. Check for logic bugs, race conditions, security regressions, panic paths, and missing test coverage. Report concrete findings with file and line references.",
        one_shot: false,
    },
    CronPreset {
        id: "failing-ci-diagnosis",
        name: "Failing CI Diagnosis",
        description: "Inspect recent failing CI workflows, isolate root causes from logs, and propose targeted fixes.",
        category: "ci",
        default_schedule: "*/30 * * * *",
        prompt_template: "Check recent CI workflow runs for failures on main and active PR branches. Fetch failing job logs, classify each failure as code regression, flaky test, or infra issue, and propose the minimal fix.",
        one_shot: false,
    },
    CronPreset {
        id: "dep-security-watch",
        name: "Dependency Security Watch",
        description: "Scan lockfiles and advisories for vulnerable or outdated dependencies and prioritize upgrades.",
        category: "security",
        default_schedule: "0 8 * * 1",
        prompt_template: "Audit Cargo.lock and package lockfiles for known security advisories and critical outdated packages. Summarize severity, affected crates/packages, and safe upgrade paths.",
        one_shot: false,
    },
    CronPreset {
        id: "worktree-disk-hygiene",
        name: "Worktree Disk Hygiene Check",
        description: "Report disk usage across git worktrees, target/build caches, and stale artifacts without deleting anything.",
        category: "maintenance",
        default_schedule: "0 18 * * 5",
        prompt_template: "Inspect git worktrees, target directories, and temporary build caches for disk usage and staleness. List orphaned or merged worktrees and oversized caches with safe cleanup commands (do not delete automatically).",
        one_shot: false,
    },
    CronPreset {
        id: "daily-standup-digest",
        name: "Daily Standup Digest",
        description: "Compile a concise daily digest of merged PRs, active branches, open blockers, and next priorities.",
        category: "reporting",
        default_schedule: "30 9 * * 1-5",
        prompt_template: "Generate a concise engineering standup digest covering commits and PRs merged since yesterday, active work-in-progress branches, failing checks or blockers, and recommended focus items for today.",
        one_shot: false,
    },
    CronPreset {
        id: "test-flake-tracker",
        name: "Test Flake Tracker",
        description: "Detect intermittently failing tests across recent runs and summarize probable nondeterminism sources.",
        category: "ci",
        default_schedule: "0 7 * * 1-5",
        prompt_template: "Analyze recent test and CI histories to identify flaky or intermittently failing tests. Rank the top offenders by frequency and inspect each test for timing, concurrency, or shared-state root causes.",
        one_shot: false,
    },
    CronPreset {
        id: "docs-drift-check",
        name: "Docs Drift Check",
        description: "Compare recent code and CLI/API changes against README and docs to surface stale documentation.",
        category: "docs",
        default_schedule: "0 10 * * 3",
        prompt_template: "Compare commits from the past week against README files, API docs, and inline architecture notes. Identify outdated flags, endpoints, schemas, or examples and suggest exact documentation updates.",
        one_shot: false,
    },
    CronPreset {
        id: "branch-cleanup-report",
        name: "Branch Cleanup Report",
        description: "List local and remote branches that are merged or abandoned so they can be pruned safely.",
        category: "git",
        default_schedule: "0 17 * * 5",
        prompt_template: "Inspect local and remote git branches. Categorize branches that are already merged into main, gone on remote, or inactive for >14 days. Produce a dry-run cleanup summary without deleting branches.",
        one_shot: false,
    },
    CronPreset {
        id: "oneshot-repo-audit",
        name: "One-Shot Repo Audit",
        description: "Run a single comprehensive repository health audit covering architecture hotspots, test gaps, and tech debt.",
        category: "audit",
        default_schedule: "once:+5m",
        prompt_template: "Perform a one-shot repository health audit: inspect build/test health, high-churn hotspots, TODO/FIXME debt, error handling consistency, and security hygiene. Deliver a prioritized action plan.",
        one_shot: true,
    },
];

/// Returns the full built-in preset catalog.
pub fn list_presets() -> &'static [CronPreset] {
    PRESETS
}

/// Finds a built-in preset by exact `id`.
pub fn find_preset(id: &str) -> Option<&'static CronPreset> {
    let trimmed = id.trim();
    if trimmed.is_empty() {
        return None;
    }
    PRESETS.iter().find(|preset| preset.id == trimmed)
}

/// Deterministic job ID used when installing a preset with `dedupe: true`.
pub fn dedupe_job_id(preset_id: &str, session_key: Option<&str>) -> String {
    match session_key.map(str::trim).filter(|s| !s.is_empty()) {
        Some(key) => format!("preset:{preset_id}:{key}"),
        None => format!("preset:{preset_id}"),
    }
}

/// Resolves a preset's default or custom-overridden schedule into a concrete expression
/// accepted by [`crate::schedule::next_run_tz`].
///
/// Relative one-shot templates (`once:+<N>s`, `once:+<N>m`, `once:+<N>h`, `once:+<N>d`) are
/// materialized against `now` so a built-in one-shot preset never goes stale.
pub fn resolve_expression(
    preset: &CronPreset,
    custom_schedule: Option<&str>,
    now: DateTime<Utc>,
) -> Result<String, String> {
    let raw = match custom_schedule {
        Some(custom) => {
            let trimmed = custom.trim();
            if trimmed.is_empty() {
                return Err("schedule expression must not be empty".to_owned());
            }
            trimmed
        }
        None => preset.default_schedule,
    };

    if let Some(rel) = raw.strip_prefix("once:+") {
        let delta = parse_relative_offset(rel)?;
        let target = now
            .checked_add_signed(delta)
            .ok_or_else(|| format!("relative one-shot offset `{raw}` overflows timestamp"))?;
        return Ok(format!("once:{}", target.to_rfc3339()));
    }

    Ok(raw.to_owned())
}

fn parse_relative_offset(raw: &str) -> Result<TimeDelta, String> {
    if raw.len() < 2 {
        return Err(format!("invalid relative one-shot offset `once:+{raw}`"));
    }
    let (digits, unit) = raw.split_at(raw.len() - 1);
    let amount: i64 = digits
        .parse()
        .map_err(|_| format!("invalid relative one-shot offset `once:+{raw}`"))?;
    if amount <= 0 {
        return Err(format!(
            "relative one-shot offset `once:+{raw}` must be positive"
        ));
    }
    let delta = match unit {
        "s" => TimeDelta::try_seconds(amount),
        "m" => TimeDelta::try_minutes(amount),
        "h" => TimeDelta::try_hours(amount),
        "d" => TimeDelta::try_days(amount),
        _ => {
            return Err(format!(
                "unsupported relative one-shot unit in `once:+{raw}` (expected s, m, h, or d)"
            ))
        }
    };
    delta.ok_or_else(|| format!("relative one-shot offset `once:+{raw}` is out of range"))
}

#[cfg(test)]
mod tests {
    use super::*;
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
            let next = crate::schedule::next_run_tz(&resolved, now, None).unwrap_or_else(|err| {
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
}
