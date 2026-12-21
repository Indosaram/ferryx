# Performance gate and the cpu-mem efficiency overhaul

This directory documents how Ferryx measures CPU, memory, threads and wakeups, and what the
cpu-mem efficiency overhaul (plan `cpu-mem-efficiency-overhaul-20261209`) changed. Other files
here describe individual mechanisms (`spawn-lock.md`).

## The harness: `scripts/perf/perf-gate.mjs`

```bash
bun scripts/perf/perf-gate.mjs <idle|busy|gui> --out <dir> [flags]
```

| Scenario | What runs |
|---|---|
| `idle` | N daemon sessions, no output |
| `busy` | N daemon sessions; each session's child prints `--bytes-per-tick` bytes every second |
| `gui` | the daemon plus the GUI binary restored onto a seeded `session_state.json` |

Common flags: `--sessions N` (20), `--minutes D` (10), `--bytes-per-tick B` (12288 for busy),
`--daemon-bin` / `--gui-bin`, `--bin-git-sha`,
`--compare <baseline.json>`, `--max-regress <pct>` (5), `--gates is|none`, `--sample-ms` (1000).
The script header is the full reference: samplers per platform, exit codes, the GUI frontend
caveat.

Every process runs in one private temp root. Per role the run records `cpuPctAvg`,
`cpuSecPerMiBOut` (busy/gui), `threadsMax`, `footprintMiBP50/Max`, `wakeupsPerSec` (context
switches) and `childForks`, in `<out>/result.json` and `<out>/summary.md`. The footprint is the
private memory the process holds in RAM: macOS `phys_footprint`, Linux smaps_rollup Pss, Windows
private working set (`PrivateWorkingSetSize`, Windows 10/11 22H2 with the September 2023 update
or later). `result.params.footprintSource` names it (`phys_footprint`, `pss`,
`privateWorkingSet`). Windows runs also record the commit charge (`PrivateMemorySize64`) as
`commitMiBP50/Max`, reported only: libghostty-vt returns scrollback pages there with
`DiscardVirtualMemory`, which frees the pages but keeps them committed, so the commit charge does
not move when memory is returned. Windows results recorded before `footprintSource` measured the
commit charge, and `--compare` refuses them as incomparable. `childWatch.<role>.reapedChildCpuTicks` (Linux)
is the CPU the role's exited children used; the per-role CPU numbers do not include it.

Exit codes: 0 pass, 1 regression or failed gate, 2 usage/guard/incomparable baseline, 3 a
measured process died, 4 unverified (a required metric or the output was not observed).
`--compare` refuses a baseline with another platform, scenario or workload. With `--gates is`
(the default with `--compare`) it also enforces the plan's success-criteria rows
(`evaluateIsGates`).

Builds and runs go to a remote host (`scripts/build-remote.sh <slug> -- <command>`); see the
root `AGENTS.md` for host selection. Tests: `bun test scripts/perf/perf-gate.test.mjs`,
`scripts/perf/perf-metrics.test.mjs`, `scripts/perf/child-watch.test.mjs`. The sampler parsers
are tested against the captured outputs in `scripts/perf/fixtures/`.

Baselines of the pre-overhaul build (`229fbc47a`, debug, 10 minutes, 50 busy / 20 idle sessions)
are committed in `.omo/evidence/cpu-mem-efficiency-overhaul-20261209/baseline/` for darwin,
linux and win32. They were recorded on the hosts named in each file's `params`, so compare
against them only with a run on the same host and build profile.

## Architecture after the overhaul

The output path, from the PTY to a viewer:

1. **PTY reader** (`src-tauri/src/terminal/pty_reader.rs`). On Unix, a session spawned inside the
   daemon's multi-thread runtime reads its master as a task on that runtime, next to the output
   pump it feeds. Elsewhere (current-thread runtimes, mostly tests) the reader runs on the shared
   `ferryx-pty-reactor` thread. Windows ConPTY keeps one blocking reader thread per session.
2. **Output hub** (`src-tauri/src/terminal/output_hub.rs`). Each published chunk gets a sequence
   number and goes into the session's recovery ring, a heap `RawLog` from
   `crates/ferryx-ptykeeper/src/rawlog.rs` with a 512 KiB payload budget (a cursor older than the
   ring gets a `ReplayGap`). The same chunk also goes to `RetainedHistory`, the separate,
   longer VT-unit history a full replay uses, and to the session's `ScreenMirror`. Subscribers
   receive the reader's own allocation as `Bytes`; only the ring keeps its own copy.
3. **One screen mirror per session** (`src-tauri/src/terminal/screen_mirror.rs`). The daemon's
   only libghostty instance per session feeds full attaches, `SubscribeGrid` frames
   (`gridFramesV1`), window titles (`src-tauri/src/daemon/session_metadata_events.rs`), the agent observer
   (`src-tauri/src/daemon/agent_observer.rs`) and the reference-chat screen cache
   (`src-tauri/src/remote/reference_chat/screen_cache.rs`).
4. **Attach streams** (`src-tauri/src/daemon/protocol.rs`). An `Attach` with `binaryOutput: true` that the
   daemon acknowledges in `AttachOk` switches the stream to binary frames: a 20-byte header
   (kind, flags, sequence, length), then the raw output bytes, so output skips JSON and base64.
   Without the acknowledgement the stream stays newline-delimited JSON.
5. **Keeper-owned sessions** (macOS, only sessions an earlier build left on the now-retired keeper,
   until `daemon::keeper_adopt` moves them into the daemon). With `fd-handoff-v1` the daemon takes a duplicate of the PTY
   master from `ferryx-ptykeeper` and reads it directly into the keeper's shared-memory `RawLog`,
   so output no longer crosses the keeper socket; see `crates/ferryx-ptykeeper/src/lib.rs`.

Other parts of the overhaul:
- **Foreground detection** (`src-tauri/src/terminal/foreground/`). The process listing is read in
  process (Linux `/proc`, macOS `sysctl(KERN_PROC_ALL)`, Windows
  `NtQuerySystemInformation`) instead of forking `ps` or `powershell.exe`.
- **Hub lazy start** (`src-tauri/src/hub_runtime.rs`). A hub the owner stopped stays parked: only
  `control.sock` is served, and its database, login PATH, checkpoint publisher and lease client
  start when `hub start` or a supervisor surface needs them. The lease driver sleeps until its
  next deadline instead of ticking every second.
- **Remote helper** (removed). The SSH remote helper no longer ships, so it has no perf scenario;
  the rows below that measured it are kept as history.

## Before / after

Every row gives its host and conditions. Numbers come from the lane reports of plan todos 18,
21, 22, 25 and the batch B2 landing gate (final-L18D, final-L21F, final-L22, final-L25,
final-LandB2), which are kept with the plan's evidence outside this repository. Rows from different hosts or build profiles are not
comparable with each other.

### Daemon, busy 50 sessions (Linux)

Release `ferryx-cli --no-default-features`, `perf-gate busy --sessions 50 --minutes 3`,
12288 B/tick, keeper off, on a 16-core `linux-x64` relay host, 2 rounds per build.
Each run streamed 111,681,000 B with 0 gaps.

| Build | daemon cpuSecPerMiBOut | reaped child CPU | daemon + children CPU/MiB |
|---|---|---|---|
| `229fbc47a` (todo-2 baseline) | 0.0663 / 0.0693 | 26.7 s / 25.5 s (`ps` forks: 85 / 83) | 0.3169 / 0.3089 |
| `f3ae0e837` (main before todo 18) | 0.2434 / 0.2437 | 0 | 0.2434 / 0.2437 |
| `d637fbaaa` (todo 18 head) | 0.1636 / 0.1645 | 0 | 0.1636 / 0.1645 |

- Todo 18 vs `f3ae0e837`: -32.7% (mean).
- Todo 18 vs the baseline, counting the baseline's `ps` children: -48.4% / -46.7%.
- Counting the daemon alone, the baseline looks better (+146.7% / +137.4%). A bisect on the same
  host put the whole jump in todo 4 (merge `045f4dca5`: 0.0796 before, 0.2105 after, flat
  afterwards). Todo 4 replaced the `ps` fork with an in-process listing, which moved CPU the gate
  never counted (reaped children) into the daemon. Compare daemon plus
  `childWatch.reapedChildCpuTicks` across that change.
- The in-process listing costs O(host processes), so this number moves with the host's process
  count: `f3ae0e837` measured 0.18 on the same host earlier the same day.

Batch B2 landing gate, same host and workload, main `6ef4acc12` vs `4a1a7613d` (todos 21, 22, 24,
25, 26), 2 rounds each:

| Build | cpuSecPerMiBOut | threadsMax | wakeups/s | footprint P50 / max MiB |
|---|---|---|---|---|
| `6ef4acc12` | 0.2498 / 0.2495 | 71 / 76 | 771.4 / 784.4 | 248.1 / 309.8, 250.7 / 312.4 |
| `4a1a7613d` | 0.2398 / 0.2420 | 19 / 25 | 516.5 / 560.7 | 253.5 / 308.3, 253.1 / 304.5 |

CPU/MiB fell by 3.5%, threads by about 70% and wakeups by about 30%. The footprint change
(+1.5% P50) is within noise.

### Keeper and daemon footprint, busy 50 sessions (macOS)

Debug builds, `perf-gate busy --keeper on --sessions 50 --minutes 10`, on a `darwin-arm64`
host. The baseline is the committed
`.omo/evidence/cpu-mem-efficiency-overhaul-20261209/baseline/darwin-busy-keeper-on.json` (`229fbc47a`); the head is
todo 21 (`d72906cfb` + `97ce15401`).

| Build | keeper P50 / max MiB | daemon P50 / max MiB | sum P50 / max MiB | keeper CPU % |
|---|---|---|---|---|
| `229fbc47a` | 103 / 134 | 656 / 1082 | 759 / 1216 | 13.2 |
| todo 21 | 130 / 150 | 496 / 722 | 626 / 872 | 0.055 |

- Daemon + keeper cpuSecPerMiBOut is 44.2% of the baseline: (0.000921 + 0.321994) / 0.729876.
- macOS `phys_footprint` charges the shared output ring to both processes, about 60 MB at the end
  of the run, so the sum overstates real memory by that much. Keeper-only memory is about 87 MB,
  below the baseline's 103.
- Idle, 20 sessions: keeper 4.48 -> 3.94 MiB P50, daemon 38 -> 31 MiB P50.

### Echo latency (Linux)

Release `ferryx-cli`, host `noveling-agent-box` (4 cores, load1 0.00-1.99), 30 paired rounds of
5000 samples (200 warmup), `8f25462b4` vs `70cee3257`, the todo 22 fix that runs the PTY reader
on the daemon runtime.

| Metric | median ratio fix / base | 95% CI |
|---|---|---|
| p99 echo | 0.832 (-17%) | [0.765, 0.902] |
| p50 echo | 0.915 | [0.912, 0.917] |

### Batch B3 (todos 18, 23, 27)

Landed on main in `bfc56016c` (merges `c162f44c1`, `3d469cc4e`, `1d1ed7206`). Busy 50 x 3 min
release A/B on the same `linux-x64` relay host, merged head `4f2de69f8` vs main `4a1a7613d`, 2 rounds each: daemon
cpuSecPerMiBOut 0.170 vs 0.249 (-31.7%), threadsMax 16-18 both, footprint p50 252.7 vs 252.4 MiB,
wakeups/s 544 vs 540.

- **Todo 18** (lane head `d637fbaaa`): the daemon advertises `binaryStreamV1` in its capability
  vector, and attach output reaches consumers as zero-copy `Bytes`. The foreground observer
  indexes each process listing once (by group, parent and tty), and on Linux it reads
  `/proc/<pid>/task/<pid>/stat` instead of `/proc/<pid>/stat`. The busy-50 rows above with
  `d637fbaaa` measure this. Codec bench: binary encode+decode is 34.7x faster than JSON at
  64 KiB. `DAEMON_PROTOCOL_VERSION` stays 6.
- **Todo 23** (`529bfb257`): the keeper server drops its 25 ms `OUTPUT_POLL` fallback and waits
  only on its output waker. Verbs older daemons call stay and answer from the `RawLog`. The
  daemon's unused live-tap client path is removed. The keeper budget charges each session the
  log it actually maps (`SESSION_RESERVATION_BYTES` = 4,194,368 B, 4 MiB + header) instead of
  8 MiB, and a unit test admits 100 sessions.
- **Todo 27** (`7b806b12d`): the GUI no longer runs agent screen detection (the 50 ms / 250 ms
  throttles and the 60 ms trailing timer are gone). The daemon sends a new `AgentScreen`
  stream frame computed from its screen mirror on each agent-observer reading, and older clients
  skip it. Measured: the daemon emitted the Blocked frame 317 ms after the screen changed
  (target < 500 ms). GUI CPU in `perf-gate gui --sessions 12 --minutes 5` showed no measurable
  change (5.03 -> 5.12% on one `linux-x64` host, 5.68 -> 5.32% on another).

### Reference-chat screen reads (Linux)

100 consecutive reads of a 120x40 pane with 334,920 B of retained history, through the in-process
`ReferenceScreenCache::read` path over a real `TerminalOutputHub`, process CPU from
`/proc/self/stat`, on the `linux-x64` relay host, todo 25 head `0b7b15f0c`: **0.08 s** cached vs
**0.89 s** uncached (on another `linux-x64` host: 0.13 s vs 1.28 s). It was not measured against a live
daemon over HTTP.

### Wave 2 (cpu-mem-optimization-wave2-20261220)

Wave 2 landed on the integration branch `perf/cpu-mem-wave2-20261220`:

- LZ4 compression of sealed `RetainedHistory` text records
  (`src-tauri/src/terminal/retained_history.rs`).
- One coalesced idle-compression driver per output hub for every session's screen mirror
  (`src-tauri/src/terminal/output_hub.rs`).
- Unchanged-marker backoff in the foreground observer (`src-tauri/src/daemon/server.rs`).
- Tier-2 hibernation of long-hidden local panes in the GUI
  (`src-tauri/src/native_terminal/surface_host.rs`).
- A lazy-split desktop frontend bundle.

All numbers come from the plan's task 15 `result.json` artifacts, which are kept with the plan's
evidence outside this repository.

Conditions:

- Platform `linux-x64`, `release` builds. Each scenario's before and after ran on one host; the
  daemon scenarios and the GUI scenario ran on two different hosts, so do not compare numbers
  across those two groups.
- Before: base `6636411093b0b8a48c4fa5967523d5c2921f7bdb`.
- After, daemon scenarios: Wave 2 head `302101e1dd9831cfd46e2f76158d77722aeaea90`.
- After, GUI scenario: `b286c0a95b9cdf62c98ff0c10caf53c5acb4e09f`, the `--no-ff` merge of
  `302101e1d` with an identical tree.
- Every after run used `--compare <before result.json> --gates wave2`.

**Daemon, busy:** 50 sessions, 3 minutes, 12288 B/tick, keeper off, `--settle-s 30`.

| Metric | before (`663641109`) | after (`302101e1d`) |
|---|---|---|
| footprintMiBP50 | 278.92 | 190.02 (68.13% of baseline, -31.87%) |
| footprintMiBMax | 348.98 | 237.13 |
| cpuPctAvg | 3.8333 | 3.5667 |
| cpuSecPerMiBOut | 0.061911 | 0.057604 |
| wakeupsPerSec | 753.772 | 731.544 |
| threadsMax | 9 | 9 |
| childForks | 0 | 0 |
| outBytes | 116865012 | 116865000 |
| verdict | pass (exit 0) | pass (exit 0) |

All three wave-2 busy gates passed: footprint P50 at most 75% of the baseline, and
`cpuSecPerMiBOut` and `wakeupsPerSec` not regressed.

**Daemon, idle:** 20 sessions, 3 minutes, keeper off, `--settle-s 30`.

| Metric | before (`663641109`) | after (`302101e1d`) |
|---|---|---|
| cpuPctAvg | 0.0111 | 0.0167 |
| footprintMiBP50 | 83.6 | 82.18 |
| footprintMiBMax | 83.62 | 82.21 |
| wakeupsPerSec | 3.794 | 3.839 |
| threadsMax | 8 | 8 |
| childForks | 0 | 0 |
| verdict | pass (exit 0) | pass (exit 0) |

All five wave-2 idle gates passed. The `cpuPctAvg` change is within the 0.02 regression floor.

**GUI:** 12 sessions, 3 minutes, `--settle-s 30`, under Xvfb with a Vulkan driver. Flags:
`--gui-cycle-tabs --gui-hibernate-delay-s 30 --gui-hidden-settle-s 45 --gui-shown-output-lines 500
--gui-show-check`. Twelve panes were restored, and 10 of them were shown and then hidden.

| Role | Metric | before (`663641109`) | after (`b286c0a95`) |
|---|---|---|---|
| - | hibernatedCount | `null` (not reported) | 11 |
| - | initialDesktopChunkBytes | 507885 | 365894 (-27.96%) |
| `webview` | processCount | 2 | 2 |
| `webview` | rssBytes | 551358464 | 545509376 |
| `webview` | footprintMiBP50 | 419.16 | 413.69 |
| `webview` | cpuPctAvg | 0.2389 | 0.2333 |
| `gui` | cpuPctAvg | 1.6722 | 1.6278 |
| `gui` | footprintMiBP50 | 219.5 | 223.35 |
| `gui` | wakeupsPerSec | 845.732 | 844.711 |
| `gui` | childForks | 0 | 0 |
| `daemon` | footprintMiBP50 | 102.32 | 105.21 |
| - | verdict | pass (exit 0) | pass (exit 0) |

`--gui-show-check` passed on both builds. After the window it showed tab `perf-tab-2` again, and
the pane search found each of its first and last shown lines exactly once: line `0000001` at
row 2 and line `0000500` at row 501. This took 87 ms before and 111 ms after. With 11 panes
hibernated, that pane came back whole. All three wave-2 GUI gates passed:

- `hibernatedCount > 0`.
- The `webview` role was measured.
- `initialDesktopChunkBytes` stayed at or below the baseline.

That workload left the hidden panes idle (`bytesPerTick` 0, 500 lines in 10 panes), so it could
not show what hibernation saves. The `gui` footprint was 219.5 -> 223.35 MiB, and the
wakeups were flat.

**GUI under hidden-tab load (Todo 17).** This run used 24 sessions for 3 minutes, with
`--settle-s 30`, under Xvfb with Vulkan lavapipe. Every hidden pane printed 5000 lines while it
was shown (`--gui-shown-output-lines 5000`). During the window, 4096 B/s went into each of the
22 hidden panes only (`--bytes-per-tick 4096 --gui-stream-hidden-only`). The other flags were
`--gui-cycle-tabs --gui-hibernate-delay-s 30 --gui-hidden-settle-s 45 --gui-show-check`. Both
sides ran on one host, and the after run used `--compare <before result.json> --gates wave2`.

| Role | Metric | before (`663641109`) | after (`57314aaee`) |
|---|---|---|---|
| - | hibernatedCount | `null` (not reported) | 23 |
| - | initialDesktopChunkBytes | 507885 | 365894 |
| `gui` | footprintMiBP50 | 237.17 | 225.24 (-5.03%) |
| `gui` | cpuPctAvg | 2.3833 | 1.5889 (-33.33%) |
| `gui` | wakeupsPerSec | 1068.728 | 843.25 (-21.10%) |
| `gui` | childForks | 0 | 0 |
| `webview` | processCount | 2 | 2 |
| `webview` | footprintMiBP50 | 442.91 | 446.77 |
| `webview` | cpuPctAvg | 1.9278 | 0.3611 |
| `daemon` | footprintMiBP50 | 192.08 | 147.71 |
| - | GUI terminal memory after the window | 24 live terminals, 12729480 B | 1 live, 401408 B; 23 hibernated holding 628707 B |
| - | verdict | pass (exit 0) | pass (exit 0) |

`--gui-show-check` passed on both builds. Line `0000001` was found once at row 2 and line
`0005000` once at row 5001.

The first run of this workload failed the show-check after hibernation, because Tier-2
hibernation then kept only the daemon's retained history (5000 lines). Hibernation now keeps
the dropped terminal's reconstruction bytes, LZ4-compressed, in the hibernated record. A cold
reattach rebuilds the pane from them and asks the daemon only for later output.

All five wave-2 GUI gates passed, including the two hidden-tab-load gates:

- `gui` footprintMiBP50 at most 97% of the baseline.
- `gui` cpuPctAvg or wakeupsPerSec at most 95% of the baseline.

**Linux verification after the `ReplayGap` resync fix (`29b7490a4` / `7772d4ee0`).** On a
`linux-x64` host, the cross-platform `ReplayGap` active-viewport resync fix (`29b7490a4`) and
its tree-identical merge (`7772d4ee0`) passed `cargo fmt --manifest-path src-tauri/Cargo.toml
--all -- --check` (exit 0), `cargo check --manifest-path src-tauri/Cargo.toml` (exit 0 on
`7772d4ee0`), and targeted `cargo test --manifest-path src-tauri/Cargo.toml --lib --
native_terminal::surface_host:: ipc::native_terminal::` (**255 passed, 0 failed, 0 ignored**,
exit 0 on both revisions, including all three new `ReplayGap` resync unit tests). Together with
the Linux `57314aaee` heavy hidden-tab-load GUI A/B above (5/5 wave-2 GUI gates pass) and the
macOS and Windows heavy GUI runs below, all three desktop platforms pass all five wave-2 GUI
gates.

**Cross-OS verification**, all on `b286c0a95b9cdf62c98ff0c10caf53c5acb4e09f`:

| Check | `linux-x64` | `darwin-arm64` | `win32-x64` |
|---|---|---|---|
| `cargo fmt --all -- --check` | 15/15 crates, exit 0 | - | - |
| `cargo check --no-default-features --bin ferryx-cli` | exit 0 | exit 0 | exit 0 |
| `--test terminal_throughput_regression` | 3/3 | 3/3 | 3/3 |
| Wave 2 `--lib` modules | 655/655 | 654/654 | 639/640 |
| `bun test scripts/perf/*.test.mjs` | 120/120 | 119/119, 1 skipped | 119/119, 1 skipped |

- The one Windows `--lib` failure is
  `native_terminal::platform::windows::pointer_tests::presented_terminal_yields_cross_thread_pointer_hit_testing_to_input`
  (`windows_pointer_tests.rs`, which Wave 2 does not touch). It needs an interactive desktop,
  and the run had none: it was in the non-interactive SSH Session 0.
- The skipped perf test is the Linux-only `/proc` WebView sampling test.

#### Wave 2 on macOS (`darwin-arm64`)

Plan task 18 repeated the Wave 2 before/after runs on one `darwin-arm64` host with `release`
builds. The raw `result.json` artifacts are kept with the plan's evidence outside this
repository.

- Before: base `6636411093b0b8a48c4fa5967523d5c2921f7bdb`.
- After: Wave 2 head `7ad49f8862da8313e64fd57b179132c7b63d0d29`, which also supplied the
  harness for both sides.
- The footprint is `phys_footprint`.
- The first after run of each scenario used `--compare <before result.json> --gates wave2`.

**Daemon, idle:** 20 sessions, 3 minutes, keeper off, `--settle-s 30`.

| Metric | before (`663641109`) | after (`7ad49f886`) |
|---|---|---|
| cpuPctAvg | 0.0167 | 0.0167 |
| footprintMiBP50 | 39 | 39 |
| footprintMiBMax | 39 | 39 |
| wakeupsPerSec | 3.899 | 3.787 |
| threadsMax | 9 | 9 |
| childForks | 0 | 0 |
| verdict | pass (exit 0) | pass (exit 0) |

All five wave-2 idle gates passed.

**Daemon, busy:** 50 sessions, 3 minutes, 12288 B/tick, keeper off, `--settle-s 30`.

| Metric | before (`663641109`) | after (`7ad49f886`) |
|---|---|---|
| footprintMiBP50 | 284 | 194 (68.31% of baseline, -31.69%) |
| footprintMiBMax | 386 | 259 |
| cpuPctAvg | 6.0666 | 6.2389 |
| cpuSecPerMiBOut | 0.102958 | 0.105876 |
| wakeupsPerSec | 1787.441 | 1793.771 |
| threadsMax | 10 | 10 |
| childForks | 0 | 0 |
| outBytes | 111215163 | 111219480 |
| verdict | pass (exit 0) | pass (exit 0) |

All three wave-2 busy gates passed.

**GUI:** 12 sessions, 3 minutes, `--settle-s 30`, with the same flags as the Linux GUI run:
`--gui-cycle-tabs --gui-hibernate-delay-s 30 --gui-hidden-settle-s 45 --gui-shown-output-lines 500
--gui-show-check`. There were three pairs. Pairs 1 and 2 ran before then after, and the after run
used `--compare`. Pair 3 ran after then before, with no `--compare`.

| Role | Metric | before 1 | after 1 | before 2 | after 2 | after 3 | before 3 |
|---|---|---|---|---|---|---|---|
| - | hibernatedCount | `null` | 11 | `null` | 11 | 11 | `null` |
| - | initialDesktopChunkBytes | 507885 | 365894 | 507885 | 365894 | 365894 | 507885 |
| `gui` | footprintMiBP50 | 98 | 104 | 100 | 104 | 103 | 98 |
| `gui` | cpuPctAvg | 4.3387 | 4.1722 | 4.411 | 4.2666 | 4.3222 | 4.1443 |
| `gui` | wakeupsPerSec | 1046.564 | 1057.039 | 1061.685 | 1052.989 | 1053.028 | 1048.19 |
| `daemon` | footprintMiBP50 | 49 | 48 | 49 | 46 | 48 | 47 |
| `daemon` | cpuPctAvg | 2.0278 | 1.9667 | 2.0167 | 2.0333 | 2.0555 | 1.95 |
| `webview` | platformUnsupported | `macos-xpc` | `macos-xpc` | `macos-xpc` | `macos-xpc` | `macos-xpc` | `macos-xpc` |
| - | exit | 0 | 1 | 0 | 0 | 0 | 0 |

- **Gates:** all three wave-2 GUI gates passed in both compared after runs. The gates are
  `hibernatedCount` 11, the `webview` role exempt as `macos-xpc`, and
  `initialDesktopChunkBytes` 365894 vs 507885 (-27.96%).
- **Show-check:** `--gui-show-check` passed in all six runs. Line `0000001` was found once at
  row 6, and line `0000500` once at row 505.
- **Pair 1 exit 1:** the generic 5% `--compare` flagged `gui` footprintMiBP50 98 -> 104
  (+6.12%) and footprintMiBMax. In pair 2 the same metric went 100 -> 104 (+4.0%), and the run
  exited 0.
- **`gui` footprint:** across the three pairs the role held 4 to 6 MiB more after.
  This workload leaves the hidden panes idle (`bytesPerTick` 0, 500 lines), so hibernation has
  little to release. The Linux run of the same workload moved 219.5 -> 223.35 MiB.

**`--lib` parity:** the full `cargo test --manifest-path src-tauri/Cargo.toml --lib` run on the
head gave 10360 passed, 12 failed and 25 ignored. The 12 failures were rerun with `--exact` on
base and head:

- 11 failed on both builds.
- `daemon::session_service::machine_tests::a_spawn_beside_a_routing_keeper_is_daemon_owned_and_survives_a_handover`
  passed on both.
- No test that passes on base fails on head, so Wave 2 has 0 regressions here.
- The 11 shared failures are environment failures, not Wave 2 changes. For example, the
  `daemon::keeper_adopt` tests find no built `ferryx-ptykeeper` binary, and
  `remote::api_catalog::tests::router_and_catalog_mount_the_same_routes` fails.

**GUI under hidden-tab load and ablations (Task 20).** Heavy hidden-tab-load runs on one
`darwin-arm64` host with `release` builds (`phys_footprint`) used the same 24-session, 3-minute
workload as Linux Todo 17 (`--settle-s 30 --gui-cycle-tabs --gui-shown-output-lines 5000
--gui-stream-hidden-only --bytes-per-tick 4096 --gui-hidden-settle-s 45 --gui-show-check`; 24
panes restored, 22 shown then hidden). Both `795a047ee` and the post-`ReplayGap`-fix head
`7772d4ee0` ran with `--gui-hibernate-delay-s 30` and were compared against the same-host
`663641109` baseline using `--compare <before result.json> --gates wave2`. A heavy ablation ran
`795a047ee` with `--gui-hibernate-delay-s 0`.

| Role | Metric | before (`663641109`) | after (`795a047ee`) | after (`7772d4ee0`) | after, no hibernation (`795a047ee`) |
|---|---|---|---|---|---|
| - | hibernatedCount | `null` | 23 | 23 | 0 |
| - | initialDesktopChunkBytes | 507885 | 365894 (-27.96%) | 365894 (-27.96%) | 365894 |
| `gui` | footprintMiBP50 | 117 | 98 (-16.24%) | 98 (-16.24%) | 103 (-11.97%) |
| `gui` | footprintMiBMax | 122 | 98 (-19.67%) | 98 (-19.67%) | 121 (-0.82%) |
| `gui` | cpuPctAvg | 3.7389 | 2.4444 (-34.62%) | 3.0222 (-19.17%) | 4.1611 (+11.29%) |
| `gui` | wakeupsPerSec | 1779.358 | 1095.559 (-38.43%) | 1086.689 (-38.93%) | 1795.704 (+0.92%) |
| `gui` | threadsMax | 29 | 32 | 31 | 28 |
| `gui` | childForks | 0 | 0 | 0 | 0 |
| `daemon` | footprintMiBP50 | 157 | 105 (-33.12%) | 105 (-33.12%) | 109 (-30.57%) |
| `daemon` | footprintMiBMax | 184 | 124 | 123 | 128 |
| `daemon` | cpuPctAvg | 3.2889 | 3.15 (-4.22%) | 3.4777 (+5.74%) | 3.6833 (+11.99%) |
| `daemon` | wakeupsPerSec | 1470.525 | 1451.788 | 1429.611 | 1500.022 |
| `webview` | platformUnsupported | `macos-xpc` | `macos-xpc` | `macos-xpc` | `macos-xpc` |
| - | outBytes (0 gaps) | 16489974 | 16489635 | 16488468 | 16488564 |
| - | GUI terminal memory after the window | 24 live, 21873816 B | 1 live, 409600 B; 23 hibernated, 631524 B | 1 live, 409600 B; 23 hibernated, 631524 B | 24 live, 21876635 B |
| - | Wave 2 GUI gates | - | 5/5 pass | 5/5 pass | 3/5 pass (1 unverified, 1 fail) |
| - | exit | 0 | 1 | 1 | 1 |

- **Gates and show-check:** both `795a047ee` and `7772d4ee0` passed all five wave-2 GUI gates.
  `--gui-show-check` passed in all four runs (`perf-tab-2`, line `0000001` once at row 6 and
  line `0005000` once at row 5005; elapsed 186 ms before, 203 ms on `795a047ee`, 191 ms on
  `7772d4ee0`, 222 ms without hibernation).
- **Why the compared heavy runs exited 1:** both exits came from generic 5% `--compare` noise
  outside the wave-2 gates (`795a047ee`: `gui.threadsMax` 29 -> 32, +10.34%; `7772d4ee0`:
  `daemon.cpuPctAvg` 3.2889 -> 3.4777, +5.74%, and `daemon.cpuSecPerMiBOut` 0.376445 ->
  0.398102, +5.75%).
- **Heavy and light no-hibernation ablations:** turning hibernation off under heavy load left
  `hibernatedCount` 0 (`unverified`) and failed the hidden-load CPU/wakeup gate (`gui`
  `cpuPctAvg` 4.1611%, `wakeupsPerSec` 1795.704/s), confirming that hibernation produces the
  CPU, wakeup and footprint reductions. A light no-hibernation run on `795a047ee` (12 sessions,
  3 minutes, `bytesPerTick` 0, 500 lines, `--gui-hibernate-delay-s 0`, exit 0, show-check rows 6
  and 505 in 92 ms) measured `gui.footprintMiBP50` 100 MiB (max 100 MiB), `gui.cpuPctAvg`
  2.2667, `gui.wakeupsPerSec` 1094.978 and `daemon.footprintMiBP50` 49 MiB. That sits at the
  Task 18 base level (98-100 MiB), showing that the +4 to +6 MiB light-load delta in Task 18
  came from macOS allocator high-water retention during hibernation/LZ4 capture when idle panes
  had almost no scrollback to free.
- **Task 20 checks and `--lib` parity:**
  - `795a047ee`: `cargo check --manifest-path src-tauri/Cargo.toml` exited 0; targeted
    `--lib -- native_terminal:: ipc::` passed **1501/1501** (2 ignored, exit 0); full `--lib`
    gave **10365 passed, 12 failed, 25 ignored**. Rerunning all 12 failures with `--exact` on
    both `663641109` and `795a047ee` gave the identical **9 failed, 3 passed** split on both
    builds (**0 Wave 2 regressions**).
  - `7772d4ee0`: `cargo check --manifest-path src-tauri/Cargo.toml` exited 0; targeted
    `--lib -- native_terminal::surface_host:: ipc::native_terminal::` passed **255/255** (0
    failed, 0 ignored, exit 0), including all three new `ReplayGap` resync unit tests.

#### Wave 2 on Windows (`win32-x64`)

Plan task 18 ran on one `win32-x64` host with `release` builds. The raw `result.json` artifacts
are kept with the plan's evidence outside this repository.

- Before: base `6636411093b0b8a48c4fa5967523d5c2921f7bdb`.
- After, idle: Wave 2 head `7ad49f8862da8313e64fd57b179132c7b63d0d29`, which also supplied the
  harness.
- After, busy and GUI: binaries from `c0a07743c7d3e7bb05e9c44e17dfa6d5a106d741`. That is the
  Wave 2 head plus the `SET_WORKTREES` fix below, with no Rust change. The harness was
  `7ccfabd6eefd3186cf74456ea8c3f8245f6234d0`, which changes only `scripts/perf` on top of
  `c0a07743c`. The repeat GUI runs record `7ccfabd6e` as their `gitSha`.
- The busy and GUI runs measure the private working set (`footprintSource:
  privateWorkingSet`). The idle runs predate that change, so both of their sides recorded the
  commit charge (`PrivateMemorySize64`).
- The GUI ran in the interactive console session. WebView2 cannot create a window from the
  non-interactive SSH session (Session 0).

**Daemon, idle:** 20 sessions, 3 minutes, keeper off, `--settle-s 30`. The footprint below is
the commit charge.

| Metric | before (`663641109`) | after (`7ad49f886`) |
|---|---|---|
| cpuPctAvg | 0.0349 | 0 |
| footprintMiBP50 | 84.58 | 83.63 |
| footprintMiBMax | 84.73 | 83.81 |
| wakeupsPerSec | 10.159 | 10.075 |
| threadsMax | 35 | 36 |
| childForks | 0 | 0 |
| verdict | pass (exit 0) | pass (exit 0) |

All five wave-2 idle gates passed.

**Daemon, busy:** 50 sessions, 3 minutes, 12288 B/tick, keeper off, `--settle-s 30`, in ABBA
order. Run "after 1" used `--compare <before 1> --gates wave2`. The last column is the head
build with `FERRYX_RETAINED_COMPRESSION=0`, compared with "before 2" under `--gates none`.

| Metric | before 1 (`663641109`) | after 1 (`c0a07743c`) | after 2 (`c0a07743c`) | before 2 (`663641109`) | after, compression off |
|---|---|---|---|---|---|
| footprintMiBP50 | 240.75 | 168.70 (70.07% of before 1, -29.93%) | 168.82 (-30.02% vs before 2) | 241.24 | 209.09 |
| footprintMiBMax | 276.89 | 207.01 | 204.29 | 275.11 | 257.07 |
| commitMiBP50 (reported only) | 294.22 | 264.37 | 265.53 | 295.67 | 312.02 |
| cpuPctAvg | 13.1364 | 13.2461 | 13.1409 | 13.9835 | 13.8937 |
| cpuSecPerMiBOut | 0.197739 | 0.199801 | 0.19878 | 0.211275 | 0.208139 |
| wakeupsPerSec | 7197.239 | 7134.002 | 7140.238 | 7100.022 | 7202.367 |
| threadsMax | 64 | 63 | 62 | 64 | 64 |
| childForks | 0 | 0 | 0 | 0 | 0 |
| outBytes | 123539278 | 123740100 | 123387151 | 123534388 | 123742361 |
| exit | 0 | 0 | 0 | 0 | 0 |

- All three wave-2 busy gates passed on "after 1".
- With compression off, the same head build held 209.09 MiB. LZ4 compression of retained history
  therefore accounts for about 40 MiB of the drop. The other Wave 2 changes account for the
  remaining 32 MiB.
- The commit charge falls much less than the private working set, because discarded scrollback
  pages stay committed.

**GUI:** 12 sessions, 3 minutes, `--settle-s 30`, with the Linux GUI flags
(`--gui-cycle-tabs --gui-hibernate-delay-s 30 --gui-hidden-settle-s 45 --gui-shown-output-lines
500 --gui-show-check`). "before 1" and "before 2" ran without `--compare`. "after 1" was
compared with "before 1"; "after 2" and "after, no hibernation" with "before 2"; and
"before 3" with "after 2". The "after, no hibernation" column is the head build with `--gui-hibernate-delay-s 0`.

| Role | Metric | before 1 | after 1 | before 2 | after 2 | after, no hibernation | before 3 |
|---|---|---|---|---|---|---|---|
| - | hibernatedCount | `null` | 11 | `null` | 11 | 0 | `null` |
| - | initialDesktopChunkBytes | 507891 | 365894 | 507891 | 365894 | 365894 | 507891 |
| `gui` | footprintMiBP50 | 85.48 | 78.74 (-7.88%) | 79.84 | 73.95 (-7.38%) | 80.25 | 80.02 |
| `gui` | cpuPctAvg | 2.6042 | 2.6128 | 2.5521 | 2.3871 | 2.2309 | 2.3524 |
| `gui` | wakeupsPerSec | 1965.717 | 1909.597 | 1875.542 | 1912.479 | 1852.451 | 2196.833 |
| `webview` | processCount | 6 | 6 | 6 | 6 | 6 | 6 |
| `webview` | footprintMiBP50 | 102.91 | 91.62 | 88.00 | 97.31 | 86.53 | 100.56 |
| `webview` | rssBytes | 417607680 | 419172352 | 419393536 | 417091584 | 419184640 | 418000896 |
| `webview` | cpuPctAvg | 0.3299 | 0.3906 | 0.2778 | 0.3299 | 0.4253 | 0.3993 |
| `daemon` | footprintMiBP50 | 13.95 | 12.01 | 9.89 | 11.23 | 11.94 | 11.87 |
| `daemon` | cpuPctAvg | 0.9462 | 1.441 | 1.4149 | 0.9809 | 2.0226 | 2.4392 |
| - | exit | 0 | 1 | 0 | 1 | 1 | 1 |

- **Gates:** all three wave-2 GUI gates passed in both after runs. The gates are
  `hibernatedCount` 11, the `webview` role measured (6 processes), and
  `initialDesktopChunkBytes` 365894 vs 507891.
- **Show-check:** `--gui-show-check` passed in all six runs. Line `0000001` was found once at
  row 4 on base and row 3 on head. Line `0000500` was found once at row 503 on base and row 502
  on head; the run without hibernation found them at rows 4 and 503.
- **`gui` footprint:** the role is lower with hibernation in both pairs. With hibernation off,
  the head build sits at the base level: 80.25 MiB, against 80.02 MiB on the base repeat.
- **`webview` footprint:** it ranges from 86.53 to 102.91 MiB across runs. It fell in pair 1 and
  rose in pair 2, so it shows no Wave 2 effect either way.
- **Why the compared runs exit 1:** the exits come from the generic 5% `--compare` on CPU values
  around 1 to 2% and on footprints around 10 MiB.
- **CPU noise between identical builds:** the three base runs gave daemon `cpuPctAvg` 0.9462,
  1.4149 and 2.4392, and `webview` `cpuPctAvg` 0.3299, 0.2778 and 0.3993. Base vs base
  ("before 3" against "before 2") moved daemon CPU by +72.4% and `webview` CPU by +43.7%.
  "before 3", compared against the head run "after 2", was flagged at +148.67% daemon CPU.
- **Without `--gui-cycle-tabs`:** a 12 x 1 min GUI run on `c0a07743c` exited 0 with
  `webview` `processCount` 6.

Fixes that the Windows runs surfaced, all on the integration branch:

- **`SET_WORKTREES` path spelling** (`ui/src/state/workspaceStore.ts`):
  - A Windows root that the backend registers comes back canonicalized with the `\\?\` prefix.
    A restored `session_state` names the same directory as `C:\...`.
  - `SET_WORKTREES` kept the sessions, but it left `activeWorktreePath` in the old spelling.
    Exact lookups then failed, the restored panes unmounted, and activating a tab mounted nothing.
  - The base UI without the fix exited 4 with `GUI_TAB_NOT_ATTACHED` on `perf-tab-0`. The GUI
    before runs therefore used the base binary with the base UI plus only this fix.
  - The active path, the parked layout keys and the unread rows now take the listing's spelling.
- **Private working set:** the Windows footprint is now `PrivateWorkingSetSize`.
  - The `DllImport` quotes in the PowerShell probe are escaped.
  - The GUI no longer inherits half of the QA environment.
- **Teardown pid reuse:**
  - An orphan keeps its dead parent's pid as its ppid, and Windows reuses pids. System processes
    could therefore look like descendants of a run root.
  - `taskkill /T` then killed one of them and crashed the host (`CRITICAL_PROCESS_DIED`).
  - `descendantsOf` now drops a row created before its parent. The teardown kills exactly the
    checked snapshot by pid and never uses `/T`.

**`--lib` parity:** the full `cargo test --manifest-path src-tauri/Cargo.toml --lib` run on the
head `7ad49f886` gave 9096 passed, 29 failed and 27 ignored. The 29 failures were rerun with
`--exact`:

- Base: 27 failed and 2 passed.
- Head: 26 failed and 3 passed.
- Every head failure also fails on base, so Wave 2 has 0 regressions here.
- On the fixed branch, the targeted `--lib` run gave 197 passed and 1 failed. The failure,
  `worktree::manager::retirement_tests::submodule_checkout_retires_and_restores_by_hand`, also
  fails on base.
- `bun test` of the perf scripts gave 122 passed and 1 skipped.
- `workspaceStore.test.tsx` passed 90/90, and `cargo fmt --all -- --check` was clean.

**GUI under hidden-tab load, `ReplayGap` active-viewport resync fix, and ablation (Task 20).**
Heavy hidden-tab-load runs on one `win32-x64` host in the interactive console session used
`release` builds (`footprintSource: privateWorkingSet`) with 12 sessions for 3 minutes
(`--settle-s 30 --gui-cycle-tabs --gui-shown-output-lines 5000 --gui-stream-hidden-only
--bytes-per-tick 4096 --gui-hidden-settle-s 45 --gui-show-check`; 12 panes restored, 10 shown
then hidden). As in Task 18, the `663641109` baseline used the base binary with only the
surgical `SET_WORKTREES` path-spelling fix (`ui/src/state/workspaceStore.ts`, +11/-3 lines) so
restored Windows panes attach cleanly.

- **Bug discovery (`795a047ee`):** the first heavy hidden-tab-load run on `795a047ee` with
  hibernation enabled (`hibernatedCount` 11) exited 4 with `GUI_SHOW_CHECK_FAILED`: line
  `0000001` matched once at row 4, while line `0005000` had 0 matches (`rows: []`). Both the
  `663641109` baseline and `795a047ee` without hibernation (`--gui-hibernate-delay-s 0`) passed
  `--gui-show-check` at rows 4 and 5003.
- **Root cause and fix (`29b7490a4`, merged tree-identically into `7772d4ee0`):** under 4096 B/s
  hidden-pane output on Windows ConPTY, cold reattach and hibernated search hit a same-epoch
  `ReplayGap` whose post-gap resync stream started with screen-clear/home sequences
  (`\x1b[2J\x1b[1;1H` / `\x1b[H`), overwriting the tail lines still sitting in the kept active
  viewport (including line `0005000`). Commit `29b7490a4` added
  `prepare_terminal_for_resync_replay` in `src-tauri/src/native_terminal/surface_host.rs` and
  updated `search_native_terminal_session` in `src-tauri/src/ipc/native_terminal.rs` so
  same-epoch gaps keep the hibernated seed and scroll every populated pre-gap active row into
  scrollback (after returning the VT parser to ground, closing synchronized output, resizing to
  replay dimensions, and resetting scroll margins/origin mode) before homing the cursor and
  replaying post-gap bytes. Three deterministic unit tests cover the fix:
  `hibernated_reattach_with_gap_preserves_active_rows_across_clear_and_seed` and
  `lagged_rebuild_with_screen_clear_preserves_active_viewport_rows` (Linux, macOS and Windows),
  plus `search_on_a_hibernated_pane_preserves_kept_scrollback_across_same_epoch_gap` (Unix
  socket harness on Linux and macOS).

Heavy hidden-tab-load A/B on `29b7490a4` (tree-identical to `7772d4ee0`), with both after runs
using `--compare <before result.json> --gates wave2`:

| Role | Metric | before (`663641109`) | after (`29b7490a4`) | after, no hibernation (`29b7490a4`) |
|---|---|---|---|---|
| - | hibernatedCount | `null` | 11 | 0 |
| - | initialDesktopChunkBytes | 507891 | 365894 (-27.96%) | 365894 |
| `gui` | footprintMiBP50 | 84.66 | 80.17 (-5.30%) | 86.52 (+2.20%) |
| `gui` | footprintMiBMax | 140.79 | 133.73 (-5.01%) | 141.68 (+0.63%) |
| `gui` | commitMiBP50 (reported only) | 512.54 | 415.15 (-19.00%) | 512.25 (-0.06%) |
| `gui` | cpuPctAvg | 2.7431 | 2.4826 (-9.50%) | 3.342 (+21.83%) |
| `gui` | wakeupsPerSec | 3704.957 | 2940.644 (-20.63%) | 4011.857 (+8.28%) |
| `gui` | childForks | 0 | 0 | 0 |
| `webview` | processCount | 6 | 6 | 6 |
| `webview` | footprintMiBP50 | 173.75 | 148.06 (-14.79%) | 174.63 (+0.51%) |
| `webview` | rssBytes | 487477248 | 487456768 | 482099200 |
| `webview` | cpuPctAvg | 1.0417 | 0.3819 (-63.34%) | 1.9444 (+86.66%) |
| `daemon` | footprintMiBP50 | 57.78 | 40.80 (-29.39%) | 42.70 (-26.10%) |
| `daemon` | commitMiBP50 (reported only) | 94.91 | 88.94 | 91.26 |
| `daemon` | cpuPctAvg | 1.9705 | 3.8194 | 3.8542 |
| `daemon` | wakeupsPerSec | 1442.761 | 1395.672 | 1417.302 |
| - | outBytes (0 gaps) | 8354314 | 8356756 | 8355579 |
| - | GUI terminal memory after the window | 12 live, 6279972 B | 1 live, 401408 B; 11 hibernated, 287786 B | 12 live, 6279574 B |
| - | Wave 2 GUI gates | - | 5/5 pass | 2/5 pass (1 unverified, 2 fail) |
| - | exit | 0 | 1 | 1 |

- **Gates and show-check:** `29b7490a4` passed all **5/5** wave-2 GUI gates. `--gui-show-check`
  passed in all three runs (`perf-tab-2`, line `0000001` once at row 4 and line `0005000` once
  at row 5003; elapsed 306 ms before, 190 ms after, 288 ms without hibernation).
- **Ablation (`--gui-hibernate-delay-s 0`):** turning hibernation off reverted `gui` footprint
  (86.52 MiB), commit charge (512.25 MiB), CPU (3.342%), wakeups (4011.857/s), and `webview`
  footprint/CPU (174.63 MiB / 1.9444%), failing both hidden-tab-load gates and confirming that
  hibernation drives the Windows GUI and WebView savings.
- **Why the compared after run exited 1:** the exit came only from generic 5% `--compare` on
  `daemon.cpuPctAvg` (1.9705 -> 3.8194, +93.83%) and `daemon.cpuSecPerMiBOut` (0.445179 ->
  0.862651, +93.78%), matching the Windows host daemon CPU variance documented in Task 18 (the
  no-hibernation run likewise measured 3.8542%).
- **Task 20 checks and `--lib` parity:**
  - `795a047ee`: `cargo check --manifest-path src-tauri/Cargo.toml` exited 0; full `--lib` gave
    **9101 passed, 27 failed, 27 ignored**. Rerunning all 27 failures with `--exact` on both
    `663641109` and `795a047ee` gave the identical **26 failed, 1 passed** result on both builds
    (**0 head-only failures**, 0 Wave 2 regressions). Targeted `--lib -- native_terminal:: ipc::`
    gave 1377 passed and 5 failed, all 5 among those shared pre-existing Session-0 / SSH / RD
    environment failures.
  - `29b7490a4` (tree-identical to `7772d4ee0`): `cargo check --manifest-path src-tauri/Cargo.toml`
    exited 0; targeted `--lib -- native_terminal::surface_host:: ipc::native_terminal::` passed
    **247/247** (0 failed, 0 ignored, exit 0), including both cross-platform `ReplayGap` resync
    unit tests.

#### The `--gates wave2` profile and GUI sampling

- `--gates wave2` replaces the `is` success-criteria rows with `evaluateWave2Gates`
  (`scripts/perf/perf-metrics.mjs`). Its minimum runs (`WAVE2_GATE_ROWS`) are idle 20 x 3 min,
  busy 50 x 3 min and gui 12 x 3 min. A run smaller than its row is `unverified`, and idle and
  busy need `--compare`.
- **busy:** daemon `footprintMiBP50` at most 75% of the baseline (`WAVE2_FOOTPRINT_LIMIT`), with
  `cpuSecPerMiBOut` and `wakeupsPerSec` not regressed.
- **idle:** nothing regressed.
- **gui:**
  - `hibernatedCount > 0`.
  - The `webview` role is measured. macOS is exempt as `macos-xpc`.
  - `initialDesktopChunkBytes` is at or below the baseline.
  - Under hidden-tab load with `--compare`, `gui` footprintMiBP50 must be at most 97% of the
    baseline (`WAVE2_GUI_FOOTPRINT_LOAD_LIMIT`). In addition, `gui` cpuPctAvg or wakeupsPerSec
    must be at most 95% (`WAVE2_GUI_HIDDEN_LOAD_LIMIT`).
    - Hidden-tab load means `--gui-cycle-tabs` with `--bytes-per-tick > 0` or with
      `--gui-shown-output-lines >= 2000`.
    - Both rows are skipped without that load or without a baseline.
    - The baseline must carry the same `guiShownOutputLines` and `guiStreamHiddenOnly`.
    - The footprint bar is 3% because hibernation can release only the hidden panes'
      terminals: 12.7 MB, about 5% of the GUI, in the run above. Same-host footprint noise
      stayed below 2%.
  - A run with no hibernated panes or no WebView measurement off macOS exits 4 (unverified),
    never 0.
- **`webview` role:** the GUI's WebView helpers, summed. Only descendants of the GUI process are
  counted:
  - Linux: `WebKitWebProcess` / `WebKitNetworkProcess` from `/proc`, with Pss and Rss.
  - Windows: `msedgewebview2.exe`, with private working set and working set.
  - macOS: WKWebView helpers are XPC services that cannot be attributed to one GUI, so the role
    reports `platformUnsupported: "macos-xpc"`.
  - The `gui` role is the Tauri host process alone.
- **`--gui-show-check`:** needs a `local-split-qa` GUI and `--gui-shown-output-lines`. After the
  window it shows tab 2 again, and the pane search must find that pane's first and last shown
  lines once each.
- **`hibernatedCount`:** taken from the GUI's QA receipt. It is `null` when the GUI does not
  report one.
- **`--gui-hibernate-delay-s S`:** sets `FERRYX_HIDDEN_HIBERNATE_DELAY_SECS` for the GUI child
  only. With `--gui-cycle-tabs`, the hidden settle must be at least `S + 15` s.

#### Rollback toggles

Each toggle is an environment variable read by the process named below. Nothing persists, so
unsetting the variable restores the default.

| Variable | Read by | Default | Rollback value | Scope |
|---|---|---|---|---|
| `FERRYX_RETAINED_COMPRESSION` | the process that owns the output hub (the daemon), once per process | compression on | `0` or `false` (case-insensitive) | Every new `RetainedHistory` stores its text records raw, with no LZ4. Any other value, or none, leaves compression on. |
| `FERRYX_FOREGROUND_UNCHANGED_MARKER_SECS` | daemon, when the foreground observer starts | 15 s | `2` | The least time between two listings for a Unix pane that keeps streaming with an unchanged foreground group. Accepts positive whole seconds, capped at 3600. Anything else logs a warning and keeps 15 s. `2` matches `FOREGROUND_LISTING_INTERVAL`, the cadence every other pane keeps. |
| `FERRYX_HIDDEN_HIBERNATE_DELAY_SECS` | GUI, at surface-host start | 120 s | `0` | How long a hidden local pane stays warm before Tier-2 hibernation. `0` turns off both delay-based and warm-cap hibernation. An empty or unparsable value keeps 120 s. |
| `FERRYX_HIDDEN_WARM_CAP` | GUI, at surface-host start | 6 | a value larger than the number of hidden panes | The number of eligible hidden local panes kept warm. Beyond it, the panes hidden longest hibernate without waiting for the delay. An empty or unparsable value keeps 6. To turn hibernation off entirely, use `FERRYX_HIDDEN_HIBERNATE_DELAY_SECS=0`. |
