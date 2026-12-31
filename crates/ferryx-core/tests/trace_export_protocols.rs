//! Zero-FFI Rust integration tests that drive real `ferryx_core::ring_buffer`
//! and `ferryx_core::protocol_kernels` logic and emit NDJSON traces (both valid
//! and negatively mutated) for TLC trace validation.

use std::fs;
use std::path::PathBuf;

use ferryx_core::protocol_kernels::{
    agent_state_sanitize_record, agent_state_trace_record, resolve_agent_state, AgentActivity,
    AgentBlockedKind, AgentStateEffect, AgentStateInput, AgentStateOrigin, DeviceGrantKernel,
    ProgramReport, ProgramReportState, SessionLifecycleRegistryKernel, SessionProcessState,
};
use ferryx_core::ring_buffer::{plan_ring_eviction, validate_chunk_sequence, ReplayGap};

fn trace_out_dir() -> PathBuf {
    let dir = match std::env::var_os("FERRYX_TRACE_OUT_DIR") {
        Some(v) => PathBuf::from(v),
        None => std::env::temp_dir().join("ferryx-t5-traces"),
    };
    fs::create_dir_all(&dir).expect("create trace output dir");
    dir
}

fn write_ndjson(name: &str, lines: &[String]) -> PathBuf {
    let path = trace_out_dir().join(name);
    let mut content = lines.join("\n");
    content.push('\n');
    fs::write(&path, content).expect("write ndjson trace");
    path
}

fn state_name(state: SessionProcessState) -> &'static str {
    match state {
        SessionProcessState::Standby => "Standby",
        SessionProcessState::Running => "Running",
        SessionProcessState::Hibernated => "Hibernated",
        SessionProcessState::Suspended => "Suspended",
    }
}

#[test]
fn trace_export_session_replay_gap() {
    let mut reg = SessionLifecycleRegistryKernel::default();
    let session = "sess-1";
    reg.insert_standby(session);

    let capacity = 80usize;
    let mut chunk_lens: Vec<usize> = Vec::new();
    let mut next_seq: u64 = 1;
    let mut available_from: u64 = 0;

    let mut lines: Vec<String> = Vec::new();
    let mut step: u64 = 1;

    // Step 1: init_ring
    lines.push(format!(
        "{{\"step\":{step},\"event\":\"init_ring\",\"capacity\":{capacity},\"next_seq\":{next_seq},\"available_from\":{available_from},\"retained_bytes\":0}}"
    ));
    step += 1;

    // Step 2: mark_running
    reg.mark_running(session);
    lines.push(format!(
        "{{\"step\":{step},\"event\":\"mark_running\",\"state\":\"{}\"}}",
        state_name(reg.state(session).unwrap())
    ));
    step += 1;

    // Step 3: set_active true
    reg.set_active(session, true);
    lines.push(format!(
        "{{\"step\":{step},\"event\":\"set_active\",\"active\":true}}"
    ));
    step += 1;

    // Step 4: mark_idle (active session must NOT become hibernation candidate)
    reg.mark_idle_at(session, 100);
    assert!(reg.hibernation_candidates_at(500, 100).is_empty());
    lines.push(format!(
        "{{\"step\":{step},\"event\":\"mark_idle\",\"idle\":true}}"
    ));
    step += 1;

    // Step 5: set_active false -> now eligible to hibernate after timeout
    reg.set_active(session, false);
    assert_eq!(reg.hibernation_candidates_at(200, 100), vec![session]);
    lines.push(format!(
        "{{\"step\":{step},\"event\":\"set_active\",\"active\":false}}"
    ));
    step += 1;

    // Push 3 chunks of 40 bytes each with capacity 80 -> chunk 1 evicted
    for _ in 0..3 {
        let seq = next_seq;
        next_seq += 1;
        let prev = if seq == 1 { 0 } else { seq - 1 };
        validate_chunk_sequence(seq, prev, next_seq).expect("chunk sequence valid");
        chunk_lens.push(40);
        let (evict, remaining) = plan_ring_eviction(&chunk_lens, capacity);
        if evict > 0 {
            chunk_lens.drain(0..evict);
            available_from = available_from.saturating_add(evict as u64);
        } else if available_from == 0 {
            available_from = seq;
        }
        lines.push(format!(
            "{{\"step\":{step},\"event\":\"push_chunk\",\"capacity\":{capacity},\"next_seq\":{next_seq},\"available_from\":{available_from},\"retained_bytes\":{remaining}}}"
        ));
        step += 1;
    }

    // Valid replay request after seq 0 when available_from = 2 -> no gap
    // Wait: chunk 1 (seq 1) was evicted, so available_from = 2, next_seq = 4.
    // Let's push 1 more chunk so available_from = 3 and requested_after = 0 triggers ReplayGap.
    let seq = next_seq;
    next_seq += 1;
    validate_chunk_sequence(seq, seq - 1, next_seq).expect("chunk sequence valid");
    chunk_lens.push(40);
    let (evict, remaining) = plan_ring_eviction(&chunk_lens, capacity);
    assert_eq!(evict, 1);
    chunk_lens.drain(0..evict);
    available_from += evict as u64;
    lines.push(format!(
        "{{\"step\":{step},\"event\":\"push_chunk\",\"capacity\":{capacity},\"next_seq\":{next_seq},\"available_from\":{available_from},\"retained_bytes\":{remaining}}}"
    ));
    step += 1;

    // Replay with cursor = 2 -> contiguous (no gap)
    assert_eq!(ReplayGap::compute(2, available_from), None);
    lines.push(format!(
        "{{\"step\":{step},\"event\":\"replay\",\"requested_after\":2,\"gap_detected\":false,\"gap_requested_after\":0,\"gap_available_from\":0}}"
    ));
    step += 1;

    // Replay with cursor = 0 -> ReplayGap(0, 3) required
    let gap = ReplayGap::compute(0, available_from).expect("expected replay gap");
    gap.validate(next_seq).expect("gap valid");
    lines.push(format!(
        "{{\"step\":{step},\"event\":\"replay\",\"requested_after\":0,\"gap_detected\":true,\"gap_requested_after\":{},\"gap_available_from\":{}}}",
        gap.requested_after_sequence, gap.available_from_sequence
    ));
    step += 1;

    // Hibernate inactive idle session
    reg.mark_hibernated(session);
    lines.push(format!(
        "{{\"step\":{step},\"event\":\"hibernate\",\"state\":\"{}\"}}",
        state_name(reg.state(session).unwrap())
    ));

    let valid_path = write_ndjson("session_replay_gap.valid.ndjson", &lines);
    assert!(valid_path.exists());

    // Negative mutated trace: silent gap drop (gap_detected = false when cursor = 0 < available_from - 1)
    let mut neg_lines = lines.clone();
    let idx = neg_lines.len() - 2; // the gap replay step
    let neg_step = idx + 1;
    neg_lines[idx] = format!(
        "{{\"step\":{neg_step},\"event\":\"replay\",\"requested_after\":0,\"gap_detected\":false,\"gap_requested_after\":0,\"gap_available_from\":0}}"
    );
    let neg_path = write_ndjson("session_replay_gap.negative.ndjson", &neg_lines);
    assert!(neg_path.exists());
}

fn frame(word: &str, origin: AgentStateOrigin) -> AgentActivity {
    AgentActivity {
        word: word.to_string(),
        origin,
        outcome: None,
        kind: None,
    }
}

/// Raw activity words the remote gateway may be handed, run through `sanitize_activity_state`.
const SANITIZE_INPUTS: [&str; 9] = [
    "working",
    "waiting",
    "blocked",
    "done",
    "idle",
    " Blocked ",
    "DONE",
    "garbage",
    "",
];

#[test]
fn trace_export_agent_state() {
    let protocol = |state, kind| AgentStateInput::Protocol(Some(ProgramReport { state, kind }));
    let same_agent = AgentStateInput::ForegroundObserved {
        sighted: true,
        other_agent: false,
        replaced: false,
    };
    let discovered = AgentStateInput::Discovered {
        holds_live_provider: false,
    };
    let discovered_frame = frame("idle", AgentStateOrigin::ProcessDiscovered);
    // Every producer the daemon has, in an order that crosses each precedence rule once.
    let steps: Vec<(AgentStateInput, Option<AgentActivity>, &str)> = vec![
        (
            AgentStateInput::Legacy {
                is_snapshot: true,
                unchanged: false,
            },
            Some(frame("working", AgentStateOrigin::Agent)),
            "baseline",
        ),
        (
            AgentStateInput::Legacy {
                is_snapshot: true,
                unchanged: false,
            },
            Some(frame("idle", AgentStateOrigin::Agent)),
            "ignore",
        ),
        (protocol(ProgramReportState::Working, None), None, "ignore"),
        (same_agent, None, "ignore"),
        (discovered, Some(discovered_frame.clone()), "relabel"),
        (AgentStateInput::ForegroundRelease, None, "replace"),
        (AgentStateInput::RemoteRelease, None, "ignore"),
        (same_agent, None, "relabel"),
        (
            protocol(
                ProgramReportState::Blocked,
                Some(AgentBlockedKind::Permission),
            ),
            None,
            "replace",
        ),
        (protocol(ProgramReportState::Done, None), None, "replace"),
        (discovered, Some(discovered_frame.clone()), "relabel"),
        (AgentStateInput::Protocol(None), None, "replace"),
        (AgentStateInput::ManualReset, None, "replace"),
        (discovered, Some(discovered_frame.clone()), "relabel"),
        (same_agent, None, "ignore"),
        (
            AgentStateInput::ForegroundObserved {
                sighted: true,
                other_agent: true,
                replaced: false,
            },
            None,
            "replace",
        ),
        (
            AgentStateInput::Report,
            Some(frame("working", AgentStateOrigin::Agent)),
            "incoming",
        ),
        (AgentStateInput::RemoteRelease, None, "replace"),
        (discovered, Some(discovered_frame.clone()), "relabel"),
        (AgentStateInput::ManualReset, None, "replace"),
        (
            AgentStateInput::Report,
            Some(frame("working", AgentStateOrigin::Agent)),
            "incoming",
        ),
        (
            AgentStateInput::ForegroundObserved {
                sighted: true,
                other_agent: true,
                replaced: false,
            },
            None,
            "ignore",
        ),
        (AgentStateInput::ForegroundRelease, None, "replace"),
        (same_agent, None, "relabel"),
        (
            AgentStateInput::Discovered {
                holds_live_provider: true,
            },
            Some(discovered_frame),
            "ignore",
        ),
    ];

    let mut retained: Option<AgentActivity> = None;
    let mut lines: Vec<String> = Vec::new();
    let mut step: u64 = 1;
    for (input, incoming, expected) in steps {
        let effect = resolve_agent_state(retained.as_ref(), input);
        let after = effect.apply(retained.as_ref(), incoming.as_ref());
        let recorded =
            agent_state_trace_record(step, input, incoming.as_ref(), &effect, after.as_ref());
        assert!(
            recorded.contains(&format!("\"effect\":\"{expected}\"")),
            "step {step}: {recorded}"
        );
        if let AgentStateEffect::Ignore = effect {
            assert_eq!(
                after, retained,
                "step {step}: an ignored input changed the state"
            );
        }
        lines.push(recorded);
        retained = after;
        step += 1;
    }
    let protocol_over_agent = 2;
    let foreground_release_working = 5;
    let discovery_over_manual_reset = 13;
    let report_after_manual_reset = 20;
    let other_sighting_over_agent = 21;
    let discovery_live_identity = 24;
    for raw in SANITIZE_INPUTS {
        lines.push(agent_state_sanitize_record(step, raw));
        step += 1;
    }

    let valid_path = write_ndjson("agent_state.valid.ndjson", &lines);
    assert!(valid_path.exists());

    // Negative: an OSC 7501 report replaces the live extension report.
    let mut neg_lines = lines.clone();
    let protocol_working = frame("working", AgentStateOrigin::Protocol);
    neg_lines[protocol_over_agent] = agent_state_trace_record(
        protocol_over_agent as u64 + 1,
        protocol(ProgramReportState::Working, None),
        None,
        &AgentStateEffect::Replace(protocol_working.clone()),
        Some(&protocol_working),
    );
    assert_ne!(neg_lines[protocol_over_agent], lines[protocol_over_agent]);
    assert!(lines[protocol_over_agent].contains("\"origin\":\"Agent\""));
    let neg_path = write_ndjson("agent_state.negative.ndjson", &neg_lines);
    assert!(neg_path.exists());

    // Negative: discovery lifts a manual reset (the rule before discovery kept it).
    let mut neg_lines = lines.clone();
    let lifted = frame("idle", AgentStateOrigin::ProcessDiscovered);
    neg_lines[discovery_over_manual_reset] = agent_state_trace_record(
        discovery_over_manual_reset as u64 + 1,
        discovered,
        Some(&lifted),
        &AgentStateEffect::Relabel {
            origin: AgentStateOrigin::ProcessDiscovered,
            clear_outcome: false,
        },
        Some(&lifted),
    );
    assert!(lines[discovery_over_manual_reset].contains("\"origin\":\"ManualReset\""));
    let neg_path = write_ndjson("agent_state.negative_discovery.ndjson", &neg_lines);
    assert!(neg_path.exists());

    // Negative: a dropped word is presented as a blocked one.
    let mut neg_lines = lines.clone();
    let sanitize_index = neg_lines.len() - 1;
    neg_lines[sanitize_index] = format!(
        "{{\"step\":{},\"event\":\"sanitize\",\"raw\":\"\",\"presented\":\"blocked\"}}",
        sanitize_index + 1
    );
    let neg_path = write_ndjson("agent_state.negative_sanitize.ndjson", &neg_lines);
    assert!(neg_path.exists());

    // Negative: a mid-turn foreground release drops outcome "error".
    let mut neg_lines = lines.clone();
    let released_no_error = frame("idle", AgentStateOrigin::ProcessReleased);
    neg_lines[foreground_release_working] = agent_state_trace_record(
        foreground_release_working as u64 + 1,
        AgentStateInput::ForegroundRelease,
        None,
        &AgentStateEffect::Replace(released_no_error.clone()),
        Some(&released_no_error),
    );
    assert!(lines[foreground_release_working].contains("\"outcome\":\"error\""));
    let neg_path = write_ndjson("agent_state.negative_release_error.ndjson", &neg_lines);
    assert!(neg_path.exists());

    // Negative: discovery overwrites a session that holds a live provider identity.
    let mut neg_lines = lines.clone();
    let live_discovered = frame("idle", AgentStateOrigin::ProcessDiscovered);
    neg_lines[discovery_live_identity] = agent_state_trace_record(
        discovery_live_identity as u64 + 1,
        AgentStateInput::Discovered {
            holds_live_provider: true,
        },
        Some(&live_discovered),
        &AgentStateEffect::Relabel {
            origin: AgentStateOrigin::ProcessDiscovered,
            clear_outcome: false,
        },
        Some(&live_discovered),
    );
    assert!(lines[discovery_live_identity].contains("\"origin\":\"ProcessObserved\""));
    let neg_path = write_ndjson("agent_state.negative_discovery_live.ndjson", &neg_lines);
    assert!(neg_path.exists());

    // Negative: a non-replacing sighting of another agent overwrites a live Agent report.
    let mut neg_lines = lines.clone();
    let observed_idle = frame("idle", AgentStateOrigin::ProcessObserved);
    neg_lines[other_sighting_over_agent] = agent_state_trace_record(
        other_sighting_over_agent as u64 + 1,
        AgentStateInput::ForegroundObserved {
            sighted: true,
            other_agent: true,
            replaced: false,
        },
        None,
        &AgentStateEffect::Replace(observed_idle.clone()),
        Some(&observed_idle),
    );
    assert!(lines[other_sighting_over_agent].contains("\"origin\":\"Agent\""));
    let neg_path = write_ndjson("agent_state.negative_other_sighting.ndjson", &neg_lines);
    assert!(neg_path.exists());

    // Negative: an agent report after ManualReset is ignored.
    let mut neg_lines = lines.clone();
    let manual_reset_kept = frame("idle", AgentStateOrigin::ManualReset);
    neg_lines[report_after_manual_reset] = agent_state_trace_record(
        report_after_manual_reset as u64 + 1,
        AgentStateInput::Report,
        Some(&frame("working", AgentStateOrigin::Agent)),
        &AgentStateEffect::Ignore,
        Some(&manual_reset_kept),
    );
    assert!(lines[report_after_manual_reset].contains("\"origin\":\"Agent\""));
    let neg_path = write_ndjson("agent_state.negative_report_after_reset.ndjson", &neg_lines);
    assert!(neg_path.exists());
}

fn grant_set(list: &[&str]) -> String {
    let mut items: Vec<String> = list.iter().map(|s| format!("\"{s}\"")).collect();
    items.sort();
    format!("[{}]", items.join(","))
}

#[test]
fn trace_export_device_grant() {
    // Two devices. d1 holds a workspace+session grant; d2 starts ungranted. The
    // valid trace exercises admit/refuse across grant, attach, input, revoke,
    // and a cross-device isolation check; negative traces mutate one event each
    // so TLC flags the named invariant.
    let any: &[&str] = &["*"];
    let mut d1 = DeviceGrantKernel::new();
    let mut d2 = DeviceGrantKernel::new();
    let mut lines: Vec<String> = Vec::new();
    let mut step: u64 = 1;

    let snapshot = |step: u64, device: &str, event: &str, k: &DeviceGrantKernel, extra: &str| {
        let (ws, sess) = match k.attached() {
            Some((w, s)) => (
                format!("\"{w}\""),
                match s {
                    Some(s) => format!("\"{s}\""),
                    None => "\"NoneSess\"".to_string(),
                },
            ),
            None => ("\"NoneWS\"".to_string(), "\"NoneSess\"".to_string()),
        };
        let gws: Vec<String> = k.granted_workspaces.clone();
        let gss: Vec<String> = match &k.granted_sessions {
            None => any.iter().map(|s| s.to_string()).collect(),
            Some(v) => v.clone(),
        };
        format!(
            "{{\"step\":{step},\"event\":\"{event}\",\"device\":\"{device}\",{extra}\"grantedWs\":{},\"grantedSess\":{},\"attached\":{},\"selWs\":{ws},\"selSess\":{sess}}}",
            grant_set(&gws.iter().map(String::as_str).collect::<Vec<_>>()),
            grant_set(&gss.iter().map(String::as_str).collect::<Vec<_>>()),
            k.is_attached(),
        )
    };

    // Step 1: init (d1, d2 both empty)
    lines.push(format!(
        "{{\"step\":{step},\"event\":\"init\",\"device\":\"d1\",\"grantedWs\":[],\"grantedSess\":[],\"attached\":false}}"
    ));
    step += 1;

    // Step 2: d1 granted w1 + session s1
    d1.grant(vec!["w1".into()], Some(vec!["s1".into()]));
    lines.push(snapshot(step, "d1", "grant", &d1, ""));
    step += 1;

    // Step 3: d2 has no grant; attach refused (NoUngrantedAttach)
    let refused = d2.attach("w1", None).is_err();
    assert!(refused);
    lines.push(snapshot(
        step,
        "d2",
        "attach",
        &d2,
        "\"ws\":\"w1\",\"session\":\"NoneSess\",\"accepted\":false,",
    ));
    step += 1;

    // Step 4: d1 attach inside its grant -> admitted
    assert!(d1.attach("w1", Some("s1")).is_ok());
    lines.push(snapshot(
        step,
        "d1",
        "attach",
        &d1,
        "\"ws\":\"w1\",\"session\":\"s1\",\"accepted\":true,",
    ));
    step += 1;

    // Step 5: d1 input on the live attach -> admitted
    assert!(d1.input().is_ok());
    lines.push(snapshot(step, "d1", "input", &d1, "\"accepted\":true,"));
    step += 1;

    // Step 6: d1 tries to select outside its grant -> refused (isolation/selection stays in grant)
    let refused = d1.select("w1", Some("s2")).is_err();
    assert!(refused);
    lines.push(snapshot(
        step,
        "d1",
        "select",
        &d1,
        "\"ws\":\"w1\",\"session\":\"s2\",\"accepted\":false,",
    ));
    step += 1;

    // Step 7: d1 input still admitted on the unchanged in-grant selection
    assert!(d1.input().is_ok());
    lines.push(snapshot(step, "d1", "input", &d1, "\"accepted\":true,"));
    step += 1;

    // Step 8: d1 grant revoked; input after revoke refused (NoInputAfterRevoke)
    d1.revoke();
    let refused = d1.input().is_err();
    assert!(refused);
    lines.push(snapshot(step, "d1", "revoke", &d1, ""));
    lines.push(format!(
        "{{\"step\":{},\"event\":\"input\",\"device\":\"d1\",\"accepted\":false,\"grantedWs\":[],\"grantedSess\":[],\"attached\":true,\"selWs\":\"w1\",\"selSess\":\"s1\"}}",
        step + 1
    ));

    let valid_path = write_ndjson("device_grant.valid.ndjson", &lines);
    assert!(valid_path.exists());

    // Negative: an attach outside the device's grant is falsely recorded as admitted.
    let mut neg = lines.clone();
    neg[2] =
        "{\"step\":3,\"event\":\"attach\",\"device\":\"d2\",\"ws\":\"w1\",\"session\":\"NoneSess\",\"accepted\":true,\"grantedWs\":[],\"grantedSess\":[],\"attached\":true,\"selWs\":\"w1\",\"selSess\":\"NoneSess\"}".to_string();
    let neg_path = write_ndjson("device_grant.negative.attach.ndjson", &neg);
    assert!(neg_path.exists());

    // Negative: input after the grant was revoked is falsely recorded as admitted.
    let mut neg = lines.clone();
    let last = neg.len() - 1;
    neg[last] =
        "{\"step\":9,\"event\":\"input\",\"device\":\"d1\",\"accepted\":true,\"grantedWs\":[],\"grantedSess\":[],\"attached\":true,\"selWs\":\"w1\",\"selSess\":\"s1\"}".to_string();
    let neg_path = write_ndjson("device_grant.negative.input.ndjson", &neg);
    assert!(neg_path.exists());

    // Negative: a selection outside the device's grant is falsely recorded as admitted
    // (the device's selection escapes its own grant).
    let mut neg = lines.clone();
    neg[5] =
        "{\"step\":6,\"event\":\"select\",\"device\":\"d1\",\"ws\":\"w1\",\"session\":\"s2\",\"accepted\":true,\"grantedWs\":[\"w1\"],\"grantedSess\":[\"s1\"],\"attached\":true,\"selWs\":\"w1\",\"selSess\":\"s2\"}".to_string();
    let neg_path = write_ndjson("device_grant.negative.select.ndjson", &neg);
    assert!(neg_path.exists());
}
