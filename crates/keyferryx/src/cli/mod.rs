//! clap CLI and broker client dispatch.
//!
//! Owner commands go only to the owner socket and agent commands only to the
//! agent socket. Presence is always enforced by the broker, never by this
//! process. Runtime commands (`daemon`, `presence-helper`) are local entry
//! points owned by the `keyferryx` binary.

mod model;
mod owner;
mod runtime;
mod transport;

pub use model::*;
#[cfg(unix)]
pub use transport::socket_path;
pub use transport::{broker_error, ClientTransport, SocketTransport};

use std::env;
use std::ffi::{OsStr, OsString};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::OnceLock;

use clap::Parser as _;
use serde::Deserialize;
use serde_json::{json, Value};

use self::runtime::{presence_helper, DaemonRuntime, NativeDaemon};

/// Which broker surface a command is allowed to use.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Surface {
    Owner,
    Agent,
}

/// One parsed newline-delimited broker reply.
#[derive(Clone, Debug, Deserialize)]
struct Reply {
    result: Option<Value>,
    error: Option<ReplyError>,
}

#[derive(Clone, Debug, Deserialize)]
struct ReplyError {
    code: String,
    message: String,
}

/// Stable CLI failures mapped to documented exit statuses.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("usage: {0}")]
    Usage(String),
    #[error("denied: {0}")]
    Denied(String),
    #[error("keystore or presence unavailable: {0}")]
    Unavailable(String),
    #[error("broker unavailable: {0}")]
    BrokerUnavailable(String),
    #[error("broker failed: {0}")]
    Broker(String),
    #[error("input failed: {0}")]
    Input(String),
}

impl Error {
    /// Maps a stable wire error code to a CLI exit status.
    #[must_use]
    pub fn from_code(code: &str, message: &str) -> Self {
        match code {
            "DENIED" | "REJECTED" | "PRESENCE_DENIED" | "PRESENCE_TIMEOUT" => {
                Self::Denied(message.to_owned())
            }
            "PRESENCE_UNAVAILABLE" | "PRESENCE_FAILED" | "IDENTITY_FAILED" => {
                Self::Unavailable(message.to_owned())
            }
            "BROKER_BUSY" | "BROKER_STOPPED" | "TRANSPORT_FAILED" | "UNAUTHENTICATED" => {
                Self::BrokerUnavailable(message.to_owned())
            }
            "BROKER_ERROR" | "BAD_REQUEST" if is_denial_message(message) => {
                Self::Denied(message.to_owned())
            }
            "BROKER_ERROR" | "BAD_REQUEST" if is_unavailable_message(message) => {
                Self::Unavailable(message.to_owned())
            }
            "BAD_REQUEST" | "INVALID_ARGS" | "INVALID_REQUEST" => Self::Usage(message.to_owned()),
            _ => Self::Broker(format!("{code}: {message}")),
        }
    }

    /// Documented process exit status for this failure.
    #[must_use]
    pub fn exit_code(&self) -> ExitCode {
        match self {
            Self::Usage(_) => ExitCode::from(2),
            Self::Denied(_) => ExitCode::from(3),
            Self::Unavailable(_) => ExitCode::from(4),
            Self::BrokerUnavailable(_) => ExitCode::from(5),
            Self::Broker(_) | Self::Input(_) => ExitCode::from(4),
        }
    }
}

impl From<serde_json::Error> for Error {
    fn from(error: serde_json::Error) -> Self {
        Self::Broker(error.to_string())
    }
}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        Self::BrokerUnavailable(error.to_string())
    }
}

/// Runs one CLI invocation against the supplied transport.
///
/// # Errors
/// All failures are printed and converted to documented exit statuses by
/// [`run`]; this function exists for hosts that want the typed error.
pub async fn execute(
    args: &[OsString],
    transport: &dyn ClientTransport,
    daemon: &dyn DaemonRuntime,
) -> Result<(), Error> {
    let args = normalize_args(args);
    let cli = Cli::parse_from(
        std::iter::once(OsStr::new("keyferryx")).chain(args.iter().map(OsString::as_os_str)),
    );
    let json = cli.json;
    match cli.command {
        Command::Daemon(options) => daemon.run(options.home).await,
        Command::PresenceHelper(options) => match presence_helper(&options) {
            ExitCode::SUCCESS => Ok(()),
            _ => Err(Error::Unavailable("presence helper failed".into())),
        },
        Command::Mcp => Err(Error::Broker(
            "mcp must be started through the daemon runtime".into(),
        )),
        command => {
            let surface = command_surface(&command);
            let result = dispatch(&command, surface, transport).await?;
            print_result(&result, json)
        }
    }
}

/// Parses, runs, and maps failures to the CLI's documented exit codes.
pub async fn run_with(
    args: &[OsString],
    transport: &dyn ClientTransport,
    daemon: &dyn DaemonRuntime,
    home: Option<&Path>,
) -> ExitCode {
    if let Some(home) = home {
        let _ = HOME_OVERRIDE.set(home.to_path_buf());
    }
    match execute(args, transport, daemon).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("keyferryx: {error}");
            error.exit_code()
        }
    }
}

/// Runs the CLI against the real socket transport and daemon runtime.
pub async fn run(args: &[OsString], transport: &dyn ClientTransport) -> ExitCode {
    let home = Cli::try_parse_from(
        std::iter::once(OsStr::new("keyferryx"))
            .chain(normalize_args(args).iter().map(OsString::as_os_str)),
    )
    .ok()
    .and_then(|cli| cli.home);
    run_with(args, transport, &NativeDaemon, home.as_deref()).await
}

/// Resolves the broker home from flags or the environment.
pub fn home() -> Result<PathBuf, Error> {
    if let Some(path) = HOME_OVERRIDE.get() {
        return Ok(path.clone());
    }
    if let Some(value) = env::var_os("KEYFERRYX_HOME") {
        return Ok(PathBuf::from(value));
    }
    env::var_os("HOME")
        .map(|value| {
            PathBuf::from(value)
                .join(".local/share/keyferryx")
                .join("home")
        })
        .ok_or_else(|| Error::Usage("provide --home or KEYFERRYX_HOME".into()))
}

fn command_surface(command: &Command) -> Surface {
    match command {
        Command::Whoami
        | Command::Request(_)
        | Command::Exec(_)
        | Command::Http(_)
        | Command::Fill(_)
        | Command::Need(_)
        | Command::Leases(_)
        | Command::Register(_) => Surface::Agent,
        Command::List(args) if args.agent => Surface::Agent,
        _ => Surface::Owner,
    }
}

pub(crate) fn capability() -> Option<String> {
    env::var("KEYFERRYX_SESSION_TOKEN")
        .ok()
        .filter(|value| !value.is_empty())
        .or_else(|| {
            env::var("KEYFERRYX_AGENT_CAPABILITY")
                .ok()
                .filter(|value| !value.is_empty())
        })
}

async fn dispatch(
    command: &Command,
    surface: Surface,
    transport: &dyn ClientTransport,
) -> Result<Value, Error> {
    match command {
        Command::Init => owner::init(transport).await,
        Command::Schema => Ok(json!({
            "version": "v1",
            "item_kinds": ["login", "api_key", "note", "ssh_key"],
            "purposes": ["browser:<origin>", "ssh:<host>"],
        })),
        Command::Add(args) => owner::add(transport, args).await,
        Command::List(_) => list(transport, surface).await,
        Command::Edit(args) => owner::edit(transport, args).await,
        Command::Rm(args) => owner::rm(transport, &args.id).await,
        Command::Reveal(args) => owner::reveal(transport, &args.id).await,
        Command::Approvals(args) => owner::approvals(transport, args).await,
        Command::Approve(args) => owner::approve(transport, args).await,
        Command::Reject(args) => owner::reject(transport, &args.id).await,
        Command::Policy { command } => owner::policy(transport, command).await,
        Command::Revoke(args) => owner::revoke(transport, args).await,
        Command::Audit { command } => owner::audit(transport, command).await,
        Command::Grant { command } => owner::grant(transport, command).await,
        Command::Provider { command } => owner::provider(transport, command).await,
        Command::Set(args) => owner::set(transport, args).await,
        Command::Devices => owner::devices(transport).await,
        Command::Import { command } => owner::import(transport, command).await,
        Command::Whoami => {
            let mut params = json!({});
            if let Some(token) = capability() {
                params["capability"] = json!(token);
            }
            let reply = transport.call(Surface::Agent, "hello", params).await?;
            Ok(
                json!({ "principal": reply.get("principal").cloned().unwrap_or(json!("anonymous")) }),
            )
        }
        Command::Request(args) => {
            let purpose = parse_purpose(&args.purpose)?;
            let mut params = json!({
                "item": args.item,
                "purpose": purpose,
                "reason": args.reason,
            });
            if let Some(token) = capability() {
                params["capability"] = json!(token);
            }
            transport
                .call(Surface::Agent, "request_lease", params)
                .await
        }
        Command::Exec(args) if args.lease.is_none() => {
            transport
                .call(
                    Surface::Agent,
                    "use.run",
                    json!({
                        "item": args.item,
                        "program": args.program,
                        "args": args.argv,
                        "env": args.env,
                        "cwd": args.cwd,
                        "reason": args.reason,
                    }),
                )
                .await
        }
        Command::Fill(args) => {
            transport
                .call(
                    Surface::Agent,
                    "use.fill",
                    json!({ "item": args.item, "tab": args.tab, "reason": args.reason }),
                )
                .await
        }
        Command::Need(args) => {
            transport
                .call(
                    Surface::Agent,
                    "need",
                    json!({
                        "title": args.title,
                        "item_kind": args.kind,
                        "reason": args.reason,
                        "hosts": args.hosts,
                        "header": args.header,
                        "prefix": args.prefix,
                        "origin": args.origin,
                    }),
                )
                .await
        }
        Command::Exec(args) => {
            let mut params = json!({
                "lease_token": args.lease,
                "item": args.item,
                "env_name": args.env,
                "program": args.program,
                "argv": args.argv,
            });
            if let Some(token) = capability() {
                params["capability"] = json!(token);
            }
            transport.call(Surface::Agent, "exec", params).await
        }
        Command::Http(args) => {
            let mut headers = serde_json::Map::new();
            for header in &args.headers {
                let (name, value) = header.split_once(':').ok_or_else(|| {
                    Error::Usage(format!("header must be NAME:VALUE, got {header}"))
                })?;
                headers.insert(name.trim().to_owned(), json!(value.trim()));
            }
            if args.lease.is_none() {
                return transport
                    .call(
                        Surface::Agent,
                        "use.http",
                        json!({
                            "item": args.item,
                            "method": args.method,
                            "url": args.url,
                            "headers": Value::Object(headers),
                            "body": args.body,
                            "reason": args.reason,
                        }),
                    )
                    .await;
            }
            let mut params = json!({
                "lease_token": args.lease,
                "item": args.item,
                "method": args.method,
                "url": args.url,
                "headers": Value::Object(headers),
                "body": args.body,
            });
            if let Some(token) = capability() {
                params["capability"] = json!(token);
            }
            transport.call(Surface::Agent, "http_request", params).await
        }
        Command::Leases(args) => {
            let mut params = json!({});
            if let Some(id) = &args.lease_id {
                params["lease_id"] = json!(id);
            }
            transport.call(Surface::Agent, "lease_status", params).await
        }
        Command::Register(args) => {
            transport
                .call(
                    Surface::Agent,
                    "agent.register",
                    json!({ "name": args.name }),
                )
                .await
        }
        Command::Daemon(_) | Command::PresenceHelper(_) | Command::Mcp => Err(Error::Usage(
            "runtime command reached client dispatch".into(),
        )),
    }
}

async fn list(transport: &dyn ClientTransport, surface: Surface) -> Result<Value, Error> {
    if surface == Surface::Agent {
        return transport.call(surface, "list_items", json!({})).await;
    }
    match transport.call(surface, "owner_items_list", json!({})).await {
        Ok(value) => Ok(value),
        Err(error) if is_missing_owner_method(&error) => {
            let items = transport
                .call(Surface::Agent, "list_items", json!({}))
                .await?;
            Ok(json!({ "items": items }))
        }
        Err(error) => Err(error),
    }
}

fn is_missing_owner_method(error: &Error) -> bool {
    match error {
        Error::Broker(message) | Error::Usage(message) => {
            message.contains("method is not available") || message.contains("METHOD_NOT_AVAILABLE")
        }
        _ => false,
    }
}

fn is_denial_message(message: &str) -> bool {
    let text = message.to_ascii_lowercase();
    text.contains("denied")
        || text.contains("rejected")
        || text.contains("presence timeout")
        || text.contains("deny me")
}

fn is_unavailable_message(message: &str) -> bool {
    let text = message.to_ascii_lowercase();
    text.contains("unavailable") || text.contains("identity failure")
}

fn normalize_args(args: &[OsString]) -> Vec<OsString> {
    let mut normalized = Vec::with_capacity(args.len());
    let mut index = 0;
    while index < args.len() {
        if args[index] == OsStr::new("daemon")
            && index + 2 < args.len()
            && args[index + 1] == OsStr::new("--home")
        {
            let value = args[index + 2].clone();
            normalized.push(OsString::from("--home"));
            normalized.push(value);
            normalized.push(OsString::from("daemon"));
            index += 3;
            continue;
        }
        normalized.push(args[index].clone());
        index += 1;
    }
    normalized
}

fn parse_purpose(text: &str) -> Result<Value, Error> {
    let (kind, value) = text.split_once(':').unwrap_or((text, ""));
    let purpose = match kind {
        "browser" => json!({ "kind": "browser_fill", "origin": value }),
        "ssh" => json!({ "kind": "ssh_askpass", "host": value }),
        _ => return Err(Error::Usage(format!("unknown purpose {text}"))),
    };
    Ok(purpose)
}

fn print_result(result: &Value, json: bool) -> Result<(), Error> {
    let mut out = io::stdout().lock();
    if json {
        serde_json::to_writer(&mut out, result)?;
    } else {
        match result {
            Value::Array(items) => {
                for item in items {
                    writeln!(out, "{}", render_scalar(item))?;
                }
            }
            Value::Object(fields) => {
                for (key, value) in fields {
                    writeln!(out, "{key}: {}", render_scalar(value))?;
                }
            }
            value => writeln!(out, "{}", render_scalar(value))?,
        }
    }
    writeln!(out)?;
    Ok(())
}

fn render_scalar(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Null => String::new(),
        value => value.to_string(),
    }
}

/// Reads a secret from stdin or a hidden TTY prompt. Never reads argv.
pub fn read_secret(stdin: bool) -> Result<String, Error> {
    let mut secret = String::new();
    if stdin {
        io::stdin()
            .read_line(&mut secret)
            .map_err(|error| Error::Input(error.to_string()))?;
    } else {
        secret = rpassword::prompt_password("Secret: ")
            .map_err(|error| Error::Input(error.to_string()))?;
    }
    let secret = secret.trim_end_matches(['\n', '\r']).to_owned();
    if secret.is_empty() {
        return Err(Error::Input("secret must not be empty".into()));
    }
    Ok(secret)
}

/// Converts an OS-argument slice to the borrowed form clap expects.
#[must_use]
pub fn os_args(args: &[OsString]) -> Vec<&OsStr> {
    args.iter().map(OsString::as_os_str).collect()
}

static HOME_OVERRIDE: OnceLock<PathBuf> = OnceLock::new();
