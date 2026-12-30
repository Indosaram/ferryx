// Copyright 2026 Maho Browser. All rights reserved.

//! RFC 4791 / 6578 CalDAV calendar sync & CRUD (iCloud, Fastmail, Nextcloud, Generic).

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

use base64::Engine as _;
use chrono::{Duration, Utc};
use futures::stream::{self, StreamExt};
use regex::Regex;
use rusqlite::{params, OptionalExtension};
use uuid::Uuid;

use crate::credentials::{get_encrypted_credential, store_encrypted_credential};
use crate::error::{MailFfiError, Result};
use crate::ffi::calendar_api::{
    shared_calendar_http_client, CreateEventRequest, GoogleCalendarSyncResult, UpdateEventRequest,
};
use crate::ffi::calendar_providers::{default_caldav_url_for_host, CaldavConfig};
use crate::state::AppCtx;

const CALDAV_FETCH_CONCURRENCY: usize = 4;

const CALDAV_PASSWORD_CREDENTIAL: &str = "caldav_password";

const PRINCIPAL_BODY: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<d:propfind xmlns:d="DAV:"><d:prop><d:current-user-principal/></d:prop></d:propfind>"#;

const HOME_BODY: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<d:propfind xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav"><d:prop><c:calendar-home-set/></d:prop></d:propfind>"#;

const CALENDARS_BODY: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<d:propfind xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav" xmlns:cs="http://calendarserver.org/ns/" xmlns:ic="http://apple.com/ns/ical/">
<d:prop>
  <d:resourcetype/>
  <d:displayname/>
  <ic:calendar-color/>
  <cs:getctag/>
  <c:supported-calendar-component-set/>
</d:prop>
</d:propfind>"#;

#[derive(Debug, Clone)]
pub struct CaldavUpsertedEvent {
    pub href: String,
    pub uid: String,
    pub etag: Option<String>,
    pub raw_ics: String,
}

#[derive(Debug, Clone)]
struct CaldavAuth {
    base_url: String,
    username: String,
    password: String,
}

impl CaldavAuth {
    fn basic_header(&self) -> String {
        let raw = format!("{}:{}", self.username, self.password);
        format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode(raw.as_bytes())
        )
    }
}

fn validate_caldav_url(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    let parsed = reqwest::Url::parse(trimmed)
        .map_err(|e| MailFfiError::InvalidRequest(format!("Invalid CalDAV URL: {e}")))?;
    let allowed = match parsed.scheme() {
        "https" => true,
        "http" => matches!(parsed.host_str(), Some("localhost" | "127.0.0.1" | "[::1]")),
        _ => false,
    };
    if !allowed {
        return Err(MailFfiError::InvalidRequest(
            "CalDAV URL must use https:// (or http://localhost for local servers)".into(),
        ));
    }
    Ok(parsed.to_string())
}

/// Configure CalDAV URL, username, and optional app-specific password for an account.
pub fn configure_caldav(
    ctx: &AppCtx,
    account_id: &str,
    url: &str,
    username: &str,
    password: Option<&str>,
) -> Result<CaldavConfig> {
    let normalized_url = validate_caldav_url(url)?;
    let normalized_user = username.trim().to_string();
    if normalized_user.is_empty() {
        return Err(MailFfiError::InvalidRequest(
            "CalDAV username is required".into(),
        ));
    }
    ctx.with_db(|conn| {
        let exists: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM accounts WHERE id = ?1)",
                [account_id],
                |row| row.get::<_, i64>(0),
            )
            .unwrap_or(0)
            != 0;
        if !exists {
            return Err(MailFfiError::AccountNotFound(account_id.to_string()));
        }
        conn.execute(
            "UPDATE accounts SET caldav_url = ?1, caldav_username = ?2, updated_at = datetime('now') WHERE id = ?3",
            params![&normalized_url, &normalized_user, account_id],
        )?;
        if let Some(pwd) = password.filter(|p| !p.is_empty()) {
            store_encrypted_credential(
                conn,
                &ctx.credential_key,
                account_id,
                CALDAV_PASSWORD_CREDENTIAL,
                pwd,
            )?;
        }
        let has_password = get_encrypted_credential(
            conn,
            &ctx.credential_key,
            account_id,
            CALDAV_PASSWORD_CREDENTIAL,
        )?
        .is_some()
            || get_encrypted_credential(conn, &ctx.credential_key, account_id, "password")?
                .is_some();
        Ok(CaldavConfig {
            account_id: account_id.to_string(),
            url: normalized_url,
            username: normalized_user,
            has_password,
        })
    })
}

fn resolve_caldav_auth(ctx: &AppCtx, account_id: &str) -> Result<CaldavAuth> {
    ctx.with_db(|conn| {
        let (email, username, imap_host, caldav_url, caldav_username, plain_pwd): (
            String,
            String,
            String,
            Option<String>,
            Option<String>,
            Option<String>,
        ) = conn
            .query_row(
                "SELECT email, username, imap_host, caldav_url, caldav_username, password
                 FROM accounts WHERE id = ?1",
                [account_id],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                    ))
                },
            )
            .map_err(|_| MailFfiError::AccountNotFound(account_id.to_string()))?;

        let base_url = caldav_url
            .filter(|u| !u.trim().is_empty())
            .or_else(|| default_caldav_url_for_host(&imap_host).map(str::to_string))
            .ok_or_else(|| {
                MailFfiError::InvalidRequest("CalDAV URL is not configured for this account".into())
            })?;

        let effective_user = caldav_username
            .filter(|u| !u.trim().is_empty())
            .unwrap_or_else(|| {
                if !username.trim().is_empty() {
                    username
                } else {
                    email
                }
            });

        let password = get_encrypted_credential(
            conn,
            &ctx.credential_key,
            account_id,
            CALDAV_PASSWORD_CREDENTIAL,
        )?
        .or_else(|| plain_pwd.filter(|p| !p.is_empty()))
        .or_else(|| {
            get_encrypted_credential(conn, &ctx.credential_key, account_id, "password")
                .ok()
                .flatten()
        })
        .ok_or_else(|| MailFfiError::MissingCredentials(account_id.to_string()))?;

        Ok(CaldavAuth {
            base_url,
            username: effective_user,
            password,
        })
    })
}

fn xml_unescape(raw: &str) -> String {
    let trimmed = raw.trim();
    let body = trimmed
        .strip_prefix("<![CDATA[")
        .and_then(|s| s.strip_suffix("]]>"))
        .unwrap_or(trimmed);
    body.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

fn compile_tag_regex(local_name: &str) -> Option<Regex> {
    let pattern = format!(
        r"(?is)<(?:[a-z0-9_-]+:)?{}\b[^>]*>(.*?)</(?:[a-z0-9_-]+:)?{}>",
        regex::escape(local_name),
        regex::escape(local_name)
    );
    Regex::new(&pattern).ok()
}

fn compile_elem_regex(local_name: &str) -> Option<Regex> {
    let pattern = format!(r"(?is)<(?:[a-z0-9_-]+:)?{}\b", regex::escape(local_name));
    Regex::new(&pattern).ok()
}

/// Precompiled `LazyLock<Regex>` instances for every hot CalDAV XML tag, eliminating
/// per-event `Regex::new()` recompilation storms.
static RE_TAG_RESPONSE: LazyLock<Regex> =
    LazyLock::new(|| compile_tag_regex("response").expect("valid response regex"));
static RE_TAG_HREF: LazyLock<Regex> =
    LazyLock::new(|| compile_tag_regex("href").expect("valid href regex"));
static RE_TAG_GETETAG: LazyLock<Regex> =
    LazyLock::new(|| compile_tag_regex("getetag").expect("valid getetag regex"));
static RE_TAG_CALENDAR_DATA: LazyLock<Regex> =
    LazyLock::new(|| compile_tag_regex("calendar-data").expect("valid calendar-data regex"));
static RE_TAG_DISPLAYNAME: LazyLock<Regex> =
    LazyLock::new(|| compile_tag_regex("displayname").expect("valid displayname regex"));
static RE_TAG_GETCTAG: LazyLock<Regex> =
    LazyLock::new(|| compile_tag_regex("getctag").expect("valid getctag regex"));
static RE_TAG_RESOURCETYPE: LazyLock<Regex> =
    LazyLock::new(|| compile_tag_regex("resourcetype").expect("valid resourcetype regex"));
static RE_TAG_CALENDAR_COLOR: LazyLock<Regex> =
    LazyLock::new(|| compile_tag_regex("calendar-color").expect("valid calendar-color regex"));
static RE_TAG_PRINCIPAL: LazyLock<Regex> =
    LazyLock::new(|| compile_tag_regex("current-user-principal").expect("valid principal regex"));
static RE_TAG_HOME_SET: LazyLock<Regex> =
    LazyLock::new(|| compile_tag_regex("calendar-home-set").expect("valid home-set regex"));
static RE_TAG_SUPPORTED_COMP: LazyLock<Regex> = LazyLock::new(|| {
    compile_tag_regex("supported-calendar-component-set").expect("valid supported-comp regex")
});
static RE_ELEM_CALENDAR: LazyLock<Regex> =
    LazyLock::new(|| compile_elem_regex("calendar").expect("valid calendar elem regex"));

static DYNAMIC_TAG_REGEXES: LazyLock<Mutex<HashMap<String, Regex>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static DYNAMIC_ELEM_REGEXES: LazyLock<Mutex<HashMap<String, Regex>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn with_tag_regex<R>(local_name: &str, f: impl FnOnce(&Regex) -> R) -> Option<R> {
    let static_re = match local_name {
        "response" => Some(&*RE_TAG_RESPONSE),
        "href" => Some(&*RE_TAG_HREF),
        "getetag" => Some(&*RE_TAG_GETETAG),
        "calendar-data" => Some(&*RE_TAG_CALENDAR_DATA),
        "displayname" => Some(&*RE_TAG_DISPLAYNAME),
        "getctag" => Some(&*RE_TAG_GETCTAG),
        "resourcetype" => Some(&*RE_TAG_RESOURCETYPE),
        "calendar-color" => Some(&*RE_TAG_CALENDAR_COLOR),
        "current-user-principal" => Some(&*RE_TAG_PRINCIPAL),
        "calendar-home-set" => Some(&*RE_TAG_HOME_SET),
        "supported-calendar-component-set" => Some(&*RE_TAG_SUPPORTED_COMP),
        _ => None,
    };
    if let Some(re) = static_re {
        return Some(f(re));
    }
    let mut cache = DYNAMIC_TAG_REGEXES
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some(re) = cache.get(local_name) {
        return Some(f(re));
    }
    let re = compile_tag_regex(local_name)?;
    let out = f(&re);
    cache.insert(local_name.to_string(), re);
    Some(out)
}

fn xml_node_text(node: roxmltree::Node<'_, '_>) -> String {
    let mut out = String::new();
    for child in node.children() {
        if child.is_text() {
            if let Some(t) = child.text() {
                out.push_str(t);
            }
        }
    }
    out.trim().to_string()
}

/// Extract inner text of the first XML element matching local tag name (ignoring namespace prefixes).
pub(crate) fn extract_xml_tag(xml: &str, local_name: &str) -> Option<String> {
    with_tag_regex(local_name, |re| {
        let caps = re.captures(xml)?;
        Some(xml_unescape(caps.get(1)?.as_str()))
    })
    .flatten()
}

/// Extract all `<response>...</response>` blocks (any namespace prefix).
pub(crate) fn extract_xml_blocks(xml: &str, local_name: &str) -> Vec<String> {
    with_tag_regex(local_name, |re| {
        re.captures_iter(xml)
            .filter_map(|caps| caps.get(1).map(|m| m.as_str().to_string()))
            .collect()
    })
    .unwrap_or_default()
}

fn has_xml_element(xml: &str, local_name: &str) -> bool {
    if local_name == "calendar" {
        return RE_ELEM_CALENDAR.is_match(xml);
    }
    let mut cache = DYNAMIC_ELEM_REGEXES
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some(re) = cache.get(local_name) {
        return re.is_match(xml);
    }
    let Some(re) = compile_elem_regex(local_name) else {
        return false;
    };
    let matched = re.is_match(xml);
    cache.insert(local_name.to_string(), re);
    matched
}

/// Single-pass `roxmltree` extractor for CalDAV multistatus `REPORT` responses, returning
/// `(href, optional_etag, calendar_data)` tuples with automatic fallback to the cached regex
/// path if a server emits malformed XML.
pub(crate) fn parse_caldav_report_xml(xml: &str) -> Vec<(String, Option<String>, String)> {
    if let Ok(doc) = roxmltree::Document::parse(xml) {
        let mut items = Vec::new();
        for node in doc
            .descendants()
            .filter(|n| n.is_element() && n.tag_name().name().eq_ignore_ascii_case("response"))
        {
            let mut href: Option<String> = None;
            let mut etag: Option<String> = None;
            let mut ics: Option<String> = None;
            for desc in node.descendants().filter(|n| n.is_element()) {
                let name = desc.tag_name().name();
                if href.is_none() && name.eq_ignore_ascii_case("href") {
                    let t = xml_node_text(desc);
                    if !t.is_empty() {
                        href = Some(t);
                    }
                } else if etag.is_none() && name.eq_ignore_ascii_case("getetag") {
                    let t = xml_node_text(desc);
                    if !t.is_empty() {
                        etag = Some(t);
                    }
                } else if ics.is_none() && name.eq_ignore_ascii_case("calendar-data") {
                    let t = xml_node_text(desc);
                    if !t.is_empty() {
                        ics = Some(t);
                    }
                }
            }
            if let (Some(h), Some(data)) = (href, ics) {
                items.push((h, etag, data));
            }
        }
        return items;
    }

    // Fallback for malformed XML using cached LazyLock regexes (still zero regex recompiles).
    let mut items = Vec::new();
    for block in extract_xml_blocks(xml, "response") {
        let (Some(href), Some(ics)) = (
            extract_xml_tag(&block, "href"),
            extract_xml_tag(&block, "calendar-data"),
        ) else {
            continue;
        };
        let etag = extract_xml_tag(&block, "getetag").filter(|s| !s.trim().is_empty());
        items.push((href, etag, ics));
    }
    items
}

/// Thin compatibility adapter returning `(href, calendar_data, optional_etag)` tuples.
#[cfg(test)]
pub(crate) fn parse_caldav_report_responses(xml: &str) -> Vec<(String, String, Option<String>)> {
    parse_caldav_report_xml(xml)
        .into_iter()
        .map(|(href, etag, ics)| (href, ics, etag))
        .collect()
}

fn resolve_href(base: &str, href: &str) -> Result<String> {
    reqwest::Url::parse(base)
        .and_then(|u| u.join(href.trim()))
        .map(String::from)
        .map_err(|e| {
            MailFfiError::Core(ferryx_mail_core::error::AppError::Network(format!(
                "Invalid CalDAV href '{href}': {e}"
            )))
        })
}

async fn send_dav(
    client: &reqwest::Client,
    auth: &CaldavAuth,
    method: &str,
    url: &str,
    depth: Option<&str>,
    body: Option<(&str, String)>,
    extra_headers: &[(&str, &str)],
) -> Result<(u16, Option<String>, String)> {
    let m = reqwest::Method::from_bytes(method.as_bytes())
        .map_err(|e| MailFfiError::Internal(format!("invalid DAV method {method}: {e}")))?;
    let mut req = client
        .request(m, url)
        .header("Authorization", auth.basic_header());
    if let Some(d) = depth {
        req = req.header("Depth", d);
    }
    for (k, v) in extra_headers {
        req = req.header(*k, *v);
    }
    if let Some((ct, payload)) = body {
        req = req.header("Content-Type", ct).body(payload);
    }
    let resp = req.send().await.map_err(|e| {
        MailFfiError::Core(ferryx_mail_core::error::AppError::Network(e.to_string()))
    })?;
    let status = resp.status().as_u16();
    let etag = resp
        .headers()
        .get("etag")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().to_string());
    let text = resp.text().await.unwrap_or_default();
    if status == 401 || status == 403 {
        return Err(MailFfiError::Core(ferryx_mail_core::error::AppError::Auth(
            format!("CalDAV authentication failed (HTTP {status}). Check your username or app-specific password."),
        )));
    }
    if !(200..300).contains(&status) {
        return Err(MailFfiError::Core(
            ferryx_mail_core::error::AppError::Network(format!(
                "CalDAV {method} {url} failed with HTTP {status}"
            )),
        ));
    }
    Ok((status, etag, text))
}

#[derive(Debug, Clone)]
struct DiscoveredCaldavCollection {
    url: String,
    name: String,
    color: Option<String>,
    ctag: Option<String>,
}

async fn discover_collections(
    client: &reqwest::Client,
    auth: &CaldavAuth,
) -> Result<Vec<DiscoveredCaldavCollection>> {
    // 1. current-user-principal
    let (_, _, p_xml) = send_dav(
        client,
        auth,
        "PROPFIND",
        &auth.base_url,
        Some("0"),
        Some(("application/xml; charset=utf-8", PRINCIPAL_BODY.to_string())),
        &[],
    )
    .await?;
    let principal_url = extract_xml_tag(&p_xml, "current-user-principal")
        .and_then(|block| extract_xml_tag(&block, "href"))
        .map(|href| resolve_href(&auth.base_url, &href))
        .transpose()?
        .unwrap_or_else(|| auth.base_url.clone());

    // 2. calendar-home-set
    let (_, _, h_xml) = send_dav(
        client,
        auth,
        "PROPFIND",
        &principal_url,
        Some("0"),
        Some(("application/xml; charset=utf-8", HOME_BODY.to_string())),
        &[],
    )
    .await?;
    let home_url = extract_xml_tag(&h_xml, "calendar-home-set")
        .and_then(|block| extract_xml_tag(&block, "href"))
        .map(|href| resolve_href(&principal_url, &href))
        .transpose()?
        .unwrap_or_else(|| principal_url.clone());

    // 3. list collections
    let (_, _, list_xml) = send_dav(
        client,
        auth,
        "PROPFIND",
        &home_url,
        Some("1"),
        Some(("application/xml; charset=utf-8", CALENDARS_BODY.to_string())),
        &[],
    )
    .await?;

    let mut collections = Vec::new();
    for block in extract_xml_blocks(&list_xml, "response") {
        let Some(href) = extract_xml_tag(&block, "href") else {
            continue;
        };
        let is_cal = extract_xml_tag(&block, "resourcetype")
            .is_some_and(|rt| has_xml_element(&rt, "calendar"));
        if !is_cal {
            continue;
        }
        if let Some(comp_set) = extract_xml_tag(&block, "supported-calendar-component-set") {
            if !comp_set.trim().is_empty() && !comp_set.to_ascii_uppercase().contains("VEVENT") {
                continue;
            }
        }
        let col_url = resolve_href(&home_url, &href)?;
        let name = extract_xml_tag(&block, "displayname")
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "Calendar".to_string());
        let color = extract_xml_tag(&block, "calendar-color")
            .map(|c| {
                let c = c.trim();
                // Apple CalDAV returns #RRGGBBAA; trim alpha for standard CSS hex
                if c.starts_with('#') && c.len() == 9 {
                    c[..7].to_string()
                } else {
                    c.to_string()
                }
            })
            .filter(|s| !s.is_empty());
        let ctag = extract_xml_tag(&block, "getctag").filter(|s| !s.trim().is_empty());
        collections.push(DiscoveredCaldavCollection {
            url: col_url,
            name,
            color,
            ctag,
        });
    }
    Ok(collections)
}

#[derive(Debug, Clone)]
pub(crate) struct ParsedIcsEvent {
    pub uid: String,
    pub summary: String,
    pub description: Option<String>,
    pub dtstart: String,
    pub dtend: Option<String>,
    pub location: Option<String>,
    pub organizer: Option<String>,
    pub rrule: Option<String>,
    pub all_day: bool,
    pub status: String,
}

fn unfold_ics(raw: &str) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    for line in raw.replace("\r\n", "\n").lines() {
        if (line.starts_with(' ') || line.starts_with('\t')) && !lines.is_empty() {
            if let Some(last) = lines.last_mut() {
                last.push_str(&line[1..]);
            }
        } else {
            lines.push(line.to_string());
        }
    }
    lines
}

fn unescape_ics_text(val: &str) -> String {
    val.replace("\\n", "\n")
        .replace("\\N", "\n")
        .replace("\\,", ",")
        .replace("\\;", ";")
        .replace("\\\\", "\\")
}

fn parse_ics_datetime(params_str: &str, value: &str) -> (String, bool) {
    let val = value.trim();
    let is_date = params_str.to_ascii_uppercase().contains("VALUE=DATE")
        || (val.len() == 8 && val.chars().all(|c| c.is_ascii_digit()));
    if is_date && val.len() >= 8 {
        return (
            format!("{}-{}-{}", &val[0..4], &val[4..6], &val[6..8]),
            true,
        );
    }
    if val.len() >= 15 && val.as_bytes()[8] == b'T' {
        let iso = format!(
            "{}-{}-{}T{}:{}:{}{}",
            &val[0..4],
            &val[4..6],
            &val[6..8],
            &val[9..11],
            &val[11..13],
            &val[13..15],
            if val.ends_with('Z') { "Z" } else { "" }
        );
        return (iso, false);
    }
    (val.to_string(), is_date)
}

/// Parse the primary `VEVENT` out of a CalDAV `VCALENDAR` payload.
pub(crate) fn parse_caldav_vevent(ics: &str) -> Option<ParsedIcsEvent> {
    let mut in_vevent = false;
    let mut uid = None;
    let mut summary = None;
    let mut description = None;
    let mut dtstart = None;
    let mut dtend = None;
    let mut location = None;
    let mut organizer = None;
    let mut rrule = None;
    let mut all_day = false;
    let mut status = "confirmed".to_string();

    for line in unfold_ics(ics) {
        let upper = line.trim().to_ascii_uppercase();
        if upper == "BEGIN:VEVENT" {
            in_vevent = true;
            continue;
        }
        if upper == "END:VEVENT" {
            if in_vevent {
                break;
            }
            continue;
        }
        if !in_vevent {
            continue;
        }
        let Some((lhs, rhs)) = line.split_once(':') else {
            continue;
        };
        let mut parts = lhs.split(';');
        let prop = parts.next().unwrap_or("").trim().to_ascii_uppercase();
        let param_rest = lhs;
        match prop.as_str() {
            "UID" => uid = Some(rhs.trim().to_string()),
            "SUMMARY" => summary = Some(unescape_ics_text(rhs.trim())),
            "DESCRIPTION" => description = Some(unescape_ics_text(rhs.trim())),
            "LOCATION" => location = Some(unescape_ics_text(rhs.trim())),
            "ORGANIZER" => {
                let addr = rhs
                    .trim()
                    .strip_prefix("mailto:")
                    .or_else(|| rhs.trim().strip_prefix("MAILTO:"))
                    .unwrap_or(rhs.trim());
                organizer = Some(addr.to_string());
            }
            "RRULE" => rrule = Some(rhs.trim().to_string()),
            "STATUS" => status = rhs.trim().to_ascii_lowercase(),
            "DTSTART" => {
                let (dt, is_all_day) = parse_ics_datetime(param_rest, rhs);
                dtstart = Some(dt);
                all_day = is_all_day;
            }
            "DTEND" => {
                let (dt, _) = parse_ics_datetime(param_rest, rhs);
                dtend = Some(dt);
            }
            _ => {}
        }
    }

    let dtstart = dtstart?;
    Some(ParsedIcsEvent {
        uid: uid.unwrap_or_else(|| Uuid::new_v4().to_string()),
        summary: summary.unwrap_or_else(|| "(No Title)".to_string()),
        description: description.filter(|s| !s.is_empty()),
        dtstart,
        dtend,
        location: location.filter(|s| !s.is_empty()),
        organizer,
        rrule,
        all_day,
        status,
    })
}

fn escape_ics_field(raw: &str) -> String {
    raw.replace('\\', "\\\\")
        .replace(';', "\\;")
        .replace(',', "\\,")
        .replace("\r\n", "\\n")
        .replace('\n', "\\n")
}

fn format_dt_for_ics(raw: &str, all_day: bool) -> String {
    if all_day {
        let digits: String = raw.chars().filter(|c| c.is_ascii_digit()).take(8).collect();
        return format!(";VALUE=DATE:{digits}");
    }
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(raw.trim()) {
        return format!(":{}", dt.with_timezone(&Utc).format("%Y%m%dT%H%M%SZ"));
    }
    let compact: String = raw
        .trim()
        .replace(['-', ':'], "")
        .split('.')
        .next()
        .unwrap_or("")
        .to_string();
    format!(":{compact}")
}

pub(crate) fn render_caldav_ics(
    uid: &str,
    summary: &str,
    description: Option<&str>,
    dtstart: &str,
    dtend: Option<&str>,
    location: Option<&str>,
    all_day: bool,
) -> String {
    let stamp = Utc::now().format("%Y%m%dT%H%M%SZ");
    let mut ics = String::from(
        "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//Ferryx Mail//CalDAV//EN\r\nBEGIN:VEVENT\r\n",
    );
    ics.push_str(&format!("UID:{uid}\r\n"));
    ics.push_str(&format!("DTSTAMP:{stamp}\r\n"));
    ics.push_str(&format!(
        "DTSTART{}\r\n",
        format_dt_for_ics(dtstart, all_day)
    ));
    if let Some(end) = dtend.filter(|s| !s.trim().is_empty()) {
        ics.push_str(&format!("DTEND{}\r\n", format_dt_for_ics(end, all_day)));
    }
    ics.push_str(&format!("SUMMARY:{}\r\n", escape_ics_field(summary)));
    if let Some(desc) = description.filter(|s| !s.is_empty()) {
        ics.push_str(&format!("DESCRIPTION:{}\r\n", escape_ics_field(desc)));
    }
    if let Some(loc) = location.filter(|s| !s.is_empty()) {
        ics.push_str(&format!("LOCATION:{}\r\n", escape_ics_field(loc)));
    }
    ics.push_str("END:VEVENT\r\nEND:VCALENDAR\r\n");
    ics
}

pub async fn sync_caldav_calendar(
    ctx: &AppCtx,
    account_id: &str,
) -> Result<GoogleCalendarSyncResult> {
    let auth = resolve_caldav_auth(ctx, account_id)?;
    let client = shared_calendar_http_client()?;

    let collections = discover_collections(&client, &auth).await?;
    let now = Utc::now();
    let report_body = format!(
        r#"<?xml version="1.0" encoding="utf-8"?>
<c:calendar-query xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav">
  <d:prop><d:getetag/><c:calendar-data/></d:prop>
  <c:filter>
    <c:comp-filter name="VCALENDAR">
      <c:comp-filter name="VEVENT">
        <c:time-range start="{}" end="{}"/>
      </c:comp-filter>
    </c:comp-filter>
  </c:filter>
</c:calendar-query>"#,
        (now - Duration::days(90)).format("%Y%m%dT%H%M%SZ"),
        (now + Duration::days(365)).format("%Y%m%dT%H%M%SZ")
    );

    let mut calendars_synced = 0u32;
    let mut events_upserted = 0u32;
    let mut events_deleted = 0u32;
    let mut to_fetch: Vec<DiscoveredCaldavCollection> = Vec::new();

    for (idx, col) in collections.into_iter().enumerate() {
        let is_primary = idx == 0;
        let prev_ctag: Option<String> = ctx.with_db(|conn| {
            conn.execute(
                "INSERT INTO google_calendars
                 (id, account_id, calendar_id, summary, background_color, foreground_color,
                  is_primary, access_role, visible, provider, collection_url, ctag, can_edit, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, '#ffffff', ?6, 'owner', 1, 'caldav', ?7, ?8, 1, ?9)
                 ON CONFLICT(account_id, calendar_id) DO UPDATE SET
                     summary = excluded.summary,
                     background_color = COALESCE(excluded.background_color, google_calendars.background_color),
                     provider = 'caldav',
                     collection_url = excluded.collection_url,
                     ctag = excluded.ctag,
                     updated_at = excluded.updated_at",
                params![
                    Uuid::new_v4().to_string(),
                    account_id,
                    &col.url,
                    &col.name,
                    col.color.as_deref().unwrap_or("#6366f1"),
                    is_primary as i64,
                    &col.url,
                    &col.ctag,
                    Utc::now().to_rfc3339(),
                ],
            )?;
            let prev: Option<String> = conn
                .query_row(
                    "SELECT ctag FROM calendar_sync_state WHERE account_id = ?1 AND calendar_id = ?2",
                    params![account_id, &col.url],
                    |row| row.get(0),
                )
                .optional()?
                .flatten();
            Ok(prev)
        })?;

        // Fast-skip REPORT when the collection's CTag has not changed.
        if let (Some(prev), Some(curr)) = (prev_ctag.as_deref(), col.ctag.as_deref()) {
            if !curr.is_empty() && prev == curr {
                calendars_synced += 1;
                continue;
            }
        }
        to_fetch.push(col);
    }

    // Fetch changed CalDAV collections with bounded concurrency, then commit each calendar
    // sequentially to SQLite to avoid write lock contention.
    let mut fetches = stream::iter(to_fetch)
        .map(|col| {
            let client = client.clone();
            let auth = auth.clone();
            let report_body = report_body.clone();
            async move {
                let (_, _, xml) = send_dav(
                    &client,
                    &auth,
                    "REPORT",
                    &col.url,
                    Some("1"),
                    Some(("application/xml; charset=utf-8", report_body)),
                    &[],
                )
                .await?;

                let mut parsed_items: Vec<(String, Option<String>, String, ParsedIcsEvent)> =
                    Vec::new();
                for (href, etag, ics) in parse_caldav_report_xml(&xml) {
                    let full_href = resolve_href(&col.url, &href)?;
                    if let Some(ev) = parse_caldav_vevent(&ics) {
                        parsed_items.push((full_href, etag, ics, ev));
                    }
                }
                Ok::<_, MailFfiError>((col, parsed_items))
            }
        })
        .buffer_unordered(CALDAV_FETCH_CONCURRENCY);

    while let Some(fetched) = fetches.next().await {
        let (col, parsed_items) = fetched?;

        let (up, del) = ctx.with_db(|conn| {
            let tx = conn.unchecked_transaction()?;
            let mut seen_hrefs = std::collections::HashSet::new();
            let mut up = 0u32;
            let now_str = Utc::now().to_rfc3339();
            for (href, etag, raw_ics, ev) in &parsed_items {
                seen_hrefs.insert(href.clone());
                let existing_id: Option<String> = tx
                    .query_row(
                        "SELECT id FROM calendar_events
                         WHERE account_id = ?1 AND source = 'caldav' AND external_id = ?2",
                        params![account_id, href],
                        |row| row.get(0),
                    )
                    .optional()?;
                if let Some(id) = existing_id {
                    tx.execute(
                        "UPDATE calendar_events
                         SET uid = ?1, summary = ?2, description = ?3, dtstart = ?4, dtend = ?5,
                             location = ?6, organizer = ?7, status = ?8, recurrence_rule = ?9,
                             all_day = ?10, google_calendar_id = ?11, etag = ?12, raw_ics = ?13,
                             updated_at = ?14
                         WHERE id = ?15",
                        params![
                            &ev.uid,
                            &ev.summary,
                            &ev.description,
                            &ev.dtstart,
                            &ev.dtend,
                            &ev.location,
                            &ev.organizer,
                            &ev.status,
                            &ev.rrule,
                            ev.all_day as i64,
                            &col.url,
                            etag,
                            raw_ics,
                            &now_str,
                            &id,
                        ],
                    )?;
                } else {
                    tx.execute(
                        "INSERT INTO calendar_events
                         (id, account_id, email_id, uid, summary, description, dtstart, dtend, location, organizer,
                          status, rsvp_status, recurrence_rule, all_day, created_at, updated_at,
                          google_calendar_id, source, external_id, etag, raw_ics)
                         VALUES (?1, ?2, NULL, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, NULL, ?11, ?12, ?13, ?13, ?14, 'caldav', ?15, ?16, ?17)",
                        params![
                            Uuid::new_v4().to_string(),
                            account_id,
                            &ev.uid,
                            &ev.summary,
                            &ev.description,
                            &ev.dtstart,
                            &ev.dtend,
                            &ev.location,
                            &ev.organizer,
                            &ev.status,
                            &ev.rrule,
                            ev.all_day as i64,
                            &now_str,
                            &col.url,
                            href,
                            etag,
                            raw_ics,
                        ],
                    )?;
                }
                up += 1;
            }

            let existing_rows: Vec<(String, String)> = {
                let mut stmt = tx.prepare(
                    "SELECT id, external_id FROM calendar_events
                     WHERE account_id = ?1 AND source = 'caldav' AND google_calendar_id = ?2
                       AND external_id IS NOT NULL",
                )?;
                let rows = stmt
                    .query_map(params![account_id, &col.url], |row| {
                        Ok((row.get(0)?, row.get(1)?))
                    })?
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                rows
            };
            let mut del = 0u32;
            for (row_id, ext_id) in existing_rows {
                if !seen_hrefs.contains(&ext_id) {
                    tx.execute("DELETE FROM calendar_events WHERE id = ?1", [&row_id])?;
                    del += 1;
                }
            }
            tx.execute(
                "INSERT INTO calendar_sync_state (account_id, calendar_id, ctag, last_synced_at, last_error)
                 VALUES (?1, ?2, ?3, ?4, NULL)
                 ON CONFLICT(account_id, calendar_id) DO UPDATE SET
                     ctag = excluded.ctag,
                     last_synced_at = excluded.last_synced_at,
                     last_error = NULL",
                params![account_id, &col.url, &col.ctag, &now_str],
            )?;
            tx.commit()?;
            Ok((up, del))
        })?;
        events_upserted += up;
        events_deleted += del;
        calendars_synced += 1;
    }

    Ok(GoogleCalendarSyncResult {
        calendars_synced,
        events_upserted,
        events_deleted,
        reauthorize_required: false,
    })
}

pub async fn create_caldav_event(
    ctx: &AppCtx,
    account_id: &str,
    collection_url: &str,
    req: &CreateEventRequest,
) -> Result<CaldavUpsertedEvent> {
    let auth = resolve_caldav_auth(ctx, account_id)?;
    let client = shared_calendar_http_client()?;
    let uid = format!("ferryx-{}", Uuid::new_v4());
    let base = if collection_url.ends_with('/') {
        collection_url.to_string()
    } else {
        format!("{collection_url}/")
    };
    let href = resolve_href(&base, &format!("{uid}.ics"))?;
    let ics = render_caldav_ics(
        &uid,
        &req.summary,
        req.description.as_deref(),
        &req.dtstart,
        req.dtend.as_deref(),
        req.location.as_deref(),
        req.all_day,
    );
    let (_, etag, _) = send_dav(
        &client,
        &auth,
        "PUT",
        &href,
        None,
        Some(("text/calendar; charset=utf-8", ics.clone())),
        &[("If-None-Match", "*")],
    )
    .await?;
    Ok(CaldavUpsertedEvent {
        href,
        uid,
        etag,
        raw_ics: ics,
    })
}

pub async fn update_caldav_event(
    ctx: &AppCtx,
    account_id: &str,
    href: &str,
    uid: &str,
    existing_etag: Option<&str>,
    req: &UpdateEventRequest,
) -> Result<CaldavUpsertedEvent> {
    let auth = resolve_caldav_auth(ctx, account_id)?;
    let client = shared_calendar_http_client()?;
    let ics = render_caldav_ics(
        uid,
        &req.summary,
        req.description.as_deref(),
        &req.dtstart,
        req.dtend.as_deref(),
        req.location.as_deref(),
        req.all_day,
    );
    let headers: Vec<(&str, &str)> = match existing_etag.filter(|s| !s.trim().is_empty()) {
        Some(tag) => vec![("If-Match", tag)],
        None => Vec::new(),
    };
    let (_, etag, _) = send_dav(
        &client,
        &auth,
        "PUT",
        href,
        None,
        Some(("text/calendar; charset=utf-8", ics.clone())),
        &headers,
    )
    .await?;
    Ok(CaldavUpsertedEvent {
        href: href.to_string(),
        uid: uid.to_string(),
        etag,
        raw_ics: ics,
    })
}

pub async fn delete_caldav_event(
    ctx: &AppCtx,
    account_id: &str,
    href: &str,
    existing_etag: Option<&str>,
) -> Result<()> {
    let auth = resolve_caldav_auth(ctx, account_id)?;
    let client = shared_calendar_http_client()?;
    let headers: Vec<(&str, &str)> = match existing_etag.filter(|s| !s.trim().is_empty()) {
        Some(tag) => vec![("If-Match", tag)],
        None => Vec::new(),
    };
    match send_dav(&client, &auth, "DELETE", href, None, None, &headers).await {
        Ok(_) => Ok(()),
        Err(MailFfiError::Core(ferryx_mail_core::error::AppError::Network(msg)))
            if msg.contains("HTTP 404") =>
        {
            Ok(())
        }
        Err(err) => Err(err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xml_tag_and_block_extraction_handles_namespaces_and_entities() {
        let xml = r#"
        <D:multistatus xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav" xmlns:CS="http://calendarserver.org/ns/">
          <D:response>
            <D:href>/dav/calendars/user/work/</D:href>
            <D:propstat>
              <D:prop>
                <D:resourcetype><D:collection/><C:calendar/></D:resourcetype>
                <D:displayname>Work &amp; Team</D:displayname>
                <CS:getctag>ctag-42</CS:getctag>
              </D:prop>
            </D:propstat>
          </D:response>
        </D:multistatus>"#;

        let responses = extract_xml_blocks(xml, "response");
        assert_eq!(responses.len(), 1);
        assert_eq!(
            extract_xml_tag(&responses[0], "href").as_deref(),
            Some("/dav/calendars/user/work/")
        );
        assert_eq!(
            extract_xml_tag(&responses[0], "displayname").as_deref(),
            Some("Work & Team")
        );
        assert_eq!(
            extract_xml_tag(&responses[0], "getctag").as_deref(),
            Some("ctag-42")
        );
    }

    #[test]
    fn render_and_parse_caldav_vevent_round_trips() {
        let ics = render_caldav_ics(
            "uid-123",
            "Design Sync, Q4",
            Some("Line 1\nLine 2"),
            "2026-12-15T10:00:00Z",
            Some("2026-12-15T11:00:00Z"),
            Some("Room A; 2F"),
            false,
        );
        let parsed = parse_caldav_vevent(&ics).expect("valid VEVENT");
        assert_eq!(parsed.uid, "uid-123");
        assert_eq!(parsed.summary, "Design Sync, Q4");
        assert_eq!(parsed.description.as_deref(), Some("Line 1\nLine 2"));
        assert_eq!(parsed.location.as_deref(), Some("Room A; 2F"));
        assert_eq!(parsed.dtstart, "2026-12-15T10:00:00Z");
        assert_eq!(parsed.dtend.as_deref(), Some("2026-12-15T11:00:00Z"));
        assert!(!parsed.all_day);
    }

    #[test]
    fn parse_caldav_report_responses_handles_cdata_entities_and_malformed_xml_fallback() {
        let valid_xml = r#"<?xml version="1.0" encoding="utf-8"?>
        <D:multistatus xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav">
          <D:response>
            <D:href>/dav/e1.ics</D:href>
            <D:propstat>
              <D:prop>
                <D:getetag>"etag-1"</D:getetag>
                <C:calendar-data><![CDATA[BEGIN:VCALENDAR
BEGIN:VEVENT
UID:e1
SUMMARY:Team & Sync
DTSTART:20261230T100000Z
END:VEVENT
END:VCALENDAR]]></C:calendar-data>
              </D:prop>
            </D:propstat>
          </D:response>
          <D:response>
            <D:href>/dav/e2.ics</D:href>
            <D:propstat>
              <D:prop>
                <D:getetag>   </D:getetag>
                <C:calendar-data>BEGIN:VCALENDAR
BEGIN:VEVENT
UID:e2
SUMMARY:A &amp; B
DTSTART:20261230T110000Z
END:VEVENT
END:VCALENDAR</C:calendar-data>
              </D:prop>
            </D:propstat>
          </D:response>
        </D:multistatus>"#;

        let parsed = parse_caldav_report_responses(valid_xml);
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].0, "/dav/e1.ics");
        assert!(parsed[0].1.contains("SUMMARY:Team & Sync"));
        assert_eq!(parsed[0].2.as_deref(), Some("\"etag-1\""));
        assert_eq!(parsed[1].0, "/dav/e2.ics");
        assert!(parsed[1].1.contains("SUMMARY:A & B"));
        assert_eq!(parsed[1].2, None);

        // Malformed XML (undeclared namespace prefix) must cleanly fall back to cached regex path.
        let malformed_xml = r#"<D:multistatus>
          <D:response>
            <D:href>/dav/fallback.ics</D:href>
            <D:getetag>"fb-1"</D:getetag>
            <C:calendar-data>BEGIN:VCALENDAR
BEGIN:VEVENT
UID:fb
SUMMARY:Fallback &amp; OK
DTSTART:20261230T120000Z
END:VEVENT
END:VCALENDAR</C:calendar-data>
          </D:response>
        </D:multistatus>"#;
        let fallback = parse_caldav_report_responses(malformed_xml);
        assert_eq!(fallback.len(), 1);
        assert_eq!(fallback[0].0, "/dav/fallback.ics");
        assert!(fallback[0].1.contains("SUMMARY:Fallback & OK"));
        assert_eq!(fallback[0].2.as_deref(), Some("\"fb-1\""));
    }

    #[test]
    fn parse_caldav_report_xml_handles_valid_and_malformed_responses() {
        let valid_xml = r#"<?xml version="1.0" encoding="utf-8"?>
        <D:multistatus xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav">
          <D:response>
            <D:href>/dav/cal/ev1.ics</D:href>
            <D:propstat><D:prop>
              <D:getetag>"etag-1"</D:getetag>
              <C:calendar-data>BEGIN:VCALENDAR&#13;&#10;BEGIN:VEVENT&#13;&#10;UID:u1&#13;&#10;SUMMARY:A &amp; B&#13;&#10;DTSTART:20261215T100000Z&#13;&#10;END:VEVENT&#13;&#10;END:VCALENDAR</C:calendar-data>
            </D:prop></D:propstat>
          </D:response>
          <D:response>
            <D:href>/dav/cal/ev2.ics</D:href>
            <D:propstat><D:prop>
              <C:calendar-data><![CDATA[BEGIN:VCALENDAR
BEGIN:VEVENT
UID:u2
SUMMARY:Second
DTSTART:20261216T100000Z
END:VEVENT
END:VCALENDAR]]></C:calendar-data>
            </D:prop></D:propstat>
          </D:response>
        </D:multistatus>"#;

        let parsed = parse_caldav_report_xml(valid_xml);
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].0, "/dav/cal/ev1.ics");
        assert_eq!(parsed[0].1.as_deref(), Some("\"etag-1\""));
        assert!(parsed[0].2.contains("SUMMARY:A & B"));
        assert_eq!(parsed[1].0, "/dav/cal/ev2.ics");
        assert_eq!(parsed[1].1, None);
        assert!(parsed[1].2.contains("UID:u2"));

        // Malformed XML (unclosed outer tag + undeclared prefix) triggers regex fallback cleanly.
        let malformed = r#"<D:multistatus><D:response><D:href>/dav/cal/bad.ics</D:href><D:getetag>"e3"</D:getetag><C:calendar-data>BEGIN:VCALENDAR
BEGIN:VEVENT
UID:u3
SUMMARY:Fallback &amp; OK
DTSTART:20261217T100000Z
END:VEVENT
END:VCALENDAR</C:calendar-data></D:response>"#;
        let fallback = parse_caldav_report_xml(malformed);
        assert_eq!(fallback.len(), 1);
        assert_eq!(fallback[0].0, "/dav/cal/bad.ics");
        assert_eq!(fallback[0].1.as_deref(), Some("\"e3\""));
        assert!(fallback[0].2.contains("SUMMARY:Fallback & OK"));
    }

    #[test]
    #[ignore = "10WH benchmark"]
    fn bench_10wh_caldav_report_parse_5000_events() {
        let mut xml = String::from(
            r#"<?xml version="1.0" encoding="utf-8"?><D:multistatus xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav">"#,
        );
        for i in 0..5_000 {
            xml.push_str(&format!(
                r#"<D:response><D:href>/dav/cal/ev-{i}.ics</D:href><D:propstat><D:prop><D:getetag>"etag-{i}"</D:getetag><C:calendar-data>BEGIN:VCALENDAR
VERSION:2.0
BEGIN:VEVENT
UID:ev-{i}
DTSTART:20261230T100000Z
DTEND:20261230T110000Z
SUMMARY:Event {i} &amp; Review
END:VEVENT
END:VCALENDAR</C:calendar-data></D:prop></D:propstat></D:response>"#
            ));
        }
        xml.push_str("</D:multistatus>");

        let t0 = std::time::Instant::now();
        let items = parse_caldav_report_responses(&xml);
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(items.len(), 5_000);
        println!(
            "10WH_BENCH caldav_report_parse_5000 items={} bytes={} elapsed_ms={elapsed_ms:.2}",
            items.len(),
            xml.len()
        );
    }

    #[test]
    #[ignore = "10WH benchmark"]
    fn bench_caldav_report_xml_2000_events() {
        use std::fmt::Write as _;
        use std::time::Instant;

        let mut xml = String::from(
            r#"<?xml version="1.0" encoding="utf-8"?><D:multistatus xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav">"#,
        );
        for i in 0..2_000u32 {
            let _ = write!(
                xml,
                "<D:response><D:href>/dav/cal/ev-{i}.ics</D:href><D:propstat><D:prop><D:getetag>\"et-{i}\"</D:getetag><C:calendar-data>BEGIN:VCALENDAR\nBEGIN:VEVENT\nUID:u-{i}\nSUMMARY:Event {i}\nDTSTART:20261215T100000Z\nEND:VEVENT\nEND:VCALENDAR</C:calendar-data></D:prop></D:propstat></D:response>"
            );
        }
        xml.push_str("</D:multistatus>");

        let t = Instant::now();
        let items = parse_caldav_report_xml(&xml);
        let ms = t.elapsed().as_secs_f64() * 1_000.0;
        assert_eq!(items.len(), 2_000);
        println!(
            "10WH_BENCH caldav_report_parse_2000 fast_ms={ms:.3} items={} xml_bytes={}",
            items.len(),
            xml.len()
        );
    }
}
