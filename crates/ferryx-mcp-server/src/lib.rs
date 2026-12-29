pub mod audit;
pub mod config;
pub mod http;
pub mod protocol;
pub mod stdio;
pub mod tools;
pub mod tools_agent;
pub mod tools_ask_user;
pub mod tools_browser_handoff;
pub mod tools_quota;
pub mod tools_rd;

use crate::audit::{McpAuditEntry, McpAuditLog};
use crate::config::{generate_bearer_token, load_config, mask_token, save_config, McpConfig};
use crate::http::McpHttpServer;
use crate::tools::McpBackend;
pub use crate::tools::UnavailableMcpBackend;
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::Mutex as AsyncMutex;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpStatusDto {
    pub enabled: bool,
    pub running: bool,
    pub port: u16,
    pub endpoint_url: Option<String>,
    pub token_masked: String,
    pub has_token: bool,
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpRotateTokenDto {
    pub token: String,
    pub endpoint_url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpClientSnippetsDto {
    pub endpoint_url: String,
    pub claude_code: String,
    pub codex: String,
    pub cursor: String,
}

pub fn build_client_snippets(endpoint_url: &str, token: &str) -> McpClientSnippetsDto {
    let bearer_header = format!("Bearer {token}");
    let claude_code = serde_json::to_string_pretty(&json!({
        "mcpServers": {
            "ferryx": {
                "type": "http",
                "url": endpoint_url,
                "headers": {
                    "Authorization": bearer_header
                }
            }
        }
    }))
    .unwrap_or_default();

    let endpoint_toml = serde_json::to_string(endpoint_url).unwrap_or_else(|_| "\"\"".to_string());
    let auth_toml = serde_json::to_string(&bearer_header).unwrap_or_else(|_| "\"\"".to_string());
    let codex = format!(
        "[mcp_servers.ferryx]\nurl = {endpoint_toml}\nhttp_headers = {{ Authorization = {auth_toml} }}\n"
    );

    let cursor = serde_json::to_string_pretty(&json!({
        "mcpServers": {
            "ferryx": {
                "url": endpoint_url,
                "headers": {
                    "Authorization": bearer_header
                }
            }
        }
    }))
    .unwrap_or_default();

    McpClientSnippetsDto {
        endpoint_url: endpoint_url.to_string(),
        claude_code,
        codex,
        cursor,
    }
}

struct McpInner {
    config_path: Option<PathBuf>,
    config: McpConfig,
    server: Option<McpHttpServer>,
    last_error: Option<String>,
}

#[derive(Clone)]
pub struct McpManager {
    inner: Arc<AsyncMutex<McpInner>>,
    live_token: Arc<RwLock<String>>,
    backend: Arc<RwLock<Arc<dyn McpBackend>>>,
    audit: McpAuditLog,
}

impl Default for McpManager {
    fn default() -> Self {
        Self::new(None, Arc::new(UnavailableMcpBackend))
    }
}

impl McpManager {
    pub fn new(config_path: Option<PathBuf>, backend: Arc<dyn McpBackend>) -> Self {
        let (config, last_error) = match &config_path {
            Some(path) => match load_config(path) {
                Ok(cfg) => (cfg, None),
                Err(err) => (McpConfig::default(), Some(err)),
            },
            None => (McpConfig::default(), None),
        };
        let live_token = Arc::new(RwLock::new(config.bearer_token.clone()));
        Self {
            inner: Arc::new(AsyncMutex::new(McpInner {
                config_path,
                config,
                server: None,
                last_error,
            })),
            live_token,
            backend: Arc::new(RwLock::new(backend)),
            audit: McpAuditLog::new(),
        }
    }

    pub fn set_backend(&self, backend: Arc<dyn McpBackend>) {
        *self.backend.write() = backend;
    }

    pub fn audit_log(&self) -> McpAuditLog {
        self.audit.clone()
    }

    pub async fn status(&self) -> McpStatusDto {
        let guard = self.inner.lock().await;
        let running = guard.server.is_some();
        let active_port = guard
            .server
            .as_ref()
            .map(|s| s.active_port)
            .unwrap_or(guard.config.port);
        let endpoint_url = guard
            .server
            .as_ref()
            .map(|s| s.endpoint_url.clone())
            .or_else(|| {
                if guard.config.enabled {
                    Some(format!("http://127.0.0.1:{active_port}/mcp"))
                } else {
                    None
                }
            });
        let has_token = !guard.config.bearer_token.is_empty();
        McpStatusDto {
            enabled: guard.config.enabled,
            running,
            port: active_port,
            endpoint_url,
            token_masked: mask_token(&guard.config.bearer_token),
            has_token,
            last_error: guard.last_error.clone(),
        }
    }

    /// Starts the server when the saved config has it on, so a restart of the app keeps it
    /// reachable. The check shares the lock with `set_enabled`: a switch turned off first wins.
    pub async fn start_if_enabled(&self) -> Result<(), String> {
        let mut guard = self.inner.lock().await;
        if !guard.config.enabled {
            return Ok(());
        }
        self.start_locked(&mut guard).await
    }

    async fn start_locked(&self, inner: &mut McpInner) -> Result<(), String> {
        if inner.config.bearer_token.is_empty() {
            inner.config.bearer_token = generate_bearer_token();
        }
        *self.live_token.write() = inner.config.bearer_token.clone();
        inner.config.enabled = true;

        if inner.server.is_none() {
            let backend = Arc::clone(&*self.backend.read());
            match McpHttpServer::start(
                inner.config.port,
                Arc::clone(&self.live_token),
                backend,
                self.audit.clone(),
            )
            .await
            {
                Ok(server) => {
                    inner.config.port = server.active_port;
                    inner.server = Some(server);
                    inner.last_error = None;
                }
                Err(err) => {
                    inner.config.enabled = false;
                    inner.last_error = Some(err.clone());
                    return Err(err);
                }
            }
        }

        if let Some(path) = inner.config_path.clone() {
            let snapshot = inner.config.clone();
            if let Err(err) = ferryx_foundation::blocking::run_blocking(move || {
                save_config(&path, &snapshot)
                    .map_err(ferryx_foundation::ipc_error::IpcError::internal)
            })
            .await
            {
                let msg = err.message;
                if let Some(server) = inner.server.take() {
                    server.shutdown().await;
                }
                inner.config.enabled = false;
                inner.last_error = Some(msg.clone());
                return Err(msg);
            }
        }
        Ok(())
    }

    pub async fn set_enabled(&self, enabled: bool) -> Result<McpStatusDto, String> {
        let mut guard = self.inner.lock().await;

        if enabled {
            self.start_locked(&mut guard).await?;
        } else {
            guard.config.enabled = false;
            guard.last_error = None;
            if let Some(server) = guard.server.take() {
                server.shutdown().await;
            }
            if let Some(path) = guard.config_path.clone() {
                let snapshot = guard.config.clone();
                if let Err(err) = ferryx_foundation::blocking::run_blocking(move || {
                    save_config(&path, &snapshot)
                        .map_err(ferryx_foundation::ipc_error::IpcError::internal)
                })
                .await
                {
                    let msg = err.message;
                    guard.last_error = Some(msg.clone());
                    return Err(msg);
                }
            }
        }

        let running = guard.server.is_some();
        let active_port = guard
            .server
            .as_ref()
            .map(|s| s.active_port)
            .unwrap_or(guard.config.port);
        let endpoint_url = guard.server.as_ref().map(|s| s.endpoint_url.clone());
        let has_token = !guard.config.bearer_token.is_empty();
        Ok(McpStatusDto {
            enabled: guard.config.enabled,
            running,
            port: active_port,
            endpoint_url,
            token_masked: mask_token(&guard.config.bearer_token),
            has_token,
            last_error: guard.last_error.clone(),
        })
    }

    pub async fn rotate_token(&self) -> Result<McpRotateTokenDto, String> {
        let mut guard = self.inner.lock().await;
        let new_token = generate_bearer_token();
        guard.config.bearer_token = new_token.clone();
        *self.live_token.write() = new_token.clone();

        if let Some(path) = guard.config_path.clone() {
            let snapshot = guard.config.clone();
            ferryx_foundation::blocking::run_blocking(move || {
                save_config(&path, &snapshot)
                    .map_err(ferryx_foundation::ipc_error::IpcError::internal)
            })
            .await
            .map_err(|err| err.message)?;
        }

        let port = guard
            .server
            .as_ref()
            .map(|s| s.active_port)
            .unwrap_or(guard.config.port);
        Ok(McpRotateTokenDto {
            token: new_token,
            endpoint_url: format!("http://127.0.0.1:{port}/mcp"),
        })
    }

    pub async fn client_snippets(&self) -> McpClientSnippetsDto {
        let guard = self.inner.lock().await;
        let port = guard
            .server
            .as_ref()
            .map(|s| s.active_port)
            .unwrap_or(guard.config.port);
        let endpoint_url = format!("http://127.0.0.1:{port}/mcp");
        let token = if guard.config.bearer_token.is_empty() {
            "<enable-mcp-to-generate-token>"
        } else {
            &guard.config.bearer_token
        };
        build_client_snippets(&endpoint_url, token)
    }

    pub fn audit_list(&self, limit: Option<usize>) -> Vec<McpAuditEntry> {
        self.audit.list(limit)
    }

    pub fn audit_clear(&self) {
        self.audit.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::mcp_config_path_in_dir;
    use crate::protocol::{McpToolCallResult, MCP_PROTOCOL_VERSION};
    use crate::tools::McpToolFuture;
    use serde_json::{json, Value};
    use std::io::Cursor;

    struct MockBackend;

    impl McpBackend for MockBackend {
        fn execute_tool<'a>(&'a self, name: &'a str, args: Value) -> McpToolFuture<'a> {
            let name = name.to_string();
            Box::pin(async move {
                Ok(McpToolCallResult::ok_json(&json!({
                    "tool": name,
                    "echo": args
                })))
            })
        }
    }

    fn temp_config_path() -> (PathBuf, PathBuf) {
        let dir = std::env::temp_dir().join(format!("ferryx-mcp-test-{}", uuid::Uuid::new_v4()));
        let path = mcp_config_path_in_dir(&dir, true);
        (dir, path)
    }

    #[tokio::test]
    async fn default_off_lifecycle_auth_tools_audit_redaction_and_restart() {
        let (dir, cfg_path) = temp_config_path();
        let manager = McpManager::new(Some(cfg_path.clone()), Arc::new(MockBackend));

        // (a) Default OFF
        let initial = manager.status().await;
        assert!(!initial.enabled);
        assert!(!initial.running);
        assert!(!initial.has_token);

        // Enable on ephemeral loopback port by persisting port 0
        {
            let mut guard = manager.inner.lock().await;
            guard.config.port = 0;
        }
        let started = manager.set_enabled(true).await.expect("enable mcp");
        assert!(started.enabled);
        assert!(started.running);
        assert!(started.has_token);
        let endpoint = started.endpoint_url.clone().expect("endpoint url");
        assert!(endpoint.starts_with("http://127.0.0.1:"));

        let token = manager.live_token.read().clone();
        assert_eq!(token.len(), 64);

        let client = reqwest::Client::new();

        // Health endpoint works without leaking token
        let health_url = format!("{endpoint}/health");
        let health = client.get(&health_url).send().await.expect("health");
        assert_eq!(health.status(), reqwest::StatusCode::OK);
        let health_body = health.text().await.expect("health body");
        assert!(health_body.contains(MCP_PROTOCOL_VERSION));
        assert!(!health_body.contains(&token));

        // (b) Missing / wrong Bearer token -> 401 Unauthorized
        let missing_auth = client
            .post(&endpoint)
            .json(&json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize" }))
            .send()
            .await
            .expect("missing auth");
        assert_eq!(missing_auth.status(), reqwest::StatusCode::UNAUTHORIZED);

        let wrong_auth = client
            .post(&endpoint)
            .bearer_auth("wrong-token")
            .json(&json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize" }))
            .send()
            .await
            .expect("wrong auth");
        assert_eq!(wrong_auth.status(), reqwest::StatusCode::UNAUTHORIZED);

        // Adversarial: malformed Host header rejected (403)
        let bad_host = client
            .post(&endpoint)
            .bearer_auth(&token)
            .header(reqwest::header::HOST, "evil.example.com")
            .json(&json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize" }))
            .send()
            .await
            .expect("bad host");
        assert_eq!(bad_host.status(), reqwest::StatusCode::FORBIDDEN);

        // Adversarial: non-loopback Origin rejected (403)
        let bad_origin = client
            .post(&endpoint)
            .bearer_auth(&token)
            .header(reqwest::header::ORIGIN, "https://evil.example.com")
            .json(&json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize" }))
            .send()
            .await
            .expect("bad origin");
        assert_eq!(bad_origin.status(), reqwest::StatusCode::FORBIDDEN);

        // Adversarial: malformed JSON-RPC body -> 400 with -32700
        let bad_json = client
            .post(&endpoint)
            .bearer_auth(&token)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body("{not-json")
            .send()
            .await
            .expect("bad json");
        assert_eq!(bad_json.status(), reqwest::StatusCode::BAD_REQUEST);
        let bad_json_val: Value = bad_json.json().await.expect("bad json parse");
        assert_eq!(bad_json_val["error"]["code"], -32700);

        // (c) Valid initialize + tools/list + tools/call with secret redaction
        let init_resp = client
            .post(&endpoint)
            .bearer_auth(&token)
            .json(&json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize" }))
            .send()
            .await
            .expect("initialize");
        assert_eq!(init_resp.status(), reqwest::StatusCode::OK);
        let init_val: Value = init_resp.json().await.expect("init json");
        assert_eq!(init_val["result"]["protocolVersion"], MCP_PROTOCOL_VERSION);

        let list_resp = client
            .post(&endpoint)
            .bearer_auth(&token)
            .json(&json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }))
            .send()
            .await
            .expect("tools/list");
        assert_eq!(list_resp.status(), reqwest::StatusCode::OK);
        let list_val: Value = list_resp.json().await.expect("list json");
        let tools = list_val["result"]["tools"].as_array().expect("tools array");
        assert_eq!(tools.len(), tools::tool_definitions().len());
        assert_eq!(tools.len(), 42);

        let call_resp = client
            .post(&endpoint)
            .bearer_auth(&token)
            .json(&json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {
                    "name": "ferryx_workspace_register",
                    "arguments": {
                        "repoPath": "/tmp/demo-repo",
                        "apiKey": "sk-super-secret",
                        "token": "ghp_secret"
                    }
                }
            }))
            .send()
            .await
            .expect("tools/call");
        assert_eq!(call_resp.status(), reqwest::StatusCode::OK);
        let call_val: Value = call_resp.json().await.expect("call json");
        assert_eq!(call_val["result"]["isError"], false);

        let audit = manager.audit_list(Some(5));
        assert_eq!(audit.len(), 1);
        assert_eq!(audit[0].tool_name, "ferryx_workspace_register");
        assert_eq!(audit[0].arguments_redacted["apiKey"], "[REDACTED]");
        assert_eq!(audit[0].arguments_redacted["token"], "[REDACTED]");
        assert_eq!(audit[0].arguments_redacted["repoPath"], "/tmp/demo-repo");

        // (d) ferryx_worktree_delete destructive confirmation guard
        let delete_blocked = client
            .post(&endpoint)
            .bearer_auth(&token)
            .json(&json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tools/call",
                "params": {
                    "name": "ferryx_worktree_delete",
                    "arguments": {
                        "workspaceId": "ws-1",
                        "worktree": "wt-feature",
                        "destructive": true
                    }
                }
            }))
            .send()
            .await
            .expect("delete blocked");
        assert_eq!(delete_blocked.status(), reqwest::StatusCode::OK);
        let delete_blocked_val: Value = delete_blocked.json().await.expect("blocked json");
        assert_eq!(delete_blocked_val["error"]["code"], -32602);
        assert_eq!(
            delete_blocked_val["error"]["data"]["code"],
            "DESTRUCTIVE_CONFIRM_REQUIRED"
        );

        let delete_confirmed = client
            .post(&endpoint)
            .bearer_auth(&token)
            .json(&json!({
                "jsonrpc": "2.0",
                "id": 5,
                "method": "tools/call",
                "params": {
                    "name": "ferryx_worktree_delete",
                    "arguments": {
                        "workspaceId": "ws-1",
                        "worktree": "wt-feature",
                        "destructive": true,
                        "confirm": true
                    }
                }
            }))
            .send()
            .await
            .expect("delete confirmed");
        assert_eq!(delete_confirmed.status(), reqwest::StatusCode::OK);
        let delete_confirmed_val: Value = delete_confirmed.json().await.expect("confirmed json");
        assert_eq!(delete_confirmed_val["result"]["isError"], false);

        // Adversarial: browser URL scheme sanitization rejects javascript:
        let bad_url = client
            .post(&endpoint)
            .bearer_auth(&token)
            .json(&json!({
                "jsonrpc": "2.0",
                "id": 6,
                "method": "tools/call",
                "params": {
                    "name": "ferryx_browser_create",
                    "arguments": { "url": "javascript:alert(1)" }
                }
            }))
            .send()
            .await
            .expect("bad url");
        let bad_url_val: Value = bad_url.json().await.expect("bad url json");
        assert_eq!(bad_url_val["error"]["code"], -32602);

        // Token rotation takes effect immediately on live listener
        let rotated = manager.rotate_token().await.expect("rotate token");
        assert_ne!(rotated.token, token);
        let old_token_resp = client
            .post(&endpoint)
            .bearer_auth(&token)
            .json(&json!({ "jsonrpc": "2.0", "id": 7, "method": "ping" }))
            .send()
            .await
            .expect("old token");
        assert_eq!(old_token_resp.status(), reqwest::StatusCode::UNAUTHORIZED);
        let new_token_resp = client
            .post(&endpoint)
            .bearer_auth(&rotated.token)
            .json(&json!({ "jsonrpc": "2.0", "id": 7, "method": "ping" }))
            .send()
            .await
            .expect("new token");
        assert_eq!(new_token_resp.status(), reqwest::StatusCode::OK);

        // (e) Graceful shutdown on disable & clean restart (cancel_resume)
        let stopped = manager.set_enabled(false).await.expect("disable mcp");
        assert!(!stopped.enabled);
        assert!(!stopped.running);
        assert!(client.get(&health_url).send().await.is_err());

        let restarted = manager.set_enabled(true).await.expect("restart mcp");
        assert!(restarted.running);
        let restarted_health = client
            .get(format!("{}/health", restarted.endpoint_url.unwrap()))
            .send()
            .await
            .expect("restarted health");
        assert_eq!(restarted_health.status(), reqwest::StatusCode::OK);

        let _ = manager.set_enabled(false).await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn start_if_enabled_follows_the_saved_switch() {
        let (dir, cfg_path) = temp_config_path();
        let saved = |enabled| McpConfig {
            enabled,
            port: 0,
            bearer_token: "saved-token".into(),
        };

        save_config(&cfg_path, &saved(false)).expect("save off config");
        let off = McpManager::new(Some(cfg_path.clone()), Arc::new(MockBackend));
        off.start_if_enabled().await.expect("leave it off");
        assert!(!off.status().await.running);

        save_config(&cfg_path, &saved(true)).expect("save on config");
        let on = McpManager::new(Some(cfg_path.clone()), Arc::new(MockBackend));
        assert!(!on.status().await.running);
        on.start_if_enabled().await.expect("start the saved server");
        let status = on.status().await;
        assert!(status.enabled && status.running);
        let health = reqwest::get(format!("{}/health", status.endpoint_url.unwrap()))
            .await
            .expect("health");
        assert_eq!(health.status(), reqwest::StatusCode::OK);
        let stored = load_config(&cfg_path).expect("stored config");
        assert_eq!(stored.port, status.port);
        assert_eq!(stored.bearer_token, "saved-token");

        let _ = on.set_enabled(false).await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stdio_bridge_returns_structured_error_when_disabled() {
        let disabled = McpConfig::default();
        let mut input = Cursor::new(b"{\"jsonrpc\":\"2.0\",\"id\":42,\"method\":\"initialize\"}\n");
        let mut output = Vec::new();
        let code = stdio::run_stdio_bridge_with_io(&disabled, &mut input, &mut output);
        assert_eq!(code, 0);
        let text = String::from_utf8(output).expect("utf8 stdout");
        let parsed: Value = serde_json::from_str(text.trim()).expect("json-rpc response");
        assert_eq!(parsed["id"], 42);
        assert_eq!(parsed["error"]["code"], protocol::SERVER_DISABLED_ERROR);
        assert!(parsed["error"]["message"]
            .as_str()
            .unwrap_or("")
            .contains("MCP_DISABLED"));
    }

    #[test]
    fn loopback_host_and_origin_validation() {
        assert!(http::is_loopback_host("127.0.0.1:3847"));
        assert!(http::is_loopback_host("localhost:3847"));
        assert!(http::is_loopback_host("[::1]:3847"));
        assert!(!http::is_loopback_host("0.0.0.0:3847"));
        assert!(!http::is_loopback_host("evil.com:3847"));
        assert!(!http::is_loopback_host(""));

        assert!(http::is_loopback_origin("http://127.0.0.1:3847"));
        assert!(http::is_loopback_origin("http://localhost:5173"));
        assert!(!http::is_loopback_origin("https://evil.com"));
        assert!(!http::is_loopback_origin("file:///etc/passwd"));
    }
}
