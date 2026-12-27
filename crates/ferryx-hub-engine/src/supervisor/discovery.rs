//! Repositories on this host that the owner can name before any project is registered.
//!
//! A request like "yakugaku에서 X 해줘" names a checkout on disk, not a registered project.
//! [`local_candidates`] lists the main checkouts under the owner's code roots, and
//! [`register`] turns the one a request names into a project mapped on [`LOCAL_HOST_ID`].
//!
//! Roots are `FERRYX_HUB_PROJECT_ROOTS` (a platform path list) when set, else the parents of
//! the supervisor's local checkouts plus `<home>/code`. Each root is walked two levels deep;
//! a candidate is a directory whose `.git` is a directory, so linked worktrees (whose `.git`
//! is a file) and plain directories never become projects.
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use sqlx::SqlitePool;

use super::admission::checkout_root;
use super::autonomy::normalize_remote;
use super::questions::QuestionOption;
use super::{bind_project_host, create_project, SupervisorError};
use crate::agent_control::LOCAL_HOST_ID;

/// The hub env key naming the roots to scan, in the platform's path-list syntax.
pub const PROJECT_ROOTS_KEY: &str = "FERRYX_HUB_PROJECT_ROOTS";

/// The id prefix of a project question option that is a repository on disk, not yet a project.
const DISK_OPTION_PREFIX: &str = "disk:";

/// How long one scan of a root set is reused.
const CACHE_TTL: Duration = Duration::from_secs(10 * 60);

/// Levels below a root that are searched: `<root>/<repo>` and `<root>/<group>/<repo>`.
const MAX_DEPTH: usize = 2;

/// Directory names that never hold an owner's main checkout.
const SKIPPED_NAMES: &[&str] = &["node_modules", "target"];
const SKIPPED_SUFFIXES: &[&str] = &["-wt", "-lanes", "-backups"];

/// A main checkout on this host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    /// The checkout's directory name.
    pub name: String,
    /// The normalized origin URL, else `local:<git common dir>`.
    pub repo_identity: String,
    /// The canonical absolute git common dir.
    pub git_common_dir: String,
}

type Cache = Mutex<HashMap<Vec<PathBuf>, (Instant, Arc<Vec<Candidate>>)>>;

fn cache() -> &'static Cache {
    static CACHE: OnceLock<Cache> = OnceLock::new();
    CACHE.get_or_init(Default::default)
}

/// The main checkouts under the supervisor's roots. A root set is scanned at most once per
/// [`CACHE_TTL`]; the scan runs on the blocking pool.
pub async fn local_candidates(
    pool: &SqlitePool,
    supervisor_id: &str,
) -> Result<Vec<Candidate>, SupervisorError> {
    let roots = roots(pool, supervisor_id).await?;
    if let Some((at, found)) = cache()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(&roots)
    {
        if at.elapsed() < CACHE_TTL {
            return Ok(found.as_ref().clone());
        }
    }
    let found = candidates_in(roots.clone()).await;
    cache()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(roots, (Instant::now(), Arc::new(found.clone())));
    Ok(found)
}

/// The main checkouts under `roots`, scanned on the blocking pool without the cache. A scan
/// that cannot finish finds nothing.
pub async fn candidates_in(roots: Vec<PathBuf>) -> Vec<Candidate> {
    match crate::running_bot::spawn_blocking(move || scan(&roots)).await {
        Ok(found) => found,
        Err(error) => {
            tracing::warn!(%error, "the project roots were not scanned");
            Vec::new()
        }
    }
}

/// The project of `candidate`, created and mapped on this host when it is new. A checkout
/// already mapped on this host keeps its project, and a project that already has a local
/// mapping is never moved.
pub async fn register(
    pool: &SqlitePool,
    supervisor_id: &str,
    candidate: &Candidate,
) -> Result<String, SupervisorError> {
    let bound: Option<String> = sqlx::query_scalar(
        "SELECT h.project_id FROM supervisor_project_hosts h
           JOIN supervisor_projects p ON p.project_id = h.project_id
          WHERE p.supervisor_id = ? AND h.host_id = ? AND h.git_common_dir = ?",
    )
    .bind(supervisor_id)
    .bind(LOCAL_HOST_ID)
    .bind(&candidate.git_common_dir)
    .fetch_optional(pool)
    .await?;
    if let Some(project_id) = bound {
        return Ok(project_id);
    }
    let project = create_project(
        pool,
        supervisor_id,
        &candidate.name,
        &candidate.repo_identity,
    )
    .await?;
    let mapped: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM supervisor_project_hosts WHERE project_id = ? AND host_id = ?)",
    )
    .bind(&project.project_id)
    .bind(LOCAL_HOST_ID)
    .fetch_one(pool)
    .await?;
    if !mapped {
        bind_project_host(
            pool,
            &project.project_id,
            LOCAL_HOST_ID,
            &candidate.git_common_dir,
        )
        .await?;
    }
    tracing::info!(
        project = %project.name,
        git_common_dir = %candidate.git_common_dir,
        "a repository on disk became a project"
    );
    Ok(project.project_id)
}

/// The project question option of `candidate`: its name and checkout path, and an id that
/// [`project_of_option`] registers.
pub fn question_option(candidate: &Candidate) -> QuestionOption {
    QuestionOption {
        id: format!("{DISK_OPTION_PREFIX}{}", candidate.git_common_dir),
        name: candidate.name.clone(),
        path: Some(checkout_root(&candidate.git_common_dir)),
    }
}

/// The project of a project question option: a project id as it is, and a repository on disk
/// ([`question_option`]) registered as in [`register`]. A repository that is no longer a main
/// checkout at its path is not found.
pub async fn project_of_option(
    pool: &SqlitePool,
    supervisor_id: &str,
    option_id: &str,
) -> Result<String, SupervisorError> {
    let Some(git_common_dir) = option_id.strip_prefix(DISK_OPTION_PREFIX) else {
        return Ok(option_id.to_owned());
    };
    let wanted = git_common_dir.to_owned();
    let found = crate::running_bot::spawn_blocking(move || {
        let root = PathBuf::from(checkout_root(&wanted));
        let name = root.file_name()?.to_str()?.to_owned();
        if !root.join(".git").is_dir() {
            return None;
        }
        candidate(&root, name).filter(|candidate| candidate.git_common_dir == wanted)
    })
    .await
    .ok()
    .flatten();
    let Some(candidate) = found else {
        return Err(SupervisorError::NotFound {
            kind: "repository",
            id: git_common_dir.to_owned(),
        });
    };
    register(pool, supervisor_id, &candidate).await
}

/// The roots this supervisor's scan covers.
#[cfg(not(any(test, feature = "test-support")))]
async fn roots(pool: &SqlitePool, supervisor_id: &str) -> Result<Vec<PathBuf>, SupervisorError> {
    configured_roots(pool, supervisor_id).await
}

/// Tests scan only the roots they set for their own supervisor, never the developer's disk.
#[cfg(any(test, feature = "test-support"))]
async fn roots(_pool: &SqlitePool, supervisor_id: &str) -> Result<Vec<PathBuf>, SupervisorError> {
    Ok(test_roots()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(supervisor_id)
        .cloned()
        .unwrap_or_default())
}

#[cfg(any(test, feature = "test-support"))]
fn test_roots() -> &'static Mutex<HashMap<String, Vec<PathBuf>>> {
    static ROOTS: OnceLock<Mutex<HashMap<String, Vec<PathBuf>>>> = OnceLock::new();
    ROOTS.get_or_init(Default::default)
}

/// Sets the roots [`local_candidates`] scans for one supervisor in tests.
#[cfg(any(test, feature = "test-support"))]
pub fn set_test_roots(supervisor_id: &str, roots: Vec<PathBuf>) {
    test_roots()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(supervisor_id.to_owned(), roots);
}

/// The roots from the hub env and the supervisor's local mappings.
pub async fn configured_roots(
    pool: &SqlitePool,
    supervisor_id: &str,
) -> Result<Vec<PathBuf>, SupervisorError> {
    let configured = crate::hub_env::var(PROJECT_ROOTS_KEY).ok();
    let local: Vec<String> = sqlx::query_scalar(
        "SELECT h.git_common_dir FROM supervisor_project_hosts h
           JOIN supervisor_projects p ON p.project_id = h.project_id
          WHERE p.supervisor_id = ? AND h.host_id = ?",
    )
    .bind(supervisor_id)
    .bind(LOCAL_HOST_ID)
    .fetch_all(pool)
    .await?;
    Ok(roots_from(
        configured,
        &local,
        crate::hub_env::home().as_deref(),
    ))
}

/// `configured` split as a path list when it is not blank; else the de-duplicated parents of
/// the checkouts of `git_common_dirs`, then `<home>/code`.
fn roots_from(
    configured: Option<String>,
    git_common_dirs: &[String],
    home: Option<&Path>,
) -> Vec<PathBuf> {
    if let Some(configured) = configured.filter(|value| !value.trim().is_empty()) {
        return std::env::split_paths(&configured)
            .filter(|root| !root.as_os_str().is_empty())
            .collect();
    }
    let mut roots: Vec<PathBuf> = Vec::new();
    let parents = git_common_dirs.iter().filter_map(|dir| {
        Path::new(&checkout_root(dir))
            .parent()
            .map(Path::to_path_buf)
    });
    for root in parents.chain(home.map(|home| home.join("code"))) {
        if !roots.contains(&root) {
            roots.push(root);
        }
    }
    roots
}

/// Every candidate under `roots`, one per git common dir. Relative and unreadable roots are
/// skipped.
fn scan(roots: &[PathBuf]) -> Vec<Candidate> {
    let mut found = Vec::new();
    for root in roots {
        if !root.is_absolute() {
            tracing::warn!(root = %root.display(), "a relative project root was skipped");
            continue;
        }
        visit(root, 1, &mut found);
    }
    found
}

fn visit(dir: &Path, depth: usize, found: &mut Vec<Candidate>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut dirs: Vec<(PathBuf, String)> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let path = entry.path();
            (!skipped(&name) && path.is_dir()).then_some((path, name))
        })
        .collect();
    dirs.sort();
    for (path, name) in dirs {
        if path.join(".git").is_dir() {
            if let Some(candidate) = candidate(&path, name) {
                if !found
                    .iter()
                    .any(|known: &Candidate| known.git_common_dir == candidate.git_common_dir)
                {
                    found.push(candidate);
                }
            }
        } else if depth < MAX_DEPTH {
            visit(&path, depth + 1, found);
        }
    }
}

fn skipped(name: &str) -> bool {
    name.starts_with('.')
        || SKIPPED_NAMES.contains(&name)
        || SKIPPED_SUFFIXES.iter().any(|suffix| name.ends_with(suffix))
}

/// The candidate of one checkout, or `None` when git cannot resolve its common dir.
fn candidate(dir: &Path, name: String) -> Option<Candidate> {
    let common = git(
        dir,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?;
    let common = std::fs::canonicalize(&common).ok()?;
    let common = crate::lanes::worktree::without_verbatim_prefix(common);
    let git_common_dir = common.to_str()?.to_owned();
    let repo_identity = git(dir, &["config", "--get", "remote.origin.url"])
        .map(|url| normalize_remote(&url))
        .filter(|identity| !identity.is_empty())
        .unwrap_or_else(|| format!("local:{git_common_dir}"));
    Some(Candidate {
        name,
        repo_identity,
        git_common_dir,
    })
}

/// One git command in `dir`, free of inherited repository overrides; its trimmed stdout, or
/// `None` on failure or empty output.
fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let output = crate::child_env::std_command("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .stdin(std::process::Stdio::null())
        .output();
    let output = match output {
        Ok(output) => output,
        Err(error) => {
            tracing::debug!(dir = %dir.display(), %error, "git did not run");
            return None;
        }
    };
    if !output.status.success() {
        tracing::debug!(dir = %dir.display(), ?args, "git refused the checkout");
        return None;
    }
    let text = String::from_utf8(output.stdout).ok()?;
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::supervisor::app_work::{project_of_hints, resolve_project, TurnContext};
    use crate::supervisor::ensure_identity;

    const OWNER: &str = "desktop:owner";

    fn git_ok(dir: &Path, args: &[&str]) {
        let output = crate::child_env::std_command("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    /// A scratch root unique to one test, canonical (and plain on Windows).
    fn scratch(name: &str) -> PathBuf {
        crate::lanes::worktree::isolate_test_env();
        let base =
            std::env::temp_dir().join(format!("ferryx-discovery-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        crate::lanes::worktree::without_verbatim_prefix(std::fs::canonicalize(&base).unwrap())
    }

    /// A repository with one commit at `dir`, with `origin` when given.
    fn repo(dir: &Path, origin: Option<&str>) {
        std::fs::create_dir_all(dir).unwrap();
        git_ok(dir, &["init", "-q"]);
        git_ok(dir, &["config", "user.email", "d@example.com"]);
        git_ok(dir, &["config", "user.name", "d"]);
        if let Some(origin) = origin {
            git_ok(dir, &["remote", "add", "origin", origin]);
        }
        std::fs::write(dir.join("a.txt"), "a").unwrap();
        git_ok(dir, &["add", "a.txt"]);
        git_ok(dir, &["-c", "commit.gpgsign=false", "commit", "-qm", "a"]);
    }

    fn common_dir(checkout: &Path) -> String {
        checkout.join(".git").to_string_lossy().into_owned()
    }

    async fn supervisor(roots: Vec<PathBuf>) -> (SqlitePool, String) {
        crate::lanes::worktree::isolate_test_env();
        let pool = crate::storage::memory().await.unwrap();
        let identity = ensure_identity(&pool, OWNER).await.unwrap();
        set_test_roots(&identity.supervisor_id, roots);
        (pool, identity.supervisor_id)
    }

    async fn projects(pool: &SqlitePool) -> Vec<(String, String, String, String)> {
        sqlx::query_as(
            "SELECT p.name, p.repo_identity, h.host_id, h.git_common_dir
               FROM supervisor_projects p
               JOIN supervisor_project_hosts h ON h.project_id = p.project_id
              ORDER BY p.name",
        )
        .fetch_all(pool)
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn a_repository_only_on_disk_resolves_and_is_registered_on_this_host() {
        let base = scratch("only-on-disk");
        let yakugaku = base.join("project").join("yakugaku");
        repo(&yakugaku, Some("https://GitHub.com/Example/Yakugaku.git/"));
        repo(&base.join("other"), None);
        let (pool, supervisor_id) = supervisor(vec![base.clone()]).await;

        let resolved = resolve_project(
            &pool,
            &supervisor_id,
            "yakugaku에서 X 해줘",
            "",
            &TurnContext::default(),
        )
        .await
        .unwrap()
        .expect("the one repository named resolves");
        assert_eq!(resolved.host_id.as_deref(), Some(LOCAL_HOST_ID));
        assert_eq!(
            projects(&pool).await,
            vec![(
                "yakugaku".to_owned(),
                "https://github.com/example/yakugaku".to_owned(),
                LOCAL_HOST_ID.to_owned(),
                common_dir(&yakugaku),
            )]
        );
        let again = resolve_project(
            &pool,
            &supervisor_id,
            "yakugaku 테스트 돌려줘",
            "",
            &TurnContext::default(),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(
            again.project_id, resolved.project_id,
            "the registered project is reused"
        );
        assert_eq!(projects(&pool).await.len(), 1);

        let hinted = project_of_hints(&pool, &supervisor_id, Some("other"), None)
            .await
            .unwrap();
        assert!(hinted.is_some(), "a project hint resolves on disk too");
        let other = projects(&pool)
            .await
            .into_iter()
            .find(|row| row.0 == "other")
            .unwrap();
        assert_eq!(
            other.1,
            format!("local:{}", common_dir(&base.join("other")))
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    /// One app submit of `text` for the installation owner, answering `question_id` when given.
    async fn app_submit(
        pool: &SqlitePool,
        request_id: &str,
        text: &str,
        question_id: Option<&str>,
    ) -> serde_json::Value {
        use crate::supervisor::app_work::{app_scope, AppTurnGuard, AppWorkTools};
        use crate::supervisor::work_call::{
            WorkToolCall, WorkToolHandler, WorkToolRequest, WorkerPreference,
        };
        let turn = match question_id {
            Some(question_id) => AppTurnGuard::begin_for_question(
                crate::supervisor::SupervisorRuntime::of_test_thread().turns(),
                request_id,
                text,
                question_id,
            ),
            None => AppTurnGuard::begin(
                crate::supervisor::SupervisorRuntime::of_test_thread().turns(),
                request_id,
                text,
            ),
        };
        let request = WorkToolRequest {
            engine_corrects: false,
            request_id: request_id.into(),
            scope: app_scope(),
            turn: Some(turn.token()),
            call: WorkToolCall::Submit {
                title: "Write result.txt".into(),
                requirements: vec![
                    "result.txt contains READY | check: command [\"cargo\",\"test\"]".into(),
                ],
                worker: WorkerPreference::Any,
                project: None,
                cwd: None,
                checks: Vec::new(),
            },
        };
        AppWorkTools::new(
            pool.clone(),
            crate::supervisor::SupervisorRuntime::of_test_thread(),
        )
        .handle(request)
        .await
        .unwrap()
    }

    async fn open_question(pool: &SqlitePool) -> (String, Vec<QuestionOption>) {
        let (question_id, options): (String, String) = sqlx::query_as(
            "SELECT question_id, options_json FROM supervisor_questions
              WHERE missing = 'project' AND status = 'open'",
        )
        .fetch_one(pool)
        .await
        .unwrap();
        (question_id, serde_json::from_str(&options).unwrap())
    }

    #[tokio::test]
    async fn two_repositories_with_one_name_are_asked_with_their_paths_and_the_answer_registers() {
        let base = scratch("kotoba-question");
        let first = base.join("a").join("kotoba");
        let second = base.join("b").join("kotoba");
        repo(&first, None);
        repo(&second, None);
        repo(&base.join("other"), None);
        let (pool, supervisor_id) = supervisor(vec![base.clone()]).await;
        for name in ["ferryx", "pane"] {
            let registered = create_project(
                &pool,
                &supervisor_id,
                name,
                &format!("github.com/example/{name}"),
            )
            .await
            .unwrap();
            bind_project_host(
                &pool,
                &registered.project_id,
                "host-a",
                &format!("/home/owner/code/{name}/.git"),
            )
            .await
            .unwrap();
        }

        let asked = app_submit(&pool, "req-kotoba-1", "kotoba에서 README 고쳐줘", None).await;
        assert_eq!(asked["missing"], "project", "{asked}");
        let (question_id, options) = open_question(&pool).await;
        let listed: Vec<(&str, Option<&str>)> = options
            .iter()
            .map(|option| (option.name.as_str(), option.path.as_deref()))
            .collect();
        let (first_path, second_path) = (first.to_string_lossy(), second.to_string_lossy());
        assert_eq!(
            listed,
            [
                ("kotoba", Some(first_path.as_ref())),
                ("kotoba", Some(second_path.as_ref()))
            ]
        );
        let detail = asked["detail"].as_str().unwrap();
        assert!(
            detail.contains(first_path.as_ref()) && detail.contains(second_path.as_ref()),
            "{detail}"
        );
        assert_eq!(projects(&pool).await.len(), 2, "asking registers nothing");

        let answered = app_submit(&pool, "req-kotoba-2", "2", Some(&question_id)).await;
        assert_eq!(answered["outcome"], "admitted", "{answered}");
        let kotoba = projects(&pool)
            .await
            .into_iter()
            .find(|row| row.0 == "kotoba")
            .unwrap();
        assert_eq!(
            (kotoba.2.as_str(), kotoba.3.clone()),
            (LOCAL_HOST_ID, common_dir(&second))
        );
        let (goal_project, goal_host): (String, String) = sqlx::query_as(
            "SELECT g.project_id, b.host_id FROM supervisor_goals g
               JOIN supervisor_execution_bindings b ON b.goal_id = g.goal_id",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        let kotoba_id: String =
            sqlx::query_scalar("SELECT project_id FROM supervisor_projects WHERE name = 'kotoba'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(
            (goal_project, goal_host.as_str()),
            (kotoba_id, LOCAL_HOST_ID)
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn a_request_naming_nothing_lists_registered_and_discovered_names_up_to_ten() {
        let base = scratch("no-match-question");
        for index in 0..11 {
            repo(&base.join(format!("repo{index:02}")), None);
        }
        let (pool, supervisor_id) = supervisor(vec![base.clone()]).await;
        let registered =
            create_project(&pool, &supervisor_id, "ferryx", "github.com/example/ferryx")
                .await
                .unwrap();
        bind_project_host(
            &pool,
            &registered.project_id,
            "host-a",
            "/home/owner/code/ferryx/.git",
        )
        .await
        .unwrap();
        // A repository on disk that is already this host's project is listed once, as the project.
        let mapped = create_project(&pool, &supervisor_id, "repo00", "github.com/example/repo00")
            .await
            .unwrap();
        bind_project_host(
            &pool,
            &mapped.project_id,
            LOCAL_HOST_ID,
            &common_dir(&base.join("repo00")),
        )
        .await
        .unwrap();

        let asked = app_submit(&pool, "req-none-1", "README 오타 고쳐줘", None).await;
        assert_eq!(asked["missing"], "project", "{asked}");
        let (question_id, options) = open_question(&pool).await;
        let names: Vec<&str> = options.iter().map(|option| option.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "ferryx", "repo00", "repo01", "repo02", "repo03", "repo04", "repo05", "repo06",
                "repo07", "repo08"
            ]
        );
        assert_eq!(options[0].id, registered.project_id);
        assert_eq!(options[0].path.as_deref(), Some("/home/owner/code/ferryx"));
        assert_eq!(options[1].id, mapped.project_id);
        let repo01 = base.join("repo01").to_string_lossy().into_owned();
        assert_eq!(options[2].path.as_deref(), Some(repo01.as_str()));

        let answered = app_submit(&pool, "req-none-2", "repo01", Some(&question_id)).await;
        assert_eq!(answered["outcome"], "admitted", "{answered}");
        assert!(projects(&pool)
            .await
            .iter()
            .any(|row| row.0 == "repo01" && row.3 == common_dir(&base.join("repo01"))));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn two_repositories_with_one_name_resolve_to_nothing() {
        let base = scratch("ambiguous");
        repo(&base.join("a").join("app"), None);
        repo(&base.join("b").join("app"), None);
        let (pool, supervisor_id) = supervisor(vec![base.clone()]).await;
        let resolved = resolve_project(
            &pool,
            &supervisor_id,
            "fix app",
            "",
            &TurnContext::default(),
        )
        .await
        .unwrap();
        assert_eq!(resolved, None);
        assert!(projects(&pool).await.is_empty(), "nothing is registered");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn a_registered_name_beats_a_discovered_one() {
        let base = scratch("registered-wins");
        repo(&base.join("ferryx"), None);
        let (pool, supervisor_id) = supervisor(vec![base.clone()]).await;
        let registered =
            create_project(&pool, &supervisor_id, "ferryx", "github.com/example/ferryx")
                .await
                .unwrap();
        bind_project_host(
            &pool,
            &registered.project_id,
            "host-a",
            "/home/owner/code/ferryx/.git",
        )
        .await
        .unwrap();
        let resolved = resolve_project(
            &pool,
            &supervisor_id,
            "ferryx에서 고쳐줘",
            "",
            &TurnContext::default(),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(resolved.project_id, registered.project_id);
        assert_eq!(
            projects(&pool).await.len(),
            1,
            "the disk checkout is not registered"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn a_name_two_registered_projects_carry_is_not_resolved_from_disk() {
        let base = scratch("registered-ambiguous");
        repo(&base.join("ferryx"), None);
        let (pool, supervisor_id) = supervisor(vec![base.clone()]).await;
        for (name, identity) in [
            ("ferryx", "github.com/a/ferryx"),
            ("ferryx-b", "github.com/b/ferryx"),
        ] {
            let project = create_project(&pool, &supervisor_id, name, identity)
                .await
                .unwrap();
            bind_project_host(
                &pool,
                &project.project_id,
                "host-a",
                &format!("/elsewhere/{name}/.git"),
            )
            .await
            .unwrap();
        }
        let resolved = resolve_project(
            &pool,
            &supervisor_id,
            "ferryx에서 고쳐줘",
            "",
            &TurnContext::default(),
        )
        .await
        .unwrap();
        assert!(resolved.is_none(), "{resolved:?}");
        assert_eq!(
            projects(&pool).await.len(),
            2,
            "the disk checkout is not registered"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn remote_credentials_are_dropped_from_the_identity() {
        assert_eq!(
            normalize_remote("https://x-access-token:gho_SECRET@github.com/Owner/Repo.git"),
            "https://github.com/owner/repo"
        );
        assert_eq!(
            normalize_remote("https://user@host.example/a/b/"),
            "https://host.example/a/b"
        );
        assert_eq!(
            normalize_remote("git@github.com:Owner/Repo.git"),
            "git@github.com:owner/repo"
        );
        assert_eq!(
            normalize_remote("https://github.com/Owner/Repo"),
            "https://github.com/owner/repo"
        );
    }

    #[tokio::test]
    async fn linked_worktrees_skipped_names_and_broken_checkouts_are_not_candidates() {
        let base = scratch("skips");
        let main = base.join("main");
        repo(&main, None);
        let linked = base.join("linked");
        git_ok(&main, &["worktree", "add", "-q", linked.to_str().unwrap()]);
        for skipped in [
            "main-wt",
            "main-lanes",
            "main-backups",
            "node_modules",
            "target",
            ".hidden",
        ] {
            repo(&base.join(skipped).join("inner"), None);
        }
        let broken = base.join("broken");
        std::fs::create_dir_all(broken.join(".git")).unwrap();
        repo(&base.join("zzz"), None);
        repo(&base.join("deep").join("one").join("toodeep"), None);

        let found = candidates_in(vec![base.clone()]).await;
        let names: Vec<&str> = found
            .iter()
            .map(|candidate| candidate.name.as_str())
            .collect();
        assert_eq!(names, ["main", "zzz"], "{found:?}");
        assert_eq!(found[0].git_common_dir, common_dir(&main));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn relative_and_missing_roots_are_skipped() {
        let base = scratch("malformed-roots");
        repo(&base.join("app"), None);
        let found = candidates_in(vec![
            PathBuf::from("relative/root"),
            base.join("missing"),
            base.clone(),
        ])
        .await;
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].name, "app");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn unset_roots_are_the_parents_of_local_checkouts_only() {
        let (pool, supervisor_id) = supervisor(Vec::new()).await;
        let local = create_project(&pool, &supervisor_id, "app", "github.com/example/app")
            .await
            .unwrap();
        let parent = std::env::temp_dir().join("owner-code");
        let checkout = parent
            .join("app")
            .join(".git")
            .to_string_lossy()
            .into_owned();
        bind_project_host(&pool, &local.project_id, LOCAL_HOST_ID, &checkout)
            .await
            .unwrap();
        bind_project_host(&pool, &local.project_id, "host-a", "/elsewhere/app/.git")
            .await
            .unwrap();
        let roots = configured_roots(&pool, &supervisor_id).await.unwrap();
        assert_eq!(roots.first(), Some(&parent), "{roots:?}");
        assert!(
            !roots.contains(&PathBuf::from("/elsewhere")),
            "another host's checkout is not scanned"
        );
    }

    #[test]
    fn roots_come_from_the_setting_else_the_mapped_checkouts_and_home_code() {
        let home = std::env::temp_dir().join("home");
        let joined = std::env::join_paths([home.join("a"), home.join("b")]).unwrap();
        assert_eq!(
            roots_from(Some(joined.into_string().unwrap()), &[], Some(&home)),
            vec![home.join("a"), home.join("b")]
        );
        let code = home.join("code");
        let mapped = [
            code.join("project")
                .join("ferryx")
                .join(".git")
                .to_string_lossy()
                .into_owned(),
            code.join("project")
                .join("mhc")
                .join(".git")
                .to_string_lossy()
                .into_owned(),
        ];
        assert_eq!(
            roots_from(Some("  ".into()), &mapped, Some(&home)),
            vec![code.join("project"), code.clone()]
        );
        assert_eq!(roots_from(None, &[], None), Vec::<PathBuf>::new());
    }
}
