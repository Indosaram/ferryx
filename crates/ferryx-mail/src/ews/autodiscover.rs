//! Finding the EWS address of an on-premises mailbox, and refusing Exchange Online.
//! Autodiscover sends the password to the addresses it asks, so it runs only after the
//! user confirmed them; a redirect to another address needs a new confirmation.

use std::net::{SocketAddr, ToSocketAddrs as _};
use std::time::{Duration, Instant};

use ferryx_mail_core::error::AppError;
use reqwest::Url;
use serde::{Deserialize, Serialize};

use super::http::{EwsTransport, ReqwestEws, Session};
use super::soap;
use crate::discovery::is_public;

const PATH: &str = "/autodiscover/autodiscover.xml";

// The limits of mail server discovery (`crate::discovery`).
const DEADLINE: Duration = Duration::from_secs(10);
const MAX_ANSWER: usize = 64 * 1024;
const MAX_REDIRECTS: u8 = 3;

/// Hosts of Microsoft's cloud, where EWS is being retired in favor of Graph.
const ONLINE: [&str; 6] = [
    "outlook.com",
    "office365.com",
    "office.com",
    "onmicrosoft.com",
    "outlook.cn",
    "office365.us",
];

fn is_online_host(host: &str) -> bool {
    let host = host.trim().trim_end_matches('.').to_ascii_lowercase();
    ONLINE
        .iter()
        .any(|domain| host == *domain || host.ends_with(&format!(".{domain}")))
}

pub(super) fn online_refusal() -> AppError {
    AppError::Validation(
        "This mailbox is in Exchange Online, where Exchange Web Services is being retired. Add it with Microsoft sign-in (Outlook / Microsoft 365) instead; Ferryx then uses Microsoft Graph when IMAP is off.".into(),
    )
}

/// The EWS address for what the user typed: a host name or a full HTTPS address.
pub(crate) fn server_url(input: &str) -> Result<String, AppError> {
    let invalid = || AppError::Validation("enter the Exchange server's HTTPS address".into());
    let input = input.trim();
    let address = if input.contains("://") {
        input.to_string()
    } else {
        format!("https://{input}")
    };
    let mut url = Url::parse(&address).map_err(|_| invalid())?;
    let host = url.host_str().ok_or_else(invalid)?;
    if url.scheme() != "https" || !url.username().is_empty() || url.password().is_some() {
        return Err(invalid());
    }
    if is_online_host(host) {
        return Err(online_refusal());
    }
    if url.path() == "/" {
        url.set_path("/EWS/Exchange.asmx");
    }
    Ok(url.into())
}

fn domain_of(email: &str) -> Result<String, AppError> {
    let invalid = || AppError::Validation("enter a mail address".into());
    let (local, domain) = email.trim().rsplit_once('@').ok_or_else(invalid)?;
    if local.is_empty()
        || !domain.contains('.')
        || domain.contains(['/', '?', '#', ':', '\\', '%', ' '])
    {
        return Err(invalid());
    }
    let domain = domain.to_ascii_lowercase();
    if is_online_host(&domain) {
        return Err(online_refusal());
    }
    Ok(domain)
}

/// The addresses asked for `email`'s domain.
fn candidates(domain: &str) -> [String; 2] {
    [
        format!("https://autodiscover.{domain}{PATH}"),
        format!("https://{domain}{PATH}"),
    ]
}

/// Holds a password, so it is deliberately not `Debug`.
#[derive(Clone, Deserialize)]
pub struct DiscoverRequest {
    pub email: String,
    /// `DOMAIN\user` or a user principal name; the address when absent.
    #[serde(default)]
    pub username: Option<String>,
    pub password: String,
    /// A redirect address the user confirmed.
    #[serde(default)]
    pub url: Option<String>,
    /// How many redirects the user has followed to get here.
    #[serde(default)]
    pub redirects: u8,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "lowercase")]
pub enum Discovery {
    Found {
        url: String,
    },
    /// Another address must be asked; the user confirms it first.
    Redirect {
        url: Option<String>,
        email: Option<String>,
    },
    /// Nothing answered; the address has to be typed.
    Manual {
        reason: String,
    },
}

fn redirect_to_url(location: &str) -> Result<Discovery, AppError> {
    let url = Url::parse(location)
        .ok()
        .filter(|url| url.scheme() == "https")
        .ok_or_else(|| AppError::Validation("Autodiscover sent an unsafe redirect".into()))?;
    if url.host_str().is_some_and(is_online_host) {
        return Err(online_refusal());
    }
    Ok(Discovery::Redirect {
        url: Some(url.into()),
        email: None,
    })
}

/// The answer of one address; `None` when it has nothing to say about this mailbox.
fn parse_answer(body: &[u8]) -> Result<Option<Discovery>, AppError> {
    // A web page or other non-XML at one address does not end the search.
    let Ok(text) = soap::text_of(body) else {
        return Ok(None);
    };
    let Ok(document) = soap::parse(&text) else {
        return Ok(None);
    };
    let Some(account) = soap::find(&document, "Account") else {
        return Ok(None);
    };
    match soap::value(account, "Action").as_str() {
        "redirectUrl" => redirect_to_url(&soap::value(account, "RedirectUrl")).map(Some),
        "redirectAddr" => {
            let email = soap::value(account, "RedirectAddr");
            domain_of(&email)?;
            Ok(Some(Discovery::Redirect {
                url: None,
                email: Some(email),
            }))
        }
        _ => {
            // EXPR is the address that works from outside the company network too.
            let address = ["EXPR", "EXCH"].iter().find_map(|wanted| {
                account
                    .children()
                    .filter(|node| node.tag_name().name() == "Protocol")
                    .filter(|node| soap::value(*node, "Type") == *wanted)
                    .map(|node| soap::value(node, "EwsUrl"))
                    .find(|url| !url.is_empty())
            });
            address
                .map(|url| server_url(&url).map(|url| Discovery::Found { url }))
                .transpose()
        }
    }
}

/// The addresses of a redirect target, all of them public; a private one is refused.
fn redirect_target(
    address: &str,
    resolve: &mut impl FnMut(&str, u16) -> Vec<SocketAddr>,
) -> Result<Option<(String, Vec<SocketAddr>)>, AppError> {
    let url = Url::parse(address)
        .map_err(|_| AppError::Validation("the address must use HTTPS".into()))?;
    let host = url
        .host_str()
        .unwrap_or_default()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_string();
    let addresses = resolve(&host, url.port_or_known_default().unwrap_or(443));
    if addresses.is_empty() {
        return Ok(None);
    }
    if !addresses.iter().all(|socket| is_public(socket.ip())) {
        return Err(AppError::Validation(
            "Autodiscover redirected into a private network, so Ferryx refused it. Enter the server address instead.".into(),
        ));
    }
    Ok(Some((host, addresses)))
}

fn discover_with<T: EwsTransport>(
    mut resolve: impl FnMut(&str, u16) -> Vec<SocketAddr>,
    mut connect: impl FnMut(&str, Option<(&str, &[SocketAddr])>) -> Result<T, AppError>,
    request: &DiscoverRequest,
) -> Result<Discovery, AppError> {
    let domain = domain_of(&request.email)?;
    let addresses = match &request.url {
        Some(url) => {
            let url = Url::parse(url)
                .ok()
                .filter(|url| url.scheme() == "https")
                .ok_or_else(|| AppError::Validation("the address must use HTTPS".into()))?;
            if url.host_str().is_some_and(is_online_host) {
                return Err(online_refusal());
            }
            vec![url.to_string()]
        }
        None => candidates(&domain).to_vec(),
    };
    let username = request
        .username
        .clone()
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| request.email.trim().to_string());
    let body = format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
<Autodiscover xmlns=\"http://schemas.microsoft.com/exchange/autodiscover/outlook/requestschema/2006\">\
<Request><EMailAddress>{}</EMailAddress>\
<AcceptableResponseSchema>http://schemas.microsoft.com/exchange/autodiscover/outlook/responseschema/2006a</AcceptableResponseSchema>\
</Request></Autodiscover>",
        soap::escape(request.email.trim())
    );
    let mut reason = String::from("no Autodiscover address answered for this domain");
    // Past the first answer every address was chosen by a server, not by the user's mail
    // address, so it may not lead into a private network.
    let redirected = request.url.is_some() || request.redirects > 0;
    let follow = |found: Discovery| match found {
        Discovery::Redirect { .. } if request.redirects >= MAX_REDIRECTS => Err(
            AppError::Validation("Autodiscover redirected too many times".into()),
        ),
        found => Ok(found),
    };
    for address in addresses {
        let pinned = if redirected {
            match redirect_target(&address, &mut resolve)? {
                Some(target) => Some(target),
                None => continue,
            }
        } else {
            None
        };
        let pinned = pinned
            .as_ref()
            .map(|(host, sockets)| (host.as_str(), sockets.as_slice()));
        let mut session = Session::new(
            connect(&address, pinned)?,
            username.clone(),
            request.password.clone(),
        );
        match session
            .post(body.as_bytes())
            .map_err(|error| error.into_app_error())
        {
            Ok(response) if response.status == 200 && response.body.len() <= MAX_ANSWER => {
                if let Some(answer) = parse_answer(&response.body)? {
                    return follow(answer);
                }
            }
            Ok(response) if response.status == 200 => {
                reason = "Autodiscover sent too large an answer".into();
            }
            Ok(response) if matches!(response.status, 301 | 302 | 303 | 307 | 308) => {
                if let Some(location) = &response.location {
                    return follow(redirect_to_url(location)?);
                }
            }
            Ok(response) => reason = format!("Autodiscover answered {}", response.status),
            // A refused password is not tried at the next address: it could lock the account.
            Err(error @ AppError::Auth(_)) => return Err(error),
            Err(error) => reason = error.to_string(),
        }
    }
    Ok(Discovery::Manual { reason })
}

/// Blocking. Call only after the user confirmed where the password goes.
pub fn discover(request: &DiscoverRequest) -> Result<Discovery, AppError> {
    let deadline = Instant::now() + DEADLINE;
    discover_with(
        |host, port| {
            (host, port)
                .to_socket_addrs()
                .map(Iterator::collect)
                .unwrap_or_default()
        },
        |url, pinned| ReqwestEws::until(url, deadline, pinned),
        request,
    )
}

#[cfg(test)]
pub(super) fn discover_for_test<T: EwsTransport>(
    resolve: impl FnMut(&str, u16) -> Vec<SocketAddr>,
    mut connect: impl FnMut(&str) -> Result<T, AppError>,
    request: &DiscoverRequest,
) -> Result<Discovery, AppError> {
    discover_with(resolve, |url, _| connect(url), request)
}
