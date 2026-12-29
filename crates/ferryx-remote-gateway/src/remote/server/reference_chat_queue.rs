//! A pane's queued chat messages: the daemon's send queue behind the reference-chat target
//! fence, so the desktop, a paired computer and a phone work on the same rows and the daemon
//! types them with no client open.

use super::agent_control_service::{publish_supervisor_changed, team_blocking, team_machine};
use super::*;
use crate::agent_control::send_queue::{
    ChatSend, QueuedSend, SendKind, SendQueueError, SendQueueStore, SendStatus,
};

#[derive(Debug, Deserialize)]
#[serde(
    tag = "action",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum ReferenceQueueParams {
    List,
    /// The row id is the envelope's request id.
    Enqueue {
        text: String,
        #[serde(default)]
        unconfirmed: bool,
        /// Moved from a client's old on-device queue: a staged file the host no longer knows
        /// does not keep the message there.
        #[serde(default)]
        migrated: bool,
    },
    Edit {
        id: String,
        text: String,
    },
    Remove {
        id: String,
    },
    SendNow {
        id: String,
    },
    /// Sends an unconfirmed row again, under the envelope's request id.
    Retry {
        id: String,
    },
}

/// The staged files a queued message holds: kept from deletion and from the age sweeps until the
/// queue removes them.
struct HeldFiles {
    keys: Vec<String>,
    files: Vec<(String, PathBuf)>,
}

impl HeldFiles {
    async fn hold(
        queue: &SendQueueStore,
        target: &reference_types::ReferenceTargetRef,
        text: &str,
        already: &[String],
        require: bool,
    ) -> Result<Self, ScopeError> {
        let runtime = reference_chat_runtime();
        let _staging = runtime.staging_sweep.read().await;
        let target_key = reference_types::reference_draft_key(target);
        let mut held = HeldFiles {
            keys: Vec::new(),
            files: Vec::new(),
        };
        {
            let mut staged = runtime.staged.lock();
            for (word, id) in staged_mentions(text) {
                if already.iter().any(|kept| kept == id)
                    || held.files.iter().any(|(kept, _)| kept == id)
                {
                    continue;
                }
                let key = reference_chat_staged_key(target, id);
                match staged.get(&key).filter(|entry| {
                    entry.target_key == target_key
                        && !entry.pending
                        && entry.mention_text.trim_end() == word
                }) {
                    Some(entry) => {
                        held.files.push((id.to_string(), entry.dir.clone()));
                        held.keys.push(key);
                    }
                    None if require => {
                        return Err(reference_chat_scope(
                            ScopeErrorCode::NotFound,
                            "a mentioned staged file is no longer available; nothing was queued",
                        ));
                    }
                    None => {}
                }
            }
            for key in &held.keys {
                if let Some(entry) = staged.get_mut(key) {
                    entry.referenced = true;
                }
            }
        }
        let dirs: Vec<PathBuf> = held.files.iter().map(|(_, dir)| dir.clone()).collect();
        let marked = team_blocking(move || {
            for dir in dirs {
                std::fs::write(dir.join(reference_files::REFERENCE_STAGING_HELD_MARKER), [])
                    .map_err(|error| {
                        reference_chat_scope(
                            ScopeErrorCode::Unsupported,
                            format!("a staged file could not be kept: {error}"),
                        )
                    })?;
            }
            Ok(())
        })
        .await;
        match marked {
            Ok(()) => Ok(held),
            Err(error) => {
                held.give_back(queue).await?;
                Err(error)
            }
        }
    }

    /// Returns the files to the draft when no row took them. A file a queued row also lists
    /// stays held.
    async fn give_back(mut self, queue: &SendQueueStore) -> Result<(), ScopeError> {
        let used = stored(queue, |queue| queue.dirs_in_use()).await?;
        {
            let mut staged = reference_chat_runtime().staged.lock();
            for key in &self.keys {
                if let Some(entry) = staged.get_mut(key) {
                    entry.referenced = used.contains(&entry.dir);
                }
            }
        }
        self.files.retain(|(_, dir)| !used.contains(dir));
        team_blocking(move || {
            for (_, dir) in self.files {
                match std::fs::remove_file(dir.join(reference_files::REFERENCE_STAGING_HELD_MARKER))
                {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => {
                        tracing::warn!(dir = %dir.display(), %error, "a staged file stays held");
                    }
                }
            }
            Ok(())
        })
        .await
    }
}

fn queue_error(error: SendQueueError) -> ScopeError {
    let code = match error {
        SendQueueError::InvalidRequest => ScopeErrorCode::InvalidRequest,
        SendQueueError::RequestConflict => ScopeErrorCode::RequestConflict,
        _ => ScopeErrorCode::Unsupported,
    };
    reference_chat_scope(code, format!("the message was not queued: {error}"))
}

async fn stored<T: Send + 'static>(
    queue: &SendQueueStore,
    work: impl FnOnce(SendQueueStore) -> Result<T, SendQueueError> + Send + 'static,
) -> Result<T, ScopeError> {
    let queue = queue.clone();
    team_blocking(move || work(queue).map_err(queue_error)).await
}

/// The rows a pane's chat shows: everything still waiting, everything unconfirmed, and the chat
/// messages that failed.
fn visible(row: &QueuedSend) -> Option<serde_json::Value> {
    if !matches!(row.kind, SendKind::UserMessage) {
        return None;
    }
    let (state, reason) = match &row.status {
        SendStatus::Queued { reason } => ("queued", Some(reason.wire().to_string())),
        SendStatus::Dispatching { .. } => ("sending", None),
        SendStatus::Unknown { code, .. } => ("unknown", Some(code.clone())),
        SendStatus::Failed { code, .. } if row.chat => ("failed", Some(code.clone())),
        SendStatus::Failed { .. } | SendStatus::Sent { .. } | SendStatus::Cancelled => return None,
    };
    Some(serde_json::json!({
        "id": row.request_id,
        "text": row.text,
        "state": state,
        "reason": reason,
    }))
}

fn gone() -> ScopeError {
    reference_chat_scope(
        ScopeErrorCode::ControlConflict,
        "that queued message has already moved on",
    )
}

/// POST /api/v1/reference-chat/{sessionId}/queue
pub async fn reference_chat_queue(
    State(state): State<Arc<RemoteGatewayState>>,
    AxumPath(session_id): AxumPath<String>,
    request: axum::extract::Request,
) -> Response {
    let (headers, body) = match reference_chat_mutation_body::<
        ReferenceChatMutation<ReferenceQueueParams>,
    >(request, &state)
    .await
    {
        Ok(parsed) => parsed,
        Err(response) => return response.into(),
    };
    // Reading and discarding outlive the pane; everything that could type needs it running.
    let context = match body.params {
        ReferenceQueueParams::List | ReferenceQueueParams::Remove { .. } => {
            reference_chat_mutation_identity(&state, &headers, &session_id, &body).await
        }
        _ => reference_chat_mutation_context(&state, &headers, &session_id, &body).await,
    };
    let (device, target) = match context {
        Ok(context) => context,
        Err(response) => return response.into(),
    };
    // A view-only device may read the queue, never change it.
    if device.permission != DevicePermission::Control
        && !matches!(body.params, ReferenceQueueParams::List)
    {
        return reference_chat_error(
            ScopeErrorCode::Forbidden,
            "a view-only device cannot type into a pane",
        );
    }
    // The owner's socket has no paired device to re-check when the row is typed later.
    let submitted_by = DESKTOP_REFERENCE_TRUST
        .try_with(|_| ())
        .is_err()
        .then(|| device.id.clone());
    let request_id = body.request_id.clone();
    // Its own task: a caller that disconnects must not leave files held for no row.
    let transaction = ferryx_foundation::task::spawn(async move {
        apply(&state, &session_id, &target, submitted_by, body).await
    });
    match transaction.await {
        Ok(Ok(rows)) => reference_chat_result_ok(&request_id, serde_json::json!({ "rows": rows })),
        Ok(Err(error)) => reference_chat_result_failure(&request_id, &error),
        Err(_) => reference_chat_error(
            ScopeErrorCode::OperationOutcomeUnknown,
            "the queue task did not finish",
        ),
    }
}

async fn apply(
    state: &Arc<RemoteGatewayState>,
    session_id: &str,
    target: &reference_types::ReferenceTargetRef,
    submitted_by: Option<String>,
    body: ReferenceChatMutation<ReferenceQueueParams>,
) -> Result<Vec<serde_json::Value>, ScopeError> {
    // One change at a time: holding a file and queueing the row that lists it must not be split
    // by another request giving the same file back.
    static CHANGES: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _change = CHANGES.lock().await;
    let team = team_machine(state).await?;
    // The conversation the host knows guards a row whose sender does not know it yet.
    let host_conversation = state.machine_services.as_ref().and_then(|services| {
        services
            .sessions
            .session_provider_session(session_id)
            .map(|conversation| conversation.id)
    });
    let queue = team.worker.store();
    let now = reference_input::SystemReferenceClock.now_ms();
    let session = session_id.to_string();
    let request_id = body.request_id;
    let changed = !matches!(body.params, ReferenceQueueParams::List);
    match body.params {
        ReferenceQueueParams::List => {}
        ReferenceQueueParams::Enqueue {
            text,
            unconfirmed,
            migrated,
        } => {
            let registry = body
                .registry_id
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty());
            let id = request_id.clone();
            let existing = stored(queue, move |queue| queue.get(&id)).await?;
            // A message already sent keeps its record after its row is gone: asking again for it
            // returns its outcome and never queues it a second time.
            let sent_before = match &existing {
                Some(_) => false,
                None => {
                    match agent_control_service::turns::recorded_message(state, &request_id).await?
                    {
                        Some((pane, sent)) if pane != session || sent != text => {
                            return Err(queue_error(SendQueueError::RequestConflict));
                        }
                        Some(_) => true,
                        None => false,
                    }
                }
            };
            // A repeat of a queued request changes nothing and holds nothing more. The same id with
            // other text (or for another pane) goes on to be refused as a conflict.
            if !sent_before
                && existing.is_none_or(|row| row.session_id != session || row.text != text)
            {
                if !unconfirmed {
                    agent_control_service::typing_gate::refuse_no_agent(
                        state, session_id, registry,
                    )?;
                }
                let held = HeldFiles::hold(queue, target, &text, &[], !migrated).await?;
                let (attachment_ids, staged_dirs) = held.files.iter().cloned().unzip();
                // The conversation and agent the pane shows now are what the row is meant for:
                // it is never bound later to a conversation an agent started after it.
                let bus_conversation = state.agent_events.provider_session_id(session_id);
                let send = ChatSend {
                    request_id: request_id.clone(),
                    session_id: session.clone(),
                    text,
                    expected_conversation_id: body
                        .provider_session_id
                        .or(host_conversation)
                        .or(bus_conversation),
                    registry_id: registry.map(str::to_string),
                    attachment_ids,
                    staged_dirs,
                    unconfirmed,
                    agent_mark: state.agent_events.agent_mark(session_id),
                };
                if let Err(error) = stored(queue, move |queue| {
                    queue.enqueue_chat(send, submitted_by, now)
                })
                .await
                {
                    held.give_back(queue).await?;
                    return Err(error);
                }
            }
        }
        ReferenceQueueParams::Edit { id, text } => {
            let row_id = id.clone();
            let row = stored(queue, move |queue| queue.get(&row_id))
                .await?
                .filter(|row| row.session_id == session)
                .ok_or_else(gone)?;
            let held = HeldFiles::hold(queue, target, &text, &row.attachment_ids, true).await?;
            let added = held.files.clone();
            let owner = session.clone();
            let edited = stored(queue, move |queue| {
                queue.edit_text(&owner, &id, &text, added, now)
            })
            .await;
            match edited {
                Ok(Some(_)) => {}
                Ok(None) => {
                    held.give_back(queue).await?;
                    return Err(gone());
                }
                Err(error) => {
                    held.give_back(queue).await?;
                    return Err(error);
                }
            }
        }
        // Removing or retrying an unknown send settles only that send: whatever the pane's input
        // box really holds is left to the draft tracker, so a real draft is never cleared.
        ReferenceQueueParams::Remove { id } => {
            let owner = session.clone();
            stored(queue, move |queue| queue.cancel(&owner, &id, now))
                .await?
                .ok_or_else(gone)?;
        }
        ReferenceQueueParams::SendNow { id } => {
            let owner = session.clone();
            stored(queue, move |queue| queue.send_now(&owner, &id, now))
                .await?
                .ok_or_else(gone)?;
        }
        ReferenceQueueParams::Retry { id } => {
            let owner = session.clone();
            let new_id = request_id.clone();
            stored(queue, move |queue| {
                queue.retry_unknown(&owner, &id, &new_id, now)
            })
            .await?
            .ok_or_else(gone)?;
        }
    }
    if changed {
        team.worker.poke(session_id);
        publish_supervisor_changed(state, serde_json::json!({ "sessionId": session_id }));
    }
    let rows = stored(queue, |queue| queue.rows()).await?;
    Ok(rows
        .iter()
        .filter(|row| row.session_id == session_id)
        .filter_map(visible)
        .collect())
}

/// A direct send whose outcome is unknown, to be kept as a row of its pane's queue.
pub(crate) struct UnknownSend {
    pub session_id: String,
    pub request_id: String,
    pub text: String,
    pub expected_conversation_id: Option<String>,
    pub registry_id: Option<String>,
}

/// Keeps a direct send whose outcome is unknown as an unknown row: the chat shows it, it holds
/// every later row of the pane, and the person removes or retries it. Its files stay with the
/// submit that referenced them; the row is never typed as it stands.
pub(crate) async fn hold_unknown_send(
    state: &Arc<RemoteGatewayState>,
    send: UnknownSend,
) -> Result<(), ScopeError> {
    let team = team_machine(state).await?;
    let session = send.session_id.clone();
    let row = ChatSend {
        request_id: send.request_id,
        session_id: send.session_id,
        text: send.text,
        expected_conversation_id: send.expected_conversation_id,
        registry_id: send.registry_id,
        attachment_ids: Vec::new(),
        staged_dirs: Vec::new(),
        unconfirmed: true,
        agent_mark: state.agent_events.agent_mark(&session),
    };
    let now = reference_input::SystemReferenceClock.now_ms();
    stored(team.worker.store(), move |queue| {
        queue.enqueue_chat(row, None, now)
    })
    .await?;
    publish_supervisor_changed(state, serde_json::json!({ "sessionId": session }));
    Ok(())
}
