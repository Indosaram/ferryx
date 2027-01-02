//! Minimal injectable HTTP client seam for issue tracker providers: production uses rustls via
//! `ferryx_calendar::http::ReqwestHttp`, while tests use deterministic recorded [`FixtureHttp`]
//! rules with full request inspection.

use std::sync::Mutex;

use async_trait::async_trait;

use super::model::{redact_secrets, Result, TrackerError};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpRequest {
    pub method: String,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<Vec<u8>>,
}

impl HttpRequest {
    #[must_use]
    pub fn new(method: &str, url: impl Into<String>) -> Self {
        Self {
            method: method.to_owned(),
            url: url.into(),
            headers: Vec::new(),
            body: None,
        }
    }

    #[must_use]
    pub fn header(mut self, name: &str, value: impl Into<String>) -> Self {
        self.headers.push((name.to_owned(), value.into()));
        self
    }

    #[must_use]
    pub fn body(mut self, body: impl Into<Vec<u8>>) -> Self {
        self.body = Some(body.into());
        self
    }

    pub fn json_body(mut self, payload: &serde_json::Value) -> Result<Self> {
        let bytes = serde_json::to_vec(payload)
            .map_err(|error| TrackerError::Invalid(error.to_string()))?;
        self.headers
            .push(("Content-Type".to_owned(), "application/json".to_owned()));
        self.body = Some(bytes);
        Ok(self)
    }

    /// Returns the first header value matching `name`, case-insensitively.
    #[must_use]
    pub fn header_value(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    #[must_use]
    pub fn body_text(&self) -> String {
        self.body
            .as_deref()
            .map(|body| String::from_utf8_lossy(body).into_owned())
            .unwrap_or_default()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl HttpResponse {
    #[must_use]
    pub fn ok(&self) -> bool {
        (200..300).contains(&self.status)
    }

    #[must_use]
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    pub fn json<T: serde::de::DeserializeOwned>(&self, known_secrets: &[&str]) -> Result<T> {
        serde_json::from_slice(&self.body)
            .map_err(|error| TrackerError::Parse(redact_secrets(&error.to_string(), known_secrets)))
    }
}

#[async_trait]
pub trait HttpClient: Send + Sync {
    async fn send(&self, request: HttpRequest) -> Result<HttpResponse>;
}

/// Production HTTP transport backed by rustls (`ferryx_calendar::http::ReqwestHttp`), with a
/// 30-second timeout and URL stripping on transport errors.
pub struct ReqwestHttp {
    inner: ferryx_calendar::ReqwestHttp,
}

impl Default for ReqwestHttp {
    fn default() -> Self {
        Self::new()
    }
}

impl ReqwestHttp {
    #[must_use]
    pub fn new() -> Self {
        Self {
            inner: ferryx_calendar::ReqwestHttp::new(),
        }
    }

    pub fn try_new() -> Result<Self> {
        let inner = ferryx_calendar::ReqwestHttp::try_new()
            .map_err(|error| TrackerError::Unavailable(error.to_string()))?;
        Ok(Self { inner })
    }
}

#[async_trait]
impl HttpClient for ReqwestHttp {
    async fn send(&self, request: HttpRequest) -> Result<HttpResponse> {
        let mut cal_request = ferryx_calendar::HttpRequest::new(&request.method, request.url);
        let has_user_agent = request
            .headers
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case("user-agent"));
        for (name, value) in request.headers {
            cal_request = cal_request.header(&name, value);
        }
        if !has_user_agent {
            cal_request = cal_request.header(
                "User-Agent",
                concat!("ferryx-trackers/", env!("CARGO_PKG_VERSION")),
            );
        }
        if let Some(body) = request.body {
            cal_request = cal_request.body(body);
        }
        let response = ferryx_calendar::HttpClient::send(&self.inner, cal_request)
            .await
            .map_err(|error| TrackerError::Io(redact_secrets(&error.to_string(), &[])))?;
        Ok(HttpResponse {
            status: response.status,
            headers: response.headers,
            body: response.body,
        })
    }
}

struct Rule {
    method: String,
    prefix: String,
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
    uses: Option<usize>,
}

/// Recorded offline HTTP fixture client for deterministic unit tests.
/// Matches the first non-exhausted rule whose method and URL prefix match, records every request
/// sent, and returns `TrackerError::Http { status: 599, .. }` when no rule matches.
#[derive(Default)]
pub struct FixtureHttp {
    rules: Mutex<Vec<Rule>>,
    seen: Mutex<Vec<HttpRequest>>,
}

impl FixtureHttp {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn on(self, method: &str, url_prefix: &str, status: u16, body: impl Into<Vec<u8>>) -> Self {
        self.push(method, url_prefix, status, Vec::new(), body.into(), None)
    }

    #[must_use]
    pub fn once(
        self,
        method: &str,
        url_prefix: &str,
        status: u16,
        body: impl Into<Vec<u8>>,
    ) -> Self {
        self.push(method, url_prefix, status, Vec::new(), body.into(), Some(1))
    }

    fn push(
        self,
        method: &str,
        prefix: &str,
        status: u16,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
        uses: Option<usize>,
    ) -> Self {
        self.rules
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(Rule {
                method: method.to_ascii_uppercase(),
                prefix: prefix.to_owned(),
                status,
                headers,
                body,
                uses,
            });
        self
    }

    #[must_use]
    pub fn requests(&self) -> Vec<HttpRequest> {
        self.seen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

#[async_trait]
impl HttpClient for FixtureHttp {
    async fn send(&self, request: HttpRequest) -> Result<HttpResponse> {
        self.seen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(request.clone());
        let mut rules = self
            .rules
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let found = rules.iter_mut().find(|rule| {
            rule.method.eq_ignore_ascii_case(&request.method)
                && request.url.starts_with(&rule.prefix)
                && rule.uses != Some(0)
        });
        match found {
            Some(rule) => {
                if let Some(uses) = rule.uses.as_mut() {
                    *uses -= 1;
                }
                Ok(HttpResponse {
                    status: rule.status,
                    headers: rule.headers.clone(),
                    body: rule.body.clone(),
                })
            }
            None => Err(TrackerError::Http {
                status: 599,
                body: format!("no fixture for {} {}", request.method, request.url),
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn fixture_http_matches_in_order_and_records_requests() {
        let http = FixtureHttp::new()
            .once(
                "POST",
                "https://api.linear.app/graphql",
                429,
                "rate limited",
            )
            .on(
                "POST",
                "https://api.linear.app/graphql",
                200,
                r#"{"ok":true}"#,
            );

        let first = http
            .send(HttpRequest::new("POST", "https://api.linear.app/graphql"))
            .await
            .unwrap();
        let second = http
            .send(HttpRequest::new("post", "https://api.linear.app/graphql"))
            .await
            .unwrap();
        assert_eq!(first.status, 429);
        assert_eq!(second.status, 200);
        assert_eq!(http.requests().len(), 2);

        let unmatched = http
            .send(HttpRequest::new("GET", "https://unmatched.example/"))
            .await
            .unwrap_err();
        assert!(matches!(unmatched, TrackerError::Http { status: 599, .. }));
    }
}
