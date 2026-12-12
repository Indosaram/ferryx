# Performance gate and the cpu-mem efficiency overhaul

This directory documents how Ferryx measures CPU, memory, threads and wakeups, and what the
cpu-mem efficiency overhaul (plan `cpu-mem-efficiency-overhaul-20261209`) changed. Other files
here describe individual mechanisms (`spawn-lock.md`).

## The harness: `scripts/perf/perf-gate.mjs`

```bash
bun scripts/perf/perf-gate.mjs <idle|busy|helper|gui> --out <dir> [flags]
```

| Scenario | What runs |
|---|---|
| `idle` | N daemon sessions, no output |
| `busy` | N daemon sessions; each session's child prints `--bytes-per-tick` bytes every second |
| `helper` | `ferryx-remote-helper daemon` with P PTYs and S DAG subscriptions over its socket |
| `gui` | the daemon plus the GUI binary restored onto a seeded `session_state.json` |

Common flags: `--sessions N` (20), `--minutes D` (10), `--bytes-per-tick B` (12288 for busy),
`--keeper on|off` (off; `on` is refused off macOS because the daemon's keeper launch is
macOS-only), `--daemon-bin` / `--keeper-bin` / `--helper-bin` / `--gui-bin`, `--bin-git-sha`,
`--compare <baseline.json>`, `--max-regress <pct>` (5), `--gates is|none`, `--sample-ms` (1000).
The script header is the full reference: samplers per platform, exit codes, the GUI frontend
caveat.

Every process runs in one private temp root. Per role the run records `cpuPctAvg`,
`cpuSecPerMiBOut` (busy/gui), `threadsMax`, `footprintMiBP50/Max` (macOS `phys_footprint`, Linux
smaps_rollup Pss, Windows private bytes), `wakeupsPerSec` (context switches) and `childForks`,
in `<out>/result.json` and `<out>/summary.md`. `childWatch.<role>.reapedChildCpuTicks` (Linux)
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
5. **Keeper-owned sessions** (macOS). With `fd-handoff-v1` the daemon takes a duplicate of the PTY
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
- **Remote helper** (`src-tauri/src/ferryx_scope/ssh/`). One event-loop thread serves every
  socket and PTY, with at most 4 worker threads. DAG subscriptions on one directory share a
  change-driven watcher. Idle helpers exit, and older helpers are upgraded in place (see that
  directory's `AGENTS.md`).

## Before / after

Every row gives its host and conditions. Numbers come from the lane reports of plan todos 18,
21, 22, 25 and the batch B2 landing gate (final-L18D, final-L21F, final-L22, final-L25,
final-LandB2), which are kept with the plan's evidence outside this repository. Rows from different hosts or build profiles are not
comparable with each other.

### Daemon, busy 50 sessions (Linux)

Release `ferryx-cli --no-default-features`, `perf-gate busy --sessions 50 --minutes 3`,
12288 B/tick, keeper off, host `bb0cbcf0d1d3` (Linux relay, 16 cores), 2 rounds per build.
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

Debug builds, `perf-gate busy --keeper on --sessions 50 --minutes 10`, host maho-mac (macOS
arm64). The baseline is the committed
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
release A/B on `bb0cbcf0d1d3`, merged head `4f2de69f8` vs main `4a1a7613d`, 2 rounds each: daemon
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
  change (5.03 -> 5.12% on nirvana-build, 5.68 -> 5.32% on omarchy).

### Reference-chat screen reads (Linux)

100 consecutive reads of a 120x40 pane with 334,920 B of retained history, through the in-process
`ReferenceScreenCache::read` path over a real `TerminalOutputHub`, process CPU from
`/proc/self/stat`, host `bb0cbcf0d1d3`, todo 25 head `0b7b15f0c`: **0.08 s** cached vs
**0.89 s** uncached (on `nirvana-build`: 0.13 s vs 1.28 s). It was not measured against a live
daemon over HTTP.
