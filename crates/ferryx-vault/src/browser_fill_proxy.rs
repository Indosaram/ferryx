//! Daemon-side `browser_fill` proxy and kernel-attested GUI peer verification.
//!
//! The keyferryx broker has already enforced policy, presence, approval, lease, and origin binding
//! before calling this handler. This proxy only transports the already-authorized request over a
//! caller-supplied [`BrowserFillTransport`] to the GUI, which owns the live `BrowserManager` and
//! webview. It returns metadata only and never logs or forwards secrets. If the GUI bridge is
//! unavailable, it fails closed with a broker error so the broker keeps degraded/unsupported-safe
//! behavior (no panic, no secret leak).
//!
//! This module is headless-safe and browser-crate-free: the transport implementation connecting
//! to the browser CLI socket lives in the host crate (`ferryx`), breaking the `vault <-> browser`
//! cycle.
//!
//! Nothing is written to the bridge until [`peer`] has verified that the listener at the endpoint
//! is the GUI. A transport token alone is not proof: when the GUI is not running, any same-uid
//! process can bind the socket path and publish a token beside it, so before this check existed a
//! plaintext password went to whatever listened there. The check is kernel-attested peer
//! credentials on unix (uid, pid) plus the peer's executable image, and it fails closed.

use std::time::Duration;

use async_trait::async_trait;
use keyferryx_core::service::broker::{
    BrowserFillFuture, BrowserFillHandler, BrowserFillOutcome, BrowserFillRequest,
};
use keyferryx_core::service::BrokerError;

#[cfg(windows)]
#[path = "browser_fill_proxy/windows_peer.rs"]
mod windows_peer;

/// Kernel-attested verification that the process at the browser CLI endpoint is the GUI.
///
/// Unix (Linux and macOS) reads `SO_PEERCRED`/`LOCAL_PEERPID` through [`tokio::net::UnixStream::peer_cred`]
/// for the peer uid and pid, then resolves that live pid's executable image and compares it with
/// the image the GUI published when it bound the endpoint (and with our own image, for the
/// unstaged case where the GUI and this process are the same file). On Windows the GUI listens on
/// loopback TCP; its established connection is attributed through the kernel TCP owner table,
/// and the process token SID must match our own user before the same image checks run.
pub mod peer {
    #[cfg(windows)]
    pub use super::windows_peer::{process_image, same_user, tcp_peer_pid};
    use std::path::Path;
    use std::path::PathBuf;

    /// Returned to the broker as a refusal: the caller maps it to `DENIED`.
    pub const UNVERIFIED: &str = "browser bridge peer is not this Ferryx build";

    /// What the kernel tells us about the accepted connection, plus the peer's image.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct Identity {
        #[cfg(unix)]
        pub uid: Option<u32>,
        #[cfg(not(unix))]
        pub same_user: bool,
        pub pid: Option<u32>,
        pub exe: Option<PathBuf>,
    }

    /// Identities a verified GUI may present: our own executable image (GUI and daemon unpacked
    /// from the same build, including the tests' in-process fake GUI) or the image and pid/start
    /// the GUI itself published beside the endpoint.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum Expectation {
        /// The peer's image is exactly this image. The daemon passes [`own_image`]; a test passes
        /// any other path to prove the refusal path behaves the same as a real impostor.
        Image(PathBuf),
        /// The peer is exactly the process that published the endpoint record.
        Published { pid: u32, start: u64, exe: PathBuf },
    }

    /// Decides whether `identity` may receive a secret. Every failure is a refusal.
    pub fn judge(
        identity: &Identity,
        #[cfg(unix)] expected_uid: u32,
        expectations: &[Expectation],
    ) -> Result<(), &'static str> {
        #[cfg(unix)]
        if identity.uid != Some(expected_uid) {
            return Err("the bridge peer runs as another user");
        }
        #[cfg(not(unix))]
        if !identity.same_user {
            return Err("the bridge peer runs as another user");
        }
        let Some(pid) = identity.pid else {
            return Err("the kernel reports no peer process");
        };
        let Some(exe) = identity.exe.as_deref() else {
            return Err("the peer executable cannot be read");
        };
        for expectation in expectations {
            let verified = match expectation {
                Expectation::Image(image) => same_image(exe, image),
                Expectation::Published {
                    pid: published_pid,
                    start,
                    exe: published_exe,
                } => {
                    *published_pid == pid
                        && same_image(exe, published_exe)
                        && process_start(pid) == Some(*start)
                }
            };
            if verified {
                return Ok(());
            }
        }
        Err(UNVERIFIED)
    }

    fn same_image(left: &Path, right: &Path) -> bool {
        match (left.canonicalize(), right.canonicalize()) {
            (Ok(left), Ok(right)) => left == right,
            _ => false,
        }
    }

    /// This process's executable, canonicalized; empty when it cannot be read (which refuses).
    pub fn own_image() -> PathBuf {
        std::env::current_exe()
            .ok()
            .and_then(|exe| exe.canonicalize().ok())
            .unwrap_or_default()
    }

    /// Start time of `pid` as the daemon's owner record uses it.
    pub fn process_start(pid: u32) -> Option<u64> {
        ferryx_foundation::util::process_start_time(pid)
    }

    /// The executable image of a live process.
    #[cfg(all(unix, target_os = "linux"))]
    pub fn process_image(pid: u32) -> Option<PathBuf> {
        std::fs::read_link(format!("/proc/{pid}/exe")).ok()
    }

    #[cfg(all(unix, target_os = "macos"))]
    pub fn process_image(pid: u32) -> Option<PathBuf> {
        // PROC_PIDPATHINFO_MAXSIZE (4 * MAXPATHLEN).
        let mut buffer = vec![0u8; 4 * 1024];
        // SAFETY: `proc_pidpath` writes at most `buffer.len()` bytes into a live buffer and
        // returns the count written, so the slice below is bounds-checked by that count.
        let written = unsafe {
            libc::proc_pidpath(
                pid as libc::pid_t,
                buffer.as_mut_ptr().cast(),
                buffer.len() as u32,
            )
        };
        if written <= 0 {
            return None;
        }
        let bytes = buffer.get(..written as usize)?;
        let end = bytes
            .iter()
            .position(|byte| *byte == 0)
            .unwrap_or(bytes.len());
        let path = std::str::from_utf8(&bytes[..end]).ok()?;
        Some(PathBuf::from(path))
    }

    #[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
    pub fn process_image(_pid: u32) -> Option<PathBuf> {
        None
    }

    /// The endpoint record the GUI publishes when it binds: `<endpoint>.gui`, mode 0600 inside the
    /// 0700 runtime directory on Unix; Windows inherits the per-user runtime directory ACL.
    #[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct EndpointRecord {
        pub pid: u32,
        pub start: u64,
        pub exe: String,
    }

    fn endpoint_record_path(endpoint: &std::path::Path) -> PathBuf {
        endpoint.with_file_name(match endpoint.file_name().and_then(|name| name.to_str()) {
            Some(name) => format!("{name}.gui"),
            None => "browser.gui".to_string(),
        })
    }

    pub fn read_endpoint_record(endpoint: &std::path::Path) -> Option<EndpointRecord> {
        let bytes = std::fs::read(endpoint_record_path(endpoint)).ok()?;
        serde_json::from_slice(&bytes).ok()
    }

    /// Publishes this process's identity beside the endpoint it just bound, for peers that must
    /// verify it. The caller only warns on failure: a daemon that cannot read the record still
    /// verifies a GUI running its own image, and refuses every fill it cannot verify.
    pub fn publish_endpoint_record(endpoint: &std::path::Path) -> Result<(), String> {
        let pid = std::process::id();
        let start = process_start(pid)
            .ok_or_else(|| format!("cannot read the start time of browser CLI pid {pid}"))?;
        let exe = own_image();
        if exe.as_os_str().is_empty() {
            return Err("cannot read the browser CLI process's own executable".to_string());
        }
        let record = EndpointRecord {
            pid,
            start,
            exe: exe.to_string_lossy().into_owned(),
        };
        let bytes = serde_json::to_vec(&record).map_err(|error| error.to_string())?;
        let path = endpoint_record_path(endpoint);
        std::fs::write(&path, bytes).map_err(|error| format!("{path:?}: {error}"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
                .map_err(|error| format!("{path:?}: {error}"))?;
        }
        Ok(())
    }
}

/// Upper bound for GUI forwarding. The broker also bounds in-flight request drain; this prevents
/// a dead GUI socket from holding a broker connection task indefinitely.
pub const PROXY_TIMEOUT: Duration = Duration::from_secs(15);

/// Metadata-only fill payload forwarded to the GUI bridge.
///
/// The decrypted secret never enters this struct: the GUI reads the item from its own store by
/// `item_id` using `lease_id` as authorization metadata.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BrowserFillBridgeRequest {
    pub browser_id: String,
    pub origin: String,
    pub item_id: String,
    pub username: Option<String>,
    pub lease_id: String,
}

/// Outcome of one GUI browser-fill bridge round trip.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BrowserFillBridgeError {
    /// GUI missing, unreachable, peer verification failed, or GUI refused the request.
    Denied,
    /// Framing/protocol error or unexpected response from the GUI bridge.
    Transport(String),
}

/// Transport seam separating `ferryx-vault` from the GUI's browser CLI socket implementation.
#[async_trait]
pub trait BrowserFillTransport: Send + Sync {
    async fn resolve_tab_origin(
        &self,
        browser_id: String,
    ) -> Result<String, BrowserFillBridgeError>;

    async fn execute_fill(
        &self,
        request: BrowserFillBridgeRequest,
    ) -> Result<bool, BrowserFillBridgeError>;
}

/// Forwards `browser_fill` to the desktop GUI over a caller-supplied [`BrowserFillTransport`].
#[derive(Clone, Debug)]
pub struct BrowserFillProxy<T> {
    transport: T,
}

impl<T: BrowserFillTransport> BrowserFillProxy<T> {
    #[must_use]
    pub fn new(transport: T) -> Self {
        Self { transport }
    }

    #[must_use]
    pub fn transport(&self) -> &T {
        &self.transport
    }
}

fn map_bridge_error(error: BrowserFillBridgeError) -> BrokerError {
    match error {
        BrowserFillBridgeError::Denied => BrokerError::Denied,
        BrowserFillBridgeError::Transport(message) => BrokerError::Transport(message),
    }
}

impl<T: BrowserFillTransport + 'static> BrowserFillHandler for BrowserFillProxy<T> {
    fn redeems_browser_fill_lease(&self) -> bool {
        true
    }

    fn resolve_tab_origin<'a>(&'a self, tab: &'a str) -> BrowserFillFuture<'a, String> {
        let tab = tab.to_owned();
        Box::pin(async move {
            match tokio::time::timeout(PROXY_TIMEOUT, self.transport.resolve_tab_origin(tab)).await
            {
                Ok(Ok(origin)) => Ok(origin),
                Ok(Err(error)) => Err(map_bridge_error(error)),
                Err(_) => Err(BrokerError::Transport(
                    "browser fill bridge timed out".to_owned(),
                )),
            }
        })
    }

    fn execute_fill<'a>(
        &'a self,
        request: BrowserFillRequest,
    ) -> BrowserFillFuture<'a, BrowserFillOutcome> {
        Box::pin(async move {
            // The broker already authorized this fill and handed over the decrypted secret. The
            // secret is *not* forwarded: the GUI reads the same item from its own store, so the
            // value never enters a channel another process could be listening on. `lease_id`
            // travels as the broker's authorization for the fill and is metadata only.
            let bridge_request = BrowserFillBridgeRequest {
                browser_id: request.tab,
                origin: request.origin,
                item_id: request.item_id.to_string(),
                username: request.username,
                lease_id: request.lease_id.to_string(),
            };
            match tokio::time::timeout(PROXY_TIMEOUT, self.transport.execute_fill(bridge_request))
                .await
            {
                Ok(Ok(filled)) => Ok(BrowserFillOutcome { filled }),
                Ok(Err(error)) => Err(map_bridge_error(error)),
                Err(_) => Err(BrokerError::Transport(
                    "browser fill bridge timed out".to_owned(),
                )),
            }
        })
    }
}

/// The peer check is the first thing standing between a broker-authorized fill and whatever process
/// happens to be listening at the socket path, so it is tested as a decision function: every input
/// that is not provably the GUI refuses.
#[cfg(all(test, unix))]
mod peer_check {
    use super::peer::{self, Expectation, Identity};

    fn identity(uid: Option<u32>, pid: Option<u32>, exe: Option<&std::path::Path>) -> Identity {
        Identity {
            uid,
            pid,
            exe: exe.map(std::path::Path::to_path_buf),
        }
    }

    /// A same-uid agent that bound the socket path is refused on the executable check, whatever
    /// else matches: uid and pid are exactly what the kernel reports for a local impostor.
    #[test]
    fn a_same_uid_listener_running_another_image_is_refused() {
        let own = peer::own_image();
        assert!(!own.as_os_str().is_empty(), "test binary has a real image");
        let impostor = std::path::Path::new("/usr/bin/definitely-not-ferryx");
        let who = identity(Some(501), Some(std::process::id()), Some(impostor));
        assert!(
            peer::judge(&who, 501, &[Expectation::Image(own)]).is_err(),
            "a listener that is not this image must never receive a fill"
        );
    }

    /// The verified case still passes, so the check is not refusing everything by accident.
    #[test]
    fn this_binary_is_accepted_as_the_gui_image() {
        let own = peer::own_image();
        let exe = std::env::current_exe().expect("current exe");
        let who = identity(Some(501), Some(std::process::id()), Some(exe.as_path()));
        assert_eq!(peer::judge(&who, 501, &[Expectation::Image(own)]), Ok(()));
    }

    /// A published identity binds pid *and* start time, so a recycled pid cannot stand in for the
    /// GUI that published the record.
    #[test]
    fn a_published_identity_requires_the_same_pid_and_start_time() {
        let exe = peer::own_image();
        let me = std::process::id();
        let start = peer::process_start(me).expect("own start time");
        let who = identity(Some(501), Some(me), Some(exe.as_path()));
        let published = |pid: u32, start: u64| Expectation::Published {
            pid,
            start,
            exe: exe.clone(),
        };
        assert_eq!(peer::judge(&who, 501, &[published(me, start)]), Ok(()));
        assert!(
            peer::judge(&who, 501, &[published(me, start.wrapping_add(1))]).is_err(),
            "a stale start time is a different process"
        );
        assert!(
            peer::judge(&who, 501, &[published(me.wrapping_add(1), start)]).is_err(),
            "another pid is not the publisher"
        );
    }

    /// Every missing fact refuses: no uid, no pid, no readable image, another uid.
    #[test]
    fn unknown_peer_facts_refuse() {
        let own = peer::own_image();
        let me = std::process::id();
        let expectations = [Expectation::Image(own)];
        assert!(peer::judge(
            &identity(None, Some(me), owned_exe().as_deref()),
            501,
            &expectations
        )
        .is_err());
        assert!(peer::judge(
            &identity(Some(501), None, owned_exe().as_deref()),
            501,
            &expectations
        )
        .is_err());
        assert!(peer::judge(&identity(Some(501), Some(me), None), 501, &expectations).is_err());
        assert!(
            peer::judge(
                &identity(Some(502), Some(me), owned_exe().as_deref()),
                501,
                &expectations
            )
            .is_err(),
            "another user is never the GUI"
        );
    }

    fn owned_exe() -> Option<std::path::PathBuf> {
        std::env::current_exe().ok()
    }
}
