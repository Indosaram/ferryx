//! Provider watches that let the relay learn that mail arrived: Gmail `users.watch` and a
//! Microsoft Graph Inbox subscription without resource data. All calls block. Errors carry a
//! status, never a response body or a token.

use std::sync::OnceLock;
use std::time::{Duration, Instant};

use reqwest::blocking::{Client, RequestBuilder, Response};
use reqwest::Method;
use serde_json::{json, Value};
use thiserror::Error;

/// A watch with less than this left is renewed.
pub const RENEW_WINDOW_SECS: u64 = 72 * 60 * 60;
const GMAIL_RENEW_AFTER_SECS: u64 = 24 * 60 * 60;
/// Under Graph's limit of 10080 minutes for Outlook messages, leaving room for clock skew.
const GRAPH_LIFETIME_SECS: u64 = 10_000 * 60;
const INBOX: &str = "me/mailFolders('inbox')/messages";
const TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Error, PartialEq, Eq)]
pub enum WatchError {
    /// The provider no longer accepts the sign-in; the user has to sign in again.
    #[error("the sign-in is no longer accepted")]
    LoginRevoked,
    /// The granted scope does not allow this. It is reported, never widened.
    #[error("the provider refused the granted permission")]
    Forbidden,
    #[error("the subscription no longer exists")]
    NotFound,
    #[error("another subscription already watches this Inbox")]
    Duplicate,
    #[error("the provider answered {0}")]
    Status(u16),
    #[error("the provider could not be reached: {0}")]
    Unreachable(String),
}

/// Where the providers are. Tests point both at a loopback fake.
#[derive(Debug, Clone)]
pub struct Endpoints {
    pub gmail: String,
    pub graph: String,
}

impl Default for Endpoints {
    fn default() -> Self {
        Self {
            gmail: "https://gmail.googleapis.com/gmail/v1".to_string(),
            graph: "https://graph.microsoft.com/v1.0".to_string(),
        }
    }
}

/// A live Graph subscription.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Subscription {
    pub id: String,
    /// Unix seconds.
    pub expires_at: u64,
}

/// What a new Graph subscription calls back.
#[derive(Debug, Clone)]
pub struct Callback {
    pub notification_url: String,
    pub lifecycle_url: String,
    pub client_state: String,
}

/// What made the phone look at its Outlook subscription.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trigger {
    Routine,
    /// `reauthorizationRequired`: renew at once, whatever time is left.
    Reauthorize,
    /// `subscriptionRemoved`.
    Recreate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Plan {
    Keep,
    Renew,
    Create,
}

pub fn outlook_plan(existing: Option<&Subscription>, trigger: Trigger, now: u64) -> Plan {
    match (existing, trigger) {
        (None, _) | (_, Trigger::Recreate) => Plan::Create,
        (Some(_), Trigger::Reauthorize) => Plan::Renew,
        (Some(current), Trigger::Routine)
            if current.expires_at.saturating_sub(now) < RENEW_WINDOW_SECS =>
        {
            Plan::Renew
        }
        _ => Plan::Keep,
    }
}

/// Gmail is renewed daily when there is a chance, and whenever little time is left.
/// `watched` is when the watch was last started and until when it runs.
pub fn gmail_due(watched: Option<(u64, u64)>, now: u64) -> bool {
    watched.is_none_or(|(at, expires_at)| {
        now.saturating_sub(at) >= GMAIL_RENEW_AFTER_SECS
            || expires_at.saturating_sub(now) < RENEW_WINDOW_SECS
    })
}

pub struct Providers {
    endpoints: Endpoints,
    deadline: Option<Instant>,
    client: OnceLock<Client>,
}

impl Providers {
    pub fn new(endpoints: Endpoints, deadline: Option<Instant>) -> Self {
        Self {
            endpoints,
            deadline,
            client: OnceLock::new(),
        }
    }

    fn client(&self) -> Result<&Client, WatchError> {
        if let Some(client) = self.client.get() {
            return Ok(client);
        }
        let unreachable =
            |error: &dyn std::fmt::Display| WatchError::Unreachable(error.to_string());
        let built = ferryx_mail_core::tls::http_blocking_client_builder()
            .map_err(|error| unreachable(&error))?
            .timeout(TIMEOUT)
            .build()
            .map_err(|error| unreachable(&error))?;
        Ok(self.client.get_or_init(|| built))
    }

    fn request(
        &self,
        method: Method,
        url: String,
        token: &str,
    ) -> Result<RequestBuilder, WatchError> {
        let timeout = match self.deadline {
            Some(deadline) => deadline
                .checked_duration_since(Instant::now())
                .ok_or_else(|| WatchError::Unreachable("no time left".into()))?
                .min(TIMEOUT),
            None => TIMEOUT,
        };
        let client = self.client()?;
        Ok(client
            .request(method, url)
            .timeout(timeout)
            .bearer_auth(token))
    }

    fn send(request: RequestBuilder) -> Result<Response, WatchError> {
        let response = request
            .send()
            .map_err(|error| WatchError::Unreachable(error.without_url().to_string()))?;
        match response.status().as_u16() {
            200..=299 => Ok(response),
            401 => Err(WatchError::LoginRevoked),
            403 => Err(WatchError::Forbidden),
            404 => Err(WatchError::NotFound),
            409 => Err(WatchError::Duplicate),
            status => Err(WatchError::Status(status)),
        }
    }

    fn body(response: Response) -> Result<Value, WatchError> {
        response
            .json()
            .map_err(|_| WatchError::Unreachable("unreadable answer".into()))
    }

    /// Starts or renews the Inbox watch on `topic` and returns its expiry in unix seconds.
    pub fn gmail_watch(&self, token: &str, topic: &str) -> Result<u64, WatchError> {
        let url = format!("{}/users/me/watch", self.endpoints.gmail);
        let request = self.request(Method::POST, url, token)?.json(&json!({
            "topicName": topic,
            "labelIds": ["INBOX"],
            "labelFilterBehavior": "INCLUDE",
        }));
        Self::body(Self::send(request)?)?["expiration"]
            .as_str()
            .and_then(|millis| millis.parse::<u64>().ok())
            .map(|millis| millis / 1000)
            .ok_or_else(|| WatchError::Unreachable("no expiry in the answer".into()))
    }

    /// Stops every watch this app has on the account, on every device.
    pub fn gmail_stop(&self, token: &str) -> Result<(), WatchError> {
        let url = format!("{}/users/me/stop", self.endpoints.gmail);
        let request = self
            .request(Method::POST, url, token)?
            .header(reqwest::header::CONTENT_LENGTH, 0);
        Self::send(request).map(drop)
    }

    /// Creates the Inbox subscription. One left behind with the same callback is replaced;
    /// another installation's is not touched.
    pub fn graph_create(
        &self,
        token: &str,
        callback: &Callback,
        now: u64,
    ) -> Result<Subscription, WatchError> {
        match self.graph_post(token, callback, now) {
            Err(WatchError::Duplicate) => {
                let url = format!("{}/subscriptions", self.endpoints.graph);
                let listed = Self::body(Self::send(self.request(Method::GET, url, token)?)?)?;
                let ours = listed["value"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .find(|s| s["notificationUrl"].as_str() == Some(&callback.notification_url))
                    .and_then(|s| s["id"].as_str())
                    .ok_or(WatchError::Duplicate)?;
                self.graph_delete(token, ours)?;
                self.graph_post(token, callback, now)
            }
            other => other,
        }
    }

    fn graph_post(
        &self,
        token: &str,
        callback: &Callback,
        now: u64,
    ) -> Result<Subscription, WatchError> {
        let url = format!("{}/subscriptions", self.endpoints.graph);
        let expires_at = now + GRAPH_LIFETIME_SECS;
        let request = self.request(Method::POST, url, token)?.json(&json!({
            "changeType": "created",
            "notificationUrl": callback.notification_url,
            "lifecycleNotificationUrl": callback.lifecycle_url,
            "resource": INBOX,
            "expirationDateTime": rfc3339(expires_at),
            "clientState": callback.client_state,
        }));
        let id = Self::body(Self::send(request)?)?["id"]
            .as_str()
            .map(str::to_string)
            .ok_or_else(|| WatchError::Unreachable("no subscription id in the answer".into()))?;
        Ok(Subscription { id, expires_at })
    }

    /// Extends the subscription, which also reauthorizes it.
    pub fn graph_renew(&self, token: &str, id: &str, now: u64) -> Result<Subscription, WatchError> {
        let url = format!("{}/subscriptions/{id}", self.endpoints.graph);
        let expires_at = now + GRAPH_LIFETIME_SECS;
        let request = self
            .request(Method::PATCH, url, token)?
            .json(&json!({ "expirationDateTime": rfc3339(expires_at) }));
        Self::send(request)?;
        Ok(Subscription {
            id: id.to_string(),
            expires_at,
        })
    }

    /// Removes the subscription; one that is already gone counts as removed.
    pub fn graph_delete(&self, token: &str, id: &str) -> Result<(), WatchError> {
        let url = format!("{}/subscriptions/{id}", self.endpoints.graph);
        match Self::send(self.request(Method::DELETE, url, token)?) {
            Ok(_) | Err(WatchError::NotFound) => Ok(()),
            Err(error) => Err(error),
        }
    }
}

fn rfc3339(unix_secs: u64) -> String {
    chrono::DateTime::from_timestamp(unix_secs as i64, 0)
        .unwrap_or_default()
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

#[cfg(test)]
#[path = "watch_tests.rs"]
mod tests;
