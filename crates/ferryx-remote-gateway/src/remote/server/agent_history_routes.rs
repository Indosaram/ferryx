//! Agent history and remote conversation reads.

use super::*;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentHistoryQuery {
    pub limit: Option<usize>,
    /// `before` is accepted as an alias, the usual name for a backwards page cursor. Serde drops
    /// unknown keys silently, so `?before=<n>` used to return the newest page again.
    #[serde(alias = "before")]
    pub cursor: Option<usize>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentHistoryResponse {
    pub session_id: String,
    pub items: Vec<crate::agent_transcript::ConversationMessage>,
    pub next_cursor: Option<usize>,
    pub partial: bool,
    pub warnings: Vec<String>,
}

/// Reads a paired host's transcript for a remote session.
///
/// Returns `(messages, malformed, truncated)`. `truncated` is true when the host sent only a bounded
/// tail, which means the returned ordinals are window-relative and the conversation is longer than
/// what was delivered - the caller must surface that rather than imply the window is the whole
/// history.
///
/// The session's own store entry carries its host, remote home and project path, so no path is ever
/// taken from the client. Local sessions never reach here: the caller falls through only when the
/// local lookup found no transcript. Windows hosts return not-found rather than a guessed slug.
pub async fn read_remote_conversation(
    state: &Arc<RemoteGatewayState>,
    session_id: &str,
    limit: usize,
    before: Option<usize>,
    guess_floor: Option<std::time::SystemTime>,
) -> Result<
    (
        Vec<crate::agent_transcript::ConversationMessage>,
        usize,
        bool,
    ),
    String,
> {
    let not_found = || "TRANSCRIPT_NOT_FOUND".to_string();
    let Some(services) = state.machine_services.clone() else {
        return Err(not_found());
    };
    let store = services.sessions.remote_sessions_store_path().to_path_buf();
    let raw = ferryx_foundation::blocking::run_blocking(move || {
        std::fs::read_to_string(store)
            .map_err(|e| ferryx_foundation::ipc_error::IpcError::internal(e.to_string()))
    })
    .await
    .map_err(|_| not_found())?;
    let target = crate::agent_transcript::remote_target_from_store(&raw, session_id)
        .ok_or_else(not_found)?;
    let host: crate::ssh::SshHost = serde_json::from_value(target.host).map_err(|_| not_found())?;
    let dir = target.dir;

    // The transcript is megabytes (a real one measured 11 MB over 3730 lines), and the client polls
    // every few seconds, so the wire must not carry the whole file. `limit` messages at roughly 4 KiB
    // each is a generous ceiling; the remote side reports the file's true size on the first line and
    // then sends only the tail, dropping the partial first line so the parser never sees a truncated
    // record. The reported size is what lets the caller say honestly whether history was cut.
    // This read is a newest-in-folder guess too. The age is relative, so the hosts' clocks need
    // not agree.
    let floor = guess_floor.ok_or_else(not_found)?;
    let age_filter = match floor.duration_since(std::time::UNIX_EPOCH) {
        Ok(since) if !since.is_zero() => {
            let minutes = floor.elapsed().map_or(1, |age| age.as_secs() / 60 + 1);
            format!("[ -n \"$f\" ] && [ -z \"$(find \"$f\" -mmin -{minutes})\" ] && f=; ")
        }
        _ => String::new(),
    };
    let budget = limit.saturating_mul(4096).clamp(64 * 1024, 4 * 1024 * 1024);
    let script = format!(
        "d={dir}; f=$(ls -t \"$d\"/*.jsonl 2>/dev/null | head -n 1); \
         {age_filter}\
         if [ -n \"$f\" ]; then \
           n=$(wc -c < \"$f\"); printf '%s\\n' \"$n\"; \
           if [ \"$n\" -gt {budget} ]; then tail -c {budget} \"$f\" | tail -n +2; else cat -- \"$f\"; fi; \
         fi",
        dir = crate::ssh::direct::quote_posix(&dir),
        budget = budget,
    );
    let command = format!("sh -c {}", crate::ssh::direct::quote_posix(&script));
    let plan = crate::ssh::direct::ssh_plan(&host, command, false).map_err(|_| not_found())?;
    let bytes = crate::ssh::direct::bounded_output_with_limit(
        &plan,
        std::time::Duration::from_secs(15),
        budget + 4096,
    )
    .await
    .map_err(|_| not_found())?;
    if bytes.is_empty() {
        return Err(not_found());
    }

    let (true_bytes, body) =
        crate::agent_transcript::split_remote_size_line(&bytes).ok_or_else(not_found)?;
    let truncated = true_bytes > budget;
    if body.is_empty() {
        return Err(not_found());
    }
    let (items, malformed) =
        crate::agent_transcript::read_conversation_from_bytes(body, limit, before);
    Ok((items, malformed, truncated))
}

/// One history page of a session whose transcript lives on its paired SSH host.
///
/// The store is located on that host the way its own gateway would: the provider record's
/// transcript path when the daemon has one, else the provider session's own file in the project's
/// `.omo` session directory (both derived from the session's store entry, never from the client).
/// The newest bounded tail is read over SSH and paged by the same reader the local path uses, so
/// the page, its cursor and its generation follow one contract. A host or reader that cannot be
/// read this way answers the pane's own output, disclosed as such, instead of an error.
pub async fn reference_chat_remote_history_page(
    state: &Arc<RemoteGatewayState>,
    identity: &reference_history::ReferenceHistoryIdentity,
    limit: usize,
    cursor: Option<&reference_types::ReferenceHistoryCursor>,
) -> Result<
    (
        reference_history::ReferenceHistoryStream,
        reference_types::ReferenceHistoryPage,
    ),
    ScopeError,
> {
    let (stream, window_start, body) =
        match reference_chat_remote_history_bytes(state, identity).await {
            Ok(read) => read,
            Err(reason) => {
                let stream = reference_history::remote_reference_scrollback_stream(
                    identity,
                    format!("{reason}; showing this pane's own output"),
                );
                (stream, 0, Vec::new())
            }
        };
    let page = reference_history::reference_history_page_from_window(
        &stream,
        identity,
        window_start,
        &body,
        limit,
        cursor,
    )?;
    Ok((stream, page))
}

/// The newest bytes of a paired SSH pane's transcript and where they start in it, or why they
/// cannot be read.
pub async fn reference_chat_remote_history_bytes(
    state: &Arc<RemoteGatewayState>,
    identity: &reference_history::ReferenceHistoryIdentity,
) -> Result<(reference_history::ReferenceHistoryStream, u64, Vec<u8>), &'static str> {
    let kind = identity.native_kind();
    #[derive(Clone, Copy)]
    enum SshReadableMode {
        TailReadable,
        BoundedFullFile,
    }
    let (read_mode, budget) = match reference_history::remote_ssh_history_read_mode(kind) {
        reference_history::RemoteSshHistoryReadMode::Unavailable => {
            return Err("this agent's transcript on the paired host has no remote reader");
        }
        reference_history::RemoteSshHistoryReadMode::RequiresDaemonForwarding => {
            return Err(
                "this agent's database/projected store on the paired host cannot be streamed over raw SSH; pair the host with ferryx-cli for full history",
            );
        }
        reference_history::RemoteSshHistoryReadMode::TailReadable => (
            SshReadableMode::TailReadable,
            reference_history::REFERENCE_HISTORY_MAX_BYTES,
        ),
        reference_history::RemoteSshHistoryReadMode::BoundedFullFile => (
            SshReadableMode::BoundedFullFile,
            reference_history::REMOTE_SSH_MAX_PI_BYTES,
        ),
    };
    let session_id = identity.target.target.backend_session_id.clone();
    let Some(services) = state.machine_services.clone() else {
        return Err("the paired host's session record is unavailable");
    };
    let store = services.sessions.remote_sessions_store_path().to_path_buf();
    let raw = ferryx_foundation::blocking::run_blocking(move || {
        std::fs::read_to_string(store)
            .map_err(|e| ferryx_foundation::ipc_error::IpcError::internal(e.to_string()))
    })
    .await
    .unwrap_or_default();
    let Some(target) = crate::agent_transcript::remote_target_from_store(&raw, &session_id) else {
        return Err("the paired host's transcript directory is unknown");
    };
    let Ok(host) = serde_json::from_value::<crate::ssh::SshHost>(target.host) else {
        return Err("the paired host's address is unreadable");
    };
    let named = identity
        .provider_transcript_path
        .as_ref()
        .and_then(|path| path.to_str())
        .filter(|path| path.starts_with('/') && !path.contains('\n'))
        .map(str::to_owned);
    let provider = identity
        .provider_session_id()
        .or(identity.agent_session_id.as_deref())
        .filter(|id| crate::agent_transcript::is_valid_session_id(id))
        .map(str::to_owned);
    // The first line is the resolved path, the second the store's true size; then the payload
    // (either a bounded tail for line-oriented stores, or the full file when within budget for pi).
    let locate = match (&named, &provider) {
        (Some(path), _) => format!("f={}", crate::ssh::direct::quote_posix(path)),
        (None, Some(id)) if reference_history::remote_reference_history_reads_omo_root(kind) => {
            format!(
                "f=$(ls -t {dir}/*_{id}.jsonl {dir}/{id}.jsonl 2>/dev/null | head -n 1)",
                dir = crate::ssh::direct::quote_posix(&target.dir),
                id = id,
            )
        }
        _ => return Err("the pane's conversation on the paired host is not identified yet"),
    };
    let script = match read_mode {
        SshReadableMode::TailReadable => format!(
            "{locate}; if [ -n \"$f\" ] && [ -f \"$f\" ]; then \
               printf '%s\\n' \"$f\"; n=$(wc -c < \"$f\"); printf '%s\\n' $n; \
               if [ $n -gt {budget} ]; then tail -c {budget} \"$f\" | tail -n +2; else cat -- \"$f\"; fi; \
             fi",
        ),
        SshReadableMode::BoundedFullFile => format!(
            "{locate}; if [ -n \"$f\" ] && [ -f \"$f\" ]; then \
               printf '%s\\n' \"$f\"; n=$(wc -c < \"$f\"); printf '%s\\n' $n; \
               if [ $n -le {budget} ]; then cat -- \"$f\"; fi; \
             fi",
        ),
    };
    let command = format!("sh -c {}", crate::ssh::direct::quote_posix(&script));
    let Ok(plan) = crate::ssh::direct::ssh_plan(&host, command, false) else {
        return Err("the paired host cannot be reached over SSH");
    };
    let Ok(bytes) = crate::ssh::direct::bounded_output_with_limit(
        &plan,
        std::time::Duration::from_secs(15),
        budget + 8192,
    )
    .await
    else {
        return Err("the paired host did not answer the transcript read");
    };
    let Some(split) = bytes.iter().position(|byte| *byte == b'\n') else {
        return Err("the pane's conversation on the paired host has no transcript yet");
    };
    let remote_path = String::from_utf8_lossy(&bytes[..split]).into_owned();
    let Some((true_bytes, body)) =
        crate::agent_transcript::split_remote_size_line(&bytes[split + 1..])
    else {
        return Err("the paired host's transcript read was incomplete");
    };
    let window_start = match read_mode {
        SshReadableMode::BoundedFullFile => {
            if let Err(reason) = reference_history::validate_remote_bounded_full_file_read(
                true_bytes,
                body.len(),
                budget,
            ) {
                return Err(reason);
            }
            0
        }
        SshReadableMode::TailReadable => (true_bytes as u64).saturating_sub(body.len() as u64),
    };
    let stream = reference_history::remote_reference_history_stream(identity, &remote_path);
    Ok((stream, window_start, body.to_vec()))
}

pub async fn get_agent_history(
    State(state): State<Arc<RemoteGatewayState>>,
    AxumPath(session_id): AxumPath<String>,
    Query(query): Query<AgentHistoryQuery>,
    headers: HeaderMap,
) -> Result<Json<AgentHistoryResponse>, (StatusCode, Json<serde_json::Value>)> {
    let device = authenticate_bearer(&state, &headers).await.map_err(|_| {
        (
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({ "error": "UNAUTHORIZED" })),
        )
    })?;

    if !crate::agent_transcript::is_valid_session_id(&session_id) {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": "INVALID_SESSION_ID" })),
        ));
    }
    // A transcript is the pane's conversation: the reference-chat visibility and grant rule.
    reference_chat_ensure_visible(&state, &device, &session_id)
        .await
        .map_err(|error| {
            let code = error
                .details
                .get("grantCode")
                .cloned()
                .unwrap_or_else(|| reference_chat_wire_code(error.code).into());
            (
                reference_chat_status(error.code),
                Json(serde_json::json!({ "error": code, "action": error.details.get("action") })),
            )
        })?;

    let limit = query.limit.unwrap_or(200).clamp(1, 1000);
    let before = query.cursor;

    let target_session_id = session_id.clone();
    let remote_session_id = session_id.clone();
    let remote_state = Arc::clone(&state);
    let cwd = state
        .session_backend
        .describe_session(&target_session_id)
        .await
        .ok()
        .and_then(|details| {
            details
                .worktree_path
                .map(|p| p.to_string_lossy().into_owned())
        });
    // A newest-in-cwd guess is only safe when no other live session shares this cwd;
    // otherwise the phone could show another agent's conversation.
    let cwd_is_unique = match cwd.as_deref() {
        None => false,
        Some(own_cwd) => {
            let state_ref = &state;
            let others: Vec<String> = state_ref
                .session_backend
                .list_sessions()
                .await
                .into_iter()
                .filter(|other| other != &target_session_id)
                .collect();
            let probes = futures_util::stream::iter(others)
                .map(|other| async move {
                    state_ref
                        .session_backend
                        .describe_session(&other)
                        .await
                        .ok()
                        .and_then(|details| details.worktree_path)
                        .is_some_and(|path| path.to_string_lossy() == own_cwd)
                })
                .buffered(8);
            tokio::pin!(probes);
            let mut unique = true;
            while let Some(shares_cwd) = probes.next().await {
                if shares_cwd {
                    unique = false;
                    break;
                }
            }
            unique
        }
    };
    let guess_floor = match state.machine_services.as_ref() {
        Some(services) => services
            .sessions
            .newest_transcript_floor(&target_session_id),
        None => Some(std::time::UNIX_EPOCH),
    };
    let provider_session = state.machine_services.as_ref().and_then(|ms| {
        ms.sessions
            .session_shown_provider_session(&target_session_id)
    });
    let local: Result<(Vec<crate::agent_transcript::ConversationMessage>, usize), String> =
        ferryx_foundation::blocking::run_blocking(move || {
            #[cfg(any(test, feature = "test-support"))]
            let home_override = state.agent_history_home.read().clone();
            #[cfg(not(any(test, feature = "test-support")))]
            let home_override: Option<PathBuf> = None;
            let outcome = match home_override.or_else(|| {
                std::env::var_os("HOME")
                    .or_else(|| std::env::var_os("USERPROFILE"))
                    .map(PathBuf::from)
            }) {
                Some(home) => {
                    let preferred = provider_session.as_ref().and_then(|provider| {
                        if let Some(path) = provider.transcript_path.as_deref() {
                            let candidate = std::path::PathBuf::from(path);
                            if candidate.is_file() {
                                return Some(candidate);
                            }
                        }
                        crate::agent_transcript::transcript_path_for_session(&home, &provider.id)
                    });
                    let transcript = match preferred
                        .or_else(|| {
                            crate::agent_transcript::transcript_path_for_session(
                                &home,
                                &target_session_id,
                            )
                        })
                        .or_else(|| {
                            // A daemon that took over by handover knows no agent's conversation until
                            // that agent next changes state; the agent's own process says which it is.
                            ferryx_scope::agent_discovery::omo_session_id_for_ferryx_session(
                                &target_session_id,
                            )
                            .and_then(|id| {
                                crate::agent_transcript::transcript_path_for_session(&home, &id)
                            })
                        }) {
                        Some(transcript_path) => Some(transcript_path),
                        None => match (cwd_is_unique, guess_floor) {
                            (true, Some(floor)) => cwd.and_then(|cwd_value| {
                                crate::agent_transcript::latest_transcript_for_cwd(
                                    &home,
                                    &cwd_value,
                                    Some(&target_session_id),
                                    floor,
                                )
                            }),
                            _ => None,
                        },
                    };
                    match transcript {
                        Some(transcript_path) => crate::agent_transcript::read_conversation(
                            &transcript_path,
                            limit,
                            before,
                        ),
                        None => Err("TRANSCRIPT_NOT_FOUND".to_string()),
                    }
                }
                None => Err("HOME_UNAVAILABLE".to_string()),
            };
            Ok(outcome)
        })
        .await
        .map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({ "error": "INTERNAL_ERROR" })),
            )
        })?;

    let result: Result<
        (
            Vec<crate::agent_transcript::ConversationMessage>,
            usize,
            bool,
        ),
        String,
    > = match local {
        Ok(found) => Ok((found.0, found.1, false)),
        Err(code) if code == "TRANSCRIPT_NOT_FOUND" => {
            read_remote_conversation(
                &remote_state,
                &remote_session_id,
                limit,
                before,
                guess_floor,
            )
            .await
        }
        Err(other) => Err(other),
    };

    match result {
        Ok((items, malformed_count, remote_truncated)) => {
            let mut warnings = Vec::new();
            if malformed_count > 0 {
                warnings.push(format!("skipped {malformed_count} malformed lines"));
            }
            if remote_truncated {
                warnings.push(
                    "older history is not available for paired-host sessions; showing the most recent \
                     messages"
                        .to_string(),
                );
            }
            let next_cursor = items
                .first()
                .map(|message| message.ordinal)
                .filter(|ordinal| *ordinal > 0);
            let partial = next_cursor.is_some();
            Ok(Json(AgentHistoryResponse {
                session_id,
                items,
                next_cursor,
                partial,
                warnings,
            }))
        }
        Err(err_code) if err_code == "TRANSCRIPT_NOT_FOUND" => Err((
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": "TRANSCRIPT_NOT_FOUND" })),
        )),
        Err(_) => Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": "INTERNAL_ERROR" })),
        )),
    }
}
