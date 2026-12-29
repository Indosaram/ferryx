use super::{PresenceError, PresenceMethod};
use serde::{Deserialize, Serialize};

#[derive(Deserialize, Serialize)]
struct Response {
    nonce: String,
    #[serde(flatten)]
    outcome: Outcome,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "result", rename_all = "snake_case", deny_unknown_fields)]
enum Outcome {
    Ok {
        method: PresenceMethod,
        detail: Option<String>,
    },
    Denied {
        method: Option<PresenceMethod>,
        detail: Option<String>,
    },
    Timeout {
        method: Option<PresenceMethod>,
        detail: Option<String>,
    },
    Unavailable {
        method: Option<PresenceMethod>,
        detail: String,
    },
    Failed {
        method: Option<PresenceMethod>,
        detail: String,
    },
}

impl Outcome {
    fn exit_code(&self) -> u8 {
        match self {
            Self::Ok { .. } => 0,
            Self::Denied { .. } | Self::Timeout { .. } => 3,
            Self::Unavailable { .. } | Self::Failed { .. } => 4,
        }
    }

    fn into_result(self) -> Result<PresenceMethod, PresenceError> {
        match self {
            Self::Ok {
                method: PresenceMethod::Scripted | PresenceMethod::RemoteAttested,
                ..
            } => Err(PresenceError::Failed(
                "forged helper approval method is forbidden".into(),
            )),
            Self::Ok {
                method,
                detail: None,
            } => Ok(method),
            Self::Denied { method: None, .. } => Err(PresenceError::Denied),
            Self::Timeout { method: None, .. } => Err(PresenceError::Timeout),
            Self::Unavailable {
                method: None,
                detail,
            } => Err(PresenceError::Unavailable(detail)),
            Self::Failed {
                method: None,
                detail,
            } => Err(PresenceError::Failed(detail)),
            Self::Ok {
                detail: Some(_), ..
            }
            | Self::Denied {
                method: Some(_), ..
            }
            | Self::Timeout {
                method: Some(_), ..
            }
            | Self::Unavailable {
                method: Some(_), ..
            }
            | Self::Failed {
                method: Some(_), ..
            } => Err(PresenceError::Failed("inconsistent helper fields".into())),
        }
    }
}

/// Encodes the child-only protocol and its required process exit code.
///
/// # Errors
/// Returns `Failed` if JSON serialization fails.
pub fn encode_helper_result(
    nonce: &str,
    result: Result<PresenceMethod, PresenceError>,
) -> Result<(String, u8), PresenceError> {
    let outcome = match result {
        Ok(method) => Outcome::Ok {
            method,
            detail: None,
        },
        Err(PresenceError::Denied) => Outcome::Denied {
            method: None,
            detail: None,
        },
        Err(PresenceError::Timeout) => Outcome::Timeout {
            method: None,
            detail: None,
        },
        Err(PresenceError::Unavailable(detail)) => Outcome::Unavailable {
            method: None,
            detail,
        },
        Err(PresenceError::Failed(detail)) => Outcome::Failed {
            method: None,
            detail,
        },
    };
    let exit = outcome.exit_code();
    let mut line = serde_json::to_string(&Response {
        nonce: nonce.into(),
        outcome,
    })
    .map_err(|error| PresenceError::Failed(error.to_string()))?;
    line.push('\n');
    Ok((line, exit))
}

pub(super) fn parse_helper_output(
    bytes: &[u8],
    nonce: &str,
    exit: Option<i32>,
) -> Result<PresenceMethod, PresenceError> {
    let text =
        std::str::from_utf8(bytes).map_err(|error| PresenceError::Failed(error.to_string()))?;
    let line = text
        .strip_suffix('\n')
        .filter(|line| !line.contains(['\n', '\r']))
        .ok_or_else(|| PresenceError::Failed("expected exactly one JSON line".into()))?;
    let response: Response =
        serde_json::from_str(line).map_err(|error| PresenceError::Failed(error.to_string()))?;
    if nonce.is_empty() || response.nonce != nonce {
        return Err(PresenceError::Failed("helper nonce mismatch".into()));
    }
    if exit != Some(i32::from(response.outcome.exit_code())) {
        return Err(PresenceError::Failed("helper exit/result mismatch".into()));
    }
    response.outcome.into_result()
}

#[cfg(test)]
#[path = "protocol_tests.rs"]
mod tests;
