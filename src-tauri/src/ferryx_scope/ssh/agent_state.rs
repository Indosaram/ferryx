use serde::{Deserialize, Serialize};
use serde_json::Value;
#[cfg(test)]
use std::time::Duration;
use std::{
    collections::HashMap,
    net::TcpListener,
    sync::{Arc, Condvar, Mutex},
};

use super::Output;

/// Largest report one connection may send before it is dropped.
pub const MAX_REPORT_BYTES: usize = 16 * 1024;
/// How long one report connection may stay open.
pub const TOTAL_DEADLINE: std::time::Duration = std::time::Duration::from_secs(2);
/// Most report connections read at once; further ones are closed unread.
pub const MAX_CONCURRENT_HANDLERS: usize = 32;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentStateSnapshot {
    pub revision: u64,
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_session: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl AgentStateSnapshot {
    pub fn to_response_json(&self) -> Value {
        let mut map = serde_json::Map::new();
        map.insert("revision".into(), Value::String(self.revision.to_string()));
        map.insert("state".into(), Value::String(self.state.clone()));
        if let Some(agent) = &self.agent {
            map.insert("agent".into(), Value::String(agent.clone()));
        }
        if let Some(provider_session) = &self.provider_session {
            map.insert("providerSession".into(), provider_session.clone());
        }
        if let Some(detail) = &self.detail {
            map.insert("detail".into(), Value::String(detail.clone()));
        }
        Value::Object(map)
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AgentStateWireReport {
    #[serde(rename = "type")]
    msg_type: String,
    session_id: String,
    state: String,
    #[serde(default)]
    agent: Option<String>,
    #[serde(default)]
    provider_session: Option<Value>,
    #[serde(default)]
    detail: Option<String>,
    #[serde(default)]
    token: Option<String>,
}

struct SessionRegistration {
    token: String,
    output: Arc<(Mutex<Output>, Condvar)>,
}

pub struct AgentStateServer {
    port: u16,
    /// Taken once by the helper's event loop, which accepts and reads every report.
    listener: Mutex<Option<TcpListener>>,
    registry: Mutex<HashMap<String, SessionRegistration>>,
}

impl AgentStateServer {
    pub fn bind() -> Result<Self, String> {
        let listener = TcpListener::bind("127.0.0.1:0")
            .map_err(|e| format!("Failed to bind TCP listener: {e}"))?;
        let port = listener
            .local_addr()
            .map_err(|e| format!("Failed to read local port: {e}"))?
            .port();
        listener
            .set_nonblocking(true)
            .map_err(|e| format!("Failed to configure TCP listener: {e}"))?;
        Ok(Self {
            port,
            listener: Mutex::new(Some(listener)),
            registry: Mutex::new(HashMap::new()),
        })
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    /// Serves reports on a listener this process already owns: the one an in-place upgrade
    /// kept open, so sessions keep reporting to the port in their environment.
    #[cfg(unix)]
    pub(crate) fn from_listener(listener: TcpListener) -> Result<Self, String> {
        let port = listener
            .local_addr()
            .map_err(|e| format!("Failed to read local port: {e}"))?
            .port();
        listener
            .set_nonblocking(true)
            .map_err(|e| format!("Failed to configure TCP listener: {e}"))?;
        Ok(Self {
            port,
            listener: Mutex::new(Some(listener)),
            registry: Mutex::new(HashMap::new()),
        })
    }

    /// Every registered session and its report token, for an in-place upgrade to carry over.
    #[cfg(unix)]
    pub(super) fn registrations(&self) -> Vec<(String, String)> {
        self.registry
            .lock()
            .map(|reg| {
                reg.iter()
                    .map(|(id, registration)| (id.clone(), registration.token.clone()))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// The non-blocking report listener, for the event loop that serves it.
    pub(crate) fn take_listener(&self) -> Option<TcpListener> {
        self.listener
            .lock()
            .ok()
            .and_then(|mut listener| listener.take())
    }

    /// Registers the report endpoint for one PTY session.
    ///
    /// `pub(super)` on purpose: this is helper-internal plumbing, and a wider item
    /// visibility would expose the helper-owned `Output` guard type in a crate-visible
    /// signature (private-interface lint). The helper module and its test children are
    /// the only callers.
    pub(super) fn register(
        &self,
        session_id: &str,
        token: &str,
        output: Arc<(Mutex<Output>, Condvar)>,
    ) {
        if let Ok(mut reg) = self.registry.lock() {
            reg.insert(
                session_id.to_string(),
                SessionRegistration {
                    token: token.to_string(),
                    output,
                },
            );
        }
    }

    pub fn rollback(&self, session_id: &str) {
        if let Ok(mut reg) = self.registry.lock() {
            reg.remove(session_id);
        }
    }

    pub fn revoke(&self, session_id: &str) {
        if let Ok(mut reg) = self.registry.lock() {
            reg.remove(session_id);
        }
    }

    #[cfg(test)]
    pub fn is_registered(&self, session_id: &str) -> bool {
        self.registry
            .lock()
            .map(|reg| reg.contains_key(session_id))
            .unwrap_or(false)
    }

    #[cfg(test)]
    pub fn get_token(&self, session_id: &str) -> Option<String> {
        self.registry
            .lock()
            .ok()
            .and_then(|reg| reg.get(session_id).map(|r| r.token.clone()))
    }

    /// Test seam: block until the report ingested for `session_id` reached at least
    /// `revision`. This waits on the session's own report condvar — the same signal the
    /// ingest path notifies — so a test awaits the exact report instead of racing later
    /// `pty.read` calls against accept timing.
    #[cfg(test)]
    pub(crate) fn wait_for_agent_revision_for_test(
        &self,
        session_id: &str,
        revision: u64,
        timeout: Duration,
    ) -> bool {
        let output = match self.registry.lock() {
            Ok(registry) => match registry.get(session_id) {
                Some(registration) => registration.output.clone(),
                None => return false,
            },
            Err(_) => return false,
        };
        let (lock, signal) = &*output;
        let state = match lock.lock() {
            Ok(state) => state,
            Err(_) => return false,
        };
        // Bind the wait result to a local: the guard it returns borrows `output`, and as a
        // tail-expression temporary its drop scope would outlive the `Arc` local that owns
        // the mutex and condvar (E0597).
        let (state, _) = match signal
            .wait_timeout_while(state, timeout, |state| state.agent_revision < revision)
        {
            Ok(result) => result,
            Err(_) => return false,
        };
        state.agent_revision >= revision
    }

    /// Applies one report: the bytes one connection sent, up to and including the first
    /// newline. Anything malformed, unauthenticated or for an exited pane is dropped.
    pub(crate) fn ingest(&self, buf: &[u8]) {
        if !buf.contains(&b'\n') {
            return;
        }

        let line = match buf.split(|&b| b == b'\n').next() {
            Some(l) if !l.is_empty() => l,
            _ => return,
        };

        let report: AgentStateWireReport = match serde_json::from_slice(line) {
            Ok(r) => r,
            Err(_) => return,
        };

        if report.msg_type != "agentState" {
            return;
        }

        if !matches!(report.state.as_str(), "idle" | "working" | "blocked") {
            return;
        }

        let token = match &report.token {
            Some(t) if !t.is_empty() => t,
            _ => return,
        };

        let output = {
            let guard = match self.registry.lock() {
                Ok(g) => g,
                Err(_) => return,
            };
            match guard.get(&report.session_id) {
                Some(reg) if reg.token == *token => reg.output.clone(),
                _ => return,
            }
        };

        let (lock, signal) = &*output;
        let mut out = match lock.lock() {
            Ok(o) => o,
            Err(_) => return,
        };

        if out.exited {
            return;
        }

        let next_revision = match out.agent_revision.checked_add(1) {
            Some(rev) => rev.max(1),
            None => return,
        };

        out.agent_revision = next_revision;
        out.agent_state = Some(AgentStateSnapshot {
            revision: next_revision,
            state: report.state,
            agent: report.agent,
            provider_session: report.provider_session,
            detail: report.detail,
        });
        signal.notify_all();
    }
}

pub struct AgentRegistrationGuard {
    server: Arc<AgentStateServer>,
    session_id: String,
    defused: bool,
}

impl AgentRegistrationGuard {
    pub fn new(server: Arc<AgentStateServer>, session_id: String) -> Self {
        Self {
            server,
            session_id,
            defused: false,
        }
    }

    pub fn defuse(&mut self) {
        self.defused = true;
    }
}

impl Drop for AgentRegistrationGuard {
    fn drop(&mut self) {
        if !self.defused {
            self.server.rollback(&self.session_id);
        }
    }
}
