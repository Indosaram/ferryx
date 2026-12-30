//! A run-now over the cron socket whose script outlasts the switch to another bot. A test binary of
//! its own, with one test, because it sets the process environment and the active bot.
#![cfg(unix)]

use std::path::Path;
use std::time::Duration;

use ferryx_hub::hub_env::set_active_bot;
use ferryx_hub::lifecycle::Runs;
use ferryx_hub::schedule;
use ferryx_hub::supervisor::pane_host::tests::{launcher, FakeHost, TempDir};
use ferryx_hub::supervisor_home::{supervisor_home_in, SupervisorId};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

const BOUND: Duration = Duration::from_secs(60);

fn fifo(path: &Path) {
    let status = std::process::Command::new("mkfifo").arg(path).status();
    assert!(status.unwrap().success());
}

/// Opened for both directions, so neither side waits for the other to open it.
fn open_fifo(path: &Path) -> std::fs::File {
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .unwrap()
}

#[test]
fn a_run_now_ends_at_the_switch_and_never_starts_its_model_step_as_the_next_bot() {
    // Short: a socket path is capped at 104 bytes on macOS.
    let home = Path::new("/tmp").join(format!("fxrn-{}", std::process::id()));
    std::fs::create_dir_all(&home).unwrap();
    let (started, go) = (home.join("started"), home.join("go"));
    fifo(&started);
    fifo(&go);
    std::env::set_var("HOME", &home);
    let bots = ["first", "second"].map(|name| {
        let bot = SupervisorId::parse(name).unwrap();
        let bot_home = supervisor_home_in(&home, &bot);
        std::fs::create_dir_all(&bot_home).unwrap();
        std::fs::write(
            bot_home.join("env"),
            format!("SLACK_HOME_CHANNEL=of-{name}\n"),
        )
        .unwrap();
        bot
    });
    let payload = serde_json::json!({
        "script": format!("echo up > '{}'; read line < '{}'; echo news", started.display(), go.display()),
        "prompt": "Summarize.",
    });

    tokio::runtime::Runtime::new().unwrap().block_on(async {
        let mut started = BufReader::new(
            tokio::net::unix::pipe::Receiver::from_file(open_fifo(&started)).unwrap(),
        );
        set_active_bot(bots[0].clone());
        let pool = ferryx_hub::storage::memory().await.unwrap();
        sqlx::query(
            "INSERT INTO scheduled_jobs(id, expression, payload_json) VALUES('job','every 1d',?)",
        )
        .bind(payload.to_string())
        .execute(&pool)
        .await
        .unwrap();
        // A job with a model step is held before its script while no pane can open: the model
        // step runs in a job pane of the supervisor's agent.
        let settings = ferryx_hub::supervisor::core_agent::CoreSettings {
            core: ferryx_hub::supervisor::core_agent::CoreChoice {
                harness: "omo-compatible".to_owned(),
                model: None,
            },
            fallback: None,
        };
        ferryx_hub::supervisor::core_agent::save_settings(&pool, &settings)
            .await
            .unwrap();
        let panes = std::sync::Arc::new(FakeHost::default());
        let pane_dir = TempDir::new("run-now-switch");
        ferryx_hub::supervisor::pane_host::install_jobs(Some(std::sync::Arc::new(launcher(
            &pool,
            &pane_dir,
            std::sync::Arc::clone(&panes),
        ))));
        let runs: &'static Runs = Box::leak(Box::default());
        let socket = home.join("run.sock");
        let (_stop, stopped) = tokio::sync::watch::channel(false);
        // Bound before the client connects: the listener's file appears with the rename.
        let listener = tokio::spawn(schedule::serve_native_socket(
            socket.clone(),
            pool.clone(),
            runs,
            stopped,
        ));
        let mut client = tokio::time::timeout(BOUND, async {
            loop {
                match tokio::net::UnixStream::connect(&socket).await {
                    Ok(stream) => return stream,
                    Err(_) => tokio::task::yield_now().await,
                }
            }
        })
        .await
        .unwrap();
        client.write_all(b"\"job\"\n").await.unwrap();
        let mut line = String::new();
        let script = tokio::time::timeout(BOUND, started.read_line(&mut line)).await;
        script.expect("the script step runs").unwrap();

        // The switch, in the daemon's order.
        listener.abort();
        runs.end().await;
        schedule::settle_ended_runs(&pool).await.unwrap();
        set_active_bot(bots[1].clone());
        // A script that is still there goes on to the model step now.
        let mut release = tokio::net::unix::pipe::Sender::from_file(open_fifo(&go)).unwrap();
        release.write_all(b"go\n").await.unwrap();

        let mut answer = String::new();
        let mut client = BufReader::new(client);
        let read = tokio::time::timeout(BOUND, client.read_line(&mut answer)).await;
        read.expect("the caller hears the end of its run").unwrap();
        assert!(
            panes.state().launches.is_empty(),
            "the model step's pane opened after the switch"
        );
        let answer: serde_json::Value = serde_json::from_str(&answer).unwrap();
        assert_eq!(answer["status"], "failed");
        assert_eq!(answer["error"], schedule::INTERRUPTED_ERROR);
        let row: (String, Option<String>) =
            sqlx::query_as("SELECT status, error FROM cron_runs WHERE job_id = 'job'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(row.0, "failed");
        assert_eq!(row.1.as_deref(), Some(schedule::INTERRUPTED_ERROR));

        // Nothing starts in the closed hub; the next one admits runs again.
        let ran = |open: bool| async move {
            let (tx, rx) = tokio::sync::oneshot::channel();
            if open {
                runs.open();
            }
            runs.start(|ended| async move {
                let work = async { tx.send(()).unwrap() };
                tokio::select! {
                    biased;
                    () = ended.wait() => {}
                    () = work => {}
                }
            });
            tokio::time::timeout(BOUND, rx).await.unwrap().is_ok()
        };
        assert!(!ran(false).await);
        assert!(ran(true).await);
        ferryx_hub::supervisor::pane_host::install_jobs(None);
    });
    std::fs::remove_dir_all(&home).unwrap();
}
