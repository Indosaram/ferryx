// Product hooks the harness depends on, probed from the checkout that the QA bundles are built
// from. A scenario whose hook is missing is reported BLOCKED with the exact barrier instead of
// being run against a build that cannot exercise it. Probes read source only; they never build.

import { existsSync, readFileSync } from 'node:fs';
import path from 'node:path';

/**
 * Each hook: files (relative to the checkout), a pattern that must match in at least one of them,
 * the plan todo that owns it, and the scenarios that need it. platforms limits where it matters.
 */
export const HOOKS = Object.freeze([
  { id: 'listenerStall', owner: 'todo 12 (ferryx-foundation qa_barrier.rs QaFixtureKind::DaemonListenerStall)', files: ['crates/ferryx-foundation/src/qa_barrier.rs'], pattern: /DaemonListenerStall/, scenarios: ['Q04'] },
  { id: 'probeFault', owner: 'todo 12 (OwnerProbe reads FERRYX_QA_PROBE_FAULT under local-split-qa)', files: ['crates/ferryx-daemon/src/daemon/owner_admission.rs'], pattern: /FERRYX_QA_PROBE_FAULT/, scenarios: ['Q05'] },
  { id: 'buildSalt', owner: 'todo 12 (daemon/qa_build_salt.rs: option_env!("FERRYX_QA_BUILD_SALT") #[used] static under local-split-qa)', files: ['crates/ferryx-daemon/src/daemon/qa_build_salt.rs'], pattern: /#\[used\][\s\S]*option_env!\("FERRYX_QA_BUILD_SALT"\)/, scenarios: ['Q07', 'Q08'] },
  { id: 'protocolBump', owner: 'todo 9 (Cargo feature qa-protocol-bump -> DAEMON_PROTOCOL_VERSION 6)', files: ['src-tauri/Cargo.toml'], pattern: /^qa-protocol-bump\s*=/m, scenarios: ['Q08b', 'Q09'] },
  { id: 'disableControl', owner: 'todo 15 (FERRYX_QA_DISABLE_CONTROL)', files: ['crates/ferryx-daemon/src/daemon/control_server.rs'], pattern: /FERRYX_QA_DISABLE_CONTROL/, scenarios: ['Q09'] },
  { id: 'handoverCandidate', owner: 'todo 8 (handover-request.json + start_handover_candidate)', files: ['crates/ferryx-daemon/src/daemon/handover_request.rs', 'crates/ferryx-daemon/src/daemon/supervisor.rs'], pattern: /start_handover_candidate/, scenarios: ['Q08', 'Q08b'], platforms: ['mac', 'linux'] },
  { id: 'authorityTransfer', owner: 'todo 8 (candidate adopts listener and lock fds via request_authority/recv_authority before commit)', files: ['crates/ferryx-daemon/src/daemon/server/serve_loop.rs'], pattern: /(request|recv)_authority\s*\(/, scenarios: ['Q08', 'Q08b'], platforms: ['mac', 'linux'] },
  { id: 'windowsPending', owner: 'todo 9 (IpcErrorCode::DaemonUpdatePending)', files: ['crates/ferryx-foundation/src/ipc_error.rs'], pattern: /DaemonUpdatePending/, scenarios: ['Q08b', 'Q09'], platforms: ['windows'] },
  { id: 'writeAckHoldArm', owner: 'todo 12 (qa_producers.rs WRITE_ACK_HOLD_ARM: <barriers>/write-ack-hold.request.json / .release.json { runId, operationId, sessionId } -> write-ack-hold.receipt.jsonl)', files: ['crates/ferryx-daemon/src/daemon/qa_producers.rs'], pattern: /pub const WRITE_ACK_HOLD_ARM: &str = "write-ack-hold"/, scenarios: ['Q11'] },
  { id: 'macPlistForwardsIsolationEnv', owner: 'todo 4 (QA plist must carry FERRYX_DATA_DIR/RUNTIME_DIR/SESSION_DIR, else the job daemon uses the dev runtime)', files: ['crates/ferryx-daemon/src/daemon/launchd.rs'], pattern: /EnvironmentVariables/, scenarios: ['Q00'], platforms: ['mac'], gatesAll: true },
  { id: 'jobForwardsQaBarrier', owner: 'todos 4-6 (job daemon receives FERRYX_QA_BARRIER_DIR/FERRYX_QA_RUN_ID under local-split-qa)', files: ['crates/ferryx-daemon/src/daemon/launchd.rs', 'crates/ferryx-daemon/src/daemon/supervisor_linux.rs', 'crates/ferryx-daemon/src/daemon/supervisor_windows.rs'], pattern: /FERRYX_QA_BARRIER_DIR/, scenarios: ['Q04', 'Q11'] },
  { id: 'handoverFaultArm', owner: 'todo 8 (qa_producers.rs HANDOVER_FAULT_REQUEST: <barriers>/handover-fault.request.json { runId, operationId, fault } read at PrepareHandover and at candidate boot)', files: ['crates/ferryx-daemon/src/daemon/qa_producers.rs'], pattern: /HANDOVER_FAULT_REQUEST: &str = "handover-fault\.request\.json"/, scenarios: ['Q08'], platforms: ['mac', 'linux'] },
  { id: 'transferFaultArm', owner: 'todo 12 (qa_producers.rs TRANSFER_FAULT_*: todo 8 authority-transfer failure variants armed through handover-fault.request.json)', files: ['crates/ferryx-daemon/src/daemon/qa_producers.rs'], pattern: /pub const TRANSFER_FAULT_REQUEST_EXPIRED: &str = "request-expired-mid-transfer"/, scenarios: ['Q08'], platforms: ['mac', 'linux'] },
  { id: 'candidateAcceptCounters', owner: 'todo 8 (qa_producers.rs note_authority_stage: per-stage acceptCounts of every inherited listener in handover-authority.receipt.jsonl)', files: ['crates/ferryx-daemon/src/daemon/qa_producers.rs'], pattern: /pub const AUTHORITY_STAGE: &str = "handover-authority"[\s\S]*"acceptCounts": accept_counts/, scenarios: ['Q08', 'Q08b'], platforms: ['mac', 'linux'] },
  { id: 'forceFallback', owner: 'todo 12 (FERRYX_QA_FORCE_FALLBACK=1 under local-split-qa routes connect_or_spawn to the detached fallback)', files: ['crates/ferryx-daemon/src/daemon/owner_admission.rs'], pattern: /FORCE_FALLBACK_ENV: &str = "FERRYX_QA_FORCE_FALLBACK"/, scenarios: ['Q06', 'Q06w'] },
  { id: 'detachGuard', owner: 'todo 6 carry-over (Windows detach guard returns DAEMON_DETACH_UNAVAILABLE inside a no-breakaway job)', files: ['crates/ferryx-daemon/src/daemon/client.rs'], pattern: /code = "DAEMON_DETACH_UNAVAILABLE"/, scenarios: ['Q06w'], platforms: ['windows'] },
  { id: 'qaHostBootOverride', owner: 'adoption todo 14 (host_boot.rs honors FERRYX_QA_HOST_BOOT_TIME_MS under local-split-qa while FERRYX_QA_RUN_ID is set)', files: ['crates/ferryx-foundation/src/host_boot.rs'], pattern: /QA_HOST_BOOT_TIME_ENV: &str = "FERRYX_QA_HOST_BOOT_TIME_MS"[\s\S]*qa_host_boot_override\(run_id/, scenarios: ['Q14'] },
  { id: 'killAdoptedFault', owner: 'adoption todo 15 (qa_producers.rs QA_FAULT_KILL_ADOPTED: FERRYX_QA_FAULT=kill-adopted beside FERRYX_QA_RUN_ID kills every adopted child after commit)', files: ['crates/ferryx-daemon/src/daemon/qa_producers.rs'], pattern: /pub const QA_FAULT_KILL_ADOPTED: &str = "kill-adopted"/, scenarios: ['Q03b'], platforms: ['mac', 'linux'] },
]);

/** adoption todo 15: runner-selectable FERRYX_QA_FAULT values (qa_producers.rs QA_FAULT_*), each with the only scenario it may run with. */
export const QA_FAULT_ENV = 'FERRYX_QA_FAULT';
export const QA_FAULTS = Object.freeze({ 'kill-adopted': 'Q03b' });

/** todo 8's FERRYX_QA_HANDOVER_FAULT commit-phase values (daemon/qa_producers.rs). */
export const HANDOVER_FAULT_ENV = 'FERRYX_QA_HANDOVER_FAULT';
export const HANDOVER_FAULTS = Object.freeze(['decision-write-failure', 'drop-commit-ok-before-record', 'drop-commit-ok-after-record', 'abort-after-adopt']);
/**
 * todo 8's four authority-transfer failure variants (task-8-handover.log 10-17), the
 * qa_producers.rs TRANSFER_FAULT_* values. Each aborts before commit: the predecessor stays owner
 * and the candidate exits.
 */
export const TRANSFER_FAULTS = Object.freeze(['authority-frame-missing-fd-kind', 'listener-getsockname-mismatch', 'lock-fd-not-locked', 'request-expired-mid-transfer']);
/** The plan's forced commit failure, run as its own Q08 case. */
export const FORCED_COMMIT_FAILURE = 'decision-write-failure';

export function probeHooks(checkout, platform, readFile = (f) => readFileSync(f, 'utf8'), exists = existsSync) {
  const result = {};
  for (const hook of HOOKS) {
    if (hook.platforms && !hook.platforms.includes(platform)) {
      result[hook.id] = { present: true, notApplicable: true, owner: hook.owner };
      continue;
    }
    const matched = hook.files.filter((f) => {
      const full = path.join(checkout, f);
      return exists(full) && hook.pattern.test(readFile(full));
    });
    result[hook.id] = { present: matched.length > 0, matchedIn: matched, owner: hook.owner, scenarios: hook.scenarios, gatesAll: Boolean(hook.gatesAll) };
  }
  return result;
}

/** Missing hooks a scenario depends on (empty = runnable). */
export function missingHooksFor(scenarioId, hookResult) {
  return HOOKS.filter((h) => {
    const r = hookResult[h.id];
    if (!r || r.notApplicable || r.present) return false;
    return h.gatesAll || h.scenarios.includes(scenarioId);
  }).map((h) => ({ id: h.id, owner: h.owner }));
}
