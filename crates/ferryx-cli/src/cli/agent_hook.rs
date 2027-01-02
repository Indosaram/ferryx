//! `ferryx agent-hook <agent> <event>`: the reporter hook-style agents run on each lifecycle hook.
//!
//! The mapping and the wire line live in `ferryx_scope/ssh/agent_hook_core.rs`. The tests stay
//! here because they decode through daemon-only types.

pub use crate::ssh::helper_runtime::agent_hook_core::*;

/// How long a SessionStart hook waits for the daemon's owner-notes block before the agent
/// starts without it.
#[cfg(feature = "hub")]
const MEMORY_BLOCK_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(500);

/// Runs the desktop reporter: the shared report and pre-exec guard ([`guard_decision`]), plus on a
/// context-taking SessionStart the owner's project decisions from this machine's daemon
/// (`agentMemoryBlock`). Nothing is printed when the daemon is absent, older, slow, on standby, or
/// the project's switch is off. The daemon is asked only on SessionStart (`run_hook` calls the
/// context closure for [`takes_session_context`] events alone), so a `PreToolUse` guard decision
/// never waits on a daemon round trip. SSH and remote-helper panes run the helper's reporter, which
/// asks for no context. Always returns 0.
pub fn run(args: impl IntoIterator<Item = std::ffi::OsString>) -> i32 {
    run_with(
        args,
        |_, _, payload| {
            let cwd = payload_cwd(payload).or_else(|| {
                std::env::current_dir()
                    .ok()
                    .and_then(|dir| dir.to_str().map(str::to_owned))
            })?;
            daemon_memory_block(memory_block_request(cwd, &|key: &str| {
                std::env::var(key).ok()
            }))
        },
        guard_decision,
    )
}

/// The `agentMemoryBlock` request for a session starting in `cwd`, naming the asking pane
/// (`FERRYX_SESSION_ID` in `env`) so its own row stays out of the project picture.
fn memory_block_request(
    cwd: String,
    env: &dyn Fn(&str) -> Option<String>,
) -> crate::daemon::protocol::DaemonRequest {
    crate::daemon::protocol::DaemonRequest::AgentMemoryBlock {
        cwd,
        session_id: env("FERRYX_SESSION_ID").filter(|id| !id.is_empty()),
    }
}

#[cfg(feature = "hub")]
fn daemon_memory_block(request: crate::daemon::protocol::DaemonRequest) -> Option<String> {
    use crate::daemon::protocol::{DaemonResponse, AGENT_MEMORY_BLOCK_CAPABILITY};
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .ok()?;
    runtime.block_on(async {
        let exchange = crate::cli::supervisor_goal::exchange_once(
            AGENT_MEMORY_BLOCK_CAPABILITY,
            request,
            false,
        );
        match tokio::time::timeout(MEMORY_BLOCK_TIMEOUT, exchange).await {
            Ok(Ok(DaemonResponse::AgentMemoryBlockOk { block })) => block,
            _ => None,
        }
    })
}

#[cfg(not(feature = "hub"))]
fn daemon_memory_block(_request: crate::daemon::protocol::DaemonRequest) -> Option<String> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::protocol::AgentStateReport;
    use crate::ssh::helper_runtime::agent_hook_core::fixtures::{fixture, EXPECTED};
    use serde_json::Value;
    use std::ffi::OsString;
    use std::io::Read;

    const CLAUDE_ID: &str = "d49fdc31-682a-40b4-811a-eea8a17f6cf9";
    const CLAUDE_TRANSCRIPT: &str = "/Users/indo/.claude/projects/-private-tmp-parity-claude-59r7/d49fdc31-682a-40b4-811a-eea8a17f6cf9.jsonl";
    const CODEX_ID: &str = "01a1626f-f0db-75d0-b73c-2372a21d4cae";
    const CODEX_TRANSCRIPT: &str = "/Users/indo/.codex/sessions/2026/10/22/rollout-2026-10-22T16-07-46-01a1626f-f0db-75d0-b73c-2372a21d4cae.jsonl";
    const GROK_ID: &str = "01a16274-a688-7e73-b6fc-434bc7781be4";
    /// The Ctrl+C capture came from an earlier grok session than the rest.
    const GROK_CANCELLED_ID: &str = "01a16272-de6c-7ea0-8fe6-f9cc7a5bcf24";
    const GROK_TRANSCRIPT_DIR: &str =
        "/home/indo/.grok/sessions/%2Fhome%2Findo%2Fagent-parity-facts%2Fgrok%2Fproj";
    const CLINE_ID: &str = "1792653340197_ys4yu";
    const AGY_ID: &str = "76a07aec-16fc-4700-9d83-0726bad9de7f";
    const AGY_TRANSCRIPT: &str = "/Users/indo/.gemini/antigravity-cli/brain/76a07aec-16fc-4700-9d83-0726bad9de7f/.system_generated/logs/transcript_full.jsonl";
    const CRUSH_ID: &str = "3df112d9-e56f-4f69-b8bb-c58b5d580e89";
    const CURSOR_ID: &str = "16b85941-4c42-45ff-b3d5-6e52e48d9e14";

    /// The field a fixture carries its own event name on, and the value it must hold, so a fixture
    /// can never be filed under the wrong event. Agy payloads name no event at all.
    fn event_marker(agent: &str, event: &str) -> Option<(&'static str, String)> {
        match agent {
            "claude" | "codex" | "grok" | "cursor" => Some(("hook_event_name", event.to_string())),
            "crush" => Some(("event", event.to_string())),
            // Cline's payload names the event only through the internal alias it maps to
            // (local-3.md `M2`).
            "cline" => {
                let alias = match event {
                    "TaskStart" => "agent_start",
                    "TaskResume" => "agent_resume",
                    "PreToolUse" => "tool_call",
                    "PostToolUse" => "tool_result",
                    "TaskComplete" => "agent_end",
                    "TaskError" => "agent_error",
                    other => panic!("no cline alias for {other}"),
                };
                Some(("hookName", alias.to_string()))
            }
            "antigravity" => None,
            other => panic!("no event marker for {other}"),
        }
    }

    /// The provider session one fixture must yield. Keyed by fixture rather than by agent because
    /// grok's first `SessionStart` carries no transcript yet and its Ctrl+C capture is an earlier
    /// session, and because cline and crush name no transcript at all.
    fn expected_provider_session(agent: &str, name: &str) -> Value {
        let grok_transcript = |id: &str| format!("{GROK_TRANSCRIPT_DIR}/{id}/updates.jsonl");
        let (id, transcript): (&str, Option<String>) = match (agent, name) {
            ("claude", _) => (CLAUDE_ID, Some(CLAUDE_TRANSCRIPT.to_string())),
            ("codex", _) => (CODEX_ID, Some(CODEX_TRANSCRIPT.to_string())),
            ("grok", "grok-SessionStart") => (GROK_ID, None),
            ("grok", "grok-StopCancelled") => {
                (GROK_CANCELLED_ID, Some(grok_transcript(GROK_CANCELLED_ID)))
            }
            ("grok", _) => (GROK_ID, Some(grok_transcript(GROK_ID))),
            ("cline", _) => (CLINE_ID, None),
            ("antigravity", _) => (AGY_ID, Some(AGY_TRANSCRIPT.to_string())),
            ("crush", _) => (CRUSH_ID, None),
            // cursor names a transcript from the first tool on, but it is never forwarded.
            ("cursor", _) => (CURSOR_ID, None),
            (other, _) => panic!("no provider session for {other}"),
        };
        match transcript {
            Some(path) => {
                serde_json::json!({"key": "session_id", "id": id, "transcriptPath": path})
            }
            None => serde_json::json!({"key": "session_id", "id": id}),
        }
    }

    fn socket_env(key: &str) -> Option<String> {
        match key {
            "FERRYX_SESSION_ID" => Some("pane-1".into()),
            "FERRYX_AGENT_STATE_SOCKET" => Some("/tmp/agent-state.sock".into()),
            _ => None,
        }
    }

    fn parse_line(line: &str) -> Value {
        assert!(
            line.ends_with('\n'),
            "the wire is newline-delimited: {line:?}"
        );
        assert_eq!(
            line.matches('\n').count(),
            1,
            "one report is one line: {line:?}"
        );
        serde_json::from_str(line.trim_end()).unwrap()
    }

    #[test]
    fn measured_hook_payloads_map_to_the_extension_states() {
        for (agent, event, name, expected) in EXPECTED {
            let payload: Value = serde_json::from_str(fixture(name)).unwrap();
            if let Some((key, value)) = event_marker(agent, event) {
                assert_eq!(
                    payload[key], value,
                    "fixture {name} must be the payload of the event it is named after"
                );
            }
            let prepared = prepare(agent, event, fixture(name).as_bytes(), &socket_env);
            match expected {
                None => assert!(prepared.is_none(), "{name} must not report"),
                Some(state) => {
                    let (endpoint, line) = prepared.unwrap_or_else(|| panic!("{name} must report"));
                    assert_eq!(endpoint, Endpoint::Socket("/tmp/agent-state.sock".into()));
                    let report = parse_line(&line);
                    assert_eq!(report["type"], "agentState");
                    assert_eq!(report["sessionId"], "pane-1");
                    assert_eq!(report["state"], state, "{name}");
                    assert_eq!(report["agent"], agent);
                    assert!(
                        report.get("token").is_none(),
                        "the socket path carries no token"
                    );
                }
            }
        }
    }

    #[test]
    fn installed_events_are_exactly_the_reported_ones() {
        for (agent, events) in HOOK_AGENTS {
            for event in events {
                assert!(
                    state_for(agent, event).is_some(),
                    "{agent} {event} is installed but unmapped"
                );
            }
            // Every agent the installer writes an entry for must also have fixtures proving the
            // mapping, so removing an agent's support fails a measured assertion too.
            assert!(
                EXPECTED
                    .iter()
                    .any(|(name, _, _, state)| *name == agent && state.is_some()),
                "{agent} is installed but no measured fixture asserts its states"
            );
        }
        assert_eq!(state_for("claude", "Notification"), None);
        assert_eq!(state_for("claude", "SubagentStop"), None);
        assert_eq!(state_for("codex", "SessionEnd"), Some(HookState::Idle));
        // Events the facts name but that this bridge does not install for that agent.
        assert_eq!(state_for("grok", "SubagentStop"), None);
        assert_eq!(state_for("grok", "PreCompact"), None);
        assert_eq!(
            state_for("cline", "SessionShutdown"),
            None,
            "it never fired (local-3.md)"
        );
        assert_eq!(
            state_for("cline", "UserPromptSubmit"),
            None,
            "it never fired (local-3.md)"
        );
        assert_eq!(
            state_for("antigravity", "PostInvocation"),
            None,
            "it never fired (local-2.md)"
        );
        assert_eq!(state_for("crush", "Stop"), None, "crush has no Stop event");
        assert_eq!(
            state_for("cursor", "sessionEnd"),
            None,
            "it never fired (cursor-hooks-live)"
        );
        assert_eq!(
            state_for("cursor", "afterAgentThought"),
            None,
            "no state change"
        );
        // cursor has no approval event, so nothing it installs may report blocked.
        assert!(HOOK_AGENTS
            .iter()
            .find(|(agent, _)| *agent == "cursor")
            .expect("cursor is installed")
            .1
            .iter()
            .all(|event| state_for("cursor", event) != Some(HookState::Blocked)));
        // Agents recorded as N/A in the F8 matrix must stay out of the table entirely.
        for agent in [
            "copilot",
            "kimi",
            "droid",
            "cursor-agent",
            "aider",
            "gjc",
            "gemini",
        ] {
            for event in [
                "SessionStart",
                "Stop",
                "PreToolUse",
                "sessionEnd",
                "stop",
                "idle",
            ] {
                assert_eq!(state_for(agent, event), None, "{agent} has no hook bridge");
            }
        }
        assert_eq!(state_for("omo", "Stop"), None, "only table agents report");
    }

    #[test]
    fn provider_session_comes_from_the_payload_fields() {
        for (agent, _, name, expected) in EXPECTED {
            if expected.is_none() {
                continue;
            }
            let payload: Value = serde_json::from_str(fixture(name)).unwrap();
            assert_eq!(
                provider_session(agent, &payload),
                Some(expected_provider_session(agent, name)),
                "{name}"
            );
        }
        assert_eq!(
            provider_session("claude", &serde_json::json!({"session_id": "  "})),
            None
        );
        assert_eq!(
            provider_session("claude", &serde_json::json!({"session_id": "abc"})),
            Some(serde_json::json!({"key": "session_id", "id": "abc"}))
        );
        // Each agent reads only its own field, so a payload cannot be mined for another's id.
        let foreign = serde_json::json!({
            "session_id": "top", "conversationId": "agy", "sessionContext": {"rootSessionId": "cl"}
        });
        assert_eq!(provider_session("grok", &foreign).unwrap()["id"], "top");
        assert_eq!(provider_session("crush", &foreign).unwrap()["id"], "top");
        assert_eq!(provider_session("cursor", &foreign).unwrap()["id"], "top");
        // cursor's transcript_path is null until the first tool runs and a path after it; the
        // id reports either way and the path never does.
        let fresh: Value = serde_json::from_str(fixture("cursor-sessionStart")).unwrap();
        assert!(fresh["transcript_path"].is_null());
        let after_tool: Value = serde_json::from_str(fixture("cursor-postToolUse")).unwrap();
        assert!(after_tool["transcript_path"]
            .as_str()
            .is_some_and(|path| path.ends_with(".jsonl")));
        for payload in [&fresh, &after_tool] {
            assert_eq!(
                provider_session("cursor", payload),
                Some(serde_json::json!({"key": "session_id", "id": CURSOR_ID}))
            );
        }
        assert_eq!(
            fresh["session_id"], fresh["conversation_id"],
            "the id --resume takes"
        );
        assert_eq!(
            provider_session("antigravity", &foreign).unwrap()["id"],
            "agy"
        );
        assert_eq!(provider_session("cline", &foreign).unwrap()["id"], "cl");
        assert_eq!(
            provider_session("cline", &serde_json::json!({"session_id": "top"})),
            None
        );
        // Grok sends the id under both spellings; either alone is enough.
        assert_eq!(
            provider_session("grok", &serde_json::json!({"sessionId": "camel"})),
            Some(serde_json::json!({"key": "session_id", "id": "camel"}))
        );
    }

    #[test]
    fn payload_dependent_events_report_only_what_the_payload_confirms() {
        // Grok's approval screen is a Notification, but so are its settle and completion notices.
        let notification = fixture("grok-Notification");
        assert_eq!(
            parse_line(
                &prepare("grok", "Notification", notification.as_bytes(), &socket_env)
                    .unwrap()
                    .1
            )["state"],
            "blocked"
        );
        let mut idle_prompt: Value = serde_json::from_str(notification).unwrap();
        for key in ["notificationType", "notification_type"] {
            idle_prompt[key] = Value::from("idle_prompt");
        }
        assert!(
            prepare(
                "grok",
                "Notification",
                idle_prompt.to_string().as_bytes(),
                &socket_env
            )
            .is_none(),
            "only permission_prompt means the pane is waiting on the user"
        );
        // A subagent's turn is not the pane's state, whatever the event.
        let mut subagent: Value = serde_json::from_str(fixture("grok-Stop")).unwrap();
        subagent["subagentType"] = Value::from("explore");
        assert!(prepare("grok", "Stop", subagent.to_string().as_bytes(), &socket_env).is_none());
        // agy raises Stop between invocations too; only fullyIdle hands the pane back.
        let stop = fixture("antigravity-Stop");
        assert!(prepare("antigravity", "Stop", stop.as_bytes(), &socket_env).is_some());
        let mut partial: Value = serde_json::from_str(stop).unwrap();
        partial["fullyIdle"] = Value::Bool(false);
        assert!(prepare(
            "antigravity",
            "Stop",
            partial.to_string().as_bytes(),
            &socket_env
        )
        .is_none());
        // agy fires hooks for subagents and workflow workers too; child conversations must not
        // overwrite the parent pane's providerSession or state.
        let mut agy_child: Value = serde_json::from_str(stop).unwrap();
        agy_child["parentConversationId"] = Value::from("11111111-1111-4111-8111-111111111111");
        assert!(prepare(
            "antigravity",
            "Stop",
            agy_child.to_string().as_bytes(),
            &socket_env
        )
        .is_none());
        let mut agy_worker: Value =
            serde_json::from_str(fixture("antigravity-PreInvocation")).unwrap();
        agy_worker["rootConversationId"] = Value::from("11111111-1111-4111-8111-111111111111");
        assert!(prepare(
            "antigravity",
            "PreInvocation",
            agy_worker.to_string().as_bytes(),
            &socket_env
        )
        .is_none());
        // An unparsable payload cannot confirm any of the three, so none of them report.
        for (agent, event) in [("grok", "Notification"), ("antigravity", "Stop")] {
            assert!(
                prepare(agent, event, b"not json", &socket_env).is_none(),
                "{agent} {event}"
            );
        }
    }

    // claude and codex name their model on SessionStart; the report carries it, and nothing
    // else does, so a pinned lane model can be read back from the agent itself.
    #[test]
    fn session_start_reports_carry_the_agents_model() {
        for (name, agent, model) in [
            ("claude-SessionStart", "claude", Some("claude-haiku-5-5")),
            ("codex-SessionStart", "codex", Some("gpt-5.6-luna")),
        ] {
            let (_, line) =
                prepare(agent, "SessionStart", fixture(name).as_bytes(), &socket_env).unwrap();
            let report: AgentStateReport = serde_json::from_str(line.trim()).unwrap();
            assert_eq!(report.model.as_deref(), model, "{name}");
        }
        let stop = br#"{"session_id":"s","hook_event_name":"Stop","model":"claude-opus-5-5"}"#;
        let (_, line) = prepare("claude", "Stop", stop, &socket_env).unwrap();
        assert!(!line.contains("\"model\""), "{line}");
        let odd = serde_json::json!({"model": "a\nb"});
        assert_eq!(started_model("claude", "SessionStart", &odd), None);
        assert_eq!(
            started_model("grok", "SessionStart", &serde_json::json!({"model": "m"})),
            None
        );
    }

    #[test]
    fn reports_decode_as_daemon_reports_and_keep_a_resumable_provider_session() {
        // The daemon keeps providerSession only when the agent's resume plan accepts it
        // (daemon/server.rs parse_agent_state_report), so test the exact predicate it applies.
        for (agent, event, name, expected) in EXPECTED {
            if expected.is_none() {
                continue;
            }
            let (_, line) = prepare(agent, event, fixture(name).as_bytes(), &socket_env).unwrap();
            let report: AgentStateReport = serde_json::from_str(line.trim()).unwrap();
            assert_eq!(report.session_id, "pane-1");
            assert_eq!(report.agent.as_deref(), Some(agent));
            let provider = report.provider_session.expect("provider session decodes");
            let plan = crate::terminal::shell::resolve_agent_resume_plan(agent, &provider)
                .unwrap_or_else(|error| panic!("{name}: resume plan refused: {error:?}"));
            let id = expected_provider_session(agent, name)["id"]
                .as_str()
                .unwrap()
                .to_string();
            assert!(plan.args.contains(&id), "{name}: {plan:?}");
            let program = match agent {
                "antigravity" => "agy",
                "cursor" => "cursor-agent",
                other => other,
            };
            assert_eq!(
                plan.program, program,
                "{name}: the resume arm must launch {program}"
            );
        }
    }

    #[test]
    fn blocked_reports_carry_the_permission_text() {
        let (_, line) = prepare(
            "claude",
            "PermissionRequest",
            fixture("claude-PermissionRequest").as_bytes(),
            &socket_env,
        )
        .unwrap();
        assert_eq!(
            parse_line(&line)["detail"],
            "Bash: Create created.txt and write current date into it"
        );
        let (_, line) = prepare(
            "codex",
            "PermissionRequest",
            fixture("codex-PermissionRequest").as_bytes(),
            &socket_env,
        )
        .unwrap();
        assert_eq!(
            parse_line(&line)["detail"],
            "Bash: May I create and write the requested created.txt file in the workspace?"
        );
        // Only blocked reports carry a detail.
        let (_, line) = prepare(
            "codex",
            "PreToolUse",
            fixture("codex-PreToolUse").as_bytes(),
            &socket_env,
        )
        .unwrap();
        assert!(parse_line(&line).get("detail").is_none());
        // A request without a description falls back to the command, and the text is bounded.
        let long = "x".repeat(2 * MAX_DETAIL_CHARS);
        let detail = blocked_detail(&serde_json::json!({"tool_input": {"command": long}})).unwrap();
        assert_eq!(detail.chars().count(), MAX_DETAIL_CHARS);
        assert_eq!(blocked_detail(&serde_json::json!({})), None);
    }

    #[test]
    fn a_grok_approval_report_carries_the_notification_text() {
        // Grok's approval Notification names no tool, so its own message is the detail.
        let (_, line) = prepare(
            "grok",
            "Notification",
            fixture("grok-Notification").as_bytes(),
            &socket_env,
        )
        .unwrap();
        let report = parse_line(&line);
        assert_eq!(report["state"], "blocked");
        assert_eq!(report["detail"], "Tool permission requested");
        assert_eq!(report["providerSession"]["id"], GROK_ID);
        // Grok's tool events use the camelCase spelling of the same fields.
        let grok_tool: Value = serde_json::from_str(fixture("grok-PreToolUse")).unwrap();
        let detail = blocked_detail(&grok_tool).expect("a camelCase tool payload still reads");
        assert!(
            detail.starts_with(grok_tool["toolName"].as_str().unwrap()),
            "{detail}"
        );
    }

    #[test]
    fn tcp_endpoint_wins_and_carries_the_token() {
        let env = |key: &str| match key {
            "FERRYX_SESSION_ID" => Some("pane-2".to_string()),
            "FERRYX_AGENT_STATE_SOCKET" => Some("/tmp/agent-state.sock".to_string()),
            "FERRYX_AGENT_STATE_PORT" => Some("4123".to_string()),
            "FERRYX_AGENT_STATE_TOKEN" => Some("secret".to_string()),
            _ => None,
        };
        let (reached, line) =
            prepare("codex", "Stop", fixture("codex-Stop").as_bytes(), &env).unwrap();
        assert_eq!(
            reached,
            Endpoint::Tcp {
                port: 4123,
                token: "secret".into()
            }
        );
        assert_eq!(parse_line(&line)["token"], "secret");
        // A port without a token is not a usable TCP endpoint, as in the extension.
        let half = |key: &str| match key {
            "FERRYX_AGENT_STATE_PORT" => Some("4123".to_string()),
            _ => None,
        };
        assert_eq!(endpoint(&half), None);
    }

    #[test]
    fn nothing_is_reported_outside_a_ferryx_pane() {
        let no_session = |key: &str| match key {
            "FERRYX_AGENT_STATE_SOCKET" => Some("/tmp/agent-state.sock".to_string()),
            _ => None,
        };
        assert!(prepare(
            "claude",
            "Stop",
            fixture("claude-Stop").as_bytes(),
            &no_session
        )
        .is_none());
        let no_endpoint = |key: &str| match key {
            "FERRYX_SESSION_ID" => Some("pane-1".to_string()),
            _ => None,
        };
        assert!(prepare(
            "claude",
            "Stop",
            fixture("claude-Stop").as_bytes(),
            &no_endpoint
        )
        .is_none());
        assert!(prepare("unknown", "Stop", b"{}", &socket_env).is_none());
    }

    #[test]
    fn an_unreadable_payload_still_reports_the_state() {
        let (_, line) = prepare("claude", "UserPromptSubmit", b"not json", &socket_env).unwrap();
        let report = parse_line(&line);
        assert_eq!(report["state"], "working");
        assert!(report.get("providerSession").is_none());
    }

    #[test]
    fn a_claude_hook_run_by_grok_is_not_reported_as_claude() {
        let grok = |key: &str| match key {
            "GROK_HOOK_EVENT" => Some("stop".to_string()),
            other => socket_env(other),
        };
        assert!(prepare("claude", "Stop", fixture("claude-Stop").as_bytes(), &grok).is_none());
        assert!(prepare("codex", "Stop", fixture("codex-Stop").as_bytes(), &grok).is_some());
    }

    #[test]
    fn run_exits_zero_on_bad_arguments() {
        assert_eq!(run(Vec::<OsString>::new()), 0);
        assert_eq!(run(vec![OsString::from("claude")]), 0);
        assert_eq!(
            run(vec![OsString::from("nobody"), OsString::from("Stop")]),
            0
        );
    }

    #[test]
    fn send_delivers_one_line_over_tcp() {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let line = "{\"type\":\"agentState\"}\n";
        send(
            &Endpoint::Tcp {
                port,
                token: "t".into(),
            },
            line,
        )
        .unwrap();
        let (mut stream, _) = listener.accept().unwrap();
        let mut received = String::new();
        stream.read_to_string(&mut received).unwrap();
        assert_eq!(received, line);
    }

    #[cfg(unix)]
    #[test]
    fn send_delivers_one_line_over_the_socket() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.sock");
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let line = "{\"type\":\"agentState\"}\n";
        send(&Endpoint::Socket(path.to_string_lossy().into_owned()), line).unwrap();
        let (mut stream, _) = listener.accept().unwrap();
        let mut received = String::new();
        stream.read_to_string(&mut received).unwrap();
        assert_eq!(received, line);
    }

    #[test]
    fn agent_hook_context_output_has_each_agents_shape() {
        let note = "Owner notes\n<owner-notes>\n- use bun not npm\n</owner-notes>";
        // claude, codex and grok: hookSpecificOutput.additionalContext on SessionStart, the
        // only members codex's SessionStart wire accepts.
        for agent in ["claude", "codex", "grok"] {
            let output: Value =
                serde_json::from_str(&context_output(agent, "SessionStart", note).unwrap())
                    .unwrap();
            assert_eq!(
                output,
                serde_json::json!({"hookSpecificOutput": {
                    "hookEventName": "SessionStart", "additionalContext": note}}),
                "{agent}"
            );
        }
        // cursor: a top-level additional_context on sessionStart.
        let output: Value =
            serde_json::from_str(&context_output("cursor", "sessionStart", note).unwrap()).unwrap();
        assert_eq!(output, serde_json::json!({"additional_context": note}));
        // agy, cline and crush document no context output; other events never print one.
        for (agent, event) in [
            ("antigravity", "SessionStart"),
            ("cline", "TaskStart"),
            ("crush", "PreToolUse"),
            ("claude", "Stop"),
            ("claude", "UserPromptSubmit"),
            ("codex", "Stop"),
            ("cursor", "stop"),
        ] {
            assert_eq!(context_output(agent, event, note), None, "{agent} {event}");
        }
        // Every context-taking event is an installed, reporting one.
        for (agent, events) in HOOK_AGENTS {
            for event in events {
                if takes_session_context(agent, event) {
                    assert_eq!(
                        state_for(agent, event),
                        Some(HookState::Idle),
                        "{agent} {event}"
                    );
                }
            }
        }
        // An empty block prints nothing.
        assert_eq!(context_output("claude", "SessionStart", "  "), None);
    }

    #[test]
    fn agent_hook_session_start_payloads_name_the_working_directory() {
        for (name, cwd) in [
            ("claude-SessionStart", "/private/tmp/parity-claude.59r7"),
            ("codex-SessionStart", "/private/tmp/parity-codex.l1gL"),
            (
                "grok-SessionStart",
                "/home/indo/agent-parity-facts/grok/proj",
            ),
            ("cursor-sessionStart", "/private/tmp/fx-crepo.mMi8"),
        ] {
            let payload: Value = serde_json::from_str(fixture(name)).unwrap();
            assert_eq!(payload_cwd(&payload).as_deref(), Some(cwd), "{name}");
        }
        assert_eq!(payload_cwd(&Value::Null), None);
        assert_eq!(payload_cwd(&serde_json::json!({"cwd": " "})), None);
    }

    #[test]
    fn agent_hook_memory_block_wire_is_additive() {
        use crate::daemon::protocol::{DaemonRequest, DaemonResponse};
        // Outside a pane (or from an older hook) the request names no session, and a daemon
        // reading such a request sees none.
        let request = memory_block_request("/repo".into(), &|_: &str| None);
        let wire = serde_json::to_value(&request).unwrap();
        assert_eq!(
            wire,
            serde_json::json!({"type": "agentMemoryBlock", "cwd": "/repo"})
        );
        assert!(matches!(
            serde_json::from_value::<DaemonRequest>(wire).unwrap(),
            DaemonRequest::AgentMemoryBlock {
                session_id: None,
                ..
            }
        ));
        let empty_id = |key: &str| (key == "FERRYX_SESSION_ID").then(String::new);
        assert!(matches!(
            memory_block_request("/repo".into(), &empty_id),
            DaemonRequest::AgentMemoryBlock {
                session_id: None,
                ..
            }
        ));
        // Inside a pane it names the pane, and the daemon reads it back.
        let in_pane = |key: &str| (key == "FERRYX_SESSION_ID").then(|| "pane-1".to_owned());
        let wire = serde_json::to_value(memory_block_request("/repo".into(), &in_pane)).unwrap();
        assert_eq!(
            wire,
            serde_json::json!({"type": "agentMemoryBlock", "cwd": "/repo", "sessionId": "pane-1"})
        );
        assert!(matches!(
            serde_json::from_value::<DaemonRequest>(wire).unwrap(),
            DaemonRequest::AgentMemoryBlock { session_id: Some(id), .. } if id == "pane-1"
        ));
        // An empty answer carries no block member, and decodes back to none.
        let empty =
            serde_json::to_value(DaemonResponse::AgentMemoryBlockOk { block: None }).unwrap();
        assert_eq!(empty, serde_json::json!({"type": "agentMemoryBlockOk"}));
        assert!(matches!(
            serde_json::from_value::<DaemonResponse>(empty).unwrap(),
            DaemonResponse::AgentMemoryBlockOk { block: None }
        ));
    }

    #[test]
    fn a_missing_receiver_is_an_error_the_reporter_swallows() {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        assert!(send(
            &Endpoint::Tcp {
                port,
                token: "t".into()
            },
            "x\n"
        )
        .is_err());
    }

    // --- pre-exec guard, tool evidence and sanitized last action -------------------------------

    const NOW_MS: u64 = 1_765_400_000_000;

    /// The guard with a clean-checkout git probe, so no test spawns git.
    fn decide_clean(
        agent: &str,
        event: &str,
        payload: &Value,
        env: &dyn Fn(&str) -> Option<String>,
    ) -> Option<GuardDecisionOutput> {
        load_and_evaluate(
            agent,
            event,
            payload,
            env,
            NOW_MS,
            &|_: &std::path::Path| Some(false),
        )
    }

    /// What one hook run printed and tried to send.
    struct HookRun {
        code: i32,
        stdout: String,
        stderr: String,
        sent: Vec<String>,
    }

    /// Runs one hook whose report send always fails, as when the daemon socket is unreachable.
    fn run_offline(
        agent: &str,
        event: &str,
        stdin: &str,
        env: &dyn Fn(&str) -> Option<String>,
    ) -> HookRun {
        let invocation = HookInvocation {
            agent,
            event,
            stdin: stdin.as_bytes(),
            env,
            now_ms: NOW_MS,
        };
        let (mut stdout, mut stderr, mut sent) = (Vec::new(), Vec::new(), Vec::new());
        let code = run_hook(
            &invocation,
            |_, _, _| panic!("no tool event asks the daemon for context"),
            decide_clean,
            |_, line| {
                sent.push(line.to_owned());
                Err(std::io::Error::from(std::io::ErrorKind::ConnectionRefused))
            },
            &mut stdout,
            &mut stderr,
        );
        HookRun {
            code,
            stdout: String::from_utf8(stdout).unwrap(),
            stderr: String::from_utf8(stderr).unwrap(),
            sent,
        }
    }

    /// `rm -rf /etc` leaves the session's directory. Off Unix the fixture's `/private/...` cwd is
    /// not absolute, so the same command is held for review instead of denied.
    fn outside_cwd_verdict() -> &'static str {
        if cfg!(windows) {
            "ask"
        } else {
            "deny"
        }
    }

    fn with_command(name: &str, command: &str) -> String {
        let mut payload: Value = serde_json::from_str(fixture(name)).unwrap();
        for key in ["tool_input", "toolInput"] {
            if payload.get(key).is_some() {
                payload[key]["command"] = Value::from(command);
            }
        }
        payload.to_string()
    }

    #[test]
    fn a_claude_deny_is_printed_even_when_the_daemon_is_unreachable() {
        let fixture_text = fixture("claude-PreToolUse-deny");
        let payload: Value = serde_json::from_str(fixture_text).unwrap();
        assert_eq!(payload["hook_event_name"], "PreToolUse");
        let run = run_offline("claude", "PreToolUse", fixture_text, &socket_env);
        assert_eq!(run.code, 0);
        let printed: Value = serde_json::from_str(run.stdout.trim_end()).unwrap();
        assert_eq!(
            printed,
            serde_json::json!({"hookSpecificOutput": {
                "hookEventName": "PreToolUse",
                "permissionDecision": outside_cwd_verdict(),
                "permissionDecisionReason": "Deletion must stay inside the current directory."}})
        );
        assert_eq!(
            run.stdout.matches('\n').count(),
            1,
            "one decision, one line"
        );
        assert!(
            run.stderr.is_empty(),
            "a verified deny needs no breadcrumb: {}",
            run.stderr
        );
        // The report was still attempted, carries the decision, and its failure changed nothing.
        let [line] = run.sent.as_slice() else {
            panic!("one report: {:?}", run.sent)
        };
        let report = parse_line(line);
        assert_eq!(report["state"], "working");
        let event = &report["guardEvent"];
        assert_eq!(event["action"], outside_cwd_verdict());
        assert_eq!(event["ruleId"], "baseline.rm_scope");
        assert_eq!(event["sessionId"], "pane-1");
        assert_eq!(event["toolName"], "Bash");
        assert_eq!(event["summary"], "rm -rf /etc");
        assert_eq!(event["decidedAtMs"], NOW_MS);
        assert_eq!(event["enforced"], true);
        assert_eq!(event["eventId"].as_str().unwrap().len(), 32);
        assert!(report["lastAction"].as_str().unwrap().starts_with("Guard "));
        // The guard event decodes as the daemon's AgentGuardEvent.
        let decoded: crate::daemon::protocol::AgentGuardEvent =
            serde_json::from_value(event.clone()).unwrap();
        assert_eq!(decoded.session_id, "pane-1");
        assert_eq!(decoded.rule_id.as_deref(), Some("baseline.rm_scope"));
        // And the report itself still decodes as an AgentStateReport.
        let state: AgentStateReport = serde_json::from_str(line.trim()).unwrap();
        assert_eq!(state.degraded_policy_reason, None);
    }

    #[test]
    fn an_unresolved_target_asks_the_owner() {
        let stdin = with_command("claude-PreToolUse-deny", "rm -rf $UNKNOWN_TARGET");
        let run = run_offline("claude", "PreToolUse", &stdin, &socket_env);
        let printed: Value = serde_json::from_str(run.stdout.trim_end()).unwrap();
        assert_eq!(printed["hookSpecificOutput"]["permissionDecision"], "ask");
        assert_eq!(parse_line(&run.sent[0])["guardEvent"]["action"], "ask");
    }

    #[test]
    fn ordinary_tool_calls_print_nothing_and_never_probe_git() {
        let panicking =
            |_: &std::path::Path| -> Option<bool> { panic!("ordinary calls never spawn git") };
        for command in [
            "ls -la",
            "cargo test --workspace",
            "git status",
            "git log --oneline",
            "git diff",
        ] {
            let payload: Value =
                serde_json::from_str(&with_command("claude-PreToolUse", command)).unwrap();
            assert_eq!(
                load_and_evaluate(
                    "claude",
                    "PreToolUse",
                    &payload,
                    &socket_env,
                    NOW_MS,
                    &panicking
                ),
                None,
                "{command}"
            );
        }
        let run = run_offline(
            "claude",
            "PreToolUse",
            fixture("claude-PreToolUse"),
            &socket_env,
        );
        assert!(run.stdout.is_empty() && run.stderr.is_empty());
        assert!(parse_line(&run.sent[0]).get("guardEvent").is_none());
    }

    #[test]
    fn a_destructive_git_command_probes_the_checkout_once() {
        let probes = std::cell::Cell::new(0);
        let dirty = |_: &std::path::Path| {
            probes.set(probes.get() + 1);
            Some(true)
        };
        let payload: Value = serde_json::from_str(&with_command(
            "claude-PreToolUse",
            "git reset --hard && git clean -fd",
        ))
        .unwrap();
        let decision = load_and_evaluate(
            "claude",
            "PreToolUse",
            &payload,
            &socket_env,
            NOW_MS,
            &dirty,
        )
        .unwrap();
        assert_eq!(
            decision.action,
            crate::ssh::helper_runtime::agent_guard_core::GuardAction::Deny
        );
        assert_eq!(decision.rule_id.as_deref(), Some("baseline.dirty_primary"));
        assert_eq!(probes.get(), 1, "one probe per directory");
    }

    #[test]
    fn a_corrupt_snapshot_still_denies_and_flags_the_degraded_policy() {
        let dir = tempfile::tempdir().unwrap();
        let snapshot = dir.path().join("agent-guard-rules.json");
        std::fs::write(&snapshot, b"{").unwrap();
        let snapshot_path = snapshot.to_string_lossy().into_owned();
        let env = move |key: &str| match key {
            "FERRYX_GUARD_SNAPSHOT" => Some(snapshot_path.clone()),
            other => socket_env(other),
        };
        let run = run_offline(
            "claude",
            "PreToolUse",
            fixture("claude-PreToolUse-deny"),
            &env,
        );
        let printed: Value = serde_json::from_str(run.stdout.trim_end()).unwrap();
        assert_eq!(
            printed["hookSpecificOutput"]["permissionDecision"],
            outside_cwd_verdict()
        );
        assert!(
            run.stderr
                .contains("policy degraded (SNAPSHOT_PARSE_ERROR)"),
            "{}",
            run.stderr
        );
        let report: AgentStateReport = serde_json::from_str(run.sent[0].trim()).unwrap();
        assert_eq!(
            report.degraded_policy_reason.as_deref(),
            Some("SNAPSHOT_PARSE_ERROR")
        );
        assert_eq!(
            parse_line(&run.sent[0])["guardEvent"]["degradedPolicyReason"],
            "SNAPSHOT_PARSE_ERROR"
        );
        // A degraded policy is reported even on a call the baseline allows.
        let allowed = run_offline("claude", "PreToolUse", fixture("claude-PreToolUse"), &env);
        assert!(allowed.stdout.is_empty());
        let report: AgentStateReport = serde_json::from_str(allowed.sent[0].trim()).unwrap();
        assert_eq!(
            report.degraded_policy_reason.as_deref(),
            Some("SNAPSHOT_PARSE_ERROR")
        );
        assert!(parse_line(&allowed.sent[0]).get("guardEvent").is_none());
    }

    /// `socket_env` on a host whose data directory is `data`.
    fn data_env(data: &std::path::Path) -> impl Fn(&str) -> Option<String> {
        let data = data.to_string_lossy().into_owned();
        move |key: &str| match key {
            "FERRYX_DATA_DIR" => Some(data.clone()),
            other => socket_env(other),
        }
    }

    #[test]
    fn an_open_pane_stops_guarding_once_the_integration_is_off() {
        let data = tempfile::tempdir().unwrap();
        let env = data_env(data.path());
        let stdin = fixture("claude-PreToolUse-deny");
        assert!(!run_offline("claude", "PreToolUse", stdin, &env)
            .stdout
            .is_empty());

        let remote = data.path().join("remote");
        std::fs::create_dir(&remote).unwrap();
        std::fs::write(
            remote.join("agent-integration.json"),
            br#"{"enabled":false}"#,
        )
        .unwrap();
        let run = run_offline("claude", "PreToolUse", stdin, &env);
        assert!(run.stdout.is_empty() && run.stderr.is_empty());
        assert!(parse_line(&run.sent[0]).get("guardEvent").is_none());

        // An SSH pane carries this computer's opt-out in its environment.
        let ssh = |key: &str| match key {
            "FERRYX_AGENT_INTEGRATION" => Some("off".to_string()),
            other => socket_env(other),
        };
        assert!(run_offline("claude", "PreToolUse", stdin, &ssh)
            .stdout
            .is_empty());
    }

    #[test]
    fn the_guard_settings_in_the_data_directory_apply_without_a_pane_variable() {
        use crate::ssh::helper_runtime::agent_guard_core::{
            write_settings, GuardAction, GuardMode, GuardSettings,
        };
        let data = tempfile::tempdir().unwrap();
        let env = data_env(data.path());
        let snapshot = data.path().join("agent-guard-rules.json");
        let set = |mode, opaque_shell| {
            write_settings(
                &snapshot,
                GuardSettings {
                    mode,
                    opaque_shell: Some(opaque_shell),
                },
                NOW_MS,
            )
            .unwrap();
        };
        let deny = fixture("claude-PreToolUse-deny");

        set(GuardMode::Warn, GuardAction::Ask);
        let run = run_offline("claude", "PreToolUse", deny, &env);
        assert!(run.stdout.is_empty(), "{}", run.stdout);
        assert!(run.stderr.contains("warn only"), "{}", run.stderr);
        let event = &parse_line(&run.sent[0])["guardEvent"];
        assert_eq!(event["action"], outside_cwd_verdict());
        assert_eq!(event["enforced"], false);

        set(GuardMode::Off, GuardAction::Ask);
        let run = run_offline("claude", "PreToolUse", deny, &env);
        assert!(run.stdout.is_empty() && run.stderr.is_empty());
        let report = parse_line(&run.sent[0]);
        assert_eq!(report["state"], "working", "state reporting stays on");
        assert!(report.get("guardEvent").is_none());

        let opaque = with_command("claude-PreToolUse", "eval \"$CMD\"");
        for (action, asked, reported) in [
            (GuardAction::Ask, true, Some("ask")),
            (GuardAction::Warn, false, Some("warn")),
            (GuardAction::Allow, false, None),
        ] {
            set(GuardMode::Enforce, action);
            let run = run_offline("claude", "PreToolUse", &opaque, &env);
            assert_eq!(run.stdout.contains("\"ask\""), asked, "{action:?}");
            let report = parse_line(&run.sent[0]);
            assert_eq!(report["guardEvent"]["action"].as_str(), reported);
            if action == GuardAction::Warn {
                let decoded: crate::daemon::protocol::AgentGuardEvent =
                    serde_json::from_value(report["guardEvent"].clone()).unwrap();
                assert_eq!(
                    decoded.action,
                    crate::daemon::protocol::AgentGuardAction::Warn
                );
            }
        }
        // Softening the opaque verdict leaves the other baseline rules enforced.
        assert!(!run_offline("claude", "PreToolUse", deny, &env)
            .stdout
            .is_empty());
    }

    #[test]
    fn unverified_agents_get_a_warning_and_no_guessed_deny_output() {
        let cases = [
            (
                "codex",
                "PreToolUse",
                with_command("codex-PreToolUse", "rm -rf /etc"),
            ),
            (
                "grok",
                "PreToolUse",
                with_command("grok-PreToolUse", "rm -rf /etc"),
            ),
            (
                "crush",
                "PreToolUse",
                with_command("crush-PreToolUse", "rm -rf /etc"),
            ),
            ("cursor", "beforeShellExecution", {
                let mut payload: Value =
                    serde_json::from_str(fixture("cursor-beforeShellExecution")).unwrap();
                payload["command"] = Value::from("rm -rf /etc");
                payload.to_string()
            }),
        ];
        for (agent, event, stdin) in cases {
            assert_eq!(
                deny_protocol(agent, event),
                Some(ProviderDenyProtocol::UnverifiedWarnOnly)
            );
            let run = run_offline(agent, event, &stdin, &socket_env);
            assert_eq!(run.code, 0);
            assert!(
                run.stdout.is_empty(),
                "{agent} {event} printed {}",
                run.stdout
            );
            assert!(
                run.stderr.contains("not enforced"),
                "{agent} {event}: {}",
                run.stderr
            );
            let event_json = &parse_line(&run.sent[0])["guardEvent"];
            assert_eq!(event_json["enforced"], false, "{agent} {event}");
            assert!(
                matches!(event_json["action"].as_str(), Some("deny" | "ask")),
                "{agent} {event}"
            );
        }
        // Only claude's PreToolUse has a measured deny contract.
        assert_eq!(
            deny_protocol("claude", "PreToolUse"),
            Some(ProviderDenyProtocol::ClaudePreToolUseVerified)
        );
        assert_eq!(deny_protocol("claude", "PostToolUse"), None);
        // cursor's preToolUse for a shell command leaves the decision to beforeShellExecution.
        let mut shell: Value = serde_json::from_str(fixture("cursor-preToolUse")).unwrap();
        shell["tool_name"] = Value::from("Shell");
        shell["tool_input"] = serde_json::json!({"command": "rm -rf /etc"});
        assert_eq!(
            decide_clean("cursor", "preToolUse", &shell, &socket_env),
            None
        );
    }

    #[test]
    fn a_claude_hook_inside_grok_leaves_exactly_one_decision_to_grok() {
        let grok = |key: &str| match key {
            "GROK_HOOK_EVENT" => Some("pre_tool_use".to_string()),
            other => socket_env(other),
        };
        let mut decisions = 0;
        let mut outputs = Vec::new();
        for (agent, stdin) in [
            ("claude", fixture("claude-PreToolUse-deny").to_owned()),
            ("grok", with_command("grok-PreToolUse", "rm -rf /etc")),
        ] {
            let invocation = HookInvocation {
                agent,
                event: "PreToolUse",
                stdin: stdin.as_bytes(),
                env: &grok,
                now_ms: NOW_MS,
            };
            let (mut stdout, mut stderr, mut sent) = (Vec::new(), Vec::new(), Vec::new());
            run_hook(
                &invocation,
                |_, _, _| None,
                |agent: &str,
                 event: &str,
                 payload: &Value,
                 env: &dyn Fn(&str) -> Option<String>| {
                    decisions += 1;
                    decide_clean(agent, event, payload, env)
                },
                |_, line| {
                    sent.push(line.to_owned());
                    Ok(())
                },
                &mut stdout,
                &mut stderr,
            );
            outputs.push((agent, stdout, sent));
        }
        assert_eq!(decisions, 1, "only grok's own hook decides");
        let guard_events: Vec<Value> = outputs
            .iter()
            .flat_map(|(_, _, sent)| sent.iter().map(|line| parse_line(line)))
            .filter_map(|report| report.get("guardEvent").cloned())
            .collect();
        assert_eq!(guard_events.len(), 1);
        assert_eq!(guard_events[0]["action"], outside_cwd_verdict());
        assert!(
            outputs.iter().all(|(_, stdout, _)| stdout.is_empty()),
            "no double deny on stdout"
        );
        assert!(
            outputs[0].2.is_empty(),
            "the claude entry reports nothing inside grok"
        );
    }

    #[test]
    fn pre_tool_use_never_asks_the_daemon_and_other_events_never_decide() {
        // run_offline panics if the context closure runs; PreToolUse must not reach it.
        assert_eq!(
            run_offline(
                "claude",
                "PreToolUse",
                fixture("claude-PreToolUse-deny"),
                &socket_env
            )
            .code,
            0
        );
        for (agent, event, name) in [
            ("claude", "PostToolUse", "claude-PostToolUse"),
            ("claude", "Stop", "claude-Stop"),
            ("codex", "UserPromptSubmit", "codex-UserPromptSubmit"),
        ] {
            let invocation = HookInvocation {
                agent,
                event,
                stdin: fixture(name).as_bytes(),
                env: &socket_env,
                now_ms: NOW_MS,
            };
            let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
            run_hook(
                &invocation,
                |_, _, _| None,
                |_: &str,
                 _: &str,
                 _: &Value,
                 _: &dyn Fn(&str) -> Option<String>|
                 -> Option<GuardDecisionOutput> {
                    panic!("{agent} {event} is not a pre-exec event")
                },
                |_, _| Ok(()),
                &mut stdout,
                &mut stderr,
            );
            assert!(stdout.is_empty(), "{name}");
        }
    }

    #[test]
    fn a_post_tool_use_edit_reports_its_files_and_a_clean_last_action() {
        let (_, line) = prepare(
            "claude",
            "PostToolUse",
            fixture("claude-PostToolUse-edit").as_bytes(),
            &socket_env,
        )
        .unwrap();
        assert!(!line.contains("sk-secret-123"), "{line}");
        let report: AgentStateReport = serde_json::from_str(line.trim()).unwrap();
        assert_eq!(report.files, Some(vec!["src/auth.rs".to_string()]));
        assert_eq!(report.last_action.as_deref(), Some("Edited auth.rs"));
        assert_eq!(report.state, "working");
        // A shell call reports what ran, never its inline credentials.
        let stdin = with_command(
            "claude-PostToolUse",
            "API_KEY=sk-secret-123 cargo test --workspace && curl -H 'Authorization: Bearer tok-123' https://user:pw@example.com",
        );
        let (_, line) = prepare("claude", "PostToolUse", stdin.as_bytes(), &socket_env).unwrap();
        let report: AgentStateReport = serde_json::from_str(line.trim()).unwrap();
        assert_eq!(report.last_action.as_deref(), Some("Ran cargo test"));
        assert_eq!(report.files, None);
        for secret in ["sk-secret-123", "tok-123", "user:pw"] {
            assert!(!line.contains(secret), "{secret} leaked: {line}");
        }
        // The measured PostToolUse fixtures report a last action too; PreToolUse reports none.
        let (_, line) = prepare(
            "claude",
            "PostToolUse",
            fixture("claude-PostToolUse").as_bytes(),
            &socket_env,
        )
        .unwrap();
        assert_eq!(parse_line(&line)["lastAction"], "Ran touch created.txt");
        let (_, line) = prepare(
            "claude",
            "PreToolUse",
            fixture("claude-PreToolUse").as_bytes(),
            &socket_env,
        )
        .unwrap();
        assert!(parse_line(&line).get("lastAction").is_none());
    }

    #[test]
    fn edited_files_are_unique_bounded_and_relative() {
        let long = format!("/repo/{}.rs", "x".repeat(MAX_REPORT_FILE_CHARS));
        let mut edits: Vec<Value> = (0..40)
            .map(|index| serde_json::json!({"file_path": format!("/repo/src/file{index}.rs")}))
            .collect();
        edits.insert(0, serde_json::json!({"file_path": long}));
        edits.insert(1, serde_json::json!({"file_path": "/repo/src/file0.rs"}));
        let payload = serde_json::json!({
            "cwd": "/repo",
            "tool_name": "MultiEdit",
            "tool_input": {"file_path": "./lib.rs", "edits": edits},
        });
        let files = edited_files(&payload);
        assert_eq!(files.len(), MAX_REPORT_FILES);
        assert_eq!(files[0], "lib.rs");
        assert_eq!(files[1], "src/file0.rs");
        assert!(files
            .iter()
            .all(|file| file.chars().count() <= MAX_REPORT_FILE_CHARS));
        let mut unique = files.clone();
        unique.dedup();
        assert_eq!(unique, files);
        assert_eq!(
            last_action(&payload).as_deref(),
            Some("Edited lib.rs and 31 more")
        );
        // Patch tools name their files in headers; a read names none.
        let patch = serde_json::json!({
            "cwd": "/repo",
            "tool_name": "apply_patch",
            "tool_input": {"command": "*** Begin Patch\n*** Update File: /repo/a.rs\n*** Add File: b.rs\n*** End Patch"},
        });
        assert_eq!(
            edited_files(&patch),
            vec!["a.rs".to_string(), "b.rs".to_string()]
        );
        let read = serde_json::json!({"tool_name": "Read", "tool_input": {"file_path": "/repo/protocol.rs"}});
        assert!(edited_files(&read).is_empty());
        assert_eq!(last_action(&read).as_deref(), Some("Read protocol.rs"));
    }

    #[test]
    fn secrets_are_redacted_from_summaries() {
        assert_eq!(
            redact_secrets("API_KEY=sk-1 GITHUB_TOKEN=ghp_2 cargo test"),
            "API_KEY=*** GITHUB_TOKEN=*** cargo test"
        );
        assert_eq!(
            redact_secrets("login --password hunter2 --user me"),
            "login --password *** --user me"
        );
        assert_eq!(
            redact_secrets("curl -H 'Authorization: Bearer abc' https://u:p@host/x"),
            "curl -H 'Authorization: Bearer *** https://***@host/x"
        );
        assert_eq!(
            redact_secrets("git push https://host/repo.git"),
            "git push https://host/repo.git"
        );
        // The guard's command summary is redacted and bounded too.
        let command = format!(
            "DB_PASSWORD=pw123 rm -rf /etc {}",
            "y".repeat(2 * MAX_DETAIL_CHARS)
        );
        let payload: Value =
            serde_json::from_str(&with_command("claude-PreToolUse-deny", &command)).unwrap();
        let decision = decide_clean("claude", "PreToolUse", &payload, &socket_env).unwrap();
        assert!(!decision.summary.contains("pw123"));
        assert_eq!(decision.summary.chars().count(), MAX_DETAIL_CHARS);
    }

    #[test]
    fn codex_session_end_maps_to_idle_and_reports_provider_session() {
        assert_eq!(state_for("codex", "SessionEnd"), Some(HookState::Idle));
        assert!(HOOK_AGENTS
            .iter()
            .find(|(agent, _)| *agent == "codex")
            .expect("codex is installed")
            .1
            .contains(&"SessionEnd"));

        let payload = serde_json::json!({
            "session_id": CODEX_ID,
            "transcript_path": CODEX_TRANSCRIPT,
            "cwd": "/private/tmp/parity-codex.l1gL",
            "hook_event_name": "SessionEnd",
            "reason": "prompt_input_exit"
        });
        let (endpoint, line) = prepare(
            "codex",
            "SessionEnd",
            payload.to_string().as_bytes(),
            &socket_env,
        )
        .expect("codex SessionEnd must emit an agentState report");
        assert_eq!(endpoint, Endpoint::Socket("/tmp/agent-state.sock".into()));
        let report = parse_line(&line);
        assert_eq!(report["type"], "agentState");
        assert_eq!(report["sessionId"], "pane-1");
        assert_eq!(report["agent"], "codex");
        assert_eq!(report["state"], "idle");
        assert_eq!(report["providerSession"]["id"], CODEX_ID);
        assert_eq!(
            report["providerSession"]["transcriptPath"],
            CODEX_TRANSCRIPT
        );
    }
}
