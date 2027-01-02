//! Google Workspace site skills: `google-accounts`, `gmail`, `google-docs`, and `google-sheets`.
//!
//! Pure URL/ID parsers, cookie-authenticated request builders, and response normalizers.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::{
    check_http_ok, decode_html_entities, form_encode_pairs, get_arg, parse_usize_arg,
    strip_html_tags, HttpMethod, SkillActionSpec, SkillArgSpec, SkillCookie, SkillError,
    SkillExecutionPlan, SkillHttpRequest, SkillHttpResponse, SkillInvocationMeta, SkillSpec,
};

const GOOGLE_ACCOUNTS_ORIGIN: &str = "https://accounts.google.com";
const GMAIL_ORIGIN: &str = "https://mail.google.com";
const DOCS_ORIGIN: &str = "https://docs.google.com";

const GOOGLE_SESSION_COOKIE_NAMES: &[&str] = &[
    "SID",
    "HSID",
    "SSID",
    "APISID",
    "SAPISID",
    "__Secure-1PSID",
    "__Secure-3PSID",
    "__Secure-1PAPISID",
    "__Secure-3PAPISID",
    "ACCOUNT_CHOOSER",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GoogleDocRef {
    pub doc_id: String,
    pub uid: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GoogleSheetRef {
    pub sheet_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gid: Option<String>,
    pub uid: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GoogleAccountSummary {
    pub uid: usize,
    pub name: String,
    pub email: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar_url: Option<String>,
    pub is_default: bool,
    pub signed_in: bool,
}

fn is_valid_google_file_id(id: &str) -> bool {
    let len = id.len();
    (10..=128).contains(&len)
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

fn parse_uid_arg(args: &BTreeMap<String, String>) -> Result<Option<u32>, SkillError> {
    let Some(raw) = get_arg(args, &["uid", "u", "account"]) else {
        return Ok(None);
    };
    raw.parse::<u32>()
        .map(Some)
        .map_err(|_| SkillError::InvalidArgument(format!("invalid Google account uid `{raw}`")))
}

/// Parses a Google Docs URL or raw document ID into `(doc_id, uid)`.
pub fn parse_google_doc_url(input: &str) -> Result<GoogleDocRef, SkillError> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(SkillError::InvalidArgument(
            "Google Doc URL or ID cannot be empty".into(),
        ));
    }
    if !trimmed.contains("://") {
        if is_valid_google_file_id(trimmed) {
            return Ok(GoogleDocRef {
                doc_id: trimmed.to_owned(),
                uid: 0,
            });
        }
        return Err(SkillError::InvalidArgument(format!(
            "invalid Google Doc ID `{trimmed}`"
        )));
    }

    let parsed = url::Url::parse(trimmed).map_err(|e| SkillError::InvalidUrl(e.to_string()))?;
    let host = parsed
        .host_str()
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    if host != "docs.google.com" {
        return Err(SkillError::InvalidUrl(format!(
            "expected docs.google.com URL, got `{host}`"
        )));
    }
    let segments: Vec<&str> = parsed
        .path_segments()
        .map(|s| s.filter(|seg| !seg.is_empty()).collect())
        .unwrap_or_default();
    if segments.first().copied() != Some("document") {
        return Err(SkillError::InvalidUrl(
            "URL is not a Google Docs `/document/` path".into(),
        ));
    }
    let mut uid = 0u32;
    let mut doc_id = None;
    let mut i = 1usize;
    while i < segments.len() {
        match segments[i] {
            "u" if i + 1 < segments.len() => {
                uid = segments[i + 1].parse::<u32>().map_err(|_| {
                    SkillError::InvalidUrl(format!("invalid `/u/` index `{}`", segments[i + 1]))
                })?;
                i += 2;
            }
            "d" if i + 1 < segments.len() => {
                doc_id = Some(segments[i + 1]);
                i += 2;
            }
            _ => i += 1,
        }
    }
    let doc_id = doc_id
        .filter(|id| is_valid_google_file_id(id))
        .ok_or_else(|| SkillError::InvalidUrl("could not extract Google Doc ID from URL".into()))?;
    Ok(GoogleDocRef {
        doc_id: doc_id.to_owned(),
        uid,
    })
}

/// Parses a Google Sheets URL or raw spreadsheet ID into `(sheet_id, gid, uid)`.
pub fn parse_google_sheet_url(input: &str) -> Result<GoogleSheetRef, SkillError> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(SkillError::InvalidArgument(
            "Google Sheet URL or ID cannot be empty".into(),
        ));
    }
    if !trimmed.contains("://") {
        if is_valid_google_file_id(trimmed) {
            return Ok(GoogleSheetRef {
                sheet_id: trimmed.to_owned(),
                gid: None,
                uid: 0,
            });
        }
        return Err(SkillError::InvalidArgument(format!(
            "invalid Google Sheet ID `{trimmed}`"
        )));
    }

    let parsed = url::Url::parse(trimmed).map_err(|e| SkillError::InvalidUrl(e.to_string()))?;
    let host = parsed
        .host_str()
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    if host != "docs.google.com" {
        return Err(SkillError::InvalidUrl(format!(
            "expected docs.google.com URL, got `{host}`"
        )));
    }
    let segments: Vec<&str> = parsed
        .path_segments()
        .map(|s| s.filter(|seg| !seg.is_empty()).collect())
        .unwrap_or_default();
    if segments.first().copied() != Some("spreadsheets") {
        return Err(SkillError::InvalidUrl(
            "URL is not a Google Sheets `/spreadsheets/` path".into(),
        ));
    }
    let mut uid = 0u32;
    let mut sheet_id = None;
    let mut i = 1usize;
    while i < segments.len() {
        match segments[i] {
            "u" if i + 1 < segments.len() => {
                uid = segments[i + 1].parse::<u32>().map_err(|_| {
                    SkillError::InvalidUrl(format!("invalid `/u/` index `{}`", segments[i + 1]))
                })?;
                i += 2;
            }
            "d" if i + 1 < segments.len() => {
                sheet_id = Some(segments[i + 1]);
                i += 2;
            }
            _ => i += 1,
        }
    }
    let sheet_id = sheet_id
        .filter(|id| is_valid_google_file_id(id))
        .ok_or_else(|| {
            SkillError::InvalidUrl("could not extract Google Sheet ID from URL".into())
        })?;

    let mut gid: Option<String> = parsed
        .query_pairs()
        .find(|(k, _)| k == "gid")
        .map(|(_, v)| v.into_owned())
        .filter(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()));
    if gid.is_none() {
        if let Some(frag) = parsed.fragment() {
            gid = url::form_urlencoded::parse(frag.as_bytes())
                .find(|(k, _)| k == "gid")
                .map(|(_, v)| v.into_owned())
                .filter(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()));
        }
    }

    Ok(GoogleSheetRef {
        sheet_id: sheet_id.to_owned(),
        gid,
        uid,
    })
}

/// Inspects Google session cookie presence without returning any raw cookie values.
pub fn inspect_google_session_cookies(cookies: &[SkillCookie]) -> Value {
    let mut present: Vec<&str> = Vec::new();
    for known in GOOGLE_SESSION_COOKIE_NAMES {
        if cookies.iter().any(|c| {
            c.name == *known
                && !c.value.is_empty()
                && super::is_domain_allowed(&c.domain, &["google.com"])
        }) {
            present.push(*known);
        }
    }
    let signed_in = present.iter().any(|name| {
        matches!(
            *name,
            "SID" | "__Secure-1PSID" | "__Secure-3PSID" | "SAPISID"
        )
    });
    let has_sapisid = present
        .iter()
        .any(|name| matches!(*name, "SAPISID" | "__Secure-1PAPISID" | "__Secure-3PAPISID"));
    json!({
        "signedIn": signed_in,
        "hasSapisid": has_sapisid,
        "sessionCookiesPresent": present,
    })
}

/// Parses Google's `ListAccounts` response (`)]}'\n["gaia.l.a.r",[[...]]]`) into structured
/// `/u/{uid}/` account entries.
pub fn parse_google_accounts_response(body: &str) -> Result<Vec<GoogleAccountSummary>, SkillError> {
    let trimmed = body.trim_start();
    let stripped = trimmed
        .strip_prefix(")]}'")
        .unwrap_or(trimmed)
        .trim_start();
    let value: Value = serde_json::from_str(stripped)
        .map_err(|e| SkillError::ParseError(format!("invalid ListAccounts JSON: {e}")))?;
    let rows = value
        .as_array()
        .and_then(|arr| arr.get(1))
        .and_then(Value::as_array)
        .ok_or_else(|| {
            SkillError::ParseError("unexpected ListAccounts payload structure".into())
        })?;

    let mut accounts = Vec::with_capacity(rows.len());
    for (idx, row) in rows.iter().enumerate() {
        let Some(items) = row.as_array() else {
            continue;
        };
        let name = items
            .get(2)
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let email = items
            .get(3)
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let avatar_url = items
            .get(4)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let is_default = items
            .get(5)
            .and_then(Value::as_i64)
            .map(|v| v == 1)
            .unwrap_or(idx == 0);
        let signed_in = items
            .get(9)
            .and_then(Value::as_i64)
            .map(|v| v == 1)
            .unwrap_or(true);
        if !email.is_empty() || !name.is_empty() {
            accounts.push(GoogleAccountSummary {
                uid: idx,
                name,
                email,
                avatar_url,
                is_default,
                signed_in,
            });
        }
    }
    Ok(accounts)
}

/// Parses RFC 4180 CSV or TSV text into rows of cell strings.
pub fn parse_delimited(text: &str, delimiter: char) -> Vec<Vec<String>> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    if text.is_empty() {
        return Vec::new();
    }
    let mut rows: Vec<Vec<String>> = Vec::new();
    let mut row: Vec<String> = Vec::new();
    let mut field = String::new();
    let mut in_quotes = false;
    let mut chars = text.chars().peekable();

    while let Some(ch) = chars.next() {
        if in_quotes {
            if ch == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    field.push('"');
                } else {
                    in_quotes = false;
                }
            } else {
                field.push(ch);
            }
        } else if ch == '"' && field.is_empty() {
            in_quotes = true;
        } else if ch == delimiter {
            row.push(std::mem::take(&mut field));
        } else if ch == '\r' {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            row.push(std::mem::take(&mut field));
            rows.push(std::mem::take(&mut row));
        } else if ch == '\n' {
            row.push(std::mem::take(&mut field));
            rows.push(std::mem::take(&mut row));
        } else {
            field.push(ch);
        }
    }
    if !field.is_empty() || !row.is_empty() {
        row.push(field);
        rows.push(row);
    }
    rows
}

fn looks_like_google_login_wall(body: &str) -> bool {
    let sample: String = body.chars().take(4096).collect();
    let lower = sample.to_ascii_lowercase();
    lower.contains("accounts.google.com/servicelogin")
        || lower.contains("accounts.google.com/v3/signin")
        || (lower.contains("<title>sign in - google accounts</title>"))
}

fn extract_xml_tag<'a>(xml: &'a str, tag: &str) -> Option<&'a str> {
    let open_prefix = format!("<{tag}");
    let start_idx = xml.find(&open_prefix)?;
    let after_open = &xml[start_idx + open_prefix.len()..];
    // Ensure tag name boundary (`>` or whitespace).
    let first = after_open.as_bytes().first().copied()?;
    if first != b'>' && !first.is_ascii_whitespace() {
        return None;
    }
    let gt = after_open.find('>')?;
    let content_start = &after_open[gt + 1..];
    let close = format!("</{tag}>");
    let end_idx = content_start.find(&close)?;
    Some(&content_start[..end_idx])
}

/// Parses Gmail's Atom inbox feed (`/mail/u/{uid}/feed/atom`) into compact thread entries.
pub fn parse_gmail_atom_feed(xml: &str, limit: usize) -> Result<Value, SkillError> {
    if looks_like_google_login_wall(xml) {
        return Err(SkillError::MissingAuth(
            "Gmail returned a sign-in page; authenticate a Google tab first".into(),
        ));
    }
    let feed_title = extract_xml_tag(xml, "title")
        .map(decode_html_entities)
        .unwrap_or_else(|| "Gmail".to_owned());
    let unread_count = extract_xml_tag(xml, "fullcount")
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(0);

    let mut messages = Vec::new();
    let mut rest = xml;
    while let Some(entry_start) = rest.find("<entry>") {
        let after = &rest[entry_start + "<entry>".len()..];
        let Some(entry_end) = after.find("</entry>") else {
            break;
        };
        let block = &after[..entry_end];
        rest = &after[entry_end + "</entry>".len()..];

        let subject = extract_xml_tag(block, "title")
            .map(decode_html_entities)
            .unwrap_or_default();
        let summary = extract_xml_tag(block, "summary")
            .map(decode_html_entities)
            .unwrap_or_default();
        let issued = extract_xml_tag(block, "issued")
            .or_else(|| extract_xml_tag(block, "modified"))
            .unwrap_or("")
            .trim()
            .to_owned();
        let id = extract_xml_tag(block, "id").unwrap_or("").trim().to_owned();
        let author_block = extract_xml_tag(block, "author").unwrap_or("");
        let author_name = extract_xml_tag(author_block, "name")
            .map(decode_html_entities)
            .unwrap_or_default();
        let author_email = extract_xml_tag(author_block, "email")
            .map(decode_html_entities)
            .unwrap_or_default();
        let thread_id = extract_href_param(block, "message_id")
            .or_else(|| id.rsplit(':').next().map(str::to_owned));

        messages.push(json!({
            "id": id,
            "threadId": thread_id,
            "subject": subject,
            "summary": summary,
            "fromName": author_name,
            "fromEmail": author_email,
            "issued": issued,
        }));
        if messages.len() >= limit {
            break;
        }
    }

    Ok(json!({
        "feedTitle": feed_title,
        "unreadCount": unread_count,
        "messages": messages,
        "ferryxMailHint": "For full Gmail/IMAP sync, labels, and sending, configure Ferryx Mail (`ferryx-cli mail --help`).",
    }))
}

fn extract_href_param(block: &str, key: &str) -> Option<String> {
    let href_pos = block.find("href=\"")?;
    let after = &block[href_pos + "href=\"".len()..];
    let end = after.find('"')?;
    let raw_href = decode_html_entities(&after[..end]);
    let parsed = url::Url::parse(&raw_href).ok()?;
    parsed
        .query_pairs()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.into_owned())
}

/// Parses Google Visualization `gviz/tq` response (`google.visualization.Query.setResponse(...)`).
pub fn parse_gviz_metadata(body: &str) -> Result<Value, SkillError> {
    if looks_like_google_login_wall(body) {
        return Err(SkillError::MissingAuth(
            "Google Sheets returned a sign-in page; authenticate a Google tab first".into(),
        ));
    }
    let json_str = super::extract_balanced_json_object(body, "setResponse(").ok_or_else(|| {
        SkillError::ParseError("missing Google Visualization setResponse payload".into())
    })?;
    let parsed: Value = serde_json::from_str(&json_str)
        .map_err(|e| SkillError::ParseError(format!("invalid gviz JSON: {e}")))?;
    let status = parsed
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let cols: Vec<Value> = parsed
        .pointer("/table/cols")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(|c| {
                    json!({
                        "id": c.get("id").and_then(Value::as_str).unwrap_or(""),
                        "label": c.get("label").and_then(Value::as_str).unwrap_or(""),
                        "type": c.get("type").and_then(Value::as_str).unwrap_or(""),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    Ok(json!({
        "status": status,
        "columns": cols,
        "columnCount": cols.len(),
    }))
}

pub fn google_accounts_spec() -> SkillSpec {
    SkillSpec {
        name: "google-accounts",
        title: "Google Accounts",
        summary: "Discover signed-in /u/{uid}/ Google accounts from the browser's Google session.",
        required_origin: GOOGLE_ACCOUNTS_ORIGIN,
        allowed_domains: vec!["accounts.google.com", "google.com"],
        requires_cookies: true,
        actions: vec![
            SkillActionSpec {
                name: "list",
                summary: "Query Google's ListAccounts endpoint to enumerate signed-in /u/{uid}/ profiles.",
                requires_cookies: true,
                args: vec![],
            },
            SkillActionSpec {
                name: "cookies",
                summary: "Check which Google session cookie names are present without making a network request.",
                requires_cookies: true,
                args: vec![],
            },
        ],
        doc_markdown: "# google-accounts\n\n\
Discover signed-in Google accounts and their `/u/{uid}/` indices using cookies from a signed-in Google tab.\n\n\
## Actions\n\
- `list`: `ferryx-cli browser skills run google-accounts list`\n\
- `cookies`: `ferryx-cli browser skills run google-accounts cookies`\n\n\
## Notes\n\
- Requires an origin grant for `https://accounts.google.com`.\n\
- Use the returned `uid` with `gmail`, `google-docs`, and `google-sheets` (`--arg uid=1`).\n",
    }
}

pub fn gmail_spec() -> SkillSpec {
    SkillSpec {
        name: "gmail",
        title: "Gmail",
        summary: "Read inbox messages, search threads, and fetch thread content via Gmail session cookies.",
        required_origin: GMAIL_ORIGIN,
        allowed_domains: vec!["mail.google.com", "google.com"],
        requires_cookies: true,
        actions: vec![
            SkillActionSpec {
                name: "inbox",
                summary: "List recent unread inbox messages via Gmail Atom feed.",
                requires_cookies: true,
                args: vec![
                    SkillArgSpec {
                        name: "uid",
                        required: false,
                        description: "Google account index (/u/{uid}/, default 0).",
                    },
                    SkillArgSpec {
                        name: "limit",
                        required: false,
                        description: "Maximum messages to return (default 20, max 100).",
                    },
                ],
            },
            SkillActionSpec {
                name: "search",
                summary: "Search Gmail threads matching a query string.",
                requires_cookies: true,
                args: vec![
                    SkillArgSpec {
                        name: "query",
                        required: true,
                        description: "Gmail search expression (e.g. `from:alice invoice`).",
                    },
                    SkillArgSpec {
                        name: "uid",
                        required: false,
                        description: "Google account index (default 0).",
                    },
                ],
            },
            SkillActionSpec {
                name: "read",
                summary: "Fetch a Gmail thread by `thread_id`.",
                requires_cookies: true,
                args: vec![
                    SkillArgSpec {
                        name: "thread_id",
                        required: true,
                        description: "Hex Gmail thread/message ID.",
                    },
                    SkillArgSpec {
                        name: "uid",
                        required: false,
                        description: "Google account index (default 0).",
                    },
                ],
            },
        ],
        doc_markdown: "# gmail\n\n\
Inspect Gmail inbox, search threads, and read message text via an authenticated Gmail session.\n\n\
## Actions\n\
- `inbox`: `ferryx-cli browser skills run gmail inbox [--arg uid=0] [--arg limit=20]`\n\
- `search`: `ferryx-cli browser skills run gmail search --arg query=\"invoice\"`\n\
- `read`: `ferryx-cli browser skills run gmail read --arg thread_id=<id>`\n\n\
## Tip\n\
For full IMAP/Gmail sync, sending, and archiving, prefer Ferryx Mail (`ferryx-cli mail --help`).\n",
    }
}

pub fn google_docs_spec() -> SkillSpec {
    SkillSpec {
        name: "google-docs",
        title: "Google Docs",
        summary: "Export clean text, Markdown, or HTML from a Google Doc without opening a tab.",
        required_origin: DOCS_ORIGIN,
        allowed_domains: vec!["docs.google.com", "google.com"],
        requires_cookies: true,
        actions: vec![
            SkillActionSpec {
                name: "read",
                summary: "Export a Google Doc as clean text (`txt`), Markdown (`md`), or HTML (`html`).",
                requires_cookies: true,
                args: vec![
                    SkillArgSpec {
                        name: "url",
                        required: true,
                        description: "Google Docs URL or raw document ID (alias: `doc_id`).",
                    },
                    SkillArgSpec {
                        name: "format",
                        required: false,
                        description: "Export format: `txt` (default), `md`, or `html`.",
                    },
                    SkillArgSpec {
                        name: "uid",
                        required: false,
                        description: "Override Google account index (/u/{uid}/).",
                    },
                ],
            },
            SkillActionSpec {
                name: "export",
                summary: "Alias for `read` defaulting to `html` format.",
                requires_cookies: true,
                args: vec![
                    SkillArgSpec {
                        name: "url",
                        required: true,
                        description: "Google Docs URL or raw document ID.",
                    },
                    SkillArgSpec {
                        name: "format",
                        required: false,
                        description: "Export format: `html` (default), `txt`, or `md`.",
                    },
                    SkillArgSpec {
                        name: "uid",
                        required: false,
                        description: "Override Google account index (/u/{uid}/).",
                    },
                ],
            },
        ],
        doc_markdown: "# google-docs\n\n\
Read a Google Doc directly via its cookie-authenticated export endpoint without opening a browser tab.\n\n\
## Actions\n\
- `read`: `ferryx-cli browser skills run google-docs read --arg url=\"https://docs.google.com/document/d/<id>/edit\" [--arg format=txt|md|html]`\n\
- `export`: `ferryx-cli browser skills run google-docs export --arg doc_id=<id> [--arg format=html]`\n",
    }
}

pub fn google_sheets_spec() -> SkillSpec {
    SkillSpec {
        name: "google-sheets",
        title: "Google Sheets",
        summary: "Read Google Sheets rows as parsed CSV/TSV or inspect sheet column metadata without opening a tab.",
        required_origin: DOCS_ORIGIN,
        allowed_domains: vec!["docs.google.com", "google.com"],
        requires_cookies: true,
        actions: vec![
            SkillActionSpec {
                name: "read",
                summary: "Export a sheet tab as CSV or TSV and return parsed headers and rows.",
                requires_cookies: true,
                args: vec![
                    SkillArgSpec {
                        name: "url",
                        required: true,
                        description: "Google Sheets URL or raw spreadsheet ID (alias: `sheet_id`).",
                    },
                    SkillArgSpec {
                        name: "gid",
                        required: false,
                        description: "Numeric tab gid (parsed automatically from URL if omitted).",
                    },
                    SkillArgSpec {
                        name: "format",
                        required: false,
                        description: "`csv` (default) or `tsv`.",
                    },
                    SkillArgSpec {
                        name: "uid",
                        required: false,
                        description: "Override Google account index (/u/{uid}/).",
                    },
                ],
            },
            SkillActionSpec {
                name: "metadata",
                summary: "Inspect column schema via Google Visualization `gviz/tq`.",
                requires_cookies: true,
                args: vec![
                    SkillArgSpec {
                        name: "url",
                        required: true,
                        description: "Google Sheets URL or raw spreadsheet ID.",
                    },
                    SkillArgSpec {
                        name: "gid",
                        required: false,
                        description: "Numeric tab gid.",
                    },
                    SkillArgSpec {
                        name: "uid",
                        required: false,
                        description: "Override Google account index (/u/{uid}/).",
                    },
                ],
            },
        ],
        doc_markdown: "# google-sheets\n\n\
Read tabular data or column metadata from Google Sheets via cookie-authenticated export endpoints.\n\n\
## Actions\n\
- `read`: `ferryx-cli browser skills run google-sheets read --arg url=\"https://docs.google.com/spreadsheets/d/<id>/edit#gid=0\" [--arg format=csv|tsv]`\n\
- `metadata`: `ferryx-cli browser skills run google-sheets metadata --arg sheet_id=<id>`\n",
    }
}

pub fn describe_invocation(
    skill: &str,
    action: &str,
) -> Result<SkillInvocationMeta, SkillError> {
    match (skill, action) {
        ("google-accounts", "list" | "cookies") => Ok(SkillInvocationMeta {
            skill: skill.to_owned(),
            action: action.to_owned(),
            required_origin: GOOGLE_ACCOUNTS_ORIGIN.to_owned(),
            allowed_cookie_domains: vec!["accounts.google.com".into(), "google.com".into()],
            requires_cookies: true,
        }),
        ("gmail", "inbox" | "search" | "read") => Ok(SkillInvocationMeta {
            skill: skill.to_owned(),
            action: action.to_owned(),
            required_origin: GMAIL_ORIGIN.to_owned(),
            allowed_cookie_domains: vec!["mail.google.com".into(), "google.com".into()],
            requires_cookies: true,
        }),
        ("google-docs", "read" | "export") => Ok(SkillInvocationMeta {
            skill: skill.to_owned(),
            action: action.to_owned(),
            required_origin: DOCS_ORIGIN.to_owned(),
            allowed_cookie_domains: vec!["docs.google.com".into(), "google.com".into()],
            requires_cookies: true,
        }),
        ("google-sheets", "read" | "metadata") => Ok(SkillInvocationMeta {
            skill: skill.to_owned(),
            action: action.to_owned(),
            required_origin: DOCS_ORIGIN.to_owned(),
            allowed_cookie_domains: vec!["docs.google.com".into(), "google.com".into()],
            requires_cookies: true,
        }),
        (s, a) => Err(SkillError::UnknownAction {
            skill: s.to_owned(),
            action: a.to_owned(),
        }),
    }
}

pub fn build_execution(
    skill: &str,
    action: &str,
    args: &BTreeMap<String, String>,
    cookies: &[SkillCookie],
) -> Result<SkillExecutionPlan, SkillError> {
    match (skill, action) {
        ("google-accounts", "cookies") => Ok(SkillExecutionPlan::Local(
            inspect_google_session_cookies(cookies),
        )),
        ("google-accounts", "list") => Ok(SkillExecutionPlan::Http(SkillHttpRequest {
            method: HttpMethod::Post,
            url: "https://accounts.google.com/ListAccounts?gpsia=1&source=ogb&mo=1&origin=https://www.google.com".to_owned(),
            required_origin: GOOGLE_ACCOUNTS_ORIGIN.to_owned(),
            allowed_cookie_domains: vec!["accounts.google.com".into(), "google.com".into()],
            headers: vec![
                ("Accept".into(), "application/json, text/plain, */*".into()),
                (
                    "Content-Type".into(),
                    "application/x-www-form-urlencoded".into(),
                ),
            ],
            body: Some(String::new()),
            requires_cookies: true,
        })),
        ("gmail", "inbox") => {
            let uid = parse_uid_arg(args)?.unwrap_or(0);
            Ok(SkillExecutionPlan::Http(SkillHttpRequest {
                method: HttpMethod::Get,
                url: format!("https://mail.google.com/mail/u/{uid}/feed/atom"),
                required_origin: GMAIL_ORIGIN.to_owned(),
                allowed_cookie_domains: vec!["mail.google.com".into(), "google.com".into()],
                headers: vec![("Accept".into(), "application/atom+xml, text/xml".into())],
                body: None,
                requires_cookies: true,
            }))
        }
        ("gmail", "search") => {
            let query = get_arg(args, &["query", "q"])
                .ok_or(SkillError::MissingArgument("query"))?;
            let uid = parse_uid_arg(args)?.unwrap_or(0);
            let qs = form_encode_pairs(&[("s", "q"), ("q", query)]);
            Ok(SkillExecutionPlan::Http(SkillHttpRequest {
                method: HttpMethod::Get,
                url: format!("https://mail.google.com/mail/u/{uid}/h/?{qs}"),
                required_origin: GMAIL_ORIGIN.to_owned(),
                allowed_cookie_domains: vec!["mail.google.com".into(), "google.com".into()],
                headers: vec![("Accept".into(), "text/html".into())],
                body: None,
                requires_cookies: true,
            }))
        }
        ("gmail", "read") => {
            let thread_id = get_arg(args, &["thread_id", "threadId", "id"])
                .ok_or(SkillError::MissingArgument("thread_id"))?;
            if !thread_id.bytes().all(|b| b.is_ascii_alphanumeric()) {
                return Err(SkillError::InvalidArgument(format!(
                    "invalid Gmail thread_id `{thread_id}`"
                )));
            }
            let uid = parse_uid_arg(args)?.unwrap_or(0);
            let qs = form_encode_pairs(&[("v", "c"), ("th", thread_id)]);
            Ok(SkillExecutionPlan::Http(SkillHttpRequest {
                method: HttpMethod::Get,
                url: format!("https://mail.google.com/mail/u/{uid}/h/?{qs}"),
                required_origin: GMAIL_ORIGIN.to_owned(),
                allowed_cookie_domains: vec!["mail.google.com".into(), "google.com".into()],
                headers: vec![("Accept".into(), "text/html".into())],
                body: None,
                requires_cookies: true,
            }))
        }
        ("google-docs", "read" | "export") => {
            let raw = get_arg(args, &["url", "doc_id", "docId", "id"])
                .ok_or(SkillError::MissingArgument("url"))?;
            let mut doc_ref = parse_google_doc_url(raw)?;
            if let Some(uid_override) = parse_uid_arg(args)? {
                doc_ref.uid = uid_override;
            }
            let default_fmt = if action == "export" { "html" } else { "txt" };
            let format = get_arg(args, &["format"])
                .unwrap_or(default_fmt)
                .to_ascii_lowercase();
            if !matches!(format.as_str(), "txt" | "html" | "md") {
                return Err(SkillError::InvalidArgument(format!(
                    "unsupported Google Docs format `{format}` (use txt, md, or html)"
                )));
            }
            let accept = if format == "html" {
                "text/html"
            } else {
                "text/plain, text/markdown"
            };
            Ok(SkillExecutionPlan::Http(SkillHttpRequest {
                method: HttpMethod::Get,
                url: format!(
                    "https://docs.google.com/document/u/{}/d/{}/export?format={format}",
                    doc_ref.uid, doc_ref.doc_id
                ),
                required_origin: DOCS_ORIGIN.to_owned(),
                allowed_cookie_domains: vec!["docs.google.com".into(), "google.com".into()],
                headers: vec![("Accept".into(), accept.into())],
                body: None,
                requires_cookies: true,
            }))
        }
        ("google-sheets", "read") => {
            let raw = get_arg(args, &["url", "sheet_id", "sheetId", "id"])
                .ok_or(SkillError::MissingArgument("url"))?;
            let mut sheet_ref = parse_google_sheet_url(raw)?;
            if let Some(uid_override) = parse_uid_arg(args)? {
                sheet_ref.uid = uid_override;
            }
            if let Some(gid_override) = get_arg(args, &["gid"]) {
                if !gid_override.bytes().all(|b| b.is_ascii_digit()) {
                    return Err(SkillError::InvalidArgument(format!(
                        "invalid gid `{gid_override}`"
                    )));
                }
                sheet_ref.gid = Some(gid_override.to_owned());
            }
            let format = get_arg(args, &["format"])
                .unwrap_or("csv")
                .to_ascii_lowercase();
            if !matches!(format.as_str(), "csv" | "tsv") {
                return Err(SkillError::InvalidArgument(format!(
                    "unsupported Google Sheets format `{format}` (use csv or tsv)"
                )));
            }
            let mut url = format!(
                "https://docs.google.com/spreadsheets/u/{}/d/{}/export?format={format}",
                sheet_ref.uid, sheet_ref.sheet_id
            );
            if let Some(gid) = &sheet_ref.gid {
                url.push_str("&gid=");
                url.push_str(gid);
            }
            Ok(SkillExecutionPlan::Http(SkillHttpRequest {
                method: HttpMethod::Get,
                url,
                required_origin: DOCS_ORIGIN.to_owned(),
                allowed_cookie_domains: vec!["docs.google.com".into(), "google.com".into()],
                headers: vec![("Accept".into(), "text/csv, text/tab-separated-values, text/plain".into())],
                body: None,
                requires_cookies: true,
            }))
        }
        ("google-sheets", "metadata") => {
            let raw = get_arg(args, &["url", "sheet_id", "sheetId", "id"])
                .ok_or(SkillError::MissingArgument("url"))?;
            let mut sheet_ref = parse_google_sheet_url(raw)?;
            if let Some(uid_override) = parse_uid_arg(args)? {
                sheet_ref.uid = uid_override;
            }
            if let Some(gid_override) = get_arg(args, &["gid"]) {
                if !gid_override.bytes().all(|b| b.is_ascii_digit()) {
                    return Err(SkillError::InvalidArgument(format!(
                        "invalid gid `{gid_override}`"
                    )));
                }
                sheet_ref.gid = Some(gid_override.to_owned());
            }
            let mut url = format!(
                "https://docs.google.com/spreadsheets/u/{}/d/{}/gviz/tq?tqx=out:json&tq=limit%201",
                sheet_ref.uid, sheet_ref.sheet_id
            );
            if let Some(gid) = &sheet_ref.gid {
                url.push_str("&gid=");
                url.push_str(gid);
            }
            Ok(SkillExecutionPlan::Http(SkillHttpRequest {
                method: HttpMethod::Get,
                url,
                required_origin: DOCS_ORIGIN.to_owned(),
                allowed_cookie_domains: vec!["docs.google.com".into(), "google.com".into()],
                headers: vec![("Accept".into(), "application/json, text/plain".into())],
                body: None,
                requires_cookies: true,
            }))
        }
        (s, a) => Err(SkillError::UnknownAction {
            skill: s.to_owned(),
            action: a.to_owned(),
        }),
    }
}

pub fn parse_response(
    skill: &str,
    action: &str,
    args: &BTreeMap<String, String>,
    resp: &SkillHttpResponse,
) -> Result<Value, SkillError> {
    check_http_ok(resp, skill)?;
    match (skill, action) {
        ("google-accounts", "list") => {
            let accounts = parse_google_accounts_response(&resp.body)?;
            Ok(json!({
                "count": accounts.len(),
                "accounts": accounts,
            }))
        }
        ("gmail", "inbox") => {
            let limit = parse_usize_arg(args, "limit", 20, 1, 100)?;
            parse_gmail_atom_feed(&resp.body, limit)
        }
        ("gmail", "search") => {
            if looks_like_google_login_wall(&resp.body) {
                return Err(SkillError::MissingAuth(
                    "Gmail returned a sign-in page; authenticate a Google tab first".into(),
                ));
            }
            let query = get_arg(args, &["query", "q"]).unwrap_or("");
            let text = strip_html_tags(&resp.body);
            Ok(json!({
                "query": query,
                "text": text,
                "ferryxMailHint": "For structured search across synced mailboxes, use Ferryx Mail (`ferryx-cli mail --help`).",
            }))
        }
        ("gmail", "read") => {
            if looks_like_google_login_wall(&resp.body) {
                return Err(SkillError::MissingAuth(
                    "Gmail returned a sign-in page; authenticate a Google tab first".into(),
                ));
            }
            let thread_id = get_arg(args, &["thread_id", "threadId", "id"]).unwrap_or("");
            let text = strip_html_tags(&resp.body);
            Ok(json!({
                "threadId": thread_id,
                "text": text,
                "ferryxMailHint": "For full MIME thread inspection, use Ferryx Mail (`ferryx-cli mail --help`).",
            }))
        }
        ("google-docs", "read" | "export") => {
            if looks_like_google_login_wall(&resp.body) {
                return Err(SkillError::MissingAuth(
                    "Google Docs returned a sign-in page; authenticate a Google Docs tab first"
                        .into(),
                ));
            }
            let raw = get_arg(args, &["url", "doc_id", "docId", "id"]).unwrap_or("");
            let doc_ref = parse_google_doc_url(raw).ok();
            let uid = parse_uid_arg(args)?
                .or_else(|| doc_ref.as_ref().map(|r| r.uid))
                .unwrap_or(0);
            let default_fmt = if action == "export" { "html" } else { "txt" };
            let format = get_arg(args, &["format"])
                .unwrap_or(default_fmt)
                .to_ascii_lowercase();
            let content = resp.body.strip_prefix('\u{feff}').unwrap_or(&resp.body);
            let plain_text = if format == "html" {
                strip_html_tags(content)
            } else {
                content.to_owned()
            };
            Ok(json!({
                "docId": doc_ref.as_ref().map(|r| r.doc_id.as_str()),
                "uid": uid,
                "format": format,
                "content": content,
                "plainText": plain_text,
                "charCount": content.chars().count(),
            }))
        }
        ("google-sheets", "read") => {
            if looks_like_google_login_wall(&resp.body) {
                return Err(SkillError::MissingAuth(
                    "Google Sheets returned a sign-in page; authenticate a Google Sheets tab first"
                        .into(),
                ));
            }
            let raw = get_arg(args, &["url", "sheet_id", "sheetId", "id"]).unwrap_or("");
            let sheet_ref = parse_google_sheet_url(raw).ok();
            let uid = parse_uid_arg(args)?
                .or_else(|| sheet_ref.as_ref().map(|r| r.uid))
                .unwrap_or(0);
            let gid = get_arg(args, &["gid"])
                .map(str::to_owned)
                .or_else(|| sheet_ref.as_ref().and_then(|r| r.gid.clone()));
            let format = get_arg(args, &["format"])
                .unwrap_or("csv")
                .to_ascii_lowercase();
            let delimiter = if format == "tsv" { '\t' } else { ',' };
            let parsed_rows = parse_delimited(&resp.body, delimiter);
            let (headers, data_rows) = if let Some((first, rest)) = parsed_rows.split_first() {
                (first.clone(), rest.to_vec())
            } else {
                (Vec::new(), Vec::new())
            };
            Ok(json!({
                "sheetId": sheet_ref.as_ref().map(|r| r.sheet_id.as_str()),
                "gid": gid,
                "uid": uid,
                "format": format,
                "headers": headers,
                "rows": data_rows,
                "rowCount": data_rows.len(),
            }))
        }
        ("google-sheets", "metadata") => parse_gviz_metadata(&resp.body),
        (s, a) => Err(SkillError::UnknownAction {
            skill: s.to_owned(),
            action: a.to_owned(),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_google_doc_and_sheet_urls_and_raw_ids() {
        let doc = parse_google_doc_url(
            "https://docs.google.com/document/u/2/d/1AbCdEfGhIjKlMnOpQrStUvWxYz/edit?tab=t.0",
        )
        .unwrap();
        assert_eq!(doc.doc_id, "1AbCdEfGhIjKlMnOpQrStUvWxYz");
        assert_eq!(doc.uid, 2);

        let raw_doc = parse_google_doc_url("1AbCdEfGhIjKlMnOpQrStUvWxYz").unwrap();
        assert_eq!(raw_doc.uid, 0);
        assert!(parse_google_doc_url("https://evil.example/document/d/1234567890").is_err());

        let sheet = parse_google_sheet_url(
            "https://docs.google.com/spreadsheets/u/1/d/1SheetId_0123456789/edit#gid=987654",
        )
        .unwrap();
        assert_eq!(sheet.sheet_id, "1SheetId_0123456789");
        assert_eq!(sheet.gid.as_deref(), Some("987654"));
        assert_eq!(sheet.uid, 1);

        let sheet_query_gid = parse_google_sheet_url(
            "https://docs.google.com/spreadsheets/d/1SheetId_0123456789/edit?gid=42",
        )
        .unwrap();
        assert_eq!(sheet_query_gid.gid.as_deref(), Some("42"));
    }

    #[test]
    fn parses_google_accounts_list_response_and_session_cookies() {
        let body = ")]}'\n[\"gaia.l.a.r\",[[\"gaia.l.a\",1,\"Alice\",\"alice@example.com\",\"https://lh3.example/a.png\",1,1,0,null,1],[\"gaia.l.a\",1,\"Work\",\"alice@corp.example\",null,0,1,0,null,1]]]";
        let accounts = parse_google_accounts_response(body).unwrap();
        assert_eq!(accounts.len(), 2);
        assert_eq!(accounts[0].uid, 0);
        assert_eq!(accounts[0].email, "alice@example.com");
        assert!(accounts[0].is_default);
        assert_eq!(accounts[1].uid, 1);
        assert_eq!(accounts[1].email, "alice@corp.example");
        assert!(!accounts[1].is_default);

        let cookies = vec![
            SkillCookie::new("SID", "secret-sid", ".google.com"),
            SkillCookie::new("SAPISID", "secret-sapi", ".google.com"),
            SkillCookie::new("SID", "ignored-other", ".github.com"),
        ];
        let info = inspect_google_session_cookies(&cookies);
        assert_eq!(info["signedIn"], true);
        assert_eq!(info["hasSapisid"], true);
        assert!(!info.to_string().contains("secret-sid"));
    }

    #[test]
    fn parses_gmail_atom_and_csv_sheets() {
        let atom = r#"<?xml version="1.0" encoding="UTF-8"?>
<feed><title>Gmail - Inbox</title><fullcount>2</fullcount>
<entry>
  <title>Build &amp; Deploy</title>
  <summary>Release v2 ready</summary>
  <link rel="alternate" href="https://mail.google.com/mail?account_id=a&amp;message_id=18f123abc&amp;view=conv"/>
  <issued>2027-01-01T10:00:00Z</issued>
  <id>tag:gmail.google.com,2004:12345</id>
  <author><name>Bob</name><email>bob@example.com</email></author>
</entry>
</feed>"#;
        let parsed = parse_gmail_atom_feed(atom, 10).unwrap();
        assert_eq!(parsed["unreadCount"], 2);
        assert_eq!(parsed["messages"][0]["subject"], "Build & Deploy");
        assert_eq!(parsed["messages"][0]["threadId"], "18f123abc");
        assert_eq!(parsed["messages"][0]["fromEmail"], "bob@example.com");

        let csv = "\u{feff}Name,Note\r\n\"Alice\",\"Line 1, \"\"quoted\"\"\"\r\nBob,Simple\r\n";
        let rows = parse_delimited(csv, ',');
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0], vec!["Name", "Note"]);
        assert_eq!(rows[1], vec!["Alice", "Line 1, \"quoted\""]);
        assert_eq!(rows[2], vec!["Bob", "Simple"]);
    }

    #[test]
    fn google_docs_detects_login_wall_and_builds_export_url() {
        let mut args = BTreeMap::new();
        args.insert(
            "url".into(),
            "https://docs.google.com/document/u/1/d/1AbCdEfGhIjKlMnOpQrStUvWxYz/edit".into(),
        );
        args.insert("format".into(), "md".into());
        let plan = build_execution("google-docs", "read", &args, &[]).unwrap();
        let SkillExecutionPlan::Http(req) = plan else {
            panic!("expected HTTP plan");
        };
        assert_eq!(
            req.url,
            "https://docs.google.com/document/u/1/d/1AbCdEfGhIjKlMnOpQrStUvWxYz/export?format=md"
        );
        assert_eq!(req.required_origin, "https://docs.google.com");

        let wall = SkillHttpResponse {
            status: 200,
            content_type: Some("text/html".into()),
            body: "<html><title>Sign in - Google Accounts</title></html>".into(),
        };
        let err = parse_response("google-docs", "read", &args, &wall).unwrap_err();
        assert!(matches!(err, SkillError::MissingAuth(_)));
    }
}
