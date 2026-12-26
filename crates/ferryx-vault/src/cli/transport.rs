//! Transports bridging `keyferryx::cli` and `keyferryx::mcp` to Ferryx's broker and daemon.
//!
//! Agent requests travel over the broker's agent socket (`KEYFERRYX_SOCKET` or the Ferryx daemon
//! runtime directory's `vault-agent.sock` / `vault-agent.port`). Owner requests travel only over
//! the Ferryx daemon's `VaultOwnerV1` IPC, where the broker enforces OS user presence.

use std::env;
use std::future::Future;
use std::io;
#[cfg(unix)]
use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::time::Duration;

use keyferryx::cli::{ClientTransport, Error as CliError, Surface};
use keyferryx::mcp::{McpAgentClient, REQUEST_TIMEOUT};
use keyferryx_core::service::{Envelope, Reply};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt as _, AsyncRead, AsyncWrite, AsyncWriteExt as _, BufReader};

#[cfg(unix)]
use crate::broker_host::VAULT_AGENT_SOCKET_FILE;
#[cfg(not(unix))]
use crate::broker_host::{VAULT_AGENT_PORT_FILE, VAULT_AGENT_TOKEN_FILE};
use ferryx_daemon_client::daemon::client::{ConnectOnlyLifecycle, DaemonClient};
use ferryx_daemon_client::daemon::protocol::{DaemonRequest, DaemonResponse};
use ferryx_foundation::runtime_paths::{get_runtime_dir, get_socket_path};

/// Resolved endpoints and session capability for one `ferryx-cli vault` invocation.
#[derive(Clone, Debug)]
pub struct VaultEndpoints {
    /// Agent socket path (Unix domain socket on Unix; loopback port file on non-Unix).
    pub agent_socket: PathBuf,
    /// Optional per-boot transport token for non-Unix loopback authentication.
    pub agent_token: Option<String>,
    /// Ferryx daemon control socket for presence-gated `VaultOwnerV1` requests.
    pub daemon_socket: PathBuf,
    /// Optional agent capability (`KEYFERRYX_SESSION_TOKEN` or `KEYFERRYX_AGENT_CAPABILITY`).
    pub capability: Option<String>,
}

impl VaultEndpoints {
    /// Resolves endpoints from environment overrides and the default Ferryx runtime directory.
    #[must_use]
    pub fn from_env() -> Self {
        let runtime = get_runtime_dir();
        let agent_socket = non_empty_env("KEYFERRYX_SOCKET")
            .map(PathBuf::from)
            .unwrap_or_else(|| default_agent_socket(&runtime));
        let agent_token = resolve_agent_token(&runtime);
        let daemon_socket = get_socket_path();
        let capability = non_empty_env("KEYFERRYX_SESSION_TOKEN")
            .or_else(|| non_empty_env("KEYFERRYX_AGENT_CAPABILITY"));
        Self {
            agent_socket,
            agent_token,
            daemon_socket,
            capability,
        }
    }
}

fn non_empty_env(name: &str) -> Option<String> {
    env::var(name).ok().filter(|value| !value.is_empty())
}

#[cfg(unix)]
fn default_agent_socket(runtime: &std::path::Path) -> PathBuf {
    runtime.join(VAULT_AGENT_SOCKET_FILE)
}

#[cfg(not(unix))]
fn default_agent_socket(runtime: &std::path::Path) -> PathBuf {
    runtime.join(VAULT_AGENT_PORT_FILE)
}

#[cfg(unix)]
fn resolve_agent_token(_runtime: &std::path::Path) -> Option<String> {
    non_empty_env("KEYFERRYX_AGENT_TRANSPORT_TOKEN")
}

#[cfg(not(unix))]
fn resolve_agent_token(runtime: &std::path::Path) -> Option<String> {
    non_empty_env("KEYFERRYX_AGENT_TRANSPORT_TOKEN").or_else(|| {
        std::fs::read_to_string(runtime.join(VAULT_AGENT_TOKEN_FILE))
            .ok()
            .map(|text| text.trim().to_owned())
            .filter(|text| !text.is_empty())
    })
}

/// A broker reply error that still carries its wire code before CLI exit-status mapping.
#[derive(Clone, Debug)]
struct AgentReplyError {
    code: String,
    message: String,
}

impl std::error::Error for AgentReplyError {}

impl std::fmt::Display for AgentReplyError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}: {}", self.code, self.message)
    }
}

/// Failure of one `VaultOwnerV1` round trip, before a caller maps it to its own error type.
#[derive(Clone, Debug)]
pub enum OwnerCallError {
    /// The daemon answered with a typed error (`code` is the stable wire code).
    Daemon { code: String, message: String },
    /// No running daemon accepted the request; nothing was sent to the broker.
    Unreachable(String),
    /// The daemon replied with neither `VaultOwnerV1Ok` nor an error.
    Unexpected(String),
}

impl From<OwnerCallError> for CliError {
    fn from(error: OwnerCallError) -> Self {
        match error {
            OwnerCallError::Daemon { code, message } => CliError::from_code(&code, &message),
            OwnerCallError::Unreachable(message) => CliError::BrokerUnavailable(message),
            OwnerCallError::Unexpected(reply) => {
                CliError::Broker(format!("unexpected daemon owner response: {reply}"))
            }
        }
    }
}

/// Sends one owner operation to the running Ferryx daemon's broker over `VaultOwnerV1`.
///
/// The only client of the owner surface: `ferryx-cli vault` and the GUI browser vault both call
/// it. It never starts a daemon, and presence is confirmed inside the broker, not here.
pub async fn call_owner(
    daemon_socket: &Path,
    method: &str,
    params: Value,
) -> Result<Value, OwnerCallError> {
    let client = DaemonClient::<ConnectOnlyLifecycle>::existing_only_at(
        daemon_socket.to_path_buf(),
        Duration::ZERO,
    );
    let op = json!({ "method": method, "params": params });
    match client
        .send_request_one_shot(DaemonRequest::VaultOwnerV1 { op })
        .await
    {
        Ok(DaemonResponse::VaultOwnerV1Ok { result }) => Ok(result),
        Ok(DaemonResponse::Error { message, code, .. }) => Err(OwnerCallError::Daemon {
            code: code.unwrap_or_else(|| "BROKER_ERROR".to_owned()),
            message,
        }),
        Ok(other) => Err(OwnerCallError::Unexpected(format!("{other:?}"))),
        Err(error) => Err(OwnerCallError::Unreachable(error.message)),
    }
}

/// `keyferryx::cli::ClientTransport` backed by Ferryx's agent socket and daemon owner IPC.
#[derive(Clone, Debug)]
pub struct FerryxVaultTransport {
    endpoints: VaultEndpoints,
}

impl FerryxVaultTransport {
    /// Builds a transport using environment and default Ferryx runtime paths.
    #[must_use]
    pub fn from_env() -> Self {
        Self::new(VaultEndpoints::from_env())
    }

    /// Builds a transport against explicit endpoints (used by tests and callers with overrides).
    #[must_use]
    pub const fn new(endpoints: VaultEndpoints) -> Self {
        Self { endpoints }
    }

    /// Queries `VaultStatusV1` directly from the running Ferryx daemon without spawning one.
    pub async fn query_daemon_status(&self) -> Result<Value, CliError> {
        let client = DaemonClient::<ConnectOnlyLifecycle>::existing_only_at(
            self.endpoints.daemon_socket.clone(),
            Duration::ZERO,
        );
        match client
            .send_request_one_shot(DaemonRequest::VaultStatusV1)
            .await
        {
            Ok(DaemonResponse::VaultStatusV1Ok { status }) => {
                serde_json::to_value(status).map_err(CliError::from)
            }
            Ok(DaemonResponse::Error { message, code, .. }) => Err(CliError::from_code(
                code.as_deref().unwrap_or("BROKER_ERROR"),
                &message,
            )),
            Ok(other) => Err(CliError::Broker(format!(
                "unexpected daemon status response: {other:?}"
            ))),
            Err(error) => Err(CliError::BrokerUnavailable(error.message)),
        }
    }
}

impl ClientTransport for FerryxVaultTransport {
    fn call<'a>(
        &'a self,
        surface: Surface,
        method: &'a str,
        params: Value,
    ) -> Pin<Box<dyn Future<Output = Result<Value, CliError>> + Send + 'a>> {
        Box::pin(async move {
            match surface {
                Surface::Agent => {
                    let envelope = Envelope {
                        id: format!("cli-{}", uuid::Uuid::new_v4()),
                        method: method.to_owned(),
                        params,
                    };
                    let reply = call_agent_envelope(&self.endpoints, envelope).await?;
                    match reply.error {
                        None => reply
                            .result
                            .ok_or_else(|| CliError::Broker("empty reply".into())),
                        Some(error) => Err(CliError::from_code(&error.code, &error.message)),
                    }
                }
                Surface::Owner => {
                    // `keyferryx::cli::list` probes `owner_items_list` and falls back to the
                    // read-only agent `list_items` summary when unsupported. `dispatch_owner`
                    // does not expose `owner_items_list`, so short-circuit cleanly.
                    if method == "owner_items_list" {
                        return Err(CliError::from_code(
                            "METHOD_NOT_AVAILABLE",
                            "method is not available",
                        ));
                    }
                    // keyferryx CLI sends owner verb `devices`; Ferryx owner IPC serves it as
                    // `devices.list` (device.list/devices.list). Map before forwarding so
                    // `ferryx-cli vault devices` reaches the device list handler.
                    let method = if method == "devices" {
                        "devices.list"
                    } else {
                        method
                    };
                    #[cfg(target_os = "linux")]
                    let _prompt =
                        ferryx_daemon_client::daemon::client::endpoint_owner_pid_at(
                            &self.endpoints.daemon_socket,
                        )
                        .await
                        .and_then(keyferryx_core::presence::TerminalPrompt::for_broker);
                    call_owner(&self.endpoints.daemon_socket, method, params)
                        .await
                        .map_err(CliError::from)
                }
            }
        })
    }
}

/// `keyferryx::mcp::McpAgentClient` backed by Ferryx's agent socket.
#[derive(Clone, Debug)]
pub struct FerryxAgentClient {
    endpoints: VaultEndpoints,
}

impl FerryxAgentClient {
    /// Builds an agent MCP client from environment and Ferryx runtime paths.
    #[must_use]
    pub fn from_env() -> Self {
        Self::new(VaultEndpoints::from_env())
    }

    /// Builds an agent MCP client for explicit endpoints.
    #[must_use]
    pub const fn new(endpoints: VaultEndpoints) -> Self {
        Self { endpoints }
    }
}

impl McpAgentClient for FerryxAgentClient {
    fn call(
        &self,
        request: Envelope,
    ) -> Pin<Box<dyn Future<Output = Result<Reply, io::Error>> + Send + '_>> {
        Box::pin(async move {
            call_agent_envelope(&self.endpoints, request)
                .await
                .map_err(io::Error::from)
        })
    }
}

/// `call_agent_envelope` preserves the typed wire error only when it is a broker reply.
#[derive(Debug, thiserror::Error)]
enum AgentCallError {
    #[error("{0}")]
    Io(#[from] io::Error),
    #[error("{0}")]
    Reply(#[from] AgentReplyError),
}

impl From<AgentCallError> for CliError {
    fn from(error: AgentCallError) -> Self {
        match error {
            AgentCallError::Io(io_error) => CliError::BrokerUnavailable(io_error.to_string()),
            AgentCallError::Reply(reply_error) => {
                CliError::from_code(&reply_error.code, &reply_error.message)
            }
        }
    }
}

impl From<AgentCallError> for io::Error {
    fn from(error: AgentCallError) -> Self {
        match error {
            AgentCallError::Io(io_error) => io_error,
            AgentCallError::Reply(reply_error) => io::Error::other(reply_error.to_string()),
        }
    }
}

impl From<String> for AgentCallError {
    fn from(message: String) -> Self {
        Self::Io(io::Error::other(message))
    }
}

/// Applies the daemon-client trust rules to the agent endpoint before any credential is sent.
#[cfg(unix)]
fn validate_agent_socket_path(path: &Path) -> Result<(), String> {
    let meta = std::fs::symlink_metadata(path)
        .map_err(|error| format!("agent socket {}: {error}", path.display()))?;
    if meta.file_type().is_symlink() {
        return Err(format!("agent socket {} is a symlink", path.display()));
    }
    if meta.uid() != unsafe { libc::getuid() } {
        return Err(format!(
            "agent socket {} is owned by another uid",
            path.display()
        ));
    }
    if !meta.file_type().is_socket() {
        return Err(format!(
            "agent socket {} is not a Unix socket",
            path.display()
        ));
    }
    Ok(())
}

#[cfg(not(unix))]
fn validate_agent_socket_path(path: &Path) -> Result<(), String> {
    let symlinked = path.exists()
        && std::fs::symlink_metadata(path)
            .map_err(|error| format!("agent port file {}: {error}", path.display()))?
            .file_type()
            .is_symlink();
    if symlinked {
        return Err(format!("agent port file {} is a symlink", path.display()));
    }
    Ok(())
}

async fn call_agent_envelope(
    endpoints: &VaultEndpoints,
    request: Envelope,
) -> Result<Reply, AgentCallError> {
    #[cfg(unix)]
    {
        let path = endpoints.agent_socket.clone();
        ferryx_foundation::task::spawn_blocking(move || validate_agent_socket_path(&path))
            .await
            .map_err(io::Error::other)??;
    }
    #[cfg(not(unix))]
    {
        validate_agent_socket_path(&endpoints.agent_socket)?;
    }
    let (reader, mut writer) = {
        #[cfg(unix)]
        let stream = tokio::net::UnixStream::connect(&endpoints.agent_socket).await?;
        #[cfg(not(unix))]
        let stream = {
            let port_text = tokio::fs::read_to_string(&endpoints.agent_socket).await?;
            let port: u16 = port_text.trim().parse().map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidData, "invalid agent port file")
            })?;
            tokio::net::TcpStream::connect(("127.0.0.1", port)).await?
        };
        tokio::io::split(stream)
    };
    let mut reader = BufReader::new(reader);

    if endpoints.capability.is_some() || endpoints.agent_token.is_some() {
        let mut hello_params = json!({});
        if request.method == "hello" {
            hello_params = request.params.clone();
        }
        inject_hello_auth(&mut hello_params, endpoints);
        let hello = Envelope {
            id: format!("{}-hello", request.id),
            method: "hello".to_owned(),
            params: hello_params,
        };
        let greeting = roundtrip(&mut reader, &mut writer, hello).await?;
        if let Some(error) = greeting.error {
            return Err(AgentReplyError {
                code: error.code,
                message: error.message,
            }
            .into());
        }
        if request.method == "hello" {
            return Ok(greeting);
        }
    }

    roundtrip(&mut reader, &mut writer, request)
        .await
        .map_err(Into::into)
}

fn inject_hello_auth(params: &mut Value, endpoints: &VaultEndpoints) {
    if let Some(capability) = &endpoints.capability {
        if params.get("capability").is_none() {
            params["capability"] = json!(capability);
        }
    }
    if let Some(token) = &endpoints.agent_token {
        if params.get("transport_token").is_none() {
            params["transport_token"] = json!(token);
        }
    }
}

async fn roundtrip<R, W>(
    reader: &mut BufReader<R>,
    writer: &mut W,
    request: Envelope,
) -> Result<Reply, io::Error>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let line = serde_json::to_string(&request).map_err(io::Error::other)?;
    writer.write_all(line.as_bytes()).await?;
    writer.write_all(b"\n").await?;
    writer.flush().await?;
    let mut response = String::new();
    let bytes = tokio::time::timeout(REQUEST_TIMEOUT, reader.read_line(&mut response))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "broker reply timeout"))??;
    if bytes == 0 {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "broker closed connection before replying",
        ));
    }
    serde_json::from_str(&response).map_err(io::Error::other)
}

// The peers below are unix sockets; the loopback agent path is covered by broker_host's tests.
#[cfg(all(test, unix))]
mod agent_call_tests {
    use super::*;

    fn endpoints(socket: &std::path::Path, capability: Option<&str>) -> VaultEndpoints {
        VaultEndpoints {
            agent_socket: socket.to_path_buf(),
            agent_token: None,
            daemon_socket: socket.with_extension("daemon"),
            capability: capability.map(str::to_owned),
        }
    }

    #[tokio::test]
    async fn hello_reply_error_keeps_wire_code_for_cli_mapping() {
        let root = tempfile::tempdir().expect("tempdir");
        let socket = root.path().join("agent.sock");
        let listener = tokio::net::UnixListener::bind(&socket).expect("bind peer");
        let peer = async {
            let (stream, _) = listener.accept().await.expect("connect");
            let (reader, mut writer) = stream.into_split();
            let mut reader = BufReader::new(reader);
            let mut line = String::new();
            reader.read_line(&mut line).await.expect("read hello");
            let request: Envelope = serde_json::from_str(&line).expect("parse hello");
            assert_eq!(request.method, "hello");
            assert_eq!(request.params["capability"], "bad-capability");
            writer
                .write_all(
                    br#"{"id":"x","result":null,"error":{"code":"UNAUTHORIZED","message":"capability is not valid"}}
"#,
                )
                .await
                .expect("write denial");
        };
        let eps = endpoints(&socket, Some("bad-capability"));
        let call = call_agent_envelope(
            &eps,
            Envelope {
                id: "x".to_owned(),
                method: "hello".to_owned(),
                params: json!({}),
            },
        );
        let (_, result) =
            tokio::time::timeout(
                Duration::from_secs(5),
                async move { tokio::join!(peer, call) },
            )
            .await
            .expect("bounded hello exchange");
        let error = result.expect_err("hello denial");
        let error_text = error.to_string();
        let cli_error = CliError::from(error);
        assert_eq!(error_text, "UNAUTHORIZED: capability is not valid");
        assert!(
            matches!(cli_error, CliError::Broker(_)),
            "pinned keyferryx maps UNAUTHORIZED to broker error: {cli_error:?}"
        );
        assert_eq!(
            format!("{:?}", cli_error.exit_code()),
            format!("{:?}", std::process::ExitCode::from(4))
        );
    }

    #[tokio::test]
    async fn explicit_hello_request_denial_preserves_code_and_message() {
        let root = tempfile::tempdir().expect("tempdir");
        let socket = root.path().join("agent.sock");
        let listener = tokio::net::UnixListener::bind(&socket).expect("bind peer");
        let peer = async {
            let (stream, _) = listener.accept().await.expect("connect");
            let (reader, mut writer) = stream.into_split();
            let mut reader = BufReader::new(reader);
            let mut line = String::new();
            reader.read_line(&mut line).await.expect("read hello");
            writer
                .write_all(
                    br#"{"id":"x","result":null,"error":{"code":"DENIED","message":"broker refused this principal"}}
"#,
                )
                .await
                .expect("write denial");
        };
        let eps = endpoints(&socket, Some("bad-capability"));
        let call = call_agent_envelope(
            &eps,
            Envelope {
                id: "x".to_owned(),
                method: "hello".to_owned(),
                params: json!({}),
            },
        );
        let (_, result) =
            tokio::time::timeout(
                Duration::from_secs(5),
                async move { tokio::join!(peer, call) },
            )
            .await
            .expect("bounded hello exchange");
        let error = result.expect_err("hello denial");
        let error_text = error.to_string();
        assert_eq!(error_text, "DENIED: broker refused this principal");
        let cli_error = CliError::from(error);
        assert!(
            matches!(cli_error, CliError::Denied(_)),
            "got {cli_error:?}"
        );
        assert_eq!(
            format!("{:?}", cli_error.exit_code()),
            format!("{:?}", std::process::ExitCode::from(3))
        );
    }

    #[tokio::test]
    async fn symlinked_socket_and_foreign_type_are_refused_before_connect() {
        let root = tempfile::tempdir().expect("tempdir");
        let real_socket = root.path().join("real.sock");
        let _listener = tokio::net::UnixListener::bind(&real_socket).expect("bind peer");
        let symlink = root.path().join("link.sock");
        std::os::unix::fs::symlink(&real_socket, &symlink).expect("symlink socket");
        let mut error = call_agent_envelope(
            &endpoints(&symlink, Some("cap")),
            Envelope {
                id: "x".into(),
                method: "whoami".into(),
                params: json!({}),
            },
        )
        .await
        .expect_err("symlink must be refused");
        let error_text = error.to_string();
        assert!(error_text.contains("symlink"), "{error_text}");
        assert!(matches!(
            CliError::from(error),
            CliError::BrokerUnavailable(_)
        ));

        let regular = root.path().join("regular.sock");
        std::fs::write(&regular, b"not a socket").expect("seed regular file");
        error = call_agent_envelope(
            &endpoints(&regular, Some("cap")),
            Envelope {
                id: "x".into(),
                method: "whoami".into(),
                params: json!({}),
            },
        )
        .await
        .expect_err("non-socket must be refused");
        let error_text = error.to_string();
        assert!(error_text.contains("not a Unix socket"), "{error_text}");
        assert!(matches!(
            CliError::from(error),
            CliError::BrokerUnavailable(_)
        ));
    }
}
