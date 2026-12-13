// Copyright 2026 Maho Browser. All rights reserved.

//! Multi-provider calendar synchronization and mutation backends.
//!
//! Supports:
//! - Google Calendar v3 (`google` — lives in `calendar_api.rs`)
//! - Microsoft 365 / Outlook via Microsoft Graph v1.0 (`microsoft`)
//! - iCloud, Fastmail, Nextcloud, and generic RFC 4791/6578 CalDAV (`caldav`)

pub mod caldav;
pub mod microsoft;

use rusqlite::OptionalExtension;
use serde::{Deserialize, Serialize};

use crate::error::{MailFfiError, Result};
use crate::state::AppCtx;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccountCalendarProvider {
    Google,
    Microsoft,
    Caldav,
    Local,
}

impl AccountCalendarProvider {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Google => "google",
            Self::Microsoft => "microsoft",
            Self::Caldav => "caldav",
            Self::Local => "local",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CaldavConfig {
    pub account_id: String,
    pub url: String,
    pub username: String,
    pub has_password: bool,
}

/// Default CalDAV discovery URL inferred from well-known IMAP hosts when no explicit URL is set.
pub fn default_caldav_url_for_host(imap_host: &str) -> Option<&'static str> {
    let lower = imap_host.trim().to_ascii_lowercase();
    if lower.ends_with("mail.me.com") || lower.ends_with("icloud.com") {
        Some("https://caldav.icloud.com/")
    } else if lower.ends_with("fastmail.com") || lower.ends_with("messagingengine.com") {
        Some("https://caldav.fastmail.com/dav/")
    } else {
        None
    }
}

/// Detect the active calendar provider for `account_id`.
/// An explicit `accounts.caldav_url` takes precedence so any IMAP account can bind CalDAV.
pub fn detect_account_calendar_provider(
    conn: &rusqlite::Connection,
    account_id: &str,
) -> Result<AccountCalendarProvider> {
    let row: Option<(String, String, Option<String>)> = conn
        .query_row(
            "SELECT COALESCE(auth_type, 'password'), COALESCE(imap_host, ''), caldav_url
             FROM accounts WHERE id = ?1",
            [account_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    let Some((auth_type, imap_host, caldav_url)) = row else {
        return Err(MailFfiError::AccountNotFound(account_id.to_string()));
    };
    if caldav_url.as_deref().is_some_and(|u| !u.trim().is_empty()) {
        return Ok(AccountCalendarProvider::Caldav);
    }
    if auth_type == "oauth2_gmail" {
        return Ok(AccountCalendarProvider::Google);
    }
    if auth_type == "oauth2_outlook" {
        return Ok(AccountCalendarProvider::Microsoft);
    }
    if default_caldav_url_for_host(&imap_host).is_some() {
        return Ok(AccountCalendarProvider::Caldav);
    }
    Ok(AccountCalendarProvider::Local)
}

/// Look up the provider (`google`, `microsoft`, `caldav`) of a calendar row in `google_calendars`.
pub fn calendar_provider_for(
    conn: &rusqlite::Connection,
    account_id: &str,
    calendar_id: &str,
) -> Option<String> {
    conn.query_row(
        "SELECT COALESCE(provider, 'google') FROM google_calendars
         WHERE account_id = ?1 AND calendar_id = ?2",
        rusqlite::params![account_id, calendar_id],
        |row| row.get(0),
    )
    .ok()
}

/// Unified calendar sync entry point dispatching across Google, Microsoft Graph, and CalDAV.
pub async fn sync_account_calendar(
    ctx: &AppCtx,
    account_id: &str,
) -> Result<crate::ffi::calendar_api::GoogleCalendarSyncResult> {
    let provider = ctx.with_db(|conn| detect_account_calendar_provider(conn, account_id))?;
    match provider {
        AccountCalendarProvider::Google => {
            crate::ffi::calendar_api::sync_internal(ctx, account_id).await
        }
        AccountCalendarProvider::Microsoft => {
            microsoft::sync_microsoft_calendar(ctx, account_id).await
        }
        AccountCalendarProvider::Caldav => caldav::sync_caldav_calendar(ctx, account_id).await,
        AccountCalendarProvider::Local => Ok(crate::ffi::calendar_api::GoogleCalendarSyncResult {
            calendars_synced: 0,
            events_upserted: 0,
            events_deleted: 0,
            reauthorize_required: false,
        }),
    }
}
