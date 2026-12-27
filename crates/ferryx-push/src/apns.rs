//! APNs: token (`.p8`) credentials, the cached ES256 provider token and the HTTP/2 transport for
//! an already serialized payload.
//!
//! A **token** (`.p8`) key is the only supported credential: it authenticates with an ES256 JWT
//! whose `kid` is the key id and whose `iss` is the ten-character team id. A certificate
//! (`.p12`) is per-app and expires, so it is deliberately not supported.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::{non_empty_env, retry_after, Attempt};

/// APNs refuses a provider token older than one hour. Refresh well inside that.
const TOKEN_LIFETIME: Duration = Duration::from_secs(45 * 60);
const APNS_TIMEOUT: Duration = Duration::from_secs(15);
/// A build signed with a development profile gets a token only the sandbox host accepts, so the
/// host must follow the app's signing, never a default.
const APNS_PRODUCTION_HOST: &str = "https://api.push.apple.com";
const APNS_SANDBOX_HOST: &str = "https://api.sandbox.push.apple.com";
const DEFAULT_TOPIC: &str = "com.ferryx.mobile";
/// Longer than any token Apple issues today; Apple says not to assume the length.
const MAX_DEVICE_TOKEN_LEN: usize = 200;

#[derive(Debug, thiserror::Error)]
pub enum ApnsError {
    #[error("APNs is not configured: {0}")]
    NotConfigured(String),
    #[error("APNs credentials are invalid: {0}")]
    Credentials(String),
    #[error("APNs request failed: {0}")]
    Transport(String),
}

/// Configured by `FERRYX_APNS_KEY_FILE` (path to the `.p8`), `FERRYX_APNS_KEY_ID` and
/// `FERRYX_APNS_TEAM_ID`. All absent means APNs is off; a partial set is an error, because
/// silently sending nothing is worse than refusing.
#[derive(Clone)]
pub struct ApnsCredentials {
    key_pem: String,
    key_id: String,
    team_id: String,
}

impl std::fmt::Debug for ApnsCredentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The private key must never reach a log line.
        f.debug_struct("ApnsCredentials")
            .field("key_id", &self.key_id)
            .field("team_id", &self.team_id)
            .finish_non_exhaustive()
    }
}

impl ApnsCredentials {
    /// Reads the three variables. `Ok(None)` when none is set.
    pub fn from_env() -> Result<Option<Self>, ApnsError> {
        let file = non_empty_env("FERRYX_APNS_KEY_FILE");
        let key_id = non_empty_env("FERRYX_APNS_KEY_ID");
        let team_id = non_empty_env("FERRYX_APNS_TEAM_ID");
        match (file, key_id, team_id) {
            (None, None, None) => Ok(None),
            (Some(file), Some(key_id), Some(team_id)) => {
                Self::from_parts(PathBuf::from(file), key_id, team_id).map(Some)
            }
            _ => Err(ApnsError::NotConfigured(
                "FERRYX_APNS_KEY_FILE, FERRYX_APNS_KEY_ID and FERRYX_APNS_TEAM_ID must be set together".into(),
            )),
        }
    }

    /// Test-only: credentials from a PEM already in memory, so a test needs no `.p8` on disk.
    #[doc(hidden)]
    pub fn for_test(key_pem: String, key_id: &str, team_id: &str) -> Self {
        Self {
            key_pem,
            key_id: key_id.to_string(),
            team_id: team_id.to_string(),
        }
    }

    /// Reads the key at `path`. Call from a blocking worker: it touches disk.
    pub fn from_parts(path: PathBuf, key_id: String, team_id: String) -> Result<Self, ApnsError> {
        let key_pem = std::fs::read_to_string(&path).map_err(|error| {
            ApnsError::NotConfigured(format!(
                "APNs key {} is unreadable: {error}",
                path.display()
            ))
        })?;
        if !key_pem.contains("PRIVATE KEY") {
            return Err(ApnsError::Credentials(
                "the APNs key file is not a PKCS#8 private key".into(),
            ));
        }
        // Both ids are ten alphanumeric characters; Apple answers anything else with an
        // uninformative 403, so reject it locally.
        for (label, value) in [("key id", &key_id), ("team id", &team_id)] {
            if value.len() != 10 || !value.chars().all(|c| c.is_ascii_alphanumeric()) {
                return Err(ApnsError::Credentials(format!(
                    "the APNs {label} must be ten alphanumeric characters"
                )));
            }
        }
        Ok(Self {
            key_pem,
            key_id,
            team_id,
        })
    }

    /// The ES256 provider token: `{"alg":"ES256","kid":<key id>}` and
    /// `{"iss":<team id>,"iat":<now>}`, signed with the `.p8`.
    pub fn provider_token(&self, now: u64) -> Result<String, ApnsError> {
        use jwt_simple::algorithms::ES256KeyPair;
        use jwt_simple::claims::{JWTClaims, NoCustomClaims};
        use jwt_simple::prelude::*;
        let key = ES256KeyPair::from_pem(&self.key_pem).map_err(|error| {
            ApnsError::Credentials(format!("the APNs key was rejected: {error}"))
        })?;
        // `jwt-simple` takes the key id on the key and writes it as the header's `kid`.
        let key = key.with_key_id(&self.key_id);
        let claims = JWTClaims::<NoCustomClaims> {
            // `coarsetime::Duration::from(u64)` stores raw fixed-point bits, so `as_secs`
            // would return 0 and APNs would reject the token; `from_secs` scales properly.
            issued_at: Some(UnixTimeStamp::from_secs(now)),
            expires_at: None,
            invalid_before: None,
            issuer: Some(self.team_id.clone()),
            subject: None,
            audiences: None,
            jwt_id: None,
            nonce: None,
            custom: NoCustomClaims {},
        };
        key.sign(claims).map_err(|error| {
            ApnsError::Credentials(format!("the APNs token was not signed: {error}"))
        })
    }
}

/// The provider token, refreshed before it expires.
pub struct ApnsTokenCache {
    credentials: ApnsCredentials,
    token: tokio::sync::Mutex<Option<(String, SystemTime)>>,
}

impl ApnsTokenCache {
    pub fn new(credentials: ApnsCredentials) -> Self {
        Self {
            credentials,
            token: tokio::sync::Mutex::new(None),
        }
    }

    /// A token valid for at least the next request, reusing the cached one while it is young.
    pub async fn token(&self) -> Result<String, ApnsError> {
        let mut slot = self.token.lock().await;
        let now = SystemTime::now();
        if let Some((token, issued)) = slot.as_ref() {
            if now.duration_since(*issued).unwrap_or(TOKEN_LIFETIME) < TOKEN_LIFETIME {
                return Ok(token.clone());
            }
        }
        let seconds = now
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let token = self.credentials.provider_token(seconds)?;
        *slot = Some((token.clone(), now));
        Ok(token)
    }

    /// Drops the cached token so the next request signs a fresh one.
    ///
    /// APNs answers `403 ExpiredProviderToken` when it rejects a token this cache still considers
    /// fresh (a skewed clock, or a key that was rotated out from under it). Without this the cache
    /// keeps handing out the rejected token, so one 403 silences push for the rest of the
    /// 45-minute window.
    pub async fn invalidate(&self) {
        *self.token.lock().await = None;
    }
}

/// Where the app's signing put it: a development build's token is only valid on the sandbox.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ApnsEnvironment {
    #[default]
    Production,
    Sandbox,
}

impl ApnsEnvironment {
    fn host(self) -> &'static str {
        match self {
            Self::Production => APNS_PRODUCTION_HOST,
            Self::Sandbox => APNS_SANDBOX_HOST,
        }
    }
}

/// How one APNs send ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApnsOutcome {
    Delivered,
    /// 410, or 400 `BadDeviceToken`/`Unregistered`: the token is dead and must be dropped.
    Gone,
    Failed(String),
}

/// One serialized notification with its delivery headers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApnsRequest {
    /// `apns-push-type`: `alert` or `background`.
    pub push_type: &'static str,
    /// `apns-priority`; Apple requires 5 for a background push.
    pub priority: u8,
    /// Unix seconds after which Apple discards an undelivered notification.
    pub expiration: u64,
    pub collapse_id: Option<String>,
    pub body: String,
}

/// Sends to APNs through a shared client.
pub struct ApnsSender {
    tokens: ApnsTokenCache,
    client: reqwest::Client,
    /// The app's bundle id, which APNs requires as `apns-topic`.
    topic: String,
    /// Test-only: a local loopback mock stands in for Apple, so tests can prove the send path
    /// without reaching the network. Production always posts to [`ApnsEnvironment::host`].
    base_url: Option<String>,
}

impl ApnsSender {
    pub fn new(credentials: ApnsCredentials, topic: String, client: reqwest::Client) -> Self {
        Self {
            tokens: ApnsTokenCache::new(credentials),
            client,
            topic,
            base_url: None,
        }
    }

    /// Test-only: a sender that posts to a local loopback mock instead of Apple's host.
    #[doc(hidden)]
    pub fn for_test(
        credentials: ApnsCredentials,
        topic: String,
        client: reqwest::Client,
        base_url: String,
    ) -> Self {
        assert!(
            is_loopback_url(&base_url),
            "ApnsSender::for_test only permits loopback mock URLs"
        );
        Self {
            base_url: Some(base_url),
            ..Self::new(credentials, topic, client)
        }
    }

    /// Where this send goes: Apple's host for the app's environment, or the test mock.
    fn host_for(&self, environment: ApnsEnvironment) -> &str {
        if let Some(base) = self.base_url.as_deref() {
            return base;
        }
        environment.host()
    }

    /// The sender for `FERRYX_APNS_*`, or `None` when APNs is unconfigured. Reads the key file,
    /// so call it from a blocking worker.
    pub fn from_env(client: reqwest::Client) -> Result<Option<Self>, ApnsError> {
        let Some(credentials) = ApnsCredentials::from_env()? else {
            return Ok(None);
        };
        let topic =
            non_empty_env("FERRYX_APNS_TOPIC").unwrap_or_else(|| DEFAULT_TOPIC.to_string());
        Ok(Some(Self::new(credentials, topic, client)))
    }

    /// Posts one notification once, mapping Apple's refusals onto the token's lifecycle.
    pub async fn send(
        &self,
        environment: ApnsEnvironment,
        device_token: &str,
        request: &ApnsRequest,
    ) -> ApnsOutcome {
        match self.attempt(environment, device_token, request).await {
            Attempt::Delivered => ApnsOutcome::Delivered,
            Attempt::Gone => ApnsOutcome::Gone,
            Attempt::Reauthenticate(message)
            | Attempt::Retry { message, .. }
            | Attempt::Failed(message) => ApnsOutcome::Failed(message),
        }
    }

    pub(crate) async fn attempt(
        &self,
        environment: ApnsEnvironment,
        device_token: &str,
        request: &ApnsRequest,
    ) -> Attempt {
        // The token becomes a URL path segment, so only hex may reach it.
        if device_token.is_empty()
            || device_token.len() > MAX_DEVICE_TOKEN_LEN
            || !device_token.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Attempt::Gone;
        }
        let token = match self.tokens.token().await {
            Ok(token) => token,
            Err(error) => return Attempt::Failed(error.to_string()),
        };
        let url = format!("{}/3/device/{device_token}", self.host_for(environment));
        let mut builder = self
            .client
            .post(&url)
            .timeout(APNS_TIMEOUT)
            .header("authorization", format!("bearer {token}"))
            .header("apns-topic", &self.topic)
            .header("apns-push-type", request.push_type)
            .header("apns-priority", request.priority.to_string())
            .header("apns-expiration", request.expiration.to_string())
            .header("content-type", "application/json");
        if let Some(collapse_id) = &request.collapse_id {
            builder = builder.header("apns-collapse-id", collapse_id);
        }
        let response = match builder.body(request.body.clone()).send().await {
            Ok(response) => response,
            Err(error) => {
                return Attempt::Retry {
                    after: None,
                    message: send_error_message(error),
                }
            }
        };
        let status = response.status().as_u16();
        if (200..300).contains(&status) {
            // The delivery receipt: Apple's `apns-id` ties this send to its own logs.
            let apns_id = response
                .headers()
                .get("apns-id")
                .and_then(|value| value.to_str().ok())
                .unwrap_or("");
            tracing::info!(
                status,
                apns_id,
                token = %redact_token(device_token),
                "APNs accepted the push"
            );
            return Attempt::Delivered;
        }
        let after = retry_after(&response);
        let reason = response
            .json::<ApnsErrorBody>()
            .await
            .map(|body| body.reason)
            .unwrap_or_else(|_| String::new());
        // 410 Unregistered and 400 BadDeviceToken both mean the token is dead, never "retry".
        if status == 410 || reason == "Unregistered" || reason == "BadDeviceToken" {
            return Attempt::Gone;
        }
        if reason == "ExpiredProviderToken" || reason == "InvalidProviderToken" {
            // The provider token itself was rejected, so drop it: otherwise this cache keeps
            // serving the rejected token and every send fails until it ages out.
            self.tokens.invalidate().await;
            return Attempt::Reauthenticate(format!(
                "APNs rejected the provider token: {reason}"
            ));
        }
        let message = if reason.is_empty() {
            format!("APNs answered {status}")
        } else {
            format!("APNs answered {status}: {reason}")
        };
        if status == 429 || status >= 500 {
            Attempt::Retry { after, message }
        } else {
            Attempt::Failed(message)
        }
    }
}

pub(crate) fn is_loopback_url(url: &str) -> bool {
    ["http://", "https://"].iter().any(|scheme| {
        url.strip_prefix(scheme).is_some_and(|rest| {
            ["127.0.0.1:", "[::1]:", "localhost:"]
                .iter()
                .any(|host| rest.starts_with(host))
        })
    })
}

/// The log line for a failed send. `reqwest::Error`'s `Display` appends `for url (...)`, and this
/// request's url ends in the device token, so the url is stripped before the error is formatted.
fn send_error_message(error: reqwest::Error) -> String {
    format!("APNs request failed: {}", error.without_url())
}

#[derive(Debug, Deserialize)]
struct ApnsErrorBody {
    reason: String,
}

/// A device token as it may appear in a log: the first and last four characters only.
pub fn redact_token(token: &str) -> String {
    let chars: Vec<char> = token.chars().collect();
    if chars.len() <= 8 {
        return "*".repeat(chars.len());
    }
    let head: String = chars[..4].iter().collect();
    let tail: String = chars[chars.len() - 4..].iter().collect();
    format!("{head}...{tail}")
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEAM: &str = "5DUM8WPB4C";
    const KEY_ID: &str = "HLC2K69Y8G";

    /// A throwaway P-256 key in PKCS#8 PEM, the shape Apple's `.p8` has.
    fn test_key_pem() -> String {
        use jwt_simple::algorithms::ES256KeyPair;
        ES256KeyPair::generate().to_pem().unwrap()
    }

    fn credentials() -> ApnsCredentials {
        ApnsCredentials {
            key_pem: test_key_pem(),
            key_id: KEY_ID.into(),
            team_id: TEAM.into(),
        }
    }

    #[test]
    fn provider_token_carries_the_key_id_and_team_and_verifies() {
        use jwt_simple::algorithms::ES256PublicKey;
        use jwt_simple::prelude::*;

        let credentials = credentials();
        let token = credentials.provider_token(1_700_000_000).unwrap();
        let parts: Vec<&str> = token.split('.').collect();
        assert_eq!(parts.len(), 3, "a JWT has three parts");

        let header: serde_json::Value =
            serde_json::from_slice(&base64_url_decode(parts[0])).unwrap();
        assert_eq!(header["alg"], "ES256");
        assert_eq!(header["kid"], KEY_ID, "APNs finds the key by kid");

        let claims: serde_json::Value =
            serde_json::from_slice(&base64_url_decode(parts[1])).unwrap();
        assert_eq!(claims["iss"], TEAM, "APNs checks iss against the team");
        assert_eq!(claims["iat"], 1_700_000_000u64);

        // A token that parses but does not verify is exactly what APNs answers 403 to.
        let pair = ES256KeyPair::from_pem(&credentials.key_pem).unwrap();
        let public = ES256PublicKey::from_bytes(&pair.public_key().to_bytes()).unwrap();
        let verified = public.verify_token::<NoCustomClaims>(&token, None);
        assert!(
            verified.is_ok(),
            "the provider token must verify: {verified:?}"
        );
    }

    #[test]
    fn malformed_ids_are_refused_before_any_request() {
        let path = std::env::temp_dir().join(format!("ferryx-apns-{}.p8", std::process::id()));
        std::fs::write(&path, test_key_pem()).unwrap();
        for (key_id, team) in [
            ("short".to_string(), TEAM.to_string()),
            (KEY_ID.to_string(), "not-ten!!".to_string()),
            (String::new(), TEAM.to_string()),
            (KEY_ID.to_string(), String::new()),
        ] {
            let error = ApnsCredentials::from_parts(path.clone(), key_id, team).unwrap_err();
            assert!(error.to_string().contains("ten alphanumeric"), "{error}");
        }
        assert!(ApnsCredentials::from_parts(path.clone(), KEY_ID.into(), TEAM.into()).is_ok());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_key_file_without_pem_is_refused() {
        let path = std::env::temp_dir().join(format!("ferryx-apns-bad-{}.p8", std::process::id()));
        std::fs::write(&path, "not a key").unwrap();
        let error =
            ApnsCredentials::from_parts(path.clone(), KEY_ID.into(), TEAM.into()).unwrap_err();
        assert!(error.to_string().contains("PKCS#8"), "{error}");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_logged_token_keeps_only_its_first_and_last_four_characters() {
        let token = format!("abcd{}wxyz", "0".repeat(56));
        let redacted = redact_token(&token);
        assert_eq!(redacted, "abcd...wxyz");
        assert!(
            !redacted.contains(&token[4..60]),
            "the middle of the token never reaches a log"
        );
        // A value too short to redact by halves is masked whole rather than printed.
        assert_eq!(redact_token("abcd1234"), "********");
        assert_eq!(redact_token(""), "");
    }

    #[tokio::test]
    async fn a_failed_send_message_does_not_carry_the_device_token() {
        let token = "ab".repeat(32);
        // A scheme reqwest refuses fails inside the client, before any connection is attempted, so
        // this test does no I/O and does not depend on timing or on a port being closed.
        let url = format!("ftp://127.0.0.1/3/device/{token}");
        let client = reqwest::Client::new();
        let error = client
            .post(&url)
            .send()
            .await
            .expect_err("reqwest only speaks http and https");

        // The premise: formatting the error as-is does leak the token. If a reqwest upgrade ever
        // stops naming the url this assert fails, so the guard below cannot silently go vacuous.
        let raw = format!("APNs request failed: {error}");
        let message = send_error_message(error);
        assert!(raw.contains(&token), "reqwest names the request url: {raw}");
        assert!(
            !message.contains(&token),
            "a send error must not name the token: {message}"
        );
    }

    #[test]
    fn sandbox_and_production_are_different_hosts() {
        assert_ne!(
            ApnsEnvironment::Production.host(),
            ApnsEnvironment::Sandbox.host()
        );
        assert!(ApnsEnvironment::Sandbox.host().contains("sandbox"));
        // A development build's token is only valid on the sandbox; the default must be
        // production so an unset field never silently misroutes a release build's token.
        assert_eq!(ApnsEnvironment::default(), ApnsEnvironment::Production);
    }

    #[tokio::test]
    async fn a_cached_token_is_not_re_signed() {
        // `iat` is whole seconds, so two signatures in the same second would compare equal and a
        // plain equality check could never fail. Seed the slot with a token that is not a JWT:
        // reuse must hand that exact string back, while a re-sign would mint a real one.
        let cache = ApnsTokenCache::new(credentials());
        {
            let mut slot = cache.token.lock().await;
            *slot = Some(("cached-token".to_string(), SystemTime::now()));
        }
        assert_eq!(cache.token().await.unwrap(), "cached-token");
    }

    #[tokio::test]
    async fn an_expired_cached_token_is_re_signed() {
        let cache = ApnsTokenCache::new(credentials());
        {
            let mut slot = cache.token.lock().await;
            let stale = SystemTime::now() - TOKEN_LIFETIME - Duration::from_secs(1);
            *slot = Some(("stale-token".to_string(), stale));
        }
        let fresh = cache.token().await.unwrap();
        assert_ne!(fresh, "stale-token", "an expired token must be replaced");
        assert_eq!(
            fresh.split('.').count(),
            3,
            "the replacement is a signed JWT"
        );
    }

    // APNs rejects a token it will not honour with `ExpiredProviderToken`. The cache still thinks
    // that token is young, so without invalidation every later send reuses the rejected one and
    // push stays dead for the rest of the window. This is the test that fails if `invalidate` is
    // reverted, which is the whole reason it exists.
    #[tokio::test]
    async fn invalidating_a_rejected_token_forces_a_re_sign() {
        let cache = ApnsTokenCache::new(credentials());
        {
            let mut slot = cache.token.lock().await;
            // Fresh enough to be reused: only invalidation can displace it.
            *slot = Some(("rejected-token".to_string(), SystemTime::now()));
        }
        assert_eq!(
            cache.token().await.unwrap(),
            "rejected-token",
            "it starts out cached"
        );

        cache.invalidate().await;

        let fresh = cache.token().await.unwrap();
        assert_ne!(
            fresh, "rejected-token",
            "a rejected token must not be served again"
        );
        assert_eq!(
            fresh.split('.').count(),
            3,
            "the replacement is a signed JWT"
        );
    }

    fn base64_url_decode(input: &str) -> Vec<u8> {
        use base64::Engine;
        base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(input)
            .unwrap()
    }
}
