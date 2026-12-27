use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

pub const MAX_AUDIT_ENTRIES: usize = 200;
const REDACTED_VALUE: &str = "[REDACTED]";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum McpAuditOutcome {
    Success,
    Error,
    Rejected,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpAuditEntry {
    pub id: String,
    pub timestamp_ms: u64,
    pub client_name: String,
    pub tool_name: String,
    pub arguments_redacted: Value,
    pub outcome: McpAuditOutcome,
    pub duration_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
}

impl McpAuditEntry {
    pub fn new(
        client_name: impl Into<String>,
        tool_name: impl Into<String>,
        raw_arguments: &Value,
        outcome: McpAuditOutcome,
        duration_ms: u64,
        error_code: Option<String>,
    ) -> Self {
        let timestamp_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        Self {
            id: uuid::Uuid::new_v4().to_string(),
            timestamp_ms,
            client_name: client_name.into(),
            tool_name: tool_name.into(),
            arguments_redacted: redact_arguments(raw_arguments),
            outcome,
            duration_ms,
            error_code,
        }
    }
}

pub fn is_secret_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    lower.contains("token")
        || lower.contains("password")
        || lower.contains("secret")
        || lower.contains("authorization")
        || lower.contains("apikey")
        || lower.contains("api_key")
        || lower == "key"
        || lower.ends_with("_key")
        || lower.ends_with("-key")
}

/// Recursively redact secret-like keys from JSON arguments before storing or returning them.
pub fn redact_arguments(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut out = Map::with_capacity(map.len());
            for (k, v) in map {
                if is_secret_key(k) {
                    out.insert(k.clone(), Value::String(REDACTED_VALUE.to_string()));
                } else {
                    out.insert(k.clone(), redact_arguments(v));
                }
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(redact_arguments).collect()),
        other => other.clone(),
    }
}

#[derive(Clone, Default)]
pub struct McpAuditLog {
    inner: Arc<RwLock<VecDeque<McpAuditEntry>>>,
}

impl McpAuditLog {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record(&self, entry: McpAuditEntry) {
        let mut entries = self.inner.write();
        while entries.len() >= MAX_AUDIT_ENTRIES {
            entries.pop_front();
        }
        entries.push_back(entry);
    }

    /// Return recent audit entries newest-first.
    pub fn list(&self, limit: Option<usize>) -> Vec<McpAuditEntry> {
        let entries = self.inner.read();
        let cap = limit.unwrap_or(MAX_AUDIT_ENTRIES).min(MAX_AUDIT_ENTRIES);
        entries.iter().rev().take(cap).cloned().collect()
    }

    pub fn clear(&self) {
        self.inner.write().clear();
    }

    pub fn len(&self) -> usize {
        self.inner.read().len()
    }

    pub fn is_empty(&self) -> bool {
        self.inner.read().is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn redacts_secret_keys_recursively_and_preserves_safe_keys() {
        let input = json!({
            "workspaceId": "ws-1",
            "token": "super-secret-token",
            "apiKey": "sk-123",
            "nested": {
                "authorization": "Bearer xyz",
                "password": "pw",
                "secretValue": "shh",
                "key": "raw-key",
                "data": "echo hello"
            },
            "items": [
                { "access_key": "AKIA", "name": "ok" }
            ]
        });
        let redacted = redact_arguments(&input);
        assert_eq!(redacted["workspaceId"], "ws-1");
        assert_eq!(redacted["token"], REDACTED_VALUE);
        assert_eq!(redacted["apiKey"], REDACTED_VALUE);
        assert_eq!(redacted["nested"]["authorization"], REDACTED_VALUE);
        assert_eq!(redacted["nested"]["password"], REDACTED_VALUE);
        assert_eq!(redacted["nested"]["secretValue"], REDACTED_VALUE);
        assert_eq!(redacted["nested"]["key"], REDACTED_VALUE);
        assert_eq!(redacted["nested"]["data"], "echo hello");
        assert_eq!(redacted["items"][0]["access_key"], REDACTED_VALUE);
        assert_eq!(redacted["items"][0]["name"], "ok");
    }

    #[test]
    fn ring_buffer_is_bounded_and_newest_first() {
        let log = McpAuditLog::new();
        for i in 0..(MAX_AUDIT_ENTRIES + 25) {
            log.record(McpAuditEntry::new(
                "test-client",
                format!("tool_{i}"),
                &json!({ "idx": i }),
                McpAuditOutcome::Success,
                1,
                None,
            ));
        }
        assert_eq!(log.len(), MAX_AUDIT_ENTRIES);
        let top = log.list(Some(3));
        assert_eq!(top.len(), 3);
        assert_eq!(top[0].tool_name, format!("tool_{}", MAX_AUDIT_ENTRIES + 24));
        log.clear();
        assert!(log.is_empty());
    }
}
