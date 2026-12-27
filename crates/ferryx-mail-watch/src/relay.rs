//! The watcher's side of the authenticated internal channel to the relay.

use std::time::Duration;

use futures_util::future::BoxFuture;
use futures_util::FutureExt as _;
use serde::{Deserialize, Serialize};

const TIMEOUT: Duration = Duration::from_secs(60);
const BASE: &str = "/api/account/v1/mail-alerts/watcher";

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Deletion {
    pub deletion_id: String,
    pub mailbox_handle: String,
}

/// A watched mailbox as the relay sees it.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Checkin {
    pub mailbox_handle: String,
    pub last_checkin_at: u64,
    pub watch_state: String,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncAnswer {
    pub deletions: Vec<Deletion>,
    pub checkins: Vec<Checkin>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignalOutcome {
    /// APNs or FCM accepted the signal.
    Accepted,
    /// The mailbox or its device no longer exists.
    Gone,
    Retry,
}

#[derive(Debug, thiserror::Error)]
#[error("the relay did not accept the call")]
pub struct RelayError;

pub trait Relay: Send + Sync {
    /// The heartbeat. Acknowledges finished deletions; answers the pending ones and check-ins.
    fn sync<'a>(&'a self, acked: &'a [String]) -> BoxFuture<'a, Result<SyncAnswer, RelayError>>;
    fn signal<'a>(&'a self, mailbox_handle: &'a str) -> BoxFuture<'a, SignalOutcome>;
    fn report<'a>(
        &'a self,
        mailbox_handle: &'a str,
        state: &'a str,
    ) -> BoxFuture<'a, Result<(), RelayError>>;
}

pub struct HttpRelay {
    client: reqwest::Client,
    origin: String,
    token: String,
}

impl HttpRelay {
    /// `origin` is HTTPS, or HTTP to a loopback address.
    pub fn new(origin: &str, token: String) -> Result<Self, String> {
        let url = reqwest::Url::parse(origin).map_err(|_| "invalid relay origin".to_string())?;
        let loopback = matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"));
        if url.scheme() != "https" && !(url.scheme() == "http" && loopback) {
            return Err("the relay origin must use https".into());
        }
        let mut client = reqwest::Client::builder()
            .timeout(TIMEOUT)
            .redirect(reqwest::redirect::Policy::none());
        // Plain HTTP stays on this host; an environment proxy would carry the token off it.
        if loopback {
            client = client.no_proxy();
        }
        let client = client.build().map_err(|e| e.to_string())?;
        Ok(Self {
            client,
            origin: origin.trim_end_matches('/').to_string(),
            token,
        })
    }

    async fn post(
        &self,
        path: &str,
        body: serde_json::Value,
    ) -> Result<reqwest::Response, RelayError> {
        self.client
            .post(format!("{}{BASE}{path}", self.origin))
            .bearer_auth(&self.token)
            .json(&body)
            .send()
            .await
            .map_err(|_| RelayError)
    }
}

impl Relay for HttpRelay {
    fn sync<'a>(&'a self, acked: &'a [String]) -> BoxFuture<'a, Result<SyncAnswer, RelayError>> {
        async move {
            let answer = self
                .post("/sync", serde_json::json!({ "ackedDeletions": acked }))
                .await?;
            if !answer.status().is_success() {
                return Err(RelayError);
            }
            answer.json().await.map_err(|_| RelayError)
        }
        .boxed()
    }

    fn signal<'a>(&'a self, mailbox_handle: &'a str) -> BoxFuture<'a, SignalOutcome> {
        async move {
            let body = serde_json::json!({ "mailboxHandle": mailbox_handle });
            match self
                .post("/signal", body)
                .await
                .map(|r| r.status().as_u16())
            {
                Ok(200) => SignalOutcome::Accepted,
                Ok(410) => SignalOutcome::Gone,
                _ => SignalOutcome::Retry,
            }
        }
        .boxed()
    }

    fn report<'a>(
        &'a self,
        mailbox_handle: &'a str,
        state: &'a str,
    ) -> BoxFuture<'a, Result<(), RelayError>> {
        async move {
            let body = serde_json::json!({ "mailboxHandle": mailbox_handle, "state": state });
            let status = self.post("/state", body).await?.status().as_u16();
            // A mailbox the relay no longer has needs no report.
            if status == 200 || status == 410 {
                Ok(())
            } else {
                Err(RelayError)
            }
        }
        .boxed()
    }
}
