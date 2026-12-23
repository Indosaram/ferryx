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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secretary::tools;

    fn words(text: &str) -> Vec<String> {
        text.split_whitespace().map(str::to_owned).collect()
    }

    fn no_calendar() -> Result<ferryx_calendar::Registry, String> {
        Err("no calendar in this test".into())
    }

    #[test]
    fn commands_parse() {
        assert_eq!(
            parse(&words("jobs --all")),
            Some(Command::Jobs { all: true })
        );
        assert_eq!(
            parse(&words("cancel rem-1")),
            Some(Command::Cancel("rem-1".into()))
        );
        assert_eq!(
            parse(&words("approve cal-1")),
            Some(Command::Decide {
                id: "cal-1".into(),
                approve: true
            })
        );
        assert_eq!(
            parse(&words("settings --brief off")),
            Some(Command::Settings(words("--brief off")))
        );
        assert_eq!(parse(&words("approve")), None);
        assert_eq!(parse(&words("remind me")), None);
    }

    #[tokio::test]
    async fn settings_jobs_cancel_and_decline_run_on_the_store() {
        let pool = crate::storage::memory().await.unwrap();
        let shown = run(&pool, Command::Settings(words("--away off")), no_calendar)
            .await
            .unwrap();
        assert!(shown.contains("\"awayEnabled\": false"), "{shown}");
        assert!(!super::super::settings(&pool).await.away_enabled);
        assert_eq!(
            run(&pool, Command::Jobs { all: false }, no_calendar)
                .await
                .unwrap(),
            "No secretary jobs."
        );
        let now = chrono::Utc::now();
        let origin = store::Origin {
            principal: "desktop:owner".into(),
            adapter: "desktop".into(),
            message_id: "app:1".into(),
            binding_id: None,
        };
        let remind = tools::parse(
            "remind",
            serde_json::json!({ "text": "tea", "inSeconds": 600 }),
        )
        .unwrap();
        let job = tools::plan(&remind, "app:1", now, chrono_tz::Asia::Seoul)
            .unwrap()
            .unwrap();
        store::insert(&pool, &job, &origin, now).await.unwrap();
        let listed = run(&pool, Command::Jobs { all: false }, no_calendar)
            .await
            .unwrap();
        assert!(listed.starts_with(&job.job_id), "{listed}");
        assert_eq!(
            run(&pool, Command::Cancel(job.job_id.clone()), no_calendar)
                .await
                .unwrap(),
            format!("Cancelled {}.", job.job_id)
        );
        assert!(run(&pool, Command::Cancel(job.job_id.clone()), no_calendar)
            .await
            .is_err());
        let propose = tools::parse(
            "calendar_propose_event",
            serde_json::json!({ "title": "Dentist", "start": "2099-12-11 09:00", "end": "2099-12-11 10:00" }),
        )
        .unwrap();
        let proposal = tools::plan(&propose, "app:2", now, chrono_tz::Asia::Seoul)
            .unwrap()
            .unwrap();
        store::insert(&pool, &proposal, &origin, now).await.unwrap();
        let declined = run(
            &pool,
            Command::Decide {
                id: proposal.job_id.clone(),
                approve: false,
            },
            no_calendar,
        )
        .await
        .unwrap();
        assert_eq!(declined, format!("Declined {}.", proposal.job_id));
        // A decided proposal is not pending any more: approving it writes nothing.
        assert!(run(
            &pool,
            Command::Decide {
                id: proposal.job_id,
                approve: true
            },
            no_calendar
        )
        .await
        .is_err());
    }
}
