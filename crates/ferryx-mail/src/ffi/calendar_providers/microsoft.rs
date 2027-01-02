// Copyright 2026 Maho Browser. All rights reserved.

//! Microsoft 365 / Outlook Calendar sync & CRUD over Microsoft Graph v1.0.

use chrono::{Duration, Utc};
use rusqlite::{params, OptionalExtension};
use serde::Deserialize;
use uuid::Uuid;

use crate::account::{resolve_microsoft_graph_token_pooled, CALENDAR_REAUTH_REQUIRED};
use crate::error::{MailFfiError, Result};
use crate::ffi::calendar_api::{CreateEventRequest, GoogleCalendarSyncResult, UpdateEventRequest};
use crate::state::AppCtx;

const GRAPH_API: &str = "https://graph.microsoft.com/v1.0";
const MAX_PAGES: usize = 20;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GraphCalendarList {
    #[serde(default)]
    value: Vec<GraphCalendar>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GraphCalendar {
    id: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    hex_color: Option<String>,
    #[serde(default)]
    is_default_calendar: Option<bool>,
    #[serde(default)]
    can_edit: Option<bool>,
}

#[derive(Debug, Deserialize)]
struct GraphEventPage {
    #[serde(default)]
    value: Vec<GraphEvent>,
    #[serde(default, rename = "@odata.nextLink")]
    next_link: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GraphEvent {
    pub id: String,
    #[serde(default)]
    pub i_cal_u_id: Option<String>,
    #[serde(default)]
    pub subject: Option<String>,
    #[serde(default)]
    pub body_preview: Option<String>,
    #[serde(default)]
    pub body: Option<GraphItemBody>,
    #[serde(default)]
    pub start: Option<GraphDateTimeZone>,
    #[serde(default)]
    pub end: Option<GraphDateTimeZone>,
    #[serde(default)]
    pub is_all_day: Option<bool>,
    #[serde(default)]
    pub is_cancelled: Option<bool>,
    #[serde(default)]
    pub location: Option<GraphLocation>,
    #[serde(default)]
    pub organizer: Option<GraphRecipient>,
    #[serde(default)]
    pub attendees: Option<Vec<GraphAttendee>>,
    #[serde(default)]
    pub response_status: Option<GraphResponseStatus>,
    #[serde(default)]
    pub online_meeting_url: Option<String>,
    #[serde(default)]
    pub online_meeting: Option<GraphOnlineMeeting>,
    #[serde(default)]
    pub series_master_id: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GraphItemBody {
    #[serde(default)]
    pub content: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GraphDateTimeZone {
    pub date_time: String,
    #[serde(default)]
    pub time_zone: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GraphLocation {
    #[serde(default)]
    pub display_name: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GraphRecipient {
    #[serde(default)]
    pub email_address: Option<GraphEmailAddress>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GraphEmailAddress {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub address: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GraphAttendee {
    #[serde(default)]
    pub email_address: Option<GraphEmailAddress>,
    #[serde(default)]
    pub status: Option<GraphResponseStatus>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GraphResponseStatus {
    #[serde(default)]
    pub response: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GraphOnlineMeeting {
    #[serde(default)]
    pub join_url: Option<String>,
}

fn encode_segment(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for byte in raw.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char);
            }
            _ => out.push_str(&format!("%{:02X}", byte)),
        }
    }
    out
}

fn map_graph_rsvp(response: Option<&str>) -> Option<&'static str> {
    match response.map(|s| s.to_ascii_lowercase()).as_deref() {
        Some("accepted") | Some("organizer") => Some("accepted"),
        Some("declined") => Some("declined"),
        Some("tentativelyaccepted") | Some("tentative") => Some("tentative"),
        Some("notresponded") | Some("none") => Some("needs_action"),
        _ => None,
    }
}

fn normalize_graph_dt(raw: &str, all_day: bool) -> String {
    let trimmed = raw.trim();
    if all_day {
        if trimmed.len() >= 10 {
            return trimmed[..10].to_string();
        }
        return trimmed.to_string();
    }
    if chrono::DateTime::parse_from_rfc3339(trimmed).is_ok() {
        return trimmed.to_string();
    }
    let without_frac = trimmed.split('.').next().unwrap_or(trimmed);
    if chrono::NaiveDateTime::parse_from_str(without_frac, "%Y-%m-%dT%H:%M:%S").is_ok() {
        return format!("{without_frac}Z");
    }
    trimmed.to_string()
}

async fn get_graph_client_and_token(
    ctx: &AppCtx,
    account_id: &str,
) -> Result<(reqwest::Client, String)> {
    let pool = ctx.pool.clone();
    let key = ctx.credential_key;
    let aid = account_id.to_string();
    let token = tokio::task::spawn_blocking(move || {
        resolve_microsoft_graph_token_pooled(&pool, &key, &aid)
    })
    .await
    .map_err(|e| MailFfiError::Internal(format!("ms graph token join: {e}")))??;

    let client = crate::ffi::calendar_api::shared_calendar_http_client()?;
    Ok((client, token))
}

pub fn upsert_microsoft_event(
    tx: &rusqlite::Connection,
    account_id: &str,
    calendar_id: &str,
    ev: &GraphEvent,
) -> Result<String> {
    let all_day = ev.is_all_day.unwrap_or(false);
    let dtstart = ev
        .start
        .as_ref()
        .map(|s| normalize_graph_dt(&s.date_time, all_day))
        .unwrap_or_else(|| Utc::now().to_rfc3339());
    let dtend = ev
        .end
        .as_ref()
        .map(|e| normalize_graph_dt(&e.date_time, all_day));
    let start_tz = ev.start.as_ref().and_then(|s| s.time_zone.clone());
    let end_tz = ev.end.as_ref().and_then(|e| e.time_zone.clone());
    let summary = ev
        .subject
        .clone()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "(No Title)".to_string());
    let description = ev
        .body
        .as_ref()
        .and_then(|b| b.content.clone())
        .filter(|s| !s.trim().is_empty())
        .or_else(|| ev.body_preview.clone());
    let location = ev
        .location
        .as_ref()
        .and_then(|l| l.display_name.clone())
        .filter(|s| !s.trim().is_empty());
    let organizer = ev
        .organizer
        .as_ref()
        .and_then(|o| o.email_address.as_ref())
        .and_then(|e| e.address.clone());
    let rsvp_status = map_graph_rsvp(
        ev.response_status
            .as_ref()
            .and_then(|r| r.response.as_deref()),
    );
    let status = if ev.is_cancelled.unwrap_or(false) {
        "cancelled"
    } else {
        "confirmed"
    };
    let hangout_link = ev
        .online_meeting
        .as_ref()
        .and_then(|m| m.join_url.clone())
        .or_else(|| ev.online_meeting_url.clone())
        .filter(|s| !s.trim().is_empty());
    let attendees_json = ev.attendees.as_ref().map(|atts| {
        let mapped: Vec<serde_json::Value> = atts
            .iter()
            .filter_map(|a| {
                let email = a.email_address.as_ref()?.address.as_deref()?;
                Some(serde_json::json!({
                    "email": email,
                    "display_name": a.email_address.as_ref().and_then(|e| e.name.as_deref()),
                    "response_status": map_graph_rsvp(a.status.as_ref().and_then(|s| s.response.as_deref())).unwrap_or("needs_action"),
                }))
            })
            .collect();
        serde_json::to_string(&mapped).unwrap_or_else(|_| "[]".to_string())
    });
    let uid = ev
        .i_cal_u_id
        .clone()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| ev.id.clone());

    let existing_id: Option<String> = tx
        .query_row(
            "SELECT id FROM calendar_events WHERE account_id = ?1 AND source = 'microsoft' AND external_id = ?2",
            params![account_id, &ev.id],
            |row| row.get(0),
        )
        .optional()?;

    let now = Utc::now().to_rfc3339();
    if let Some(id) = existing_id {
        tx.execute(
            "UPDATE calendar_events
             SET uid = ?1, summary = ?2, description = ?3, dtstart = ?4, dtend = ?5,
                 location = ?6, organizer = ?7, status = ?8, rsvp_status = COALESCE(?9, rsvp_status),
                 all_day = ?10, google_calendar_id = ?11, start_tz = ?12, end_tz = ?13,
                 recurring_event_id = ?14, attendees_json = ?15, hangout_link = ?16, updated_at = ?17
             WHERE id = ?18",
            params![
                uid,
                summary,
                description,
                dtstart,
                dtend,
                location,
                organizer,
                status,
                rsvp_status,
                all_day as i64,
                calendar_id,
                start_tz,
                end_tz,
                ev.series_master_id,
                attendees_json,
                hangout_link,
                now,
                &id,
            ],
        )?;
        Ok(id)
    } else {
        let id = Uuid::new_v4().to_string();
        tx.execute(
            "INSERT INTO calendar_events
             (id, account_id, email_id, uid, summary, description, dtstart, dtend, location, organizer,
              status, rsvp_status, recurrence_rule, all_day, created_at, updated_at,
              google_calendar_id, start_tz, end_tz, recurring_event_id, attendees_json, hangout_link,
              source, external_id)
             VALUES (?1, ?2, NULL, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, NULL, ?12, ?13, ?13, ?14, ?15, ?16, ?17, ?18, ?19, 'microsoft', ?20)",
            params![
                &id,
                account_id,
                uid,
                summary,
                description,
                dtstart,
                dtend,
                location,
                organizer,
                status,
                rsvp_status,
                all_day as i64,
                now,
                calendar_id,
                start_tz,
                end_tz,
                ev.series_master_id,
                attendees_json,
                hangout_link,
                &ev.id,
            ],
        )?;
        Ok(id)
    }
}

pub async fn sync_microsoft_calendar(
    ctx: &AppCtx,
    account_id: &str,
) -> Result<GoogleCalendarSyncResult> {
    let (client, token) = match get_graph_client_and_token(ctx, account_id).await {
        Ok(pair) => pair,
        Err(err) if err.to_string().contains(CALENDAR_REAUTH_REQUIRED) => {
            return Ok(GoogleCalendarSyncResult {
                calendars_synced: 0,
                events_upserted: 0,
                events_deleted: 0,
                reauthorize_required: true,
            });
        }
        Err(err) => return Err(err),
    };

    let cal_resp = client
        .get(format!(
            "{GRAPH_API}/me/calendars?$select=id,name,hexColor,isDefaultCalendar,canEdit"
        ))
        .bearer_auth(&token)
        .header("Accept", "application/json")
        .send()
        .await
        .map_err(|e| {
            MailFfiError::Core(ferryx_mail_core::error::AppError::Network(e.to_string()))
        })?;

    if cal_resp.status().as_u16() == 401 || cal_resp.status().as_u16() == 403 {
        return Ok(GoogleCalendarSyncResult {
            calendars_synced: 0,
            events_upserted: 0,
            events_deleted: 0,
            reauthorize_required: true,
        });
    }
    if !cal_resp.status().is_success() {
        let status = cal_resp.status();
        let body = cal_resp.text().await.unwrap_or_default();
        return Err(MailFfiError::Core(
            ferryx_mail_core::error::AppError::Network(format!(
                "Microsoft Graph calendars HTTP {status}: {body}"
            )),
        ));
    }
    let cal_list: GraphCalendarList = cal_resp.json().await.map_err(|e| {
        MailFfiError::Core(ferryx_mail_core::error::AppError::Network(format!(
            "Microsoft Graph calendars parse: {e}"
        )))
    })?;

    let now = Utc::now();
    let window_start = (now - Duration::days(90)).to_rfc3339();
    let window_end = (now + Duration::days(365)).to_rfc3339();

    let mut total_upserted = 0u32;
    let mut total_deleted = 0u32;
    let mut calendars_synced = 0u32;

    for cal in &cal_list.value {
        let can_edit = cal.can_edit.unwrap_or(true);
        let access_role = if can_edit { "owner" } else { "reader" };
        let summary = cal
            .name
            .clone()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "Calendar".to_string());
        let color = cal
            .hex_color
            .clone()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| Some("#0078d4".to_string()));
        let is_primary = cal.is_default_calendar.unwrap_or(false);

        ctx.with_db(|conn| {
            conn.execute(
                "INSERT INTO google_calendars
                 (id, account_id, calendar_id, summary, background_color, foreground_color,
                  is_primary, access_role, visible, provider, can_edit, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, '#ffffff', ?6, ?7, 1, 'microsoft', ?8, ?9)
                 ON CONFLICT(account_id, calendar_id) DO UPDATE SET
                     summary = excluded.summary,
                     background_color = COALESCE(excluded.background_color, google_calendars.background_color),
                     is_primary = excluded.is_primary,
                     access_role = excluded.access_role,
                     provider = 'microsoft',
                     can_edit = excluded.can_edit,
                     updated_at = excluded.updated_at",
                params![
                    Uuid::new_v4().to_string(),
                    account_id,
                    &cal.id,
                    summary,
                    color,
                    is_primary as i64,
                    access_role,
                    can_edit as i64,
                    Utc::now().to_rfc3339(),
                ],
            )?;
            Ok(())
        })?;
    }

    use futures::stream::{self, StreamExt};
    const MS_CALENDAR_FETCH_CONCURRENCY: usize = 4;

    let mut fetches = stream::iter(cal_list.value.into_iter())
        .map(|cal| {
            let client = client.clone();
            let token = token.clone();
            let window_start = window_start.clone();
            let window_end = window_end.clone();
            async move {
                let mut url = reqwest::Url::parse(&format!(
                    "{GRAPH_API}/me/calendars/{}/calendarView",
                    encode_segment(&cal.id)
                ))
                .map_err(|e| MailFfiError::Internal(format!("graph url: {e}")))?;
                url.query_pairs_mut()
                    .append_pair("startDateTime", &window_start)
                    .append_pair("endDateTime", &window_end)
                    .append_pair("$top", "200");

                let mut next = Some(url.to_string());
                let mut fetched_events = Vec::new();
                for _ in 0..MAX_PAGES {
                    let Some(page_url) = next.take() else {
                        break;
                    };
                    let resp = client
                        .get(&page_url)
                        .bearer_auth(&token)
                        .header("Accept", "application/json")
                        .header("Prefer", "outlook.timezone=\"UTC\"")
                        .send()
                        .await
                        .map_err(|e| {
                            MailFfiError::Core(ferryx_mail_core::error::AppError::Network(
                                e.to_string(),
                            ))
                        })?;
                    if !resp.status().is_success() {
                        let status = resp.status();
                        let body = resp.text().await.unwrap_or_default();
                        return Err(MailFfiError::Core(
                            ferryx_mail_core::error::AppError::Network(format!(
                                "Microsoft Graph calendarView HTTP {status}: {body}"
                            )),
                        ));
                    }
                    let page: GraphEventPage = resp.json().await.map_err(|e| {
                        MailFfiError::Core(ferryx_mail_core::error::AppError::Network(format!(
                            "Microsoft Graph events parse: {e}"
                        )))
                    })?;
                    fetched_events.extend(page.value);
                    next = page.next_link;
                }
                Ok::<_, MailFfiError>((cal, fetched_events))
            }
        })
        .buffer_unordered(MS_CALENDAR_FETCH_CONCURRENCY);

    while let Some(fetched) = fetches.next().await {
        let (cal, fetched_events) = fetched?;

        let (upserted, deleted) = ctx.with_db(|conn| {
            let tx = conn.unchecked_transaction()?;
            let mut seen_ids = std::collections::HashSet::new();
            let mut up = 0u32;
            for ev in &fetched_events {
                if ev.is_cancelled.unwrap_or(false) {
                    continue;
                }
                seen_ids.insert(ev.id.clone());
                upsert_microsoft_event(&tx, account_id, &cal.id, ev)?;
                up += 1;
            }
            let existing: Vec<(String, String)> = {
                let mut stmt = tx.prepare(
                    "SELECT id, external_id FROM calendar_events
                     WHERE account_id = ?1 AND source = 'microsoft' AND google_calendar_id = ?2
                       AND external_id IS NOT NULL",
                )?;
                let rows = stmt
                    .query_map(params![account_id, &cal.id], |row| {
                        Ok((row.get(0)?, row.get(1)?))
                    })?
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                rows
            };
            let mut del = 0u32;
            for (row_id, ext_id) in existing {
                if !seen_ids.contains(&ext_id) {
                    tx.execute("DELETE FROM calendar_events WHERE id = ?1", [&row_id])?;
                    del += 1;
                }
            }
            tx.execute(
                "INSERT INTO calendar_sync_state (account_id, calendar_id, last_synced_at, last_error)
                 VALUES (?1, ?2, ?3, NULL)
                 ON CONFLICT(account_id, calendar_id) DO UPDATE SET
                     last_synced_at = excluded.last_synced_at,
                     last_error = NULL",
                params![account_id, &cal.id, Utc::now().to_rfc3339()],
            )?;
            tx.commit()?;
            Ok((up, del))
        })?;
        total_upserted += upserted;
        total_deleted += deleted;
        calendars_synced += 1;
    }

    Ok(GoogleCalendarSyncResult {
        calendars_synced,
        events_upserted: total_upserted,
        events_deleted: total_deleted,
        reauthorize_required: false,
    })
}

fn build_graph_event_body(
    summary: &str,
    description: Option<&str>,
    dtstart: &str,
    dtend: Option<&str>,
    location: Option<&str>,
    all_day: bool,
    time_zone: Option<&str>,
    attendees: Option<&[String]>,
) -> serde_json::Value {
    let tz = time_zone.unwrap_or("UTC");
    let start_dt = if all_day {
        format!("{}T00:00:00", dtstart.chars().take(10).collect::<String>())
    } else {
        dtstart.trim_end_matches('Z').to_string()
    };
    let end_dt = if all_day {
        let base = dtend.unwrap_or(dtstart);
        format!("{}T00:00:00", base.chars().take(10).collect::<String>())
    } else {
        dtend.unwrap_or(dtstart).trim_end_matches('Z').to_string()
    };
    let mut body = serde_json::json!({
        "subject": summary,
        "start": { "dateTime": start_dt, "timeZone": tz },
        "end": { "dateTime": end_dt, "timeZone": tz },
        "isAllDay": all_day,
    });
    if let Some(desc) = description {
        body["body"] = serde_json::json!({ "contentType": "text", "content": desc });
    }
    if let Some(loc) = location {
        body["location"] = serde_json::json!({ "displayName": loc });
    }
    if let Some(atts) = attendees {
        let mapped: Vec<serde_json::Value> = atts
            .iter()
            .map(|email| {
                serde_json::json!({
                    "emailAddress": { "address": email },
                    "type": "required"
                })
            })
            .collect();
        body["attendees"] = serde_json::json!(mapped);
    }
    body
}

pub async fn create_microsoft_event(
    ctx: &AppCtx,
    account_id: &str,
    calendar_id: &str,
    req: &CreateEventRequest,
) -> Result<GraphEvent> {
    let (client, token) = get_graph_client_and_token(ctx, account_id).await?;
    let body = build_graph_event_body(
        &req.summary,
        req.description.as_deref(),
        &req.dtstart,
        req.dtend.as_deref(),
        req.location.as_deref(),
        req.all_day,
        req.time_zone.as_deref(),
        req.attendees.as_deref(),
    );
    let url = format!(
        "{GRAPH_API}/me/calendars/{}/events",
        encode_segment(calendar_id)
    );
    let resp = client
        .post(url)
        .bearer_auth(&token)
        .json(&body)
        .send()
        .await
        .map_err(|e| {
            MailFfiError::Core(ferryx_mail_core::error::AppError::Network(e.to_string()))
        })?;
    if !resp.status().is_success() {
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        return Err(MailFfiError::Core(
            ferryx_mail_core::error::AppError::Network(format!(
                "Microsoft Graph create event HTTP {status}: {text}"
            )),
        ));
    }
    resp.json().await.map_err(|e| {
        MailFfiError::Core(ferryx_mail_core::error::AppError::Network(format!(
            "Microsoft Graph create event parse: {e}"
        )))
    })
}

pub async fn update_microsoft_event(
    ctx: &AppCtx,
    account_id: &str,
    external_id: &str,
    req: &UpdateEventRequest,
) -> Result<GraphEvent> {
    let (client, token) = get_graph_client_and_token(ctx, account_id).await?;
    let body = build_graph_event_body(
        &req.summary,
        req.description.as_deref(),
        &req.dtstart,
        req.dtend.as_deref(),
        req.location.as_deref(),
        req.all_day,
        req.time_zone.as_deref(),
        req.attendees.as_deref(),
    );
    let url = format!("{GRAPH_API}/me/events/{}", encode_segment(external_id));
    let resp = client
        .patch(url)
        .bearer_auth(&token)
        .json(&body)
        .send()
        .await
        .map_err(|e| {
            MailFfiError::Core(ferryx_mail_core::error::AppError::Network(e.to_string()))
        })?;
    if !resp.status().is_success() {
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        return Err(MailFfiError::Core(
            ferryx_mail_core::error::AppError::Network(format!(
                "Microsoft Graph update event HTTP {status}: {text}"
            )),
        ));
    }
    resp.json().await.map_err(|e| {
        MailFfiError::Core(ferryx_mail_core::error::AppError::Network(format!(
            "Microsoft Graph update event parse: {e}"
        )))
    })
}

/// When an event starts, as the calendar keeps it.
pub async fn microsoft_event_start(
    ctx: &AppCtx,
    account_id: &str,
    external_id: &str,
) -> Result<Option<String>> {
    let (client, token) = get_graph_client_and_token(ctx, account_id).await?;
    let network = |e: reqwest::Error| {
        MailFfiError::Core(ferryx_mail_core::error::AppError::Network(format!(
            "Microsoft Graph get event: {e}"
        )))
    };
    let event: GraphEvent = client
        .get(format!(
            "{GRAPH_API}/me/events/{}?$select=id,start,isAllDay",
            encode_segment(external_id)
        ))
        .bearer_auth(&token)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(network)?
        .json()
        .await
        .map_err(network)?;
    let all_day = event.is_all_day.unwrap_or(false);
    Ok(event
        .start
        .map(|s| normalize_graph_dt(&s.date_time, all_day)))
}

pub async fn delete_microsoft_event(
    ctx: &AppCtx,
    account_id: &str,
    external_id: &str,
) -> Result<()> {
    let (client, token) = get_graph_client_and_token(ctx, account_id).await?;
    let url = format!("{GRAPH_API}/me/events/{}", encode_segment(external_id));
    let resp = client
        .delete(url)
        .bearer_auth(&token)
        .send()
        .await
        .map_err(|e| {
            MailFfiError::Core(ferryx_mail_core::error::AppError::Network(e.to_string()))
        })?;
    if !resp.status().is_success() && resp.status().as_u16() != 404 {
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        return Err(MailFfiError::Core(
            ferryx_mail_core::error::AppError::Network(format!(
                "Microsoft Graph delete event HTTP {status}: {text}"
            )),
        ));
    }
    Ok(())
}

pub async fn rsvp_microsoft_event(
    ctx: &AppCtx,
    account_id: &str,
    external_id: &str,
    rsvp_status: &str,
) -> Result<()> {
    let action = match rsvp_status {
        "accepted" => "accept",
        "declined" => "decline",
        "tentative" => "tentativelyAccept",
        other => {
            return Err(MailFfiError::InvalidRequest(format!(
                "Invalid RSVP status for Microsoft Graph: {other}"
            )))
        }
    };
    let (client, token) = get_graph_client_and_token(ctx, account_id).await?;
    let url = format!(
        "{GRAPH_API}/me/events/{}/{action}",
        encode_segment(external_id)
    );
    let resp = client
        .post(url)
        .bearer_auth(&token)
        .json(&serde_json::json!({ "sendResponse": true }))
        .send()
        .await
        .map_err(|e| {
            MailFfiError::Core(ferryx_mail_core::error::AppError::Network(e.to_string()))
        })?;
    if !resp.status().is_success() {
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        return Err(MailFfiError::Core(
            ferryx_mail_core::error::AppError::Network(format!(
                "Microsoft Graph RSVP HTTP {status}: {text}"
            )),
        ));
    }
    Ok(())
}
