//! Transports bridging `keyferryx::cli` and `keyferryx::mcp` to Ferryx's broker and daemon.
//!
//! Agent requests travel over the broker's agent socket (`KEYFERRYX_SOCKET` or the Ferryx daemon
//! runtime directory's `vault-agent.sock` / `vault-agent.port`). Owner requests travel only over
//! the Ferryx daemon's `VaultOwnerV1` IPC, where the broker enforces OS user presence.

use std::env;
use std::future::Future;
use std::io;
use std::path::PathBuf;
use std::pin::Pin;
use std::time::Duration;

use keyferryx::cli::{ClientTransport, Error as CliError, Surface};
use keyferryx::mcp::{McpAgentClient, REQUEST_TIMEOUT};
use keyferryx_core::service::{Envelope, Reply};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt as _, AsyncRead, AsyncWrite, AsyncWriteExt as _, BufReader};

use crate::daemon::client::DaemonClient;
use crate::daemon::protocol::{DaemonRequest, DaemonResponse};
use crate::daemon::server::{get_runtime_dir, get_socket_path};
#[cfg(unix)]
use crate::vault::broker_host::VAULT_AGENT_SOCKET_FILE;
#[cfg(not(unix))]
use crate::vault::broker_host::{VAULT_AGENT_PORT_FILE, VAULT_AGENT_TOKEN_FILE};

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
        let capability =
            non_empty_env("KEYFERRYX_SESSION_TOKEN").or_else(|| non_empty_env("KEYFERRYX_AGENT_CAPABILITY"));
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
        let client = DaemonClient::existing_only_at(self.endpoints.daemon_socket.clone(), Duration::ZERO);
        match client.send_request_one_shot(DaemonRequest::VaultStatusV1).await {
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
                    let reply = call_agent_envelope(&self.endpoints, envelope)
                        .await
                        .map_err(|error| CliError::BrokerUnavailable(error.to_string()))?;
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
                    let client = DaemonClient::existing_only_at(
                        self.endpoints.daemon_socket.clone(),
                        Duration::ZERO,
                    );
                    let op = json!({ "method": method, "params": params });
                    match client
                        .send_request_one_shot(DaemonRequest::VaultOwnerV1 { op })
                        .await
                    {
                        Ok(DaemonResponse::VaultOwnerV1Ok { result }) => Ok(result),
                        Ok(DaemonResponse::Error { message, code, .. }) => Err(
                            CliError::from_code(code.as_deref().unwrap_or("BROKER_ERROR"), &message),
                        ),
                        Ok(other) => Err(CliError::Broker(format!(
                            "unexpected daemon owner response: {other:?}"
                        ))),
                        Err(error) => Err(CliError::BrokerUnavailable(error.message)),
                    }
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
        Box::pin(async move { call_agent_envelope(&self.endpoints, request).await })
    }
}

async fn call_agent_envelope(
    endpoints: &VaultEndpoints,
    mut request: Envelope,
) -> Result<Reply, io::Error> {
    let (reader, mut writer) = {
        #[cfg(unix)]
        let stream = tokio::net::UnixStream::connect(&endpoints.agent_socket).await?;
        #[cfg(not(unix))]
        let stream = {
            let port_text = tokio::fs::read_to_string(&endpoints.agent_socket).await?;
            let port: u16 = port_text
                .trim()
                .parse()
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid agent port file"))?;
            tokio::net::TcpStream::connect(("127.0.0.1", port)).await?
        };
        tokio::io::split(stream)
    };
    let mut reader = BufReader::new(reader);

    if request.method == "hello" {
        inject_hello_auth(&mut request.params, endpoints);
        return roundtrip(&mut reader, &mut writer, request).await;
    }

    if endpoints.capability.is_some() || endpoints.agent_token.is_some() {
        let mut hello_params = json!({});
        inject_hello_auth(&mut hello_params, endpoints);
        let hello = Envelope {
            id: format!("{}-hello", request.id),
            method: "hello".to_owned(),
            params: hello_params,
        };
        let greeting = roundtrip(&mut reader, &mut writer, hello).await?;
        if let Some(error) = greeting.error {
            return Err(io::Error::other(format!("{}: {}", error.code, error.message)));
        }
    }

    roundtrip(&mut reader, &mut writer, request).await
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
