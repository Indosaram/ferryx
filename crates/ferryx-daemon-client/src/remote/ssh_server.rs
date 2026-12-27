//! Built-in SSHv2 server (`ssh_v1`) served over the authenticated remote gateway.
//!
//! `GET /api/v1/tunnel/ssh` upgrades over the paired E2E Noise tunnel (or direct adapter),
//! authorizes `Machine` + `Control` + active revocation exactly like `/api/v1/tunnel/tcp`, and
//! then runs a russh server on the WebSocket byte stream. No TCP port is bound and no OS `sshd`
//! is involved, so standard OpenSSH clients reach every paired host through
//! `ferryx-cli ssh-proxy` as their `ProxyCommand`.
//!
//! The stream is already bound to a paired device with machine control, so SSH authentication
//! needs no `authorized_keys`: `none` and `publickey` succeed for the account the daemon runs
//! as (or the reserved [`RESERVED_SSH_USER`]) and every other user name is refused.
//!
//! Supported channels: interactive shells and `exec` (on a PTY when one was requested, on pipes
//! otherwise), the `sftp` subsystem, `direct-tcpip` (`ssh -L`) and `tcpip-forward` (`ssh -R`,
//! loopback only).

pub const SSH_CAPABILITY: &str = "ssh_v1";

pub use ferryx_remote_core::gateway_targets::SSH_TARGET;
