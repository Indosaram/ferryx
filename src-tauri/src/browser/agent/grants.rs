//! What an origin grant covers: one exact origin, a registrable domain and its subdomains, or
//! every web origin.
//!
//! Canonical spellings (also the wire and persisted form, and what `revoke` takes back):
//!
//! | Request                         | Canonical                    | Covers                                         |
//! |---------------------------------|------------------------------|------------------------------------------------|
//! | `https://a.example.com/path`    | `https://a.example.com:443`  | that exact origin (scheme, host, port)         |
//! | `*.example.com`                 | `https://*.example.com:443`  | `example.com` and every subdomain, https, 443  |
//! | `http://*.example.com:8080`     | `http://*.example.com:8080`  | the same names, http on port 8080 only         |
//! | `*`                             | `*`                          | every http(s) origin, `localhost` and IPs too  |
//!
//! Domain patterns:
//! - match the named domain itself and any name ending in `.<domain>`; a label boundary is
//!   required, so `*.example.com` never matches `evilexample.com` or `example.com.evil.test`;
//! - fix the scheme (https unless `http://` is written) and the port (the scheme default unless
//!   one is written): `http://a.example.com` is not covered by `*.example.com`;
//! - are normalized like a URL host (lowercase, IDNA to punycode), so `*.BÜCHER.example` and
//!   `*.xn--bcher-kva.example` are the same grant;
//! - must name a registrable domain or a name below one: a public suffix alone (`*.com`,
//!   `*.co.uk`, `*.github.io`), a bare single label (`*.localhost`), an IP literal or a name with
//!   a trailing dot is refused. A page host spelled with a trailing dot (`a.example.com.`) is not
//!   covered either: it is a distinct origin to the browser, so it fails closed.
//!
//! Broad grants (domain or all-sites) satisfy only tools whose authority is the page itself:
//! see [`broad_grants_cover`]. Vault credential use and the credential-store tools (cookies,
//! storage, state export/import) always need an exact-origin grant.

use std::cmp::Ordering;
use std::fmt;

use serde::{Deserialize, Serialize};

use super::authority::Origin;
use super::catalog::{GrantScope, Scope, ToolId};
use super::protocol::AuthorityError;

/// How wide a grant is. Shown by the approval card and Settings so broad grants stand out.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum GrantBreadth {
    #[default]
    Exact,
    Domain,
    AllSites,
}

/// The canonical all-sites spelling.
pub const ALL_SITES: &str = "*";

/// The set of origins one grant covers.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum GrantTarget {
    Exact(Origin),
    Domain {
        scheme: String,
        domain: String,
        port: u16,
    },
    AllSites,
}

const fn refused(reason: &'static str) -> AuthorityError {
    AuthorityError::Forbidden { tool: None, reason }
}

impl GrantTarget {
    /// Parses a grant request: an http(s) URL or origin, a `*.domain` pattern (optionally with
    /// `http://`/`https://` and a port), or `*` for every site.
    pub fn parse(raw: &str) -> Result<Self, AuthorityError> {
        let raw = raw.trim();
        if raw == ALL_SITES {
            return Ok(Self::AllSites);
        }
        if raw.contains('*') {
            return Self::parse_domain(raw);
        }
        Origin::parse(raw).map(Self::Exact)
    }

    fn parse_domain(raw: &str) -> Result<Self, AuthorityError> {
        let pattern = refused(
            "a domain grant is `*.<domain>`, optionally with http:// or https:// and a port, and nothing else",
        );
        let (scheme, rest) = match raw.split_once("://") {
            Some((scheme, rest)) => (scheme.to_ascii_lowercase(), rest),
            None => ("https".to_string(), raw),
        };
        if scheme != "https" && scheme != "http" {
            return Err(pattern);
        }
        let rest = rest.strip_suffix('/').unwrap_or(rest);
        let host_port = rest.strip_prefix("*.").ok_or_else(|| pattern.clone())?;
        if host_port.is_empty()
            || host_port
                .chars()
                .any(|c| matches!(c, '*' | '/' | '\\' | '?' | '#' | '@') || c.is_whitespace())
        {
            return Err(pattern);
        }
        let url =
            url::Url::parse(&format!("{scheme}://{host_port}/")).map_err(|_| pattern.clone())?;
        let domain = match url.host() {
            Some(url::Host::Domain(domain)) => domain.to_ascii_lowercase(),
            Some(_) => {
                return Err(refused(
                    "a domain grant cannot name an IP address; grant the exact origin instead",
                ))
            }
            None => return Err(pattern),
        };
        if domain.ends_with('.') || domain.is_empty() {
            return Err(refused("a domain grant cannot end with a dot"));
        }
        // The pattern must sit at or below a registrable domain: never a whole public suffix.
        if is_public_suffix(&domain) {
            return Err(refused(
                "a domain grant must name a registrable domain, never a public suffix such as com, co.uk or github.io",
            ));
        }
        let port = url.port_or_known_default().ok_or(pattern)?;
        Ok(Self::Domain {
            scheme,
            domain,
            port,
        })
    }

    pub const fn breadth(&self) -> GrantBreadth {
        match self {
            Self::Exact(_) => GrantBreadth::Exact,
            Self::Domain { .. } => GrantBreadth::Domain,
            Self::AllSites => GrantBreadth::AllSites,
        }
    }

    pub const fn is_broad(&self) -> bool {
        !matches!(self, Self::Exact(_))
    }

    /// Whether this grant covers the (already validated) page origin.
    pub fn covers(&self, origin: &Origin) -> bool {
        match self {
            Self::Exact(exact) => exact == origin,
            Self::AllSites => true,
            Self::Domain {
                scheme,
                domain,
                port,
            } => {
                let Some(url) = origin.url() else {
                    return false;
                };
                let Some(url::Host::Domain(host)) = url.host() else {
                    return false;
                };
                url.scheme() == scheme
                    && url.port_or_known_default() == Some(*port)
                    && (host == domain
                        || host
                            .strip_suffix(domain.as_str())
                            .is_some_and(|prefix| prefix.ends_with('.') && prefix.len() > 1))
            }
        }
    }

    /// The canonical spelling.
    pub fn canonical(&self) -> String {
        match self {
            Self::Exact(origin) => origin.as_str().to_string(),
            Self::Domain {
                scheme,
                domain,
                port,
            } => format!("{scheme}://*.{domain}:{port}"),
            Self::AllSites => ALL_SITES.to_string(),
        }
    }
}

impl fmt::Display for GrantTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.canonical())
    }
}

impl Serialize for GrantTarget {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.canonical())
    }
}

impl PartialOrd for GrantTarget {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// All-sites first, then domains, then exact origins, each alphabetically.
impl Ord for GrantTarget {
    fn cmp(&self, other: &Self) -> Ordering {
        let rank = |target: &Self| match target.breadth() {
            GrantBreadth::AllSites => 0,
            GrantBreadth::Domain => 1,
            GrantBreadth::Exact => 2,
        };
        rank(self)
            .cmp(&rank(other))
            .then_with(|| self.canonical().cmp(&other.canonical()))
    }
}

/// Multi-label public suffixes a domain grant must never name on its own: the common
/// second-level registries of country-code TLDs and the shared hosting suffixes where every
/// subdomain belongs to a different tenant. This is an embedded subset of the Public Suffix
/// List, kept small on purpose; [`is_public_suffix`] also refuses any `<generic>.<cc>` name
/// (`co.il`, `com.ar`, ...) so ccTLD registries that are not listed still fail closed.
const MULTI_LABEL_PUBLIC_SUFFIXES: &[&str] = &[
    // Country-code registries whose shape the generic rule below does not cover.
    "ltd.uk",
    "plc.uk",
    "me.uk",
    "nhs.uk",
    "police.uk",
    "sch.uk",
    "ne.jp",
    "or.jp",
    "ad.jp",
    "ed.jp",
    "gr.jp",
    "lg.jp",
    "ne.kr",
    "or.kr",
    "go.kr",
    "re.kr",
    "pe.kr",
    "hs.kr",
    "ms.kr",
    "es.kr",
    "sc.kr",
    "kg.kr",
    "id.au",
    "asn.au",
    "csiro.au",
    "net.nz",
    "gen.nz",
    "school.nz",
    "govt.nz",
    "idv.tw",
    "firm.in",
    "ind.in",
    "gen.in",
    "res.in",
    // Shared hosting: every subdomain is a different owner.
    "github.io",
    "gitlab.io",
    "githubusercontent.com",
    "pages.dev",
    "workers.dev",
    "vercel.app",
    "netlify.app",
    "netlify.com",
    "herokuapp.com",
    "appspot.com",
    "web.app",
    "firebaseapp.com",
    "blogspot.com",
    "cloudfront.net",
    "amazonaws.com",
    "s3.amazonaws.com",
    "azurewebsites.net",
    "azurestaticapps.net",
    "cloudapp.net",
    "fly.dev",
    "onrender.com",
    "ngrok.io",
    "ngrok-free.app",
    "ngrok.app",
    "glitch.me",
    "repl.co",
    "replit.dev",
    "surge.sh",
    "now.sh",
    "deno.dev",
    "r2.dev",
    "trycloudflare.com",
    "readthedocs.io",
    "bitbucket.io",
    "wordpress.com",
    "tumblr.com",
    "myshopify.com",
    "azureedge.net",
    "web.core.windows.net",
    "run.app",
    "cloudfunctions.net",
];

/// Second-level labels country-code registries sell names under (`co.uk`, `com.au`, `ac.jp`).
const GENERIC_SECOND_LEVEL_LABELS: &[&str] = &[
    "ac", "co", "com", "edu", "gob", "gov", "mil", "net", "nic", "nom", "org",
];

/// Whether `domain` (lowercase, punycode, no trailing dot) is a public suffix rather than a name
/// at or below a registrable domain: a single label, a listed multi-label suffix, or a generic
/// second-level label under a two-letter country code.
fn is_public_suffix(domain: &str) -> bool {
    let mut labels = domain.rsplit('.');
    let (Some(tld), Some(second)) = (labels.next(), labels.next()) else {
        return true;
    };
    if labels.next().is_none()
        && tld.len() == 2
        && tld.bytes().all(|b| b.is_ascii_alphabetic())
        && GENERIC_SECOND_LEVEL_LABELS.contains(&second)
    {
        return true;
    }
    MULTI_LABEL_PUBLIC_SUFFIXES.contains(&domain)
}

/// Whether a domain or all-sites grant may satisfy `tool`'s origin-grant obligation.
///
/// Broad grants cover what the page itself exposes to a reader, a clicker or a script: observe,
/// act, navigate, eval and the like. They never cover:
/// - vault tools: a credential is filled only on an origin the user granted by name;
/// - tools that need an eval grant without being eval themselves (cookies, storage, state
///   export/import): they reach the profile's credential stores, including HttpOnly session
///   cookies no page script can read, so an all-sites eval grant must not become "read every
///   session cookie of every site".
///
/// File and native one-shot approvals are separate obligations and still apply on top.
pub fn broad_grants_cover(tool: ToolId) -> bool {
    let spec = tool.spec();
    if spec.scope == Scope::Vault {
        return false;
    }
    !(spec.origin_grant == Some(GrantScope::Eval) && spec.scope != Scope::Eval)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn origin(raw: &str) -> Origin {
        Origin::parse(raw).unwrap_or_else(|error| panic!("{raw}: {error}"))
    }

    fn domain(raw: &str) -> GrantTarget {
        GrantTarget::parse(raw).unwrap_or_else(|error| panic!("{raw}: {error}"))
    }

    #[test]
    fn spellings_parse_to_canonical_targets() {
        assert_eq!(domain("*").canonical(), "*");
        assert_eq!(domain(" * ").breadth(), GrantBreadth::AllSites);
        assert_eq!(
            domain("*.Example.COM").canonical(),
            "https://*.example.com:443"
        );
        assert_eq!(
            domain("https://*.example.com/").canonical(),
            "https://*.example.com:443"
        );
        assert_eq!(
            domain("HTTP://*.example.com").canonical(),
            "http://*.example.com:80"
        );
        assert_eq!(
            domain("http://*.example.com:8080").canonical(),
            "http://*.example.com:8080"
        );
        assert_eq!(
            domain("https://a.example.com/x?y").canonical(),
            "https://a.example.com:443"
        );
        assert_eq!(
            domain("https://a.example.com/x").breadth(),
            GrantBreadth::Exact
        );
        // Canonical spellings parse back to themselves (this is what revoke receives).
        for raw in [
            "*",
            "https://*.example.com:443",
            "http://*.example.com:8080",
            "https://a.example.com:443",
        ] {
            assert_eq!(domain(raw).canonical(), raw);
            assert_eq!(domain(&domain(raw).canonical()), domain(raw));
        }
    }

    #[test]
    fn idn_patterns_are_punycode_normalized() {
        let unicode = domain("*.BÜCHER.example");
        assert_eq!(unicode.canonical(), "https://*.xn--bcher-kva.example:443");
        assert_eq!(unicode, domain("*.xn--bcher-kva.example"));
        assert!(unicode.covers(&origin("https://shop.bücher.example/")));
        assert!(unicode.covers(&origin("https://xn--bcher-kva.example/")));
        // A homograph is a different name.
        assert!(!unicode.covers(&origin("https://bucher.example/")));
    }

    #[test]
    fn domain_patterns_match_the_domain_and_subdomains_at_a_label_boundary() {
        let target = domain("*.example.com");
        for covered in [
            "https://example.com/",
            "https://a.example.com/",
            "https://a.b.example.com:443/path",
            "https://A.EXAMPLE.com/",
        ] {
            assert!(target.covers(&origin(covered)), "{covered}");
        }
        for not_covered in [
            "https://evilexample.com/",
            "https://example.com.evil.test/",
            "https://example.co/",
            "https://com/",
            "http://a.example.com/",
            "https://a.example.com:8443/",
            "https://a.example.com./",
            "https://example.com./",
            "https://93.184.216.34/",
        ] {
            assert!(!target.covers(&origin(not_covered)), "{not_covered}");
        }
        let http = domain("http://*.example.com:8080");
        assert!(http.covers(&origin("http://a.example.com:8080/")));
        assert!(!http.covers(&origin("http://a.example.com/")));
        assert!(!http.covers(&origin("https://a.example.com:8080/")));
    }

    #[test]
    fn public_suffixes_ips_bare_labels_and_malformed_patterns_are_refused() {
        for raw in [
            "*.com",
            "*.co.uk",
            "*.github.io",
            "*.com.au",
            "*.co.il",
            "*.vercel.app",
            "*.s3.amazonaws.com",
            "*.localhost",
            "*.LOCALHOST",
            "*.127.0.0.1",
            "*.[::1]",
            "*.0x7f.1",
            "*.example.com.",
            "*.",
            "*",
            "**.example.com",
            "*.*.example.com",
            "*example.com",
            "a.*.example.com",
            "*.example.com/path",
            "*.example.com?q",
            "*.example.com#f",
            "*.user@example.com",
            "ftp://*.example.com",
            "file://*.example.com",
            "https://*",
            "*.exa mple.com",
        ] {
            if raw == "*" {
                continue;
            }
            assert!(GrantTarget::parse(raw).is_err(), "{raw} must be refused");
        }
        // Exact origins keep their own rules.
        for raw in [
            "data:text/html,hi",
            "about:blank",
            "https://u:p@a.test/",
            "file:///etc/passwd",
        ] {
            assert!(GrantTarget::parse(raw).is_err(), "{raw}");
        }
        // A registrable domain under a multi-label suffix is allowed.
        assert_eq!(
            domain("*.example.co.uk").canonical(),
            "https://*.example.co.uk:443"
        );
        assert_eq!(
            domain("*.me.github.io").canonical(),
            "https://*.me.github.io:443"
        );
        assert_eq!(
            domain("*.app.localhost").canonical(),
            "https://*.app.localhost:443"
        );
        assert_eq!(
            domain("*.example.com.au").canonical(),
            "https://*.example.com.au:443"
        );
        assert_eq!(
            domain("*.example.io").canonical(),
            "https://*.example.io:443"
        );
    }

    #[test]
    fn all_sites_covers_every_web_origin_and_exact_covers_one() {
        let all = GrantTarget::AllSites;
        for raw in [
            "https://a.test/",
            "http://localhost:3000/",
            "http://127.0.0.1:8080/",
            "http://[::1]/",
        ] {
            assert!(all.covers(&origin(raw)), "{raw}");
        }
        let exact = domain("https://a.test");
        assert!(exact.covers(&origin("https://a.test/x")));
        assert!(!exact.covers(&origin("https://b.a.test/")));
        assert!(!exact.covers(&origin("http://a.test/")));
    }

    #[test]
    fn broad_grants_never_cover_vault_or_credential_store_tools() {
        for tool in [
            ToolId::VaultList,
            ToolId::VaultRequestUse,
            ToolId::VaultFill,
            ToolId::VaultTotp,
            ToolId::CookiesRead,
            ToolId::CookiesWrite,
            ToolId::StorageRead,
            ToolId::StorageWrite,
            ToolId::StateExport,
            ToolId::StateImport,
        ] {
            assert!(!broad_grants_cover(tool), "{tool}");
        }
        for tool in [
            ToolId::Snapshot,
            ToolId::Console,
            ToolId::Act,
            ToolId::Navigate,
            ToolId::Eval,
            ToolId::WaitFunction,
            ToolId::Screenshot,
            ToolId::Upload,
            ToolId::DialogRespond,
        ] {
            assert!(broad_grants_cover(tool), "{tool}");
        }
    }

    #[test]
    fn ordering_puts_broad_grants_first() {
        let mut targets = vec![
            domain("https://b.test"),
            domain("*.example.com"),
            GrantTarget::AllSites,
        ];
        targets.sort();
        assert_eq!(targets[0], GrantTarget::AllSites);
        assert_eq!(targets[1].breadth(), GrantBreadth::Domain);
    }
}
