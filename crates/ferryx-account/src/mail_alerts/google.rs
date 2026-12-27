use std::time::{Duration, Instant};

use axum::http::StatusCode;
use jsonwebtoken::{decode, decode_header, Algorithm, DecodingKey, Validation};
use serde::{Deserialize, Serialize};

use crate::service::ApiError;

pub const GOOGLE_JWKS_URL: &str = "https://www.googleapis.com/oauth2/v3/certs";

const MAX_JWKS_BYTES: usize = 64 * 1024;
const MAX_KEYS: usize = 16;
const MIN_TTL_SECS: u64 = 300;
const DEFAULT_TTL_SECS: u64 = 3600;
const MAX_TTL_SECS: u64 = 86_400;
/// Shortest gap between two fetches, so unknown key IDs cannot make the relay hammer Google.
const MIN_REFRESH_GAP: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Deserialize)]
pub struct GoogleJwk {
    pub kid: String,
    #[serde(default)]
    pub n: String,
    #[serde(default)]
    pub e: String,
}

#[derive(Deserialize)]
struct GoogleJwkSet {
    keys: Vec<GoogleJwk>,
}

#[derive(Default)]
struct CachedKeys {
    keys: Vec<GoogleJwk>,
    fetched_at: Option<Instant>,
    ttl: Duration,
}

/// Google's signing keys, refetched when they expire or an unknown key ID appears.
pub struct GoogleKeyCache {
    url: parking_lot::Mutex<String>,
    client: reqwest::Client,
    cached: tokio::sync::Mutex<CachedKeys>,
}

impl Default for GoogleKeyCache {
    fn default() -> Self {
        Self {
            url: parking_lot::Mutex::new(GOOGLE_JWKS_URL.to_string()),
            client: reqwest::Client::builder()
                .timeout(Duration::from_secs(5))
                .build()
                .unwrap_or_default(),
            cached: Default::default(),
        }
    }
}

fn invalid_token(message: &'static str) -> ApiError {
    ApiError::new(StatusCode::UNAUTHORIZED, "INVALID_GOOGLE_TOKEN", message)
}

impl GoogleKeyCache {
    /// Points the cache at another JWKS endpoint; used by tests with a loopback fake.
    pub fn set_url(&self, url: impl Into<String>) {
        *self.url.lock() = url.into();
    }

    async fn key(&self, kid: &str) -> Result<GoogleJwk, ApiError> {
        let mut cached = self.cached.lock().await;
        let age = cached.fetched_at.map(|at| at.elapsed());
        let fresh = age.is_some_and(|age| age < cached.ttl);
        let known = cached.keys.iter().any(|k| k.kid == kid);
        if (!fresh || !known) && age.is_none_or(|age| age >= MIN_REFRESH_GAP) {
            match self.fetch().await {
                Some((keys, ttl)) => {
                    cached.keys = keys;
                    cached.ttl = ttl;
                    cached.fetched_at = Some(Instant::now());
                }
                // Expired keys are never trusted.
                None if !fresh => cached.keys.clear(),
                None => {}
            }
        }
        if cached.keys.is_empty() {
            return Err(ApiError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "MAIL_ALERT_UNAVAILABLE",
                "Google signing keys are not available",
            ));
        }
        cached
            .keys
            .iter()
            .find(|k| k.kid == kid)
            .cloned()
            .ok_or_else(|| invalid_token("unknown Google signing key"))
    }

    async fn fetch(&self) -> Option<(Vec<GoogleJwk>, Duration)> {
        let url = self.url.lock().clone();
        let mut response = self.client.get(url).send().await.ok()?;
        if !response.status().is_success() {
            return None;
        }
        let ttl = response
            .headers()
            .get(reqwest::header::CACHE_CONTROL)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| {
                value
                    .split(',')
                    .find_map(|part| part.trim().strip_prefix("max-age="))
            })
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or(DEFAULT_TTL_SECS)
            .clamp(MIN_TTL_SECS, MAX_TTL_SECS);
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.ok()? {
            if body.len() + chunk.len() > MAX_JWKS_BYTES {
                return None;
            }
            body.extend_from_slice(&chunk);
        }
        let mut set: GoogleJwkSet = serde_json::from_slice(&body).ok()?;
        set.keys.truncate(MAX_KEYS);
        (!set.keys.is_empty()).then(|| (set.keys, Duration::from_secs(ttl)))
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct GoogleIdClaims {
    pub iss: String,
    pub aud: String,
    pub exp: u64,
    #[serde(default)]
    pub email: Option<String>,
    #[serde(default)]
    pub email_verified: Option<bool>,
}

pub struct VerifiedGoogleEmail {
    pub email: String,
}

/// Verifies a Google ID token in memory against the cached Google keys, the allowed audiences and
/// the current unix time. Never includes the token or email address in any error message.
pub async fn verify_google_id_token(
    id_token: &str,
    keys: &GoogleKeyCache,
    allowed_audiences: &[String],
    now: u64,
) -> Result<VerifiedGoogleEmail, ApiError> {
    if allowed_audiences.is_empty() {
        return Err(ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "MAIL_ALERT_UNAVAILABLE",
            "Google ID token audiences are not configured",
        ));
    }

    let header = decode_header(id_token).map_err(|_| {
        ApiError::new(
            StatusCode::UNAUTHORIZED,
            "INVALID_GOOGLE_TOKEN",
            "invalid Google ID token header",
        )
    })?;

    let kid = header.kid.as_deref().ok_or_else(|| {
        ApiError::new(
            StatusCode::UNAUTHORIZED,
            "INVALID_GOOGLE_TOKEN",
            "Google ID token missing kid",
        )
    })?;

    if header.alg != Algorithm::RS256 {
        return Err(invalid_token("unsupported Google ID token algorithm"));
    }
    let jwk = keys.key(kid).await?;
    let decoding_key = DecodingKey::from_rsa_components(&jwk.n, &jwk.e)
        .map_err(|_| invalid_token("invalid Google signing key"))?;

    let mut validation = Validation::new(Algorithm::RS256);
    validation.validate_exp = false;
    validation.validate_aud = false;
    validation.set_issuer(&["https://accounts.google.com", "accounts.google.com"]);

    let token_data =
        decode::<GoogleIdClaims>(id_token, &decoding_key, &validation).map_err(|_| {
            ApiError::new(
                StatusCode::UNAUTHORIZED,
                "INVALID_GOOGLE_TOKEN",
                "Google ID token signature or issuer check failed",
            )
        })?;

    let claims = token_data.claims;
    if claims.exp <= now {
        return Err(ApiError::new(
            StatusCode::UNAUTHORIZED,
            "INVALID_GOOGLE_TOKEN",
            "Google ID token has expired",
        ));
    }

    if !allowed_audiences.iter().any(|a| a == &claims.aud) {
        return Err(ApiError::new(
            StatusCode::UNAUTHORIZED,
            "INVALID_GOOGLE_AUDIENCE",
            "Google ID token audience is not allowed",
        ));
    }

    if claims.email_verified != Some(true) {
        return Err(ApiError::new(
            StatusCode::UNAUTHORIZED,
            "GOOGLE_EMAIL_UNVERIFIED",
            "Google account email is not verified",
        ));
    }

    let email = claims
        .email
        .filter(|e| !e.trim().is_empty())
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::UNAUTHORIZED,
                "INVALID_GOOGLE_TOKEN",
                "Google ID token missing email",
            )
        })?;

    Ok(VerifiedGoogleEmail { email })
}
