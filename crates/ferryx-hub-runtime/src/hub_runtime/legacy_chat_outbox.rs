//! Sends that an earlier Ferryx queued on a standby computer and never delivered.
//!
//! Before supervisor chat moved to panes, a standby kept a send it could not hand to the holder
//! in `<data>/supervisor-chat/chat-outbox.json` (`chat-outbox-<bot>.json` for another bot) and
//! told the sender it was queued. Nothing reads those files since, so after the upgrade each
//! queued send is handed to the supervisor's message route once, as the owner's message of the
//! default session under its own request id: a send that already arrived is not stored twice.
//!
//! The entries go in their order, one at a time, every [`TICK`] until none is left: a holder that
//! cannot be reached (or a hub that is not open) ends the pass and is tried again, so a later
//! send never overtakes an earlier one. A send the route refuses for good stays in the file
//! marked `failed` with the reason, as the earlier outbox kept it; it is never dropped. The file
//! is removed once every send in it was delivered.
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};
use std::time::Duration;

use ferryx_hub::supervisor::request::RequestFailure;
use ferryx_hub::supervisor_chat::ops::{ChatCaller, ChatOp};
use serde_json::{json, Value};

use crate::remote::state::RemoteGatewayState;

const TICK: Duration = Duration::from_secs(30);

const DIR_NAME: &str = "supervisor-chat";
const DEFAULT_FILE: &str = "chat-outbox.json";
const BOT_FILE_PREFIX: &str = "chat-outbox-";

/// What became of one send handed to the route.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Handed {
    /// The route stored it (now or before).
    Delivered,
    /// The holder or the hub cannot take it now; tried again later.
    Wait,
    /// Refused for good, with the reason.
    Refused(String),
}

#[cfg_attr(any(test, feature = "test-support"), allow(dead_code))]
/// Starts the carry for the daemon's lifetime; it ends once no queued send is left.
pub fn spawn(gateway: Weak<RemoteGatewayState>) {
    let Some(dir) = crate::worktree::naming::data_dir_with_env(|key| std::env::var_os(key))
        .map(|data| data.join(DIR_NAME))
    else {
        return;
    };
    ferryx_foundation::task::spawn(async move {
        loop {
            let Some(state) = gateway.upgrade() else {
                return;
            };
            let waiting = carry_dir(&dir, |bot, request_id, text| {
                let state = Arc::clone(&state);
                async move { hand(&state, &bot, &request_id, &text).await }
            })
            .await;
            drop(state);
            if !waiting {
                return;
            }
            tokio::time::sleep(TICK).await;
        }
    });
}

/// One send as the owner's message of `bot`'s default session.
async fn hand(state: &Arc<RemoteGatewayState>, bot: &str, request_id: &str, text: &str) -> Handed {
    let op = ChatOp::SupervisorPane {
        session: ferryx_hub::supervisor::pane_session::DEFAULT_SESSION.to_owned(),
        request: json!({
            "kind": "queue",
            "requestId": request_id,
            "params": { "action": "enqueue", "text": text },
        }),
    };
    let answer = super::chat_dispatch::handle_for(
        state,
        op,
        ChatCaller::Owner,
        Some(bot),
        super::AbsentBot::Hosted,
    )
    .await;
    judge(answer)
}

const NOT_NOW: &[&str] = &[
    "SUPERVISOR_STANDBY",
    "SUPERVISOR_UNAVAILABLE",
    "SUPERVISOR_NOT_HOSTED",
    "SUPERVISOR_HOLDER_OUTDATED",
];

fn judge(answer: Result<Value, RequestFailure>) -> Handed {
    match answer {
        // Not reached at all: the link, the lease or the hub. Never a reason to give up.
        Err(failure) => {
            tracing::debug!(code = %failure.code, "a send queued before the upgrade waits");
            Handed::Wait
        }
        Ok(reply) if reply["status"] == 200 => Handed::Delivered,
        Ok(reply) => {
            let error = &reply["body"]["error"];
            let code = error["code"].as_str().unwrap_or_default();
            if NOT_NOW.contains(&code) {
                return Handed::Wait;
            }
            let message = error["message"].as_str().unwrap_or("refused");
            Handed::Refused(format!("{code}: {message}"))
        }
    }
}

fn files(dir: &Path) -> Vec<(String, PathBuf)> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut found: Vec<(String, PathBuf)> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            let bot = if name == DEFAULT_FILE {
                ferryx_hub::supervisor_home::SupervisorId::default()
                    .as_str()
                    .to_owned()
            } else {
                name.strip_prefix(BOT_FILE_PREFIX)?
                    .strip_suffix(".json")?
                    .to_owned()
            };
            Some((bot, entry.path()))
        })
        .collect();
    found.sort();
    found
}

/// Carries every file in `dir`; `true` while a send still waits for the route.
pub async fn carry_dir<F, Fut>(dir: &Path, hand: F) -> bool
where
    F: Fn(String, String, String) -> Fut,
    Fut: std::future::Future<Output = Handed>,
{
    let mut waiting = false;
    for (bot, path) in files(dir) {
        waiting |= carry_file(&path, |request_id, text| {
            hand(bot.clone(), request_id, text)
        })
        .await;
    }
    waiting
}

/// Hands the queued sends of the file at `path` on in order; `true` while one still waits.
pub async fn carry_file<F, Fut>(path: &Path, hand: F) -> bool
where
    F: Fn(String, String) -> Fut,
    Fut: std::future::Future<Output = Handed>,
{
    let Some(mut file) = read(path).await else {
        return true;
    };
    let Some(records) = file["records"].as_array_mut() else {
        tracing::warn!(path = %path.display(), "a chat outbox of an earlier Ferryx has no sends; it is kept");
        return false;
    };
    let mut waiting = false;
    let mut index = 0;
    while index < records.len() {
        let record = &records[index];
        if record["entry"]["state"].as_str() != Some("queued") {
            index += 1;
            continue;
        }
        let request_id = record["entry"]["requestId"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let text = record["entry"]["prompt"]
            .as_str()
            .or_else(|| record["input"]["prompt"].as_str())
            .unwrap_or_default()
            .to_owned();
        let handed = if request_id.is_empty() || text.trim().is_empty() {
            Handed::Refused("the queued send has no request id or no text".to_owned())
        } else {
            hand(request_id.clone(), text).await
        };
        match handed {
            Handed::Delivered => {
                tracing::info!(%request_id, "a send queued before the upgrade was delivered");
                records.remove(index);
            }
            Handed::Wait => {
                waiting = true;
                break;
            }
            Handed::Refused(reason) => {
                tracing::warn!(%request_id, %reason, "a send queued before the upgrade was refused; it stays in the outbox file");
                records[index]["entry"]["state"] = json!("failed");
                records[index]["entry"]["lastError"] = json!(reason);
                index += 1;
            }
        }
    }
    let empty = records.is_empty();
    let written = if empty {
        remove(path).await
    } else {
        write(path, &file).await
    };
    if let Err(error) = written {
        // The file still holds every send; a delivered one is not stored twice when retried.
        tracing::warn!(%error, path = %path.display(), "the chat outbox of an earlier Ferryx was not updated");
        return true;
    }
    waiting
}

async fn read(path: &Path) -> Option<Value> {
    let path = path.to_owned();
    ferryx_foundation::blocking::run_blocking(move || {
        let bytes = std::fs::read(&path)
            .map_err(ferryx_foundation::ipc_error::IpcError::internal)?;
        serde_json::from_slice::<Value>(&bytes).map_err(ferryx_foundation::ipc_error::IpcError::internal)
    })
    .await
    .map_err(|error| tracing::warn!(error = %error.message, "a chat outbox of an earlier Ferryx was not read"))
    .ok()
}

async fn write(path: &Path, file: &Value) -> Result<(), String> {
    let (path, file) = (path.to_owned(), file.clone());
    ferryx_foundation::blocking::run_blocking(move || {
        ferryx_foundation::remote_paths::write_private_json(&path, &file)
            .map_err(ferryx_foundation::ipc_error::IpcError::internal)
    })
    .await
    .map_err(|error| error.message)
}

async fn remove(path: &Path) -> Result<(), String> {
    let path = path.to_owned();
    ferryx_foundation::blocking::run_blocking(move || {
        std::fs::remove_file(&path).map_err(ferryx_foundation::ipc_error::IpcError::internal)
    })
    .await
    .map_err(|error| error.message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    fn record(id: &str, state: &str, prompt: &str) -> Value {
        json!({
            "entry": { "requestId": id, "threadId": "t1", "prompt": prompt, "state": state,
                "createdAt": "2026-12-01T00:00:00Z" },
            "input": { "prompt": prompt, "requestId": id },
        })
    }

    fn outbox(dir: &Path, name: &str, records: Vec<Value>) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(
            &path,
            json!({ "version": 1, "records": records }).to_string(),
        )
        .unwrap();
        path
    }

    /// Delivered sends leave, a refused one stays marked with its reason, and a holder that
    /// cannot be reached stops the pass so the next send never overtakes it.
    #[tokio::test]
    async fn queued_sends_go_in_order_and_none_is_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let path = outbox(
            dir.path(),
            DEFAULT_FILE,
            vec![
                record("r1", "queued", "first"),
                record("r0", "failed", "refused before"),
                record("r2", "queued", "too long"),
                record("r3", "queued", "third"),
                record("r4", "queued", "fourth"),
            ],
        );
        let handed = Mutex::new(Vec::new());
        let waiting = carry_file(&path, |id, text| {
            handed.lock().unwrap().push((id.clone(), text));
            async move {
                match id.as_str() {
                    "r1" => Handed::Delivered,
                    "r2" => Handed::Refused("MESSAGE_TOO_LONG: shorten it".to_owned()),
                    _ => Handed::Wait,
                }
            }
        })
        .await;
        assert!(waiting);
        let order: Vec<String> = handed
            .lock()
            .unwrap()
            .iter()
            .map(|(id, _)| id.clone())
            .collect();
        assert_eq!(order, ["r1", "r2", "r3"]);
        let kept: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        let kept: Vec<(&str, &str)> = kept["records"]
            .as_array()
            .unwrap()
            .iter()
            .map(|record| {
                (
                    record["entry"]["requestId"].as_str().unwrap(),
                    record["entry"]["state"].as_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            kept,
            [
                ("r0", "failed"),
                ("r2", "failed"),
                ("r3", "queued"),
                ("r4", "queued")
            ]
        );

        // The holder is back: the rest goes, the refused ones stay, nothing waits any more.
        let waiting = carry_file(&path, |_, _| async { Handed::Delivered }).await;
        assert!(!waiting);
        assert!(path.exists(), "the refused sends are kept");
    }

    /// A file whose sends all arrived is removed, and each bot's file goes to its own bot.
    #[tokio::test]
    async fn every_bot_file_is_carried_and_removed_once_delivered() {
        let dir = tempfile::tempdir().unwrap();
        let default = outbox(dir.path(), DEFAULT_FILE, vec![record("d1", "queued", "hi")]);
        let work = outbox(
            dir.path(),
            "chat-outbox-work.json",
            vec![record("w1", "queued", "yo")],
        );
        std::fs::write(dir.path().join("other.json"), "{}").unwrap();
        let handed = Mutex::new(Vec::new());
        let waiting = carry_dir(dir.path(), |bot, id, _| {
            handed.lock().unwrap().push((bot, id));
            async { Handed::Delivered }
        })
        .await;
        assert!(!waiting);
        let mut handed = handed.into_inner().unwrap();
        handed.sort();
        assert_eq!(
            handed,
            [
                ("default".to_owned(), "d1".to_owned()),
                ("work".to_owned(), "w1".to_owned())
            ]
        );
        assert!(!default.exists() && !work.exists());
    }

    #[test]
    fn only_a_route_that_cannot_take_it_now_is_waited_for() {
        let refused = |code: &str| {
            Ok(json!({ "status": 409, "body": { "error": { "code": code, "message": "m" } } }))
        };
        assert_eq!(
            judge(Ok(json!({ "status": 200, "body": {} }))),
            Handed::Delivered
        );
        assert_eq!(judge(refused("SUPERVISOR_STANDBY")), Handed::Wait);
        assert_eq!(
            judge(Err(RequestFailure::new("HOLDER_UNREACHABLE", "x"))),
            Handed::Wait
        );
        assert_eq!(
            judge(refused("MESSAGE_TOO_LONG")),
            Handed::Refused("MESSAGE_TOO_LONG: m".to_owned())
        );
    }
}
