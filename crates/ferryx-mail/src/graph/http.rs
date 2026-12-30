//! The HTTP seam of the Graph backend: one request type, the real transport, the
//! `Retry-After` policy and the mapping of Graph errors.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use ferryx_mail_core::error::AppError;

/// The longest pause one call takes for throttling; a longer one is returned to the
/// caller and remembered, so later calls stay away until it has passed.
pub(crate) const MAX_WAIT: Duration = Duration::from_secs(60);
pub(crate) const ATTEMPTS: u32 = 4;

static THROTTLED_UNTIL: LazyLock<Mutex<HashMap<String, Instant>>> = LazyLock::new(Default::default);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Method {
    Get,
    Post,
    Patch,
    Put,
    Delete,
}

impl Method {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Method::Get => "GET",
            Method::Post => "POST",
            Method::Patch => "PATCH",
            Method::Put => "PUT",
            Method::Delete => "DELETE",
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct GraphRequest {
    pub method: Method,
    pub url: String,
    pub headers: Vec<(&'static str, String)>,
    pub body: Vec<u8>,
    /// Off for upload session URLs, which carry their own authorization.
    pub authorize: bool,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct GraphResponse {
    pub status: u16,
    pub retry_after: Option<u64>,
    pub body: Vec<u8>,
}

#[derive(Debug, Clone)]
pub(crate) enum TransportError {
    /// The request never reached the server.
    NotSent(String),
    /// The server may have acted on the request.
    Uncertain(String),
}

pub(crate) trait GraphTransport: Send {
    fn execute(&self, request: &GraphRequest, token: &str)
        -> Result<GraphResponse, TransportError>;

    fn pause(&self, duration: Duration) {
        std::thread::sleep(duration);
    }
}

static SHARED_CLIENT: LazyLock<Result<reqwest::blocking::Client, String>> = LazyLock::new(|| {
    ferryx_mail_core::tls::http_blocking_client_builder()
        .map_err(|error| error.to_string())?
        .timeout(Duration::from_secs(120))
        .build()
        .map_err(|error| format!("http client: {error}"))
});

pub(crate) struct ReqwestGraph(reqwest::blocking::Client);

impl ReqwestGraph {
    pub(crate) fn new() -> Result<Self, AppError> {
        SHARED_CLIENT
            .as_ref()
            .map(|client| Self(client.clone()))
            .map_err(|error| AppError::Network(error.clone()))
    }
}

impl GraphTransport for ReqwestGraph {
    fn execute(
        &self,
        request: &GraphRequest,
        token: &str,
    ) -> Result<GraphResponse, TransportError> {
        let method = match request.method {
            Method::Get => reqwest::Method::GET,
            Method::Post => reqwest::Method::POST,
            Method::Patch => reqwest::Method::PATCH,
            Method::Put => reqwest::Method::PUT,
            Method::Delete => reqwest::Method::DELETE,
        };
        let mut builder = self.0.request(method, &request.url);
        if request.authorize {
            builder = builder.bearer_auth(token);
        }
        for (name, value) in &request.headers {
            builder = builder.header(*name, value);
        }
        if request.method != Method::Get && request.method != Method::Delete {
            builder = builder.body(request.body.clone());
        }
        let response = builder.send().map_err(|error| {
            // The URL can hold an upload token or a delta token, so it is not reported.
            let error = error.without_url();
            if error.is_connect() || error.is_builder() {
                TransportError::NotSent(error.to_string())
            } else {
                TransportError::Uncertain(error.to_string())
            }
        })?;
        let status = response.status().as_u16();
        let retry_after = response
            .headers()
            .get("retry-after")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.trim().parse().ok());
        let body = response
            .bytes()
            .map_err(|error| TransportError::Uncertain(error.without_url().to_string()))?
            .to_vec();
        Ok(GraphResponse {
            status,
            retry_after,
            body,
        })
    }
}

fn throttled() -> std::sync::MutexGuard<'static, HashMap<String, Instant>> {
    THROTTLED_UNTIL
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub(crate) fn record_throttle(mailbox: &str, wait: Duration) {
    throttled().insert(mailbox.to_string(), Instant::now() + wait);
}

/// Sends `request`, waiting as `Retry-After` says. A 429 was not processed, so every
/// method is repeated; 503 and 504 repeat only requests that are safe to repeat. A
/// response that is still throttled is returned as it is.
pub(crate) fn execute_with_retry(
    transport: &dyn GraphTransport,
    mailbox: &str,
    request: &GraphRequest,
    token: &str,
) -> Result<GraphResponse, TransportError> {
    let remaining = throttled()
        .get(mailbox)
        .map(|until| until.saturating_duration_since(Instant::now()))
        .filter(|remaining| !remaining.is_zero());
    if let Some(remaining) = remaining {
        if remaining > MAX_WAIT {
            return Ok(GraphResponse {
                status: 429,
                retry_after: Some(remaining.as_secs()),
                body: Vec::new(),
            });
        }
        transport.pause(remaining);
        throttled().remove(mailbox);
    }
    let mut attempt = 0;
    loop {
        let response = transport.execute(request, token)?;
        attempt += 1;
        let retryable = response.status == 429
            || (matches!(response.status, 503 | 504) && request.method != Method::Post);
        if !retryable {
            return Ok(response);
        }
        // Bounded so a nonsensical header cannot overflow the deadline below.
        let wait = Duration::from_secs(response.retry_after.unwrap_or(1 << attempt).min(86_400));
        if wait > MAX_WAIT || attempt >= ATTEMPTS {
            throttled().insert(mailbox.to_string(), Instant::now() + wait);
            return Ok(response);
        }
        transport.pause(wait);
    }
}

#[derive(serde::Deserialize)]
struct ErrorBody {
    error: ErrorDetail,
}

#[derive(serde::Deserialize, Default)]
struct ErrorDetail {
    #[serde(default)]
    code: String,
    #[serde(default)]
    message: String,
}

fn detail(body: &[u8]) -> ErrorDetail {
    serde_json::from_slice::<ErrorBody>(body)
        .map(|body| body.error)
        .unwrap_or_default()
}

/// The Graph error code of a failed response.
pub(crate) fn error_code(response: &GraphResponse) -> String {
    detail(&response.body).code
}

pub(crate) fn status_error(response: &GraphResponse) -> AppError {
    let ErrorDetail { code, message } = detail(&response.body);
    let message: String = message.chars().take(200).collect();
    match response.status {
        401 => AppError::Auth("Microsoft Graph rejected the sign-in (401)".into()),
        403 => AppError::Validation(format!(
            "Microsoft denied access ({code}). A Microsoft 365 administrator may need to approve Ferryx."
        )),
        404 => AppError::NotFound(format!("Microsoft Graph: {code}")),
        429 => AppError::Network(format!(
            "Microsoft Graph is throttling this mailbox; retry after {} seconds",
            response.retry_after.unwrap_or(60)
        )),
        status @ (503 | 504) => {
            AppError::Network(format!("Microsoft Graph is unavailable ({status})"))
        }
        // Any other failure can be this one request's: the next one may well succeed.
        status @ 500..=599 => AppError::Server(format!("Microsoft Graph failed ({status})")),
        status => AppError::Validation(format!("Microsoft Graph {status} {code}: {message}")),
    }
}
