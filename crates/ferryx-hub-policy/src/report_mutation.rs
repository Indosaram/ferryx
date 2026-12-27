//! Follow-up requests on a posted report and who owns the one in flight.
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::SqlitePool;

use crate::{HubError, Result};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub outbox_id: i64,
    pub mutation_id: String,
    pub change: Change,
}

impl Request {
    pub fn validate(&self) -> Result<()> {
        if self.outbox_id <= 0 || self.mutation_id.trim().is_empty() {
            return Err(HubError::message(
                "mutation requires a parent outbox id and stable identity",
            ));
        }
        match &self.change {
            Change::ActionRow { row } => {
                let text = |value: &Value| {
                    matches!(value["type"].as_str(), Some("plain_text" | "mrkdwn"))
                        && value["text"]
                            .as_str()
                            .is_some_and(|text| !text.trim().is_empty())
                };
                let valid = row.get("accessory").is_none()
                    && match row["type"].as_str() {
                        Some("context") => row["elements"].as_array().is_some_and(|elements| {
                            !elements.is_empty() && elements.iter().all(text)
                        }),
                        Some("section") => text(&row["text"]) && row.get("elements").is_none(),
                        _ => false,
                    };
                if valid {
                    Ok(())
                } else {
                    Err(HubError::message(
                        "card status must contain only non-interactive text",
                    ))
                }
            }
            Change::Attachment { path, name, title }
                if !std::path::Path::new(path).is_absolute()
                    || name.trim().is_empty()
                    || title.trim().is_empty() =>
            {
                Err(HubError::message(
                    "attachment requires absolute path, name and title",
                ))
            }
            Change::RestoreActions | Change::Attachment { .. } => Ok(()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Change {
    ActionRow {
        row: Value,
    },
    RestoreActions,
    Attachment {
        path: String,
        name: String,
        title: String,
    },
}

/// Mutations that still hold the parent: any claim, and an unknown card update (awaiting
/// read-back). An unknown attachment completion is final and no longer holds later edits.
pub const OPEN: &str =
    "(status='claimed' AND json_extract(request_json,'$.change.kind')='attachment')";

/// How long a claim is expected to run (each Slack call times out within 60 seconds). Past it
/// status reports the claim as stalled. Expiry never proves the request finished and never
/// lets another call take the claim: only the owner's own end (or its process's) does.
pub const MUTATION_LEASE: chrono::Duration = chrono::Duration::minutes(5);

/// Calls of this process that hold a claim, by owner token.
pub fn live() -> std::sync::MutexGuard<'static, std::collections::HashSet<String>> {
    static LIVE: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<String>>> =
        std::sync::OnceLock::new();
    LIVE.get_or_init(Default::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// This process incarnation; a restarted hub that reuses the pid is a different owner.
pub fn instance() -> &'static str {
    static ID: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    ID.get_or_init(|| uuid::Uuid::new_v4().to_string())
}

/// Whether the call that stored this claim may still be running. A claim of this process is
/// live while its call is; another process's while that process exists. Rows without an
/// owner predate ownership and belong to no running call.
pub fn owner_live(token: Option<&str>, owner: Option<&str>, pid: Option<i64>) -> bool {
    match (token, owner) {
        (Some(token), Some(owner)) if owner == instance() => live().contains(token),
        (Some(_), Some(_)) => pid
            .and_then(|pid| u32::try_from(pid).ok())
            .is_some_and(|pid| pid != std::process::id() && crate::process::process_alive(pid)),
        _ => false,
    }
}

/// Per-mutation receipts for `report_status`, with the same vocabulary as [`reply`]: a claim
/// whose call still runs is `pending`/`in_flight` (`stalled` once past its lease, still not
/// finished); an unknown card update is `pending`/`recovering`; only an attachment whose
/// call ended without an outcome is `uncertain`.
pub async fn statuses(pool: &SqlitePool, outbox_id: i64) -> Result<Vec<Value>> {
    type CardOwner = (String, Option<String>, Option<String>, Option<i64>);
    let desired: Option<CardOwner> = sqlx::query_as("SELECT desired_mutation_id,writer_token,writer_instance,writer_pid FROM report_cards WHERE outbox_id=?")
        .bind(outbox_id).fetch_optional(pool).await?;
    type Row = (
        String,
        String,
        String,
        Option<String>,
        Option<String>,
        Option<i64>,
        Option<String>,
    );
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT mutation_id,request_json,status,owner_token,owner_instance,owner_pid,claim_until
        FROM report_mutations WHERE outbox_id=? ORDER BY rowid",
    )
    .bind(outbox_id)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(|(id, request, status, token, owner, pid, until)| {
        let card = serde_json::from_str::<Value>(&request).ok()
            .is_some_and(|request| request["change"]["kind"] != "attachment");
        match status.as_str() {
            "delivered" => json!({"mutation_id":id,"delivery":"delivered"}),
            _ if card && desired.as_ref().is_some_and(|(target, _, _, _)| target != &id) =>
                json!({"mutation_id":id,"delivery":"superseded"}),
            _ if card && desired.as_ref().is_some_and(|(_, token, owner, pid)| owner_live(token.as_deref(), owner.as_deref(), *pid)) =>
                json!({"mutation_id":id,"delivery":"pending","progress":"in_flight"}),
            "claimed" if owner_live(token.as_deref(), owner.as_deref(), pid) => {
                let stalled = until.as_deref().and_then(|until| chrono::DateTime::parse_from_rfc3339(until).ok())
                    .is_none_or(|until| until <= chrono::Utc::now());
                json!({"mutation_id":id,"delivery":"pending","progress":"in_flight","stalled":stalled})
            }
            _ if card => json!({"mutation_id":id,"delivery":"pending","progress":"recovering"}),
            _ => json!({"mutation_id":id,"delivery":"uncertain"}),
        }
    }).collect())
}
