//! The HTTP client of the account service's mail sync store.

use ferryx_mail_proto::sync::*;
use serde::de::DeserializeOwned;
use serde_json::Value;

use super::{
    SyncError, BAD_SESSION, KEY_EXISTS, NOT_SET_UP, QUOTA_EXCEEDED, SERVER, SESSION_EXPIRED,
    UNREACHABLE,
};

const TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

static SHARED_HTTP_CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();

fn shared_http_client() -> Result<reqwest::Client, SyncError> {
    if let Some(client) = SHARED_HTTP_CLIENT.get() {
        return Ok(client.clone());
    }
    // A redirect could carry the session token to another host.
    let built = ferryx_mail_core::tls::http_client_builder()
        .map_err(|error| SyncError::new(UNREACHABLE, error.to_string()))?
        .timeout(TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(unreachable)?;
    Ok(SHARED_HTTP_CLIENT.get_or_init(|| built).clone())
}

/// A write the service refused because records moved on: `(id, current version)`.
pub(super) enum Written {
    Done(MailSyncWriteResult),
    Conflict(Vec<(String, i64)>),
}

pub(super) struct Client {
    base: String,
    token: String,
    http: reqwest::Client,
}

/// The origin with no trailing slash. A session token only travels over HTTPS, or to this
/// machine.
pub(super) fn check_origin(origin: &str) -> Result<String, SyncError> {
    let refused = || SyncError::new(BAD_SESSION, "the account origin is not a secure URL");
    let url = reqwest::Url::parse(origin.trim()).map_err(|_| refused())?;
    let loopback = matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"));
    if url.host_str().is_none()
        || !(url.scheme() == "https" || (url.scheme() == "http" && loopback))
    {
        return Err(refused());
    }
    Ok(url.as_str().trim_end_matches('/').to_string())
}

fn unreachable(error: reqwest::Error) -> SyncError {
    SyncError::new(UNREACHABLE, error.without_url().to_string())
}

/// The service's refusal as a typed error, with its structured details.
async fn refusal(response: reqwest::Response) -> (SyncError, String, Value) {
    let status = response.status().as_u16();
    let body: Value = response.json().await.unwrap_or(Value::Null);
    let server_code = body["code"].as_str().unwrap_or_default().to_string();
    let code = match (status, server_code.as_str()) {
        (401, _) => SESSION_EXPIRED,
        (_, "MAIL_SYNC_KEY_EXISTS") => KEY_EXISTS,
        (_, "MAIL_SYNC_KEY_UNSET") => NOT_SET_UP,
        (_, "MAIL_SYNC_QUOTA_EXCEEDED") => QUOTA_EXCEEDED,
        _ => SERVER,
    };
    let detail = format!("HTTP {status} {server_code}");
    (
        SyncError::new(code, detail),
        server_code,
        body["details"].clone(),
    )
}

impl Client {
    pub(super) fn new(origin: &str, token: &str) -> Result<Self, SyncError> {
        Ok(Self {
            base: format!("{}/api/account/v1/mail-sync", check_origin(origin)?),
            token: token.to_string(),
            http: shared_http_client()?,
        })
    }

    async fn answer<T: DeserializeOwned>(
        &self,
        request: reqwest::RequestBuilder,
    ) -> Result<T, SyncError> {
        let response = request
            .bearer_auth(&self.token)
            .send()
            .await
            .map_err(unreachable)?;
        if !response.status().is_success() {
            return Err(refusal(response).await.0);
        }
        response.json().await.map_err(unreachable)
    }

    pub(super) async fn meta(&self) -> Result<MailSyncMeta, SyncError> {
        self.answer(self.http.get(format!("{}/meta", self.base)))
            .await
    }

    pub(super) async fn create_key(&self, key_id: &str) -> Result<MailSyncMeta, SyncError> {
        let body = CreateMailSyncKey {
            key_id: key_id.to_string(),
        };
        self.answer(self.http.post(format!("{}/key", self.base)).json(&body))
            .await
    }

    pub(super) async fn delete_all(&self) -> Result<(), SyncError> {
        let response = self
            .http
            .delete(&self.base)
            .bearer_auth(&self.token)
            .send()
            .await
            .map_err(unreachable)?;
        if !response.status().is_success() {
            return Err(refusal(response).await.0);
        }
        Ok(())
    }

    pub(super) async fn changes(&self, since: i64) -> Result<MailSyncChanges, SyncError> {
        self.answer(
            self.http
                .get(format!("{}/changes?since={since}", self.base)),
        )
        .await
    }

    pub(super) async fn write(
        &self,
        key_id: &str,
        batch: &MailSyncBatch,
    ) -> Result<Written, SyncError> {
        let response = self
            .http
            .post(format!("{}/records", self.base))
            .bearer_auth(&self.token)
            .header(MAIL_SYNC_KEY_HEADER, key_id)
            .json(batch)
            .send()
            .await
            .map_err(unreachable)?;
        if response.status().is_success() {
            return response
                .json()
                .await
                .map(Written::Done)
                .map_err(unreachable);
        }
        let (error, server_code, details) = refusal(response).await;
        if server_code != "MAIL_SYNC_CONFLICT" {
            return Err(error);
        }
        let conflicts = details["conflicts"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|conflict| {
                Some((
                    conflict["id"].as_str()?.to_string(),
                    conflict["currentVersion"].as_i64()?,
                ))
            })
            .collect();
        Ok(Written::Conflict(conflicts))
    }
}
