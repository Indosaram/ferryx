//! Slack Web API calls whose answer matters (a posted `ts`, a permalink, a thread root).
//! Same base URL and token as the rest of the Slack transport, so tests point it at a mock.
use serde_json::Value;

use crate::error::{HubError, Result};

fn client(base: &str) -> Result<reqwest::Client> {
    let mut builder = reqwest::Client::builder().timeout(std::time::Duration::from_secs(15));
    let host = base
        .strip_prefix("http://")
        .or_else(|| base.strip_prefix("https://"))
        .unwrap_or(base);
    if host.starts_with("127.0.0.1") || host.starts_with("localhost") || host.starts_with("[::1]") {
        builder = builder.no_proxy();
    }
    builder
        .build()
        .map_err(|error| HubError::message(error.to_string()))
}

fn checked(method: &str, value: Value) -> Result<Value> {
    if value.get("ok").and_then(Value::as_bool) != Some(true) {
        let error = value
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("unknown_error");
        return Err(HubError::message(format!("slack {method} failed: {error}")));
    }
    Ok(value)
}

fn token() -> Result<String> {
    super::slack::bot_token().ok_or_else(|| HubError::message("SLACK_BOT_TOKEN is not set"))
}

/// A write method with a JSON body (`chat.postMessage`, `chat.update`).
pub async fn post_json(method: &str, body: &Value) -> Result<Value> {
    if !crate::holder::is_holder_now() {
        return Err(HubError::message(format!(
            "{}: slack {method} is held until this machine holds the supervisor lease",
            crate::holder::SUPERVISOR_STANDBY
        )));
    }
    let mut body = body.clone();
    crate::outbound_redact::redact_slack_body(method, &mut body);
    let token = token()?;
    if crate::outbound_rate::hold_slack_post(method, &body).await {
        return Ok(crate::outbound_rate::held_response(&body));
    }
    let base = super::slack::api_base();
    super::slack::refuse_live_endpoint(&base)?;
    let value: Value = client(&base)?
        .post(format!("{base}/{method}"))
        .bearer_auth(token)
        .json(&body)
        .send()
        .await
        .map_err(|error| HubError::message(error.to_string()))?
        .json()
        .await
        .map_err(|error| HubError::message(error.to_string()))?;
    checked(method, value)
}

/// A read method, which Slack only takes form-encoded (`conversations.replies`, `chat.getPermalink`).
pub async fn post_form(method: &str, fields: &[(&str, &str)]) -> Result<Value> {
    let token = token()?;
    let base = super::slack::api_base();
    super::slack::refuse_live_endpoint(&base)?;
    let value: Value = client(&base)?
        .post(format!("{base}/{method}"))
        .bearer_auth(token)
        .form(fields)
        .send()
        .await
        .map_err(|error| HubError::message(error.to_string()))?
        .json()
        .await
        .map_err(|error| HubError::message(error.to_string()))?;
    checked(method, value)
}

/// Posts a top-level message and returns its `ts`. The caller needs that `ts`, so the post is
/// never held by the outbound rate cap (it still counts toward it).
pub async fn post_message(channel: &str, text: &str) -> Result<String> {
    let value = crate::outbound_rate::keep(post_json(
        "chat.postMessage",
        &serde_json::json!({"channel": channel, "text": text}),
    ))
    .await?;
    value
        .get("ts")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| HubError::message("slack chat.postMessage returned no ts"))
}

/// Posts a threaded supervisor reply and returns Slack's message timestamp when available. It
/// answers the owner, so the outbound rate cap never holds it.
pub async fn post_returning_ts(
    channel: &str,
    thread: Option<&str>,
    text: &str,
) -> Result<Option<String>> {
    let mut body = serde_json::json!({"channel": channel, "text": text});
    if let Some(thread) = thread {
        body["thread_ts"] = Value::String(thread.to_owned());
    }
    let value = crate::outbound_rate::keep(post_json("chat.postMessage", &body)).await?;
    Ok(value.get("ts").and_then(Value::as_str).map(str::to_owned))
}

pub async fn update_message(channel: &str, ts: &str, text: &str) -> Result<()> {
    post_json(
        "chat.update",
        &serde_json::json!({"channel": channel, "ts": ts, "text": text}),
    )
    .await?;
    Ok(())
}

pub async fn permalink(channel: &str, ts: &str) -> Result<String> {
    let value = post_form(
        "chat.getPermalink",
        &[("channel", channel), ("message_ts", ts)],
    )
    .await?;
    value
        .get("permalink")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| HubError::message("slack chat.getPermalink returned no permalink"))
}

/// The thread's root message (the first entry of `conversations.replies`).
pub async fn thread_root(channel: &str, ts: &str) -> Result<Option<Value>> {
    Ok(thread_messages(channel, ts).await?.into_iter().next())
}

/// How long one read of a thread answers every later ask for it.
const THREAD_READ_REUSE: std::time::Duration = std::time::Duration::from_secs(60);

type ThreadReads =
    std::collections::HashMap<(String, String, String), (std::time::Instant, Vec<Value>)>;

fn thread_reads() -> &'static std::sync::Mutex<ThreadReads> {
    static READS: std::sync::OnceLock<std::sync::Mutex<ThreadReads>> = std::sync::OnceLock::new();
    READS.get_or_init(std::sync::Mutex::default)
}

/// Every message of a thread, root first (`conversations.replies`, every cursor page up to
/// [`crate::context::MAX_REPLIES_PAGES`]). One read per (API base, channel, thread) is reused
/// for a minute, so a turn's root quote and its thread context cost one call.
pub async fn thread_messages(channel: &str, ts: &str) -> Result<Vec<Value>> {
    let key = (super::slack::api_base(), channel.to_owned(), ts.to_owned());
    {
        let mut reads = thread_reads()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        reads.retain(|_, (at, _)| at.elapsed() < THREAD_READ_REUSE);
        if let Some((_, messages)) = reads.get(&key) {
            return Ok(messages.clone());
        }
    }
    let mut messages = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut cursor: Option<String> = None;
    for _ in 0..crate::context::MAX_REPLIES_PAGES {
        let mut fields = vec![("channel", channel), ("ts", ts), ("limit", "200")];
        if let Some(cursor) = cursor.as_deref() {
            fields.push(("cursor", cursor));
        }
        let page = post_form("conversations.replies", &fields).await?;
        for message in page
            .get("messages")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if let Some(ts) = message.get("ts").and_then(Value::as_str) {
                if seen.insert(ts.to_owned()) {
                    messages.push(message.clone());
                }
            }
        }
        let next = page
            .pointer("/response_metadata/next_cursor")
            .and_then(Value::as_str)
            .filter(|next| !next.is_empty() && cursor.as_deref() != Some(*next))
            .map(str::to_owned);
        match next {
            Some(next) => cursor = Some(next),
            None => break,
        }
    }
    thread_reads()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(key, (std::time::Instant::now(), messages.clone()));
    Ok(messages)
}

/// A mock Slack Web API for tests: records `(method, body)` for every call.
#[cfg(test)]
pub mod mock {
    use serde_json::{json, Value};
    use std::sync::{Arc, Mutex};

    pub type Calls = Arc<Mutex<Vec<(String, Value)>>>;

    /// Counts every call any mock recorded. A test subscribes before it checks the log, then
    /// re-checks on each change, so it waits on the call itself instead of polling.
    pub fn recorded() -> tokio::sync::watch::Receiver<u64> {
        changes().subscribe()
    }

    fn changes() -> &'static tokio::sync::watch::Sender<u64> {
        static CHANGES: std::sync::OnceLock<tokio::sync::watch::Sender<u64>> =
            std::sync::OnceLock::new();
        CHANGES.get_or_init(|| tokio::sync::watch::channel(0).0)
    }

    #[derive(Clone)]
    struct State {
        calls: Calls,
        bot_user: String,
        roots: Arc<Mutex<std::collections::HashMap<String, String>>>,
        /// Canned answers by method; a list answers one entry per call (the last repeats).
        scripted: Arc<Mutex<std::collections::HashMap<String, Vec<Value>>>>,
    }

    async fn record(
        axum::extract::State(state): axum::extract::State<State>,
        axum::extract::Path(method): axum::extract::Path<String>,
        axum::extract::RawQuery(query): axum::extract::RawQuery,
        headers: axum::http::HeaderMap,
        body: axum::body::Bytes,
    ) -> axum::Json<Value> {
        // A GET read (`crate::context::conversations_replies`) carries its fields in the query.
        let (body, form) = match query {
            Some(query) if body.is_empty() => (axum::body::Bytes::from(query), true),
            _ => {
                let form = headers
                    .get("content-type")
                    .and_then(|value| value.to_str().ok())
                    .is_some_and(|value| value.starts_with("application/x-www-form-urlencoded"));
                (body, form)
            }
        };
        let body: Value = if form {
            Value::Object(
                String::from_utf8_lossy(&body)
                    .split('&')
                    .filter_map(|pair| pair.split_once('='))
                    .map(|(k, v)| (decode(k), json!(decode(v))))
                    .collect(),
            )
        } else {
            serde_json::from_slice(&body).unwrap_or(Value::Null)
        };
        state
            .calls
            .lock()
            .unwrap()
            .push((method.clone(), body.clone()));
        changes().send_modify(|count| *count += 1);
        let canned = {
            let mut scripted = state.scripted.lock().unwrap();
            scripted.get_mut(&method).map(|answers| {
                if answers.len() > 1 {
                    answers.remove(0)
                } else {
                    answers[0].clone()
                }
            })
        };
        if let Some(answer) = canned {
            return axum::Json(answer);
        }
        let answer = match method.as_str() {
            "chat.postMessage" => {
                let ts = format!("1700000000.{:06}", state.calls.lock().unwrap().len());
                if let Some(text) = body["text"].as_str() {
                    state
                        .roots
                        .lock()
                        .unwrap()
                        .insert(ts.clone(), text.to_owned());
                }
                json!({"ok": true, "ts": ts, "channel": body["channel"]})
            }
            "chat.update" => {
                if let (Some(ts), Some(text)) = (body["ts"].as_str(), body["text"].as_str()) {
                    state
                        .roots
                        .lock()
                        .unwrap()
                        .insert(ts.to_owned(), text.to_owned());
                }
                json!({"ok": true})
            }
            "chat.getPermalink" => json!({
                "ok": true,
                "permalink": format!(
                    "https://acme.slack.com/archives/{}/p{}",
                    body["channel"].as_str().unwrap_or(""),
                    body["message_ts"].as_str().unwrap_or("").replace('.', "")
                )
            }),
            "conversations.replies" => {
                let ts = body["ts"].as_str().unwrap_or("").to_owned();
                match state.roots.lock().unwrap().get(&ts) {
                    Some(text) => {
                        json!({"ok": true, "messages": [{"ts": ts, "user": state.bot_user, "text": text}]})
                    }
                    None => {
                        json!({"ok": true, "messages": [{"ts": ts, "user": "USOMEONE", "text": "hello"}]})
                    }
                }
            }
            _ => json!({"ok": true, "ts": "1700000000.999999"}),
        };
        axum::Json(answer)
    }

    fn decode(raw: &str) -> String {
        let bytes = raw.replace('+', " ").into_bytes();
        let mut out = Vec::with_capacity(bytes.len());
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'%' && i + 2 < bytes.len() {
                if let Ok(byte) =
                    u8::from_str_radix(&String::from_utf8_lossy(&bytes[i + 1..i + 3]), 16)
                {
                    out.push(byte);
                    i += 3;
                    continue;
                }
            }
            out.push(bytes[i]);
            i += 1;
        }
        String::from_utf8_lossy(&out).into_owned()
    }

    async fn file(
        axum::extract::Path(name): axum::extract::Path<String>,
        headers: axum::http::HeaderMap,
    ) -> (axum::http::StatusCode, String) {
        let authorized = headers
            .get("authorization")
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.starts_with("Bearer "));
        if !authorized {
            return (axum::http::StatusCode::FORBIDDEN, String::new());
        }
        (axum::http::StatusCode::OK, format!("contents of {name}"))
    }

    /// Serves the mock on a loopback port; returns its base URL and the call log.
    pub async fn serve(bot_user: &str) -> (String, Calls) {
        serve_scripted(bot_user, Vec::new()).await
    }

    /// [`serve`] with canned answers per method. `GET /files/{name}` serves a file body to a
    /// bearer-authenticated request.
    pub async fn serve_scripted(
        bot_user: &str,
        scripted: Vec<(&str, Vec<Value>)>,
    ) -> (String, Calls) {
        let calls: Calls = Arc::new(Mutex::new(Vec::new()));
        let app = axum::Router::new()
            .route("/files/{name}", axum::routing::get(file))
            .route("/{method}", axum::routing::post(record).get(record))
            .with_state(State {
                calls: calls.clone(),
                bot_user: bot_user.to_owned(),
                roots: Arc::default(),
                scripted: Arc::new(Mutex::new(
                    scripted
                        .into_iter()
                        .map(|(method, answers)| (method.to_owned(), answers))
                        .collect(),
                )),
            });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://127.0.0.1:{port}"), calls)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CHILD_KEY: &str = "FERRYX_HUB_LIVE_ENDPOINT_CHILD";

    /// A machine that holds a real Slack bot token in its process environment still cannot
    /// post from a test: the attempt fails at the live-endpoint guard, before any network.
    /// The token is set only in a child test process, so no other test of this binary sees it.
    #[test]
    fn live_endpoint_in_test_refuses_a_post_with_slack_bot_token_set() {
        if std::env::var_os(CHILD_KEY).is_some() {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let error = runtime
                .block_on(post_message("C-OWNER-HOME", "[크론 job] 오류: boom"))
                .expect_err("a post with a live token must fail in a test")
                .to_string();
            eprintln!("child: SLACK_BOT_TOKEN set, post attempt error = {error}");
            assert_eq!(error, "live endpoint in test: slack.com");
            return;
        }
        let name = concat!(
            module_path!(),
            "::live_endpoint_in_test_refuses_a_post_with_slack_bot_token_set"
        );
        let name = name.split_once("::").map_or(name, |(_, rest)| rest);
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([name, "--exact", "--nocapture", "--test-threads=1"])
            .env(CHILD_KEY, "1")
            .env("SLACK_BOT_TOKEN", "xoxb-live-endpoint-in-test")
            .env_remove("SLACK_BOT_TOKEN_FILE")
            .env_remove("FERRYX_HUB_SLACK_API")
            .env_remove("FERRYX_HUB_ENV_FILE")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        eprintln!("{stdout}{stderr}");
        assert!(output.status.success(), "child failed: {stdout}\n{stderr}");
        // An exact filter that matched nothing also exits 0: the child must have run this test.
        assert!(stdout.contains("test result: ok. 1 passed"), "{stdout}");
        assert!(
            stderr.contains("post attempt error = live endpoint in test: slack.com"),
            "{stderr}"
        );
    }

    #[tokio::test]
    async fn live_endpoint_in_test_refuses_a_forced_live_base_and_a_mock_still_records() {
        let refused = crate::chat::slack::with_test_api(
            "https://slack.com/api".into(),
            "xoxb-test".into(),
            post_message("C1", "forced live"),
        )
        .await
        .expect_err("a live base is refused in a test")
        .to_string();
        eprintln!("forced live base -> {refused}");
        assert_eq!(refused, "live endpoint in test: slack.com");

        let (base, calls) = mock::serve("B1").await;
        let ts = crate::chat::slack::with_test_api(
            base,
            "xoxb-test".into(),
            post_message("C1", "to the mock"),
        )
        .await
        .unwrap();
        let calls = calls.lock().unwrap().clone();
        eprintln!("mock base -> ts {ts}, captured {calls:?}");
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "chat.postMessage");
        assert_eq!(
            calls[0].1,
            serde_json::json!({"channel": "C1", "text": "to the mock"})
        );
    }
}
