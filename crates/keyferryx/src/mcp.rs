//! stdio-only MCP server. Every tool is an agent-surface operation; none returns secret values.

use std::collections::HashMap;
use std::env;
use std::future::Future;
use std::io;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;

use keyferryx_core::service::{Envelope, Reply};
use keyferryx_core::store::default_home;
use rmcp::{
    handler::server::wrapper::Parameters,
    model::{CallToolResult, ContentBlock, ProgressNotificationParam},
    service::RequestContext,
    tool, tool_router,
    transport::IntoTransport,
    RoleServer, ServiceExt,
};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{json, Value};

/// Timeout for one broker request. It exceeds the budget of a request to a holder on
/// another machine (280 s: approval, password manager read, HTTP and transport) plus the 60 s
/// program run that may follow it, so the client never gives up on work that still happens.
pub const REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(350);

/// How often a waiting tool call reports progress. MCP clients commonly give up after 60 s.
const PROGRESS_INTERVAL: std::time::Duration = std::time::Duration::from_secs(15);

/// Agent-surface transport used by the MCP server.
///
/// The injected implementation in tests and in Ferryx is the only seam this module needs; any
/// implementation must speak the broker's NDJSON agent protocol and must never expose owner
/// methods.
pub trait McpAgentClient: Send + Sync {
    /// Sends one request and returns its reply.
    fn call(
        &self,
        request: Envelope,
    ) -> Pin<Box<dyn Future<Output = Result<Reply, io::Error>> + Send + '_>>;
}

/// Connects to the standalone broker's agent socket: Unix domain socket, or loopback TCP with
/// `hello{transport_token}` present in the request params on non-Unix hosts.
#[derive(Clone, Debug)]
pub struct SocketAgentClient {
    home: PathBuf,
    capability: Option<String>,
    transport_token: Option<String>,
}

impl SocketAgentClient {
    /// Reads the capability from `KEYFERRYX_SESSION_TOKEN` (Ferryx) or
    /// `KEYFERRYX_AGENT_CAPABILITY` (standalone) and the transport token from
    /// `KEYFERRYX_AGENT_TRANSPORT_TOKEN`.
    #[must_use]
    pub fn from_env() -> Self {
        let capability = env::var("KEYFERRYX_SESSION_TOKEN")
            .ok()
            .filter(|value| !value.is_empty())
            .or_else(|| {
                env::var("KEYFERRYX_AGENT_CAPABILITY")
                    .ok()
                    .filter(|value| !value.is_empty())
            });
        let transport_token = env::var("KEYFERRYX_AGENT_TRANSPORT_TOKEN")
            .ok()
            .filter(|value| !value.is_empty());
        let home = default_home().unwrap_or_else(|_| PathBuf::from("."));
        Self {
            home,
            capability,
            transport_token,
        }
    }

    /// Creates a client for an explicit broker home and optional capability.
    #[must_use]
    pub fn new(home: PathBuf, capability: Option<String>, transport_token: Option<String>) -> Self {
        Self {
            home,
            capability,
            transport_token,
        }
    }

    async fn roundtrip<R, W>(
        reader: &mut tokio::io::BufReader<R>,
        writer: &mut W,
        request: Envelope,
    ) -> Result<Reply, io::Error>
    where
        R: tokio::io::AsyncRead + Unpin,
        W: tokio::io::AsyncWrite + Unpin,
    {
        use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _};

        let line = serde_json::to_string(&request).map_err(io::Error::other)?;
        writer.write_all(line.as_bytes()).await?;
        writer.write_all(b"\n").await?;
        writer.flush().await?;
        let mut response = String::new();
        tokio::time::timeout(REQUEST_TIMEOUT, reader.read_line(&mut response))
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "broker reply timeout"))??;
        serde_json::from_str(&response).map_err(io::Error::other)
    }
}

impl McpAgentClient for SocketAgentClient {
    fn call(
        &self,
        mut request: Envelope,
    ) -> Pin<Box<dyn Future<Output = Result<Reply, io::Error>> + Send + '_>> {
        Box::pin(async move {
            #[cfg(unix)]
            let path = self.home.join("agent.sock");
            #[cfg(not(unix))]
            let path = self.home.join("agent.port");
            let (reader, mut writer, file_token) = {
                #[cfg(unix)]
                {
                    let stream = tokio::net::UnixStream::connect(&path).await?;
                    let (reader, writer) = tokio::io::split(stream);
                    (reader, writer, String::new())
                }
                #[cfg(not(unix))]
                {
                    // std, not tokio::fs: this crate does not enable the `tokio/fs` feature.
                    // The file holds `<port>\n<transport token>\n`; the loopback surface
                    // rejects a hello without that token, so both lines are needed.
                    let text = std::fs::read_to_string(&path)?;
                    let (port, token) = text.split_once('\n').unwrap_or((text.as_str(), ""));
                    let port: u16 = port.trim().parse().map_err(|_| {
                        io::Error::new(io::ErrorKind::InvalidData, "invalid agent port file")
                    })?;
                    let token = token.trim().to_owned();
                    let stream = tokio::net::TcpStream::connect(("127.0.0.1", port)).await?;
                    let (reader, writer) = tokio::io::split(stream);
                    (reader, writer, token)
                }
            };
            let transport_token = self
                .transport_token
                .clone()
                .or_else(|| (!file_token.is_empty()).then_some(file_token));
            let mut reader = tokio::io::BufReader::new(reader);

            if request.method == "hello" {
                if let Some(capability) = &self.capability {
                    request.params["capability"] = json!(capability);
                }
                if let Some(token) = &transport_token {
                    request.params["transport_token"] = json!(token);
                }
            } else {
                let mut hello = Envelope {
                    id: format!("{}-hello", request.id),
                    method: "hello".to_owned(),
                    params: json!({}),
                };
                if let Some(capability) = &self.capability {
                    hello.params["capability"] = json!(capability);
                }
                if let Some(token) = &transport_token {
                    hello.params["transport_token"] = json!(token);
                }
                let greeting = Self::roundtrip(&mut reader, &mut writer, hello).await?;
                if greeting.error.is_some() {
                    return Err(io::Error::other("broker hello failed"));
                }
            }

            Self::roundtrip(&mut reader, &mut writer, request).await
        })
    }
}

#[derive(Clone)]
pub struct KeyferryxMcp {
    client: Arc<dyn McpAgentClient>,
}

#[derive(Debug, thiserror::Error)]
#[error("{code}: {message}")]
struct ToolFailure {
    code: &'static str,
    message: String,
}

impl ToolFailure {
    fn bad_request(message: impl Into<String>) -> Self {
        Self {
            code: "BAD_REQUEST",
            message: message.into(),
        }
    }

    fn result(&self) -> CallToolResult {
        CallToolResult::error(vec![ContentBlock::text(format!(
            "{}: {}",
            self.code, self.message
        ))])
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct EmptyParams {}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct AccessRequest {
    /// Vault item id (metadata is listed by `list_items`).
    item: String,
    /// Purpose kind: `browser_fill`, `http`, `exec`, or `ssh`.
    purpose: String,
    /// Origin, host allowlist, or program path for the requested purpose.
    reason: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ExecRequest {
    /// Only for a lease from `request_access`; omit it to authorize and run in one call.
    lease_token: Option<String>,
    /// Item id or exact title.
    item: Option<String>,
    /// Environment variable that receives the value.
    env_name: Option<String>,
    /// Absolute program path.
    program: Option<String>,
    /// Shown to the owner when approval is needed.
    reason: Option<String>,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    params: HashMap<String, String>,
    cwd: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct HttpRequest {
    /// Only for a lease from `request_access`; omit it to authorize and send in one call.
    lease_token: Option<String>,
    /// Item id or exact title. The item decides the header and the allowed hosts.
    item: Option<String>,
    /// Shown to the owner when approval is needed.
    reason: Option<String>,
    method: String,
    url: String,
    #[serde(default)]
    headers: HashMap<String, String>,
    body: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct LeaseIdRequest {
    lease_id: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct RevokeRequest {
    lease_id: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct NeedSecretRequest {
    /// Name of the missing secret.
    title: String,
    /// `login`, `api_key`, `note` or `ssh_key`.
    kind: String,
    /// Why it is needed, shown to the owner.
    reason: String,
    /// Suggested hosts the value may be sent to.
    #[serde(default)]
    hosts: Vec<String>,
    /// Suggested header, such as `Authorization`.
    header: Option<String>,
    /// Suggested text before the value, such as `Bearer `.
    prefix: Option<String>,
    /// Suggested website for a login.
    origin: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct BrowserFillRequest {
    item: String,
    tab: String,
}

#[tool_router(server_handler)]
impl KeyferryxMcp {
    /// Run the MCP stdio server over an injected agent-surface client.
    pub async fn serve<T, E, A>(
        client: Arc<dyn McpAgentClient>,
        transport: T,
    ) -> Result<rmcp::service::RunningService<rmcp::RoleServer, Self>, String>
    where
        T: IntoTransport<rmcp::RoleServer, E, A>,
        E: std::error::Error + Send + Sync + 'static,
    {
        let server = Self { client };
        let service = server
            .serve(transport)
            .await
            .map_err(|error| error.to_string())?;
        Ok(service)
    }

    fn advertises_browser_fill(reply: &Reply) -> bool {
        reply
            .result
            .as_ref()
            .and_then(|value| value.get("capabilities"))
            .and_then(Value::as_array)
            .is_some_and(|caps| caps.iter().any(|cap| cap.as_str() == Some("browserFill")))
    }

    async fn request(
        client: &dyn McpAgentClient,
        method: &str,
        params: Value,
    ) -> Result<Reply, ToolFailure> {
        let id = uuid::Uuid::new_v4().to_string();
        let reply = client
            .call(Envelope {
                id: id.clone(),
                method: method.to_owned(),
                params,
            })
            .await
            .map_err(|error| ToolFailure::bad_request(format!("broker transport: {error}")))?;
        if reply.id != id {
            return Err(ToolFailure::bad_request("broker reply id mismatch"));
        }
        Ok(reply)
    }

    /// Sends a request the owner may have to approve. While it waits, a caller that asked for
    /// progress keeps hearing from the server, so its own tool timeout does not end the wait.
    async fn wait_for_owner(
        &self,
        context: &RequestContext<RoleServer>,
        method: &str,
        params: Value,
    ) -> Result<Reply, ToolFailure> {
        let request = Self::request(self.client.as_ref(), method, params);
        let Some(token) = context.meta.get_progress_token() else {
            return request.await;
        };
        let report = async {
            let mut tick = tokio::time::interval(PROGRESS_INTERVAL);
            let mut progress = 0.0;
            loop {
                tick.tick().await;
                progress += 1.0;
                let update = ProgressNotificationParam::new(token.clone(), progress)
                    .with_message("Waiting for the vault");
                if context.peer.notify_progress(update).await.is_err() {
                    // The caller is gone. The request itself still runs to its end.
                    std::future::pending::<()>().await;
                }
            }
        };
        tokio::select! {
            reply = request => reply,
            () = report => unreachable!("progress reports never end"),
        }
    }

    fn result(reply: Reply) -> CallToolResult {
        match reply.error {
            Some(error) => CallToolResult::error(vec![ContentBlock::text(format!(
                "{}: {}",
                error.code, error.message
            ))]),
            None => CallToolResult::success(vec![ContentBlock::text(
                serde_json::Value::to_string(&reply.result.unwrap_or(Value::Null)),
            )]),
        }
    }

    #[tool(description = "Lists metadata summaries only and never returns secret values.")]
    async fn list_items(&self, _parameters: Parameters<EmptyParams>) -> CallToolResult {
        match Self::request(self.client.as_ref(), "list_items", json!({})).await {
            Ok(reply) => Self::result(reply),
            Err(error) => error.result(),
        }
    }

    #[tool(
        description = "Requests a scoped lease from the broker and never returns secret values."
    )]
    async fn request_access(
        &self,
        Parameters(request): Parameters<AccessRequest>,
        context: RequestContext<RoleServer>,
    ) -> CallToolResult {
        let purpose = match request.purpose.as_str() {
            "browser_fill" => json!({ "kind": "browser_fill", "origin": request.reason }),
            "exec" => {
                json!({ "kind": "exec", "program_path": request.reason, "interpreter": false })
            }
            "http" | "ssh" => {
                return ToolFailure::bad_request(
                    "use exec_with_secret or http_request for this purpose",
                )
                .result()
            }
            other => return ToolFailure::bad_request(format!("unknown purpose: {other}")).result(),
        };
        let params = json!({
            "item": request.item,
            "purpose": purpose,
            "reason": request.reason,
        });
        match self.wait_for_owner(&context, "request_lease", params).await {
            Ok(reply) => Self::result(reply),
            Err(error) => error.result(),
        }
    }

    #[tool(description = "Runs a pinned broker-side exec and never returns secret values.")]
    async fn exec_with_secret(
        &self,
        Parameters(request): Parameters<ExecRequest>,
        context: RequestContext<RoleServer>,
    ) -> CallToolResult {
        let Some(lease_token) = request.lease_token else {
            let params = json!({
                "item": request.item,
                "program": request.program,
                "args": request.args,
                "env": request.env_name,
                "cwd": request.cwd,
                "reason": request.reason,
            });
            return match self.wait_for_owner(&context, "use.run", params).await {
                Ok(reply) => Self::result(reply),
                Err(error) => error.result(),
            };
        };
        let params = json!({
            "lease_token": lease_token,
            "item": request.item,
            "env_name": request.env_name,
            "program": request.program,
            "args": request.args,
            "params": request.params,
            "cwd": request.cwd,
        });
        match self.wait_for_owner(&context, "exec", params).await {
            Ok(reply) => Self::result(reply),
            Err(error) => error.result(),
        }
    }

    #[tool(description = "Sends a brokered HTTP request and never returns secret values.")]
    async fn http_request(
        &self,
        Parameters(request): Parameters<HttpRequest>,
        context: RequestContext<RoleServer>,
    ) -> CallToolResult {
        let Some(lease_token) = request.lease_token else {
            let params = json!({
                "item": request.item,
                "method": request.method,
                "url": request.url,
                "headers": request.headers,
                "body": request.body,
                "reason": request.reason,
            });
            return match self.wait_for_owner(&context, "use.http", params).await {
                Ok(reply) => Self::result(reply),
                Err(error) => error.result(),
            };
        };
        let params = json!({
            "lease_token": lease_token,
            "item": request.item,
            "method": request.method,
            "url": request.url,
            "headers": request.headers,
            "body": request.body,
        });
        match self.wait_for_owner(&context, "http_request", params).await {
            Ok(reply) => Self::result(reply),
            Err(error) => error.result(),
        }
    }

    #[tool(
        description = "Asks the owner to register a missing secret and returns its item id; it never returns secret values. Never ask for the value in chat."
    )]
    async fn need_secret(
        &self,
        Parameters(request): Parameters<NeedSecretRequest>,
        context: RequestContext<RoleServer>,
    ) -> CallToolResult {
        let params = json!({
            "title": request.title,
            "item_kind": request.kind,
            "reason": request.reason,
            "hosts": request.hosts,
            "header": request.header,
            "prefix": request.prefix,
            "origin": request.origin,
        });
        match self.wait_for_owner(&context, "need", params).await {
            Ok(reply) => Self::result(reply),
            Err(error) => error.result(),
        }
    }

    #[tool(description = "Checks the caller's lease status and never returns secret values.")]
    async fn lease_status(
        &self,
        Parameters(request): Parameters<LeaseIdRequest>,
    ) -> CallToolResult {
        match Self::request(
            self.client.as_ref(),
            "lease_status",
            json!({ "lease_id": request.lease_id }),
        )
        .await
        {
            Ok(reply) => Self::result(reply),
            Err(error) => error.result(),
        }
    }

    #[tool(description = "Revokes the caller's own lease(s) and never returns secret values.")]
    async fn revoke_my_leases(
        &self,
        Parameters(request): Parameters<RevokeRequest>,
    ) -> CallToolResult {
        let params = match request.lease_id {
            Some(lease_id) => json!({ "lease_id": lease_id }),
            None => json!({}),
        };
        match Self::request(self.client.as_ref(), "revoke_own", params).await {
            Ok(reply) => Self::result(reply),
            Err(error) => error.result(),
        }
    }

    #[tool(
        description = "Fills a browser login when Ferryx advertises browserFill and never returns secret values."
    )]
    async fn browser_fill_login(
        &self,
        Parameters(request): Parameters<BrowserFillRequest>,
        context: RequestContext<RoleServer>,
    ) -> CallToolResult {
        let hello = match Self::request(self.client.as_ref(), "hello", json!({})).await {
            Ok(reply) => reply,
            Err(error) => return error.result(),
        };
        if !Self::advertises_browser_fill(&hello) {
            return CallToolResult::error(vec![ContentBlock::text(
                "Unsupported outside Ferryx: broker does not advertise browserFill",
            )]);
        }
        let params = json!({
            "item": request.item,
            "tab": request.tab,
            "reason": "agent browser fill",
        });
        match self.wait_for_owner(&context, "browser_fill", params).await {
            Ok(reply) => Self::result(reply),
            Err(error) => error.result(),
        }
    }
}

/// Serves MCP on an already-created transport using a supplied agent client.
///
/// # Errors
/// Returns an MCP protocol error when initialization fails.
pub async fn serve_agent_client<T, E, A>(
    client: Arc<dyn McpAgentClient>,
    transport: T,
) -> Result<rmcp::service::RunningService<rmcp::RoleServer, KeyferryxMcp>, String>
where
    T: rmcp::transport::IntoTransport<rmcp::RoleServer, E, A>,
    E: std::error::Error + Send + Sync + 'static,
{
    KeyferryxMcp::serve(client, transport).await
}

/// Runs the MCP server on stdin/stdout against the standalone or Ferryx-injected agent socket.
///
/// # Errors
/// Returns an MCP protocol error when initialization or the stdio service fails.
pub async fn run_stdio() -> Result<(), String> {
    let client = Arc::new(SocketAgentClient::from_env());
    let (stdin, stdout) = rmcp::transport::stdio_pipes();
    let service = serve_agent_client(client, (stdin, stdout)).await?;
    service.waiting().await.map_err(|error| error.to_string())?;
    Ok(())
}
