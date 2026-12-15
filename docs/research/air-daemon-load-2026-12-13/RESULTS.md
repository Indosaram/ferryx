# Air daemon load: results

- Plan: `.omo/plans/air-daemon-load-20261213.md` (todos 1-20, F1-F4). Design: [`IMPL_PLAN.md`](IMPL_PLAN.md).
- Branch: `perf/air-daemon-load-20261213`, base `7dabf37ce` (origin/main when the plan started), head `584ac94f6`.
  The diff is 50 files, +6342/-299 (`git diff --stat 7dabf37ce...584ac94f6`).
- Target machine: indos-MacBook-Air, which ran Ferryx 2026.1213.1 with four daemon generations alive.
- Evidence: `.omo/evidence/air-daemon-load-20261213/` in the integration worktree. It is not committed. File names below
  refer to that directory.
- Status on 2026-12-14: the Air re-measurement at 2026.1213.91 passed every todo 14 window criterion (section 5), but
  its session accounting is unproven. Todo 15 retire was withheld, so two daemon generations remain; the idle CPU
  target passed and the burst measurement was not run (section 6).

## 1. What shipped

Commit shas are the lane commits. The merge commit on the integration branch is in brackets.

| Item | Todo | What shipped | Commits |
|---|---|---|---|
| W0 daemon counters | 2 | `daemon/perf_counters.rs` counts legacy attaches, attach streams and reference-screen resume classes. A 30 s `daemon.perf` line goes to `daemon.log` once the daemon is ready, on every OS. A window with all counters at zero writes nothing. | `253a6416a` [`072a975e8`] |
| W0 frontend counters | 3 | `ui/src/lib/recoveryPerf.ts` writes `app.perf.recovery` every 30 s, with the top 16 sessions (attempt/rearm/probe/paused/resumed) and the top 16 acks (sent/skipped/ok/error). The webview traffic summary lists the top 32 entries plus `otherEmitCount`/`otherInvokeCount`. | `f9e76206f` [`6ccef4faf`] |
| W0 summary size | 18 | The traffic summary drops tail rows until it fits under the switch-debug entry cap, so it is never dropped at 4096 bytes. | `63cc88e44` [`f00b57ddd`] |
| W1 RemoteStatus dedup | 4 | `terminal/remote_status_key.rs` holds a key (state, generation, failure, replayGap, descriptor without `remoteCursor`). The legacy relay in `daemon/proxy.rs`, the `session_service` watch loop, `surface_host.rs` and `ipc/terminal.rs` forward a status only when the key changes. The first frame after every (re)attach is always forwarded. | `0346ced87`, `a55b5f99b` [`865a5a3ef`] |
| W2 SSH retry pause | 5 | Automatic SSH recovery stops after `SSH_AUTO_RETRY_LIMIT = 12` attempts. The pane says "Automatic reconnect stopped after 12 attempts." and offers an enabled Reconnect button. A status change, `connected`, or the window `online` event resumes recovery. There is no exponential backoff and no new `blockedReason`. | `b83948789`, `de96152a4` [`2bfd97c5c`] |
| W2 ack once | 6 | `ui/src/lib/agentOutcomeAck.ts` acknowledges each outcome key once per session. Transient errors are retried at 2/4/8/16 s, at most 5 attempts. `SESSION_NOT_FOUND` stops at once. Keyless outcomes use a shared local fallback key (amendment, section 4). | `946afbd18`, `582624750`, `03b59ac40` [`f350caf45`] |
| W3 cheaper legacy screen reads | 9 | `Resume::Whole` returns the cached snapshot when the history end has not moved. A 2 s throttle applies to passive polling only; reads after a gateway input write bypass it (amendment, section 4). New `LegacyPeer::attach_snapshot` and `RemoteSessionBackend::snapshot_with_sequence` read a snapshot without starting a relay task. `binary_output` stays `false` for legacy peers. | `57b268fc7`, `21d51b4ef` [`72d37a9cb`] |
| W4 daemon retire | 10 | New requests `ListPredecessors` and `RetirePredecessor { pid, start, confirm_sessions }`, with capability `predecessorRetireV1`, unix only and local socket only. Retire first tries cooperative drain. A pre-drain predecessor is sent one SIGTERM (never SIGKILL) only after pid, start-time and session-set checks pass; its sessions are then restored from the retained records. Windows answers `UNSUPPORTED` and does not advertise the capability. | `54106ef76`, `6380083a6` [`d7de8a238`] |
| W4 IPC and Settings | 11, 12 | New commands `cmd_daemon_predecessors` / `cmd_daemon_retire_predecessor`, wrapped by `ui/src/lib/daemonPredecessors.ts`. A Settings > General group "Older background services" lists each predecessor with a Retire button and an inline confirm. The group is hidden on `UNSUPPORTED` (amendment, section 4). | `bf4c9de98`, `57082bb56`, `3e77fe10d`, `dc0423326` [`4514b1bf9`] |
| W5 switch-debug batching | 7, 20 | New `cmd_switch_debug_log_batch`, which rejects more than 256 entries with `INVALID_REQUEST`. The UI sink buffers entries and flushes after 1000 ms, at 256 entries, on `pagehide`, or on hidden. The pending cap is 1024. Todo 7 first shipped 32 / 250 ms / 64, and row 20 retuned it. | `d4331fd40` [`561f8f2d9`], `9e325d56e` [`2d56f98ef`] |
| W6 offline backoff | 8, 17 | After `MACHINE_OFFLINE`, `allocate_e2e_session` refuses locally with `HOST_UNAVAILABLE` for 5, 10, 20, 40, then 60 s. It logs WARN once per streak and debug after that. A success clears the gate. A refusal more than 60 s after the previous pause ended starts a new streak. | `a35717ae3` [`9654dc341`], `212d93670` [`bc33fb694`] |
| HANDOVER_BUSY retry | 19 | A candidate that exits without taking over writes `handover-outcome-<generation>.json` (`HANDOVER_BUSY` or `HANDOVER_ABORTED`). The GUI watches for that record, or for control Hello answering as the new generation, for up to 60 s. On `HANDOVER_BUSY` it asks again after 10/30/60 s, at most 3 times, and re-checks the session-loss guard and takeover before each retry. Records from earlier requests are rejected. | `f6646230a`, `11ed035e0` [`a70b24f28`], `bb6d04089` [`b6153a0ba`] |
| F2 review fixes | - | Unix-only gating (`remove_legacy_peer`, `attaches_for_test`). `ListPredecessors` and `RetirePredecessor` are refused off the local owner socket and over a paired connection. `HANDOVER_BUSY` is kept separate from `HOST_UNAVAILABLE`. A retire with a lost reply becomes an unknown outcome and the list is re-read. Per-round ack bookkeeping. Dead code dropped. The legacy attach counter is incremented after the handshake. | `23cc63e75`, `395da7d01`, `abb798dc0`, `9152f84f1`, `761292244`, `4bae2bb04`, `0df95c885`, `97319ee7c`, `bed7629fd`, `da5ab445b`, `c1d7e64dd` [`b3442c190`] |
| Gate fixes | 13 | The retire fixture gives each session its own remote target. Clippy fixes: boxed retire refusals, boxed `RetainedSource::Ssh`, the `MachineOfflineGate` alias. `SettingsDialog` CLI tests mock `isTauriRuntime`. The a03 owner-CLI fixture expects the current capability lists. | `f274e0e6b` [`df0b86c3d`]; `d26d1381d`, `ffa516048`, `85f61d4d8`, `2099ca98e` [`ee7d56b41`]; `239115339` [`79680b6ba`]; `bbb57af82` [`21105b854`]; `daa9994d6` [`584ac94f6`] |

The one-line list of all 65 commits is in `task-16-diff.txt`.

## 2. Gate receipts per OS

A gate result is valid only for the revision that produced it. Most receipts below are from heads before `584ac94f6`
(F1-8). Todo 13 stays open until one combined run at the current head exists on all three OSes.

Classification key:
- INTRODUCED: fails at head and passes at base `7dabf37ce`, or the test is new.
- PRE-EXISTING: also fails at base.
- HOST: caused by the host (root user, disk, keychain/GUI).
- FLAKY: wall-clock race, passes on rerun or on other hosts.
- UNCLASSIFIED: no base run on that OS.

### Linux

Sources: `task-13-linux.log`, `linux-4514-steps/`, `a03d-attempt-2.log`, ledger.

| Head / host | Step | Result | Classification |
|---|---|---|---|
| `4514b1bf9`, vultr-build (root) | `cargo check`, `cli_build`, `cli_check_nodefault`, `ui build` | ok | - |
| | combined filters (`combined-gate-filters.txt`) | all N > 0. Two failures: `predecessor_retire_tests` 17/1 (with `ssh_survival_tests` 62/1, the same test) and `reference_chat` 730/1 | retire test INTRODUCED, fixed by `f274e0e6b` (19/0 and 64/0 at `df0b86c3d` and `ee7d56b41`). `reference_chat` is HOST (root): 725/1 at base as root, 731/0 non-root at `b3442c190` and `ee7d56b41` |
| | `cargo test --lib` | 9095 passed / 13 failed | 2 x a03 INTRODUCED, fixed (see `584ac94f6` below). Retire test INTRODUCED, fixed. `p03` auth, `a06` filesystem, `ssh_bridge_live_loopback`, `direct_ssh_real_transport`, `remote_ssh_first_spawn_automatically`: PRE-EXISTING (fail at base on omarchy). `remote_ssh_first_spawn_child`: FLAKY at base. `r12_unreadable_root`, session quarantine, `ssh::browse` unreadable, worktree unwritable exclude: HOST (root), base unverified. `reference_chat` staged delete: HOST (root) |
| | clippy | head 40 errors; the base error count was not recorded (the base clippy step logged only `rc=101`) | 4 INTRODUCED (`predecessor_retire` result_large_err x3, `secure_http` type_complexity), fixed in `ee7d56b41` |
| | `cargo fmt --check` | fails | PRE-EXISTING tree-wide: fails at base; 871 files differ under rustfmt 1.98 |
| | UI full | 14217 passed / 28 failed (6 files) | 21 in RemoteAttention, RemoteUI, RemoteApp.mobileTopBar, RemoteSsh and agentReconnect.integration: PRE-EXISTING. 7 in `SettingsDialog.cli.test.tsx`: INTRODUCED, fixed in `ee7d56b41` (7/7) |
| `ee7d56b41`, omarchy (non-root, rustc 1.98.1) | `predecessor_retire_tests`, `ssh_survival_tests`, `retained_recovery_tests`, `secure_http`, `reference_chat` | 19/0, 64/0, 8/0, 16/0, 731/0 | - |
| | clippy | 35 errors, 6 in diff files | all 6 PRE-EXISTING at base. INTRODUCED = 0 |
| | a03 owner-CLI fixture | 0 passed / 2 failed (top-level run; the step sum of 4 double-counted nested child-runner lines) | INTRODUCED, fixed by later a03 commits |
| `584ac94f6`, omarchy (non-root) | a03 owner-CLI fixture | 2 passed / 0 failed (top-level run; the step sum of 3 counted a nested child-runner line) | - |
| | clippy | 35 errors, 6 in diff files | all PRE-EXISTING. INTRODUCED = 0 |

The ledger (2026-12-14T03:12Z) records that the other filters, taken from the `21105b854` receipts, all pass.

### macOS

Sources: `task-13-macos.log`, `task-13-macos-codemagic.log`, ledger.

| Head / host | Step | Result | Classification |
|---|---|---|---|
| `df0b86c3d`, Codemagic build `6b1e9cdaf6a8dfcaadd51bc9` | clippy | pass | - |
| | `cargo test --lib` | 9069 passed / 9 failed | 2 x a03 INTRODUCED, fixed. `direct_ssh_real_transport`, `remote_ssh_first_spawn_automatically`, `ssh_bridge_live_loopback`, `p03`, `a06`: same as Linux PRE-EXISTING. `terminal::pty` child-closes, `default_table_matches_legacy_predicates`, `cli_help_version vault_mcp_stdio`: files not in the diff |
| `df0b86c3d`, maho-mac (rustc 1.99) | `cargo check`, `cli_build`, `cli_check_nodefault` | rc 0 | - |
| | clippy | 41 errors | the 3 in diff files (`agent_control_service` `http_device`/`http_machine_peer`, `server.rs:7532`) are PRE-EXISTING at Linux base |
| | `cargo test --lib` | 9128 passed / 17 failed | a03 x2 INTRODUCED, fixed. Linux-base failures PRE-EXISTING. `agent_control_service` ack test, `path_select` stale/future origin, `ssh_bridge` stdout-EOF stderr drain: FLAKY (wall-clock ms races; pass on Linux and Codemagic). `font_manager` Korean weight and 4 x `vault::broker_host`: HOST (keychain/no GUI) |

There is no macOS base run: maho-mac was not offered by the picker after 14:20Z. The ledger then classified the
remaining macOS-only names by cause.

### Windows

Sources: `task-13-windows.log`, ledger. Host: maho-win, rustc 1.100.0.

| Head | Step | Result | Classification |
|---|---|---|---|
| `4514b1bf9` | `cargo check`, `cli_build` | rc 0 | - |
| | `cargo test --lib` | 21 failed; passed count not recorded as a binary summary. The raw `STEP_END` line sums 7952 (a step sum, which over-counts nested child-runner lines on macOS), and the log's VERDICTS line says 7951 | all 21 fail at base `7dabf37ce`: PRE-EXISTING |
| | `cli_check_nodefault` | failed: disk full (os error 112) | HOST. Rerun at `df0b86c3d`: rc 0 |
| `df0b86c3d` | clippy | head 74 vs base 73 | the one head-only error, `secure_http.rs` type_complexity, was INTRODUCED and fixed in `ee7d56b41` |
| `ee7d56b41` | clippy | 72 errors, 5 in diff files | all 5 PRE-EXISTING at base. INTRODUCED = 0 |

Bun steps run on the unix host only, as todo 13 specifies. No Windows log yet names the Windows-only retire test
`predecessor_retirement_is_unsupported_and_not_advertised_off_unix` (F1-7).

### Reviews

- F2 (code quality): APPROVE at `c1d7e64dd`. The delta review over `c1d7e64dd...584ac94f6` is also APPROVE, confidence
  0.85 (`f2-review.md`).
- F1 (plan compliance, partial): REJECT on evidence only; the diff breaks no guardrail (`f1-compliance-partial.md`).
  F1-2 and F1-3 are now covered by amendments, F1-4 by a path correction and F1-6 by an annotation (section 4). F1-1
  (baseline receipts for `retained_recovery_tests` and `screen_cache` at base) is still open.

## 3. First Air measurement (todo 14, 2026.1213.90)

Sources: `task-14-before.txt`, `task-14-after.txt`, `task-14-air-raw2/`, `task-14-attempt1-dyld-failure.txt`.

### How the build got onto the Air
- The dev build 2026.1213.90 was built on Codemagic from `build/air-dev-20261213` at `19a1b2621` with
  `VITE_SWITCH_DEBUG=1`. It is ad-hoc signed (ledger decision 2026-12-13T16:02Z).
- Attempt 1 (16:09:41Z) aborted at launch. The bundle was ad-hoc signed with `--options runtime`, which turns on
  library validation. AMFI then refused to map the separately ad-hoc-signed FFmpeg dylibs ("different Team IDs"), and
  dyld failed on `@rpath/libavcodec.63.dylib`.
  - The dev daemon never started.
  - The 2026.1213.1 backup was restored and served 44 sessions through pid 43288.
- Attempt 2 was re-signed without the hardened runtime. It was installed at 16:14:27Z and passed the 60 s safety check.
  It was measured from 16:15:30Z to 16:25:31Z.
- The backup of 2026.1213.1 is at `~/ferryx-dev/Ferryx-2026.1213.1-backup.app` on the Air.

### Before and after
"Before" is the read-only baseline at 13:31Z (release 2026.1213.1). "After" is the last 20 windows with the dev GUI
2026.1213.90, which ran against the unchanged 2026.1213.1 daemon (see the HANDOVER_BUSY failure below).

| Measure (per 30 s window) | Threshold | Before | After | Verdict |
|---|---|---|---|---|
| `terminal_remote_status` emits | <= 50 in >= 18/20 | 2908..4914 (0/20) | 4234..5656 (0/20) | FAIL: no dev daemon |
| `cmd_terminal_remote_retry` | <= 2 in >= 18/20 | 18..24 | 0 in 19/20 (9 in the first window, then 0 after the pause at 12 attempts) | PASS (19/20) |
| `cmd_agent_acknowledge_outcome` | <= 2 in >= 18/20 | 0..2 | 0..2 (20/20) | PASS |
| `cmd_switch_debug_log*` invokes | <= 30 in >= 18/20 | 0..1 (release GUI, switch debug off) | 45..61 (0/20; 67 was window 2, outside the last 20) | FAIL: led to row 20 |
| `daemon.perf` lines (`shortcut + throttled >= whole`) | present | n/a | 0 lines | FAIL: no dev daemon |
| `app.perf.recovery` lines | present | 0 | 4 | PASS |
| `MACHINE_OFFLINE` in `daemon.log*` | report | 8307 | 8307 | delta 0 |
| Summed daemon CPU (`top`, 60 s samples) | report only (the < 20% target belongs to todo 15) | 82.1 (top 8, one sample) | 88.6..196.9, median about 140 | daemon fixes were not active |
| Daemon generations alive | report | 4 | 4 (same pids) | unchanged |

Notes:
- `app.perf.recovery`: in the third window, the sessions stuck at `lastState: "missing"` reached `paused: 1` at 12
  attempts. One session's acks were `sent=3 ok=3`.
- `MACHINE_OFFLINE`: the baseline summary counted only the current `daemon.log` and found 0. The after file counted
  `daemon.log*`, including rotated files, as 8307 before and after the window. No new refusals were logged during it.
- Daemon pids, unchanged throughout: 2026.1207.1 = 12551, 2026.1208.2 = 12810, 2026.1212.1 = 21987, 2026.1213.1 = 43288.
  A `2026.1213.90-f817de56` runtime directory was staged, but no process ran from it. No "Cooperatively drained" line
  appeared.
- RSS at the end of the window (`ps`, KB): 12551 = 638752, 12810 = 12448, 21987 = 1996992, 43288 = 1584896.

### The HANDOVER_BUSY failure
- 16:14:32Z: 2026.1213.1 accepted `RequestUpgrade` and bootstrapped candidate `2026.1213.90-f817de56`. The candidate
  received 44 listed sessions (39 restorable, 0 offered).
- 16:14:40Z: the predecessor refused `CommitHandover` with `HandoverRejected { reason: "HANDOVER_BUSY: in-flight requests
  did not finish within 5s" }`. The candidate logged "Unconfirmed commit aborted; exiting 0". 43288 kept the canonical
  socket and all 44 sessions.
- Root cause has two parts:
  1. 2026.1213.1's handover gate waits only 5 s for admitted in-flight requests on a 44-session host, and one of them
     outlived that window.
  2. The GUI treated an accepted `RequestUpgrade` as final (`client.rs` `admit_upgrade_attempt`, inferred from source),
     so nothing asked again during the 10-minute window.
- The evidence does not name the in-flight request that held the gate.
- Row 19 (`f6646230a`, `11ed035e0`, `bb6d04089`) fixes part 2: the candidate records `HANDOVER_BUSY` and the GUI
  retries after 10/30/60 s. Part 1 is in the shipped 2026.1213.1 and cannot be changed on the Air.

### Rows 19 and 20
- **Row 19** (dev generation never takes over): the code is merged (see section 1). Two items are still open: proof on
  the Air that a dev daemon takes over, and a named receipt for the retry tests at the current head. The F2 delta ruled
  the `is_spawn_gate_busy` prefix check a documented exception (follow-up 1).
- **Row 20** (switch-debug about 47 invokes per 30 s):
  - Cause: the dev GUI traced about 8.2 entries/s in clusters roughly every 0.6 s, and the 250 ms window flushed each
    cluster on its own.
  - Decision (ledger 2026-12-13T16:27Z): keep the `<= 30` bar and fix the cadence.
  - `9e325d56e` flushes at 1000 ms or 256 entries, with a cap of 1024. Unit tests at the observed cadences assert
    `<= 30` invokes per 30 s with lossless order.
  - Proof on the Air is pending.

## 4. Plan amendments and deviations (ledger)

| When (UTC) | Kind | Todo | Record |
|---|---|---|---|
| 2026-12-13T08:10 | deviation | all | Base is origin/main `7dabf37ce`, newer than the plan's `4f5554786`, which the plan allows. Workers use the full build-host picker, never subset rosters. Each lane gets its own worktree and branch, and the orchestrator merges. |
| 2026-12-13T10:13 | deviation | all | Owner: lanes write code only. Per-lane gates were replaced by one combined remote gate on the integration branch plus a per-lane adversarial diff review, then the todo 13 gate. |
| 2026-12-13T10:28 | plan-amendment | 9 | The 2 s whole-history throttle applies to passive polling only. Interactive read-after-write (prompt answer, codex picker) bypasses it. Reason: the throttle served a pre-keystroke screen to `wait_for_open_form`. |
| 2026-12-13T10:31 | plan-amendment | 6 | Keyless outcomes use a local fallback key (`state:outcome:episodeAtMs`) and are acknowledged once per distinct outcome without `expectedEpisode`. Transient-stopped keys are dropped so a later trigger retries. The LRU is refreshed on skip. |
| 2026-12-13T13:25 | deviation | 13, 14 | maho-mac was unusable (foreign claim, Zig 0.16, broken submodule URL). The macOS gate and the arm64 app build moved to Codemagic. |
| 2026-12-13T16:02 | decision | 14 | The owner did not answer the signing question in 30 min, so the dev build was installed ad-hoc signed. |
| 2026-12-13T16:27 | gate-result | 14 | Partial result. New rows 19 and 20. Row 20 keeps the `<= 30` bar. |
| 2026-12-13T23:42 | deviation | 13, 19, 20 | Owner restated: lanes are verified statically only, and one combined gate on the merged head covers rows 13/19/20/a03 plus the dev app rebuild. |
| 2026-12-14T03:38 | plan-amendment | 12 (F1-2) | `UNSUPPORTED` (Windows or an older daemon) hides the predecessor group instead of showing "Not available on this platform/version". List errors still show a status line. `GeneralSection.test.tsx:297-303` pins this. |
| 2026-12-14T03:38 | plan-amendment | 7 (F1-3) | Row 20 retuned batching to a 1000 ms flush, 256 entries per batch and a 1024 cap (was 250 ms / 32 / 64), because of the Air measurement. The `<= 30` bar is kept. |
| 2026-12-14T03:38 | evidence-path-correction | 11, 18 (F1-4) | Todo 11 coverage is in `task-12-tests.log`, todo 18 coverage in `task-3-tests.log` l.29. |
| 2026-12-14T03:38 | evidence-annotation | F1-6 | `rc=1 passed=0` on the `ui_test_*` steps is a step-parser misread. The raw vitest output (388/423/34 passed) is authoritative. |
| 2026-12-14T03:40 | final-verdict | F2 delta | APPROVE at `584ac94f6`, 0.85. |

## 5. Air re-measurement (todo 14, 2026.1213.91)

Sources: `task-14-after.txt`, `task-14-after-1213.90.txt` (the first run, section 3), `task-14-air-raw3/`
(`analysis.txt`, `handover.txt`, `sample-20190.txt`), `task-14-session-accounting.md`.

### Setup
- Build: 2026.1213.91 from `build/air-dev-20261214` at `a5e4c3975`, which includes rows 19 and 20. It is ad-hoc
  signed without the hardened runtime.
- Installed at 2026-12-14T08:47:42Z. GUI pid 25207 was alive 60 of 60 s. Measured from 08:52:08Z to 09:02:08Z.
- Starting state differs from section 3. The Air had restarted about 6 h earlier, and only one daemon was running:
  2026.1213.90-f817de56, pid 1094. It owned the socket with 48 sessions.

### Handover
- The successor 2026.1213.91 (pid 20190) was started with `--handover-from` the legacy socket of 1094, as a child of
  1094.
- 20190 was serving the canonical socket by 08:52:07Z, and from 09:02:08Z it was the only socket owner.
- The handover succeeded on the first attempt. No `handover-outcome-*.json` was found, and no `HANDOVER_BUSY` line
  appeared in the daemon.log tail.
- 1094 is still alive with 2 local sessions. `predecessor_retire` logs `code="PREDECESSOR_HAS_LOCAL_SESSIONS"`
  every 60 s.

### Before and after
"Before" is the first run (2026.1213.90 GUI against the unfixed 2026.1213.1 daemon, section 3). "After" is the last
20 windows of this run.

| Measure (per 30 s window) | Threshold | Before (1213.90 run) | After (1213.91) | Verdict |
|---|---|---|---|---|
| `terminal_remote_status` emits | <= 50 in >= 18/20 | 4234..5656 (0/20) | 0 in 20/20 | PASS |
| `cmd_terminal_remote_retry` and `cmd_agent_acknowledge_outcome` | <= 2 in >= 18/20 | 19/20 | 20/20 | PASS |
| `cmd_switch_debug_log*` invokes | <= 30 in >= 18/20 | 45..61 (0/20) | 0..0 over the last 20 windows (0..4 across all 28) | PASS |
| `daemon.perf` lines | present | 0 | 29 | PASS (`screen_whole=0`, so `shortcut + throttled >= whole` holds trivially) |
| `app.perf.recovery` lines | present | 4 | 2 | PASS |
| `MACHINE_OFFLINE` | delta | 0 | 0 new lines in the tail during the window | PASS |
| Summed daemon CPU (`top`, 60 s samples) | report (the < 20% target is todo 15) | 88.6..196.9 | 20190 at 14.1..19.0 plus 1094 at 1.7..2.8; summed per complete sample 16.1..21.8 (n=9; 1 of 9 at or above 20%) | see todo 15 |

Notes:
- From window 4 onward there were 0 `cmd_switch_debug_log*` calls while switch-debug traffic lines kept being written, so the call count alone does not evidence the row 20 batching cadence.
- The per-sample CPU table in `task-14-after.txt` sums only the runtime-dir daemon (1094, 1.7..2.8). The 20190 values
  come from `task-14-air-raw3/top.txt`, because 20190 runs from `/Applications`, not from a runtime dir.
- `sample-20190.txt` (5 s): physical footprint 291.9M.
- `daemon.perf` attribution, sample windows: `remote_event_status_suppressed` 3702..3910 per 30 s,
  `legacy_status_forwarded=0`, `legacy_attach_snapshot=0/0`, `legacy_attach_stream=0`, `screen_unchanged` 357..416,
  `screen_delta` 85..127, `screen_discontinuous` 225..249. Legacy-peer traffic is 0 because 20190 owns every remote
  session.
- `app.perf.recovery`: one session (`7931d37a`) stayed at `lastState: "missing"` and reached `paused: 1`. It was
  already missing in the 12-13 run.
- The `daemon.log*` total for `MACHINE_OFFLINE` fell from 8339 to 5487 because of log rotation, not because of fewer
  refusals.

### Session accounting: UNPROVEN
The data neither proves that no session was lost nor shows a session that the handover dropped.
- There is no pre-install id list. `pre.txt` recorded only a count (48), and the measurement script saved only
  `len()`. The only exact list is the after list (43 ids at 09:05Z).
- `/tmp/ferryx-501/handover-successor.log` and `pty-admission.log` are 0 bytes, and `daemon.log` has no
  `Transferred` or `Received session exports` lines for 08:47..09:03Z. So no per-id export or accept record exists.
- A concurrent `2026.1214.2-23f151cf` runtime dir was created at 08:43:48Z, before this install, and `pre.txt`
  already listed socket owners `1094 20190` at 08:47:40Z. The baseline of 48 may count a transient state.
- Counts: 48 before, 42 at 08:52, 43 at 09:02. The 2 sessions 1094 keeps are inside the 43, so the like-for-like gap
  is 5.
- What is known:
  - All 13 session ids that were active in `daemon.log` from 08:30 to 08:47:41Z are in the after list.
  - The other candidate ids are stale GUI records, ownership records with no log lines, or `7931d37a`, which was
    missing before.
  - `172bb370` was created about 6 min after the handover and ended 9 s later with keeper `RELEASE_PTY ...
    UNKNOWN_SESSION`.

## 6. Todo 15: retire withheld, idle measurement

Sources: `task-15-after.txt`, `task-15-raw/`.

- **Retire was not run.** The owner did not answer the retire question within 30 min. Also, 1094 (2026.1213.90)
  holds 2 live local tabs (`863d5ca0`, `e5413761`), which retire refuses with `PREDECESSOR_HAS_LOCAL_SESSIONS`. No
  retire request was sent and no tab was touched.

| Criterion | Threshold | Result | Verdict |
|---|---|---|---|
| Daemon generations alive | == 1 | 2: 20190 (2026.1213.91) and 1094 (2026.1213.90, 2 local sessions) | NOT MET (retire withheld) |
| Idle summed daemon CPU | < 20% in >= 8/10 | 10/10 below 20%, range 7.4..13.4 (20190 6.3..11.7, 1094 1.1..2.2) | PASS |
| Burst summed daemon CPU | < 80% in >= 10/12 | not run: `agents spawn --agent bash` was refused with `UNSUPPORTED` "no agent is named bash" (exit 4), and no existing pane was used | NOT RUN |
| Affected tabs reconnected | all | no retire, so no tab was affected; both 1094 tabs are still listed | N/A |

- Idle was sampled 09:38:49Z..09:47:50Z, using the second sample of `top -l 2 -s 5`.
- **Session diff.** Comparing 09:06:55Z (43 ids) with about 09:49Z (42 ids): none added, and `8c8f31e8` (owned by
  20190) was removed.
  - Its last `panel_latency` line was at 09:16:39Z.
  - At 09:18:30Z the keeper answered `RELEASE_PTY failed ... UNKNOWN_SESSION` and the pump ended. The poller saw the
    removal at 09:18:39Z.
  - This is the same pattern as `172bb370`. The cause is undetermined: a natural shell exit followed by a keeper
    reap, or a keeper-side drop.
- The retire-watch poller wrote 82 lines from 09:07:07Z. 1094 stayed alive throughout.

### 6.1 Follow-ups from the re-measurement and todo 15
1. Typed `HandoverRejected.code` field (section 7, item 1).
2. Find out why `handover-successor.log` (and `pty-admission.log`) stay empty, so that the next handover logs a
   per-id export and accept.
3. Keeper `RELEASE_PTY` `UNKNOWN_SESSION` for `172bb370` and `8c8f31e8`: decide whether the keeper reaped an
   exited shell or dropped a live PTY.
4. The measurement harness must save a pre-install session-id snapshot (`ferryx-cli session list --json`), not only a
   count.
5. macOS ad-hoc `--options runtime` turns on library validation and breaks FFmpeg dylib loading (section 7, item 2).
6. The build-host picker has no OS selector. The relay host at priority 100 is always chosen first, so win32 hosts
   are starved.
7. `cargo fmt --check` fails across the tree (section 7, item 7).
8. The burst measurement needs a plain-shell spawn path. `agents spawn` requires a registered agent name.

## 7. Follow-ups

1. **Typed `HandoverRejected.code`.** Row 19 detects busy refusals with `is_spawn_gate_busy(reason)`, a `starts_with`
   on the `HANDOVER_BUSY` constant, because the handover wire has no code field and the plan forbids changing it.
   - Add `code: Option<String>` with a serde default in a release that may extend the handover wire.
   - Send `Some(HANDOVER_BUSY)` from the gate refusal.
   - Keep the prefix fallback only for predecessors that predate the field.
   - Also add the missing candidate-side test: a busy refusal writes `HANDOVER_BUSY`, any other abort writes
     `HANDOVER_ABORTED`.
2. **`scripts/macos-daemon-helper.mjs` adds `--options runtime` to ad-hoc signing.**
   - `codesignArgs("-")` always adds `--options runtime`, which enables library validation.
   - An ad-hoc app signed that way cannot load separately ad-hoc-signed FFmpeg dylibs. That is the todo 14 attempt-1
     crash.
   - Fix: leave out the hardened runtime for identity `-`, or add `com.apple.security.cs.disable-library-validation`
     for ad-hoc QA builds. This was read from source and not run.
3. **`agent_control/events.rs` `mark_is_read` same-millisecond race.**
   `an_acknowledged_completion_is_seen_until_the_next_one` failed once on maho-mac and passed 84/0 three times on
   omarchy at `79680b6ba`. A read mark and a completion stamped in the same millisecond compare ambiguously. Use a
   sequence number or a strict ordering instead of wall-clock milliseconds.
4. **`paired_host/path_select.rs` future-origin test skew.**
   `a_stale_or_future_origin_is_never_turned_into_a_candidate` builds `observed_at` from `unix_now_ms()` at
   `now + PUBLISHED_ORIGIN_CLOCK_SKEW_MS + 1`, one millisecond past the limit. If the clock reads differently between
   building the fixture and checking it, the test fails (it did once on maho-mac). Widen the margin or inject the clock.
5. **Retire with two sessions on one remote target.**
   - `f274e0e6b` fixed the fixture: `RemoteSessionManager::restore` allows one session controller per target, so two
     retained sessions on the same target made the second restore fail.
   - Whether real retained sessions can share a target has not been checked. If they can, retire would report
     `RESTORE_FAILED` for the second one.
   - Check it, and either make restore per session or refuse it before signalling.
6. **Switch-debug margin.**
   - With a timer-bound 1000 ms flush, steady traffic produces up to about 30 invokes per 30 s, which is the bar itself
     with no headroom.
   - The unit tests assert `<= 30` at the observed cadences.
   - If the 2026.1213.91 window shows windows at 30-31, raise the window or flush only on size while idle, rather than
     lowering the bar.
7. **`cargo fmt --check` fails across the tree.** It fails at base `7dabf37ce`, and 871 files differ under rustfmt
   1.98. This branch's files cannot be checked for format until the toolchain and the tree agree. That needs a separate
   formatting commit or a pinned rustfmt.
8. **`scripts/build-remote.sh:430`.**
   - Flagged by the orchestrator. At `7dabf37ce` that line is `trap - EXIT INT TERM HUP`, directly after
     `release_claim`.
   - The evidence here does not pin a defect to that line. It does show that the local exit status of gate runs did
     not reflect the remote result:
     - `a03b`: the canonical clone's uncommitted copy of the script failed with a syntax error at line 529 after the
       remote gate had finished (`GATE_RC=1`), and exited `LOCAL_RC=2`.
     - `a03c`: the cloud box could not create its worktree and exited 2.
     - `a03d` attempt 1: the cloud box skipped the gate as unfit and exited 0.
   - Read the script before fixing anything.
9. **Daemon memory (the 1.7 GB question) is still open.** This plan did not investigate daemon memory, so the
   numbers below only show the change; they do not explain it.
   - Before the fixes (section 3, `ps` RSS at the end of the 2026.1213.90 window): 21987 (2026.1212.1) = 1996992 KB,
     43288 (2026.1213.1) = 1584896 KB.
   - After the fixes: 20190 (2026.1213.91) has a physical footprint of 291.9M, peak 374.4M
     (`task-14-air-raw3/sample-20190.txt`).
   - `task-15-before.txt` (09:06:55Z): 20190 = 314176 KB and 1094 (2026.1213.90) = 34304 KB. That file has no
     column header; the column is read as RSS because it matches the 34976 KB that `handover.txt` reports for 1094.
   - The comparison is not like for like. 20190 had been running about 24 minutes, the old daemons for one to two days,
     and the session counts differ. Whether RSS grows back with uptime, and what makes up the 1.5-2.0 GB on the old
     generations, remain open questions.
