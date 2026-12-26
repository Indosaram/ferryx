//! `ferryx why <sha> [--repo <path>] [--json]` and the hook-facing `ferryx _commit-owner [--json]`.
//!
//! `why` only reads local git data and the companion state, so it runs the same inside and outside
//! a Ferryx pane. `_commit-owner` is what the managed `prepare-commit-msg` and `post-commit`
//! wrappers call: it prints the pane's opaque attribution token, never the backend session id.
use crate::attribution::{
    companion_state_path, why, CommitOwnerLookup, CompanionCommitOwnerLookup, WhyError, WhyReport,
    DEFAULT_WINDOW_MS,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

pub const WHY_SUBCOMMAND: &str = "why";
pub const COMMIT_OWNER_SUBCOMMAND: &str = "_commit-owner";
pub const WHY_USAGE: &str = "usage: ferryx why <sha> [--repo <path>] [--json]";
pub const COMMIT_OWNER_USAGE: &str = "usage: ferryx _commit-owner [--json]";

const EXIT_OK: i32 = 0;
const EXIT_FAILURE: i32 = 1;
const EXIT_INVALID: i32 = 2;
const EXIT_NOT_FOUND: i32 = 3;
const EXIT_REFUSED: i32 = 4;

#[derive(Debug, Clone, PartialEq, Eq)]
struct WhyArgs {
    sha: String,
    repo: Option<PathBuf>,
    json: bool,
}

/// Parses the full argv (`<program> why ...`).
fn parse_why(args: &[String]) -> Result<WhyArgs, String> {
    if args.get(1).map(String::as_str) != Some(WHY_SUBCOMMAND) {
        return Err(WHY_USAGE.into());
    }
    let mut sha = None;
    let mut repo = None;
    let mut json = false;
    let mut rest = args.iter().skip(2);
    while let Some(arg) = rest.next() {
        match arg.as_str() {
            "--json" => json = true,
            "--repo" => repo = Some(PathBuf::from(rest.next().ok_or(WHY_USAGE)?)),
            other if other.starts_with('-') => {
                return Err(format!("unknown option {other}\n{WHY_USAGE}"))
            }
            other if sha.is_none() => sha = Some(other.to_string()),
            _ => return Err(WHY_USAGE.into()),
        }
    }
    Ok(WhyArgs {
        sha: sha.ok_or(WHY_USAGE)?,
        repo,
        json,
    })
}

fn failure(code: &str, message: &str) -> Value {
    json!({ "ok": false, "code": code, "message": message })
}

/// The git executable: the pane's real git when the shim advertised one, else `git` on `PATH`.
fn git_program(env: impl Fn(&str) -> Option<OsString>) -> OsString {
    env("FERRYX_REAL_GIT")
        .filter(|git| !git.is_empty())
        .unwrap_or_else(|| OsString::from("git"))
}

/// The report, or the typed failure to print and the exit code to return.
fn why_outcome(
    git: &OsStr,
    repo: &Path,
    sha: &str,
    state_path: &Path,
) -> Result<WhyReport, (Value, i32)> {
    why(git, repo, sha, state_path, DEFAULT_WINDOW_MS).map_err(|error| {
        let code = match error {
            WhyError::NotFound(_) => EXIT_NOT_FOUND,
            WhyError::InvalidRequest(_) | WhyError::NotAGitRepository(_) => EXIT_INVALID,
            WhyError::Git(_) | WhyError::State(_) => EXIT_FAILURE,
        };
        (failure(error.code(), &error.to_string()), code)
    })
}

fn render_report(report: &WhyReport) -> String {
    let mut text = format!("commit {} ({} files)\n", report.sha, report.files.len());
    if report.candidates.is_empty() {
        text.push_str("no Ferryx session matches this commit\n");
    }
    for candidate in &report.candidates {
        let source = serde_json::to_value(candidate.source)
            .ok()
            .and_then(|value| value.as_str().map(str::to_string))
            .unwrap_or_default();
        text.push_str(&format!(
            "{:.2} {source} session={} agent={}",
            candidate.confidence,
            candidate.session_id.as_deref().unwrap_or("-"),
            candidate.agent.as_deref().unwrap_or("-"),
        ));
        if !candidate.evidence.matched_files.is_empty() {
            text.push_str(&format!(
                " files={}",
                candidate.evidence.matched_files.join(",")
            ));
        }
        text.push('\n');
    }
    text
}

/// `ferryx why`. Exit codes: 0 found (possibly with no candidates), 2 invalid request,
/// 3 `NOT_FOUND` for an unknown commit, 1 any other failure.
pub fn run_why_cli(args: &[String]) -> i32 {
    let parsed = match parse_why(args) {
        Ok(parsed) => parsed,
        Err(message) => {
            println!("{}", failure("INVALID_REQUEST", &message));
            return EXIT_INVALID;
        }
    };
    let env = |key: &str| std::env::var_os(key);
    let repo = match parsed
        .repo
        .clone()
        .map(Ok)
        .unwrap_or_else(std::env::current_dir)
    {
        Ok(repo) => repo,
        Err(error) => {
            println!("{}", failure("INTERNAL", &error.to_string()));
            return EXIT_FAILURE;
        }
    };
    let Some(data) = crate::worktree::naming::data_dir_with_env(env) else {
        println!(
            "{}",
            failure("INTERNAL", "Ferryx data directory unavailable")
        );
        return EXIT_FAILURE;
    };
    match why_outcome(
        &git_program(env),
        &repo,
        &parsed.sha,
        &companion_state_path(&data),
    ) {
        Ok(report) if parsed.json => println!("{}", json!({ "ok": true, "report": report })),
        Ok(report) => print!("{}", render_report(&report)),
        Err((value, code)) => {
            println!("{value}");
            return code;
        }
    }
    EXIT_OK
}

/// A short, stable hash of the pane's workspace id, so a note can group commits by workspace
/// without naming it.
fn workspace_hash(workspace_id: &OsStr) -> String {
    let digest = Sha256::digest(workspace_id.to_string_lossy().as_bytes());
    digest
        .iter()
        .take(8)
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// The `_commit-owner` answer for the pane described by `env`: its output line and exit code.
fn commit_owner_outcome(
    args: &[String],
    env: impl Fn(&str) -> Option<OsString>,
    lookup: impl FnOnce(&Path) -> Result<Box<dyn CommitOwnerLookup>, String>,
    now_ms: u64,
) -> (String, i32) {
    if args.get(1).map(String::as_str) != Some(COMMIT_OWNER_SUBCOMMAND) {
        return (
            failure("INVALID_REQUEST", COMMIT_OWNER_USAGE).to_string(),
            EXIT_INVALID,
        );
    }
    let mut json = false;
    for arg in args.iter().skip(2) {
        match arg.as_str() {
            "--json" => json = true,
            _ => {
                return (
                    failure("INVALID_REQUEST", COMMIT_OWNER_USAGE).to_string(),
                    EXIT_INVALID,
                )
            }
        }
    }
    let Some(session) = env("FERRYX_SESSION_ID")
        .map(|id| id.to_string_lossy().into_owned())
        .filter(|id| !id.trim().is_empty())
    else {
        return (
            failure("NOT_IN_PANE", "FERRYX_SESSION_ID is not set").to_string(),
            EXIT_REFUSED,
        );
    };
    let Some(data) = crate::worktree::naming::data_dir_with_env(&env) else {
        return (
            failure("INTERNAL", "Ferryx data directory unavailable").to_string(),
            EXIT_FAILURE,
        );
    };
    let owner = match lookup(&companion_state_path(&data))
        .and_then(|lookup| lookup.commit_owner(&session, now_ms))
    {
        Ok(owner) => owner,
        Err(message) => return (failure("INTERNAL", &message).to_string(), EXIT_FAILURE),
    };
    if !json {
        return (owner.token, EXIT_OK);
    }
    let workspace = env("FERRYX_WORKSPACE_ID")
        .filter(|id| !id.is_empty())
        .map(|id| workspace_hash(&id));
    let value = json!({
        "token": owner.token,
        "public_model": owner.public_model,
        "agent": owner.agent,
        "workspace_hash": workspace,
    });
    (value.to_string(), EXIT_OK)
}

/// `ferryx _commit-owner`. Exit codes: 0 with the token (or `--json` object), 4 outside a pane,
/// 2 invalid arguments, 1 when the owner cannot be resolved. Blocking: opens the companion state.
pub fn run_commit_owner_cli(args: &[String]) -> i32 {
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis().min(u64::MAX as u128) as u64)
        .unwrap_or_default();
    let (line, code) = commit_owner_outcome(
        args,
        |key| std::env::var_os(key),
        |path| {
            CompanionCommitOwnerLookup::open(path.to_path_buf())
                .map(|lookup| Box::new(lookup) as Box<dyn CommitOwnerLookup>)
        },
        now_ms,
    );
    println!("{line}");
    code
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::attribution::CommitOwner;
    use crate::remote::companion_state::{AttributionRecord, CompanionStateStore, FileEditStamp};
    use std::process::Command;

    const TOKEN: &str = "0123456789abcdef0123456789abcdef";

    fn argv(args: &[&str]) -> Vec<String> {
        args.iter().map(|arg| (*arg).to_string()).collect()
    }

    fn git(repo: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .current_dir(repo)
            .args(args)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", repo.join(".no-global-config"))
            .env("GIT_AUTHOR_NAME", "Ferryx Test")
            .env("GIT_AUTHOR_EMAIL", "test@ferryx.invalid")
            .env("GIT_COMMITTER_NAME", "Ferryx Test")
            .env("GIT_COMMITTER_EMAIL", "test@ferryx.invalid")
            .env_remove("GIT_CONFIG_COUNT")
            .env_remove("GIT_DIR")
            .env_remove("GIT_INDEX_FILE")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    fn repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        git(dir.path(), &["init", "-q"]);
        dir
    }

    fn commit(repo: &Path, files: &[&str], message: &str) -> String {
        for file in files {
            std::fs::write(repo.join(file), format!("{file} {message}\n")).unwrap();
            git(repo, &["add", file]);
        }
        git(repo, &["commit", "-q", "-m", message]);
        git(repo, &["rev-parse", "HEAD"])
    }

    #[test]
    fn why_arguments_parse_with_and_without_options() {
        assert_eq!(
            parse_why(&argv(&["ferryx", "why", "abc", "--repo", "/r", "--json"])).unwrap(),
            WhyArgs {
                sha: "abc".into(),
                repo: Some("/r".into()),
                json: true
            }
        );
        assert_eq!(
            parse_why(&argv(&["ferryx", "why", "abc"])).unwrap(),
            WhyArgs {
                sha: "abc".into(),
                repo: None,
                json: false
            }
        );
        assert!(parse_why(&argv(&["ferryx", "why"])).is_err());
        assert!(parse_why(&argv(&["ferryx", "why", "a", "b"])).is_err());
        assert!(parse_why(&argv(&["ferryx", "why", "a", "--repo"])).is_err());
        assert!(parse_why(&argv(&["ferryx", "why", "--force", "a"])).is_err());
        assert_eq!(run_why_cli(&argv(&["ferryx", "why"])), EXIT_INVALID);
    }

    #[test]
    fn unknown_commit_is_typed_not_found_with_exit_three() {
        // Given a repository with one commit.
        let dir = repo();
        commit(dir.path(), &["a.rs"], "init");
        // When `why` asks for a commit that does not exist.
        let (value, code) = why_outcome(
            OsStr::new("git"),
            dir.path(),
            "deadbeef",
            &dir.path().join("state.json"),
        )
        .unwrap_err();
        // Then it is a typed NOT_FOUND with exit code 3.
        assert_eq!(code, EXIT_NOT_FOUND);
        assert_eq!(value["code"], "NOT_FOUND");
        assert_eq!(value["ok"], false);
    }

    #[test]
    fn outside_a_repository_and_option_shaped_names_are_invalid() {
        let dir = tempfile::tempdir().unwrap();
        let (value, code) = why_outcome(
            OsStr::new("git"),
            dir.path(),
            "HEAD",
            &dir.path().join("state.json"),
        )
        .unwrap_err();
        assert_eq!(
            (value["code"].as_str(), code),
            (Some("NOT_A_GIT_REPOSITORY"), EXIT_INVALID)
        );
        let repo = repo();
        let (value, code) = why_outcome(
            OsStr::new("git"),
            repo.path(),
            "--all",
            &repo.path().join("state.json"),
        )
        .unwrap_err();
        assert_eq!(
            (value["code"].as_str(), code),
            (Some("INVALID_REQUEST"), EXIT_INVALID)
        );
    }

    #[test]
    fn trailer_commit_is_certain_and_overlap_commit_is_scored_from_persisted_state() {
        // Given a stored token for an exited session and file edits for another one.
        let dir = repo();
        let state_path = dir.path().join("state").join("team-machine-state.v1.json");
        let trailer_sha = commit(
            dir.path(),
            &["a.rs"],
            &format!("feat: a\n\nFerryx-Attribution: {TOKEN}"),
        );
        let overlap_sha = commit(dir.path(), &["b.rs", "c.rs"], "feat: b and c");
        let committed_ms = git(dir.path(), &["show", "-s", "--format=%ct", &overlap_sha])
            .parse::<u64>()
            .unwrap()
            * 1000;
        let store = CompanionStateStore::open(state_path.clone()).unwrap();
        store
            .update(0, |state| {
                state.attribution_tokens.insert(
                    TOKEN.into(),
                    AttributionRecord {
                        session_id: "exited-session".into(),
                        actor_id: "codex".into(),
                        issued_at_ms: 0,
                        expires_at_ms: None,
                    },
                );
                state.session_file_edits.insert(
                    "other-session".into(),
                    vec![FileEditStamp {
                        path: dir.path().join("b.rs").to_string_lossy().into_owned(),
                        attribution_token: String::new(),
                        edited_at_ms: committed_ms - 5_000,
                    }],
                );
                Ok(())
            })
            .unwrap();
        // When `why` runs for each commit.
        let trailer_report = why_outcome(
            OsStr::new("git"),
            dir.path(),
            &trailer_sha[..12],
            &state_path,
        )
        .unwrap();
        let overlap_report =
            why_outcome(OsStr::new("git"), dir.path(), &overlap_sha, &state_path).unwrap();
        // Then the trailer is certain and the overlap is 0.8 * 0.5 + 0.15.
        let trailer = json!({ "report": &trailer_report });
        let overlap = json!({ "report": &overlap_report });
        let first = &trailer["report"]["candidates"][0];
        assert_eq!(trailer["report"]["sha"], trailer_sha.as_str());
        assert_eq!(first["confidence"], 1.0);
        assert_eq!(first["source"], "trailer");
        assert_eq!(first["session_id"], "exited-session");
        let scored = &overlap["report"]["candidates"][0];
        assert!(
            (scored["confidence"].as_f64().unwrap() - 0.55).abs() < 1e-9,
            "{scored}"
        );
        assert_eq!(scored["source"], "file_overlap");
        assert_eq!(scored["evidence"]["matched_files"], json!(["b.rs"]));
        assert_eq!(overlap["report"]["candidates"].as_array().unwrap().len(), 1);
        let text = render_report(&trailer_report);
        assert!(
            text.contains("1.00 trailer session=exited-session agent=codex"),
            "{text}"
        );
    }

    struct FixedOwner;

    impl CommitOwnerLookup for FixedOwner {
        fn commit_owner(&self, session_id: &str, _now_ms: u64) -> Result<CommitOwner, String> {
            assert_eq!(session_id, "backend-secret-session");
            Ok(CommitOwner {
                token: TOKEN.into(),
                public_model: None,
                agent: Some("claude".into()),
            })
        }
    }

    fn pane_env(key: &str) -> Option<OsString> {
        match key {
            "FERRYX_SESSION_ID" => Some("backend-secret-session".into()),
            "FERRYX_WORKSPACE_ID" => Some("workspace-1".into()),
            "FERRYX_DATA_DIR" => Some("/ferryx-data".into()),
            _ => None,
        }
    }

    #[test]
    fn commit_owner_prints_only_the_opaque_token() {
        let fixed =
            |_: &Path| -> Result<Box<dyn CommitOwnerLookup>, String> { Ok(Box::new(FixedOwner)) };
        let (plain, code) =
            commit_owner_outcome(&argv(&["ferryx", "_commit-owner"]), pane_env, fixed, 1);
        assert_eq!((plain.as_str(), code), (TOKEN, EXIT_OK));
        let (line, code) = commit_owner_outcome(
            &argv(&["ferryx", "_commit-owner", "--json"]),
            pane_env,
            fixed,
            1,
        );
        assert_eq!(code, EXIT_OK);
        assert!(!line.contains("backend-secret-session"), "{line}");
        let value: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(value["token"], TOKEN);
        assert_eq!(value["public_model"], Value::Null);
        assert_eq!(value["agent"], "claude");
        assert_eq!(value["workspace_hash"].as_str().map(str::len), Some(16));
        // The hook reads the token with a line-oriented `sed`, so it must sit on one line.
        assert!(!line.contains('\n'));
    }

    #[test]
    fn commit_owner_refuses_outside_a_pane_and_rejects_unknown_arguments() {
        let unused = |_: &Path| -> Result<Box<dyn CommitOwnerLookup>, String> {
            panic!("no lookup outside a pane")
        };
        let outside =
            |key: &str| (key == "FERRYX_DATA_DIR").then(|| OsString::from("/ferryx-data"));
        let (line, code) = commit_owner_outcome(
            &argv(&["ferryx", "_commit-owner", "--json"]),
            outside,
            unused,
            1,
        );
        assert_eq!(code, EXIT_REFUSED);
        assert!(line.contains("NOT_IN_PANE"));
        let unused = |_: &Path| -> Result<Box<dyn CommitOwnerLookup>, String> {
            panic!("no lookup for bad arguments")
        };
        assert_eq!(
            commit_owner_outcome(
                &argv(&["ferryx", "_commit-owner", "--model"]),
                pane_env,
                unused,
                1
            )
            .1,
            EXIT_INVALID
        );
    }

    #[test]
    fn real_git_from_the_pane_is_preferred() {
        assert_eq!(git_program(|_| None), OsString::from("git"));
        assert_eq!(
            git_program(|key| (key == "FERRYX_REAL_GIT").then(|| OsString::from("/usr/bin/git"))),
            OsString::from("/usr/bin/git")
        );
        assert_eq!(
            git_program(|_| Some(OsString::new())),
            OsString::from("git")
        );
    }
}
