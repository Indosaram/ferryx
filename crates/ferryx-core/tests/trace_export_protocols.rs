//! Zero-FFI Rust integration tests that drive real `ferryx_core::ring_buffer`
//! and `ferryx_core::protocol_kernels` logic and emit NDJSON traces (both valid
//! and negatively mutated) for TLC trace validation.

use std::fs;
use std::path::PathBuf;

use ferryx_core::protocol_kernels::{
    apply_agent_state_transition, AgentStateMachine, AgentStateOrigin,
    AgentStateTransitionDecision, RemoteDesktopLock, SessionLifecycleRegistryKernel,
    SessionProcessState,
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

fn origin_name(origin: AgentStateOrigin) -> &'static str {
    match origin {
        AgentStateOrigin::Agent => "Agent",
        AgentStateOrigin::ProcessReleased => "ProcessReleased",
        AgentStateOrigin::ProcessObserved => "ProcessObserved",
        AgentStateOrigin::ManualReset => "ManualReset",
    }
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

#[test]
fn trace_export_agent_state() {
    let mut sm = AgentStateMachine::new();
    let mut lines: Vec<String> = Vec::new();
    let mut step: u64 = 1;

    // Step 1: legacy baseline accepted (no prior state)
    let dec = sm.apply_legacy_baseline(AgentStateOrigin::Agent);
    assert_eq!(
        dec,
        AgentStateTransitionDecision::Accept(AgentStateOrigin::Agent)
    );
    lines.push(format!(
        "{{\"step\":{step},\"event\":\"legacy_baseline\",\"decision\":\"accept\",\"origin\":\"{}\",\"running\":{}}}",
        origin_name(sm.origin().unwrap()),
        sm.running()
    ));
    step += 1;

    // Step 2: ProcessObserved while Agent is authoritative -> MUST be ignored
    let (dec, next_sm) = apply_agent_state_transition(sm, AgentStateOrigin::ProcessObserved);
    assert_eq!(dec, AgentStateTransitionDecision::Ignore);
    sm = next_sm;
    lines.push(format!(
        "{{\"step\":{step},\"event\":\"process_observed\",\"decision\":\"ignore\",\"origin\":\"{}\",\"running\":{}}}",
        origin_name(sm.origin().unwrap()),
        sm.running()
    ));
    step += 1;

    // Step 3: ProcessReleased -> accepted, running = false
    let (dec, next_sm) = apply_agent_state_transition(sm, AgentStateOrigin::ProcessReleased);
    assert_eq!(
        dec,
        AgentStateTransitionDecision::Accept(AgentStateOrigin::ProcessReleased)
    );
    sm = next_sm;
    lines.push(format!(
        "{{\"step\":{step},\"event\":\"process_released\",\"decision\":\"accept\",\"origin\":\"{}\",\"running\":{}}}",
        origin_name(sm.origin().unwrap()),
        sm.running()
    ));
    step += 1;

    // Step 4: ProcessObserved after ProcessReleased -> accepted, re-arms running = true
    let (dec, next_sm) = apply_agent_state_transition(sm, AgentStateOrigin::ProcessObserved);
    assert_eq!(
        dec,
        AgentStateTransitionDecision::Accept(AgentStateOrigin::ProcessObserved)
    );
    sm = next_sm;
    lines.push(format!(
        "{{\"step\":{step},\"event\":\"process_observed\",\"decision\":\"accept\",\"origin\":\"{}\",\"running\":{}}}",
        origin_name(sm.origin().unwrap()),
        sm.running()
    ));
    step += 1;

    // Step 5: ManualReset -> accepted, running = false
    let (dec, next_sm) = apply_agent_state_transition(sm, AgentStateOrigin::ManualReset);
    assert_eq!(
        dec,
        AgentStateTransitionDecision::Accept(AgentStateOrigin::ManualReset)
    );
    sm = next_sm;
    lines.push(format!(
        "{{\"step\":{step},\"event\":\"manual_reset\",\"decision\":\"accept\",\"origin\":\"{}\",\"running\":{}}}",
        origin_name(sm.origin().unwrap()),
        sm.running()
    ));
    step += 1;

    // Step 6: ProcessObserved after ManualReset -> MUST be ignored
    let (dec, next_sm) = apply_agent_state_transition(sm, AgentStateOrigin::ProcessObserved);
    assert_eq!(dec, AgentStateTransitionDecision::Ignore);
    sm = next_sm;
    lines.push(format!(
        "{{\"step\":{step},\"event\":\"process_observed\",\"decision\":\"ignore\",\"origin\":\"{}\",\"running\":{}}}",
        origin_name(sm.origin().unwrap()),
        sm.running()
    ));
    step += 1;

    // Step 7: Canonical Agent report -> accepted
    let (dec, next_sm) = apply_agent_state_transition(sm, AgentStateOrigin::Agent);
    assert_eq!(
        dec,
        AgentStateTransitionDecision::Accept(AgentStateOrigin::Agent)
    );
    sm = next_sm;
    lines.push(format!(
        "{{\"step\":{step},\"event\":\"agent_report\",\"decision\":\"accept\",\"origin\":\"{}\",\"running\":{}}}",
        origin_name(sm.origin().unwrap()),
        sm.running()
    ));

    let valid_path = write_ndjson("agent_state.valid.ndjson", &lines);
    assert!(valid_path.exists());

    // Negative mutated trace: observe_foreground_agent overwrites authoritative Agent state at step 2
    let mut neg_lines = lines.clone();
    neg_lines[1] =
        "{\"step\":2,\"event\":\"process_observed\",\"decision\":\"accept\",\"origin\":\"ProcessObserved\",\"running\":false}".to_string();
    let neg_path = write_ndjson("agent_state.negative.ndjson", &neg_lines);
    assert!(neg_path.exists());
}

#[test]
fn trace_export_remote_desktop_lock() {
    let mut lock = RemoteDesktopLock::new(1);
    let mut lines: Vec<String> = Vec::new();
    let mut step: u64 = 1;

    // Step 1: init_lock
    lines.push(format!(
        "{{\"step\":{step},\"event\":\"init_lock\",\"host\":\"None\",\"epoch\":0,\"accepted\":true,\"current_epoch\":{},\"locked\":{},\"locked_epoch\":{}}}",
        lock.current_epoch(),
        lock.is_locked(),
        lock.locked_epoch().unwrap_or(0)
    ));
    step += 1;

    // Step 2: acquire epoch 1 by HostA
    let ok = lock.acquire(1).is_ok();
    assert!(ok);
    lines.push(format!(
        "{{\"step\":{step},\"event\":\"acquire\",\"host\":\"HostA\",\"epoch\":1,\"accepted\":true,\"current_epoch\":{},\"locked\":{},\"locked_epoch\":{}}}",
        lock.current_epoch(),
        lock.is_locked(),
        lock.locked_epoch().unwrap_or(0)
    ));
    step += 1;

    // Step 3: mutate by HostA at epoch 1 -> accepted
    assert!(lock.validate_epoch(1).is_ok());
    lines.push(format!(
        "{{\"step\":{step},\"event\":\"mutate\",\"host\":\"HostA\",\"epoch\":1,\"accepted\":true,\"current_epoch\":{},\"locked\":{},\"locked_epoch\":{}}}",
        lock.current_epoch(),
        lock.is_locked(),
        lock.locked_epoch().unwrap_or(0)
    ));
    step += 1;

    // Step 4: acquire epoch 2 by HostB (supersedes epoch 1)
    assert!(lock.acquire(2).is_ok());
    lines.push(format!(
        "{{\"step\":{step},\"event\":\"acquire\",\"host\":\"HostB\",\"epoch\":2,\"accepted\":true,\"current_epoch\":{},\"locked\":{},\"locked_epoch\":{}}}",
        lock.current_epoch(),
        lock.is_locked(),
        lock.locked_epoch().unwrap_or(0)
    ));
    step += 1;

    // Step 5: stale mutate attempt by HostA at epoch 1 -> rejected
    assert!(lock.validate_epoch(1).is_err());
    lines.push(format!(
        "{{\"step\":{step},\"event\":\"mutate\",\"host\":\"HostA\",\"epoch\":1,\"accepted\":false,\"current_epoch\":{},\"locked\":{},\"locked_epoch\":{}}}",
        lock.current_epoch(),
        lock.is_locked(),
        lock.locked_epoch().unwrap_or(0)
    ));
    step += 1;

    // Step 6: stale clear_if_epoch attempt at epoch 1 -> rejected
    assert!(!lock.clear_if_epoch(1));
    lines.push(format!(
        "{{\"step\":{step},\"event\":\"clear_if_epoch\",\"host\":\"HostA\",\"epoch\":1,\"accepted\":false,\"current_epoch\":{},\"locked\":{},\"locked_epoch\":{}}}",
        lock.current_epoch(),
        lock.is_locked(),
        lock.locked_epoch().unwrap_or(0)
    ));
    step += 1;

    // Step 7: valid clear_if_epoch by HostB at epoch 2 -> accepted
    assert!(lock.clear_if_epoch(2));
    lines.push(format!(
        "{{\"step\":{step},\"event\":\"clear_if_epoch\",\"host\":\"HostB\",\"epoch\":2,\"accepted\":true,\"current_epoch\":{},\"locked\":{},\"locked_epoch\":{}}}",
        lock.current_epoch(),
        lock.is_locked(),
        lock.locked_epoch().unwrap_or(0)
    ));

    let valid_path = write_ndjson("remote_desktop_lock.valid.ndjson", &lines);
    assert!(valid_path.exists());

    // Negative mutated trace: stale epoch 1 mutate falsely accepted while locked at epoch 2
    let mut neg_lines = lines.clone();
    neg_lines[4] =
        "{\"step\":5,\"event\":\"mutate\",\"host\":\"HostA\",\"epoch\":1,\"accepted\":true,\"current_epoch\":2,\"locked\":true,\"locked_epoch\":2}".to_string();
    let neg_path = write_ndjson("remote_desktop_lock.negative.ndjson", &neg_lines);
    assert!(neg_path.exists());
}
