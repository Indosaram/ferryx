//! Tauri commands for the structured agent chat mode (lane G1, chat-t3-parity plan).
//!
//! One command, [`cmd_structured_chat`], mirrors the HTTP routes under
//! `/api/v1/structured-chat/` op by op, exactly the way `ipc/reference_chat.rs` mirrors its
//! routes through a single `cmd_desktop_reference_chat`. The commands run against the same
//! process-local [`StructuredChatStore`] the gateway routes use: whichever process hosts the
//! gateway owns the provider processes, so a session started over HTTP survives a GUI restart
//! and vice versa. Remote clients keep using the HTTP routes; these commands exist for the
//! desktop surface and tests.
//!
//! Request shape: `{op, sessionId?, body?}` with `body` the same JSON the HTTP route takes.
//!
//! [`cmd_paired_structured_chat`] carries the same request for a session that runs on a paired
//! host: this computer's daemon forwards it to that host's own route, so the provider process
//! runs where the pane's agent and working directory are.

use std::sync::Arc;

use serde_json::Value;

use crate::daemon::protocol::{DaemonRequest, DaemonResponse, StructuredChatRoute};
use crate::ipc::error::{IpcError, IpcErrorCode};
use crate::structured_chat::store::StructuredChatStore;
use crate::structured_chat::{
    ApprovalBody, CompactBody, CreateSessionBody, EditMessageBody, ExtensionUiResponseBody,
    ForkBody, ModelPreferencesBody, NavigateTreeBody, RenameSessionBody, RollbackBody,
    SessionSettings, SteerBody, StructuredChatError, StructuredChatRequest, TurnBody,
};

async fn store() -> Result<&'static Arc<StructuredChatStore>, StructuredChatError> {
    // Both surfaces share one store per process; the gateway opens it on its first route and
    // the GUI opens it here on its first command. `open` replays any journals, so sessions a
    // previous process owned come back as `ended` and resume on the next turn.
    static STORE: tokio::sync::OnceCell<Arc<StructuredChatStore>> =
        tokio::sync::OnceCell::const_new();
    STORE.get_or_try_init(StructuredChatStore::open).await
}

#[tauri::command]
pub async fn cmd_structured_chat(
    request: StructuredChatRequest,
) -> Result<Value, crate::ipc::IpcError> {
    let store = store().await.map_err(|error| {
        crate::ipc::IpcError::new(
            crate::ipc::IpcErrorCode::from_code_str(error.code()),
            format!("{}: {}", error.code(), error.message()),
        )
    })?;
    let session_id = request.session_id.as_deref().unwrap_or_default();
    match request.op.as_str() {
        "createSession" => {
            let body: CreateSessionBody = parse_body(request.body)?;
            to_ok(store.create_session(&body).await)
        }
        "listSessions" => Ok(serde_json::json!({ "sessions": store.list_sessions().await })),
        "turn" => {
            let body: TurnBody = parse_body(request.body)?;
            to_ok(
                store
                    .start_turn(session_id, &body)
                    .await
                    .map(|seq| serde_json::json!({ "seq": seq })),
            )
        }
        "history" => {
            let query = crate::structured_chat::store::HistoryQuery {
                after: request
                    .body
                    .as_ref()
                    .and_then(|b| b.get("after"))
                    .and_then(Value::as_u64),
                before: request
                    .body
                    .as_ref()
                    .and_then(|b| b.get("before"))
                    .and_then(Value::as_u64),
                limit: request
                    .body
                    .as_ref()
                    .and_then(|b| b.get("limit"))
                    .and_then(Value::as_u64)
                    .map(|limit| limit as usize),
            };
            to_ok(store.history(session_id, &query).await.and_then(|page| {
                serde_json::to_value(page)
                    .map_err(|error| StructuredChatError::Provider(error.to_string()))
            }))
        }
        "events" => {
            let after = request
                .body
                .as_ref()
                .and_then(|b| b.get("after"))
                .and_then(Value::as_u64)
                .unwrap_or(0);
            to_ok(
                store
                    .wait_for_events(session_id, after)
                    .await
                    .map(|parts| serde_json::json!({ "parts": parts })),
            )
        }
        "steer" => {
            let body: SteerBody = parse_body(request.body)?;
            to_ok(
                store
                    .steer(session_id, &body)
                    .await
                    .map(|seq| serde_json::json!({ "seq": seq })),
            )
        }
        "interrupt" => to_ok(ok_after(store.interrupt(session_id).await)),
        "rollback" => {
            let body: RollbackBody = parse_body(request.body)?;
            to_ok(ok_after(
                store
                    .rollback_turns(session_id, body.turns, body.revert_files)
                    .await,
            ))
        }
        "approve" => {
            let request_id = request
                .body
                .as_ref()
                .and_then(|b| b.get("requestId"))
                .and_then(Value::as_str)
                .map(str::to_owned);
            let body: ApprovalBody = parse_body(request.body)?;
            let request_id = request_id.unwrap_or_default();
            to_ok(ok_after(
                store
                    .answer_approval(session_id, &request_id, body.decision)
                    .await,
            ))
        }
        "settings" => {
            let body: SessionSettings = parse_body(request.body)?;
            to_ok(store.update_settings(session_id, &body).await)
        }
        "capabilities" => to_ok(store.capabilities(session_id).await),
        "clear" => to_ok(
            store
                .clear(session_id)
                .await
                .map(|seq| serde_json::json!({ "seq": seq })),
        ),
        "compact" => {
            let body: CompactBody = request
                .body
                .map(|v| parse_body(Some(v)))
                .transpose()?
                .unwrap_or_default();
            to_ok(ok_after(
                store
                    .compact_with_instructions(session_id, body.custom_instructions.as_deref())
                    .await,
            ))
        }
        "resume" => to_ok(ok_after(store.resume(session_id).await)),
        "commands" => to_ok(
            store
                .commands(session_id)
                .await
                .map(|commands| serde_json::json!({ "commands": commands })),
        ),
        "answerExtensionUi" => {
            let request_id = request
                .body
                .as_ref()
                .and_then(|b| b.get("requestId"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let body: ExtensionUiResponseBody = parse_body(request.body)?;
            to_ok(ok_after(
                store
                    .answer_extension_ui(session_id, &request_id, body)
                    .await,
            ))
        }
        "tree" => to_ok(store.tree(session_id).await),
        "navigateTree" => {
            let body: NavigateTreeBody = parse_body(request.body)?;
            to_ok(ok_after(store.navigate_tree(session_id, &body).await))
        }
        "fork" => {
            let body: ForkBody = parse_body(request.body)?;
            to_ok(store.fork(session_id, &body.entry_id).await)
        }
        "clone" => to_ok(store.clone_session(session_id).await),
        "editMessage" => {
            let body: EditMessageBody = parse_body(request.body)?;
            to_ok(ok_after(store.edit_message(session_id, &body).await))
        }
        "rename" => {
            let body: RenameSessionBody = parse_body(request.body)?;
            to_ok(ok_after(store.rename_session(session_id, &body.name).await))
        }
        "stats" => to_ok(store.stats(session_id).await),
        "reload" => to_ok(ok_after(store.reload(session_id).await)),
        "media" => {
            let tool_call_id = request
                .body
                .as_ref()
                .and_then(|b| b.get("toolCallId"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let content_index = request
                .body
                .as_ref()
                .and_then(|b| b.get("contentIndex"))
                .and_then(Value::as_u64)
                .unwrap_or(0) as u32;
            to_ok(
                store
                    .get_media(session_id, &tool_call_id, content_index)
                    .await,
            )
        }
        "clearQueue" => to_ok(ok_after(store.clear_queue(session_id).await)),
        "modelPreferences" => {
            let body: ModelPreferencesBody = parse_body(request.body)?;
            to_ok(ok_after(
                store.set_model_preferences(session_id, &body).await,
            ))
        }
        "closeSession" => to_ok(ok_after(store.close_session(session_id).await)),
        other => Err(crate::ipc::IpcError::new(
            crate::ipc::IpcErrorCode::InvalidArgument,
            format!("unknown structured-chat op {other}"),
        )),
    }
}

/// Runs one Structured Chat op on the paired host that owns the session.
///
/// `route` is `{pane: {backendSessionId}}` for `openForPane` and `{host: {hostId}}` for every
/// later op. The daemon forwards each op once on a fresh connection: a mutation whose reply was
/// lost is `OPERATION_OUTCOME_UNKNOWN`, never resent, whether the owner's reply or this
/// computer's daemon reply was the one lost.
#[tauri::command]
pub async fn cmd_paired_structured_chat(
    daemon: tauri::State<'_, Arc<crate::daemon::DaemonClient>>,
    route: StructuredChatRoute,
    request: StructuredChatRequest,
) -> Result<Value, IpcError> {
    let mutates = crate::remote::structured_chat_forward::op_mutates(&request.op);
    let response = daemon
        .send_pane_chat_forward(DaemonRequest::StructuredChatForward { route, request })
        .await
        .map_err(|error| forward_transport_failure(mutates, error))?;
    paired_reply(response)
}

/// The daemon that forwards the op did not answer. A mutation it may already have forwarded is
/// an unknown outcome, so the surface never offers it as a plain failed send; a read keeps the
/// transport error and is simply asked again.
fn forward_transport_failure(mutates: bool, error: IpcError) -> IpcError {
    if !mutates || !crate::daemon::client::delivery_outcome_unknown(&error) {
        return error;
    }
    let failure = IpcError::new(
        IpcErrorCode::OperationOutcomeUnknown,
        format!(
            "the owning host may already have applied this request; it was not sent again ({})",
            error.message
        ),
    );
    match error.details {
        Some(details) => failure.with_details(details),
        None => failure,
    }
}

/// The owner's 2xx body, or its refusal as an `IpcError` that keeps the owner's own code and
/// `details` (which the daemon extends with `hostId`, `hostLabel` and, when known, `cause`).
fn paired_reply(response: DaemonResponse) -> Result<Value, IpcError> {
    let (status, body) = match response {
        DaemonResponse::StructuredChatForwardOk { status, body, .. } => (status, body),
        other => return Err(crate::ipc::reference_chat::daemon_failure(other)),
    };
    if (200..300).contains(&status) {
        return Ok(body);
    }
    let error = body.get("error");
    let field = |name: &str| {
        error
            .and_then(|error| error.get(name))
            .and_then(Value::as_str)
    };
    let code = field("code").unwrap_or(if status == 404 {
        "NOT_FOUND"
    } else {
        "PAIRED_HOST_REMOTE_ERROR"
    });
    let message = field("message").map_or_else(
        || format!("the owning host refused the request ({status})"),
        str::to_owned,
    );
    let failure = IpcError::new(IpcErrorCode::from_code_str(code), message);
    match error.and_then(|error| error.get("details")) {
        Some(details) if !details.is_null() => Err(failure.with_details(details.clone())),
        _ => Err(failure),
    }
}

fn parse_body<B: serde::de::DeserializeOwned>(
    body: Option<Value>,
) -> Result<B, crate::ipc::IpcError> {
    serde_json::from_value(body.unwrap_or(Value::Null)).map_err(|error| {
        crate::ipc::IpcError::new(
            crate::ipc::IpcErrorCode::InvalidArgument,
            format!("malformed structured-chat body: {error}"),
        )
    })
}

fn ok_after(result: Result<(), StructuredChatError>) -> Result<Value, StructuredChatError> {
    result.map(|_| serde_json::json!({ "ok": true }))
}

fn to_ok<T: serde::Serialize>(result: Result<T, StructuredChatError>) -> Result<Value, IpcError> {
    result
        .and_then(|value| {
            serde_json::to_value(value)
                .map_err(|error| StructuredChatError::Provider(error.to_string()))
        })
        .map_err(|error| {
            let code = match error {
                StructuredChatError::NotFound => IpcErrorCode::SessionNotFound,
                StructuredChatError::Conflict(_) | StructuredChatError::Unsupported(_) => {
                    IpcErrorCode::ControlConflict
                }
                StructuredChatError::InvalidRequest(_) | StructuredChatError::Provider(_) => {
                    IpcErrorCode::InternalError
                }
            };
            IpcError::new(code, format!("{}: {}", error.code(), error.message()))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_paired_owner_refusal_keeps_its_own_code_and_details() {
        let refused = paired_reply(DaemonResponse::StructuredChatForwardOk {
            host_id: "host-1".into(),
            status: 410,
            body: serde_json::json!({ "error": {
                "code": "TARGET_EXPIRED",
                "message": "the pane names daemon incarnation 3",
                "details": { "hostId": "host-1", "hostLabel": "studio", "cause": "expired" },
            } }),
        })
        .unwrap_err();
        let wire = serde_json::to_value(&refused).unwrap();
        assert_eq!(wire["code"], "TARGET_EXPIRED");
        assert_eq!(wire["message"], "the pane names daemon incarnation 3");
        assert_eq!(wire["details"]["cause"], "expired");
        assert_eq!(wire["details"]["hostLabel"], "studio");

        // A refusal named by one of this enum's own codes still serializes that code.
        let unknown = paired_reply(DaemonResponse::StructuredChatForwardOk {
            host_id: "host-1".into(),
            status: 409,
            body: serde_json::json!({ "error": { "code": "OPERATION_OUTCOME_UNKNOWN" } }),
        })
        .unwrap_err();
        assert_eq!(unknown.code, IpcErrorCode::OperationOutcomeUnknown);
        assert!(unknown.details.is_none());

        // A body that names no code is still a failure, never an empty success.
        let bare = paired_reply(DaemonResponse::StructuredChatForwardOk {
            host_id: "host-1".into(),
            status: 502,
            body: serde_json::Value::String("bad gateway".into()),
        })
        .unwrap_err();
        assert_eq!(bare.code, IpcErrorCode::PairedHostRemoteError);
    }

    #[test]
    fn a_paired_success_is_the_owners_body_and_a_daemon_error_stays_an_error() {
        let body = serde_json::json!({ "hostId": "host-1", "sessionId": "sc-1", "cwdLabel": "." });
        let ok = paired_reply(DaemonResponse::StructuredChatForwardOk {
            host_id: "host-1".into(),
            status: 200,
            body: body.clone(),
        })
        .unwrap();
        assert_eq!(ok, body);
        let refused = paired_reply(DaemonResponse::Error {
            message: "refused".into(),
            code: None,
            details: None,
        })
        .unwrap_err();
        assert_eq!(refused.code, IpcErrorCode::InternalError);

        // A daemon older than the forward is never sent it (`send_pane_chat_forward`); its
        // refusal keeps the named cause through the transport mapping, even for a mutation.
        let older =
            forward_transport_failure(true, crate::daemon::client::local_daemon_too_old_for_chat());
        assert_eq!(older.code, IpcErrorCode::DaemonUpgradeRequired);
        assert_eq!(
            older.details.unwrap()["cause"],
            crate::daemon::client::LOCAL_DAEMON_TOO_OLD_CAUSE
        );
    }

    #[test]
    fn a_lost_reply_to_a_forwarded_mutation_is_an_unknown_outcome() {
        use crate::remote::structured_chat_forward::op_mutates;
        let lost = || {
            let details = serde_json::json!({ "type": "ambiguousDelivery" });
            IpcError::new(IpcErrorCode::IoError, "connection reset").with_details(details)
        };
        for op in ["turn", "steer", "approve", "closeSession", "openForPane"] {
            assert!(op_mutates(op), "{op} mutates");
        }
        let unknown = forward_transport_failure(true, lost());
        assert_eq!(unknown.code, IpcErrorCode::OperationOutcomeUnknown);
        assert_eq!(unknown.details.unwrap()["type"], "ambiguousDelivery");

        // The daemon's own unknown-outcome answer stays one.
        let answered = IpcError::new(IpcErrorCode::OperationOutcomeUnknown, "lost");
        let answered = forward_transport_failure(true, answered);
        assert_eq!(answered.code, IpcErrorCode::OperationOutcomeUnknown);

        // A read keeps the transport error: asking again is safe.
        for op in ["history", "events", "listSessions", "media"] {
            assert!(!op_mutates(op), "{op} is a read");
        }
        let read = forward_transport_failure(false, lost());
        assert_eq!(read.code, IpcErrorCode::IoError);

        // A mutation that never reached the daemon is a plain failure.
        let refused = IpcError::new(IpcErrorCode::HostUnavailable, "no daemon");
        let refused = forward_transport_failure(true, refused);
        assert_eq!(refused.code, IpcErrorCode::HostUnavailable);

        // An op the table does not name is treated as a mutation.
        assert!(op_mutates("somethingNew"));
    }

    #[test]
    fn ok_after_maps_success_and_failure() {
        let ok = ok_after(Ok(())).unwrap();
        assert_eq!(ok, serde_json::json!({"ok": true}));
        let error = ok_after(Err(StructuredChatError::Unsupported(
            "COMPACT_UNSUPPORTED: none".into(),
        )))
        .unwrap_err();
        assert_eq!(error.code(), "COMPACT_UNSUPPORTED");
    }

    #[test]
    fn request_bodies_deserialize_camel_case() {
        let request: StructuredChatRequest = serde_json::from_value(serde_json::json!({
            "op": "turn",
            "sessionId": "s-1",
            "body": {"text": "hi", "attachments": [{"path": "/tmp/a.png"}]}
        }))
        .unwrap();
        assert_eq!(request.op, "turn");
        assert_eq!(request.session_id.as_deref(), Some("s-1"));
        let body: TurnBody = serde_json::from_value(request.body.unwrap()).unwrap();
        assert_eq!(body.text, "hi");
        assert_eq!(body.attachments.unwrap()[0].path, "/tmp/a.png");
    }
}
