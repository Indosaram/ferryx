//! Installs Ferryx's managed git hook wrappers into `<data>/git-hooks/`.
//!
//! A pane's spawn environment points `core.hooksPath` at this directory through command-scope
//! `GIT_CONFIG_*` entries, so no user repository's `.git/hooks/*` or `.git/config` is ever edited.
//! The wrappers themselves are rendered by `ssh/git_hook_stage.rs`, which the remote helper shares
//! for SSH hosts; see that module for the chaining contract.
use std::path::{Path, PathBuf};

use crate::ssh::helper_runtime::git_hook_stage;

pub const GIT_HOOKS_DIR_NAME: &str = "git-hooks";

/// `<data>/git-hooks`, the directory a pane's `core.hooksPath` names.
pub fn git_hooks_dir(data_dir: &Path) -> PathBuf {
    data_dir.join(GIT_HOOKS_DIR_NAME)
}

/// Writes every managed wrapper into `dir`, naming `exe` as the attribution executable for panes
/// whose environment lacks `FERRYX_ATTRIBUTION_BIN`. Returns how many files changed. Blocking:
/// performs disk I/O, so async callers go through `ferryx_foundation::blocking::run_blocking`.
pub fn install_git_hooks(dir: &Path, exe: &Path) -> std::io::Result<usize> {
    git_hook_stage::stage_git_hooks(dir, &exe.to_string_lossy(), cfg!(windows))
}

#[cfg(test)]
mod tests {
    use super::git_hook_stage::{
        is_ferryx_hook, quote_executable_for, CLIENT_HOOKS, SCRIPT_MARKER,
    };
    use super::*;

    #[test]
    fn every_githooks_client_hook_gets_a_marked_wrapper_once() {
        // Given an empty managed directory.
        let dir = tempfile::tempdir().unwrap();
        let hooks = git_hooks_dir(dir.path());
        // When the wrappers are installed twice.
        assert_eq!(
            install_git_hooks(&hooks, Path::new("/opt/ferryx/ferryx")).unwrap(),
            22
        );
        assert_eq!(
            install_git_hooks(&hooks, Path::new("/opt/ferryx/ferryx")).unwrap(),
            0
        );
        // Then all 22 githooks(5) client hooks exist, each a marked POSIX sh wrapper.
        let mut names: Vec<String> = std::fs::read_dir(&hooks)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        let mut expected: Vec<String> = CLIENT_HOOKS
            .iter()
            .map(|hook| (*hook).to_string())
            .collect();
        expected.sort();
        assert_eq!(names, expected);
        for hook in CLIENT_HOOKS {
            let body = std::fs::read_to_string(hooks.join(hook)).unwrap();
            assert!(
                body.starts_with(&format!("#!/bin/sh\n{SCRIPT_MARKER}")),
                "{hook}"
            );
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = std::fs::metadata(hooks.join(hook))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777;
                assert_eq!(mode, 0o755, "{hook}");
            }
        }
    }

    #[test]
    fn a_foreign_file_in_the_managed_directory_is_never_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let hooks = git_hooks_dir(dir.path());
        std::fs::create_dir_all(&hooks).unwrap();
        std::fs::write(hooks.join("pre-commit"), "#!/bin/sh\necho mine\n").unwrap();
        assert_eq!(
            install_git_hooks(&hooks, Path::new("/opt/ferryx/ferryx")).unwrap(),
            21
        );
        assert_eq!(
            std::fs::read_to_string(hooks.join("pre-commit")).unwrap(),
            "#!/bin/sh\necho mine\n"
        );
        // A wrapper from an older executable is ours and is refreshed.
        assert_eq!(
            install_git_hooks(&hooks, Path::new("/opt/ferryx-next/ferryx")).unwrap(),
            21
        );
        let refreshed = std::fs::read_to_string(hooks.join("post-commit")).unwrap();
        let quoted = quote_executable_for("/opt/ferryx-next/ferryx", cfg!(windows));
        assert!(is_ferryx_hook(&refreshed) && refreshed.contains(&quoted));
    }

    #[test]
    fn windows_executables_are_double_quoted_for_git_for_windows_sh() {
        assert_eq!(
            git_hook_stage::quote_executable_for(r"C:\Users\dev\Ferryx\ferryx.exe", true),
            r#""C:\Users\dev\Ferryx\ferryx.exe""#
        );
        assert_eq!(
            git_hook_stage::quote_executable_for("/Applications/Ferryx.app/ferryx", false),
            "'/Applications/Ferryx.app/ferryx'"
        );
    }
}

/// End-to-end checks against real temporary repositories and the system `git` and `/bin/sh`.
#[cfg(all(test, unix))]
mod repo_tests {
    use super::*;
    use std::io::Write as _;
    use std::process::{Command, Output, Stdio};

    const SESSION: &str = "backend-secret-session-0042";
    const TOKEN_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const TOKEN_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const TOKEN_C: &str = "cccccccccccccccccccccccccccccccc";

    fn quoted(path: &Path) -> String {
        git_hook_stage::quote_executable_for(&path.to_string_lossy(), false)
    }

    struct Fixture {
        root: tempfile::TempDir,
    }

    impl Fixture {
        fn new() -> Self {
            let root = tempfile::tempdir().unwrap();
            let fixture = Self { root };
            std::fs::create_dir_all(fixture.path("home")).unwrap();
            let log = fixture.path("bin/log");
            let owner = fixture.path("bin/owner.json");
            write_script(
                &fixture.bin(),
                &format!("echo \"$*\" >> {}\ncat {}\n", quoted(&log), quoted(&owner)),
            );
            fixture.set_owner(TOKEN_A, None);
            install_git_hooks(&fixture.hooks(), &fixture.bin()).unwrap();
            fixture
        }

        fn path(&self, rel: &str) -> PathBuf {
            self.root.path().join(rel)
        }

        fn hooks(&self) -> PathBuf {
            git_hooks_dir(&self.path("data"))
        }

        fn bin(&self) -> PathBuf {
            self.path("bin/ferryx")
        }

        fn set_owner(&self, token: &str, model: Option<&str>) {
            let model = model
                .map(|model| format!("\"{model}\""))
                .unwrap_or_else(|| "null".into());
            std::fs::write(
                self.path("bin/owner.json"),
                format!("{{\"token\":\"{token}\",\"public_model\":{model},\"agent\":\"claude\",\"workspace_hash\":\"0123456789abcdef\"}}\n"),
            )
            .unwrap();
        }

        fn owner_calls(&self) -> usize {
            std::fs::read_to_string(self.path("bin/log"))
                .map(|log| log.lines().count())
                .unwrap_or(0)
        }

        /// A clean environment: no inherited git config, pane variables or hooks.
        fn command(&self, program: &str, dir: &Path) -> Command {
            let mut command = Command::new(program);
            command
                .current_dir(dir)
                .env_clear()
                .env("PATH", std::env::var_os("PATH").unwrap_or_default())
                .env("HOME", self.path("home"))
                .env("XDG_CONFIG_HOME", self.path("home"))
                .env("TMPDIR", self.root.path())
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_AUTHOR_NAME", "Ferryx Test")
                .env("GIT_AUTHOR_EMAIL", "test@ferryx.invalid")
                .env("GIT_COMMITTER_NAME", "Ferryx Test")
                .env("GIT_COMMITTER_EMAIL", "test@ferryx.invalid")
                .env("GIT_EDITOR", ":")
                .env("LC_ALL", "C");
            command
        }

        /// The variables a pane's spawn environment adds: `user_before` entries, then Ferryx's
        /// `core.hooksPath` / `notes.rewriteRef` slice, then `user_after` entries.
        fn pane(
            &self,
            command: &mut Command,
            session: Option<&str>,
            before: &[(&str, &str)],
            after: &[(&str, &str)],
        ) {
            let hooks = self.hooks().to_string_lossy().into_owned();
            let ferryx = [
                ("core.hooksPath", hooks.as_str()),
                ("notes.rewriteRef", "refs/notes/ferryx"),
            ];
            let entries: Vec<(&str, &str)> = before
                .iter()
                .chain(ferryx.iter())
                .chain(after.iter())
                .copied()
                .collect();
            for (index, (key, value)) in entries.iter().enumerate() {
                command
                    .env(format!("GIT_CONFIG_KEY_{index}"), key)
                    .env(format!("GIT_CONFIG_VALUE_{index}"), value);
            }
            command
                .env("GIT_CONFIG_COUNT", entries.len().to_string())
                .env("FERRYX_GIT_CONFIG_START", before.len().to_string())
                .env("FERRYX_GIT_CONFIG_LEN", "2")
                .env("FERRYX_ATTRIBUTION_BIN", self.bin());
            if let Some(session) = session {
                command.env("FERRYX_SESSION_ID", session);
            }
        }

        fn git(&self, dir: &Path, args: &[&str]) -> Output {
            self.command("git", dir).args(args).output().unwrap()
        }

        fn pane_git(&self, dir: &Path, args: &[&str]) -> Output {
            let mut command = self.command("git", dir);
            self.pane(&mut command, Some(SESSION), &[], &[]);
            command.args(args).output().unwrap()
        }

        fn ok(&self, dir: &Path, args: &[&str]) -> String {
            ok(self.git(dir, args))
        }

        /// Runs a managed wrapper directly, as git would, with `stdin` bytes.
        fn run_wrapper(
            &self,
            dir: &Path,
            hook: &str,
            args: &[&str],
            stdin: &[u8],
            extra: &[(&str, &str)],
        ) -> Output {
            let mut command = self.command("sh", dir);
            self.pane(&mut command, Some(SESSION), &[], &[]);
            command
                .envs(extra.iter().copied())
                .arg(self.hooks().join(hook))
                .args(args);
            let mut child = command
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            child.stdin.take().unwrap().write_all(stdin).unwrap();
            child.wait_with_output().unwrap()
        }

        fn repo(&self, rel: &str) -> PathBuf {
            let dir = self.path(rel);
            std::fs::create_dir_all(&dir).unwrap();
            self.ok(&dir, &["init", "-q"]);
            self.ok(&dir, &["symbolic-ref", "HEAD", "refs/heads/main"]);
            std::fs::write(dir.join("base.txt"), "base\n").unwrap();
            self.ok(&dir, &["add", "base.txt"]);
            self.ok(&dir, &["commit", "-q", "-m", "base"]);
            dir
        }

        fn stage(&self, repo: &Path, file: &str) {
            std::fs::write(repo.join(file), format!("{file}\n")).unwrap();
            self.ok(repo, &["add", file]);
        }

        fn message(&self, repo: &Path) -> String {
            self.ok(repo, &["log", "-1", "--format=%B"])
        }

        fn note(&self, repo: &Path) -> Option<String> {
            let output = self.git(repo, &["notes", "--ref=ferryx", "show", "HEAD"]);
            output
                .status
                .success()
                .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
        }
    }

    fn ok(output: Output) -> String {
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).into_owned()
    }

    fn write_script(path: &Path, body: &str) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, format!("#!/bin/sh\n{body}")).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn read(path: &Path) -> String {
        std::fs::read_to_string(path).unwrap_or_default()
    }

    fn hooks_listing(repo: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(repo.join(".git/hooks"))
            .map(|entries| {
                entries
                    .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default();
        names.sort();
        names
    }

    #[test]
    fn pane_commit_stamps_an_opaque_trailer_and_a_local_note_without_repo_edits() {
        // Given a repository and a snapshot of its hooks and config.
        let fx = Fixture::new();
        let repo = fx.repo("repo");
        let hooks_before = hooks_listing(&repo);
        let config_before = std::fs::read(repo.join(".git/config")).unwrap();
        // When a pane commits.
        fx.stage(&repo, "a.rs");
        ok(fx.pane_git(&repo, &["commit", "-q", "-m", "feat: a"]));
        // Then the commit carries only the opaque token, and the local note records it.
        let message = fx.message(&repo);
        assert_eq!(
            message,
            format!("feat: a\n\nFerryx-Attribution: {TOKEN_A}\n\n")
        );
        assert!(!message.contains(SESSION));
        assert!(!message.contains("Ferryx-Model"));
        let note = fx.note(&repo).expect("refs/notes/ferryx note");
        let value: serde_json::Value = serde_json::from_str(note.trim()).unwrap();
        assert_eq!(value["token"], TOKEN_A);
        assert_eq!(value["agent"], "claude");
        assert!(!note.contains(SESSION));
        assert_eq!(
            fx.owner_calls(),
            2,
            "prepare-commit-msg and post-commit each ask once"
        );
        // And the repository's hooks and config are byte-for-byte untouched.
        assert_eq!(hooks_listing(&repo), hooks_before);
        assert_eq!(
            std::fs::read(repo.join(".git/config")).unwrap(),
            config_before
        );
    }

    #[test]
    fn the_model_trailer_appears_only_when_the_owner_reports_one() {
        let fx = Fixture::new();
        let repo = fx.repo("repo");
        fx.set_owner(TOKEN_A, Some("claude-opus-4"));
        fx.stage(&repo, "a.rs");
        ok(fx.pane_git(&repo, &["commit", "-q", "-m", "feat: a"]));
        assert_eq!(
            fx.message(&repo),
            format!("feat: a\n\nFerryx-Attribution: {TOKEN_A}\nFerryx-Model: claude-opus-4\n\n")
        );
    }

    #[test]
    fn a_failing_pre_commit_runs_once_and_its_exit_status_propagates() {
        // Given a repository pre-commit hook that counts its runs and exits with a chosen status.
        let fx = Fixture::new();
        let repo = fx.repo("repo");
        let runs = fx.path("pre-commit.runs");
        let status = fx.path("pre-commit.status");
        write_script(
            &repo.join(".git/hooks/pre-commit"),
            &format!(
                "echo run >> {}\nexit $(cat {})\n",
                quoted(&runs),
                quoted(&status)
            ),
        );
        std::fs::write(&status, "0").unwrap();
        // When a pane commit passes, then one fails with status 42.
        fx.stage(&repo, "a.rs");
        ok(fx.pane_git(&repo, &["commit", "-q", "-m", "a"]));
        assert_eq!(read(&runs).lines().count(), 1);
        let head = fx.ok(&repo, &["rev-parse", "HEAD"]);
        std::fs::write(&status, "42").unwrap();
        fx.stage(&repo, "b.rs");
        let failed = fx.pane_git(&repo, &["commit", "-q", "-m", "b"]);
        // Then git aborts the commit after exactly one more run, and the wrapper returns 42 itself.
        assert!(!failed.status.success());
        assert_eq!(read(&runs).lines().count(), 2);
        assert_eq!(fx.ok(&repo, &["rev-parse", "HEAD"]), head);
        let direct = fx.run_wrapper(&repo, "pre-commit", &[], b"", &[]);
        assert_eq!(direct.status.code(), Some(42));
        assert_eq!(read(&runs).lines().count(), 3);
    }

    #[test]
    fn pre_push_receives_its_ref_lines_verbatim_and_keeps_its_exit_status() {
        // Given a git-lfs style pre-push hook that copies stdin and its arguments.
        let fx = Fixture::new();
        let repo = fx.repo("repo");
        let remote = fx.path("remote.git");
        ok(fx.git(
            fx.root.path(),
            &["init", "-q", "--bare", &remote.to_string_lossy()],
        ));
        fx.ok(
            &repo,
            &["remote", "add", "origin", &remote.to_string_lossy()],
        );
        let stdin_copy = fx.path("pre-push.stdin");
        let args_copy = fx.path("pre-push.args");
        let status = fx.path("pre-push.status");
        write_script(
            &repo.join(".git/hooks/pre-push"),
            &format!(
                "cat > {}\necho \"$1 $2\" >> {}\nexit $(cat {})\n",
                quoted(&stdin_copy),
                quoted(&args_copy),
                quoted(&status)
            ),
        );
        std::fs::write(&status, "0").unwrap();
        // When a pane pushes.
        ok(fx.pane_git(&repo, &["push", "-q", "origin", "main"]));
        // Then the hook ran once with git's ref line and arguments.
        let head = fx.ok(&repo, &["rev-parse", "HEAD"]);
        let line = read(&stdin_copy);
        assert!(
            line.starts_with(&format!("refs/heads/main {} refs/heads/main ", head.trim())),
            "{line}"
        );
        assert_eq!(
            read(&args_copy),
            format!("origin {}\n", remote.to_string_lossy())
        );
        // And a failing hook sees arbitrary stdin bytes exactly and its 42 comes back.
        std::fs::write(&status, "42").unwrap();
        let bytes = b"refs/heads/a 1111 refs/heads/a 0000\nrefs/heads/b 2222 refs/heads/b 0000\n";
        let direct = fx.run_wrapper(&repo, "pre-push", &["origin", "url"], bytes, &[]);
        assert_eq!(direct.status.code(), Some(42));
        assert_eq!(std::fs::read(&stdin_copy).unwrap(), bytes);
        assert_eq!(read(&args_copy).lines().count(), 2);
    }

    #[test]
    fn a_relative_husky_hooks_path_chains_prepare_commit_msg_once() {
        // Given the repository's own core.hooksPath=.husky/_ with a prepare-commit-msg hook.
        let fx = Fixture::new();
        let repo = fx.repo("repo");
        let runs = fx.path("husky.runs");
        write_script(
            &repo.join(".husky/_/prepare-commit-msg"),
            &format!("echo \"$1 $2\" >> {}\n", quoted(&runs)),
        );
        fx.ok(&repo, &["config", "core.hooksPath", ".husky/_"]);
        // When a pane commits.
        fx.stage(&repo, "a.rs");
        ok(fx.pane_git(&repo, &["commit", "-q", "-m", "feat: a"]));
        // Then the husky hook ran exactly once with git's arguments, and attribution followed.
        assert_eq!(read(&runs), ".git/COMMIT_EDITMSG message\n");
        assert!(fx
            .message(&repo)
            .contains(&format!("Ferryx-Attribution: {TOKEN_A}")));
    }

    #[test]
    fn a_failing_prepare_commit_msg_aborts_with_its_status_and_stamps_nothing() {
        let fx = Fixture::new();
        let repo = fx.repo("repo");
        write_script(&repo.join(".git/hooks/prepare-commit-msg"), "exit 42\n");
        let head = fx.ok(&repo, &["rev-parse", "HEAD"]);
        fx.stage(&repo, "a.rs");
        assert!(!fx
            .pane_git(&repo, &["commit", "-q", "-m", "a"])
            .status
            .success());
        assert_eq!(fx.ok(&repo, &["rev-parse", "HEAD"]), head);
        let message = fx.path("msg");
        std::fs::write(&message, "a\n").unwrap();
        let direct = fx.run_wrapper(
            &repo,
            "prepare-commit-msg",
            &[&message.to_string_lossy(), "message"],
            b"",
            &[],
        );
        assert_eq!(direct.status.code(), Some(42));
        assert_eq!(read(&message), "a\n");
        assert_eq!(fx.owner_calls(), 0);
    }

    #[test]
    fn user_git_config_entries_survive_the_scrub_in_either_order() {
        // Given a pre-commit hook that reports the config it sees.
        let fx = Fixture::new();
        let repo = fx.repo("repo");
        let seen = fx.path("seen");
        write_script(
            &repo.join(".git/hooks/pre-commit"),
            &format!(
                "printf '%s|%s|%s|%s\\n' \"$(git config user.name)\" \"${{GIT_CONFIG_COUNT-unset}}\" \"$(git config core.hooksPath || echo none)\" \"${{FERRYX_GIT_CONFIG_START-unset}}\" >> {}\n",
                quoted(&seen)
            ),
        );
        // When the user's `user.name` entry sits before, then after, Ferryx's slice.
        for (before, after) in [
            (&[("user.name", "Hook User")][..], &[][..]),
            (&[][..], &[("user.name", "Hook User")][..]),
        ] {
            fx.stage(&repo, &format!("{}.rs", before.len()));
            let mut command = fx.command("git", &repo);
            fx.pane(&mut command, Some(SESSION), before, after);
            ok(command
                .args(["commit", "-q", "-m", "config"])
                .output()
                .unwrap());
        }
        // Then the original hook saw exactly the user's entry, compacted to index 0.
        assert_eq!(
            read(&seen),
            "Hook User|1|none|unset\nHook User|1|none|unset\n"
        );
    }

    #[test]
    fn git_dash_c_runs_the_nested_repository_own_hook() {
        // Given an outer and a nested inner repository, each with its own pre-commit hook.
        let fx = Fixture::new();
        let outer = fx.repo("outer");
        let inner = fx.repo("outer/inner");
        let log = fx.path("which");
        write_script(
            &outer.join(".git/hooks/pre-commit"),
            &format!("echo outer >> {}\n", quoted(&log)),
        );
        write_script(
            &inner.join(".git/hooks/pre-commit"),
            &format!("echo inner >> {}\n", quoted(&log)),
        );
        // When a pane in the outer repository commits with `git -C inner`.
        fx.stage(&inner, "x.rs");
        ok(fx.pane_git(&outer, &["-C", "inner", "commit", "-q", "-m", "inner"]));
        // Then only the inner repository's hook ran, and its commit is attributed.
        assert_eq!(read(&log), "inner\n");
        assert!(fx
            .message(&inner)
            .contains(&format!("Ferryx-Attribution: {TOKEN_A}")));
    }

    #[test]
    fn a_self_pointing_hooks_path_and_the_active_guard_do_not_loop() {
        // Given a repository whose own config points core.hooksPath at the managed directory.
        let fx = Fixture::new();
        let repo = fx.repo("repo");
        fx.ok(
            &repo,
            &["config", "core.hooksPath", &fx.hooks().to_string_lossy()],
        );
        let runs = fx.path("runs");
        write_script(
            &repo.join(".git/hooks/pre-commit"),
            &format!("echo run >> {}\nexit 42\n", quoted(&runs)),
        );
        // When a pane commits.
        fx.stage(&repo, "a.rs");
        ok(fx.pane_git(&repo, &["commit", "-q", "-m", "self"]));
        // Then it completes with one trailer and the unrelated default hook never ran.
        assert_eq!(fx.message(&repo).matches("Ferryx-Attribution:").count(), 1);
        assert_eq!(read(&runs), "");
        // And a wrapper entered while one is already active returns at once.
        fx.ok(&repo, &["config", "--unset", "core.hooksPath"]);
        let nested = fx.run_wrapper(
            &repo,
            "pre-commit",
            &[],
            b"",
            &[("FERRYX_GIT_HOOK_ACTIVE", "1")],
        );
        assert_eq!(nested.status.code(), Some(0));
        assert_eq!(read(&runs), "");
    }

    #[test]
    fn merge_amend_and_rebase_keep_the_original_attribution() {
        let fx = Fixture::new();
        let repo = fx.repo("repo");
        // A merge commit made in a pane is attributed like any other.
        fx.ok(&repo, &["checkout", "-q", "-b", "side"]);
        fx.stage(&repo, "side.rs");
        fx.ok(&repo, &["commit", "-q", "-m", "side"]);
        fx.ok(&repo, &["checkout", "-q", "main"]);
        fx.stage(&repo, "main.rs");
        fx.ok(&repo, &["commit", "-q", "-m", "main"]);
        ok(fx.pane_git(
            &repo,
            &["merge", "-q", "--no-ff", "-m", "merge side", "side"],
        ));
        assert_eq!(
            fx.message(&repo),
            format!("merge side\n\nFerryx-Attribution: {TOKEN_A}\n\n")
        );
        // Amending without editing, from another session, keeps the original trailer and note.
        fx.stage(&repo, "amended.rs");
        ok(fx.pane_git(&repo, &["commit", "-q", "-m", "amended"]));
        fx.set_owner(TOKEN_B, Some("other-model"));
        ok(fx.pane_git(&repo, &["commit", "-q", "--amend", "--no-edit"]));
        assert_eq!(
            fx.message(&repo),
            format!("amended\n\nFerryx-Attribution: {TOKEN_A}\n\n")
        );
        let note = fx.note(&repo).expect("amended note");
        assert!(note.contains(TOKEN_A) && !note.contains(TOKEN_B), "{note}");
        // Rebasing an attributed commit keeps its trailer, and notes.rewriteRef carries its note.
        fx.ok(&repo, &["checkout", "-q", "-b", "topic", "main~1"]);
        fx.set_owner(TOKEN_B, None);
        fx.stage(&repo, "topic.rs");
        ok(fx.pane_git(&repo, &["commit", "-q", "-m", "topic"]));
        fx.set_owner(TOKEN_C, None);
        ok(fx.pane_git(&repo, &["rebase", "-q", "main"]));
        assert_eq!(
            fx.message(&repo),
            format!("topic\n\nFerryx-Attribution: {TOKEN_B}\n\n")
        );
        let note = fx.note(&repo).expect("rebased note");
        assert!(note.contains(TOKEN_B) && !note.contains(TOKEN_C), "{note}");
    }

    #[test]
    fn a_commit_outside_a_pane_is_left_untouched() {
        // Given the managed hooks path but no FERRYX_SESSION_ID.
        let fx = Fixture::new();
        let repo = fx.repo("repo");
        let runs = fx.path("runs");
        write_script(
            &repo.join(".git/hooks/pre-commit"),
            &format!("echo run >> {}\n", quoted(&runs)),
        );
        fx.stage(&repo, "a.rs");
        let mut command = fx.command("git", &repo);
        fx.pane(&mut command, None, &[], &[]);
        // When it commits.
        ok(command
            .args(["commit", "-q", "-m", "plain"])
            .output()
            .unwrap());
        // Then the repository hook still ran, but nothing was stamped or noted.
        assert_eq!(read(&runs), "run\n");
        assert_eq!(fx.message(&repo), "plain\n\n");
        assert!(!fx
            .git(&repo, &["show-ref", "--verify", "-q", "refs/notes/ferryx"])
            .status
            .success());
        assert_eq!(fx.owner_calls(), 0);
    }

    #[test]
    fn a_message_with_no_content_yet_is_left_for_the_editor() {
        let fx = Fixture::new();
        let repo = fx.repo("repo");
        let message = fx.path("msg");
        std::fs::write(&message, "# Please enter the commit message\n\n").unwrap();
        let direct = fx.run_wrapper(
            &repo,
            "prepare-commit-msg",
            &[&message.to_string_lossy()],
            b"",
            &[],
        );
        assert_eq!(direct.status.code(), Some(0));
        assert_eq!(read(&message), "# Please enter the commit message\n\n");
        assert_eq!(fx.owner_calls(), 0);
    }
}
