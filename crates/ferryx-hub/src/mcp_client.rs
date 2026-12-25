//! External MCP server registry, strict BYOK env-var allowlist, abandoned OAuth GC, and
//! (behind `hub-mcp-client`) SSRF-pinned OAuth discovery and JSON-RPC tool execution.
//!
//! Security invariants:
//! - Credentials never enter SQLite or wire views: only an env var name (`byok_env_var`) is stored,
//!   strictly allowlisted to `^FERRYX_MCP_[A-Z0-9_]+$` or `^MCP_[A-Z0-9_]+$` so an external MCP
//!   server can never exfiltrate hub/chat/provider tokens (`SLACK_BOT_TOKEN`, `ANTHROPIC_API_KEY`,
//!   `FERRYX_HUB_*`, `AWS_*`, etc.).
//! - All configured and discovered URLs pass [`crate::ssrf::validate_public_http_url_syntax`], and
//!   all outbound HTTP calls run through [`crate::ssrf::build_ssrf_safe_client`] +
//!   [`crate::ssrf::fetch_with_ssrf_redirects`] (connect-time DNS pinning + cross-origin auth
//!   header stripping + response byte cap).

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;

use crate::error::{HubError, Result};
use crate::storage::{now_rfc3339, WriteTx};
use crate::supervisor::memory_import::looks_like_secret;

/// Time in seconds after which an in-progress OAuth initiation is considered abandoned.
pub const ABANDONED_OAUTH_TTL_SECS: i64 = 600;

/// Authentication scheme used when talking to an external MCP server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpAuthScheme {
    NoAuth,
    ApiKey,
    DcrOauth,
}

impl McpAuthScheme {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NoAuth => "no_auth",
            Self::ApiKey => "api_key",
            Self::DcrOauth => "dcr_oauth",
        }
    }

    pub fn parse(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "no_auth" => Ok(Self::NoAuth),
            "api_key" => Ok(Self::ApiKey),
            "dcr_oauth" => Ok(Self::DcrOauth),
            other => Err(HubError::message(format!(
                "unsupported MCP auth scheme: {other}"
            ))),
        }
    }
}

/// Public API view of a registered external MCP server (never includes secret values).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpServerView {
    pub id: String,
    pub name: String,
    pub url: String,
    pub auth_scheme: McpAuthScheme,
    pub byok_env_var: Option<String>,
    pub discovery_url: Option<String>,
    pub oauth_state: Option<String>,
    pub enabled: bool,
    pub created_at: String,
    pub updated_at: String,
}

fn default_enabled() -> bool {
    true
}

/// Input payload to register or update an external MCP server.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpsertMcpServerInput {
    pub id: Option<String>,
    pub name: String,
    pub url: String,
    pub auth_scheme: McpAuthScheme,
    pub byok_env_var: Option<String>,
    pub discovery_url: Option<String>,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
}

/// Strict allowlist for MCP BYOK environment variable names: permits ONLY
/// `^FERRYX_MCP_[A-Z0-9_]+$` or `^MCP_[A-Z0-9_]+$`.
///
/// Refuses hub/chat/provider/cloud credentials (`SLACK_BOT_TOKEN`, `ANTHROPIC_API_KEY`,
/// `OPENAI_API_KEY`, `FERRYX_HUB_*`, `AWS_*`, etc.) and raw secrets.
pub fn validate_mcp_env_var(name: &str) -> Result<()> {
    let trimmed = name.trim();
    if trimmed != name || trimmed.is_empty() || trimmed.len() > 128 {
        return Err(HubError::message(format!(
            "invalid MCP env var `{name}`: expected ^FERRYX_MCP_[A-Z0-9_]+$ or ^MCP_[A-Z0-9_]+$"
        )));
    }
    let suffix = trimmed
        .strip_prefix("FERRYX_MCP_")
        .or_else(|| trimmed.strip_prefix("MCP_"));
    let Some(suffix) = suffix else {
        return Err(HubError::message(format!(
            "disallowed MCP env var `{name}`: only FERRYX_MCP_* or MCP_* variables are permitted"
        )));
    };
    if suffix.is_empty()
        || !suffix
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
    {
        return Err(HubError::message(format!(
            "invalid MCP env var `{name}`: expected ^FERRYX_MCP_[A-Z0-9_]+$ or ^MCP_[A-Z0-9_]+$"
        )));
    }
    if looks_like_secret(trimmed) {
        return Err(HubError::message(
            "byok_env_var must be an environment variable name, not a raw secret",
        ));
    }
    Ok(())
}

type McpServerRow = (
    String,
    String,
    String,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    i64,
    String,
    String,
);

fn row_to_view(row: McpServerRow) -> Result<McpServerView> {
    Ok(McpServerView {
        id: row.0,
        name: row.1,
        url: row.2,
        auth_scheme: McpAuthScheme::parse(&row.3)?,
        byok_env_var: row.4,
        discovery_url: row.5,
        oauth_state: row.6,
        enabled: row.7 != 0,
        created_at: row.8,
        updated_at: row.9,
    })
}

/// Validates and normalizes an [`UpsertMcpServerInput`] before DB or external provisioning.
fn validate_upsert_input(
    input: &UpsertMcpServerInput,
) -> Result<(String, String, Option<String>, Option<String>)> {
    let name = input.name.trim();
    if name.is_empty() || name.len() > 128 {
        return Err(HubError::message(
            "MCP server name must be between 1 and 128 characters",
        ));
    }
    if looks_like_secret(name) {
        return Err(HubError::message(
            "MCP server name must not contain credential-like data",
        ));
    }
    let normalized_url =
        crate::ssrf::validate_public_http_url_syntax(input.url.trim())?.to_string();
    let byok_env_var = match input.byok_env_var.as_deref().map(str::trim) {
        Some(raw) if !raw.is_empty() => {
            validate_mcp_env_var(raw)?;
            Some(raw.to_owned())
        }
        _ => None,
    };
    let discovery_url = match input.discovery_url.as_deref().map(str::trim) {
        Some(raw) if !raw.is_empty() => {
            Some(crate::ssrf::validate_public_http_url_syntax(raw)?.to_string())
        }
        _ => None,
    };
    Ok((name.to_owned(), normalized_url, byok_env_var, discovery_url))
}

/// Lists all registered external MCP servers ordered by name.
pub async fn list_mcp_servers(pool: &SqlitePool) -> Result<Vec<McpServerView>> {
    let rows: Vec<McpServerRow> = sqlx::query_as(
        "SELECT id, name, url, auth_scheme, byok_env_var, discovery_url, oauth_state,
                enabled, created_at, updated_at
           FROM supervisor_mcp_servers
          ORDER BY name ASC, id ASC",
    )
    .fetch_all(pool)
    .await?;
    rows.into_iter().map(row_to_view).collect()
}

/// Fetches a single external MCP server by `id`.
pub async fn get_mcp_server(pool: &SqlitePool, id: &str) -> Result<Option<McpServerView>> {
    let row: Option<McpServerRow> = sqlx::query_as(
        "SELECT id, name, url, auth_scheme, byok_env_var, discovery_url, oauth_state,
                enabled, created_at, updated_at
           FROM supervisor_mcp_servers
          WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?;
    row.map(row_to_view).transpose()
}

/// Inserts or updates an external MCP server after enforcing SSRF URL validation and the strict
/// `FERRYX_MCP_*` / `MCP_*` environment variable allowlist.
pub async fn upsert_mcp_server(
    pool: &SqlitePool,
    input: UpsertMcpServerInput,
) -> Result<McpServerView> {
    let (name, url, byok_env_var, discovery_url) = validate_upsert_input(&input)?;
    let id = input
        .id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("mcp-{}", uuid::Uuid::new_v4()));
    let now = now_rfc3339();

    let mut tx = pool.begin_write().await?;
    sqlx::query(
        "INSERT INTO supervisor_mcp_servers
            (id, name, url, auth_scheme, byok_env_var, discovery_url, enabled,
             created_at, updated_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT(id) DO UPDATE SET
            name = excluded.name,
            url = excluded.url,
            auth_scheme = excluded.auth_scheme,
            byok_env_var = excluded.byok_env_var,
            discovery_url = excluded.discovery_url,
            enabled = excluded.enabled,
            updated_at = excluded.updated_at",
    )
    .bind(&id)
    .bind(&name)
    .bind(&url)
    .bind(input.auth_scheme.as_str())
    .bind(&byok_env_var)
    .bind(&discovery_url)
    .bind(if input.enabled { 1_i64 } else { 0_i64 })
    .bind(&now)
    .bind(&now)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;

    get_mcp_server(pool, &id)
        .await?
        .ok_or_else(|| HubError::message("saved MCP server could not be read back"))
}

/// Deletes an external MCP server by `id`, returning `true` when a row was removed.
pub async fn delete_mcp_server(pool: &SqlitePool, id: &str) -> Result<bool> {
    let mut tx = pool.begin_write().await?;
    let res = sqlx::query("DELETE FROM supervisor_mcp_servers WHERE id = ?")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(res.rows_affected() > 0)
}

/// Returns `true` if `oauth_state` represents an in-progress OAuth attempt (`initiated`,
/// `initializing`, or `pending`) whose `initiated_at` timestamp is missing/unparseable or at
/// least [`ABANDONED_OAUTH_TTL_SECS`] (600s) older than `now`.
pub fn is_abandoned_oauth(
    oauth_state: Option<&str>,
    initiated_at: Option<&str>,
    now: DateTime<Utc>,
) -> bool {
    let Some(state) = oauth_state.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    let in_progress = matches!(
        state.to_ascii_lowercase().as_str(),
        "initiated" | "initializing" | "pending"
    );
    if !in_progress {
        return false;
    }
    let Some(raw_ts) = initiated_at.map(str::trim).filter(|s| !s.is_empty()) else {
        return true;
    };
    let Ok(started) = DateTime::parse_from_rfc3339(raw_ts) else {
        return true;
    };
    (now - started.with_timezone(&Utc)).num_seconds() >= ABANDONED_OAUTH_TTL_SECS
}

/// Clears `oauth_state` and `oauth_initiated_at` on every `supervisor_mcp_servers` row whose
/// in-progress OAuth attempt has exceeded [`ABANDONED_OAUTH_TTL_SECS`], returning the number of
/// rows cleaned.
pub async fn gc_abandoned_oauth(pool: &SqlitePool, now: DateTime<Utc>) -> Result<u64> {
    let mut tx = pool.begin_write().await?;
    let rows: Vec<(String, Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT id, oauth_state, oauth_initiated_at
           FROM supervisor_mcp_servers
          WHERE oauth_state IS NOT NULL",
    )
    .fetch_all(&mut *tx)
    .await?;

    let now_str = now.to_rfc3339();
    let mut cleaned = 0_u64;
    for (id, state, initiated_at) in rows {
        if is_abandoned_oauth(state.as_deref(), initiated_at.as_deref(), now) {
            let res = sqlx::query(
                "UPDATE supervisor_mcp_servers
                    SET oauth_state = NULL,
                        oauth_initiated_at = NULL,
                        updated_at = ?
                  WHERE id = ?",
            )
            .bind(&now_str)
            .bind(&id)
            .execute(&mut *tx)
            .await?;
            cleaned += res.rows_affected();
        }
    }
    tx.commit().await?;
    Ok(cleaned)
}

#[cfg(feature = "hub-mcp-client")]
mod remote_client {
    use std::future::Future;
    use std::time::Duration;

    use serde::{Deserialize, Serialize};
    use serde_json::{json, Value};
    use sqlx::SqlitePool;

    use super::{
        delete_mcp_server, get_mcp_server, upsert_mcp_server, validate_mcp_env_var,
        validate_upsert_input, McpAuthScheme, McpServerView, UpsertMcpServerInput,
    };
    use crate::effect::{requires_always_ask, Effect};
    use crate::error::{HubError, Result};
    use crate::ssrf::{
        build_ssrf_safe_client, fetch_with_ssrf_redirects, validate_public_http_url_syntax,
    };

    const MCP_HTTP_TIMEOUT: Duration = Duration::from_secs(30);
    const MAX_MCP_DISCOVERY_BYTES: usize = 256 * 1024;
    const MAX_MCP_RPC_BYTES: usize = 2 * 1024 * 1024;
    const MAX_MCP_TOOL_OUTPUT_CHARS: usize = 8_000;

    /// RFC 8414 OAuth Authorization Server metadata returned by `.well-known/oauth-authorization-server`.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "snake_case")]
    pub struct OAuthServerMetadata {
        pub issuer: String,
        pub authorization_endpoint: String,
        pub token_endpoint: String,
        #[serde(default)]
        pub registration_endpoint: Option<String>,
    }

    /// Tool definition returned by a remote MCP server's `tools/list` method.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct RemoteMcpTool {
        pub name: String,
        #[serde(default)]
        pub description: Option<String>,
        #[serde(default = "default_input_schema")]
        pub input_schema: Value,
    }

    fn default_input_schema() -> Value {
        json!({})
    }

    fn resolve_mcp_api_key(server: &McpServerView) -> Result<Option<String>> {
        match server.auth_scheme {
            McpAuthScheme::NoAuth => Ok(None),
            McpAuthScheme::ApiKey | McpAuthScheme::DcrOauth => {
                let Some(env_var) = server
                    .byok_env_var
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    if server.auth_scheme == McpAuthScheme::ApiKey {
                        return Err(HubError::message(format!(
                            "MCP server `{}` uses api_key auth but has no byok_env_var configured",
                            server.name
                        )));
                    }
                    return Ok(None);
                };
                validate_mcp_env_var(env_var)?;
                let value = crate::hub_env::var(env_var).map_err(|_| {
                    HubError::message(format!(
                        "MCP server `{}` requires environment variable `{env_var}` to be set",
                        server.name
                    ))
                })?;
                let trimmed = value.trim();
                if trimmed.is_empty() {
                    return Err(HubError::message(format!(
                        "MCP server `{}` environment variable `{env_var}` is empty",
                        server.name
                    )));
                }
                Ok(Some(trimmed.to_owned()))
            }
        }
    }

    /// Fetches and validates RFC 8414 OAuth server metadata using an SSRF-pinned client.
    pub async fn discover_oauth_metadata(
        server_url: &str,
        discovery_url: Option<&str>,
    ) -> Result<OAuthServerMetadata> {
        let target_url = match discovery_url.map(str::trim).filter(|s| !s.is_empty()) {
            Some(explicit) => validate_public_http_url_syntax(explicit)?,
            None => {
                let base = validate_public_http_url_syntax(server_url.trim())?;
                let mut well_known = base.clone();
                well_known.set_path("/.well-known/oauth-authorization-server");
                well_known.set_query(None);
                well_known.set_fragment(None);
                validate_public_http_url_syntax(well_known.as_str())?
            }
        };

        let client = build_ssrf_safe_client(MCP_HTTP_TIMEOUT)?;
        let req = client
            .get(target_url)
            .header(reqwest::header::ACCEPT, "application/json")
            .build()
            .map_err(|error| {
                HubError::message(format!("build OAuth discovery request: {error}"))
            })?;
        let resp = fetch_with_ssrf_redirects(&client, req, MAX_MCP_DISCOVERY_BYTES).await?;
        if !(200..300).contains(&resp.status) {
            return Err(HubError::message(format!(
                "OAuth metadata discovery returned HTTP {} from {}",
                resp.status, resp.final_url
            )));
        }
        let metadata: OAuthServerMetadata =
            serde_json::from_slice(&resp.body).map_err(|error| {
                HubError::message(format!("invalid OAuth server metadata JSON: {error}"))
            })?;
        // Validate discovered endpoints to prevent metadata-redirected SSRF.
        validate_public_http_url_syntax(&metadata.authorization_endpoint)?;
        validate_public_http_url_syntax(&metadata.token_endpoint)?;
        if let Some(reg) = metadata.registration_endpoint.as_deref() {
            validate_public_http_url_syntax(reg)?;
        }
        Ok(metadata)
    }

    async fn send_mcp_jsonrpc(
        server: &McpServerView,
        method: &str,
        params: Value,
    ) -> Result<Value> {
        if !server.enabled {
            return Err(HubError::message(format!(
                "MCP server `{}` is disabled",
                server.name
            )));
        }
        let endpoint = validate_public_http_url_syntax(server.url.trim())?;
        let api_key = resolve_mcp_api_key(server)?;
        let client = build_ssrf_safe_client(MCP_HTTP_TIMEOUT)?;

        let payload = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": method,
            "params": params,
        });
        let body = serde_json::to_vec(&payload)
            .map_err(|error| HubError::message(format!("encode MCP JSON-RPC payload: {error}")))?;

        let mut builder = client
            .post(endpoint)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .header(reqwest::header::ACCEPT, "application/json")
            .body(body);
        if let Some(token) = api_key {
            builder = builder.header(reqwest::header::AUTHORIZATION, format!("Bearer {token}"));
        }
        let req = builder
            .build()
            .map_err(|error| HubError::message(format!("build MCP request: {error}")))?;
        let resp = fetch_with_ssrf_redirects(&client, req, MAX_MCP_RPC_BYTES).await?;
        if !(200..300).contains(&resp.status) {
            return Err(HubError::message(format!(
                "MCP server `{}` returned HTTP {} for `{method}`",
                server.name, resp.status
            )));
        }
        let envelope: Value = serde_json::from_slice(&resp.body).map_err(|error| {
            HubError::message(format!(
                "MCP server `{}` returned invalid JSON for `{method}`: {error}",
                server.name
            ))
        })?;
        if let Some(err) = envelope.get("error").filter(|v| !v.is_null()) {
            let msg = err
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("remote MCP JSON-RPC error");
            return Err(HubError::message(format!(
                "MCP server `{}` error on `{method}`: {msg}",
                server.name
            )));
        }
        envelope.get("result").cloned().ok_or_else(|| {
            HubError::message(format!(
                "MCP server `{}` response missing `result` for `{method}`",
                server.name
            ))
        })
    }

    /// Queries a remote MCP server's `tools/list` endpoint and validates that all tool names are
    /// unique via [`crate::tools::validate_unique_tool_names`].
    pub async fn list_remote_tools(server: &McpServerView) -> Result<Vec<RemoteMcpTool>> {
        let result = send_mcp_jsonrpc(server, "tools/list", json!({})).await?;
        let raw_tools = result
            .get("tools")
            .and_then(Value::as_array)
            .ok_or_else(|| {
                HubError::message(format!(
                    "MCP server `{}` `tools/list` response missing `tools` array",
                    server.name
                ))
            })?;
        let mut tools = Vec::with_capacity(raw_tools.len());
        for entry in raw_tools {
            let tool: RemoteMcpTool = serde_json::from_value(entry.clone()).map_err(|error| {
                HubError::message(format!(
                    "invalid tool descriptor from MCP server `{}`: {error}",
                    server.name
                ))
            })?;
            tools.push(tool);
        }
        let _ =
            crate::tools::validate_unique_tool_names(tools.iter().map(|tool| tool.name.as_str()))
                .map_err(|error| HubError::message(error.to_string()))?;
        Ok(tools)
    }

    /// Executes a remote MCP tool via `tools/call`, gating mutating / always-ask effects through
    /// [`crate::effect::requires_always_ask`] and framing untrusted outputs via
    /// [`crate::webhooks::format_untrusted_event_payload`].
    pub async fn call_remote_tool(
        server: &McpServerView,
        tool_name: &str,
        arguments: Value,
        effect: Effect,
        tainted: bool,
        approved: bool,
    ) -> Result<String> {
        let trimmed_tool = tool_name.trim();
        if trimmed_tool.is_empty() {
            return Err(HubError::message("MCP tool name must not be empty"));
        }
        let mutating = !matches!(effect, Effect::Read | Effect::Draft);
        if !approved && (requires_always_ask(effect, tainted) || mutating) {
            return Err(HubError::message(format!(
                "MCP tool `{trimmed_tool}` on `{}` with effect `{}` requires owner approval before execution",
                server.name,
                effect.as_str()
            )));
        }

        let result = send_mcp_jsonrpc(
            server,
            "tools/call",
            json!({
                "name": trimmed_tool,
                "arguments": arguments,
            }),
        )
        .await?;

        let raw_output = extract_mcp_call_output(&result);
        Ok(crate::webhooks::format_untrusted_event_payload(
            "mcp",
            &format!("{}:{trimmed_tool}", server.name),
            &raw_output,
            MAX_MCP_TOOL_OUTPUT_CHARS,
        ))
    }

    fn extract_mcp_call_output(result: &Value) -> String {
        if let Some(items) = result.get("content").and_then(Value::as_array) {
            let texts: Vec<&str> = items
                .iter()
                .filter_map(|item| item.get("text").and_then(Value::as_str))
                .collect();
            if !texts.is_empty() {
                return texts.join("\n");
            }
        }
        serde_json::to_string(result).unwrap_or_default()
    }

    /// External-First delete: deletes the remote/external MCP registration BEFORE removing the
    /// local SQLite row. If external cleanup fails, the local record stays intact so deletion can
    /// be retried safely without leaking orphaned external state.
    pub async fn delete_mcp_server_external_first<F, Fut>(
        pool: &SqlitePool,
        id: &str,
        delete_external: F,
    ) -> Result<bool>
    where
        F: FnOnce(McpServerView) -> Fut,
        Fut: Future<Output = Result<()>>,
    {
        let Some(existing) = get_mcp_server(pool, id).await? else {
            return Ok(false);
        };
        delete_external(existing).await?;
        delete_mcp_server(pool, id).await
    }

    /// Registers an external MCP server with compensating rollback: validates input locally,
    /// provisions the external resource, saves to SQLite, and invokes `rollback_external` if the
    /// local DB commit fails so external resources are never orphaned.
    pub async fn upsert_mcp_server_with_rollback<ExtF, ExtFut, RbF, RbFut, Handle>(
        pool: &SqlitePool,
        input: UpsertMcpServerInput,
        provision_external: ExtF,
        rollback_external: RbF,
    ) -> Result<McpServerView>
    where
        ExtF: FnOnce(&UpsertMcpServerInput) -> ExtFut,
        ExtFut: Future<Output = Result<Handle>>,
        RbF: FnOnce(Handle) -> RbFut,
        RbFut: Future<Output = Result<()>>,
    {
        // Fail fast on syntax/SSRF/allowlist errors before touching external state.
        let _ = validate_upsert_input(&input)?;
        let handle = provision_external(&input).await?;
        match upsert_mcp_server(pool, input).await {
            Ok(view) => Ok(view),
            Err(db_err) => {
                if let Err(rollback_err) = rollback_external(handle).await {
                    tracing::warn!(
                        %rollback_err,
                        "MCP external compensating rollback failed after DB error"
                    );
                }
                Err(db_err)
            }
        }
    }
}

#[cfg(feature = "hub-mcp-client")]
pub use remote_client::{
    call_remote_tool, delete_mcp_server_external_first, discover_oauth_metadata, list_remote_tools,
    upsert_mcp_server_with_rollback, OAuthServerMetadata, RemoteMcpTool,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_mcp_env_var_enforces_strict_allowlist() {
        for allowed in [
            "FERRYX_MCP_GITHUB_TOKEN",
            "FERRYX_MCP_API_KEY",
            "FERRYX_MCP_123",
            "MCP_LINEAR_KEY",
            "MCP_TOKEN_2",
        ] {
            assert!(
                validate_mcp_env_var(allowed).is_ok(),
                "{allowed} must be allowed"
            );
        }

        for rejected in [
            "",
            "   ",
            "MCP_",
            "FERRYX_MCP_",
            "SLACK_BOT_TOKEN",
            "SLACK_APP_TOKEN",
            "DISCORD_BOT_TOKEN",
            "ANTHROPIC_API_KEY",
            "OPENAI_API_KEY",
            "CLAUDE_CODE_OAUTH_TOKEN",
            "FERRYX_HUB_TELEGRAM_TOKEN",
            "AWS_SECRET_ACCESS_KEY",
            "SSH_AUTH_SOCK",
            "HTTPS_PROXY",
            "mcp_lowercase",
            "FERRYX_MCP_lower",
            "MCP_BAD-DASH",
            "MCP_KEY=secret",
            " MCP_PADDED",
        ] {
            assert!(
                validate_mcp_env_var(rejected).is_err(),
                "{rejected} must be rejected"
            );
        }
    }

    #[tokio::test]
    async fn upsert_mcp_server_enforces_ssrf_and_env_var_allowlist_and_crud_round_trip() {
        let pool = crate::storage::memory().await.unwrap();

        // SSRF metadata & loopback URLs must be refused.
        for bad_url in [
            "http://169.254.169.254/latest/meta-data/",
            "http://127.0.0.1:8080/mcp",
            "http://localhost:3000/mcp",
            "http://10.0.0.5/mcp",
            "http://metadata.google.internal/computeMetadata/v1/",
            "file:///etc/passwd",
        ] {
            let err = upsert_mcp_server(
                &pool,
                UpsertMcpServerInput {
                    id: None,
                    name: "bad-ssrf".to_owned(),
                    url: bad_url.to_owned(),
                    auth_scheme: McpAuthScheme::NoAuth,
                    byok_env_var: None,
                    discovery_url: None,
                    enabled: true,
                },
            )
            .await
            .unwrap_err();
            assert!(
                !err.to_string().is_empty(),
                "SSRF URL {bad_url} must be rejected"
            );
        }

        // Disallowed env var must be refused.
        assert!(upsert_mcp_server(
            &pool,
            UpsertMcpServerInput {
                id: None,
                name: "bad-env".to_owned(),
                url: "https://mcp.example.com/rpc".to_owned(),
                auth_scheme: McpAuthScheme::ApiKey,
                byok_env_var: Some("SLACK_BOT_TOKEN".to_owned()),
                discovery_url: None,
                enabled: true,
            },
        )
        .await
        .is_err());

        // Disallowed SSRF discovery_url must also be refused.
        assert!(upsert_mcp_server(
            &pool,
            UpsertMcpServerInput {
                id: None,
                name: "bad-discovery".to_owned(),
                url: "https://mcp.example.com/rpc".to_owned(),
                auth_scheme: McpAuthScheme::DcrOauth,
                byok_env_var: None,
                discovery_url: Some("http://169.254.169.254/latest/meta-data/".to_owned()),
                enabled: true,
            },
        )
        .await
        .is_err());

        // Valid public server round-trips cleanly.
        let created = upsert_mcp_server(
            &pool,
            UpsertMcpServerInput {
                id: Some("mcp-github".to_owned()),
                name: "GitHub MCP".to_owned(),
                url: "https://mcp.example.com/v1".to_owned(),
                auth_scheme: McpAuthScheme::ApiKey,
                byok_env_var: Some("FERRYX_MCP_GITHUB_KEY".to_owned()),
                discovery_url: None,
                enabled: true,
            },
        )
        .await
        .unwrap();
        assert_eq!(created.id, "mcp-github");
        assert_eq!(created.auth_scheme, McpAuthScheme::ApiKey);
        assert_eq!(
            created.byok_env_var.as_deref(),
            Some("FERRYX_MCP_GITHUB_KEY")
        );
        assert!(created.enabled);

        let listed = list_mcp_servers(&pool).await.unwrap();
        assert_eq!(listed, vec![created.clone()]);

        assert!(delete_mcp_server(&pool, "mcp-github").await.unwrap());
        assert!(!delete_mcp_server(&pool, "mcp-github").await.unwrap());
        assert!(list_mcp_servers(&pool).await.unwrap().is_empty());
    }

    #[test]
    fn is_abandoned_oauth_checks_state_and_600s_ttl() {
        let now = DateTime::parse_from_rfc3339("2026-12-25T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let fresh = (now - chrono::Duration::seconds(ABANDONED_OAUTH_TTL_SECS - 1)).to_rfc3339();
        let exact_ttl = (now - chrono::Duration::seconds(ABANDONED_OAUTH_TTL_SECS)).to_rfc3339();
        let stale = (now - chrono::Duration::seconds(ABANDONED_OAUTH_TTL_SECS + 60)).to_rfc3339();

        assert!(!is_abandoned_oauth(None, Some(&stale), now));
        assert!(!is_abandoned_oauth(Some("connected"), Some(&stale), now));
        assert!(!is_abandoned_oauth(Some("initiated"), Some(&fresh), now));
        assert!(is_abandoned_oauth(Some("initiated"), Some(&exact_ttl), now));
        assert!(is_abandoned_oauth(Some("INITIALIZING"), Some(&stale), now));
        assert!(is_abandoned_oauth(Some("pending"), Some(&stale), now));
        assert!(is_abandoned_oauth(Some("initiated"), None, now));
        assert!(is_abandoned_oauth(
            Some("initiated"),
            Some("not-a-date"),
            now
        ));
    }

    #[tokio::test]
    async fn gc_abandoned_oauth_clears_only_expired_pending_attempts() {
        let pool = crate::storage::memory().await.unwrap();
        let now = DateTime::parse_from_rfc3339("2026-12-25T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let stale_ts = (now - chrono::Duration::seconds(900)).to_rfc3339();
        let fresh_ts = (now - chrono::Duration::seconds(120)).to_rfc3339();

        for (id, name, state, ts) in [
            (
                "mcp-stale-1",
                "stale-1",
                Some("initiated"),
                Some(stale_ts.as_str()),
            ),
            (
                "mcp-stale-2",
                "stale-2",
                Some("initializing"),
                Some(stale_ts.as_str()),
            ),
            (
                "mcp-fresh",
                "fresh",
                Some("initiated"),
                Some(fresh_ts.as_str()),
            ),
            (
                "mcp-done",
                "done",
                Some("connected"),
                Some(stale_ts.as_str()),
            ),
        ] {
            sqlx::query(
                "INSERT INTO supervisor_mcp_servers
                    (id, name, url, auth_scheme, oauth_state, oauth_initiated_at, enabled, created_at, updated_at)
                 VALUES (?, ?, 'https://mcp.example.com/rpc', 'dcr_oauth', ?, ?, 1, ?, ?)",
            )
            .bind(id)
            .bind(name)
            .bind(state)
            .bind(ts)
            .bind(&stale_ts)
            .bind(&stale_ts)
            .execute(&pool)
            .await
            .unwrap();
        }

        let cleaned = gc_abandoned_oauth(&pool, now).await.unwrap();
        assert_eq!(cleaned, 2);
        // Second GC is a no-op.
        assert_eq!(gc_abandoned_oauth(&pool, now).await.unwrap(), 0);

        assert_eq!(
            get_mcp_server(&pool, "mcp-stale-1")
                .await
                .unwrap()
                .unwrap()
                .oauth_state,
            None
        );
        assert_eq!(
            get_mcp_server(&pool, "mcp-stale-2")
                .await
                .unwrap()
                .unwrap()
                .oauth_state,
            None
        );
        assert_eq!(
            get_mcp_server(&pool, "mcp-fresh")
                .await
                .unwrap()
                .unwrap()
                .oauth_state
                .as_deref(),
            Some("initiated")
        );
        assert_eq!(
            get_mcp_server(&pool, "mcp-done")
                .await
                .unwrap()
                .unwrap()
                .oauth_state
                .as_deref(),
            Some("connected")
        );
    }

    #[cfg(feature = "hub-mcp-client")]
    #[tokio::test]
    async fn call_remote_tool_gates_mutating_and_tainted_effects() {
        let server = McpServerView {
            id: "mcp-1".to_owned(),
            name: "test-mcp".to_owned(),
            url: "https://mcp.example.com/rpc".to_owned(),
            auth_scheme: McpAuthScheme::NoAuth,
            byok_env_var: None,
            discovery_url: None,
            oauth_state: None,
            enabled: true,
            created_at: "2026-12-25T00:00:00Z".to_owned(),
            updated_at: "2026-12-25T00:00:00Z".to_owned(),
        };

        for (effect, tainted) in [
            (crate::effect::Effect::Delete, false),
            (crate::effect::Effect::Spend, false),
            (crate::effect::Effect::ExternalSend, true),
            (crate::effect::Effect::WriteLocal, false),
        ] {
            let err = call_remote_tool(
                &server,
                "mutate_repo",
                serde_json::json!({}),
                effect,
                tainted,
                false,
            )
            .await
            .unwrap_err()
            .to_string();
            assert!(
                err.contains("requires owner approval"),
                "expected approval gate for {effect:?}, got: {err}"
            );
        }
    }

    #[cfg(feature = "hub-mcp-client")]
    #[tokio::test]
    async fn external_first_delete_and_compensating_rollback_behave_safely() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;

        let pool = crate::storage::memory().await.unwrap();
        let saved = upsert_mcp_server(
            &pool,
            UpsertMcpServerInput {
                id: Some("mcp-ext-1".to_owned()),
                name: "ext-one".to_owned(),
                url: "https://mcp.example.com/v1".to_owned(),
                auth_scheme: McpAuthScheme::NoAuth,
                byok_env_var: None,
                discovery_url: None,
                enabled: true,
            },
        )
        .await
        .unwrap();

        // Failing external delete keeps the local row intact.
        assert!(
            delete_mcp_server_external_first(&pool, &saved.id, |_| async {
                Err(HubError::message("external delete failed"))
            })
            .await
            .is_err()
        );
        assert!(get_mcp_server(&pool, &saved.id).await.unwrap().is_some());

        // Succeeding external delete removes the local row.
        assert!(
            delete_mcp_server_external_first(&pool, &saved.id, |_| async { Ok(()) })
                .await
                .unwrap()
        );
        assert!(get_mcp_server(&pool, &saved.id).await.unwrap().is_none());

        // Seed a server with duplicate unique name to force DB commit failure on rollback test.
        upsert_mcp_server(
            &pool,
            UpsertMcpServerInput {
                id: Some("mcp-existing".to_owned()),
                name: "unique-name".to_owned(),
                url: "https://mcp.example.com/v1".to_owned(),
                auth_scheme: McpAuthScheme::NoAuth,
                byok_env_var: None,
                discovery_url: None,
                enabled: true,
            },
        )
        .await
        .unwrap();

        let rolled_back = Arc::new(AtomicBool::new(false));
        let rb_flag = rolled_back.clone();
        let err = upsert_mcp_server_with_rollback(
            &pool,
            UpsertMcpServerInput {
                id: Some("mcp-conflict".to_owned()),
                name: "unique-name".to_owned(),
                url: "https://mcp.example.com/v2".to_owned(),
                auth_scheme: McpAuthScheme::NoAuth,
                byok_env_var: None,
                discovery_url: None,
                enabled: true,
            },
            |_| async { Ok("ext-handle-42".to_owned()) },
            move |handle| {
                let flag = rb_flag.clone();
                async move {
                    assert_eq!(handle, "ext-handle-42");
                    flag.store(true, Ordering::SeqCst);
                    Ok(())
                }
            },
        )
        .await;
        assert!(err.is_err());
        assert!(
            rolled_back.load(Ordering::SeqCst),
            "compensating rollback must run when SQLite commit fails"
        );
    }
}
