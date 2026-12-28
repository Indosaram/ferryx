//! `ferryx ask`: an agent asks the person a question, or for one named secret, through the
//! daemon inbox.
//!
//! A question may wait for its answer or be left for the pane's mailbox (`--no-wait`). A secret
//! request always waits: the CLI generates an ephemeral X25519 key in RAM, the phone seals the
//! value to it (`agent_control::secret_seal`), and only this process can open it. The AAD is
//! recomputed from this machine's own attach key, read locally, so a relay that swaps the key in
//! the request makes the envelope fail to open. The secret is written to stdout once and never
//! logged; errors go to stderr. Timing out or being interrupted drops the held daemon connection,
//! which is the daemon's signal that the caller is gone (`InboxStore::mark_caller_detached`), so an
//! unanswered secret request expires instead of being mailed to the pane.
use std::future::Future;
use std::io::Write;
use std::time::Duration;

use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde_json::Value;

use crate::agent_control::secret_seal::{self, RecipientKey};
use crate::agent_control::{
    exit_code_for, AgentControlOp, AskHold, AskPayload, AskSecretRequest, TeamMachineOp,
    UsageError, EXIT_OK,
};
use ferryx_agent_control_proto::inbox::SealedSecretEnvelope;

pub const ASK_USAGE: &str = "usage: ferryx ask \"<question>\" [--option <text> ...] [--no-wait] [--key <replace_key>] [--timeout <secs>] [--json]\n       ferryx ask --secret <name> [--reason <text>] [--timeout <secs>] [--raw]";

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(600);
const MAX_TIMEOUT_SECS: u64 = 24 * 60 * 60;
const SESSION_ENV: &str = "FERRYX_SESSION_ID";

/// One parsed `ferryx ask` invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AskCommand {
    Question {
        question: String,
        options: Vec<String>,
        wait: bool,
        replace_key: Option<String>,
        timeout: Duration,
        json: bool,
    },
    Secret {
        name: String,
        reason: Option<String>,
        timeout: Duration,
        raw: bool,
    },
}

fn valid_secret_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 200
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
}

/// Parse `ferryx ask ...` (`args[0]` is the binary, `args[1]` is `ask`).
pub fn parse_ask_cli(args: &[String]) -> Result<AskCommand, UsageError> {
    if args.get(1).map(String::as_str) != Some("ask") {
        return Err(UsageError(ASK_USAGE.into()));
    }
    let mut words = Vec::new();
    let mut options = Vec::new();
    let (mut no_wait, mut json, mut raw) = (false, false, false);
    let (mut replace_key, mut timeout, mut secret, mut reason) = (None, None, None, None);
    let mut rest = args.iter().skip(2);
    while let Some(arg) = rest.next() {
        let mut value = |name: &str| {
            rest.next()
                .filter(|value| !value.starts_with("--"))
                .cloned()
                .ok_or_else(|| UsageError(format!("{name} needs a value")))
        };
        match arg.as_str() {
            "--option" => options.push(value("--option")?),
            "--key" => replace_key = Some(value("--key")?),
            "--timeout" => timeout = Some(value("--timeout")?),
            "--secret" => secret = Some(value("--secret")?),
            "--reason" => reason = Some(value("--reason")?),
            "--no-wait" => no_wait = true,
            "--json" => json = true,
            "--raw" => raw = true,
            "--" => {
                words.extend(rest.by_ref().cloned());
            }
            flag if flag.starts_with("--") => {
                return Err(UsageError(format!("unknown option {flag}\n{ASK_USAGE}")))
            }
            word => words.push(word.to_string()),
        }
    }
    let timeout = match timeout {
        None => DEFAULT_TIMEOUT,
        Some(value) => match value.parse::<u64>() {
            Ok(secs) if (1..=MAX_TIMEOUT_SECS).contains(&secs) => Duration::from_secs(secs),
            _ => {
                return Err(UsageError(format!(
                    "--timeout must be 1..={MAX_TIMEOUT_SECS} seconds"
                )))
            }
        },
    };
    if let Some(name) = secret {
        if no_wait {
            return Err(UsageError(
                "--secret always waits for the answer; --no-wait is refused".into(),
            ));
        }
        if !words.is_empty() || !options.is_empty() || replace_key.is_some() || json {
            return Err(UsageError(
                "--secret takes only --reason, --timeout and --raw".into(),
            ));
        }
        if !valid_secret_name(&name) {
            return Err(UsageError(
                "--secret must be 1-200 characters of A-Z, a-z, 0-9, '_', '-' or '.'".into(),
            ));
        }
        if reason
            .as_deref()
            .is_some_and(|text| text.trim().is_empty() || text.contains('\0'))
        {
            return Err(UsageError(
                "--reason must not be empty or contain NUL".into(),
            ));
        }
        return Ok(AskCommand::Secret {
            name,
            reason,
            timeout,
            raw,
        });
    }
    if raw || reason.is_some() {
        return Err(UsageError(
            "--raw and --reason apply to --secret only".into(),
        ));
    }
    let question = words.join(" ");
    if question.trim().is_empty() || question.contains('\0') {
        return Err(UsageError(
            "the question must not be empty or contain NUL".into(),
        ));
    }
    if options.iter().any(|option| option.trim().is_empty()) {
        return Err(UsageError("--option must not be empty".into()));
    }
    if replace_key
        .as_deref()
        .is_some_and(|key| key.trim().is_empty())
    {
        return Err(UsageError("--key must not be empty".into()));
    }
    Ok(AskCommand::Question {
        question,
        options,
        wait: !no_wait,
        replace_key,
        timeout,
        json,
    })
}

/// A failed ask: a wire code (exit code via [`exit_code_for`]) and a message with no secret in it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AskFailure {
    pub code: String,
    pub message: String,
}

impl AskFailure {
    fn new(code: &str, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
        }
    }

    fn exit_code(&self) -> i32 {
        exit_code_for(&self.code)
    }
}

/// The daemon side of `ferryx ask`, injectable so the CLI is tested without a daemon.
#[async_trait::async_trait]
pub trait AskDaemon: Send + Sync {
    /// This machine's own attach public key, read locally (never from the wire).
    async fn machine_attach_pubkey(&self) -> Result<[u8; 32], AskFailure>;

    /// Records the ask. With `hold.blocking` the call returns only once the ask is settled; the
    /// future being dropped closes the connection, which marks the caller detached.
    async fn ask(&self, payload: AskPayload, hold: AskHold) -> Result<Value, AskFailure>;
}

/// The running daemon, over the same connect-only client as `ferryx-cli agents`.
pub struct DaemonAsk;

#[async_trait::async_trait]
impl AskDaemon for DaemonAsk {
    async fn machine_attach_pubkey(&self) -> Result<[u8; 32], AskFailure> {
        let public_key = ferryx_foundation::blocking::run_blocking(|| {
            crate::remote::attach_identity::load_or_generate_canonical_attach_identity()
                .map(|identity| identity.public_key)
                .map_err(ferryx_foundation::ipc_error::IpcError::internal)
        })
        .await
        .map_err(|_| {
            AskFailure::new(
                "IDENTITY_UNAVAILABLE",
                "this machine's attach key is unavailable",
            )
        })?;
        secret_seal::decode_key_b64(&public_key).map_err(|_| {
            AskFailure::new(
                "IDENTITY_UNAVAILABLE",
                "this machine's attach key is malformed",
            )
        })
    }

    async fn ask(&self, mut payload: AskPayload, hold: AskHold) -> Result<Value, AskFailure> {
        payload.hold = hold;
        let request = crate::daemon::protocol::DaemonRequest::AgentControl {
            request: AgentControlOp::Ask(payload),
            host_id: None,
            supervisor_fence: None,
            supervisor_account: None,
            supervisor_id: None,
        };
        let request = serde_json::to_value(&request)
            .map_err(|error| AskFailure::new("INTERNAL", error.to_string()))?;
        let (reply, code) =
            crate::agent_control::request_daemon_value(request, TeamMachineOp::Ask.capability())
                .await;
        if code == EXIT_OK {
            return Ok(reply);
        }
        let text = |key: &str| {
            reply
                .get(key)
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string()
        };
        Err(AskFailure {
            code: text("code"),
            message: text("message"),
        })
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as u64)
}

/// Waits for `ask`, a timeout or `cancel`, whichever comes first. Losing drops the ask future.
async fn settle(
    ask: impl Future<Output = Result<Value, AskFailure>>,
    timeout: Duration,
    cancel: impl Future<Output = ()>,
) -> Result<Value, AskFailure> {
    tokio::select! {
        reply = ask => reply,
        _ = tokio::time::sleep(timeout) => Err(AskFailure::new("TIMEOUT", "no answer arrived before the timeout; the ask is detached")),
        _ = cancel => Err(AskFailure::new("CANCELLED", "interrupted; the ask is detached")),
    }
}

/// The `inbox` object of a reply, refusing a reply in which the daemon did not hold the ask.
fn settled_inbox(reply: &Value) -> Result<&Value, AskFailure> {
    let inbox = reply
        .get("inbox")
        .ok_or_else(|| AskFailure::new("INTERNAL", "the daemon reply has no inbox item"))?;
    match inbox.get("status").and_then(Value::as_str) {
        Some("answered") => Ok(inbox),
        Some("open") => Err(AskFailure::new(
            "UNSUPPORTED",
            "this daemon recorded the ask without holding the caller; update Ferryx on this machine",
        )),
        Some(other) => Err(AskFailure::new("REQUEST_CONFLICT", format!("the ask ended without an answer: {other}"))),
        None => Err(AskFailure::new("INTERNAL", "the daemon reply has no ask status")),
    }
}

fn base_payload(
    session_id: &str,
    question: String,
    options: Vec<String>,
    timeout: Duration,
    kind: &str,
) -> AskPayload {
    AskPayload {
        request_id: format!("ask-{kind}-{}", uuid::Uuid::new_v4()),
        session_id: session_id.to_string(),
        question,
        options,
        expires_at_ms: Some(now_ms().saturating_add(timeout.as_millis() as u64)),
        hold: AskHold::default(),
        deliver_to_session: false,
        expected_conversation_id: None,
    }
}

async fn ask_secret<D: AskDaemon + ?Sized>(
    daemon: &D,
    session_id: &str,
    name: &str,
    reason: Option<&str>,
    timeout: Duration,
    cancel: impl Future<Output = ()>,
) -> Result<zeroize::Zeroizing<Vec<u8>>, AskFailure> {
    let machine = daemon.machine_attach_pubkey().await?;
    let key = RecipientKey::generate();
    let question = reason.map_or_else(
        || format!("An agent asks for the secret {name}"),
        str::to_string,
    );
    let payload = base_payload(session_id, question, Vec::new(), timeout, "secret");
    let hold = AskHold {
        blocking: true,
        replace_key: None,
        secret_request: Some(AskSecretRequest {
            secret_name: name.to_string(),
            ephemeral_pubkey_b64: key.public_b64(),
            machine_attach_pubkey_b64: STANDARD.encode(machine),
        }),
    };
    let reply = settle(daemon.ask(payload, hold), timeout, cancel).await?;
    let inbox = settled_inbox(&reply)?;
    let item_id = inbox
        .get("itemId")
        .and_then(Value::as_str)
        .ok_or_else(|| AskFailure::new("INTERNAL", "the answered ask has no item id"))?;
    let envelope: SealedSecretEnvelope = inbox
        .get("sealedPayload")
        .cloned()
        .and_then(|sealed| serde_json::from_value(sealed).ok())
        .ok_or_else(|| {
            AskFailure::new("SECRET_NOT_SEALED", "the answer carries no sealed secret")
        })?;
    secret_seal::open(&envelope, &machine, item_id, name, &key).map_err(|error| {
        AskFailure::new(
            error.code(),
            "the sealed secret did not open for this machine and request",
        )
    })
}

async fn ask_question<D: AskDaemon + ?Sized>(
    daemon: &D,
    session_id: &str,
    command: &AskCommand,
    cancel: impl Future<Output = ()>,
) -> Result<Value, AskFailure> {
    let AskCommand::Question {
        question,
        options,
        wait,
        replace_key,
        timeout,
        ..
    } = command
    else {
        return Err(AskFailure::new("INTERNAL", "not a question"));
    };
    let payload = base_payload(
        session_id,
        question.clone(),
        options.clone(),
        *timeout,
        "question",
    );
    let hold = AskHold {
        blocking: *wait,
        replace_key: replace_key.clone(),
        secret_request: None,
    };
    let reply = settle(daemon.ask(payload, hold), *timeout, cancel).await?;
    if *wait {
        settled_inbox(&reply)?;
    }
    Ok(reply)
}

fn report(stderr: &mut impl Write, failure: &AskFailure) -> i32 {
    let _ = writeln!(stderr, "ferryx ask: {}: {}", failure.code, failure.message);
    failure.exit_code()
}

/// Run one parsed ask against `daemon`. The only stdout output of a secret ask is the secret.
pub async fn execute_ask<D: AskDaemon + ?Sized>(
    command: &AskCommand,
    session_id: Option<&str>,
    daemon: &D,
    cancel: impl Future<Output = ()>,
    stdout: &mut impl Write,
    stderr: &mut impl Write,
) -> i32 {
    let Some(session_id) = session_id.filter(|id| !id.trim().is_empty()) else {
        let failure = AskFailure::new(
            "INVALID_REQUEST",
            format!("{SESSION_ENV} is not set; run ferryx ask inside a Ferryx pane"),
        );
        if let AskCommand::Question { json: true, .. } = command {
            let _ = writeln!(
                stdout,
                "{}",
                serde_json::json!({ "ok": false, "code": failure.code, "message": failure.message })
            );
        }
        return report(stderr, &failure);
    };
    match command {
        AskCommand::Secret {
            name,
            reason,
            timeout,
            raw,
        } => {
            match ask_secret(
                daemon,
                session_id,
                name,
                reason.as_deref(),
                *timeout,
                cancel,
            )
            .await
            {
                Ok(secret) => {
                    let written = stdout
                        .write_all(&secret)
                        .and_then(|()| {
                            if *raw {
                                Ok(())
                            } else {
                                stdout.write_all(b"\n")
                            }
                        })
                        .and_then(|()| stdout.flush());
                    match written {
                        Ok(()) => EXIT_OK,
                        Err(_) => report(
                            stderr,
                            &AskFailure::new(
                                "OUTPUT_FAILED",
                                "the secret could not be written to stdout",
                            ),
                        ),
                    }
                }
                Err(failure) => report(stderr, &failure),
            }
        }
        AskCommand::Question { json, wait, .. } => {
            match ask_question(daemon, session_id, command, cancel).await {
                Ok(reply) if *json => {
                    let _ = writeln!(stdout, "{reply}");
                    EXIT_OK
                }
                Ok(reply) => {
                    let inbox = &reply["inbox"];
                    let line = if *wait {
                        inbox["answer"].as_str()
                    } else {
                        inbox["itemId"].as_str()
                    };
                    let _ = writeln!(stdout, "{}", line.unwrap_or_default());
                    EXIT_OK
                }
                Err(failure) => {
                    if *json {
                        let _ = writeln!(
                            stdout,
                            "{}",
                            serde_json::json!({ "ok": false, "code": failure.code, "message": failure.message })
                        );
                    }
                    report(stderr, &failure)
                }
            }
        }
    }
}

/// Run `ferryx ask ...` and return the exit code.
pub fn run_ask_cli(args: &[String]) -> i32 {
    let mut stderr = std::io::stderr();
    let command = match parse_ask_cli(args) {
        Ok(command) => command,
        Err(UsageError(message)) => {
            return report(&mut stderr, &AskFailure::new("INVALID_REQUEST", message))
        }
    };
    let session_id = std::env::var(SESSION_ENV).ok();
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => return report(&mut stderr, &AskFailure::new("INTERNAL", error.to_string())),
    };
    let interrupted = async {
        if tokio::signal::ctrl_c().await.is_err() {
            std::future::pending::<()>().await;
        }
    };
    let mut stdout = std::io::stdout().lock();
    runtime.block_on(execute_ask(
        &command,
        session_id.as_deref(),
        &DaemonAsk,
        interrupted,
        &mut stdout,
        &mut stderr,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_control::secret_seal::decode_key_b64;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    const MACHINE: [u8; 32] = [7; 32];

    fn argv(words: &[&str]) -> Vec<String> {
        std::iter::once("ferryx")
            .chain(words.iter().copied())
            .map(String::from)
            .collect()
    }

    enum Behaviour {
        Reply(Value),
        SealFor {
            machine: [u8; 32],
            item_id: &'static str,
            secret: &'static [u8],
        },
        NeverAnswers,
    }

    struct DropFlag(Arc<AtomicBool>);

    impl Drop for DropFlag {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    struct MockDaemon {
        behaviour: Behaviour,
        holds: Mutex<Vec<(AskPayload, AskHold)>>,
        detached: Arc<AtomicBool>,
    }

    impl MockDaemon {
        fn new(behaviour: Behaviour) -> Self {
            Self {
                behaviour,
                holds: Mutex::new(Vec::new()),
                detached: Arc::new(AtomicBool::new(false)),
            }
        }

        fn calls(&self) -> usize {
            self.holds.lock().unwrap().len()
        }
    }

    #[async_trait::async_trait]
    impl AskDaemon for MockDaemon {
        async fn machine_attach_pubkey(&self) -> Result<[u8; 32], AskFailure> {
            Ok(MACHINE)
        }

        async fn ask(&self, payload: AskPayload, hold: AskHold) -> Result<Value, AskFailure> {
            self.holds.lock().unwrap().push((payload, hold.clone()));
            match &self.behaviour {
                Behaviour::Reply(reply) => Ok(reply.clone()),
                Behaviour::SealFor {
                    machine,
                    item_id,
                    secret,
                } => {
                    let request = hold.secret_request.expect("a secret request");
                    let recipient = decode_key_b64(&request.ephemeral_pubkey_b64).unwrap();
                    let sealed = secret_seal::seal(
                        machine,
                        item_id,
                        &request.secret_name,
                        &recipient,
                        secret,
                    )
                    .unwrap();
                    Ok(serde_json::json!({ "ok": true, "inbox": {
                        "itemId": item_id, "status": "answered", "sealedPayload": serde_json::to_value(&sealed).unwrap(),
                    }}))
                }
                Behaviour::NeverAnswers => {
                    let _guard = DropFlag(Arc::clone(&self.detached));
                    std::future::pending::<()>().await;
                    unreachable!("a pending ask never answers")
                }
            }
        }
    }

    async fn run(
        args: &[&str],
        session: Option<&str>,
        daemon: &MockDaemon,
    ) -> (i32, Vec<u8>, String) {
        run_with_cancel(args, session, daemon, std::future::pending()).await
    }

    async fn run_with_cancel(
        args: &[&str],
        session: Option<&str>,
        daemon: &MockDaemon,
        cancel: impl Future<Output = ()>,
    ) -> (i32, Vec<u8>, String) {
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = match parse_ask_cli(&argv(args)) {
            Ok(command) => execute_ask(&command, session, daemon, cancel, &mut out, &mut err).await,
            Err(UsageError(message)) => {
                report(&mut err, &AskFailure::new("INVALID_REQUEST", message))
            }
        };
        (code, out, String::from_utf8(err).unwrap())
    }

    #[test]
    fn secret_with_no_wait_is_an_invalid_request() {
        assert!(parse_ask_cli(&argv(&["ask", "--secret", "foo", "--no-wait"])).is_err());
        assert!(parse_ask_cli(&argv(&["ask", "--no-wait", "--secret", "foo"])).is_err());
        assert!(parse_ask_cli(&argv(&["ask", "--secret", "bad name"])).is_err());
        assert!(parse_ask_cli(&argv(&["ask", "--secret", "foo", "--option", "a"])).is_err());
        assert!(parse_ask_cli(&argv(&["ask", "Ship?", "--raw"])).is_err());
        assert!(parse_ask_cli(&argv(&["ask"])).is_err());
        assert!(parse_ask_cli(&argv(&["ask", "q", "--timeout", "0"])).is_err());
    }

    #[test]
    fn both_forms_parse() {
        assert_eq!(
            parse_ask_cli(&argv(&[
                "ask",
                "Ship",
                "it?",
                "--option",
                "yes",
                "--option",
                "no",
                "--key",
                "k",
                "--timeout",
                "30",
                "--json"
            ]))
            .unwrap(),
            AskCommand::Question {
                question: "Ship it?".into(),
                options: vec!["yes".into(), "no".into()],
                wait: true,
                replace_key: Some("k".into()),
                timeout: Duration::from_secs(30),
                json: true,
            }
        );
        assert_eq!(
            parse_ask_cli(&argv(&[
                "ask",
                "--secret",
                "GITHUB_TOKEN",
                "--reason",
                "push the release",
                "--raw"
            ]))
            .unwrap(),
            AskCommand::Secret {
                name: "GITHUB_TOKEN".into(),
                reason: Some("push the release".into()),
                timeout: DEFAULT_TIMEOUT,
                raw: true
            }
        );
    }

    #[tokio::test]
    async fn an_unset_session_and_no_wait_exit_2_without_contacting_the_daemon() {
        let daemon = MockDaemon::new(Behaviour::NeverAnswers);
        let (code, out, err) = run(&["ask", "--secret", "foo"], None, &daemon).await;
        assert_eq!((code, out.is_empty()), (2, true));
        assert!(err.contains("INVALID_REQUEST"), "{err}");
        let (code, out, _) = run(
            &["ask", "--secret", "foo", "--no-wait"],
            Some("pane-1"),
            &daemon,
        )
        .await;
        assert_eq!((code, out.is_empty()), (2, true));
        assert_eq!(daemon.calls(), 0);
    }

    #[tokio::test]
    async fn a_sealed_secret_opens_and_is_the_only_stdout_output() {
        let daemon = MockDaemon::new(Behaviour::SealFor {
            machine: MACHINE,
            item_id: "inbox-v1:abc",
            secret: b"s3cr3t-value",
        });
        let (code, out, err) = run(&["ask", "--secret", "TOKEN"], Some("pane-1"), &daemon).await;
        assert_eq!(code, 0, "{err}");
        assert_eq!(out, b"s3cr3t-value\n");
        assert!(!err.contains("s3cr3t"), "the secret never reaches stderr");
        let (payload, hold) = daemon.holds.lock().unwrap()[0].clone();
        assert_eq!(payload.session_id, "pane-1");
        assert!(hold.blocking);
        let request = hold.secret_request.unwrap();
        assert_eq!(request.machine_attach_pubkey_b64, STANDARD.encode(MACHINE));
        assert_eq!(request.secret_name, "TOKEN");
        assert!(!payload.question.contains("s3cr3t"));

        let raw = MockDaemon::new(Behaviour::SealFor {
            machine: MACHINE,
            item_id: "inbox-v1:abc",
            secret: b"exact",
        });
        let (code, out, _) =
            run(&["ask", "--secret", "TOKEN", "--raw"], Some("pane-1"), &raw).await;
        assert_eq!((code, out.as_slice()), (0, b"exact".as_slice()));
    }

    #[tokio::test]
    async fn an_envelope_sealed_for_a_swapped_machine_key_never_opens() {
        let daemon = MockDaemon::new(Behaviour::SealFor {
            machine: [8; 32],
            item_id: "inbox-v1:abc",
            secret: b"leak",
        });
        let (code, out, err) = run(&["ask", "--secret", "TOKEN"], Some("pane-1"), &daemon).await;
        assert_ne!(code, 0);
        assert!(out.is_empty(), "nothing reaches stdout");
        assert!(err.contains("AAD_MISMATCH"), "{err}");
    }

    #[tokio::test]
    async fn a_daemon_that_does_not_hold_the_ask_is_refused() {
        let daemon = MockDaemon::new(Behaviour::Reply(
            serde_json::json!({ "ok": true, "inbox": { "itemId": "i", "status": "open" } }),
        ));
        let (code, out, err) = run(&["ask", "--secret", "TOKEN"], Some("pane-1"), &daemon).await;
        assert_eq!((code, out.is_empty()), (4, true), "{err}");
        assert!(err.contains("UNSUPPORTED"), "{err}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_timeout_detaches_the_caller_and_prints_nothing() {
        let daemon = MockDaemon::new(Behaviour::NeverAnswers);
        let (code, out, err) = run(
            &["ask", "--secret", "TOKEN", "--timeout", "5"],
            Some("pane-1"),
            &daemon,
        )
        .await;
        assert_eq!((code, out.is_empty()), (5, true));
        assert!(err.contains("TIMEOUT"), "{err}");
        assert!(
            daemon.detached.load(Ordering::SeqCst),
            "the held ask was dropped"
        );
    }

    #[tokio::test]
    async fn an_interrupt_detaches_the_caller_and_prints_nothing() {
        let daemon = MockDaemon::new(Behaviour::NeverAnswers);
        let (code, out, err) = run_with_cancel(
            &["ask", "--secret", "TOKEN"],
            Some("pane-1"),
            &daemon,
            async {},
        )
        .await;
        assert_eq!((code, out.is_empty()), (5, true));
        assert!(err.contains("CANCELLED"), "{err}");
        assert!(daemon.detached.load(Ordering::SeqCst) || daemon.calls() == 0);
    }

    #[tokio::test]
    async fn a_question_without_wait_returns_the_open_item() {
        let daemon = MockDaemon::new(Behaviour::Reply(
            serde_json::json!({ "ok": true, "inbox": { "itemId": "inbox-v1:q", "status": "open" } }),
        ));
        let (code, out, _) = run(
            &["ask", "Ship it?", "--option", "yes", "--no-wait"],
            Some("pane-1"),
            &daemon,
        )
        .await;
        assert_eq!(code, 0);
        assert_eq!(out, b"inbox-v1:q\n");
        let (payload, hold) = daemon.holds.lock().unwrap()[0].clone();
        assert_eq!(payload.options, vec!["yes".to_string()]);
        assert!(!hold.blocking && hold.secret_request.is_none());
    }

    #[tokio::test]
    async fn a_waited_question_prints_the_answer() {
        let daemon = MockDaemon::new(Behaviour::Reply(
            serde_json::json!({ "ok": true, "inbox": { "itemId": "i", "status": "answered", "answer": "yes" } }),
        ));
        let (code, out, _) = run(&["ask", "Ship it?"], Some("pane-1"), &daemon).await;
        assert_eq!((code, out.as_slice()), (0, b"yes\n".as_slice()));
        assert!(daemon.holds.lock().unwrap()[0].1.blocking);
    }
}
