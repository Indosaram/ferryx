//! Every combination of a control relay, a daemon and a client, each from the base revision or from
//! this build, all as real processes. It runs on a host without another Ferryx daemon: the gateway
//! port of a daemon is fixed.
//!
//! `FERRYX_BASE_BIN_DIR` names the directory with the base revision's `ferryx-relay` and
//! `ferryx-cli`. A client is a `ferryx-cli` with a daemon of its own, and it works when it runs a
//! command on the machine.
#![cfg(unix)]

#[path = "support/relay_suite.rs"]
mod suite;

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{json, Value};
use sha2::{Digest as _, Sha256};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::UnixStream;
use tokio::process::Command;
use tokio::time::timeout;

use suite::{answer, command, evidence, free_port, http, run, until, Control, Process, RELAY};

const WORKS: &str = "WORKS";
/// Bounds one request to a daemon, which gives itself 45 s to redeem a grant.
const REQUEST: Duration = Duration::from_secs(60);

/// The programs of one revision.
struct Build {
    name: &'static str,
    relay: PathBuf,
    cli: PathBuf,
}

impl Build {
    fn hashes(&self) -> Value {
        let hash = |program: &Path| {
            let bytes = std::fs::read(program)
                .unwrap_or_else(|error| panic!("cannot read {}: {error}", program.display()));
            format!("{:x}", Sha256::digest(bytes))
        };
        json!({ "ferryx-relay": hash(&self.relay), "ferryx-cli": hash(&self.cli) })
    }
}

/// A user of one build's `ferryx-cli`, with a home of their own.
struct User<'a> {
    build: &'a Build,
    home: PathBuf,
    relay: String,
}

impl<'a> User<'a> {
    fn new(build: &'a Build, home: PathBuf, control: &Control) -> Self {
        let run = home.join("run");
        std::fs::create_dir_all(&run).unwrap();
        std::fs::set_permissions(&run, std::fs::Permissions::from_mode(0o700)).unwrap();
        Self {
            build,
            home,
            relay: control.origin.clone(),
        }
    }

    fn cli(&self, args: &[&str]) -> Command {
        let env = [
            ("PATH", "/usr/bin:/bin"),
            ("SHELL", "/bin/bash"),
            ("FERRYX_HUB", "off"),
            ("FERRYX_ALLOW_INSECURE_RELAY", "1"),
            ("FERRYX_RELAY_URL", self.relay.as_str()),
            ("FERRYX_ACCOUNT_ORIGIN", self.relay.as_str()),
        ];
        let mut cli = command(&self.build.cli, &self.home, &env);
        cli.env("FERRYX_DATA_DIR", self.home.join("data"))
            .env("FERRYX_RUNTIME_DIR", self.home.join("run"))
            .args(args);
        cli
    }

    /// Puts this machine on the account that is signed in with `login`.
    async fn enroll(&self, login: &str) {
        let codes = format!("{}/api/account/v1/enrollment-codes", self.relay);
        let codes = http().post(codes).bearer_auth(login).json(&json!({}));
        let code = answer(codes).await.expect("an enrollment code");
        let file = self.home.join("enrollment-code");
        std::fs::write(&file, code["code"].as_str().unwrap()).unwrap();
        let file = file.to_str().unwrap();
        let origin = self.relay.as_str();
        let enroll = ["account", "enroll", "--code-file", file, "--origin", origin];
        run(self.cli(&enroll)).await.expect("an enrollment");
    }

    async fn daemon(&self, role: &str) -> Daemon {
        let name = format!("{} {role}", self.build.name);
        let process = Process::start(&name, self.cli(&["--daemon"]), "FERRYX_DAEMON_READY").await;
        let socket = UnixStream::connect(self.home.join("run/daemon.sock")).await;
        let mut daemon = Daemon {
            process,
            socket: BufReader::new(socket.expect("a ready daemon has its socket")),
        };
        let hello = json!({ "type": "handshake", "version": 6 });
        let hello = daemon.ask(&hello).await;
        assert_eq!(hello["type"], "handshakeOk", "{name}: {hello}");
        daemon
    }

    /// Runs a command on the paired machine `host_id`, which must be the one at `home`.
    async fn exec(&self, host_id: &str, home: &Path) -> Result<(), String> {
        let exec = [
            "exec", "--host", host_id, "-n", "--", "/bin/sh", "-c", "pwd -P",
        ];
        let directory = run(self.cli(&exec)).await?;
        match Path::new(directory.trim()) == home.canonicalize().unwrap() {
            true => Ok(()),
            false => Err(format!("the command ran in {directory:?}")),
        }
    }
}

/// A running `ferryx-cli --daemon` and a connection to its owner socket.
struct Daemon {
    process: Process,
    socket: BufReader<UnixStream>,
}

impl Daemon {
    async fn ask(&mut self, request: &Value) -> Value {
        let exchange = async {
            let line = format!("{request}\n");
            self.socket.write_all(line.as_bytes()).await?;
            let mut answer = String::new();
            self.socket.read_line(&mut answer).await?;
            Ok::<_, std::io::Error>(answer)
        };
        let kind = &request["type"];
        let answer = timeout(REQUEST, exchange)
            .await
            .unwrap_or_else(|_| panic!("no answer to {kind} within {REQUEST:?}"))
            .unwrap_or_else(|error| panic!("no answer to {kind}: {error}"));
        serde_json::from_str(&answer)
            .unwrap_or_else(|error| panic!("the answer to {kind} is not JSON: {error}"))
    }

    /// A PIN and the machine's id. Refused until the daemon is connected to its relay.
    async fn pin(&mut self) -> (String, String) {
        let request = json!({ "type": "remoteCreateMachinePairingCode" });
        let pin = until("a PIN", REQUEST, async || {
            let answer = self.ask(&request).await;
            match (answer["code"].as_str(), answer["machineId"].as_str()) {
                (Some(pin), Some(machine)) if answer["type"] == "remotePairingCodeOk" => {
                    Ok((pin.to_owned(), machine.to_owned()))
                }
                _ => Err(answer.to_string()),
            }
        });
        pin.await.0
    }

    /// Asks this client to pair and returns its id for the machine, or the code of the refusal.
    async fn pair(&mut self, kind: &str, request: Value) -> Result<String, String> {
        let answer = self.ask(&json!({ "type": kind, "request": request })).await;
        match answer["type"].as_str() {
            Some("pairedHostPairOk") => Ok(answer["host"]["hostId"].as_str().unwrap().into()),
            Some("pairedHostError") => Err(answer["error"]["code"].as_str().unwrap().into()),
            _ => Err(answer.to_string()),
        }
    }
}

/// A control relay with an account, and one machine on that account.
struct Site<'a> {
    relay: &'a Build,
    control: Control,
    login: String,
    machine: User<'a>,
    machine_id: String,
    daemon: Daemon,
    /// How many clients had their home in `dir`.
    clients: usize,
    dir: tempfile::TempDir,
}

impl<'a> Site<'a> {
    async fn start(relay: &'a Build, machine: &'a Build) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let control = Control::start(&relay.relay, dir.path()).await;
        let login = sign_in(&control, &dir.path().join("account/mail")).await;
        let machine = User::new(machine, dir.path().join("m"), &control);
        machine.enroll(&login).await;
        let mut daemon = machine.daemon("machine").await;
        let (_, machine_id) = daemon.pin().await;
        Self {
            relay,
            control,
            login,
            machine,
            machine_id,
            daemon,
            clients: 0,
            dir,
        }
    }

    /// Gives the machine a home on `node-1` and returns that node, or how this was refused.
    async fn leave_control(&self) -> Result<Process, String> {
        self.control.admin(&["node", "list"]).await?;
        let port = free_port();
        let origin = format!("http://127.0.0.1:{port}");
        let uplink = &self.control.origin;
        let node = self.control.node("node-1", &origin, port, uplink).await;
        let assign = ["route", "assign", self.machine_id.as_str(), "node-1"];
        self.control.admin(&assign).await?;
        let home = Some(origin.as_str());
        self.control
            .homed(&self.login, &self.machine_id, home)
            .await;
        Ok(node)
    }

    /// Lets every client pair in every way while the machine is at `home`.
    async fn try_clients(&mut self, clients: [&Build; 2], home: &str, report: &mut Report) {
        for client in clients {
            for way in [Way::Pin, Way::Account] {
                let case = format!("{} client, paired by {way:?}, home {home}", client.name);
                let expected = match (way, client.name, self.machine.build.name) {
                    // It checks its token unencrypted, which neither relay carries.
                    (Way::Pin, "old", _) => "E2E_REQUIRED",
                    // The old daemon does not tell the key that the client must encrypt to.
                    (Way::Pin, _, "old") => "REPAIR_REQUIRED",
                    _ => WORKS,
                };
                let seen = self.outcome(client, way).await;
                report.add(self, case, expected, &seen);
            }
        }
    }

    /// Pairs a new client by `way` and runs a command with it. Returns what came of that.
    async fn outcome(&mut self, client: &Build, way: Way) -> String {
        self.clients += 1;
        // The path of the owner socket has to stay short.
        let home = self.dir.path().join(format!("c{}", self.clients));
        let user = User::new(client, home, &self.control);
        let mut client = user.daemon("client").await;
        let paired = match way {
            Way::Pin => self.pair_by_pin(&mut client).await,
            Way::Account => self.pair_by_account(&mut client).await,
        };
        let worked = match paired {
            Ok(host_id) => user.exec(&host_id, &self.machine.home).await,
            Err(code) => Err(code),
        };
        client.process.kill().await;
        worked.map_or_else(|refusal| refusal, |()| WORKS.into())
    }

    async fn pair_by_pin(&mut self, client: &mut Daemon) -> Result<String, String> {
        let (pin, _) = self.daemon.pin().await;
        let request = json!({
            "relayOrigin": self.control.origin,
            "pin": pin,
            "displayLabel": "machine",
        });
        client.pair("pairedHostPair", request).await
    }

    /// Pairs as an app does whose user is signed in to the account of the machine.
    async fn pair_by_account(&self, client: &mut Daemon) -> Result<String, String> {
        let origin = &self.control.origin;
        let key = json!({ "type": "pairedHostClientAttachKey" });
        let key = client.ask(&key).await;
        let machine = self.control.machine(&self.login, &self.machine_id).await?;
        let record_id = machine["machineRecordId"].as_str().ok_or("no record id")?;
        let epoch = machine["enrollmentEpoch"].to_string();
        let grant = http()
            .post(format!(
                "{origin}/api/account/v1/machines/{record_id}/grants"
            ))
            .bearer_auth(&self.login)
            .json(&json!({
                "machineRecordId": record_id,
                "enrollmentEpoch": epoch,
                "deviceLabel": "client",
                "installationId": "client",
                "grantScope": "machine",
                "attachPublicKey": key["publicKey"],
            }));
        let grant = answer(grant).await?;
        let request = json!({
            "relayOrigin": origin,
            "machineId": self.machine_id,
            "displayLabel": "machine",
            "pairingToken": grant["pairingToken"],
            "machineAttachPublicKey": grant["machineAttachPublicKey"],
            "enrollmentEpoch": epoch,
            "accountSessionToken": self.login,
        });
        client.pair("pairedHostRedeemGrant", request).await
    }
}

/// Signs an account in at control, with the code from the mail that control writes to `mail`.
async fn sign_in(control: &Control, mail: &Path) -> String {
    let api = |path: &str| http().post(format!("{}/api/account/v1/{path}", control.origin));
    let request = api("login/request").json(&json!({ "email": "owner@example.com" }));
    answer(request).await.expect("control must send the mail");
    let letter = std::fs::read_dir(mail).unwrap().next().unwrap().unwrap();
    let letter = std::fs::read_to_string(letter.path()).unwrap();
    let code = letter.split("/login?code=").nth(1).expect("a login link");
    let code = code.split_whitespace().next().unwrap();
    let consume = api("login/consume").json(&json!({ "code": code }));
    let session = answer(consume).await.expect("control must take the code");
    session["token"].as_str().unwrap().into()
}

/// How a client pairs.
#[derive(Clone, Copy, Debug)]
enum Way {
    Pin,
    Account,
}

/// The cases that ran, each with what was expected and what was seen.
struct Report(Vec<Value>);

impl Report {
    fn add(&mut self, site: &Site<'_>, case: String, expected: &str, seen: &str) {
        let case = json!({
            "control": site.relay.name,
            "daemon": site.machine.build.name,
            "case": case,
            "expected": expected,
            "seen": seen,
            "passed": seen.contains(expected),
        });
        println!("QA: {case}");
        self.0.push(case);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn every_combination_works_or_is_refused_with_its_code() {
    let base = std::env::var_os("FERRYX_BASE_BIN_DIR")
        .map(PathBuf::from)
        .expect("FERRYX_BASE_BIN_DIR must name the directory of the base revision's programs");
    let old = Build {
        name: "old",
        relay: base.join("ferryx-relay"),
        cli: base.join("ferryx-cli"),
    };
    let new = Build {
        name: "new",
        relay: RELAY.into(),
        cli: env!("CARGO_BIN_EXE_ferryx-cli").into(),
    };
    let programs = json!({ "old": old.hashes(), "new": new.hashes() });
    let builds = [&old, &new];
    let mut report = Report(Vec::new());
    for control in builds {
        for machine in builds {
            let mut site = Site::start(control, machine).await;
            site.try_clients(builds, "node-0", &mut report).await;
            let expected = match (control.name, machine.name) {
                ("old", _) => "unrecognized argument: node",
                (_, "old") => "HOME_RELAY_UNSUPPORTED",
                _ => WORKS,
            };
            let node = site.leave_control().await;
            let seen = node.as_ref().map_or_else(String::as_str, |_| WORKS);
            report.add(&site, "a home on node-1".into(), expected, seen);
            if let Ok(node) = node {
                site.try_clients(builds, "node-1", &mut report).await;
                node.kill().await;
            }
            site.daemon.process.kill().await;
        }
    }
    let passed = report.0.iter().all(|case| case["passed"] == true);
    let matrix = json!({ "passed": passed, "programs": programs, "cases": report.0 });
    evidence("matrix.json", &matrix);
    assert!(passed, "a combination did not behave as expected");
}
