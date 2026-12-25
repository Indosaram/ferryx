//! Authenticated generic TCP port forwarding (`ssh -L` equivalent) over the remote gateway.
//!
//! `GET /api/v1/tunnel/tcp?host=<target>&port=<port>` upgrades over the paired E2E Noise
//! tunnel (or direct adapter), authorizes `Machine` + `Control` + active revocation,
//! connects to the target TCP endpoint from the host, and copies bytes bidirectionally.
//! Preview forwards accept only literal loopback addresses. Generic non-preview CLI and
//! paired-desktop forwards with full `Machine` + `Control` credentials retain their broader
//! host contract separately.

pub const TCP_FORWARD_CAPABILITY: &str = "tcp_forward_v1";

pub const TCP_FORWARD_TARGET: &str = "/api/v1/tunnel/tcp";

pub const PREVIEW_FORWARD_TARGET: &str = "/api/v1/tunnel/tcp/preview";
