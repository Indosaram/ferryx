use serde::{Deserialize, Serialize};

use super::protocol::AuthorityError;

/// An exact web origin: scheme, host and effective port. Domain and all-sites grants are a
/// separate [`GrantTarget`] matched against this value; an `Origin` itself never has a wildcard.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Origin(String);

impl Origin {
    /// Parses the origin of an http(s) URL. Opaque origins (data:, file:, blob:, about:) and
    /// credential-bearing URLs are refused: agents get no authority over them.
    pub fn parse(raw: &str) -> Result<Self, AuthorityError> {
        let refused = AuthorityError::Forbidden {
            tool: None,
            reason: "agents can only be granted exact http(s) origins without credentials",
        };
        let url = url::Url::parse(raw.trim()).map_err(|_| refused.clone())?;
        if !matches!(url.scheme(), "http" | "https")
            || !url.username().is_empty()
            || url.password().is_some()
        {
            return Err(refused);
        }
        let host = url.host_str().ok_or_else(|| refused.clone())?;
        let port = url.port_or_known_default().ok_or(refused)?;
        Ok(Self(format!(
            "{}://{}:{port}",
            url.scheme(),
            host.to_ascii_lowercase()
        )))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// This origin as a URL (it was built from a parsed one, so it parses again).
    pub fn url(&self) -> Option<url::Url> {
        url::Url::parse(&self.0).ok()
    }
}
