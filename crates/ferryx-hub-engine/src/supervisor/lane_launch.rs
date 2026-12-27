//! What the hub tells a launcher about a supervisor lane pane ([`LaneLaunch`]), and the rules a
//! launcher applies with it: when it may answer the agent's folder-trust dialog itself, and
//! how a pinned lane model is passed and read back.
//!
//! # Auto-trust rule
//!
//! A lane pane opens in a worktree the hub just created, so a coding agent that asks whether
//! it may work in an unknown folder always asks there, and nobody is watching to answer. The
//! hub answers it only when all of these hold, every one decided from stored data:
//!
//! 1. the pane's cwd is a worktree the hub itself created for this lane: a registered
//!    `lane_owned_worktrees` row on a branch, at exactly that path;
//! 2. that path is the hub's auto worktree layout, `<parent>/<repo>-lanes/<key>`, beside its
//!    source repository `<parent>/<repo>`; on a paired host, the path that host itself reported
//!    creating for this lane (its managed worktree layout is the host's to name);
//! 3. the owner already trusts the source repository: the agent's own trust store marks it (or
//!    a directory above it) trusted, or the goal's supervisor project is mapped on this host to
//!    exactly that repository (the owner registered it for supervised work).
//!
//! Otherwise the dialog is left alone and the delivery refuses with the pane's reason. The
//! launcher still checks the screen before it answers ([`auto_trust`] only says it may).
//!
//! # Lane model pin
//!
//! `FERRYX_HUB_LANE_MODEL` (a hub setting) pins the model every lane agent starts with. Unset,
//! nothing is pinned and the launch is unchanged. Set, claude and codex start with their
//! `--model` flag ([`model_args`]), the model the agent reports in its own SessionStart hook
//! must be that model ([`model_matches`]), and any other agent is not started.
use std::path::Path;

use sqlx::SqlitePool;

use super::{SupervisorError, SupervisorGoal};
use crate::agent_control::{LaneLaunch, OwnedWorktree};

/// The hub setting that pins the lane model.
pub const LANE_MODEL_KEY: &str = "FERRYX_HUB_LANE_MODEL";

/// The owner's pinned lane model, when set and not blank.
pub fn pinned_model() -> Option<String> {
    crate::hub_env::var(LANE_MODEL_KEY)
        .ok()
        .map(|model| model.trim().to_owned())
        .filter(|model| !model.is_empty())
}

/// The lane context for a pane opening in `cwd` for `goal` on `host_id`.
pub async fn context(
    pool: &SqlitePool,
    goal: &SupervisorGoal,
    host_id: &str,
    cwd: &str,
) -> Result<LaneLaunch, SupervisorError> {
    // A delivery repair opens in the repaired goal's worktree.
    let tree_lane = super::delivery_driver::tree_lane(pool, &goal.lane_key).await?;
    let owned: Option<(String, String, Option<String>)> = sqlx::query_as(
        "SELECT path, repo, host_id FROM lane_owned_worktrees
         WHERE lane_key = ? AND path = ? AND state = 'registered' AND branch IS NOT NULL
           AND (host_id IS NULL OR host_id = ?)
         ORDER BY host_id IS NULL LIMIT 1",
    )
    .bind(&tree_lane)
    .bind(cwd)
    .bind(host_id)
    .fetch_optional(pool)
    .await?;
    let owned_worktree = owned.map(|(path, repo, host_id)| OwnedWorktree {
        path,
        repo,
        host_id,
    });
    let registered_project = match &owned_worktree {
        Some(tree) => {
            let common: Option<String> = sqlx::query_scalar(
                "SELECT git_common_dir FROM supervisor_project_hosts
                 WHERE project_id = ? AND host_id = ?",
            )
            .bind(&goal.project_id)
            .bind(host_id)
            .fetch_optional(pool)
            .await?;
            common.is_some_and(|common| common_dir_is_repo(&common, &tree.repo))
        }
        None => false,
    };
    Ok(LaneLaunch {
        owned_worktree,
        registered_project,
        model: pinned_model(),
    })
}

fn trimmed(path: &str) -> &str {
    let trimmed = path.trim_end_matches(['/', '\\']);
    if trimmed.is_empty() {
        path
    } else {
        trimmed
    }
}

/// Whether a project's git common dir (`<repo>/.git`, or a bare repository's own directory) is
/// the repository whose top level is `repo`.
pub fn common_dir_is_repo(common_dir: &str, repo: &str) -> bool {
    let common = trimmed(common_dir);
    let repo = trimmed(repo);
    let without_git = common
        .strip_suffix("/.git")
        .or_else(|| common.strip_suffix("\\.git"));
    common == repo || without_git == Some(repo)
}

/// Whether `path` is the hub's auto worktree layout for `repo`: `<parent>/<repo name>-lanes/<key>`.
pub fn is_auto_worktree_of(path: &str, repo: &str) -> bool {
    let path = Path::new(trimmed(path));
    let repo = Path::new(trimmed(repo));
    let (Some(name), Some(parent)) = (repo.file_name(), repo.parent()) else {
        return false;
    };
    let lanes = parent.join(format!("{}-lanes", name.to_string_lossy()));
    path.parent() == Some(lanes.as_path()) && path.file_name().is_some()
}

/// The worktree whose trust dialog the launcher may answer for a pane in `cwd`, or why not.
/// `agent_trusts_repo` is the agent's own trust store's answer for the source repository.
pub fn auto_trust<'a>(
    lane: &'a LaneLaunch,
    cwd: &str,
    agent_trusts_repo: bool,
) -> Result<&'a OwnedWorktree, String> {
    let Some(tree) = &lane.owned_worktree else {
        return Err(format!(
            "{cwd} is not a worktree the hub created for this lane"
        ));
    };
    if trimmed(&tree.path) != trimmed(cwd) {
        return Err(format!(
            "the pane opened in {cwd}, not in the hub's worktree {}",
            tree.path
        ));
    }
    if tree.host_id.is_none() && !is_auto_worktree_of(&tree.path, &tree.repo) {
        return Err(format!(
            "{} is not under {}-lanes beside its repository",
            tree.path, tree.repo
        ));
    }
    if !(agent_trusts_repo || lane.registered_project) {
        return Err(format!(
            "the owner has not trusted {} (not trusted by the agent, not a registered supervisor project on this host)",
            tree.repo
        ));
    }
    Ok(tree)
}

/// Where Claude Code keeps its global config, with its per-folder trust:
/// `$CLAUDE_CONFIG_DIR/.claude.json` when set, else `<home>/.claude.json`.
pub fn claude_config_path(
    config_dir: Option<&str>,
    home: Option<&Path>,
) -> Option<std::path::PathBuf> {
    match config_dir.map(str::trim).filter(|dir| !dir.is_empty()) {
        Some(dir) => Some(Path::new(dir).join(".claude.json")),
        None => home.map(|home| home.join(".claude.json")),
    }
}

/// Whether Claude Code's config marks `repo`, or a directory above it, trusted
/// (`projects[<dir>].hasTrustDialogAccepted`), as Claude Code itself checks. Read only: the
/// hub never writes this file, which a running Claude Code rewrites whole.
pub fn claude_trusts(config: &serde_json::Value, repo: &str) -> bool {
    let Some(projects) = config
        .get("projects")
        .and_then(serde_json::Value::as_object)
    else {
        return false;
    };
    Path::new(trimmed(repo)).ancestors().any(|dir| {
        let native = dir.to_string_lossy();
        let forward = native.replace('\\', "/");
        [&*native, forward.as_str()].iter().any(|key| {
            projects
                .get(*key)
                .and_then(|project| project.get("hasTrustDialogAccepted"))
                .and_then(serde_json::Value::as_bool)
                == Some(true)
        })
    })
}

/// The launch arguments that start `agent` on `model`, or `None` for an agent the hub cannot
/// pin.
pub fn model_args(agent: &str, model: &str) -> Option<Vec<String>> {
    match agent {
        "claude" | "codex" => Some(vec!["--model".to_owned(), model.to_owned()]),
        _ => None,
    }
}

/// Whether the model an agent reported is the pinned one: the same id, ignoring case and
/// surrounding space, and allowing Claude Code's context-window suffix (`claude-opus-5-5[1m]`).
pub fn model_matches(pinned: &str, reported: &str) -> bool {
    let pinned = pinned.trim().to_ascii_lowercase();
    let reported = reported.trim().to_ascii_lowercase();
    if pinned.is_empty() {
        return false;
    }
    reported == pinned
        || reported
            .strip_prefix(&pinned)
            .is_some_and(|rest| rest.starts_with('[') && rest.ends_with(']'))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lane(path: &str, repo: &str, registered: bool) -> LaneLaunch {
        LaneLaunch {
            owned_worktree: Some(OwnedWorktree {
                path: path.into(),
                repo: repo.into(),
                host_id: None,
            }),
            registered_project: registered,
            model: None,
        }
    }

    #[test]
    fn only_the_hubs_own_worktree_of_a_trusted_repository_is_auto_trusted() {
        let path = "/code/app-lanes/lane-7";
        // Trusted by the agent, or registered on this host: either is the owner's trust.
        assert!(auto_trust(&lane(path, "/code/app", false), path, true).is_ok());
        assert!(auto_trust(&lane(path, "/code/app", true), path, false).is_ok());
        assert_eq!(
            auto_trust(
                &lane(path, "/code/app", true),
                "/code/app-lanes/lane-7/",
                false
            )
            .map(|tree| tree.path.clone()),
            Ok(path.to_owned())
        );
        // Neither: the owner never trusted the source.
        assert!(auto_trust(&lane(path, "/code/app", false), path, false)
            .unwrap_err()
            .contains("has not trusted /code/app"));
        // Not a hub-created worktree at all.
        assert!(auto_trust(&LaneLaunch::default(), path, true)
            .unwrap_err()
            .contains("not a worktree the hub created"));
        // The pane opened somewhere else than the recorded worktree.
        assert!(
            auto_trust(&lane(path, "/code/app", true), "/code/app", true)
                .unwrap_err()
                .contains("not in the hub's worktree")
        );
        // A recorded worktree outside the `<repo>-lanes` layout.
        for odd in [
            "/tmp/lane-7",
            "/code/other-lanes/lane-7",
            "/code/app-lanes/x/lane-7",
        ] {
            assert!(
                auto_trust(&lane(odd, "/code/app", true), odd, true).is_err(),
                "{odd}"
            );
        }
    }

    #[test]
    fn a_paired_hosts_own_worktree_is_trusted_only_for_a_project_registered_on_that_host() {
        let path = "/srv/app/.ferryx-worktrees/ws/lane-7";
        let remote = |registered: bool| LaneLaunch {
            owned_worktree: Some(OwnedWorktree {
                path: path.into(),
                repo: "/srv/app".into(),
                host_id: Some("far".into()),
            }),
            registered_project: registered,
            model: None,
        };
        // The host named the tree when it created it: its layout is not the local one.
        assert!(auto_trust(&remote(true), path, false).is_ok());
        assert!(auto_trust(&remote(false), path, false)
            .unwrap_err()
            .contains("has not trusted /srv/app"));
        assert!(auto_trust(&remote(true), "/srv/app", false)
            .unwrap_err()
            .contains("not in the hub's worktree"));
    }

    #[test]
    fn the_registered_project_must_be_the_worktrees_own_repository() {
        assert!(common_dir_is_repo("/code/app/.git", "/code/app"));
        assert!(common_dir_is_repo("/code/app/.git/", "/code/app/"));
        assert!(common_dir_is_repo(r"C:\code\app\.git", r"C:\code\app"));
        assert!(common_dir_is_repo("/srv/app.git", "/srv/app.git"));
        assert!(!common_dir_is_repo("/code/other/.git", "/code/app"));
        assert!(!common_dir_is_repo("/code/app2/.git", "/code/app"));
        assert!(!common_dir_is_repo("/.git", "/"));
        // A bare repository named like the top level is another repository.
        assert!(!common_dir_is_repo("/srv/app.git", "/srv/app"));
    }

    #[test]
    fn claudes_trust_is_read_for_the_repository_or_a_folder_above_it() {
        let config = serde_json::json!({
            "projects": {
                "/code/app": {"hasTrustDialogAccepted": true},
                "/code/half": {"hasTrustDialogAccepted": false},
                "/work": {"hasTrustDialogAccepted": true},
                "C:/Users/o/app": {"hasTrustDialogAccepted": true}
            }
        });
        assert!(claude_trusts(&config, "/code/app"));
        assert!(claude_trusts(&config, "/work/nested/repo"));
        assert!(!claude_trusts(&config, "/code/half"));
        assert!(!claude_trusts(&config, "/code/elsewhere"));
        assert!(!claude_trusts(&serde_json::json!({}), "/code/app"));
        // The worktree's own sibling path is not the repository.
        assert!(!claude_trusts(&config, "/code/app-lanes/lane-7"));
        assert_eq!(
            claude_config_path(None, Some(Path::new("/home/o"))),
            Some(Path::new("/home/o/.claude.json").to_path_buf())
        );
        assert_eq!(
            claude_config_path(Some(" /cfg "), Some(Path::new("/home/o"))),
            Some(Path::new("/cfg/.claude.json").to_path_buf())
        );
        assert_eq!(claude_config_path(Some(""), None), None);
    }

    #[cfg(windows)]
    #[test]
    fn claudes_trust_reads_forward_slash_keys_on_windows() {
        let config = serde_json::json!({
            "projects": {"C:/Users/o/app": {"hasTrustDialogAccepted": true}}
        });
        assert!(claude_trusts(&config, r"C:\Users\o\app"));
    }

    #[test]
    fn a_pinned_model_is_passed_to_claude_and_codex_only_and_must_read_back_the_same() {
        assert_eq!(
            model_args("claude", "claude-opus-5-5"),
            Some(vec!["--model".to_owned(), "claude-opus-5-5".to_owned()])
        );
        assert_eq!(
            model_args("codex", "gpt-5.6"),
            Some(vec!["--model".to_owned(), "gpt-5.6".to_owned()])
        );
        assert_eq!(model_args("opencode", "x"), None);
        assert_eq!(model_args("maho", "x"), None);
        assert!(model_matches("claude-opus-5-5", "claude-opus-5-5"));
        assert!(model_matches(" Claude-Opus-5-5 ", "claude-opus-5-5"));
        assert!(model_matches("claude-opus-5-5", "claude-opus-5-5[1m]"));
        assert!(!model_matches("claude-opus-5-5", "claude-haiku-5-5"));
        assert!(!model_matches("claude-opus-5", "claude-opus-5-5"));
        assert!(!model_matches("", ""));
    }
}
