//! Endpoint artifact identity and the loopback transport token.

use super::*;

/// What makes a public endpoint file this owner's: on Unix the socket inode it bound (a later
/// owner binds a new one), elsewhere the port or token the file carries (a later owner writes
/// its own).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EndpointIdentity {
    #[cfg(unix)]
    Inode { dev: u64, ino: u64 },
    #[cfg(not(unix))]
    Contents(String),
}

#[derive(Debug, Clone)]
pub struct EndpointArtifact {
    pub path: PathBuf,
    pub identity: EndpointIdentity,
}

pub fn endpoint_artifact_identity(path: &Path) -> Option<EndpointIdentity> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let meta = fs::symlink_metadata(path).ok()?;
        Some(EndpointIdentity::Inode {
            dev: meta.dev(),
            ino: meta.ino(),
        })
    }
    #[cfg(not(unix))]
    {
        fs::read_to_string(path)
            .ok()
            .map(EndpointIdentity::Contents)
    }
}

/// Removes each recorded endpoint file that still names this daemon; a file a later owner
/// replaced is left alone. Returns the removed paths. Blocking.
pub fn remove_owned_endpoint_artifacts(artifacts: &[EndpointArtifact]) -> Vec<PathBuf> {
    let mut removed = Vec::new();
    for artifact in artifacts {
        if endpoint_artifact_identity(&artifact.path).as_ref() != Some(&artifact.identity) {
            continue;
        }
        match fs::remove_file(&artifact.path) {
            Ok(()) => removed.push(artifact.path.clone()),
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => {
                tracing::warn!(%error, path = %artifact.path.display(), "Failed to remove endpoint artifact")
            }
        }
    }
    removed
}

/// Length of every generated transport token.
#[cfg(not(unix))]
pub(super) const TRANSPORT_TOKEN_LEN: usize = 48;

/// One per-boot bearer token, drawn from the crate's CSPRNG.
#[cfg(not(unix))]
pub(super) fn generate_transport_token() -> String {
    use rand::distributions::Alphanumeric;
    use rand::Rng;

    rand::thread_rng()
        .sample_iter(&Alphanumeric)
        .take(TRANSPORT_TOKEN_LEN)
        .map(char::from)
        .collect()
}

/// Publishes this boot's loopback rendezvous pair in the order a reader depends on: the previous
/// boot's token is dropped first, this boot's token is written second, and the port is published
/// last. The ordering guarantees that this boot's port is never on disk before this boot's token.
/// It does not extend to a port a predecessor left behind: while this boot is republishing, a
/// reader can still find that port with no token beside it, an interval that is harmless because
/// the daemon rejects a credential it did not mint and `DaemonClient` re-reads both halves once.
///
/// The stale port is dropped by the caller, not here: `remove_stale_socket_after_lock` removes it
/// under the instance lock before the listener binds. The ordering does not make the pair atomic,
/// so a reader can still assemble this boot's token beside a predecessor's port; that pair is made
/// harmless by the daemon rejecting a credential it did not mint and by `DaemonClient` re-reading
/// both halves once.
///
/// `on_token_published` observes the instant between the two writes, which is the only instant
/// that decides the contract; the ordering test in `agent_state_transport_tests` pins it without
/// a daemon by reading both files there.
#[cfg(any(not(unix), feature = "test-support"))]
pub fn publish_transport_rendezvous_internal<F: FnMut()>(
    port_path: &Path,
    token_path: &Path,
    port: u16,
    token: &str,
    mut on_token_published: F,
) -> std::io::Result<()> {
    // The previous boot's token goes first: while it is gone and the port has not been rewritten,
    // a reader's pair is absent rather than mismatched, so it re-reads both halves instead of
    // presenting a credential that cannot belong to the port it read.
    match fs::remove_file(token_path) {
        Ok(()) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => tracing::warn!(%error, "Failed to remove stale daemon transport token"),
    }
    fs::write(token_path, token)?;
    on_token_published();
    fs::write(port_path, port.to_string())
}

/// Publishes the pair with no observer attached.
#[cfg(not(unix))]
pub(super) fn publish_transport_rendezvous(
    port_path: &Path,
    token_path: &Path,
    port: u16,
    token: &str,
) -> std::io::Result<()> {
    publish_transport_rendezvous_internal(port_path, token_path, port, token, || {})
}

/// Constant-time comparison of a presented token against the expected one. An absent or empty
/// token never matches, so a client that omits the credential is rejected exactly like one that
/// guesses wrong. Compiled for the loopback transport and for the tests that pin it.
#[cfg(any(not(unix), feature = "test-support"))]
pub fn transport_token_matches(expected: &str, presented: Option<&str>) -> bool {
    let Some(presented) = presented.filter(|token| !token.is_empty()) else {
        return false;
    };
    if presented.len() != expected.len() {
        return false;
    }
    presented
        .bytes()
        .zip(expected.bytes())
        .fold(0u8, |acc, (presented, expected)| {
            acc | (presented ^ expected)
        })
        == 0
}

/// Reads the bearer token out of one raw protocol line. The token travels beside the payload as
/// `token`, the shape the agent extension's TCP mode already writes for remote sessions, so no
/// wire struct has to carry it.
#[cfg(any(not(unix), feature = "test-support"))]
pub fn transport_token_from_line(line: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(line.trim()).ok()?;
    value.get("token")?.as_str().map(str::to_owned)
}
