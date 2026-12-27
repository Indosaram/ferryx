//! Name resolution and connections. A mail server is reached only at a public address, on one of
//! the four mail ports, over TLS with a publicly trusted certificate.

use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use ferryx_mail_seal::Protocol;
use futures_util::future::BoxFuture;
use futures_util::FutureExt as _;
use hickory_resolver::error::{ResolveError, ResolveErrorKind};
use hickory_resolver::proto::rr::RecordType;
use hickory_resolver::TokioAsyncResolver;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_rustls::rustls::pki_types::ServerName;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);

pub trait Stream: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> Stream for T {}

pub type BoxStream = Box<dyn Stream>;

/// Everything that leaves the process towards a mail server, so tests can stand in for it.
pub trait Net: Send + Sync {
    fn resolve<'a>(&'a self, host: &'a str) -> BoxFuture<'a, io::Result<Vec<IpAddr>>>;
    /// The CNAME targets `host` is an alias for, in chain order.
    fn cnames<'a>(&'a self, host: &'a str) -> BoxFuture<'a, io::Result<Vec<String>>>;
    /// The MX exchanges of `domain`.
    fn mx<'a>(&'a self, domain: &'a str) -> BoxFuture<'a, io::Result<Vec<String>>>;
    fn connect(&self, address: SocketAddr) -> BoxFuture<'_, io::Result<BoxStream>>;
    /// TLS to `host`, accepting only a publicly trusted certificate for that name.
    fn tls<'a>(&'a self, stream: BoxStream, host: &'a str) -> BoxFuture<'a, io::Result<BoxStream>>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Security {
    Tls,
    StartTls,
}

/// The only ports a mailbox may name.
pub fn security_for(protocol: Protocol, port: u16) -> Option<Security> {
    match (protocol, port) {
        (Protocol::Imap, 993) | (Protocol::Pop3, 995) => Some(Security::Tls),
        (Protocol::Imap, 143) | (Protocol::Pop3, 110) => Some(Security::StartTls),
        _ => None,
    }
}

pub fn is_public(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(v4) => is_public_v4(v4),
        IpAddr::V6(v6) => is_public_v6(v6),
    }
}

fn is_public_v4(address: Ipv4Addr) -> bool {
    let [a, b, c, _] = address.octets();
    !(a == 0
        || address.is_private()
        || address.is_loopback()
        || address.is_link_local()
        || address.is_broadcast()
        || address.is_documentation()
        || address.is_multicast()
        // Azure's platform endpoint sits in public space.
        || address == Ipv4Addr::new(168, 63, 129, 16)
        || a >= 240
        || (a == 100 && (64..128).contains(&b))
        || (a == 192 && b == 0 && c == 0)
        || (a == 192 && b == 88 && c == 99)
        || (a == 198 && (b == 18 || b == 19)))
}

/// Global unicast only, which leaves out loopback, link-local, unique local, mapped and NAT64
/// addresses; the ranges inside it that tunnel to IPv4 or are reserved are left out too.
fn is_public_v6(address: Ipv6Addr) -> bool {
    let [a, b, ..] = address.segments();
    (a & 0xe000) == 0x2000
        && !(a == 0x2001 && (b < 0x0200 || b == 0x0db8))
        && a != 0x2002
        && (a & 0xfff0) != 0x3ff0
}

/// How far the password of a check got.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Login {
    /// Not sent, or the server answered it with a refusal that speaks for itself.
    #[default]
    NotSent,
    /// Sent, and the server has not said whether it was right.
    Unanswered,
    Accepted,
}

/// Why a mailbox check failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckError {
    /// The server rejected the password. It is never tried again.
    Rejected,
    /// The server declined for another reason: a limit, a busy maildrop, a protocol fault.
    Refused,
    /// No connection, or it broke.
    Unreachable,
}

impl From<io::Error> for CheckError {
    fn from(_: io::Error) -> Self {
        Self::Unreachable
    }
}

impl From<DialError> for CheckError {
    fn from(_: DialError) -> Self {
        Self::Unreachable
    }
}

#[derive(Debug, thiserror::Error)]
pub enum DialError {
    #[error("the port is not a mail port for this protocol")]
    Port,
    #[error("the server name does not resolve to public addresses only")]
    Address,
    #[error("connection failed: {0}")]
    Io(#[from] io::Error),
}

/// Resolves `host` once and returns the address to connect to. Any non-public answer refuses the
/// whole name, so a mixed or rebound answer cannot steer the connection inwards.
pub async fn resolve_public(net: &dyn Net, host: &str) -> Result<IpAddr, DialError> {
    let addresses = net.resolve(host).await?;
    match addresses.first() {
        Some(first) if addresses.iter().all(|a| is_public(*a)) => Ok(*first),
        _ => Err(DialError::Address),
    }
}

/// A TCP connection to exactly the address that was checked.
pub async fn dial(net: &dyn Net, host: &str, port: u16) -> Result<BoxStream, DialError> {
    let address = resolve_public(net, host).await?;
    let stream = tokio::time::timeout(CONNECT_TIMEOUT, net.connect(SocketAddr::new(address, port)))
        .await
        .map_err(|_| io::Error::from(io::ErrorKind::TimedOut))??;
    Ok(stream)
}

pub struct SystemNet {
    resolver: TokioAsyncResolver,
    tls: tokio_rustls::TlsConnector,
}

impl SystemNet {
    pub fn new() -> Result<Self, String> {
        let resolver =
            TokioAsyncResolver::tokio_from_system_conf().map_err(|e| format!("resolver: {e}"))?;
        let mut roots = rustls::RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let config = rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("tls: {e}"))?
        .with_root_certificates(roots)
        .with_no_client_auth();
        Ok(Self {
            resolver,
            tls: tokio_rustls::TlsConnector::from(Arc::new(config)),
        })
    }
}

/// A name without such records is an empty answer, not a failure.
fn records<T>(result: Result<T, ResolveError>) -> io::Result<Option<T>> {
    match result {
        Ok(found) => Ok(Some(found)),
        Err(error) if matches!(error.kind(), ResolveErrorKind::NoRecordsFound { .. }) => Ok(None),
        Err(error) => Err(io::Error::other(error.to_string())),
    }
}

fn plain_name(name: String) -> String {
    name.trim_end_matches('.').to_ascii_lowercase()
}

impl Net for SystemNet {
    fn resolve<'a>(&'a self, host: &'a str) -> BoxFuture<'a, io::Result<Vec<IpAddr>>> {
        async move {
            let found = records(self.resolver.lookup_ip(host).await)?;
            Ok(found.map(|ips| ips.iter().collect()).unwrap_or_default())
        }
        .boxed()
    }

    fn cnames<'a>(&'a self, host: &'a str) -> BoxFuture<'a, io::Result<Vec<String>>> {
        async move {
            let mut chain = Vec::new();
            let mut name = host.to_string();
            // A longer chain than this is not a mail server configuration.
            for _ in 0..8 {
                let found = records(self.resolver.lookup(name.as_str(), RecordType::CNAME).await)?;
                let target = found.and_then(|answer| {
                    answer
                        .iter()
                        .find_map(|data| data.as_cname().map(|c| plain_name(c.0.to_ascii())))
                });
                let Some(target) = target else { break };
                if chain.contains(&target) {
                    break;
                }
                chain.push(target.clone());
                name = target;
            }
            Ok(chain)
        }
        .boxed()
    }

    fn mx<'a>(&'a self, domain: &'a str) -> BoxFuture<'a, io::Result<Vec<String>>> {
        async move {
            let found = records(self.resolver.mx_lookup(domain).await)?;
            Ok(found
                .map(|answer| {
                    answer
                        .iter()
                        .map(|mx| plain_name(mx.exchange().to_ascii()))
                        .collect()
                })
                .unwrap_or_default())
        }
        .boxed()
    }

    fn connect(&self, address: SocketAddr) -> BoxFuture<'_, io::Result<BoxStream>> {
        async move {
            let stream = tokio::net::TcpStream::connect(address).await?;
            Ok(Box::new(stream) as BoxStream)
        }
        .boxed()
    }

    fn tls<'a>(&'a self, stream: BoxStream, host: &'a str) -> BoxFuture<'a, io::Result<BoxStream>> {
        async move {
            let name = ServerName::try_from(host.to_string())
                .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
            let stream = tokio::time::timeout(CONNECT_TIMEOUT, self.tls.connect(name, stream))
                .await
                .map_err(|_| io::Error::from(io::ErrorKind::TimedOut))??;
            Ok(Box::new(stream) as BoxStream)
        }
        .boxed()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_public_addresses_and_mail_ports_are_allowed() {
        for private in [
            "127.0.0.1",
            "168.63.129.16",
            "10.1.2.3",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "0.0.0.0",
            "224.0.0.1",
            "255.255.255.255",
            "198.18.0.1",
            "::1",
            "::",
            "fe80::1",
            "fc00::1",
            "::ffff:127.0.0.1",
            "64:ff9b::a00:1",
            "2002:a00:1::",
            "2001:db8::1",
        ] {
            assert!(!is_public(private.parse().unwrap()), "{private}");
        }
        for public in [
            "8.8.8.8",
            "223.130.200.107",
            "2606:4700::1111",
            "2001:4860::8888",
        ] {
            assert!(is_public(public.parse().unwrap()), "{public}");
        }
        assert_eq!(security_for(Protocol::Imap, 993), Some(Security::Tls));
        assert_eq!(security_for(Protocol::Imap, 143), Some(Security::StartTls));
        assert_eq!(security_for(Protocol::Pop3, 995), Some(Security::Tls));
        assert_eq!(security_for(Protocol::Pop3, 110), Some(Security::StartTls));
        assert_eq!(security_for(Protocol::Imap, 22), None);
        assert_eq!(security_for(Protocol::Imap, 995), None);
    }
}
