//! `ferryx-cli secretary ...`: the owner's local controls over the secretary, on the hub store.
//! The binary opens the store and supplies how to open the calendar registry.
use std::sync::Arc;

use sqlx::SqlitePool;

use super::store;

pub const USAGE: &str = "usage: ferryx-cli secretary settings [--enabled on|off] [--brief on|off] [--brief-time HH:MM] [--away on|off] [--away-hours N] [--target home|app|both] [--phrase on|off]
       ferryx-cli secretary jobs [--all]
       ferryx-cli secretary cancel <job-id>
       ferryx-cli secretary approve <proposal-id> | decline <proposal-id>";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    Settings(Vec<String>),
    Jobs { all: bool },
    Cancel(String),
    Decide { id: String, approve: bool },
}

/// The command in `words`, the words after `secretary`.
pub fn parse(words: &[String]) -> Option<Command> {
    let words: Vec<&str> = words.iter().map(String::as_str).collect();
    Some(match words.as_slice() {
        ["settings", flags @ ..] => {
            Command::Settings(flags.iter().map(|flag| (*flag).to_owned()).collect())
        }
        ["jobs"] => Command::Jobs { all: false },
        ["jobs", "--all"] => Command::Jobs { all: true },
        ["cancel", id] => Command::Cancel((*id).to_owned()),
        ["approve", id] => Command::Decide {
            id: (*id).to_owned(),
            approve: true,
        },
        ["decline", id] => Command::Decide {
            id: (*id).to_owned(),
            approve: false,
        },
        _ => return None,
    })
}

/// Runs `command`; the text to print on success. `open_calendar` opens the owner's calendar
/// registry (blocking; run on a blocking thread) and is used only to write an approved event.
pub async fn run(
    pool: &SqlitePool,
    command: Command,
    open_calendar: fn() -> Result<ferryx_calendar::Registry, String>,
) -> Result<String, String> {
    let now = chrono::Utc::now();
    let text = |error: crate::error::HubError| error.to_string();
    match command {
        Command::Settings(flags) => {
            let current = super::settings(pool).await;
            let next = if flags.is_empty() {
                current
            } else {
                let next = super::apply_settings_flags(&current, &flags)?;
                super::save_settings(pool, &next).await.map_err(text)?;
                next
            };
            serde_json::to_string_pretty(&next).map_err(|error| error.to_string())
        }
        Command::Jobs { all } => {
            let jobs = store::list_all(pool, all).await.map_err(text)?;
            if jobs.is_empty() {
                return Ok("No secretary jobs.".into());
            }
            Ok(jobs
                .iter()
                .map(|job| {
                    format!(
                        "{}\t{}\t{}\t{}\t{}",
                        job.job_id,
                        job.kind,
                        job.state,
                        job.next_at.as_deref().unwrap_or("-"),
                        job.title
                    )
                })
                .collect::<Vec<_>>()
                .join("\n"))
        }
        Command::Cancel(id) => {
            let job = store::get(pool, &id)
                .await
                .map_err(text)?
                .ok_or_else(|| format!("no job {id}"))?;
            let cancelled = store::finish_owned(
                pool,
                &id,
                &job.owner_principal,
                "cancelled",
                Some("cancelled from ferryx-cli"),
                now,
            )
            .await
            .map_err(text)?;
            if cancelled {
                Ok(format!("Cancelled {id}."))
            } else {
                Err(format!("{id} is already {}", job.state))
            }
        }
        Command::Decide { id, approve } => {
            let job = store::get(pool, &id)
                .await
                .map_err(text)?
                .filter(|job| job.kind == "calendar_proposal" && job.state == "pending_approval")
                .ok_or_else(|| format!("no pending calendar proposal {id}"))?;
            if !approve {
                store::finish_owned(
                    pool,
                    &id,
                    &job.owner_principal,
                    "declined",
                    Some("declined from ferryx-cli"),
                    now,
                )
                .await
                .map_err(text)?;
                return Ok(format!("Declined {id}."));
            }
            let registry = crate::running_bot::spawn_blocking(open_calendar)
                .await
                .map_err(|error| error.to_string())??;
            let deps = super::Deps {
                calendar: Some(Arc::new(registry)),
                ..super::Deps::default()
            };
            let written =
                super::handle::approve_proposal(pool, &job, now, super::owner_timezone(), &deps)
                    .await
                    .map_err(|rejection| rejection.message)?;
            serde_json::to_string_pretty(&written).map_err(|error| error.to_string())
        }
    }
}
