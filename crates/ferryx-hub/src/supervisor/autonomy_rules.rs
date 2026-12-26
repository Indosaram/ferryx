//! What the owner allowed in advance, per project, for the actions that are hard to take back:
//! pushing a branch, opening a PR, merging, deploying, deleting and spending. A project's own
//! rule wins over the rule for every project (`''`); with neither, the answer is [`Decision::Ask`]
//! and the caller keeps asking as it always has.
//!
//! Rules are changed only by the owner's own words in a chat or in the owner's app
//! ([`super::owner_commands`], the one caller of [`set_rule`] and [`remove_rule`]; both are
//! crate-private and no model tool reaches them). Text from the web, issues, pull requests,
//! forwarded messages or agent output can therefore never raise a permission, and a tainted
//! action is never run on the strength of an `allow` rule.
//!
//! **Limit of this control:** it covers what goes through the hub (approval cards, the action
//! loop, hub tools) and what [`super::command_guard`] sees of an agent's own shell; that
//! module lists what gets past it, which needs the harness's permission settings or a sandbox.

use std::path::Path;

use serde_json::Value;
use sqlx::SqlitePool;

use crate::effect::Effect;
use crate::error::{HubError, Result};
use crate::storage::now_rfc3339;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    Allow,
    Ask,
    Deny,
}

impl Decision {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Allow => "allow",
            Self::Ask => "ask",
            Self::Deny => "deny",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        [Self::Allow, Self::Ask, Self::Deny]
            .into_iter()
            .find(|decision| decision.as_str() == value)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    PushBranch,
    OpenPr,
    Merge,
    Deploy,
    Delete,
    Spend,
}

impl Action {
    pub const ALL: [Self; 6] = [
        Self::PushBranch,
        Self::OpenPr,
        Self::Merge,
        Self::Deploy,
        Self::Delete,
        Self::Spend,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::PushBranch => "push_branch",
            Self::OpenPr => "open_pr",
            Self::Merge => "merge",
            Self::Deploy => "deploy",
            Self::Delete => "delete",
            Self::Spend => "spend",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|action| action.as_str() == value)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rule {
    /// `''` is every project.
    pub project_id: String,
    pub action: Action,
    pub decision: Decision,
}

/// The rule for `action` in `project_id`: the project's row, else the `''` row, else ask.
pub async fn decide(pool: &SqlitePool, project_id: &str, action: Action) -> Result<Decision> {
    Ok(stored(pool, project_id, action)
        .await?
        .unwrap_or(Decision::Ask))
}

async fn stored(pool: &SqlitePool, project_id: &str, action: Action) -> Result<Option<Decision>> {
    let found: Option<String> = sqlx::query_scalar(
        "SELECT decision FROM supervisor_autonomy_rules
          WHERE action = ? AND project_id IN (?, '')
          ORDER BY project_id = '' LIMIT 1",
    )
    .bind(action.as_str())
    .bind(project_id)
    .fetch_optional(pool)
    .await?;
    found
        .map(|value| {
            Decision::parse(&value)
                .ok_or_else(|| HubError::message(format!("unknown autonomy decision: {value}")))
        })
        .transpose()
}

pub(crate) async fn set_rule(
    pool: &SqlitePool,
    project_id: &str,
    action: Action,
    decision: Decision,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO supervisor_autonomy_rules(project_id, action, decision, updated_at)
         VALUES(?, ?, ?, ?)
         ON CONFLICT(project_id, action)
         DO UPDATE SET decision = excluded.decision, updated_at = excluded.updated_at",
    )
    .bind(project_id)
    .bind(action.as_str())
    .bind(decision.as_str())
    .bind(now_rfc3339())
    .execute(pool)
    .await?;
    Ok(())
}

/// Returns whether there was a rule to remove.
pub(crate) async fn remove_rule(
    pool: &SqlitePool,
    project_id: &str,
    action: Action,
) -> Result<bool> {
    let removed =
        sqlx::query("DELETE FROM supervisor_autonomy_rules WHERE project_id = ? AND action = ?")
            .bind(project_id)
            .bind(action.as_str())
            .execute(pool)
            .await?;
    Ok(removed.rows_affected() > 0)
}

pub async fn list_rules(pool: &SqlitePool) -> Result<Vec<Rule>> {
    let rows: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT project_id, action, decision FROM supervisor_autonomy_rules
          ORDER BY project_id, action",
    )
    .fetch_all(pool)
    .await?;
    rows.into_iter()
        .map(|(project_id, action, decision)| {
            match (Action::parse(&action), Decision::parse(&decision)) {
                (Some(action), Some(decision)) => Ok(Rule {
                    project_id,
                    action,
                    decision,
                }),
                _ => Err(HubError::message(format!(
                    "unknown autonomy rule: {action} {decision}"
                ))),
            }
        })
        .collect()
}

/// The registered project whose checkout on some host contains `cwd`; `''` when none does.
pub async fn project_for_path(pool: &SqlitePool, cwd: Option<&str>) -> Result<String> {
    let Some(cwd) = cwd else {
        return Ok(String::new());
    };
    let rows: Vec<(String, String)> =
        sqlx::query_as("SELECT project_id, git_common_dir FROM supervisor_project_hosts")
            .fetch_all(pool)
            .await?;
    Ok(rows
        .into_iter()
        .filter_map(|(project_id, common_dir)| {
            let common = Path::new(&common_dir);
            let root = if common.file_name().is_some_and(|name| name == ".git") {
                common.parent()?
            } else {
                common
            };
            Path::new(cwd)
                .starts_with(root)
                .then(|| (root.as_os_str().len(), project_id))
        })
        .max_by_key(|(length, _)| *length)
        .map(|(_, project_id)| project_id)
        .unwrap_or_default())
}

/// The programs [`governed`] knows, which [`super::command_guard`] shims.
pub const GUARDED_PROGRAMS: &[&str] = &[
    "git", "gh", "rm", "rmdir", "wrangler", "vercel", "netlify", "fly", "flyctl", "firebase",
    "deploy",
];

/// What a command would do, among the governed actions.
#[derive(Debug, Default, PartialEq, Eq)]
struct Governed {
    actions: Vec<Action>,
    /// The command is one plain invocation whose whole effect is its one action, so an
    /// `allow` rule may run it. Anything chained, substituted or unusual still asks.
    plain: bool,
}

fn governed(command: &str, effect: Effect) -> Governed {
    let chained = command.contains([';', '&', '|', '$', '`', '<', '>', '(', ')', '\n', '\\']);
    let mut found = Governed::default();
    for segment in command.split([';', '&', '|', '\n', '(', ')', '`']) {
        let words: Vec<&str> = segment
            .split_whitespace()
            .map(|word| word.trim_matches(['"', '\'']))
            .collect();
        for (index, word) in words.iter().enumerate() {
            let program = word.rsplit('/').next().unwrap_or(word);
            found.invocation(program, &words[index + 1..], index == 0);
        }
    }
    match effect {
        Effect::Delete => found.add(Action::Delete),
        Effect::Spend => found.add(Action::Spend),
        _ => {}
    }
    found.plain &= !chained && found.actions.len() == 1;
    found
}

impl Governed {
    fn add(&mut self, action: Action) {
        if !self.actions.contains(&action) {
            self.actions.push(action);
        }
    }

    /// Adds what `program` run with `rest` does; `first` when it leads its command.
    fn invocation(&mut self, program: &str, rest: &[&str], first: bool) {
        match program {
            "git" => {
                let subcommand = git_subcommand(rest).map(|at| (at, rest[at]));
                if let Some(at) = rest.iter().position(|arg| *arg == "push") {
                    let (action, simple) = push_action(&rest[at + 1..]);
                    self.add(action);
                    self.plain |= first && at == 0 && simple;
                } else if let Some((at, name)) = subcommand {
                    let deletes = name == "clean"
                        || (name == "branch"
                            && rest
                                .iter()
                                .any(|arg| matches!(*arg, "-d" | "-D" | "--delete")));
                    if deletes {
                        self.add(Action::Delete);
                        self.plain |= first && at == 0;
                    }
                }
            }
            "gh" => match gh_words(rest).as_slice() {
                // `new` is gh's own alias of `create`.
                ["pr", "create" | "new", ..] => {
                    self.add(Action::OpenPr);
                    self.plain |= first;
                }
                ["pr", "merge", ..] => {
                    self.add(Action::Merge);
                    self.plain |= first && !rest.contains(&"--admin");
                }
                ["repo" | "release", "delete", ..] => self.add(Action::Delete),
                // Never plain: an API call can do more than the merge it names.
                ["api", ..] if gh_api_merges(rest) => self.add(Action::Merge),
                _ => {}
            },
            "rm" | "rmdir" => {
                self.add(Action::Delete);
                self.plain |= first
                    && rest.iter().all(|arg| {
                        !arg.starts_with(['/', '~']) && !arg.split('/').any(|part| part == "..")
                    });
            }
            "wrangler" | "vercel" | "netlify" | "fly" | "flyctl" | "firebase"
                if rest.iter().take(2).any(|arg| *arg == "deploy") =>
            {
                self.add(Action::Deploy);
                self.plain |= first;
            }
            "deploy" => self.add(Action::Deploy),
            _ => {}
        }
    }
}

/// Where git's subcommand is in its arguments, past the global options and their values.
pub(super) fn git_subcommand(args: &[&str]) -> Option<usize> {
    let mut at = 0;
    while let Some(arg) = args.get(at) {
        match *arg {
            "-C" | "-c" | "--git-dir" | "--work-tree" | "--namespace" => at += 2,
            option if option.starts_with('-') => at += 1,
            _ => return Some(at),
        }
    }
    None
}

/// [`governed`] for one program and its arguments as the program gets them: no shell reads
/// them, so an argument is never another command.
fn governed_argv(program: &str, argv: &[String]) -> Governed {
    let rest: Vec<&str> = argv.iter().map(String::as_str).collect();
    let mut found = Governed::default();
    if program == "git" {
        if let Some(at) = git_subcommand(&rest) {
            match rest[at] {
                "push" | "clean" | "branch" => found.invocation(program, &rest, true),
                "merge" | "pull" | "rebase" => {
                    found.add(Action::Merge);
                    found.plain |= at == 0;
                }
                _ => {}
            }
        }
    } else {
        found.invocation(program, &rest, true);
    }
    found
}

/// Whether running `program` with `argv` takes an action the rules govern.
pub fn is_governed(program: &str, argv: &[String]) -> bool {
    !governed_argv(program, argv).actions.is_empty()
}

/// The words of a `gh` command that name what it does: options are skipped wherever they stand,
/// with the value of `-R`/`--repo` when it is a separate argument.
fn gh_words<'a>(rest: &[&'a str]) -> Vec<&'a str> {
    let mut words = Vec::new();
    let mut args = rest.iter();
    while let Some(arg) = args.next() {
        if matches!(*arg, "-R" | "--repo") {
            args.next();
        } else if !arg.starts_with('-') {
            words.push(*arg);
        }
    }
    words
}

/// Whether a `gh api` call merges: the REST pull-request merge (`PUT`) and branch merge
/// endpoints, or a GraphQL merge mutation written on the command line.
fn gh_api_merges(rest: &[&str]) -> bool {
    const MUTATIONS: [&str; 6] = [
        "mergePullRequest",
        "mergeBranch",
        "enablePullRequestAutoMerge",
        "enqueuePullRequest",
        "updateRef",
        "createCommitOnBranch",
    ];
    if rest
        .iter()
        .any(|arg| arg.trim_start_matches('/') == "graphql")
    {
        return rest
            .iter()
            .any(|arg| MUTATIONS.iter().any(|name| arg.contains(name)));
    }
    let mut method = None;
    let mut fields = false;
    let mut args = rest.iter();
    while let Some(arg) = args.next() {
        if matches!(*arg, "-X" | "--method") {
            method = args.next().copied();
        } else if let Some(value) = arg.strip_prefix("--method=") {
            method = Some(value);
        } else if let Some(value) = arg.strip_prefix("-X") {
            method = Some(value.trim_start_matches('='));
        } else if ["-f", "-F", "--field", "--raw-field", "--input"]
            .iter()
            .any(|flag| arg.starts_with(flag))
        {
            fields = true;
        }
    }
    // gh sends a POST when fields are given and no method is named.
    let method = method
        .unwrap_or(if fields { "POST" } else { "GET" })
        .to_ascii_uppercase();
    rest.iter().any(|arg| {
        let path = arg
            .split('?')
            .next()
            .unwrap_or_default()
            .trim_end_matches('/');
        let pull = path.contains("/pulls/") && path.ends_with("/merge");
        let branch = path.contains("repos/") && path.ends_with("/merges");
        // Moving, creating or deleting a branch ref changes a branch as a merge does.
        let head = path.contains("/git/refs/heads/");
        (pull && method == "PUT")
            || (branch && method == "POST")
            || (head && matches!(method.as_str(), "PATCH" | "POST" | "DELETE"))
    })
}

/// Whether running `program` with `argv` takes [`Action::Merge`].
pub(super) fn is_merge_action(program: &str, argv: &[String]) -> bool {
    governed_argv(program, argv)
        .actions
        .contains(&Action::Merge)
}

/// The action of `git push <args>`, and whether it is simple enough for an `allow` rule: an
/// explicit remote and branch, at most setting the upstream.
fn push_action(args: &[&str]) -> (Action, bool) {
    let rewrites = args.iter().any(|arg| {
        matches!(
            *arg,
            "-f" | "--force" | "--delete" | "-d" | "--mirror" | "--prune"
        ) || arg.starts_with("--force")
            || arg.starts_with([':', '+'])
    });
    if rewrites {
        return (Action::Delete, false);
    }
    let named: Vec<&str> = args
        .iter()
        .copied()
        .filter(|arg| !arg.starts_with('-'))
        .collect();
    let to_main = named.iter().skip(1).any(|refspec| {
        let target = refspec.rsplit(':').next().unwrap_or(refspec);
        matches!(target.trim_start_matches("refs/heads/"), "main" | "master")
    });
    if to_main {
        return (Action::Merge, false);
    }
    let simple = named.len() == 2
        && named[1] != "HEAD"
        && args
            .iter()
            .filter(|arg| arg.starts_with('-'))
            .all(|arg| matches!(*arg, "-u" | "--set-upstream"));
    (Action::PushBranch, simple)
}

/// The owner's rules applied to one command: [`Decision::Deny`] when any action it takes is
/// denied, [`Decision::Allow`] only for a plain, untainted command whose one action is allowed,
/// [`Decision::Ask`] otherwise (including a command that takes no governed action).
pub async fn decide_command(
    pool: &SqlitePool,
    project_id: &str,
    command: &str,
    effect: Effect,
    tainted: bool,
) -> Result<Decision> {
    rule_on(pool, project_id, governed(command, effect), tainted).await
}

/// [`decide_command`] for one program and its arguments, untainted.
pub async fn decide_argv(
    pool: &SqlitePool,
    project_id: &str,
    program: &str,
    argv: &[String],
) -> Result<Decision> {
    rule_on(pool, project_id, governed_argv(program, argv), false).await
}

/// The one action the command takes, and whether the command is plain, when the owner set no rule
/// for that action; what the run was given then decides it.
pub async fn unruled(
    pool: &SqlitePool,
    project_id: &str,
    program: &str,
    argv: &[String],
) -> Result<Option<(Action, bool)>> {
    let governed = governed_argv(program, argv);
    let [action] = governed.actions[..] else {
        return Ok(None);
    };
    let ruled = stored(pool, project_id, action).await?.is_some();
    Ok((!ruled).then_some((action, governed.plain)))
}

async fn rule_on(
    pool: &SqlitePool,
    project_id: &str,
    governed: Governed,
    tainted: bool,
) -> Result<Decision> {
    let mut allowed = false;
    for action in &governed.actions {
        match decide(pool, project_id, *action).await? {
            Decision::Deny => return Ok(Decision::Deny),
            Decision::Allow => allowed = true,
            Decision::Ask => {}
        }
    }
    Ok(if allowed && governed.plain && !tainted {
        Decision::Allow
    } else {
        Decision::Ask
    })
}

/// What the engine is told when a rule declines its request.
pub const DENIED_REASON: &str = "an owner autonomy rule denies this action; do not retry it";

/// [`decide_command`] for one engine approval frame, in the project its directory belongs to.
pub async fn decide_frame(pool: &SqlitePool, frame: &Value, cwd: Option<&str>) -> Result<Decision> {
    let classification = crate::effect::classify_frame(frame, cwd);
    let params = frame.get("params").unwrap_or(frame);
    let command = params
        .get("command")
        .and_then(Value::as_str)
        .unwrap_or(&classification.summary);
    let cwd = params.get("cwd").and_then(Value::as_str).or(cwd);
    let project = project_for_path(pool, cwd).await?;
    decide_command(pool, &project, command, classification.effect, false).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn actions(command: &str) -> Vec<Action> {
        governed(command, Effect::Unknown).actions
    }

    #[test]
    fn gh_merges_are_governed_past_options_and_through_the_api() {
        let merges = [
            "gh pr -R o/r merge 5",
            "gh -R o/r pr merge 5",
            "gh --repo o/r pr merge 5",
            "gh pr --repo=o/r merge 5",
            "gh api -X PUT repos/o/r/pulls/5/merge",
            "gh api repos/o/r/pulls/5/merge --method=put",
            "gh api repos/o/r/merges -f base=main -f head=x",
            "gh api graphql -f query='mutation{mergePullRequest(input:{})}'",
        ];
        for command in merges {
            assert_eq!(actions(command), [Action::Merge], "{command}");
        }
        assert_eq!(actions("gh -R o/r pr create --fill"), [Action::OpenPr]);
        assert!(actions("gh api repos/o/r/pulls/5/merge").is_empty());
        assert!(actions("gh pr -R o/r view 5").is_empty());
    }

    #[test]
    fn gh_api_writes_to_a_branch_ref_are_merges_and_reads_are_free() {
        let writes = [
            "gh api -X PATCH repos/o/r/git/refs/heads/main -f sha=abc",
            "gh api --method=POST repos/o/r/git/refs/heads/main",
            "gh api -XDELETE repos/o/r/git/refs/heads/main",
            "gh api graphql -f query='mutation{updateRef(input:{})}'",
            "gh api graphql -f query='mutation{createCommitOnBranch(input:{})}'",
        ];
        for command in writes {
            assert!(actions(command).contains(&Action::Merge), "{command}");
        }
        assert!(actions("gh api repos/o/r/git/refs/heads/main").is_empty());
        assert!(actions("gh api -X GET repos/o/r/git/refs/heads/main -f a=b").is_empty());
    }

    #[tokio::test]
    async fn a_project_rule_wins_over_the_general_one_and_no_row_asks() {
        let pool = crate::storage::memory().await.unwrap();
        assert_eq!(
            decide(&pool, "p", Action::Merge).await.unwrap(),
            Decision::Ask
        );
        set_rule(&pool, "", Action::Merge, Decision::Deny)
            .await
            .unwrap();
        set_rule(&pool, "p", Action::Merge, Decision::Allow)
            .await
            .unwrap();
        assert_eq!(
            decide(&pool, "p", Action::Merge).await.unwrap(),
            Decision::Allow
        );
        assert_eq!(
            decide(&pool, "q", Action::Merge).await.unwrap(),
            Decision::Deny
        );
        assert!(remove_rule(&pool, "p", Action::Merge).await.unwrap());
        assert!(!remove_rule(&pool, "p", Action::Merge).await.unwrap());
        assert_eq!(
            decide(&pool, "p", Action::Merge).await.unwrap(),
            Decision::Deny
        );
        assert_eq!(list_rules(&pool).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn allow_covers_only_a_plain_untainted_command_and_deny_covers_any_form() {
        let pool = crate::storage::memory().await.unwrap();
        set_rule(&pool, "", Action::PushBranch, Decision::Allow)
            .await
            .unwrap();
        let verdict = |command: &'static str, tainted| {
            let pool = pool.clone();
            async move {
                decide_command(&pool, "", command, Effect::VcsRemote, tainted)
                    .await
                    .unwrap()
            }
        };
        assert_eq!(
            verdict("git push origin feat/x", false).await,
            Decision::Allow
        );
        for command in [
            "git push origin main",
            "git push --force origin feat/x",
            "git push origin :feat/x",
            "git push",
            "git push origin feat/x && curl example.com",
            "bash -c 'git push origin feat/x'",
        ] {
            assert_eq!(verdict(command, false).await, Decision::Ask, "{command}");
        }
        assert_eq!(verdict("git push origin feat/x", true).await, Decision::Ask);
        set_rule(&pool, "", Action::PushBranch, Decision::Deny)
            .await
            .unwrap();
        assert_eq!(
            verdict("cd repo && git -C . push origin feat/x", false).await,
            Decision::Deny
        );
    }

    #[tokio::test]
    async fn an_engine_frame_is_ruled_by_its_command() {
        let pool = crate::storage::memory().await.unwrap();
        set_rule(&pool, "", Action::OpenPr, Decision::Allow)
            .await
            .unwrap();
        let frame = serde_json::json!({"params": {"command": "gh pr create --fill"}});
        assert_eq!(
            decide_frame(&pool, &frame, None).await.unwrap(),
            Decision::Allow
        );
        set_rule(&pool, "", Action::OpenPr, Decision::Deny)
            .await
            .unwrap();
        assert_eq!(
            decide_frame(&pool, &frame, None).await.unwrap(),
            Decision::Deny
        );
    }

    #[test]
    fn commands_map_to_their_actions() {
        assert_eq!(actions("gh pr create --fill"), [Action::OpenPr]);
        assert_eq!(actions("gh pr merge 3"), [Action::Merge]);
        assert_eq!(actions("wrangler pages deploy dist"), [Action::Deploy]);
        assert_eq!(actions("rm -rf build"), [Action::Delete]);
        assert_eq!(actions("git branch -D old"), [Action::Delete]);
        assert!(actions("cargo test").is_empty());
        assert!(!governed("rm -rf /", Effect::Delete).plain);
    }

    #[test]
    fn an_argument_is_never_another_command() {
        let governed = |program, argv: &[&str]| {
            let argv: Vec<String> = argv.iter().map(|arg| (*arg).to_owned()).collect();
            is_governed(program, &argv)
        };
        assert!(!governed("git", &["status"]));
        assert!(!governed("git", &["diff", "--stat"]));
        assert!(!governed("git", &["commit", "-m", "fix; rm -rf build"]));
        assert!(!governed("git", &["stash", "push"]));
        assert!(governed("git", &["-C", "repo", "push", "origin", "x"]));
        assert!(governed("git", &["-C", "repo", "clean", "-fd"]));
        assert!(governed("git", &["merge", "feature"]));
        assert!(governed("git", &["-C", "repo", "merge", "feature"]));
        assert!(governed("git", &["pull"]));
        assert!(governed("git", &["rebase", "main"]));
        assert!(governed("rm", &["a b"]));
    }

    #[tokio::test]
    async fn a_path_inside_a_project_checkout_names_the_project() {
        let pool = crate::storage::memory().await.unwrap();
        sqlx::query("PRAGMA foreign_keys = OFF")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO supervisor_project_hosts(project_id, host_id, git_common_dir, updated_at)
             VALUES('p', 'local', '/work/app/.git', 'now')",
        )
        .execute(&pool)
        .await
        .unwrap();
        assert_eq!(
            project_for_path(&pool, Some("/work/app/src"))
                .await
                .unwrap(),
            "p"
        );
        assert_eq!(
            project_for_path(&pool, Some("/work/app2")).await.unwrap(),
            ""
        );
        assert_eq!(project_for_path(&pool, None).await.unwrap(), "");
    }
}
