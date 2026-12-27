//! Which mail providers may be watched, decided by where the server name really leads.

use std::io;

use crate::net::Net;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Access {
    /// The owner recorded that watching is permitted.
    Allowed,
    /// No terms check or answer recorded yet.
    Unconfirmed,
    Refused,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Provider {
    pub name: &'static str,
    pub domains: &'static [&'static str],
    pub access: Access,
}

/// One row per preset provider, matched by registrable domain. Change a row's access only when
/// the owner records a terms check or answer.
pub const PROVIDERS: &[Provider] = &[
    Provider {
        name: "naver",
        domains: &["naver.com"],
        access: Access::Allowed,
    },
    Provider {
        name: "daum",
        domains: &["daum.net", "hanmail.net", "kakao.com"],
        access: Access::Unconfirmed,
    },
    Provider {
        name: "nate",
        domains: &["nate.com"],
        access: Access::Unconfirmed,
    },
    Provider {
        name: "google",
        domains: &["gmail.com", "googlemail.com", "google.com"],
        access: Access::Unconfirmed,
    },
    Provider {
        name: "microsoft",
        domains: &[
            "outlook.com",
            "office365.com",
            "office.com",
            "hotmail.com",
            "live.com",
        ],
        access: Access::Unconfirmed,
    },
    Provider {
        name: "apple",
        domains: &["me.com", "icloud.com", "mac.com", "apple.com"],
        access: Access::Unconfirmed,
    },
    Provider {
        name: "yahoo",
        domains: &["yahoo.com", "yahoo.co.jp", "yahoodns.net", "aol.com"],
        access: Access::Unconfirmed,
    },
    Provider {
        name: "zoho",
        domains: &["zoho.com", "zoho.eu"],
        access: Access::Unconfirmed,
    },
    Provider {
        name: "yandex",
        domains: &["yandex.com", "yandex.net", "yandex.ru"],
        access: Access::Unconfirmed,
    },
    Provider {
        name: "gmx",
        domains: &["gmx.com", "gmx.net"],
        access: Access::Unconfirmed,
    },
    Provider {
        name: "fastmail",
        domains: &["fastmail.com", "messagingengine.com"],
        access: Access::Unconfirmed,
    },
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Verdict {
    pub access: Access,
    /// Naver's fixed schedule applies however the server was named.
    pub naver: bool,
}

fn provider_of(host: &str) -> Option<&'static Provider> {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    PROVIDERS.iter().find(|provider| {
        provider.domains.iter().any(|domain| {
            host == *domain
                || host
                    .strip_suffix(domain)
                    .is_some_and(|rest| rest.ends_with('.'))
        })
    })
}

/// Looks at the typed host, every name it is an alias for, and the MX of the host and of its
/// registrable domain. The strictest match wins; a server of no listed provider is allowed.
pub async fn classify(net: &dyn Net, host: &str) -> io::Result<Verdict> {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    let mut names = vec![host.clone()];
    names.extend(net.cnames(&host).await?);
    names.extend(net.mx(&host).await?);
    if let Some(domain) = psl::domain_str(&host).filter(|domain| *domain != host) {
        names.extend(net.mx(domain).await?);
    }
    let matched: Vec<&Provider> = names.iter().filter_map(|name| provider_of(name)).collect();
    Ok(Verdict {
        access: matched
            .iter()
            .map(|p| p.access)
            .max()
            .unwrap_or(Access::Allowed),
        naver: matched.iter().any(|p| p.name == "naver"),
    })
}
