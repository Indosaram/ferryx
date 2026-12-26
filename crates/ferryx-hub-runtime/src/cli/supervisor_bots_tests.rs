use super::*;
use crate::agent_control::{EXIT_NOT_FOUND, EXIT_REFUSED};
use crate::hub_runtime::run_hub_cli;
use serde_json::json;
use std::io::{BufRead, Write};
use std::sync::mpsc;

fn argv(line: &str) -> Vec<String> {
    line.split(' ').map(str::to_owned).collect()
}

/// A daemon on its own socket and thread: it answers the handshake and capabilities, and each
/// request after them with the next reply. This machine hosts `home`.
pub(crate) struct FakeDaemon {
    requests: mpsc::Receiver<Value>,
    _home: tempfile::TempDir,
}

impl FakeDaemon {
    pub(crate) fn start(replies: Vec<DaemonResponse>) -> Self {
        let home = tempfile::tempdir().unwrap();
        let settings = ferryx_hub::supervisor_home::MachineSupervisors::single(
            Some(SupervisorId::parse("home").unwrap()),
            None,
        );
        ferryx_hub::supervisor_home::save_supervisors_in(home.path(), &settings).unwrap();
        let socket = home.path().join("d.sock");
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        TEST_HOME.with(|slot| *slot.borrow_mut() = Some(home.path().to_owned()));
        TEST_SOCKET.with(|slot| *slot.borrow_mut() = Some(socket));
        let (sent, requests) = mpsc::channel();
        std::thread::spawn(move || {
            let mut replies = replies.into_iter();
            while let Ok((stream, _)) = listener.accept() {
                let mut writer = stream.try_clone().unwrap();
                for line in std::io::BufReader::new(stream).lines() {
                    let request: Value = serde_json::from_str(&line.unwrap()).unwrap();
                    let answer = match request["type"].as_str().unwrap() {
                        "handshake" => DaemonResponse::HandshakeOk {
                            version: crate::daemon::protocol::DAEMON_PROTOCOL_VERSION,
                            pid: 1,
                            epoch: 1,
                            binary_path: None,
                            binary_mtime_ms: None,
                            daemon_version: None,
                            capabilities: Vec::new(),
                            admission_time_unix_ms: None,
                        },
                        "getCapabilities" => DaemonResponse::CapabilitiesOk {
                            capabilities: [
                                SUPERVISOR_BOTS_CAPABILITY,
                                crate::hub_runtime::SUPERVISOR_GOAL_CAPABILITY,
                                crate::hub_runtime::SUPERVISOR_DISPATCH_CAPABILITY,
                                crate::hub_runtime::SUPERVISOR_ENGINE_CAPABILITY,
                                crate::hub_runtime::SUPERVISOR_REQUEST_CAPABILITY,
                                crate::hub_runtime::SUPERVISOR_SETUP_CAPABILITY,
                            ]
                            .map(str::to_owned)
                            .to_vec(),
                        },
                        _ => {
                            sent.send(request).unwrap();
                            replies.next().expect("no more requests are expected")
                        }
                    };
                    let answer = serde_json::to_string(&answer).unwrap();
                    writer.write_all(format!("{answer}\n").as_bytes()).unwrap();
                }
            }
        });
        Self {
            requests,
            _home: home,
        }
    }

    /// The requests received so far; a CLI call returns only after its last one was answered.
    pub(crate) fn received(&self) -> Vec<Value> {
        self.requests.try_iter().collect()
    }
}

impl Drop for FakeDaemon {
    fn drop(&mut self) {
        set_named_bot(None);
        TEST_HOME.with(|slot| *slot.borrow_mut() = None);
        TEST_SOCKET.with(|slot| *slot.borrow_mut() = None);
    }
}

fn refusal(code: &str, status: u16) -> DaemonResponse {
    DaemonResponse::Error {
        message: "refused".into(),
        code: Some(code.into()),
        details: Some(json!({ "code": code, "status": status })),
    }
}

fn control(result: Value) -> DaemonResponse {
    DaemonResponse::SupervisorControlOk { result }
}

#[test]
fn every_bots_verb_sends_its_action() {
    for (line, action) in [
        ("list", json!({"action": "list"})),
        ("create Work", json!({"action": "create", "name": "Work"})),
        (
            "rename work Side --json",
            json!({"action": "rename", "supervisorId": "work", "name": "Side"}),
        ),
        (
            "host work",
            json!({"action": "host", "supervisorId": "work"}),
        ),
        ("unhost", json!({"action": "unhost"})),
        (
            "move work --to mach-b",
            json!({"action": "move", "supervisorId": "work", "to": "mach-b"}),
        ),
        (
            "delete work",
            json!({"action": "delete", "supervisorId": "work"}),
        ),
        (
            "sync-group work",
            json!({"action": "syncGroup", "supervisorId": "work"}),
        ),
        (
            "sync-group none",
            json!({"action": "syncGroup", "supervisorId": null}),
        ),
    ] {
        let daemon = FakeDaemon::start(vec![control(json!({"changed": true}))]);
        let (value, code) = bots_cli(&argv(&format!("ferryx-cli supervisor bots {line}")));
        assert_eq!(code, EXIT_OK, "{line}: {value}");
        assert_eq!(value, json!({"ok": true, "changed": true}), "{line}");
        let request = json!({"type": "supervisorBots", "request": action});
        assert_eq!(daemon.received(), [request], "{line}");
    }
}

#[test]
fn a_refused_bots_verb_keeps_its_code_and_exits_nonzero() {
    for (line, code, status, exit) in [
        ("create Work", "SUPERVISOR_NAME_TAKEN", 409, EXIT_REFUSED),
        ("delete work", "SUPERVISOR_HOSTED", 409, EXIT_REFUSED),
        ("host work", "NOT_FOUND", 404, EXIT_NOT_FOUND),
    ] {
        let _daemon = FakeDaemon::start(vec![refusal(code, status)]);
        let (value, exited) = bots_cli(&argv(&format!("ferryx-cli supervisor bots {line}")));
        assert_eq!((exited, value["code"].as_str()), (exit, Some(code)));
        assert_eq!(value["ok"], false);
    }
    for bad in [
        "create",
        "host",
        "host Not_An_Id",
        "move work",
        "unhost x",
        "sync-group",
        "drop",
    ] {
        let args = argv(&format!("ferryx-cli supervisor bots {bad}"));
        assert_eq!(bots_cli(&args).1, EXIT_INVALID, "{bad}");
    }
}

#[test]
fn the_bot_comes_from_the_flag_then_the_environment() {
    let split = |line: &str, env| split_bot(&argv(line), env);
    let (rest, bot) = split("ferryx-cli mcp --bot work", Some("ops")).unwrap();
    assert_eq!(rest, argv("ferryx-cli mcp"));
    assert_eq!(bot.unwrap().as_str(), "work");
    let (_, bot) = split("ferryx-cli mcp", Some("ops")).unwrap();
    assert_eq!(bot.unwrap().as_str(), "ops");
    assert_eq!(split("ferryx-cli mcp", None).unwrap().1, None);
    for bad in ["x --bot", "x --bot No/Id", "x --bot a --bot b"] {
        assert!(split(bad, None).is_err(), "{bad}");
    }
}

/// Runs one command through its real entry point with `--bot home` appended.
fn runs_with_bot(run: impl Fn(&[String]) -> i32, line: &str, reply: DaemonResponse) -> Value {
    let daemon = FakeDaemon::start(vec![reply]);
    let code = run(&argv(&format!("{line} --bot home")));
    let mut received = daemon.received();
    assert_eq!((code, received.len()), (EXIT_OK, 1), "{line}");
    received.remove(0)
}

#[test]
fn every_daemon_backed_command_names_its_bot() {
    let files = tempfile::tempdir().unwrap();
    let write = |name: &str, value: Value| {
        let path = files.path().join(name);
        std::fs::write(&path, value.to_string()).unwrap();
        path.display().to_string()
    };
    let envelope = write("e.json", json!({"requestId": "r-1"}));
    let goal = || DaemonResponse::SupervisorGoalOk {
        snapshot: json!({}),
    };
    let supervisor = super::super::supervisor_goal::run_supervisor_cli;
    let engine = super::super::supervisor_engine::run_supervisor_engine_cli;
    for line in [
        "goal set ledger --requirement r1|tests|cargo",
        "goal show ledger",
        "goal mode ledger full",
        "goal approve ledger",
        "goal discard ledger",
        "goal accept-revision 3",
        "goal reject-revision 3",
    ] {
        let line = format!("ferryx-cli supervisor {line}");
        let request = runs_with_bot(supervisor, &line, goal());
        assert_eq!(request["supervisorId"], "home", "{line}");
    }
    let request = runs_with_bot(
        supervisor,
        "ferryx-cli supervisor dispatch status --goal g-1",
        DaemonResponse::SupervisorDispatchOk { result: json!({}) },
    );
    assert_eq!(request["supervisorId"], "home");
    let request = runs_with_bot(
        supervisor,
        &format!("ferryx-cli supervisor request --json {envelope}"),
        DaemonResponse::SupervisorRequestV1Ok { receipt: json!({}) },
    );
    assert_eq!(request["supervisorId"], "home");
    let request = runs_with_bot(
        engine,
        "ferryx-cli supervisor engine status",
        DaemonResponse::SupervisorEngineOk {
            snapshot: json!({}),
        },
    );
    assert_eq!(request["supervisorId"], "home");
    let request = runs_with_bot(
        run_hub_cli,
        "ferryx hub setup --status --json",
        DaemonResponse::SupervisorSetupOk { value: json!({}) },
    );
    assert_eq!(request["supervisorId"], "home");
}

/// `--bot` for a bot another machine holds: the daemon refuses it, then sends the same request,
/// its id unchanged, to the holder as the existing peer operation.
#[test]
fn a_foreign_bots_request_goes_to_its_holder() {
    let files = tempfile::tempdir().unwrap();
    let envelope = files.path().join("e.json");
    std::fs::write(&envelope, r#"{"requestId": "r-1", "action": "message"}"#).unwrap();
    let supervisor = super::super::supervisor_goal::run_supervisor_cli;
    let run = |line: &str| {
        let daemon = FakeDaemon::start(vec![
            refusal("SUPERVISOR_NOT_HOSTED", 409),
            control(json!({"revision": 2})),
        ]);
        let code = supervisor(&argv(&format!("ferryx-cli supervisor {line} --bot work")));
        assert_eq!(code, EXIT_OK, "{line}");
        let received = daemon.received();
        assert_eq!(received[0]["supervisorId"], "work", "{line}");
        assert_eq!(received[1]["type"], "supervisorBots", "{line}");
        assert_eq!(received[1]["request"]["action"], "call", "{line}");
        assert_eq!(received[1]["request"]["supervisorId"], "work", "{line}");
        received[1]["request"]["operation"].clone()
    };
    let goal = run("goal show ledger");
    assert_eq!(goal["kind"], "supervisorControl");
    assert_eq!(goal["supervisorId"], "work");
    assert_eq!(goal["action"]["action"], "goal");
    let request = run(&format!("request --json {}", envelope.display()));
    assert_eq!(request["kind"], "supervisorRequest");
    assert_eq!(
        request["envelope"],
        json!({"requestId": "r-1", "action": "message", "supervisorId": "work"})
    );
}

/// Commands that work on this machine's own hub refuse a bot it does not host, before they
/// touch a file or the control socket.
#[test]
fn a_local_hub_command_refuses_a_bot_hosted_elsewhere() {
    let daemon = FakeDaemon::start(Vec::new());
    for line in [
        "migrate",
        "stop",
        "start",
        "status",
        "env import",
        "env keys",
        "telegram set-token",
        "setup --status",
        "cron list",
        "cron run-now j-1",
        "lease reset-capability",
        "move-here",
        "adopt-archived",
    ] {
        let args = argv(&format!("ferryx hub {line} --bot work"));
        assert_eq!(run_hub_cli(&args), EXIT_REFUSED, "{line}");
    }
    #[cfg(feature = "calendar")]
    {
        let secretary = argv("ferryx-cli secretary jobs --bot work");
        assert_eq!(
            crate::cli::calendar::run_secretary_cli(&secretary),
            EXIT_REFUSED
        );
    }
    assert!(daemon.received().is_empty());

    // The supervisor commands on the hub database refuse the same way.
    set_named_bot(Some(SupervisorId::parse("work").unwrap()));
    let refused = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(hosted_database())
        .unwrap_err();
    assert_eq!(refused.code, "SUPERVISOR_NOT_HOSTED");
    set_named_bot(Some(SupervisorId::parse("home").unwrap()));
}
