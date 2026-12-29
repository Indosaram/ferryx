//! What the diagnostics of `ssh` say about a failed connection, on every platform.
use super::TunnelFailureCode;
use ferryx_foundation::ipc_error::IpcError;

/// Whether `error` of a finished SSH command says that the machine refused the login or that its
/// host key was refused. Trying again changes neither, and a machine may lock out who does.
pub fn is_login_refused(error: &IpcError) -> bool {
    let Some(details) = error.details.as_ref() else {
        return false;
    };
    // The stage of a password that was refused, or that is not known.
    if details.get("stage").and_then(|stage| stage.as_str()) == Some("authentication") {
        return true;
    }
    details.get("exitCode").and_then(|code| code.as_i64()) == Some(255)
        && details
            .get("stderr")
            .and_then(|stderr| stderr.as_str())
            .is_some_and(|stderr| {
                matches!(
                    classify_ssh_stderr(stderr, false),
                    Some(TunnelFailureCode::AuthFailed | TunnelFailureCode::HostKeyRejected)
                )
            })
}

/// Classify complete bounded diagnostics in contract order. Raw text never
/// enters a view or transition. At exit only terminal attempt failures persist;
/// a channel complaint after establishment cannot mask later transport loss.
pub fn classify_ssh_stderr(stderr: &str, transport_established: bool) -> Option<TunnelFailureCode> {
    use TunnelFailureCode::*;
    let s = stderr.to_ascii_lowercase();
    let has = |phrases: &[&str]| phrases.iter().any(|p| s.contains(p));
    if has(&[
        "cannot listen to port",
        "could not request local forwarding",
    ]) || s.lines().any(|l| {
        l.contains("bind")
            && [
                "address already in use",
                "cannot assign requested address",
                "can't assign requested address",
                "permission denied",
            ]
            .iter()
            .any(|p| l.contains(p))
    }) {
        return Some(PortInUse);
    }
    if has(&[
        "remote host identification has changed",
        "host key verification failed",
    ]) {
        return Some(HostKeyRejected);
    }
    if has(&["permission denied (", "too many authentication failures"]) {
        return Some(AuthFailed);
    }
    if s.contains("administratively prohibited") && !transport_established {
        return Some(ChannelFailed);
    }
    if has(&[
        "command-line line",
        "bad configuration option",
        "bad local forwarding specification",
        "no argument after keyword",
        "unable to negotiate with",
    ]) {
        return Some(UnsupportedConfig);
    }
    if transport_established
        && has(&[
            "open failed",
            "connect failed",
            "administratively prohibited",
        ])
        && !has(&[
            "connection closed by",
            "connection reset by",
            "broken pipe",
            "not responding",
        ])
    {
        return Some(ChannelFailed);
    }
    if has(&[
        "could not resolve hostname",
        "network is unreachable",
        "no route to host",
        "connection timed out",
        "operation timed out",
        "connection refused",
        "connection closed by",
        "connection reset by",
        "broken pipe",
        "not responding",
        "connect to host",
        "stdio forwarding failed",
    ]) {
        return Some(HostUnreachable);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_refusal_of_ssh_itself_is_a_refused_login() {
        let failed = |details| IpcError::internal("failed").with_details(details);
        for (exit_code, stderr, refused) in [
            (255, "Permission denied (publickey).", true),
            (255, "Host key verification failed.", true),
            (
                255,
                "ssh: connect to host h port 22: No route to host",
                false,
            ),
            (1, "Permission denied (publickey).", false),
        ] {
            let error = failed(serde_json::json!({"exitCode": exit_code, "stderr": stderr}));
            assert_eq!(is_login_refused(&error), refused, "{exit_code} {stderr}");
        }
        let password = failed(serde_json::json!({"stage": "authentication"}));
        assert!(is_login_refused(&password));
        assert!(!is_login_refused(&IpcError::internal("failed")));
    }

    #[test]
    fn classify_ssh_stderr_table() {
        use TunnelFailureCode::*;
        let rows = [
            ("bind [127.0.0.1]:5432: Address already in use\nchannel_setup_fwd_listener_tcpip: cannot listen to port: 5432", false, Some(PortInUse)),
            ("cannot listen to port: 80", false, Some(PortInUse)), ("Could not request local forwarding", false, Some(PortInUse)),
            ("bind [127.0.0.1]:80: Permission denied", false, Some(PortInUse)),
            ("bind [127.0.0.1]:5432: Cannot assign requested address", false, Some(PortInUse)),
            ("bind [127.0.0.1]:5432: Can't assign requested address", false, Some(PortInUse)),
            ("REMOTE HOST IDENTIFICATION HAS CHANGED", false, Some(HostKeyRejected)), ("Host key verification failed", false, Some(HostKeyRejected)),
            ("Permission denied (publickey)", false, Some(AuthFailed)), ("Permission denied (password)", false, Some(AuthFailed)),
            ("Permission denied (keyboard-interactive)", false, Some(AuthFailed)), ("Permission denied (password,keyboard-interactive)", false, Some(AuthFailed)),
            ("Too many authentication failures", false, Some(AuthFailed)),
            ("administratively prohibited\nstdio forwarding failed", false, Some(ChannelFailed)),
            ("open failed: connect failed: Connection refused\nstdio forwarding failed", false, Some(HostUnreachable)),
            ("open failed: connect failed: Connection refused", true, Some(ChannelFailed)),
            ("administratively prohibited\nConnection closed by host", true, Some(HostUnreachable)),
            ("administratively prohibited\nConnection closed by host", false, Some(ChannelFailed)),
            ("command-line line 0: Bad configuration option: Test\nterminating, 1 bad configuration options", false, Some(UnsupportedConfig)),
            ("Bad configuration option", false, Some(UnsupportedConfig)), ("Bad local forwarding specification", false, Some(UnsupportedConfig)),
            ("no argument after keyword", false, Some(UnsupportedConfig)), ("Unable to negotiate with host", false, Some(UnsupportedConfig)),
            ("Could not resolve hostname", false, Some(HostUnreachable)), ("Network is unreachable", false, Some(HostUnreachable)),
            ("No route to host", false, Some(HostUnreachable)), ("Connection timed out", false, Some(HostUnreachable)), ("Operation timed out", false, Some(HostUnreachable)),
            ("Connection refused", false, Some(HostUnreachable)), ("Connection closed by host", true, Some(HostUnreachable)),
            ("Connection reset by host port 22", true, Some(HostUnreachable)), ("client_loop: send disconnect: Broken pipe", true, Some(HostUnreachable)),
            ("Timeout, server host not responding", true, Some(HostUnreachable)),
            ("connect to host host port 22: Cannot assign requested address", false, Some(HostUnreachable)),
            ("connect to host host port 22: Can't assign requested address", false, Some(HostUnreachable)),
            ("cannot listen to port\nPermission denied (password)\nHost key verification failed", false, Some(PortInUse)),
            ("unmatched diagnostic", false, None),
        ];
        for (text, established, code) in rows {
            assert_eq!(
                classify_ssh_stderr(text, established),
                code,
                "{text}; established={established}"
            );
        }
    }
}
