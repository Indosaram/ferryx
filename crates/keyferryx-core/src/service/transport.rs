//! Unix peer credential checks and the listener endpoints used by the broker.

use std::future::Future;
use std::io::{self, Write as _};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt as _, BufReader};
use tokio::net::TcpStream;
use tokio::time::timeout;

use std::path::{Path, PathBuf};

use super::broker::{Broker, BrokerError};

/// Timeout applied to each NDJSON frame read.
pub const FRAME_TIMEOUT: Duration = Duration::from_secs(30);
/// Maximum accepted NDJSON frame size.
pub const MAX_FRAME_BYTES: usize = 1_048_576;

/// Effective uid of the current process.
#[cfg(unix)]
#[must_use]
pub fn current_uid() -> u32 {
    nix::unistd::Uid::effective().as_raw()
}

/// Pure peer uid check; extracted so it can be unit-tested without a socket.
#[must_use]
pub const fn verify_peer_uid(expected: u32, actual: u32) -> bool {
    expected == actual
}

/// Checks that the peer of a Unix socket owns the broker process uid.
///
/// # Errors
/// Returns an error when peer credentials cannot be read or do not match.
#[cfg(unix)]
pub fn verify_unix_peer(stream: &tokio::net::UnixStream, expected_uid: u32) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    let peer_uid = {
        use nix::sys::socket::{getsockopt, sockopt::PeerCredentials};
        getsockopt(stream, PeerCredentials)?.uid()
    };
    #[cfg(not(target_os = "linux"))]
    let peer_uid = nix::unistd::getpeereid(stream)?.0.as_raw();

    if verify_peer_uid(expected_uid, peer_uid) {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("unexpected peer uid {peer_uid}"),
        ))
    }
}

/// Reads one bounded, timed NDJSON frame.
///
/// # Errors
/// Returns a timeout, size or transport error.
pub async fn read_frame<R: tokio::io::AsyncReadExt + Unpin>(
    reader: &mut BufReader<R>,
    max_bytes: usize,
) -> io::Result<String> {
    let mut line = String::new();
    let read = timeout(FRAME_TIMEOUT, reader.read_line(&mut line))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "frame timeout"))??;
    if read == 0 {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "peer disconnected",
        ));
    }
    if line.len() > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "frame too large",
        ));
    }
    Ok(line.trim_end().to_owned())
}

/// Reads one bounded, timed NDJSON frame from a TCP stream.
///
/// Borrowing the stream keeps the caller's read position across frames.
///
/// # Errors
/// Returns a timeout, size or transport error.
pub async fn read_tcp_frame<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
    max_bytes: usize,
) -> io::Result<String> {
    let mut line = String::new();
    let read = timeout(FRAME_TIMEOUT, reader.read_line(&mut line))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "frame timeout"))??;
    if read == 0 {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "peer disconnected",
        ));
    }
    if line.len() > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "frame too large",
        ));
    }
    Ok(line.trim_end().to_owned())
}

/// One accepted socket plus the surface-specific dispatch target it belongs to.
pub enum Accepted {
    #[cfg(unix)]
    Agent(tokio::net::UnixStream),
    #[cfg(unix)]
    Owner(tokio::net::UnixStream),
    AgentTcp(TcpStream),
    OwnerTcp(TcpStream),
}

/// Listener factory, kept separate so a bound listener lives as long as its loop.
pub trait Endpoint: Send + Sync {
    /// Name used in diagnostics.
    fn name(&self) -> &'static str;
    /// Binds the listener once; dropping it unblocks a pending accept.
    fn bind(&self) -> io::Result<BoundEndpoint>;
}

/// A bound listener and the surface it serves.
pub struct BoundEndpoint {
    inner: BoundKind,
}

enum BoundKind {
    #[cfg(unix)]
    Agent(tokio::net::UnixListener),
    #[cfg(unix)]
    Owner(tokio::net::UnixListener),
    AgentTcp {
        listener: tokio::net::TcpListener,
        token: String,
    },
    OwnerTcp {
        listener: tokio::net::TcpListener,
        token: String,
    },
}

impl BoundEndpoint {
    /// Transport token written beside the endpoint at bind time.
    fn token(&self) -> &str {
        match &self.inner {
            BoundKind::AgentTcp { token, .. } | BoundKind::OwnerTcp { token, .. } => token,
            #[cfg(unix)]
            BoundKind::Agent(_) | BoundKind::Owner(_) => "",
        }
    }

    /// Waits for one accepted connection.
    pub fn accept(&self) -> Pin<Box<dyn Future<Output = io::Result<Accepted>> + Send + '_>> {
        Box::pin(async move {
            match &self.inner {
                #[cfg(unix)]
                BoundKind::Agent(listener) => Ok(Accepted::Agent(listener.accept().await?.0)),
                #[cfg(unix)]
                BoundKind::Owner(listener) => Ok(Accepted::Owner(listener.accept().await?.0)),
                BoundKind::AgentTcp { listener, .. } => {
                    Ok(Accepted::AgentTcp(listener.accept().await?.0))
                }
                BoundKind::OwnerTcp { listener, .. } => {
                    Ok(Accepted::OwnerTcp(listener.accept().await?.0))
                }
            }
        })
    }

    /// Serves one accepted connection until shutdown or disconnect.
    pub fn serve(
        &self,
        broker: Arc<Broker>,
        stream: Accepted,
        shutdown: tokio::sync::watch::Receiver<bool>,
    ) -> Pin<Box<dyn Future<Output = Result<(), BrokerError>> + Send + '_>> {
        Box::pin(async move {
            match (&self.inner, stream) {
                #[cfg(unix)]
                (BoundKind::Agent(_), Accepted::Agent(value)) => {
                    super::agent::serve_until_shutdown(broker, value, shutdown).await
                }
                #[cfg(unix)]
                (BoundKind::Owner(_), Accepted::Owner(value)) => {
                    super::owner::serve_until_shutdown(broker, value, shutdown).await
                }
                (BoundKind::AgentTcp { .. }, Accepted::AgentTcp(value)) => {
                    super::agent::serve_tcp_until_shutdown(
                        broker,
                        value,
                        self.token().to_owned(),
                        shutdown,
                    )
                    .await
                }
                (BoundKind::OwnerTcp { .. }, Accepted::OwnerTcp(value)) => {
                    super::owner::serve_tcp_until_shutdown(
                        broker,
                        value,
                        self.token().to_owned(),
                        shutdown,
                    )
                    .await
                }
                _ => Err(BrokerError::Transport("endpoint surface mismatch".into())),
            }
        })
    }
}

/// Unix endpoint paths, constrained to the broker home.
#[cfg(unix)]
#[derive(Clone, Debug)]
pub struct UnixEndpoint {
    path: PathBuf,
    agent: bool,
}

#[cfg(unix)]
impl UnixEndpoint {
    /// Creates an endpoint and removes a stale socket at the same path.
    ///
    /// # Errors
    /// Returns path or removal errors.
    pub fn bind(path: PathBuf, agent: bool) -> io::Result<Self> {
        remove_stale(&path)?;
        Ok(Self { path, agent })
    }
}

#[cfg(unix)]
fn remove_stale(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::FileTypeExt as _;

    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_socket() => std::fs::remove_file(path),
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "broker socket path is not a socket",
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

#[cfg(unix)]
impl Endpoint for UnixEndpoint {
    fn name(&self) -> &'static str {
        if self.agent {
            "agent-unix"
        } else {
            "owner-unix"
        }
    }

    fn bind(&self) -> io::Result<BoundEndpoint> {
        let listener = std::os::unix::net::UnixListener::bind(&self.path)?;
        listener.set_nonblocking(true)?;
        #[cfg(unix)]
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&self.path, std::fs::Permissions::from_mode(0o600))?;
        let listener = tokio::net::UnixListener::from_std(listener)?;
        Ok(BoundEndpoint {
            inner: if self.agent {
                BoundKind::Agent(listener)
            } else {
                BoundKind::Owner(listener)
            },
        })
    }
}

#[cfg(unix)]
/// Agent socket under the broker home.
///
/// # Errors
/// Returns endpoint construction failures.
pub fn unix_agent(home: &Path) -> io::Result<UnixEndpoint> {
    UnixEndpoint::bind(home.join("agent.sock"), true)
}

#[cfg(unix)]
/// Owner socket under the broker home.
///
/// # Errors
/// Returns endpoint construction failures.
pub fn unix_owner(home: &Path) -> io::Result<UnixEndpoint> {
    UnixEndpoint::bind(home.join("owner.sock"), false)
}

/// Loopback TCP endpoint for hosts without Unix sockets.
#[derive(Clone, Debug)]
pub struct TcpEndpoint {
    port: u16,
    home: PathBuf,
    token: String,
    agent: bool,
}

impl TcpEndpoint {
    /// Creates a loopback endpoint at `port` under `home` for one surface.
    #[must_use]
    pub fn new(port: u16, home: &Path, token: String, agent: bool) -> Self {
        Self {
            port,
            home: home.to_path_buf(),
            token,
            agent,
        }
    }

    /// Generates a non-empty 32-byte transport token as 64 hex characters.
    ///
    /// # Errors
    /// Returns an OS randomness failure.
    pub fn token_hex() -> io::Result<String> {
        let mut bytes = [0_u8; 32];
        getrandom::fill(&mut bytes).map_err(|error| io::Error::other(error.to_string()))?;
        Ok(hex::encode(bytes))
    }

    fn bind(&self) -> io::Result<BoundEndpoint> {
        let listener = std::net::TcpListener::bind(("127.0.0.1", self.port))?;
        let bound_port = listener.local_addr()?.port();
        let token_file = if self.agent {
            "agent.port"
        } else {
            "owner.port"
        };
        let contents = format!("{bound_port}\n{}\n", self.token);
        write_private(&self.home, token_file, contents.as_bytes())?;
        listener.set_nonblocking(true)?;
        let listener = tokio::net::TcpListener::from_std(listener)?;
        let inner = if self.agent {
            BoundKind::AgentTcp {
                listener,
                token: self.token.clone(),
            }
        } else {
            BoundKind::OwnerTcp {
                listener,
                token: self.token.clone(),
            }
        };
        Ok(BoundEndpoint { inner })
    }
}

impl Endpoint for TcpEndpoint {
    fn name(&self) -> &'static str {
        if self.agent {
            "agent-tcp"
        } else {
            "owner-tcp"
        }
    }

    fn bind(&self) -> io::Result<BoundEndpoint> {
        TcpEndpoint::bind(self)
    }
}

fn write_private(home: &Path, name: &str, contents: &[u8]) -> io::Result<()> {
    let path = home.join(name);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.write_all(contents)?;
    file.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn peer_uid_check_is_exact() {
        assert!(verify_peer_uid(501, 501));
        assert!(!verify_peer_uid(501, 502));
    }

    #[test]
    fn tcp_token_is_32_random_bytes_as_hex() {
        let token = TcpEndpoint::token_hex().expect("token generated");
        assert_eq!(token.len(), 64);
        assert!(token.bytes().all(|byte| byte.is_ascii_hexdigit()));
        assert_ne!(token, TcpEndpoint::token_hex().expect("second token"));
    }
}
