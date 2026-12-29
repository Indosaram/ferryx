//! The app and phone chat of the supervisor's pane sessions: the ordinary pane chat's requests,
//! answered for a session by name. Reads and prompt answers go to the session's pane like any
//! pane chat; everything that writes a message (send, queue, steer, stop) goes through
//! [`Messages`], never into the pane.
use std::sync::Arc;

use ferryx_hub::supervisor::admission;
use ferryx_hub::supervisor::messages::{
    self, Message, MessageError, MessageState, Messages, Origin, Place, Reply, Sender, SenderIn,
    Submission,
};
use ferryx_hub::supervisor::pane_session::{
    NewSession, SessionChoice, SessionKind, SessionStatus, DEFAULT_SESSION,
};
use ferryx_hub::supervisor::request::RequestFailure;
use ferryx_hub::supervisor::ChannelProvider;
use ferryx_hub::supervisor_chat::ops::{ChatCaller, ChatOp};
use serde::Deserialize;
use serde_json::{json, Value};

use ferryx_daemon_protocol::protocol::DesktopReferenceChatRequest;
use ferryx_remote_gateway::remote::server::{
    desktop_reference_chat, desktop_reference_chat_identity, reference_chat_staging_ledger,
};
use ferryx_remote_gateway::remote::state::RemoteGatewayState;

use super::supervisor_pane_files as files;

/// The newest messages a session's queue and state notes are read from.
const RECENT: i64 = 100;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PaneRequest {
    kind: String,
    request_id: String,
    #[serde(default)]
    params: Value,
}

/// The app's owner, as `submit` knows him.
struct Surface {
    owner: String,
    provider: ChannelProvider,
    client: String,
}

impl Surface {
    fn sender(&self) -> SenderIn {
        SenderIn::Person(self.owner.clone())
    }

    fn submission(&self, session: &str, request_id: &str, text: &str) -> Submission {
        Submission {
            request_id: request_id.to_owned(),
            sender: self.sender(),
            origin: Origin {
                surface: self.provider,
                place: Place::Private,
                reply: Reply::App {
                    client: self.client.clone(),
                },
            },
            text: text.to_owned(),
            session: (session != DEFAULT_SESSION).then(|| session.to_owned()),
            cwd: None,
        }
    }
}

fn not_running() -> RequestFailure {
    RequestFailure::new("SUPERVISOR_UNAVAILABLE", "the supervisor is not running")
}

fn refused(error: MessageError) -> RequestFailure {
    RequestFailure::new(&error.code, error.message)
}

fn internal(error: impl std::fmt::Display) -> RequestFailure {
    RequestFailure::new("INTERNAL", error.to_string())
}

async fn surface(caller: ChatCaller) -> Result<Surface, RequestFailure> {
    let (provider, client) = match caller {
        ChatCaller::Owner => (ChannelProvider::DESKTOP, "desktop".to_owned()),
        ChatCaller::PeerMachine(machine) => (ChannelProvider::DESKTOP, machine),
        ChatCaller::Device(device) => (ChannelProvider::PHONE, device),
        ChatCaller::Webhook { .. } => {
            return Err(RequestFailure::new(
                "FORBIDDEN",
                "a webhook has no supervisor chat",
            ))
        }
    };
    let Some((hub, _)) = super::supervisor_view() else {
        return Err(not_running());
    };
    let owner = admission::installation_owner(&hub.pool)
        .await
        .map_err(|error| RequestFailure::new(error.code(), error.to_string()))?;
    Ok(Surface {
        owner,
        provider,
        client,
    })
}

async fn status_of(
    messages: &Messages,
    session: &str,
) -> Result<Option<SessionStatus>, RequestFailure> {
    Ok(messages
        .sessions()
        .statuses()
        .await
        .map_err(internal)?
        .into_iter()
        .find(|status| status.row.session == session))
}

/// Runs one supervisor session op on the machine that holds the supervisor.
pub async fn run(
    state: &Arc<RemoteGatewayState>,
    op: ChatOp,
    caller: ChatCaller,
) -> Result<Value, RequestFailure> {
    super::lifecycle::ensure_open().await;
    if let Some(refusal) = super::standby_refusal() {
        return Err(refusal);
    }
    let Some(messages) = messages::installed() else {
        return Err(not_running());
    };
    let surface = surface(caller).await?;
    match op {
        ChatOp::SupervisorSessions {} => {
            files::sweep(&messages).await;
            let sessions = messages.sessions().statuses().await.map_err(internal)?;
            Ok(json!({ "sessions": sessions, "files": files::limits() }))
        }
        ChatOp::SupervisorMessages { session } => {
            let recent = messages.recent(&session, RECENT).await.map_err(refused)?;
            Ok(json!({ "messages": recent }))
        }
        ChatOp::SupervisorOpenSession { title } => {
            let Some(default) = status_of(&messages, DEFAULT_SESSION).await? else {
                return Err(RequestFailure::new(
                    "SUPERVISOR_NO_SESSION",
                    "Send the supervisor a first message before opening another session.",
                ));
            };
            let row = messages
                .sessions()
                .open(NewSession {
                    session: format!("owner-{}", uuid::Uuid::new_v4()),
                    kind: SessionKind::Owner,
                    address: None,
                    title,
                    cwd: default.row.cwd,
                    choice: default.row.wanted,
                })
                .await
                .map_err(internal)?;
            Ok(json!({ "session": row.session }))
        }
        ChatOp::SupervisorChoose {
            session,
            agent,
            model,
            effort,
        } => {
            let choice = SessionChoice {
                agent,
                model,
                effort,
            };
            messages
                .sessions()
                .choose(&session, &choice)
                .await
                .map_err(|error| RequestFailure::new(&error.code, error.message))?;
            Ok(json!({}))
        }
        ChatOp::SupervisorPane { session, request } => {
            let pane: PaneRequest = serde_json::from_value(request.clone())
                .map_err(|error| RequestFailure::new("INVALID_REQUEST", error.to_string()))?;
            match pane_request(state, &messages, &surface, &session, pane, request).await {
                Ok(reply) => Ok(reply),
                Err(failure) => Ok(json!({
                    "status": 409,
                    "body": { "error": { "code": failure.code, "message": failure.message } },
                })),
            }
        }
        other => Err(RequestFailure::new(
            "INTERNAL",
            format!("{} is not a supervisor session op", other.name()),
        )),
    }
}

/// How [`store`] hands a message to the route.
enum Store<'a> {
    Queue,
    Steer,
    /// An edit: replaces the waiting message of this request id.
    Replace(&'a str),
}

/// Stores one message of the app: the files it names are checked and held for it first, and
/// given back when it is not stored. Only this session's files are locked meanwhile.
async fn store(
    messages: &Messages,
    surface: &Surface,
    session: &str,
    request_id: &str,
    text: &str,
    how: Store<'_>,
) -> Result<messages::Accepted, RequestFailure> {
    let _files = if files::names_files(text) {
        Some(files::lock(session).await)
    } else {
        None
    };
    let held = files::hold(messages, session, request_id, text).await?;
    let text = match files::agent_text(session, text).await {
        Ok(text) => text,
        Err(error) => {
            held.give_back(messages, request_id).await;
            return Err(error);
        }
    };
    let submission = surface.submission(session, request_id, &text);
    let stored = match how {
        Store::Queue => messages.submit(submission).await,
        Store::Steer => messages.steer(submission).await,
        Store::Replace(old) => messages.replace(old, &surface.sender(), submission).await,
    };
    if stored.is_err() {
        held.give_back(messages, request_id).await;
    }
    stored.map_err(refused)
}

/// Files are attached in the owner's own sessions only, never in a channel's or a person's.
async fn takes_files(messages: &Messages, session: &str) -> Result<(), RequestFailure> {
    match status_of(messages, session).await? {
        Some(status) if status.row.kind == SessionKind::Owner => Ok(()),
        None if session == DEFAULT_SESSION => Ok(()),
        _ => Err(RequestFailure::new(
            "FORBIDDEN",
            "files can be attached only in your own sessions",
        )),
    }
}

fn answered(data: Value) -> Value {
    json!({ "status": 200, "body": { "ok": true, "data": data } })
}

/// The composer of a supervisor session always queues and steers through the message route, and
/// its model is picked for the session, not typed into the pane.
fn set_composer(page: &mut Value) {
    let slash = page["composer"]["slashCommands"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    page["composer"] = json!({
        "models": null,
        "options": [],
        "slashCommands": slash,
        "followUp": { "queue": true, "steer": true },
    });
}

/// A session that has no pane yet: an empty conversation the first message starts.
fn empty_page() -> Value {
    let mut page = json!({
        "source": "omp-transcript",
        "availability": "notStarted",
        "turns": [],
        "hasMore": false,
        "generation": "no-pane",
    });
    set_composer(&mut page);
    page
}

async fn pane_request(
    state: &Arc<RemoteGatewayState>,
    messages: &Messages,
    surface: &Surface,
    session: &str,
    pane: PaneRequest,
    mut request: Value,
) -> Result<Value, RequestFailure> {
    let text = |key: &str| {
        pane.params[key]
            .as_str()
            .filter(|value| !value.trim().is_empty())
            .ok_or_else(|| RequestFailure::new("INVALID_REQUEST", format!("{key} is required")))
    };
    match pane.kind.as_str() {
        "submit" => {
            let accepted = store(
                messages,
                surface,
                session,
                &pane.request_id,
                text("text")?,
                Store::Steer,
            )
            .await?;
            Ok(answered(serde_json::to_value(accepted).map_err(internal)?))
        }
        "fileStage" => {
            takes_files(messages, session).await?;
            let ledger = reference_chat_staging_ledger(state);
            Ok(answered(
                files::stage(messages, ledger, session, &surface.client, &pane.params).await?,
            ))
        }
        "fileRemove" => {
            takes_files(messages, session).await?;
            Ok(answered(files::remove(session, &pane.params).await?))
        }
        "fileKeep" => {
            takes_files(messages, session).await?;
            Ok(answered(
                files::keep(session, &surface.client, &pane.params).await?,
            ))
        }
        "stop" => {
            let stopped = messages
                .stop(session, &surface.sender())
                .await
                .map_err(refused)?;
            Ok(answered(json!({ "requestId": stopped })))
        }
        "queue" => {
            match pane.params["action"].as_str().unwrap_or_default() {
                "list" => {}
                "enqueue" => {
                    store(
                        messages,
                        surface,
                        session,
                        &pane.request_id,
                        text("text")?,
                        Store::Queue,
                    )
                    .await?;
                }
                "remove" => {
                    messages
                        .cancel(text("id")?, &surface.sender())
                        .await
                        .map_err(refused)?;
                }
                // The new text and its files are checked first; the old message is cancelled
                // and the new one stored together, or neither.
                "edit" => {
                    let (old, replacement) = (text("id")?, text("text")?);
                    store(
                        messages,
                        surface,
                        session,
                        &pane.request_id,
                        replacement,
                        Store::Replace(old),
                    )
                    .await?;
                }
                "sendNow" => {
                    let id = text("id")?;
                    let queued = messages
                        .message(id)
                        .await
                        .map_err(refused)?
                        .filter(|message| message.session == session)
                        .ok_or_else(|| {
                            RequestFailure::new("NOT_FOUND", "that message is no longer queued")
                        })?;
                    messages
                        .cancel(id, &surface.sender())
                        .await
                        .map_err(refused)?;
                    store(
                        messages,
                        surface,
                        session,
                        &pane.request_id,
                        &queued.text,
                        Store::Steer,
                    )
                    .await?;
                }
                other => {
                    return Err(RequestFailure::new(
                        "UNSUPPORTED",
                        format!("the supervisor queue has no {other} action"),
                    ))
                }
            }
            let recent = messages.recent(session, RECENT).await.map_err(refused)?;
            Ok(answered(json!({ "rows": queue_rows(&recent) })))
        }
        "control" => Err(RequestFailure::new(
            "UNSUPPORTED",
            "Pick the agent and model in the session's header.",
        )),
        kind => {
            let status = status_of(messages, session).await?;
            let terminal = status
                .as_ref()
                .and_then(|status| status.terminal_session.clone());
            let Some(terminal) = terminal else {
                return match kind {
                    "history" => Ok(answered(empty_page())),
                    "prompt" => Ok(answered(json!({ "prompt": null, "screenRevision": null }))),
                    _ => Err(RequestFailure::new(
                        "TARGET_EXPIRED",
                        "this session has no running pane",
                    )),
                };
            };
            let identity = desktop_reference_chat_identity(state);
            request["target"] = json!({
                "hostId": identity.host_id,
                "ownerId": identity.owner_id,
                "epoch": identity.epoch,
                "backendSessionId": terminal,
            });
            if let Some(status) = &status {
                request["registryId"] = json!(status.row.current.agent);
            }
            let forwarded: DesktopReferenceChatRequest = serde_json::from_value(request)
                .map_err(|error| RequestFailure::new("INVALID_REQUEST", error.to_string()))?;
            let reply = desktop_reference_chat(state, forwarded).await;
            let mut value = serde_json::to_value(reply).map_err(internal)?;
            if kind == "history" && value["status"] == 200 {
                let body = &mut value["body"];
                if body.get("data").is_some() {
                    set_composer(&mut body["data"]);
                } else {
                    set_composer(body);
                }
            }
            Ok(value)
        }
    }
}

/// The messages not yet typed, as the composer's queue rows. The hub's own messages are not the
/// owner's to edit, so they are not rows.
fn queue_rows(recent: &[Message]) -> Vec<Value> {
    recent
        .iter()
        .filter(|message| !matches!(message.sender, Sender::Internal(_)))
        .filter_map(|message| {
            let state = match message.state {
                MessageState::Accepted => "queued",
                MessageState::Handed => "sending",
                _ => return None,
            };
            Some(json!({ "id": message.request_id, "text": message.text, "state": state }))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_composer_queues_steers_and_offers_no_typed_model() {
        let mut page =
            json!({ "composer": { "models": [{ "id": "a" }], "slashCommands": ["/x"] } });
        set_composer(&mut page);
        assert_eq!(page["composer"]["models"], Value::Null);
        assert_eq!(page["composer"]["slashCommands"], json!(["/x"]));
        assert_eq!(
            page["composer"]["followUp"],
            json!({ "queue": true, "steer": true })
        );
    }

    #[test]
    fn session_without_a_pane_reads_as_not_started() {
        let page = empty_page();
        assert_eq!(page["availability"], "notStarted");
        assert_eq!(page["turns"], json!([]));
        assert_eq!(page["composer"]["followUp"]["queue"], true);
    }
}
