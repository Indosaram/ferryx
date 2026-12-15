//! `ferryx-cli mail ...`: the agent command set for the owner's mail, and the one-time Maho
//! Mail import.
//!
//! Every read goes through the daemon's agent-facing methods (`AgentListInbox`,
//! `AgentSearchEmails`, `AgentGetEmail`), which skip accounts the owner keeps from the
//! assistant (`mail.ai_excluded_accounts`). The only send is `AgentSendEmail`: it is always
//! queued behind the undo window (default 30 s, at least 10 s) and can be cancelled with
//! `mail cancel <id>` or from the mail app until it goes out.
//!
//! Success prints one JSON value on stdout and exits 0. A failure prints one JSON object
//! `{"ok":false,"code","message","details"}` on stderr and exits with a distinct code
//! ([`EXIT_INVALID`], [`EXIT_NOT_FOUND`], [`EXIT_REFUSED`], [`EXIT_OTHER`]).

use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::daemon::protocol::{DaemonRequest, DaemonResponse};

pub const MAIL_USAGE: &str = "usage: ferryx-cli mail list [--limit <n>] [--offset <n>]\n       ferryx-cli mail search <query> [--account <id>] [--limit <n>]\n       ferryx-cli mail read <email-id>\n       ferryx-cli mail send --account <id> --to <addr>[,<addr>...] --subject <text> (--body <text> | --body-file <path|->) [--cc <addr,...>] [--bcc <addr,...>] [--in-reply-to <message-id>] [--delay <seconds>]\n       ferryx-cli mail queue\n       ferryx-cli mail cancel <queued-send-id>\n       ferryx-cli mail import-maho [--from <app.mahomail.mail dir>]";

pub const EXIT_OK: i32 = 0;
/// Usage error or a request the backend rejected as invalid; nothing was sent.
pub const EXIT_INVALID: i32 = 2;
/// No daemon, no such message, or a Maho store that is not there.
pub const EXIT_NOT_FOUND: i32 = 3;
/// Refused: the owner keeps the account from the assistant, the method is the Ferryx app's
/// alone, a needed tool is missing, or the mail store is not open.
pub const EXIT_REFUSED: i32 = 4;
/// Anything else (backend failure, timeout, internal).
pub const EXIT_OTHER: i32 = 5;

/// One structured failure: `{code, message, details}`.
#[derive(Debug, Clone, PartialEq)]
pub struct MailCliError {
    pub code: String,
    pub message: String,
    pub details: Option<Value>,
}

impl MailCliError {
    fn new(code: &str, message: impl Into<String>) -> Self {
        Self {
            code: code.to_string(),
            message: message.into(),
            details: None,
        }
    }

    fn with_details(mut self, details: Value) -> Self {
        self.details = Some(details);
        self
    }

    fn usage(message: impl Into<String>) -> Self {
        Self::new("INVALID_REQUEST", message).with_details(json!({ "usage": MAIL_USAGE }))
    }

    pub fn to_json(&self) -> Value {
        json!({
            "ok": false,
            "code": self.code,
            "message": self.message,
            "details": self.details.clone().unwrap_or(Value::Null),
        })
    }

    pub fn exit_code(&self) -> i32 {
        exit_code_for(&self.code)
    }
}

/// The exit code for a structured error code.
pub fn exit_code_for(code: &str) -> i32 {
    match code {
        "INVALID_REQUEST" | "MAIL_INVALID_ARGUMENT" | "MAIL_UNKNOWN_METHOD" | "PARSE_ERROR" => {
            EXIT_INVALID
        }
        "NOT_FOUND" | "HOST_UNAVAILABLE" => EXIT_NOT_FOUND,
        "ASSISTANT_EXCLUDED"
        | "MAIL_OWNER_ONLY"
        | "MAIL_LOCAL_ONLY"
        | "MAIL_REJECTED"
        | "UNSUPPORTED"
        | "UNAUTHORIZED"
        | "FORBIDDEN"
        | "DAEMON_UPGRADE_REQUIRED" => EXIT_REFUSED,
        _ => EXIT_OTHER,
    }
}

/// How to install the `sqlcipher` command-line tool on this OS.
pub fn sqlcipher_install_hint() -> &'static str {
    if cfg!(target_os = "macos") {
        "brew install sqlcipher"
    } else if cfg!(target_os = "windows") {
        "install the sqlcipher command-line tool and put it on PATH (for example `vcpkg install sqlcipher[tool]`, or `pacman -S mingw-w64-ucrt-x86_64-sqlcipher` in MSYS2)"
    } else {
        "install the sqlcipher package (`sudo apt install sqlcipher`, `sudo dnf install sqlcipher` or `sudo pacman -S sqlcipher`)"
    }
}

/// Maho Mail's data directory on this machine.
fn default_maho_dir() -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        std::env::var_os("HOME")
            .map(|home| PathBuf::from(home).join("Library/Application Support/app.mahomail.mail"))
    }
    #[cfg(target_os = "windows")]
    {
        std::env::var_os("APPDATA").map(|dir| PathBuf::from(dir).join("app.mahomail.mail"))
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share"))
            })
            .map(|dir| dir.join("app.mahomail.mail"))
    }
}

/// Decrypts `maho_mail.db` with its SQLCipher key into a fresh plain copy in a private directory.
fn export_plain_copy(maho_dir: &Path) -> Result<PathBuf, MailCliError> {
    let db = maho_dir.join("maho_mail.db");
    let key_path = maho_dir.join("maho_mail.db.key");
    let key = std::fs::read_to_string(&key_path).map_err(|error| {
        MailCliError::new("NOT_FOUND", format!("maho_mail.db.key: {error}"))
            .with_details(json!({ "path": key_path.display().to_string() }))
    })?;
    let key = key.trim();
    if !key.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(
            MailCliError::new("INVALID_REQUEST", "maho_mail.db.key is not a hex key")
                .with_details(json!({ "path": key_path.display().to_string() })),
        );
    }
    let staging = tempfile::Builder::new()
        .prefix("ferryx-maho-import-")
        .tempdir()
        .map_err(|error| MailCliError::new("INTERNAL", error.to_string()))?
        .keep();
    let plain = staging.join("plain.db");
    // Maho keyed the database with the hex string as a passphrase. The key travels on stdin, never argv.
    let script = format!(
        "PRAGMA key = '{key}';\nATTACH DATABASE '{}' AS plaintext KEY '';\nSELECT sqlcipher_export('plaintext');\nDETACH DATABASE plaintext;\n",
        plain.display().to_string().replace('\'', "''"),
    );
    let run = || {
        let mut child = std::process::Command::new("sqlcipher")
            .arg(&db)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .spawn()?;
        use std::io::Write;
        child
            .stdin
            .take()
            .expect("piped stdin")
            .write_all(script.as_bytes())?;
        child.wait_with_output()
    };
    let outcome = match run() {
        Ok(output) if output.status.success() && plain.exists() => return Ok(plain),
        Ok(output) => MailCliError::new("INVALID_REQUEST", "maho_mail.db did not open with its key").with_details(json!({
            "path": db.display().to_string(),
            "stderr": String::from_utf8_lossy(&output.stderr).trim(),
            "exitStatus": output.status.code(),
        })),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => MailCliError::new(
            "UNSUPPORTED",
            format!("the sqlcipher command-line tool is not installed: {}", sqlcipher_install_hint()),
        )
        .with_details(json!({ "missing": "sqlcipher", "os": std::env::consts::OS, "hint": sqlcipher_install_hint() })),
        Err(error) => MailCliError::new("INTERNAL", error.to_string()),
    };
    let _ = std::fs::remove_dir_all(&staging);
    Err(outcome)
}

/// Sends one request to the local daemon on a private runtime.
fn daemon_call(request: DaemonRequest) -> Result<Value, MailCliError> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| MailCliError::new("INTERNAL", error.to_string()))?;
    let reply = runtime.block_on(crate::daemon::DaemonClient::new().send_request(request));
    match reply {
        Ok(DaemonResponse::MailOk { value }) => Ok(value),
        Ok(DaemonResponse::Error {
            message,
            code,
            details,
        }) => Err(MailCliError {
            code: code.unwrap_or_else(|| "INTERNAL".to_string()),
            message,
            details,
        }),
        Ok(other) => Err(MailCliError::new("INTERNAL", "unexpected daemon response")
            .with_details(json!({ "response": format!("{other:?}") }))),
        Err(error) => Err(MailCliError {
            code: error.code.to_string(),
            message: error.message,
            details: error.details,
        }),
    }
}

fn mail_call(method: &str, args: Value) -> Result<Value, MailCliError> {
    daemon_call(DaemonRequest::Mail {
        method: method.to_string(),
        args,
    })
}

fn run_import(maho_dir: &Path) -> Result<Value, MailCliError> {
    let legacy_key = std::fs::read(maho_dir.join(".encryption_key")).map_err(|error| {
        MailCliError::new("NOT_FOUND", format!(".encryption_key: {error}"))
            .with_details(json!({ "path": maho_dir.join(".encryption_key").display().to_string() }))
    })?;
    let plain = export_plain_copy(maho_dir)?;
    let staging = plain.parent().map(Path::to_path_buf);
    let reply = daemon_call(DaemonRequest::MailImportLegacy {
        plain_copy: plain.clone(),
        legacy_key,
    });
    // The daemon removes the copy; this removes the private directory around it either way.
    if let Some(dir) = staging {
        let _ = std::fs::remove_dir_all(dir);
    }
    reply.map(|value| json!({ "ok": true, "imported": value }))
}

/// Takes `--name <value>` out of `args`.
fn take_flag(args: &mut Vec<String>, name: &str) -> Result<Option<String>, MailCliError> {
    let Some(index) = args.iter().position(|arg| arg == name) else {
        return Ok(None);
    };
    if index + 1 >= args.len() {
        return Err(MailCliError::usage(format!("{name} needs a value")));
    }
    let value = args.remove(index + 1);
    args.remove(index);
    Ok(Some(value))
}

fn take_number(args: &mut Vec<String>, name: &str) -> Result<Option<i64>, MailCliError> {
    take_flag(args, name)?
        .map(|value| {
            value
                .parse::<i64>()
                .ok()
                .filter(|n| *n >= 0)
                .ok_or_else(|| {
                    MailCliError::usage(format!("{name} must be a non-negative integer"))
                })
        })
        .transpose()
}

fn addresses(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|a| !a.is_empty())
        .map(str::to_owned)
        .collect()
}

fn no_leftovers(args: &[String]) -> Result<(), MailCliError> {
    match args.first() {
        None => Ok(()),
        Some(extra) => Err(MailCliError::usage(format!(
            "unexpected argument `{extra}`"
        ))),
    }
}

/// A parsed `ferryx-cli mail` command.
#[derive(Debug, Clone, PartialEq)]
pub enum MailCommand {
    List {
        limit: i64,
        offset: i64,
    },
    Search {
        query: String,
        account: Option<String>,
        limit: i64,
    },
    Read {
        email_id: String,
    },
    Send {
        request: Value,
    },
    Queue,
    Cancel {
        id: String,
    },
    ImportMaho {
        from: Option<PathBuf>,
    },
}

/// Parses `args` (the full argv). `read_body_file` reads `--body-file` (`-` is stdin).
pub fn parse_mail_cli(
    args: &[String],
    read_body_file: impl FnOnce(&str) -> std::io::Result<String>,
) -> Result<MailCommand, MailCliError> {
    let mut rest: Vec<String> = args.iter().skip(2).cloned().collect();
    if rest.is_empty() {
        return Err(MailCliError::usage("missing mail command"));
    }
    let verb = rest.remove(0);
    match verb.as_str() {
        "list" => {
            let limit = take_number(&mut rest, "--limit")?.unwrap_or(50);
            let offset = take_number(&mut rest, "--offset")?.unwrap_or(0);
            no_leftovers(&rest)?;
            Ok(MailCommand::List {
                limit: limit.clamp(1, 200),
                offset,
            })
        }
        "search" => {
            let account = take_flag(&mut rest, "--account")?;
            let limit = take_number(&mut rest, "--limit")?
                .unwrap_or(20)
                .clamp(1, 200);
            if rest.is_empty() {
                return Err(MailCliError::usage("search needs a query"));
            }
            Ok(MailCommand::Search {
                query: rest.join(" "),
                account,
                limit,
            })
        }
        "read" => {
            if rest.len() != 1 || rest[0].starts_with('-') {
                return Err(MailCliError::usage("read needs exactly one email id"));
            }
            Ok(MailCommand::Read {
                email_id: rest.remove(0),
            })
        }
        "send" => {
            let account = take_flag(&mut rest, "--account")?
                .ok_or_else(|| MailCliError::usage("send needs --account"))?;
            let to = addresses(
                &take_flag(&mut rest, "--to")?
                    .ok_or_else(|| MailCliError::usage("send needs --to"))?,
            );
            if to.is_empty() {
                return Err(MailCliError::usage("--to names no address"));
            }
            let subject = take_flag(&mut rest, "--subject")?
                .ok_or_else(|| MailCliError::usage("send needs --subject"))?;
            let cc = take_flag(&mut rest, "--cc")?
                .map(|raw| addresses(&raw))
                .filter(|list| !list.is_empty());
            let bcc = take_flag(&mut rest, "--bcc")?
                .map(|raw| addresses(&raw))
                .filter(|list| !list.is_empty());
            let in_reply_to = take_flag(&mut rest, "--in-reply-to")?;
            let delay = take_number(&mut rest, "--delay")?;
            let body = match (
                take_flag(&mut rest, "--body")?,
                take_flag(&mut rest, "--body-file")?,
            ) {
                (Some(_), Some(_)) => {
                    return Err(MailCliError::usage("give --body or --body-file, not both"))
                }
                (Some(body), None) => body,
                (None, Some(path)) => read_body_file(&path).map_err(|error| {
                    MailCliError::new("INVALID_REQUEST", format!("--body-file {path}: {error}"))
                        .with_details(json!({ "path": path }))
                })?,
                (None, None) => {
                    return Err(MailCliError::usage("send needs --body or --body-file"))
                }
            };
            no_leftovers(&rest)?;
            let mut request = json!({
                "account_id": account,
                "to": to,
                "cc": cc,
                "bcc": bcc,
                "subject": subject,
                "body_text": body,
                "body_html": Value::Null,
                "read_receipt": Value::Null,
                "attachments": Value::Null,
                "in_reply_to": in_reply_to,
                "references": in_reply_to,
            });
            // The backend only lets an override lengthen the configured undo window.
            if let Some(delay) = delay {
                request["agent_send_delay_seconds"] = json!(delay);
            }
            Ok(MailCommand::Send { request })
        }
        "queue" => {
            no_leftovers(&rest)?;
            Ok(MailCommand::Queue)
        }
        "cancel" => {
            if rest.len() != 1 || rest[0].starts_with('-') {
                return Err(MailCliError::usage(
                    "cancel needs exactly one queued send id",
                ));
            }
            Ok(MailCommand::Cancel { id: rest.remove(0) })
        }
        "import-maho" => {
            let from = take_flag(&mut rest, "--from")?.map(PathBuf::from);
            no_leftovers(&rest)?;
            Ok(MailCommand::ImportMaho { from })
        }
        other => Err(MailCliError::usage(format!(
            "unknown mail command `{other}`"
        ))),
    }
}

fn read_body_file(path: &str) -> std::io::Result<String> {
    if path == "-" {
        let mut body = String::new();
        std::io::Read::read_to_string(&mut std::io::stdin(), &mut body)?;
        Ok(body)
    } else {
        std::fs::read_to_string(path)
    }
}

/// `CallBackend` carries its command name and a JSON body string.
fn backend(command: &str, body: &Value) -> Result<Value, MailCliError> {
    mail_call("CallBackend", json!([command, body.to_string()]))
}

fn run(command: MailCommand) -> Result<Value, MailCliError> {
    match command {
        MailCommand::List { limit, offset } => mail_call("AgentListInbox", json!([limit, offset])),
        MailCommand::Search {
            query,
            account,
            limit,
        } => {
            let params =
                json!({ "query": query, "account_id": account, "limit": limit, "offset": 0 });
            mail_call("AgentSearchEmails", json!([params.to_string()]))
        }
        MailCommand::Read { email_id } => mail_call("AgentGetEmail", json!([email_id])),
        MailCommand::Send { request } => backend("AgentSendEmail", &request),
        MailCommand::Queue => backend("ListAgentSendQueue", &json!({})),
        MailCommand::Cancel { id } => backend("CancelAgentSend", &json!({ "id": id })),
        MailCommand::ImportMaho { from } => {
            let dir = from.or_else(default_maho_dir).ok_or_else(|| {
                MailCliError::usage("no Maho Mail directory on this machine; pass --from <dir>")
            })?;
            run_import(&dir)
        }
    }
}

/// Runs `ferryx-cli mail ...`: prints one JSON value and returns the exit code.
pub fn run_mail_cli(args: &[String]) -> i32 {
    match parse_mail_cli(args, read_body_file).and_then(run) {
        Ok(value) => {
            println!("{value}");
            EXIT_OK
        }
        Err(error) => {
            eprintln!("{}", error.to_json());
            error.exit_code()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(words: &[&str]) -> Vec<String> {
        words.iter().map(|word| (*word).to_owned()).collect()
    }

    fn parse(words: &[&str]) -> Result<MailCommand, MailCliError> {
        parse_mail_cli(&argv(words), |path| Ok(format!("body from {path}")))
    }

    #[test]
    fn reads_parse_with_defaults_and_bounds() {
        assert_eq!(
            parse(&["ferryx-cli", "mail", "list"]).unwrap(),
            MailCommand::List {
                limit: 50,
                offset: 0
            }
        );
        assert_eq!(
            parse(&[
                "ferryx-cli",
                "mail",
                "list",
                "--limit",
                "9999",
                "--offset",
                "5"
            ])
            .unwrap(),
            MailCommand::List {
                limit: 200,
                offset: 5
            }
        );
        assert_eq!(
            parse(&[
                "ferryx-cli",
                "mail",
                "search",
                "from:bob",
                "invoice",
                "--account",
                "a1"
            ])
            .unwrap(),
            MailCommand::Search {
                query: "from:bob invoice".into(),
                account: Some("a1".into()),
                limit: 20
            }
        );
        assert_eq!(
            parse(&["ferryx-cli", "mail", "read", "e1"]).unwrap(),
            MailCommand::Read {
                email_id: "e1".into()
            }
        );
    }

    #[test]
    fn send_builds_an_agent_request_and_never_shortens_the_window() {
        let MailCommand::Send { request } = parse(&[
            "ferryx-cli",
            "mail",
            "send",
            "--account",
            "a1",
            "--to",
            "x@example.com, y@example.com",
            "--subject",
            "Hi",
            "--body-file",
            "-",
            "--delay",
            "60",
        ])
        .unwrap() else {
            panic!("not a send");
        };
        assert_eq!(request["account_id"], "a1");
        assert_eq!(request["to"], json!(["x@example.com", "y@example.com"]));
        assert_eq!(request["body_text"], "body from -");
        assert_eq!(request["agent_send_delay_seconds"], 60);
        assert!(request["cc"].is_null());
    }

    #[test]
    fn usage_errors_are_structured_and_exit_2() {
        let cases: [&[&str]; 7] = [
            &["ferryx-cli", "mail"],
            &["ferryx-cli", "mail", "nope"],
            &["ferryx-cli", "mail", "read"],
            &["ferryx-cli", "mail", "search"],
            &["ferryx-cli", "mail", "list", "--limit", "-1"],
            &[
                "ferryx-cli",
                "mail",
                "send",
                "--account",
                "a1",
                "--to",
                "x@y",
                "--subject",
                "s",
            ],
            &[
                "ferryx-cli",
                "mail",
                "send",
                "--account",
                "a1",
                "--to",
                "x@y",
                "--subject",
                "s",
                "--body",
                "b",
                "--body-file",
                "f",
            ],
        ];
        for words in cases {
            let error = parse(words).unwrap_err();
            assert_eq!(error.code, "INVALID_REQUEST", "{words:?}");
            assert_eq!(error.exit_code(), EXIT_INVALID);
            let wire = error.to_json();
            assert_eq!(wire["ok"], false);
            assert!(wire["details"]["usage"].is_string(), "{wire}");
        }
    }

    #[test]
    fn error_codes_map_to_distinct_exit_codes() {
        assert_eq!(exit_code_for("MAIL_INVALID_ARGUMENT"), EXIT_INVALID);
        assert_eq!(exit_code_for("NOT_FOUND"), EXIT_NOT_FOUND);
        assert_eq!(exit_code_for("HOST_UNAVAILABLE"), EXIT_NOT_FOUND);
        assert_eq!(exit_code_for("ASSISTANT_EXCLUDED"), EXIT_REFUSED);
        assert_eq!(exit_code_for("MAIL_OWNER_ONLY"), EXIT_REFUSED);
        assert_eq!(exit_code_for("UNSUPPORTED"), EXIT_REFUSED);
        assert_eq!(exit_code_for("MAIL_FAILED"), EXIT_OTHER);
        let codes = [
            EXIT_OK,
            EXIT_INVALID,
            EXIT_NOT_FOUND,
            EXIT_REFUSED,
            EXIT_OTHER,
        ];
        assert!(codes.windows(2).all(|pair| pair[0] < pair[1]));
    }

    #[test]
    fn the_sqlcipher_hint_names_this_os() {
        let hint = sqlcipher_install_hint();
        if cfg!(target_os = "macos") {
            assert!(hint.contains("brew"));
        } else {
            assert!(!hint.contains("brew"), "{hint}");
        }
    }
}
