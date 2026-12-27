//! FCM HTTP v1: service-account OAuth access tokens (cached) and `messages:send`.

use jwt_simple::claims::{Audiences, JWTClaims};
use jwt_simple::prelude::*;
use std::path::Path;

use crate::{non_empty_env, retry_after, unix_now, Attempt};

const SCOPE: &str = "https://www.googleapis.com/auth/firebase.messaging";
const GRANT_TYPE: &str = "urn:ietf:params:oauth:grant-type:jwt-bearer";
const FCM_BASE_URL: &str = "https://fcm.googleapis.com";
const TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);
/// Google issues one-hour access tokens; replace one this long before it expires.
const REFRESH_MARGIN_SECS: u64 = 300;
/// FCM asks for at least a minute before retrying an exceeded quota.
const QUOTA_DELAY: std::time::Duration = std::time::Duration::from_secs(60);

#[derive(Debug, thiserror::Error)]
pub enum FcmError {
    #[error("FCM credentials are invalid: {0}")]
    Credentials(String),
}

/// The fields of a Google service-account key file that sending needs.
#[derive(Clone, serde::Deserialize)]
pub struct FcmCredentials {
    pub project_id: String,
    pub client_email: String,
    private_key: String,
    pub token_uri: String,
}

impl std::fmt::Debug for FcmCredentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The private key must never reach a log line.
        f.debug_struct("FcmCredentials")
            .field("project_id", &self.project_id)
            .finish_non_exhaustive()
    }
}

impl FcmCredentials {
    /// Reads `FERRYX_FCM_SERVICE_ACCOUNT_FILE`; `Ok(None)` when unset. Touches disk.
    pub fn from_env() -> Result<Option<Self>, FcmError> {
        let Some(path) = non_empty_env("FERRYX_FCM_SERVICE_ACCOUNT_FILE") else {
            return Ok(None);
        };
        let credentials = Self::from_file(Path::new(&path))?;
        // The signed assertion is a credential; it never travels in clear.
        if !credentials.token_uri.starts_with("https://") {
            return Err(FcmError::Credentials("token_uri must be https".into()));
        }
        Ok(Some(credentials))
    }

    pub fn from_file(path: &Path) -> Result<Self, FcmError> {
        let raw = std::fs::read(path).map_err(|error| {
            FcmError::Credentials(format!("{} is unreadable: {error}", path.display()))
        })?;
        Self::from_json(&raw)
    }

    pub fn from_json(raw: &[u8]) -> Result<Self, FcmError> {
        // serde's message can quote file contents, which hold the private key.
        let credentials: Self = serde_json::from_slice(raw)
            .map_err(|_| FcmError::Credentials("not a service-account key file".into()))?;
        let project_ok = !credentials.project_id.is_empty()
            && credentials
                .project_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b':' | b'_'));
        if !project_ok || credentials.client_email.is_empty() {
            return Err(FcmError::Credentials(
                "project_id or client_email is invalid".into(),
            ));
        }
        credentials.signing_key()?;
        Ok(credentials)
    }

    fn signing_key(&self) -> Result<RS256KeyPair, FcmError> {
        RS256KeyPair::from_pem(&self.private_key)
            .map_err(|_| FcmError::Credentials("the private key was rejected".into()))
    }

    fn assertion(&self, now: u64) -> Result<String, FcmError> {
        #[derive(serde::Serialize, serde::Deserialize)]
        struct Scope {
            scope: String,
        }
        let claims = JWTClaims {
            issued_at: Some(UnixTimeStamp::from_secs(now)),
            expires_at: Some(UnixTimeStamp::from_secs(now + 3600)),
            invalid_before: None,
            issuer: Some(self.client_email.clone()),
            subject: None,
            audiences: Some(Audiences::AsString(self.token_uri.clone())),
            jwt_id: None,
            nonce: None,
            custom: Scope {
                scope: SCOPE.to_string(),
            },
        };
        self.signing_key()?
            .sign(claims)
            .map_err(|_| FcmError::Credentials("the assertion was not signed".into()))
    }
}

#[derive(serde::Deserialize)]
struct TokenResponse {
    access_token: String,
    expires_in: u64,
}

#[derive(serde::Deserialize)]
struct ErrorBody {
    error: ErrorStatus,
}

#[derive(serde::Deserialize)]
struct ErrorStatus {
    #[serde(default)]
    details: Vec<ErrorDetail>,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct ErrorDetail {
    #[serde(default)]
    error_code: Option<String>,
}

pub struct FcmSender {
    credentials: FcmCredentials,
    client: reqwest::Client,
    base_url: String,
    token: tokio::sync::Mutex<Option<(String, u64)>>,
}

impl FcmSender {
    pub fn new(credentials: FcmCredentials, client: reqwest::Client) -> Self {
        Self {
            credentials,
            client,
            base_url: FCM_BASE_URL.to_string(),
            token: tokio::sync::Mutex::new(None),
        }
    }

    /// Test-only: sends to a loopback fake; the OAuth endpoint is the credentials' `token_uri`.
    #[doc(hidden)]
    pub fn for_test(
        credentials: FcmCredentials,
        client: reqwest::Client,
        base_url: String,
    ) -> Self {
        assert!(
            crate::apns::is_loopback_url(&base_url)
                && crate::apns::is_loopback_url(&credentials.token_uri),
            "FcmSender::for_test only permits loopback mock URLs"
        );
        Self {
            base_url,
            ..Self::new(credentials, client)
        }
    }

    async fn access_token(&self) -> Result<String, Attempt> {
        let mut slot = self.token.lock().await;
        let now = unix_now();
        if let Some((token, expires_at)) = slot.as_ref() {
            if now + REFRESH_MARGIN_SECS < *expires_at {
                return Ok(token.clone());
            }
        }
        let assertion = self
            .credentials
            .assertion(now)
            .map_err(|error| Attempt::Failed(error.to_string()))?;
        let response = self
            .client
            .post(&self.credentials.token_uri)
            .timeout(TIMEOUT)
            .form(&[
                ("grant_type", GRANT_TYPE),
                ("assertion", assertion.as_str()),
            ])
            .send()
            .await
            .map_err(|error| Attempt::Retry {
                after: None,
                message: format!("FCM token request failed: {}", error.without_url()),
            })?;
        let status = response.status().as_u16();
        if !(200..300).contains(&status) {
            let message = format!("FCM token endpoint answered {status}");
            return Err(if status == 429 || status >= 500 {
                Attempt::Retry {
                    after: retry_after(&response),
                    message,
                }
            } else {
                Attempt::Failed(message)
            });
        }
        let body: TokenResponse = response
            .json()
            .await
            .map_err(|_| Attempt::Failed("FCM token response was not understood".into()))?;
        *slot = Some((
            body.access_token.clone(),
            now.saturating_add(body.expires_in),
        ));
        Ok(body.access_token)
    }

    /// Posts `{"message": message}` once. `message` already names the device token.
    pub(crate) async fn attempt(&self, message: &serde_json::Value) -> Attempt {
        let access_token = match self.access_token().await {
            Ok(token) => token,
            Err(attempt) => return attempt,
        };
        let url = format!(
            "{}/v1/projects/{}/messages:send",
            self.base_url, self.credentials.project_id
        );
        let response = match self
            .client
            .post(&url)
            .timeout(TIMEOUT)
            .bearer_auth(access_token)
            .json(&serde_json::json!({ "message": message }))
            .send()
            .await
        {
            Ok(response) => response,
            Err(error) => {
                return Attempt::Retry {
                    after: None,
                    message: format!("FCM request failed: {}", error.without_url()),
                }
            }
        };
        let status = response.status().as_u16();
        if (200..300).contains(&status) {
            tracing::info!(status, "FCM accepted the push");
            return Attempt::Delivered;
        }
        let after = retry_after(&response);
        let code = response
            .json::<ErrorBody>()
            .await
            .ok()
            .and_then(|body| body.error.details.into_iter().find_map(|d| d.error_code));
        // Only UNREGISTERED proves the token is dead; INVALID_ARGUMENT can also be our payload.
        if code.as_deref() == Some("UNREGISTERED") {
            return Attempt::Gone;
        }
        let message = match &code {
            Some(code) => format!("FCM answered {status}: {code}"),
            None => format!("FCM answered {status}"),
        };
        if status == 401 {
            *self.token.lock().await = None;
            Attempt::Reauthenticate(message)
        } else if status == 429 {
            Attempt::Retry {
                after: Some(after.unwrap_or(QUOTA_DELAY)),
                message,
            }
        } else if status >= 500 {
            Attempt::Retry { after, message }
        } else {
            Attempt::Failed(message)
        }
    }
}
