//! OAuth for the two cloud providers.
//!
//! - Google: the installed-app flow with a loopback redirect and PKCE. Google refuses calendar
//!   scopes on its device flow, so a browser on the same machine finishes the sign-in.
//! - Microsoft Graph: the device code flow on the `common` tenant, so the sign-in can finish on
//!   any device (a phone), which suits a headless host.
//!
//! The client ids are the owner's own app registrations (`FERRYX_CALENDAR_GOOGLE_CLIENT_ID`,
//! `FERRYX_CALENDAR_GOOGLE_CLIENT_SECRET`, `FERRYX_CALENDAR_MS_CLIENT_ID`); a Google
//! installed-app "secret" is not confidential by Google's own definition. The tokens, and the
//! client id that refreshes them, are stored together as one [`OAuthSecret`] in the
//! [`SecretStore`], never in a file or the environment.
use std::sync::Arc;
use std::time::Duration as StdDuration;

use base64::Engine as _;
use chrono::{DateTime, Duration, Utc};
use rand::Rng;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::http::{form, HttpClient, HttpRequest};
use crate::model::{CalendarError, ProviderKind, Result};
use crate::secrets::{secret_account, SecretStore};

pub const GOOGLE_AUTHORIZE_URL: &str = "https://accounts.google.com/o/oauth2/v2/auth";
pub const GOOGLE_TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
pub const GOOGLE_SCOPES: &str =
    "https://www.googleapis.com/auth/calendar.readonly https://www.googleapis.com/auth/calendar.events";
pub const MS_DEVICE_URL: &str = "https://login.microsoftonline.com/common/oauth2/v2.0/devicecode";
pub const MS_TOKEN_URL: &str = "https://login.microsoftonline.com/common/oauth2/v2.0/token";
pub const MS_SCOPES: &str = "offline_access Calendars.ReadWrite";
pub const GOOGLE_CLIENT_ID_ENV: &str = "FERRYX_CALENDAR_GOOGLE_CLIENT_ID";
pub const GOOGLE_CLIENT_SECRET_ENV: &str = "FERRYX_CALENDAR_GOOGLE_CLIENT_SECRET";
pub const MS_CLIENT_ID_ENV: &str = "FERRYX_CALENDAR_MS_CLIENT_ID";
/// A token this close to expiry is refreshed before use.
const REFRESH_MARGIN_SECS: i64 = 60;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Tokens {
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub expires_at: DateTime<Utc>,
}

/// What a cloud connection keeps in the secret store: its tokens and the client that refreshes
/// them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OAuthSecret {
    pub client_id: String,
    #[serde(default)]
    pub client_secret: Option<String>,
    pub tokens: Tokens,
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    expires_in: Option<i64>,
}

#[derive(Deserialize)]
struct ErrorResponse {
    error: String,
    #[serde(default)]
    error_description: Option<String>,
}

fn tokens_from(response: TokenResponse, previous_refresh: Option<String>) -> Tokens {
    Tokens {
        access_token: response.access_token,
        refresh_token: response.refresh_token.or(previous_refresh),
        expires_at: Utc::now() + Duration::seconds(response.expires_in.unwrap_or(3600).max(0)),
    }
}

async fn post_token(
    http: &dyn HttpClient,
    url: &str,
    pairs: &[(&str, &str)],
) -> Result<std::result::Result<TokenResponse, ErrorResponse>> {
    let response = http
        .send(
            HttpRequest::new("POST", url)
                .header("Content-Type", "application/x-www-form-urlencoded")
                .header("Accept", "application/json")
                .body(form(pairs)),
        )
        .await?;
    if response.ok() {
        return Ok(Ok(response.json()?));
    }
    match response.json::<ErrorResponse>() {
        Ok(error) => Ok(Err(error)),
        Err(_) => Err(CalendarError::Http {
            status: response.status,
            body: crate::model::short_body(&response.body),
        }),
    }
}

fn auth_error(error: ErrorResponse) -> CalendarError {
    CalendarError::Auth(match error.error_description {
        Some(description) => format!("{}: {}", error.error, description),
        None => error.error,
    })
}

/// A PKCE verifier (64 unreserved characters) and its S256 challenge.
pub fn pkce_pair() -> (String, String) {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-._~";
    let mut rng = rand::thread_rng();
    let verifier: String = (0..64)
        .map(|_| ALPHABET[rng.gen_range(0..ALPHABET.len())] as char)
        .collect();
    (verifier.clone(), pkce_challenge(&verifier))
}

pub fn pkce_challenge(verifier: &str) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

/// A random `state` value for an authorization request.
pub fn random_state() -> String {
    let bytes: [u8; 16] = rand::thread_rng().gen();
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

pub fn google_authorize_url(
    client_id: &str,
    redirect_uri: &str,
    pkce_challenge: &str,
    state: &str,
) -> String {
    let mut url = url::Url::parse(GOOGLE_AUTHORIZE_URL).expect("static URL");
    url.query_pairs_mut()
        .append_pair("client_id", client_id)
        .append_pair("redirect_uri", redirect_uri)
        .append_pair("response_type", "code")
        .append_pair("scope", GOOGLE_SCOPES)
        .append_pair("code_challenge", pkce_challenge)
        .append_pair("code_challenge_method", "S256")
        .append_pair("access_type", "offline")
        .append_pair("prompt", "consent")
        .append_pair("state", state);
    url.into()
}

pub async fn google_exchange(
    http: &dyn HttpClient,
    client_id: &str,
    client_secret: &str,
    code: &str,
    verifier: &str,
    redirect_uri: &str,
) -> Result<Tokens> {
    match post_token(
        http,
        GOOGLE_TOKEN_URL,
        &[
            ("client_id", client_id),
            ("client_secret", client_secret),
            ("code", code),
            ("code_verifier", verifier),
            ("grant_type", "authorization_code"),
            ("redirect_uri", redirect_uri),
        ],
    )
    .await?
    {
        Ok(response) => Ok(tokens_from(response, None)),
        Err(error) => Err(auth_error(error)),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceCode {
    pub user_code: String,
    pub verification_uri: String,
    pub device_code: String,
    pub interval_secs: u64,
    pub expires_in_secs: u64,
}

#[derive(Deserialize)]
struct DeviceResponse {
    user_code: String,
    device_code: String,
    verification_uri: String,
    #[serde(default)]
    interval: Option<u64>,
    #[serde(default)]
    expires_in: Option<u64>,
}

pub async fn ms_start_device(http: &dyn HttpClient, client_id: &str) -> Result<DeviceCode> {
    let response = http
        .send(
            HttpRequest::new("POST", MS_DEVICE_URL)
                .header("Content-Type", "application/x-www-form-urlencoded")
                .header("Accept", "application/json")
                .body(form(&[("client_id", client_id), ("scope", MS_SCOPES)])),
        )
        .await?
        .check()?;
    let device: DeviceResponse = response.json()?;
    Ok(DeviceCode {
        user_code: device.user_code,
        verification_uri: device.verification_uri,
        device_code: device.device_code,
        interval_secs: device.interval.unwrap_or(5).max(1),
        expires_in_secs: device.expires_in.unwrap_or(900),
    })
}

/// Polls until the owner finishes the device sign-in, it is declined, or the code expires.
pub async fn ms_poll_device(
    http: &dyn HttpClient,
    client_id: &str,
    device: &DeviceCode,
) -> Result<Tokens> {
    let mut interval = device.interval_secs.max(1);
    let deadline = tokio::time::Instant::now() + StdDuration::from_secs(device.expires_in_secs);
    loop {
        tokio::time::sleep(StdDuration::from_secs(interval)).await;
        if tokio::time::Instant::now() > deadline {
            return Err(CalendarError::Auth(
                "the device code expired before sign-in finished".into(),
            ));
        }
        match post_token(
            http,
            MS_TOKEN_URL,
            &[
                ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
                ("client_id", client_id),
                ("device_code", device.device_code.as_str()),
            ],
        )
        .await?
        {
            Ok(response) => return Ok(tokens_from(response, None)),
            Err(error) => match error.error.as_str() {
                "authorization_pending" => {}
                "slow_down" => interval += 5,
                _ => return Err(auth_error(error)),
            },
        }
    }
}

/// New tokens for `secret`'s refresh token at `kind`'s token endpoint.
pub async fn refresh(
    http: &dyn HttpClient,
    kind: ProviderKind,
    secret: &OAuthSecret,
) -> Result<Tokens> {
    let refresh_token =
        secret.tokens.refresh_token.clone().ok_or_else(|| {
            CalendarError::Auth("no refresh token is stored; connect again".into())
        })?;
    let client_secret = secret.client_secret.clone().unwrap_or_default();
    let (url, pairs): (&str, Vec<(&str, &str)>) = match kind {
        ProviderKind::Google => (
            GOOGLE_TOKEN_URL,
            vec![
                ("grant_type", "refresh_token"),
                ("refresh_token", refresh_token.as_str()),
                ("client_id", secret.client_id.as_str()),
                ("client_secret", client_secret.as_str()),
            ],
        ),
        ProviderKind::Microsoft => (
            MS_TOKEN_URL,
            vec![
                ("grant_type", "refresh_token"),
                ("refresh_token", refresh_token.as_str()),
                ("client_id", secret.client_id.as_str()),
                ("scope", MS_SCOPES),
            ],
        ),
        other => {
            return Err(CalendarError::Invalid(format!(
                "{other} has no OAuth tokens"
            )));
        }
    };
    match post_token(http, url, &pairs).await? {
        Ok(response) => Ok(tokens_from(response, Some(refresh_token))),
        Err(error) => Err(auth_error(error)),
    }
}

/// The access token of one cloud connection, refreshed (and stored back) when it is about to
/// expire.
pub struct TokenKeeper {
    pub kind: ProviderKind,
    pub connection_id: String,
    pub secrets: Arc<dyn SecretStore>,
    pub http: Arc<dyn HttpClient>,
}

impl TokenKeeper {
    pub fn load(&self) -> Result<OAuthSecret> {
        let raw = self
            .secrets
            .load(&secret_account(&self.connection_id))?
            .ok_or_else(|| {
                CalendarError::NotConnected(format!("{} has no stored sign-in", self.connection_id))
            })?;
        serde_json::from_slice(&raw).map_err(|_| {
            CalendarError::Auth("the stored sign-in is unreadable; connect again".into())
        })
    }

    pub fn save(&self, secret: &OAuthSecret) -> Result<()> {
        self.secrets.store(
            &secret_account(&self.connection_id),
            &serde_json::to_vec(secret)?,
        )
    }

    pub async fn access_token(&self) -> Result<String> {
        let mut secret = self.load()?;
        if secret.tokens.expires_at - Duration::seconds(REFRESH_MARGIN_SECS) <= Utc::now() {
            secret.tokens = refresh(self.http.as_ref(), self.kind, &secret).await?;
            self.save(&secret)?;
        }
        Ok(secret.tokens.access_token)
    }
}

const LOOPBACK_PAGE: &str = "<!doctype html><html><head><meta charset=\"utf-8\"><title>Ferryx</title></head>\
<body style=\"font-family:sans-serif\"><p>Ferryx received the calendar sign-in. You can close this tab.</p></body></html>";

/// Runs one loopback redirect: binds `127.0.0.1:0`, asks `open` for the authorize URL for that
/// redirect URI (`open` shows it to the owner), and returns the `code` of the first redirect whose `state`
/// matches the URL's. Other requests (a favicon) are answered 404 and ignored.
pub async fn loopback_code(
    timeout: StdDuration,
    open: impl FnOnce(&str) -> String,
) -> Result<String> {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
    let port = listener.local_addr()?.port();
    let redirect_uri = format!("http://127.0.0.1:{port}/");
    let authorize = open(&redirect_uri);
    let expected_state = url::Url::parse(&authorize).ok().and_then(|url| {
        url.query_pairs()
            .find(|(k, _)| k == "state")
            .map(|(_, v)| v.into_owned())
    });
    let wait = async {
        loop {
            let (mut socket, _) = listener.accept().await?;
            let mut buffer = vec![0u8; 8192];
            let read = socket.read(&mut buffer).await?;
            let request = String::from_utf8_lossy(&buffer[..read]).into_owned();
            let target = request
                .lines()
                .next()
                .and_then(|line| line.split_whitespace().nth(1))
                .unwrap_or("/")
                .to_owned();
            let parsed = url::Url::parse(&format!("http://127.0.0.1{target}")).ok();
            let query: Vec<(String, String)> = parsed
                .as_ref()
                .map(|url| {
                    url.query_pairs()
                        .map(|(k, v)| (k.into_owned(), v.into_owned()))
                        .collect()
                })
                .unwrap_or_default();
            let get = |name: &str| {
                query
                    .iter()
                    .find(|(k, _)| k == name)
                    .map(|(_, v)| v.clone())
            };
            if get("code").is_none() && get("error").is_none() {
                let _ = socket
                    .write_all(
                        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    )
                    .await;
                continue;
            }
            let reply = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{LOOPBACK_PAGE}",
                LOOPBACK_PAGE.len()
            );
            let _ = socket.write_all(reply.as_bytes()).await;
            if let Some(error) = get("error") {
                return Err(CalendarError::Auth(format!("sign-in was refused: {error}")));
            }
            if expected_state.is_some() && get("state") != expected_state {
                return Err(CalendarError::Auth(
                    "the sign-in redirect carried another state".into(),
                ));
            }
            return get("code").ok_or_else(|| CalendarError::Auth("no code".into()));
        }
    };
    tokio::time::timeout(timeout, wait)
        .await
        .map_err(|_| CalendarError::Auth("the browser sign-in did not finish in time".into()))?
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::FixtureHttp;
    use crate::secrets::MemorySecretStore;

    #[test]
    fn pkce_challenge_matches_rfc7636_example() {
        assert_eq!(
            pkce_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
        let (verifier, challenge) = pkce_pair();
        assert_eq!(verifier.len(), 64);
        assert_eq!(pkce_challenge(&verifier), challenge);
    }

    #[test]
    fn google_url_carries_pkce_and_offline_access() {
        let url = google_authorize_url("cid", "http://127.0.0.1:5000/", "chal", "st");
        assert!(url.starts_with(GOOGLE_AUTHORIZE_URL));
        for part in [
            "client_id=cid",
            "code_challenge=chal",
            "code_challenge_method=S256",
            "access_type=offline",
            "state=st",
        ] {
            assert!(url.contains(part), "{url}");
        }
    }

    #[tokio::test]
    async fn google_exchange_reads_tokens() {
        let http = FixtureHttp::new().on(
            "POST",
            GOOGLE_TOKEN_URL,
            200,
            include_str!("../tests/fixtures/google_token.json"),
        );
        let tokens = google_exchange(&http, "cid", "sec", "code", "ver", "http://127.0.0.1:1/")
            .await
            .unwrap();
        assert_eq!(tokens.access_token, "ya29.fresh");
        assert_eq!(tokens.refresh_token.as_deref(), Some("1//refresh"));
        let body = http.requests()[0].body_text();
        assert!(
            body.contains("code_verifier=ver") && body.contains("grant_type=authorization_code")
        );
    }

    #[tokio::test(start_paused = true)]
    async fn device_flow_waits_through_pending_and_slow_down() {
        let http = FixtureHttp::new()
            .on(
                "POST",
                MS_DEVICE_URL,
                200,
                include_str!("../tests/fixtures/ms_device.json"),
            )
            .once(
                "POST",
                MS_TOKEN_URL,
                400,
                r#"{"error":"authorization_pending"}"#,
            )
            .once("POST", MS_TOKEN_URL, 400, r#"{"error":"slow_down"}"#)
            .on(
                "POST",
                MS_TOKEN_URL,
                200,
                r#"{"access_token":"eyJ.ms","refresh_token":"M.r","expires_in":3600}"#,
            );
        let device = ms_start_device(&http, "ms-cid").await.unwrap();
        assert_eq!(device.user_code, "ABCD-EFGH");
        assert_eq!(device.interval_secs, 5);
        let started = tokio::time::Instant::now();
        let tokens = ms_poll_device(&http, "ms-cid", &device).await.unwrap();
        assert_eq!(tokens.access_token, "eyJ.ms");
        // 5 s, 5 s, then 10 s after slow_down.
        assert_eq!(started.elapsed(), StdDuration::from_secs(20));
    }

    #[tokio::test(start_paused = true)]
    async fn device_flow_reports_a_decline() {
        let http = FixtureHttp::new().on(
            "POST",
            MS_TOKEN_URL,
            400,
            r#"{"error":"authorization_declined","error_description":"no"}"#,
        );
        let device = DeviceCode {
            user_code: "u".into(),
            verification_uri: "https://microsoft.com/devicelogin".into(),
            device_code: "d".into(),
            interval_secs: 1,
            expires_in_secs: 60,
        };
        assert!(matches!(
            ms_poll_device(&http, "c", &device).await,
            Err(CalendarError::Auth(_))
        ));
    }

    #[tokio::test]
    async fn an_expired_token_is_refreshed_and_stored_back() {
        let secrets: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());
        let http = Arc::new(FixtureHttp::new().on(
            "POST",
            GOOGLE_TOKEN_URL,
            200,
            r#"{"access_token":"new","expires_in":3600}"#,
        ));
        let keeper = TokenKeeper {
            kind: ProviderKind::Google,
            connection_id: "google-1".into(),
            secrets: secrets.clone(),
            http: http.clone(),
        };
        keeper
            .save(&OAuthSecret {
                client_id: "cid".into(),
                client_secret: Some("sec".into()),
                tokens: Tokens {
                    access_token: "old".into(),
                    refresh_token: Some("r1".into()),
                    expires_at: Utc::now() - Duration::minutes(1),
                },
            })
            .unwrap();
        assert_eq!(keeper.access_token().await.unwrap(), "new");
        let stored = keeper.load().unwrap();
        assert_eq!(stored.tokens.access_token, "new");
        assert_eq!(
            stored.tokens.refresh_token.as_deref(),
            Some("r1"),
            "the refresh token is kept"
        );
        // Fresh now: no second refresh.
        assert_eq!(keeper.access_token().await.unwrap(), "new");
        assert_eq!(http.requests().len(), 1);
    }

    #[tokio::test]
    async fn loopback_returns_the_code_of_the_matching_redirect() {
        let (tx, rx) = tokio::sync::oneshot::channel::<String>();
        let server = tokio::spawn(loopback_code(StdDuration::from_secs(10), move |redirect| {
            let _ = tx.send(redirect.to_owned());
            format!("https://accounts.example/auth?state=s1&redirect_uri={redirect}")
        }));
        let redirect = rx.await.unwrap();
        let port: u16 = redirect
            .trim_end_matches('/')
            .rsplit(':')
            .next()
            .unwrap()
            .parse()
            .unwrap();
        for path in ["/favicon.ico", "/?code=abc&state=s1"] {
            let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
                .await
                .unwrap();
            stream
                .write_all(format!("GET {path} HTTP/1.1\r\nHost: x\r\n\r\n").as_bytes())
                .await
                .unwrap();
            let mut reply = String::new();
            let _ = stream.read_to_string(&mut reply).await;
        }
        assert_eq!(server.await.unwrap().unwrap(), "abc");
    }
}
