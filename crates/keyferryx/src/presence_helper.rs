//! Binary-owned OS presence helper protocol.
//!
//! This module is reached only through the `presence-helper` command. The
//! helper performs exactly one decision and emits a nonce-bound reply.

use keyferryx_core::presence::{encode_helper_result, OsPresence, Presence, PresenceError};
use std::env;
use std::ffi::OsStr;
use std::io::Write;
use std::process::ExitCode;
use std::time::Duration;

/// Runs the helper with the raw arguments forwarded from the CLI parser.
pub fn run(args: &[&OsStr]) -> ExitCode {
    let result = match helper_arguments(args) {
        Ok((reason, timeout)) => match env::var("KEYFERRYX_PRESENCE_NONCE") {
            Ok(nonce) if !nonce.is_empty() => OsPresence.confirm(reason, timeout),
            Ok(_) | Err(_) => Err(PresenceError::Failed("missing helper nonce".into())),
        },
        Err(error) => Err(error),
    };
    let nonce = env::var("KEYFERRYX_PRESENCE_NONCE").unwrap_or_default();
    match encode_helper_result(&nonce, result) {
        Ok((line, exit)) => match std::io::stdout().lock().write_all(line.as_bytes()) {
            Ok(()) => ExitCode::from(exit),
            Err(error) => {
                eprintln!("presence helper output failed: {error}");
                ExitCode::from(4)
            }
        },
        Err(error) => {
            eprintln!("presence helper encoding failed: {error}");
            ExitCode::from(4)
        }
    }
}

fn helper_arguments<'a>(args: &'a [&'a OsStr]) -> Result<(&'a str, Duration), PresenceError> {
    let mut reason = None;
    let mut timeout = None;
    let mut arguments = args.iter().copied();
    while let Some(flag) = arguments.next() {
        let value = arguments
            .next()
            .ok_or_else(|| PresenceError::Failed("missing option value".into()))?;
        match flag.to_str() {
            Some("--reason") if reason.is_none() => {
                reason =
                    Some(value.to_str().ok_or_else(|| {
                        PresenceError::Failed("reason must be valid UTF-8".into())
                    })?);
            }
            Some("--timeout") if timeout.is_none() => {
                let seconds = value
                    .to_str()
                    .ok_or_else(|| PresenceError::Failed("timeout must be valid UTF-8".into()))?
                    .parse::<f64>()
                    .map_err(|error| PresenceError::Failed(error.to_string()))?;
                timeout = Some(
                    Duration::try_from_secs_f64(seconds)
                        .map_err(|error| PresenceError::Failed(error.to_string()))?,
                );
            }
            _ => {
                return Err(PresenceError::Failed(
                    "unknown or duplicate helper option".into(),
                ));
            }
        }
    }
    match (reason, timeout) {
        (Some(reason), Some(timeout)) if !reason.trim().is_empty() => Ok((reason, timeout)),
        _ => Err(PresenceError::Failed(
            "reason and timeout are required".into(),
        )),
    }
}
