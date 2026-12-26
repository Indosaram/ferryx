//! Request credentials, socket tickets, pairing and paired-device management.

/// A ticket may only name a socket route on this gateway.
pub fn valid_socket_target(target: &str) -> bool {
    target == "/api/v1/events"
        || target.strip_prefix("/api/v1/terminal/").is_some_and(|id| {
            !id.is_empty()
                && id.bytes().all(|b| {
                    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~' | b':')
                })
        })
        || target == crate::remote::server::BROWSER_AGENT_SOCKET_TARGET
        || target.strip_prefix("/api/v1/browser/").is_some_and(|id| {
            !id.is_empty()
                && id.bytes().all(|b| {
                    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~' | b':')
                })
        })
        || target == crate::remote::dag_api::DAG_SOCKET_TARGET
        || target == crate::remote::mail_api::MAIL_EVENTS_SOCKET_TARGET
        || target == crate::remote::cloud_socket::SOCKET_FORWARD_TARGET
        || target == crate::remote::exec_api::EXEC_SOCKET_TARGET
        || target == crate::remote::tcp_forward::TCP_FORWARD_TARGET
        || target == crate::remote::tcp_forward::PREVIEW_FORWARD_TARGET
        || target == crate::remote::ssh_server::SSH_TARGET
}
