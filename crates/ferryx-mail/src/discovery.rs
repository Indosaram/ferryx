//! Server settings for a custom mail domain.
//!
//! Known presets live in the UI's provider table (the single source for them), which is
//! consulted first; this module is asked only for other domains. It tries, in order, the
//! domain's HTTPS Mozilla autoconfig URLs, Mozilla's ISPDB (by domain only) and RFC 6186 SRV
//! records, and otherwise answers that the settings have to be typed. The full address never
//! leaves this process, and no credential is involved: the caller shows the hosts and waits
//! for confirmation before it sends a password anywhere.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use ferryx_mail_core::models::account::Encryption;
use reqwest::Url;
use serde::Serialize;

use crate::error::{MailFfiError, Result};

/// One deadline for the whole search.
const DEADLINE: Duration = Duration::from_secs(10);
const MAX_RESPONSE_BYTES: usize = 64 * 1024;
const MAX_REDIRECTS: usize = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    Autoconfig,
    Ispdb,
    Srv,
}

#[derive(Debug, Clone, Serialize)]
pub struct Settings {
    pub source: Source,
    pub imap_host: String,
    pub imap_port: u16,
    pub imap_encryption: Encryption,
    pub smtp_host: String,
    pub smtp_port: u16,
    pub smtp_encryption: Encryption,
    /// The login name the provider asks for, when it says.
    pub username: Option<String>,
    /// The other domain that answered after a redirect; the user must see it.
    pub redirected_to: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "status", rename_all = "lowercase")]
pub enum Discovery {
    Found(Settings),
    /// Nothing usable was found. `refused` says an unsafe redirect stopped the search.
    Manual {
        refused: bool,
    },
}

struct Reply {
    status: u16,
    location: Option<String>,
    body: Vec<u8>,
}

struct SrvRecord {
    priority: u16,
    weight: u16,
    port: u16,
    target: String,
}

/// The network the search uses, so its rules can be exercised without one.
trait Network: Sync {
    async fn resolve(&self, host: &str) -> Vec<IpAddr>;
    /// One GET without following redirects, connected only to `addresses`. A body longer
    /// than the limit is cut just past it.
    async fn get(&self, url: &Url, addresses: &[IpAddr]) -> Option<Reply>;
    async fn srv(&self, name: &str) -> Vec<SrvRecord>;
}

struct Address {
    address: String,
    local_part: String,
    /// Lower-case ASCII (punycode) form.
    domain: String,
}

fn parse_address(email: &str) -> Result<Address> {
    let invalid = || MailFfiError::InvalidRequest("email is not a mail address".into());
    let email = email.trim();
    let (local_part, domain) = email.rsplit_once('@').ok_or_else(invalid)?;
    if local_part.is_empty() || domain.contains(['/', '?', '#', ':', '@', '\\', '%']) {
        return Err(invalid());
    }
    let url = Url::parse(&format!("https://{domain}/")).map_err(|_| invalid())?;
    let domain = url.host_str().ok_or_else(invalid)?.to_ascii_lowercase();
    if !is_dns_name(&domain) {
        return Err(invalid());
    }
    Ok(Address {
        address: email.to_string(),
        local_part: local_part.to_string(),
        domain,
    })
}

/// A dotted DNS name, never an IP address or a single label such as `localhost`.
fn is_dns_name(host: &str) -> bool {
    host.len() <= 253
        && host.contains('.')
        && host.parse::<IpAddr>().is_err()
        && host.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && label
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        })
}

fn is_public_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    !(a == 0
        || ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_multicast()
        || ip.is_documentation()
        || a >= 240
        || (a == 100 && (64..128).contains(&b))
        || (a == 192 && b == 0 && c == 0)
        || (a == 198 && (b == 18 || b == 19)))
}

pub(crate) fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_public_v4(v4),
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_public_v4(v4);
            }
            let segments = v6.segments();
            // NAT64, which IPv6-only phone networks use to reach IPv4 servers.
            if segments[..6] == [0x64, 0xff9b, 0, 0, 0, 0] {
                let [.., a, b, c, d] = v6.octets();
                return is_public_v4(Ipv4Addr::new(a, b, c, d));
            }
            is_global_unicast(v6)
        }
    }
}

fn is_global_unicast(ip: Ipv6Addr) -> bool {
    let segments = ip.segments();
    segments[0] & 0xe000 == 0x2000
        && !(segments[0] == 0x2001 && segments[1] == 0x0db8)
        && segments[0] != 0x2002
}

enum Fetched {
    Document {
        body: Vec<u8>,
        redirected_to: Option<String>,
    },
    Nothing,
    Refused,
}

async fn fetch<N: Network>(network: &N, start: &str, domain: &str) -> Fetched {
    let Ok(mut url) = Url::parse(start) else {
        return Fetched::Nothing;
    };
    let first_host = url.host_str().unwrap_or_default().to_string();
    for hop in 0..=MAX_REDIRECTS {
        if url.scheme() != "https" {
            return Fetched::Refused;
        }
        let Some(host) = url.host_str().map(str::to_string) else {
            return Fetched::Refused;
        };
        let literal = host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .parse::<IpAddr>();
        let addresses = match literal {
            Ok(ip) => vec![ip],
            Err(_) => network.resolve(&host).await,
        };
        if addresses.is_empty() {
            return Fetched::Nothing;
        }
        if !addresses.iter().copied().all(is_public) {
            // An intranet name for the domain itself is skipped; being sent there is refused.
            return if hop == 0 {
                Fetched::Nothing
            } else {
                Fetched::Refused
            };
        }
        let Some(reply) = network.get(&url, &addresses).await else {
            return Fetched::Nothing;
        };
        if (300..400).contains(&reply.status) {
            let Some(next) = reply.location.and_then(|to| url.join(&to).ok()) else {
                return Fetched::Nothing;
            };
            url = next;
            continue;
        }
        if reply.status != 200 || reply.body.len() > MAX_RESPONSE_BYTES {
            return Fetched::Nothing;
        }
        let elsewhere =
            host != first_host && host != domain && !host.ends_with(&format!(".{domain}"));
        return Fetched::Document {
            body: reply.body,
            redirected_to: elsewhere.then_some(host),
        };
    }
    Fetched::Refused
}

struct Server {
    host: String,
    port: u16,
    encryption: Encryption,
    username: Option<String>,
}

fn substitute(template: &str, address: &Address) -> Option<String> {
    let value = template
        .replace("%EMAILADDRESS%", &address.address)
        .replace("%EMAILLOCALPART%", &address.local_part)
        .replace("%EMAILDOMAIN%", &address.domain);
    (!value.is_empty() && !value.contains('%')).then_some(value)
}

/// The first server of `tag`/`kind` that uses TLS; plaintext offers are ignored.
fn server(
    document: &roxmltree::Document<'_>,
    tag: &str,
    kind: &str,
    address: &Address,
) -> Option<Server> {
    document
        .descendants()
        .filter(|node| node.has_tag_name(tag) && node.attribute("type") == Some(kind))
        .find_map(|node| {
            let text = |name: &str| {
                node.children()
                    .find(|child| child.has_tag_name(name))
                    .and_then(|child| child.text())
                    .map(str::trim)
            };
            let encryption = match text("socketType")? {
                "SSL" => Encryption::Tls,
                "STARTTLS" => Encryption::StartTls,
                _ => return None,
            };
            let host = substitute(text("hostname")?, address)?.to_ascii_lowercase();
            let port: u16 = text("port")?.parse().ok().filter(|port| *port > 0)?;
            is_dns_name(&host).then(|| Server {
                host,
                port,
                encryption,
                username: text("username").and_then(|name| substitute(name, address)),
            })
        })
}

fn settings(
    source: Source,
    imap: Server,
    smtp: Server,
    redirected_to: Option<String>,
) -> Discovery {
    Discovery::Found(Settings {
        source,
        imap_host: imap.host,
        imap_port: imap.port,
        imap_encryption: imap.encryption,
        smtp_host: smtp.host,
        smtp_port: smtp.port,
        smtp_encryption: smtp.encryption,
        username: imap.username,
        redirected_to,
    })
}

fn parse_autoconfig(body: &[u8], address: &Address) -> Option<(Server, Server)> {
    let text = std::str::from_utf8(body).ok()?;
    // roxmltree refuses DTDs by default, so there is no entity expansion.
    let document = roxmltree::Document::parse(text).ok()?;
    if !document.root_element().has_tag_name("clientConfig") {
        return None;
    }
    Some((
        server(&document, "incomingServer", "imap", address)?,
        server(&document, "outgoingServer", "smtp", address)?,
    ))
}

/// The preferred record of `service`; a `.` target means the domain does not offer it.
async fn srv_server<N: Network>(
    network: &N,
    service: &str,
    domain: &str,
    encryption: Encryption,
) -> Option<Server> {
    let records = network.srv(&format!("{service}._tcp.{domain}.")).await;
    records
        .into_iter()
        .filter_map(|record| {
            let host = record.target.trim_end_matches('.').to_ascii_lowercase();
            (record.port > 0 && is_dns_name(&host)).then_some((record, host))
        })
        .min_by_key(|(record, _)| (record.priority, std::cmp::Reverse(record.weight)))
        .map(|(record, host)| Server {
            host,
            port: record.port,
            encryption,
            username: None,
        })
}

async fn search<N: Network>(network: &N, address: &Address) -> Discovery {
    let domain = &address.domain;
    let documents = [
        (
            Source::Autoconfig,
            format!("https://autoconfig.{domain}/mail/config-v1.1.xml"),
        ),
        (
            Source::Autoconfig,
            format!("https://{domain}/.well-known/autoconfig/mail/config-v1.1.xml"),
        ),
        (
            Source::Ispdb,
            format!("https://autoconfig.thunderbird.net/v1.1/{domain}"),
        ),
    ];
    for (source, url) in documents {
        match fetch(network, &url, domain).await {
            Fetched::Refused => return Discovery::Manual { refused: true },
            Fetched::Nothing => {}
            Fetched::Document {
                body,
                redirected_to,
            } => {
                if let Some((imap, smtp)) = parse_autoconfig(&body, address) {
                    return settings(source, imap, smtp, redirected_to);
                }
            }
        }
    }

    let imap = match srv_server(network, "_imaps", domain, Encryption::Tls).await {
        Some(server) => Some(server),
        None => srv_server(network, "_imap", domain, Encryption::StartTls).await,
    };
    let smtp = match srv_server(network, "_submissions", domain, Encryption::Tls).await {
        Some(server) => Some(server),
        None => srv_server(network, "_submission", domain, Encryption::StartTls).await,
    };
    match (imap, smtp) {
        (Some(imap), Some(smtp)) => settings(Source::Srv, imap, smtp, None),
        _ => Discovery::Manual { refused: false },
    }
}

async fn discover<N: Network>(network: &N, email: &str) -> Result<Discovery> {
    let address = parse_address(email)?;
    Ok(tokio::time::timeout(DEADLINE, search(network, &address))
        .await
        .unwrap_or(Discovery::Manual { refused: false }))
}

struct SystemNetwork;

/// Appends `chunk`, keeping at most one byte past the limit. `false` once it is exceeded.
fn append_capped(body: &mut Vec<u8>, chunk: &[u8]) -> bool {
    let room = (MAX_RESPONSE_BYTES + 1).saturating_sub(body.len());
    body.extend_from_slice(&chunk[..chunk.len().min(room)]);
    body.len() <= MAX_RESPONSE_BYTES
}

/// The system's DNS configuration on computers. Phones have no resolver file, so the SRV
/// lookup there uses the resolver library's built-in public servers.
fn resolver() -> Option<hickory_resolver::TokioResolver> {
    #[cfg(any(target_os = "ios", target_os = "android"))]
    {
        Some(
            hickory_resolver::Resolver::builder_with_config(
                hickory_resolver::config::ResolverConfig::default(),
                hickory_resolver::name_server::TokioConnectionProvider::default(),
            )
            .build(),
        )
    }
    #[cfg(not(any(target_os = "ios", target_os = "android")))]
    {
        hickory_resolver::TokioResolver::builder_tokio()
            .map(|builder| builder.build())
            .map_err(|error| log::warn!("[mail] no system DNS configuration: {error}"))
            .ok()
    }
}

impl Network for SystemNetwork {
    async fn resolve(&self, host: &str) -> Vec<IpAddr> {
        tokio::net::lookup_host((host, 443))
            .await
            .map(|addresses| addresses.map(|address| address.ip()).collect())
            .unwrap_or_default()
    }

    async fn get(&self, url: &Url, addresses: &[IpAddr]) -> Option<Reply> {
        let host = url.host_str()?;
        let port = url.port_or_known_default()?;
        let sockets: Vec<SocketAddr> = addresses
            .iter()
            .map(|ip| SocketAddr::new(*ip, port))
            .collect();
        // Pinned to the checked addresses, so a second DNS answer cannot redirect the
        // request into a private network. A proxy would resolve on its own.
        let client = ferryx_mail_core::tls::http_client_builder()
            .ok()?
            .https_only(true)
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .resolve_to_addrs(host, &sockets)
            .build()
            .ok()?;
        let mut response = client.get(url.clone()).send().await.ok()?;
        let status = response.status().as_u16();
        let location = response
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|value| value.to_str().ok())
            .map(str::to_string);
        let mut body = Vec::new();
        if status == 200 {
            while let Some(chunk) = response.chunk().await.ok()? {
                if !append_capped(&mut body, &chunk) {
                    break;
                }
            }
        }
        Some(Reply {
            status,
            location,
            body,
        })
    }

    async fn srv(&self, name: &str) -> Vec<SrvRecord> {
        let Some(resolver) = resolver() else {
            return Vec::new();
        };
        match resolver.srv_lookup(name).await {
            Ok(lookup) => lookup
                .iter()
                .map(|record| SrvRecord {
                    priority: record.priority(),
                    weight: record.weight(),
                    port: record.port(),
                    target: record.target().to_ascii(),
                })
                .collect(),
            Err(_) => Vec::new(),
        }
    }
}

/// Discover the servers for `email`'s domain (`DiscoverMailSettings`).
pub async fn discover_mail_settings(email: &str) -> Result<Discovery> {
    discover(&SystemNetwork, email).await
}

#[cfg(test)]
#[path = "discovery_tests.rs"]
mod tests;
