//! A minimal HTTP seam: production uses reqwest (rustls), tests use recorded responses.
use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;

use crate::model::{CalendarError, Result};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpRequest {
    pub method: String,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<Vec<u8>>,
}

impl HttpRequest {
    pub fn new(method: &str, url: impl Into<String>) -> Self {
        Self {
            method: method.to_owned(),
            url: url.into(),
            headers: Vec::new(),
            body: None,
        }
    }

    pub fn header(mut self, name: &str, value: impl Into<String>) -> Self {
        self.headers.push((name.to_owned(), value.into()));
        self
    }

    pub fn body(mut self, body: impl Into<Vec<u8>>) -> Self {
        self.body = Some(body.into());
        self
    }

    /// The first header named `name`, case-insensitively.
    pub fn header_value(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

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
    pub fn ok(&self) -> bool {
        (200..300).contains(&self.status)
    }

    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    /// `Err(Http)` for a non-2xx status.
    pub fn check(self) -> Result<Self> {
        if self.ok() {
            Ok(self)
        } else {
            Err(CalendarError::Http {
                status: self.status,
                body: crate::model::short_body(&self.body),
            })
        }
    }

    pub fn json<T: serde::de::DeserializeOwned>(&self) -> Result<T> {
        serde_json::from_slice(&self.body).map_err(|error| CalendarError::Parse(error.to_string()))
    }
}

#[async_trait]
pub trait HttpClient: Send + Sync {
    async fn send(&self, request: HttpRequest) -> Result<HttpResponse>;
}

/// The production client: rustls, 30 s timeout, any method (PROPFIND and REPORT included).
pub struct ReqwestHttp {
    client: reqwest::Client,
}

impl Default for ReqwestHttp {
    fn default() -> Self {
        Self::new()
    }
}

impl ReqwestHttp {
    /// The client; falls back to reqwest's defaults if the tuned client cannot be built.
    pub fn new() -> Self {
        Self::try_new().unwrap_or_else(|_| Self {
            client: reqwest::Client::new(),
        })
    }

    pub fn try_new() -> Result<Self> {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .user_agent(concat!("ferryx-calendar/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|error| CalendarError::Unavailable(format!("no HTTP client: {error}")))?;
        Ok(Self { client })
    }
}

#[async_trait]
impl HttpClient for ReqwestHttp {
    async fn send(&self, request: HttpRequest) -> Result<HttpResponse> {
        let method = reqwest::Method::from_bytes(request.method.as_bytes())
            .map_err(|error| CalendarError::Invalid(error.to_string()))?;
        let mut builder = self.client.request(method, &request.url);
        for (name, value) in &request.headers {
            builder = builder.header(name.as_str(), value.as_str());
        }
        if let Some(body) = request.body {
            builder = builder.body(body);
        }
        let response = builder
            .send()
            .await
            .map_err(|error| CalendarError::Io(error.without_url().to_string()))?;
        let status = response.status().as_u16();
        let headers = response
            .headers()
            .iter()
            .filter_map(|(name, value)| {
                Some((name.as_str().to_owned(), value.to_str().ok()?.to_owned()))
            })
            .collect();
        let body = response
            .bytes()
            .await
            .map_err(|error| CalendarError::Io(error.without_url().to_string()))?
            .to_vec();
        Ok(HttpResponse {
            status,
            headers,
            body,
        })
    }
}

struct Rule {
    method: String,
    prefix: String,
    status: u16,
    body: Vec<u8>,
    /// `Some(n)`: answers `n` more requests; `None`: any number.
    uses: Option<usize>,
}

/// Recorded responses for tests: the first rule whose method and URL prefix match (and that is
/// not used up) answers. Every request is recorded. A request no rule matches gets status 599.
#[derive(Default)]
pub struct FixtureHttp {
    rules: Mutex<Vec<Rule>>,
    seen: Mutex<Vec<HttpRequest>>,
}

impl FixtureHttp {
    pub fn new() -> Self {
        Self::default()
    }

    /// Answers every `method` request whose URL starts with `url_prefix`.
    pub fn on(self, method: &str, url_prefix: &str, status: u16, body: impl Into<Vec<u8>>) -> Self {
        self.push(method, url_prefix, status, body.into(), None)
    }

    /// Like [`Self::on`], for one request only; put it before a reusable rule to script a
    /// sequence.
    pub fn once(
        self,
        method: &str,
        url_prefix: &str,
        status: u16,
        body: impl Into<Vec<u8>>,
    ) -> Self {
        self.push(method, url_prefix, status, body.into(), Some(1))
    }

    fn push(
        self,
        method: &str,
        prefix: &str,
        status: u16,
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
                body,
                uses,
            });
        self
    }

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
                    headers: Vec::new(),
                    body: rule.body.clone(),
                })
            }
            None => Err(CalendarError::Http {
                status: 599,
                body: format!("no fixture for {} {}", request.method, request.url),
            }),
        }
    }
}

/// `application/x-www-form-urlencoded` body of `pairs`.
pub(crate) fn form(pairs: &[(&str, &str)]) -> Vec<u8> {
    let mut serializer = url::form_urlencoded::Serializer::new(String::new());
    for (key, value) in pairs {
        serializer.append_pair(key, value);
    }
    serializer.finish().into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn fixtures_answer_in_order_and_record_requests() {
        let http = FixtureHttp::new()
            .once("POST", "https://x/token", 400, "pending")
            .on("POST", "https://x/token", 200, "done");
        let first = http
            .send(HttpRequest::new("POST", "https://x/token"))
            .await
            .unwrap();
        let second = http
            .send(HttpRequest::new("post", "https://x/token?a"))
            .await
            .unwrap();
        assert_eq!((first.status, first.text()), (400, "pending".to_owned()));
        assert_eq!((second.status, second.text()), (200, "done".to_owned()));
        let missing = http.send(HttpRequest::new("GET", "https://y")).await;
        assert!(matches!(
            missing,
            Err(CalendarError::Http { status: 599, .. })
        ));
        assert_eq!(http.requests().len(), 3);
    }
}
