//! A pane's guard end to end: the real control socket, the real shims and the shells an agent
//! runs commands in. The shims run this executable, so it has no test harness.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use ferryx_hub::supervisor::autonomy_rules::{set_rule, Action, Decision};
use ferryx_hub::supervisor::command_guard::{self, pane, GuardUnavailable};
use ferryx_hub_runtime::hub_runtime::{control_listening, serve_control};

const NAME: &str = "a_pane_is_guarded_in_every_shell_until_it_exits";
const BOUND: Duration = Duration::from_secs(120);

fn main() {
    #[cfg(windows)]
    if let Some(code) = command_guard::windows::wrapper_exit_code() {
        std::process::exit(code);
    }
    let mut args = std::env::args_os().skip(1).peekable();
    if args
        .peek()
        .is_some_and(|arg| arg == command_guard::GUARD_SUBCOMMAND)
    {
        std::process::exit(command_guard::run(args.skip(1)));
    }
    let args: Vec<OsString> = args.collect();
    // What `cargo test` and nextest ask of a test program.
    if args.iter().any(|arg| arg == "--list") {
        if !args.iter().any(|arg| arg == "--ignored") {
            println!("{NAME}: test");
        }
        return;
    }
    // Short, so that the socket's path fits a unix address.
    let root = if cfg!(unix) {
        PathBuf::from("/tmp")
    } else {
        std::env::temp_dir()
    };
    let home = root.join(format!(
        "pg-{}",
        &uuid::Uuid::new_v4().simple().to_string()[..8]
    ));
    std::fs::create_dir_all(&home).unwrap();
    // Set while this is the only thread.
    std::env::set_var("HOME", &home);
    std::env::set_var("USERPROFILE", &home);
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(scenario(&home));
    std::fs::remove_dir_all(&home).unwrap();
    println!("test {NAME} ... ok");
}

/// A shell an agent runs its commands in.
struct Shell {
    name: &'static str,
    program: PathBuf,
    args: &'static [&'static str],
    suffix: &'static str,
}

#[cfg(unix)]
fn shells() -> Vec<Shell> {
    vec![Shell {
        name: "sh",
        program: "sh".into(),
        args: &["-c"],
        suffix: "",
    }]
}

#[cfg(windows)]
fn shells() -> Vec<Shell> {
    let path = std::env::var_os("PATH").unwrap();
    // Git for Windows keeps its bash beside the folder of the `git.exe` on PATH.
    let bash = std::env::split_paths(&path)
        .filter(|dir| dir.join("git.exe").is_file())
        .flat_map(|dir| {
            dir.ancestors()
                .map(|root| root.join("bin").join("bash.exe"))
                .collect::<Vec<_>>()
        })
        .find(|bash| bash.is_file())
        .expect("Git Bash");
    let shell = |name, program: PathBuf, args, suffix| Shell {
        name,
        program,
        args,
        suffix,
    };
    vec![
        shell("cmd", "cmd.exe".into(), &["/d", "/c"][..], ""),
        shell(
            "powershell",
            "powershell.exe".into(),
            &["-NoProfile", "-NonInteractive", "-Command"][..],
            "; exit $LASTEXITCODE",
        ),
        shell("bash", bash.clone(), &["-c"][..], ""),
        shell("bash-login", bash, &["-l", "-c"][..], ""),
    ]
}

struct Pane {
    launch: pane::GuardLaunch,
    repo: PathBuf,
}

impl Pane {
    /// Runs `command` in `shell` with what the launch adds; returns success and stderr.
    async fn run(&self, shell: &Shell, command: &str) -> (bool, String) {
        let path = std::env::var_os("PATH").unwrap();
        let path = std::env::join_paths(
            std::iter::once(self.launch.path_prefix.clone()).chain(std::env::split_paths(&path)),
        )
        .unwrap();
        let output = tokio::process::Command::new(&shell.program)
            .args(shell.args)
            .arg(format!("{command}{}", shell.suffix))
            .env("PATH", path)
            .envs(self.launch.env.iter().cloned())
            .current_dir(&self.repo)
            .kill_on_drop(true)
            .output();
        let output = tokio::time::timeout(BOUND, output)
            .await
            .unwrap_or_else(|_| panic!("{}: {command} did not end", shell.name))
            .unwrap();
        (
            output.status.success(),
            String::from_utf8_lossy(&output.stderr).into_owned(),
        )
    }

    async fn allowed(&self, shell: &Shell, command: &str) {
        let (ran, stderr) = self.run(shell, command).await;
        assert!(ran, "{}: {command}: {stderr}", shell.name);
    }

    async fn refused(&self, shell: &Shell, command: &str, why: &str) {
        let (ran, stderr) = self.run(shell, command).await;
        assert!(!ran, "{}: {command} ran", shell.name);
        assert!(
            stderr.contains("git was not run") && stderr.contains(why),
            "{}: {command}: {stderr}",
            shell.name
        );
    }
}

fn git(folder: &Path, args: &[&str]) -> bool {
    std::process::Command::new("git")
        .arg("-C")
        .arg(folder)
        .args(["-c", "user.name=test", "-c", "user.email=test@example.com"])
        .args(args)
        .output()
        .unwrap()
        .status
        .success()
}

async fn scenario(home: &Path) {
    let (repo, remote) = (home.join("repo"), home.join("remote.git"));
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(&remote).unwrap();
    assert!(git(&remote, &["init", "--bare"]));
    assert!(git(&repo, &["init", "-b", "work"]));
    assert!(git(&repo, &["commit", "--allow-empty", "-m", "base"]));
    let url = remote.to_string_lossy().into_owned();
    assert!(git(&repo, &["remote", "add", "origin", &url]));
    let pushed = |branch: &str| git(&remote, &["rev-parse", "--verify", "--quiet", branch]);

    let pool = ferryx_hub::storage::memory().await.unwrap();
    let spec = pane::PaneSpec {
        pool: pool.clone(),
        state_dir: home.join("state"),
        search_path: std::env::var_os("PATH").unwrap(),
        cwd: repo.to_string_lossy().into_owned(),
        goal_id: None,
        live_request: Arc::new(|| Some("message-1".to_owned())),
    };
    // No hub control socket yet: the pane must not start.
    let unserved = pane::create(spec.clone()).await.unwrap_err();
    assert!(
        matches!(unserved, GuardUnavailable::NoControlSocket(_)),
        "{unserved}"
    );

    let mut listening = control_listening();
    serve_control();
    tokio::time::timeout(BOUND, listening.wait_for(|listening| *listening))
        .await
        .unwrap()
        .unwrap();

    let blocked = home.join("not-a-folder");
    std::fs::write(&blocked, "").unwrap();
    let uninstallable = pane::PaneSpec {
        state_dir: blocked,
        ..spec.clone()
    };
    let error = pane::create(uninstallable).await.unwrap_err();
    assert!(matches!(error, GuardUnavailable::Install(_)), "{error}");
    assert_eq!(error.code(), "GUARD_UNAVAILABLE");

    let launch = pane::create(spec.clone()).await.unwrap();
    assert!(launch.files.iter().all(|file| file.is_file()), "{launch:?}");
    let pane = Pane {
        launch,
        repo: repo.clone(),
    };
    let denied = ferryx_hub::supervisor::autonomy_rules::DENIED_REASON;
    let rule = |decision| set_rule(&pool, "", Action::PushBranch, decision);
    for shell in shells() {
        let name = shell.name;
        let push = |branch: &str| format!("git push origin HEAD:refs/heads/{branch}");
        rule(Decision::Allow).await.unwrap();
        pane.allowed(&shell, "git status").await;
        pane.allowed(&shell, &push(&format!("{name}-allowed")))
            .await;
        assert!(pushed(&format!("{name}-allowed")), "{name}");
        rule(Decision::Deny).await.unwrap();
        let branch = format!("{name}-denied");
        pane.refused(&shell, &push(&branch), denied).await;
        assert!(!pushed(&branch), "{name}");

        // A daemon that took over knows no pane until it is renewed: this one has the id of a
        // pane that started under its predecessor.
        rule(Decision::Allow).await.unwrap();
        let mut launch = pane.launch.clone();
        launch.pane_id = format!("{}{name}", launch.pane_id);
        for (key, value) in &mut launch.env {
            if key == command_guard::GUARD_RUN_ENV {
                value.clone_from(&launch.pane_id);
            }
        }
        let adopted = Pane {
            launch,
            repo: repo.clone(),
        };
        let branch = format!("{name}-handover");
        adopted
            .refused(&shell, &push(&branch), "no live run has this token")
            .await;
        let renewed = pane::renew(&adopted.launch.pane_id, spec.clone())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(renewed, adopted.launch);
        rule(Decision::Deny).await.unwrap();
        adopted.refused(&shell, &push(&branch), denied).await;
        assert!(!pushed(&branch), "{name}");
        rule(Decision::Allow).await.unwrap();
        adopted.allowed(&shell, &push(&branch)).await;
        assert!(pushed(&branch), "{name}");
        assert!(pane::drop_pane(&adopted.launch.pane_id));

        // Git Bash brings an `rm` of its own, which no PATH outside it holds.
        if cfg!(unix) || name.starts_with("bash") {
            let file = repo.join(format!("{name}-file"));
            std::fs::write(&file, "").unwrap();
            let remove = format!("rm {name}-file");
            set_rule(&pool, "", Action::Delete, Decision::Deny)
                .await
                .unwrap();
            let (ran, stderr) = pane.run(&shell, &remove).await;
            assert!(
                !ran && stderr.contains("rm was not run"),
                "{name}: {stderr}"
            );
            assert!(file.is_file(), "{name}");
            set_rule(&pool, "", Action::Delete, Decision::Allow)
                .await
                .unwrap();
            pane.allowed(&shell, &remove).await;
            assert!(!file.exists(), "{name}");
        }
    }
    // The daemon crashed: nothing serves the socket the shim was told.
    let gone = home.join("gone.sock");
    let output = tokio::process::Command::new(std::env::current_exe().unwrap())
        .arg(command_guard::GUARD_SUBCOMMAND)
        .arg(&gone)
        .args(["git", "push", "origin", "HEAD:refs/heads/crashed"])
        .envs(pane.launch.env.iter().cloned())
        .current_dir(&repo)
        .kill_on_drop(true)
        .output();
    let output = tokio::time::timeout(BOUND, output).await.unwrap().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{stderr}");
    assert!(stderr.contains("cannot be reached"), "{stderr}");
    assert!(!pushed("crashed"));
    // A folder that cannot be read is not judged as the pane's own.
    #[cfg(unix)]
    {
        std::fs::create_dir_all(repo.join("leaving")).unwrap();
        let (ran, stderr) = pane
            .run(
                &shells().remove(0),
                "cd leaving && /bin/rmdir ../leaving && git push origin x",
            )
            .await;
        assert!(!ran && stderr.contains("folder"), "{stderr}");
    }
    // The pane exited.
    assert!(pane::drop_pane(&pane.launch.pane_id));
    assert!(!pane::drop_pane(&pane.launch.pane_id));
    let shell = shells().remove(0);
    pane.refused(
        &shell,
        "git push origin HEAD:refs/heads/after",
        "no live run",
    )
    .await;
    assert!(!pushed("after"));
}
