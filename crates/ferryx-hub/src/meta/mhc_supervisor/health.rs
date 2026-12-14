use super::*;

/// What `get_protocol_info` reported. `server_version` is informational only and never
/// compared (development builds report a placeholder).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProtocolInfo {
    pub protocol_version: u64,
    pub server_version: Option<String>,
    pub capabilities: Vec<String>,
}

pub fn parse_protocol_info(data: &Value) -> Result<ProtocolInfo, SupervisorFault> {
    let protocol_version = data
        .get("protocolVersion")
        .and_then(Value::as_u64)
        .filter(|version| *version >= 1)
        .ok_or_else(|| {
            SupervisorFault::protocol("get_protocol_info has no protocolVersion >= 1")
        })?;
    if data.get("mode").and_then(Value::as_str) != Some("multi") {
        return Err(SupervisorFault::protocol(
            "the engine is not a multi-session host",
        ));
    }
    let capabilities = data
        .get("capabilities")
        .and_then(Value::as_array)
        .ok_or_else(|| SupervisorFault::protocol("get_protocol_info has no capabilities list"))?
        .iter()
        .map(|name| {
            name.as_str()
                .map(str::to_owned)
                .ok_or_else(|| SupervisorFault::protocol("a capability is not a string"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(ProtocolInfo {
        protocol_version,
        server_version: data
            .get("serverVersion")
            .and_then(Value::as_str)
            .map(str::to_owned),
        capabilities,
    })
}

pub(super) fn request_fault(operation: &str, error: RequestError) -> SupervisorFault {
    match error {
        RequestError::Gone(reason) => SupervisorFault::engine_exited(&reason),
        RequestError::Timeout => SupervisorFault::timeout(operation),
        RequestError::Refused {
            command,
            error,
            code,
        } => SupervisorFault::from_refusal(&command, &error, code.as_deref()),
    }
}

/// Runtime state of the engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HealthState {
    Stopped,
    /// Another supervisor still owns the profile lock; the launch waits for it to end.
    Waiting,
    Ready,
    /// The hub ended the engine after an idle stretch and kept its sessions. Not a fault and
    /// not a backoff: the next owner message or waking event relaunches it.
    Sleeping,
    /// The last launch failed; [`SupervisorHealth::fault`] names why. No automatic action runs.
    Degraded,
    /// The engine exited; the next use relaunches it.
    Exited,
}

impl HealthState {
    /// The state may take new work: a ready engine serves it now, and a sleeping or cleanly
    /// exited one relaunches on the next use (a hub-chosen sleep or exit is not a fault).
    pub fn takes_new_work(self) -> bool {
        matches!(self, Self::Ready | Self::Sleeping | Self::Exited)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SupervisorHealth {
    pub state: HealthState,
    /// Increments with every successful launch.
    pub generation: u64,
    pub pid: Option<u32>,
    pub capabilities: Vec<String>,
    pub server_version: Option<String>,
    pub fault: Option<SupervisorFault>,
    /// Redacted exit reason of the last engine.
    pub detail: Option<String>,
    /// Decisions waiting for a free decision slot.
    pub queued_decisions: usize,
}

impl SupervisorHealth {
    pub(super) fn stopped() -> Self {
        Self {
            state: HealthState::Stopped,
            generation: 0,
            pid: None,
            capabilities: Vec::new(),
            server_version: None,
            fault: None,
            detail: None,
            queued_decisions: 0,
        }
    }
}
