//! Slack Web API skill using Slack browser session (`xoxc-` token + `d` cookie) or explicit
//! workspace token (`xoxc-`, `xoxp-`, `xoxb-`).

use std::collections::BTreeMap;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{json, Value};

use super::{
    check_http_ok, form_encode_pairs, get_arg, parse_usize_arg, HttpMethod, SkillActionSpec,
    SkillArgSpec, SkillCookie, SkillError, SkillExecutionPlan, SkillHttpRequest, SkillHttpResponse,
    SkillInvocationMeta, SkillSpec,
};

const SLACK_DEFAULT_ORIGIN: &str = "https://app.slack.com";
const SLACK_API_BASE: &str = "https://slack.com/api";

static XOXC_TOKEN_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\bxoxc-[0-9A-Za-z-]{20,}\b").expect("valid xoxc regex"));

/// Validates a Slack workspace subdomain label (`acme` -> `https://acme.slack.com`).
pub fn validate_workspace_subdomain(raw: &str) -> Result<String, SkillError> {
    let trimmed = raw
        .trim()
        .trim_end_matches(".slack.com")
        .trim_start_matches("https://")
        .trim_start_matches("http://")
        .trim_end_matches('/')
        .to_ascii_lowercase();
    if trimmed.is_empty()
        || trimmed.len() > 63
        || trimmed.starts_with('-')
        || trimmed.ends_with('-')
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    {
        return Err(SkillError::InvalidArgument(format!(
            "invalid Slack workspace subdomain `{raw}`"
        )));
    }
    Ok(trimmed)
}

/// Extracts `xoxc-` workspace tokens from a Slack boot/localStorage JSON snippet and detects the
/// `d` session cookie without returning raw cookie values in diagnostics.
pub fn extract_slack_xoxc_tokens(raw_text: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    for found in XOXC_TOKEN_RE.find_iter(raw_text) {
        let tok = found.as_str().to_owned();
        if !tokens.contains(&tok) {
            tokens.push(tok);
        }
    }
    tokens
}

fn has_slack_d_cookie(cookies: &[SkillCookie]) -> bool {
    cookies.iter().any(|c| {
        c.name == "d"
            && !c.value.is_empty()
            && super::is_domain_allowed(&c.domain, &["slack.com"])
    })
}

fn resolve_slack_token(
    args: &BTreeMap<String, String>,
    cookies: &[SkillCookie],
) -> Result<String, SkillError> {
    if let Some(tok) = get_arg(args, &["token", "xoxc"]) {
        if !(tok.starts_with("xoxc-") || tok.starts_with("xoxp-") || tok.starts_with("xoxb-")) {
            return Err(SkillError::InvalidArgument(
                "Slack token must start with `xoxc-`, `xoxp-`, or `xoxb-`".into(),
            ));
        }
        return Ok(tok.to_owned());
    }
    // Check if the caller supplied a Slack cookie carrying a workspace token.
    for cookie in cookies {
        if super::is_domain_allowed(&cookie.domain, &["slack.com"])
            && cookie.value.starts_with("xoxc-")
        {
            return Ok(cookie.value.clone());
        }
    }
    let has_d = has_slack_d_cookie(cookies);
    if has_d {
        return Err(SkillError::MissingAuth(
            "Slack `d` session cookie found, but workspace `xoxc-` token is required (pass `--arg token=xoxc-...`)"
                .into(),
        ));
    }
    Err(SkillError::MissingAuth(
        "missing Slack token (`--arg token=xoxc-...` with signed-in `d` cookie, or `xoxp-`/`xoxb-`)"
            .into(),
    ))
}

fn required_origin_for(args: &BTreeMap<String, String>) -> Result<String, SkillError> {
    if let Some(ws) = get_arg(args, &["workspace"]) {
        let sub = validate_workspace_subdomain(ws)?;
        Ok(format!("https://{sub}.slack.com"))
    } else {
        Ok(SLACK_DEFAULT_ORIGIN.to_owned())
    }
}

fn is_allowed_slack_api_origin(origin: &str) -> bool {
    let Ok(parsed) = url::Url::parse(origin) else {
        return false;
    };
    if parsed.scheme() != "https"
        || parsed.port().is_some()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.path() != "/"
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return false;
    }
    let Some(host) = parsed.host_str().map(super::normalize_host) else {
        return false;
    };
    if host == "app.slack.com" {
        return true;
    }
    if let Some(sub) = host.strip_suffix(".slack.com") {
        return !sub.contains('.') && validate_workspace_subdomain(sub).is_ok();
    }
    false
}

/// Resolves `(effective_required_origin, api_base)` for a Slack API call.
///
/// For `xoxc-` cookie-authenticated calls, targets `{origin}/api` on an allowed Slack origin
/// (`https://app.slack.com` or `https://<workspace>.slack.com`, preferring the verified tab's
/// `host_only` cookie host when `--arg workspace` was not explicitly pinned) so `host_only: true`
/// session cookies extracted from the verified Slack tab match the request URL. Falls back to
/// `https://slack.com/api` for non-cookie tokens or disallowed origins.
fn resolve_slack_api_origin_and_base(
    required_origin: String,
    has_explicit_workspace: bool,
    requires_cookies: bool,
    cookies: &[SkillCookie],
) -> (String, String) {
    if !requires_cookies {
        return (required_origin, SLACK_API_BASE.to_owned());
    }
    if !has_explicit_workspace {
        if let Some(cookie_host) = cookies
            .iter()
            .filter(|c| c.host_only && c.name == "d" && !c.value.is_empty())
            .chain(cookies.iter().filter(|c| c.host_only && !c.value.is_empty()))
            .map(|c| super::normalize_host(&c.domain))
            .find(|host| {
                host == "slack.com" || is_allowed_slack_api_origin(&format!("https://{host}"))
            })
        {
            let origin = format!("https://{cookie_host}");
            return (origin.clone(), format!("{origin}/api"));
        }
    }
    let normalized_origin = required_origin.trim().trim_end_matches('/').to_owned();
    if is_allowed_slack_api_origin(&normalized_origin) {
        let base = format!("{normalized_origin}/api");
        (normalized_origin, base)
    } else {
        (required_origin, SLACK_API_BASE.to_owned())
    }
}

pub fn spec() -> SkillSpec {
    SkillSpec {
        name: "slack",
        title: "Slack Web API",
        summary: "Call Slack Web API (`auth.test`, `conversations.list`, `conversations.history`, `search.messages`, `chat.postMessage`) with workspace session auth.",
        required_origin: SLACK_DEFAULT_ORIGIN,
        allowed_domains: vec!["slack.com"],
        requires_cookies: true,
        actions: vec![
            SkillActionSpec {
                name: "auth.test",
                summary: "Verify Slack workspace identity and session health.",
                requires_cookies: true,
                args: vec![
                    SkillArgSpec {
                        name: "token",
                        required: false,
                        description: "Slack workspace token (`xoxc-...`, `xoxp-...`, or `xoxb-...`).",
                    },
                    SkillArgSpec {
                        name: "workspace",
                        required: false,
                        description: "Optional workspace subdomain (e.g. `acme`).",
                    },
                ],
            },
            SkillActionSpec {
                name: "conversations.list",
                summary: "List accessible channels and DMs.",
                requires_cookies: true,
                args: vec![
                    SkillArgSpec {
                        name: "types",
                        required: false,
                        description: "Comma-separated channel types (default `public_channel,private_channel`).",
                    },
                    SkillArgSpec {
                        name: "limit",
                        required: false,
                        description: "Page size (default 100, max 200).",
                    },
                    SkillArgSpec {
                        name: "cursor",
                        required: false,
                        description: "Pagination cursor.",
                    },
                ],
            },
            SkillActionSpec {
                name: "conversations.history",
                summary: "Read recent messages from a channel.",
                requires_cookies: true,
                args: vec![
                    SkillArgSpec {
                        name: "channel",
                        required: true,
                        description: "Slack channel ID (e.g. `C01234567`).",
                    },
                    SkillArgSpec {
                        name: "limit",
                        required: false,
                        description: "Message count (default 50, max 200).",
                    },
                    SkillArgSpec {
                        name: "oldest",
                        required: false,
                        description: "Only messages after this Slack ts.",
                    },
                    SkillArgSpec {
                        name: "latest",
                        required: false,
                        description: "Only messages before this Slack ts.",
                    },
                ],
            },
            SkillActionSpec {
                name: "search.messages",
                summary: "Search Slack messages across channels.",
                requires_cookies: true,
                args: vec![
                    SkillArgSpec {
                        name: "query",
                        required: true,
                        description: "Slack search query.",
                    },
                    SkillArgSpec {
                        name: "count",
                        required: false,
                        description: "Result count (default 20, max 100).",
                    },
                ],
            },
            SkillActionSpec {
                name: "chat.postMessage",
                summary: "Post a message to a Slack channel or thread.",
                requires_cookies: true,
                args: vec![
                    SkillArgSpec {
                        name: "channel",
                        required: true,
                        description: "Target Slack channel ID.",
                    },
                    SkillArgSpec {
                        name: "text",
                        required: true,
                        description: "Message body text.",
                    },
                    SkillArgSpec {
                        name: "thread_ts",
                        required: false,
                        description: "Optional parent thread timestamp.",
                    },
                ],
            },
        ],
        doc_markdown: "# slack\n\n\
Call Slack Web API endpoints directly using your browser's signed-in Slack session (`d` cookie + `xoxc-` workspace token) or a bot/user token.\n\n\
## Actions\n\
- `auth.test`: `ferryx-cli browser skills run slack auth.test --arg token=xoxc-...`\n\
- `conversations.list`: `ferryx-cli browser skills run slack conversations.list --arg token=xoxc-...`\n\
- `conversations.history`: `ferryx-cli browser skills run slack conversations.history --arg channel=C01234 --arg limit=30 --arg token=xoxc-...`\n\
- `search.messages`: `ferryx-cli browser skills run slack search.messages --arg query=\"deploy\" --arg token=xoxc-...`\n\
- `chat.postMessage`: `ferryx-cli browser skills run slack chat.postMessage --arg channel=C01234 --arg text=\"Shipped\" --arg token=xoxc-...`\n",
    }
}

fn canonical_action(action: &str) -> Option<&'static str> {
    match action {
        "auth.test" | "auth-test" => Some("auth.test"),
        "conversations.list" | "channels" => Some("conversations.list"),
        "conversations.history" | "history" => Some("conversations.history"),
        "search.messages" | "search" => Some("search.messages"),
        "chat.postMessage" | "post" => Some("chat.postMessage"),
        _ => None,
    }
}

pub fn describe_invocation(
    action: &str,
    args: &BTreeMap<String, String>,
) -> Result<SkillInvocationMeta, SkillError> {
    let canonical = canonical_action(action).ok_or_else(|| SkillError::UnknownAction {
        skill: "slack".into(),
        action: action.to_owned(),
    })?;
    let required_origin = required_origin_for(args)?;
    let requires_cookies = get_arg(args, &["token", "xoxc"])
        .map(|tok| tok.starts_with("xoxc-"))
        .unwrap_or(true);
    Ok(SkillInvocationMeta {
        skill: "slack".into(),
        action: canonical.to_owned(),
        required_origin,
        allowed_cookie_domains: vec!["slack.com".into()],
        requires_cookies,
    })
}

pub fn build_execution(
    action: &str,
    args: &BTreeMap<String, String>,
    cookies: &[SkillCookie],
) -> Result<SkillExecutionPlan, SkillError> {
    let canonical = canonical_action(action).ok_or_else(|| SkillError::UnknownAction {
        skill: "slack".into(),
        action: action.to_owned(),
    })?;
    let token = resolve_slack_token(args, cookies)?;
    let requires_cookies = token.starts_with("xoxc-");
    let has_explicit_workspace = get_arg(args, &["workspace"]).is_some();
    let (required_origin, api_base) = resolve_slack_api_origin_and_base(
        required_origin_for(args)?,
        has_explicit_workspace,
        requires_cookies,
        cookies,
    );
    let auth_header = ("Authorization".to_owned(), format!("Bearer {token}"));

    let req = match canonical {
        "auth.test" => SkillHttpRequest {
            method: HttpMethod::Post,
            url: format!("{api_base}/auth.test"),
            required_origin,
            allowed_cookie_domains: vec!["slack.com".into()],
            headers: vec![
                auth_header,
                ("Accept".into(), "application/json".into()),
                ("Content-Type".into(), "application/json; charset=utf-8".into()),
            ],
            body: Some("{}".into()),
            requires_cookies,
        },
        "conversations.list" => {
            let types = get_arg(args, &["types"]).unwrap_or("public_channel,private_channel");
            let limit = parse_usize_arg(args, "limit", 100, 1, 200)?.to_string();
            let mut pairs = vec![("types", types), ("limit", limit.as_str())];
            let cursor = get_arg(args, &["cursor"]);
            if let Some(c) = cursor {
                pairs.push(("cursor", c));
            }
            let qs = form_encode_pairs(&pairs);
            SkillHttpRequest {
                method: HttpMethod::Get,
                url: format!("{api_base}/conversations.list?{qs}"),
                required_origin,
                allowed_cookie_domains: vec!["slack.com".into()],
                headers: vec![auth_header, ("Accept".into(), "application/json".into())],
                body: None,
                requires_cookies,
            }
        }
        "conversations.history" => {
            let channel = get_arg(args, &["channel", "channel_id"])
                .ok_or(SkillError::MissingArgument("channel"))?;
            let limit = parse_usize_arg(args, "limit", 50, 1, 200)?.to_string();
            let mut pairs = vec![("channel", channel), ("limit", limit.as_str())];
            if let Some(oldest) = get_arg(args, &["oldest"]) {
                pairs.push(("oldest", oldest));
            }
            if let Some(latest) = get_arg(args, &["latest"]) {
                pairs.push(("latest", latest));
            }
            let qs = form_encode_pairs(&pairs);
            SkillHttpRequest {
                method: HttpMethod::Get,
                url: format!("{api_base}/conversations.history?{qs}"),
                required_origin,
                allowed_cookie_domains: vec!["slack.com".into()],
                headers: vec![auth_header, ("Accept".into(), "application/json".into())],
                body: None,
                requires_cookies,
            }
        }
        "search.messages" => {
            let query =
                get_arg(args, &["query", "q"]).ok_or(SkillError::MissingArgument("query"))?;
            let count = parse_usize_arg(args, "count", 20, 1, 100)?.to_string();
            let sort = get_arg(args, &["sort"]).unwrap_or("timestamp");
            let qs = form_encode_pairs(&[
                ("query", query),
                ("count", count.as_str()),
                ("sort", sort),
            ]);
            SkillHttpRequest {
                method: HttpMethod::Get,
                url: format!("{api_base}/search.messages?{qs}"),
                required_origin,
                allowed_cookie_domains: vec!["slack.com".into()],
                headers: vec![auth_header, ("Accept".into(), "application/json".into())],
                body: None,
                requires_cookies,
            }
        }
        "chat.postMessage" => {
            let channel = get_arg(args, &["channel", "channel_id"])
                .ok_or(SkillError::MissingArgument("channel"))?;
            let text = get_arg(args, &["text", "message"])
                .ok_or(SkillError::MissingArgument("text"))?;
            let mut payload = json!({
                "channel": channel,
                "text": text,
            });
            if let Some(thread_ts) = get_arg(args, &["thread_ts", "threadTs"]) {
                payload["thread_ts"] = json!(thread_ts);
            }
            SkillHttpRequest {
                method: HttpMethod::Post,
                url: format!("{api_base}/chat.postMessage"),
                required_origin,
                allowed_cookie_domains: vec!["slack.com".into()],
                headers: vec![
                    auth_header,
                    ("Accept".into(), "application/json".into()),
                    ("Content-Type".into(), "application/json; charset=utf-8".into()),
                ],
                body: Some(payload.to_string()),
                requires_cookies,
            }
        }
        _ => unreachable!(),
    };
    Ok(SkillExecutionPlan::Http(req))
}

pub fn parse_response(action: &str, resp: &SkillHttpResponse) -> Result<Value, SkillError> {
    check_http_ok(resp, "slack")?;
    let canonical = canonical_action(action).ok_or_else(|| SkillError::UnknownAction {
        skill: "slack".into(),
        action: action.to_owned(),
    })?;
    let raw: Value = serde_json::from_str(&resp.body)
        .map_err(|e| SkillError::ParseError(format!("invalid Slack JSON response: {e}")))?;

    let ok = raw.get("ok").and_then(Value::as_bool).unwrap_or(false);
    if !ok {
        let code = raw
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("unknown_error");
        if matches!(
            code,
            "not_authed" | "invalid_auth" | "token_revoked" | "account_inactive" | "token_expired"
        ) {
            return Err(SkillError::MissingAuth(format!("Slack API error: {code}")));
        }
        return Err(SkillError::ParseError(format!("Slack API error: {code}")));
    }

    match canonical {
        "auth.test" => Ok(json!({
            "ok": true,
            "team": raw.get("team"),
            "teamId": raw.get("team_id"),
            "user": raw.get("user"),
            "userId": raw.get("user_id"),
            "url": raw.get("url"),
        })),
        "conversations.list" => {
            let channels: Vec<Value> = raw
                .get("channels")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .map(|c| {
                            json!({
                                "id": c.get("id"),
                                "name": c.get("name"),
                                "isPrivate": c.get("is_private").and_then(Value::as_bool).unwrap_or(false),
                                "isArchived": c.get("is_archived").and_then(Value::as_bool).unwrap_or(false),
                                "numMembers": c.get("num_members"),
                                "topic": c.pointer("/topic/value"),
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            let next_cursor = raw
                .pointer("/response_metadata/next_cursor")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty());
            Ok(json!({
                "ok": true,
                "count": channels.len(),
                "channels": channels,
                "nextCursor": next_cursor,
            }))
        }
        "conversations.history" => {
            let messages: Vec<Value> = raw
                .get("messages")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .map(|m| {
                            json!({
                                "ts": m.get("ts"),
                                "user": m.get("user"),
                                "text": m.get("text"),
                                "threadTs": m.get("thread_ts"),
                                "replyCount": m.get("reply_count"),
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            Ok(json!({
                "ok": true,
                "count": messages.len(),
                "hasMore": raw.get("has_more").and_then(Value::as_bool).unwrap_or(false),
                "messages": messages,
            }))
        }
        "search.messages" => {
            let matches: Vec<Value> = raw
                .pointer("/messages/matches")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .map(|m| {
                            json!({
                                "ts": m.get("ts"),
                                "username": m.get("username"),
                                "text": m.get("text"),
                                "channelId": m.pointer("/channel/id"),
                                "channelName": m.pointer("/channel/name"),
                                "permalink": m.get("permalink"),
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            let total = raw
                .pointer("/messages/total")
                .and_then(Value::as_u64)
                .unwrap_or(matches.len() as u64);
            Ok(json!({
                "ok": true,
                "total": total,
                "matches": matches,
            }))
        }
        "chat.postMessage" => Ok(json!({
            "ok": true,
            "channel": raw.get("channel"),
            "ts": raw.get("ts"),
            "text": raw.pointer("/message/text"),
        })),
        _ => unreachable!(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slack_workspace_validation_and_token_extraction() {
        assert_eq!(
            validate_workspace_subdomain("Acme-Team.slack.com").unwrap(),
            "acme-team"
        );
        assert!(validate_workspace_subdomain("bad/host").is_err());
        assert!(validate_workspace_subdomain("-leading").is_err());

        let blob = r#"{"teams":{"T1":{"token":"xoxc-111111111111-222222222222-abcdef123456"}}}"#;
        let tokens = extract_slack_xoxc_tokens(blob);
        assert_eq!(
            tokens,
            vec!["xoxc-111111111111-222222222222-abcdef123456"]
        );
    }

    #[test]
    fn slack_builds_requests_and_normalizes_responses() {
        let mut args = BTreeMap::new();
        args.insert(
            "token".into(),
            "xoxc-111111111111-222222222222-abcdef123456".into(),
        );
        args.insert("channel".into(), "C12345".into());
        args.insert("text".into(), "hello".into());
        let plan = build_execution("chat.postMessage", &args, &[]).unwrap();
        let SkillExecutionPlan::Http(req) = plan else {
            panic!("expected HTTP");
        };
        assert_eq!(req.method, HttpMethod::Post);
        assert_eq!(req.url, "https://app.slack.com/api/chat.postMessage");
        assert!(req.requires_cookies);
        // Debug redacts Authorization header.
        let dbg = format!("{req:?}");
        assert!(!dbg.contains("abcdef123456"));

        // Non-cookie bot tokens target the canonical https://slack.com/api endpoint.
        let mut bot_args = BTreeMap::new();
        bot_args.insert("token".into(), "xoxb-111111111111-bot-token".into());
        let SkillExecutionPlan::Http(bot_req) =
            build_execution("auth.test", &bot_args, &[]).unwrap()
        else {
            panic!("expected HTTP");
        };
        assert_eq!(bot_req.url, "https://slack.com/api/auth.test");
        assert!(!bot_req.requires_cookies);

        let ok_resp = SkillHttpResponse {
            status: 200,
            content_type: Some("application/json".into()),
            body: r#"{"ok":true,"channel":"C12345","ts":"1700000000.000100","message":{"text":"hello"}}"#
                .into(),
        };
        let parsed = parse_response("chat.postMessage", &ok_resp).unwrap();
        assert_eq!(parsed["ok"], true);
        assert_eq!(parsed["ts"], "1700000000.000100");

        let auth_err = SkillHttpResponse {
            status: 200,
            content_type: Some("application/json".into()),
            body: r#"{"ok":false,"error":"invalid_auth"}"#.into(),
        };
        assert!(matches!(
            parse_response("auth.test", &auth_err),
            Err(SkillError::MissingAuth(_))
        ));
    }

    #[test]
    fn slack_xoxc_targets_verified_tab_origin_so_host_only_cookies_are_sent() {
        use super::super::CookieHeader;
        use crate::browser::model::BrowserCookieEntry;

        let d_entry = BrowserCookieEntry {
            name: "d".into(),
            value: "xoxd-session-secret".into(),
        };

        // 1. Default app.slack.com tab with host_only: true cookie.
        let app_cookies = vec![SkillCookie::from_browser_entry(&d_entry, "app.slack.com")];
        assert!(app_cookies[0].host_only);
        let mut app_args = BTreeMap::new();
        app_args.insert(
            "token".into(),
            "xoxc-111111111111-222222222222-abcdef123456".into(),
        );
        let SkillExecutionPlan::Http(app_req) =
            build_execution("auth.test", &app_args, &app_cookies).unwrap()
        else {
            panic!("expected HTTP");
        };
        assert_eq!(app_req.url, "https://app.slack.com/api/auth.test");
        let app_allowed: Vec<&str> = app_req
            .allowed_cookie_domains
            .iter()
            .map(String::as_str)
            .collect();
        let app_header =
            CookieHeader::build_for_url(&app_req.url, &app_allowed, &app_cookies).unwrap();
        assert!(!app_header.is_empty());
        assert!(app_header.has_cookie("d"));

        // 2. Explicit workspace acme.slack.com tab with host_only: true cookie.
        let acme_cookies = vec![SkillCookie::from_browser_entry(&d_entry, "acme.slack.com")];
        let mut acme_args = BTreeMap::new();
        acme_args.insert(
            "token".into(),
            "xoxc-111111111111-222222222222-abcdef123456".into(),
        );
        acme_args.insert("workspace".into(), "acme".into());
        let SkillExecutionPlan::Http(acme_req) =
            build_execution("conversations.list", &acme_args, &acme_cookies).unwrap()
        else {
            panic!("expected HTTP");
        };
        assert!(acme_req
            .url
            .starts_with("https://acme.slack.com/api/conversations.list?"));
        let acme_allowed: Vec<&str> = acme_req
            .allowed_cookie_domains
            .iter()
            .map(String::as_str)
            .collect();
        let acme_header =
            CookieHeader::build_for_url(&acme_req.url, &acme_allowed, &acme_cookies).unwrap();
        assert!(!acme_header.is_empty());
        assert!(acme_header.has_cookie("d"));

        // 3. Unpinned workspace with verified acme.slack.com tab host_only cookie targets acme.slack.com.
        let SkillExecutionPlan::Http(inferred_req) =
            build_execution("auth.test", &app_args, &acme_cookies).unwrap()
        else {
            panic!("expected HTTP");
        };
        assert_eq!(inferred_req.url, "https://acme.slack.com/api/auth.test");
        let inferred_header =
            CookieHeader::build_for_url(&inferred_req.url, &acme_allowed, &acme_cookies).unwrap();
        assert!(!inferred_header.is_empty());
        assert!(inferred_header.has_cookie("d"));

        // 4. Disallowed origin falls back to https://slack.com/api.
        let (_, fallback_base) = resolve_slack_api_origin_and_base(
            "https://evil.example".into(),
            true,
            true,
            &[],
        );
        assert_eq!(fallback_base, SLACK_API_BASE);
    }
}
