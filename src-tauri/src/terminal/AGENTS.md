# src-tauri/src/terminal

<!-- Domain: PTY sessions, output hub, retained history, daemon screen mirror, foreground detection -->

## OVERVIEW
Everything between a PTY master and the daemon's subscribers: spawning and adopting sessions,
reading output, sequencing it, keeping what a reattach or a restarted GUI needs, and the one
daemon-side parse of each session's screen.

## WHERE TO LOOK
| Task | Location | Notes |
|---|---|---|
| Session lifecycle, spawn/adopt, handover export | `session.rs`, `pty.rs`, `service.rs` | `PtySession` documents the reader contract |
| PTY reader loop and where it runs | `pty_reader.rs` | Daemon runtime task, shared reactor thread, or (Windows) one thread per session |
| Sequencing, recovery ring, fan-out | `output_hub.rs` | `TerminalOutputHub`, `BoundedBuffer` over a heap `RawLog` |
| Long history for full replays | `retained_history.rs` | `RetainedHistory`: whole VT units, text and image budgets |
| Daemon-wide retained-history budget | `scrollback_budget.rs` | Admission and per-session ceilings, eviction order |
| The daemon's screen per session | `screen_mirror.rs` | Headless VT fed with every published chunk |
| Foreground process / agent detection | `foreground.rs`, `foreground/{linux,macos,windows}.rs` | In-process process listing, no `ps` fork |

## OUTPUT PATH
- **Reader** (`pty_reader.rs`). Unix: a session spawned inside the daemon's multi-thread runtime
  reads its non-blocking master as a task on that runtime, so the reader and the output pump
  share workers. Outside one (a current-thread runtime, mostly tests) it uses the process-wide
  `ferryx-pty-reactor` thread, because a current-thread runtime cannot run the reader while its
  only thread waits in `await_reader_parked`. If neither can take it, a dedicated thread runs the
  same loop. Windows ConPTY output is a pipe with no readiness API, so each session keeps one
  blocking reader thread. Every driver keeps the `PtySession` contract (pause before read, drain
  on stop, `reader_finished` exactly once). A handover export waits for that reader to park and
  for its pump to publish, so async code exports with `export_session_off_runtime` (blocking
  pool), never `export_session` on a worker the reader may need.
- **Recovery ring** (`output_hub.rs`, `BoundedBuffer`). Each published chunk becomes one record in a
  per-session heap `RawLog` (`crates/ferryx-ptykeeper/src/rawlog.rs`), the same record format a
  session adopted from the retired keeper shares over memory. The payload budget is 512 KiB
  (`DEFAULT_BUFFER_CAPACITY`); the oldest records are evicted past it, and a cursor older than the
  ring gets a `ReplayGap`. The ring serves incremental (`after_sequence`) replay and machine
  transport accounting.
- **RetainedHistory is separate** (`retained_history.rs`). It keeps the longer, protocol-safe history
  a restarted GUI replays from scratch, split into whole VT units with separate text (512 KiB,
  5,000 lines) and image (16x text) budgets, under the daemon-wide `scrollback_budget.rs` ceiling.
  Do not try to serve full replay from the ring or delta replay from retained history.
- **Retained text is LZ4-compressed** (`lz4_flex`). A text record is compressed once it is sealed:
  either its block fills, or `seal()` closes it at an addressable boundary. A block is full at
  `text_block_bytes` (2-32 KiB on budgets of 8 KiB or more) or at 1/64 of the line cap.
  Records shorter than 512 B (`MIN_COMPRESS_RECORD_BYTES`) stay raw, and so does any record that
  would not shrink. Eviction drops whole front records until three caps all hold:
  - Resident (compressed) bytes against the text budget.
  - Retained lines against the line cap.
  - Raw bytes against `UNCOMPRESSED_TEXT_RATIO` (4) times the budget, so a compressible flood
    cannot make a replay or handover export materialize an unbounded buffer.

  Evicted records reach the prelude recorder decompressed. Readers (`records()`, `RetainedPiece::bytes()`)
  return `Cow<[u8]>`: raw records are borrowed and compressed ones are decoded on read.
  `FERRYX_RETAINED_COMPRESSION=0` (or `false`), read once per process, keeps every record raw
  for rollback and A/B runs. Tests that pin raw byte budgets use `with_compression(.., false)`.
- **Fan-out**. Subscribers receive the reader's own allocation as `Bytes` (no per-subscriber copy)
  over one broadcast per session (64 chunks deep; `Lagged` is recovered through `ReplayGap`).
- **ScreenMirror** (`screen_mirror.rs`). The only daemon-side libghostty instance per session. Full
  attaches ship its screen, and `SubscribeGrid` frames, the title signal (`screen_title`, titles
  capped at 1024 bytes), the agent observer (`visible_screen_text`) and the reference-chat screen
  cache all read it. Never build a second private parser for a session in the daemon.
- **Screen-mirror compression driver** (`output_hub.rs`). A mirror's scrollback is compressed
  once the session goes quiet, but mirrors only arm deadlines. One task per hub,
  `drive_hub_screen_compression`, runs them:
  - It sleeps until the earliest due mirror plus `SCREEN_MIRROR_COALESCING_SLACK` (250 ms).
  - Each wakeup runs up to `SCREEN_MIRROR_COMPRESSION_STEPS_PER_WAKEUP` (64) steps on every due
    mirror.
  - It parks when nothing is scheduled, and holds the session map weakly.
  - It follows the `scrollback_compression` terminal preference, not
    `FERRYX_RETAINED_COMPRESSION`.

  A burst of sessions arming at once costs one wakeup. The output path itself never compresses.

## FOREGROUND DETECTION
- The process listing is read in process: Linux `/proc`, macOS one `sysctl(KERN_PROC_ALL)`,
  Windows one `NtQuerySystemInformation(SystemProcessInformation)`. No `ps` or `powershell.exe`
  fork, so this CPU now shows up in the daemon's own numbers, where it used to be in reaped
  children (see `docs/perf/README.md`).
- A busy pane asks for a listing at most once per `FOREGROUND_LISTING_INTERVAL` (2 s,
  `src-tauri/src/daemon/server.rs`). Sampling frequency is not a state timeout: only positive process evidence
  changes state.
- **Unchanged-marker backoff (Unix).** The foreground observer lives in
  `src-tauri/src/daemon/server.rs`, not in this directory. Each pane has a cheap marker: its
  foreground process group (`tcgetpgrp`). A pane that keeps streaming with the marker the last
  listing saw waits `FOREGROUND_UNCHANGED_MARKER_INTERVAL` (15 s) between listings instead of
  2 s. `FERRYX_FOREGROUND_UNCHANGED_MARKER_SECS` takes positive whole seconds, up to 3600;
  anything else keeps 15 s.
  - The marker is still re-read every `FOREGROUND_POLL` (250 ms), so a changed marker is listed
    at once.
  - Touches from such a pane wake no observer pass of their own.
  - A pane that falls quiet goes back to the 2 s listing.
- **Safety listing.** The 30 s listing (`FOREGROUND_SAFETY_REFRESH`) runs only within 60 s
  (`FOREGROUND_SAFETY_WINDOW`) of a marker change, so an idle daemon lists nothing. Past that
  window, an active pane is still listed at the unchanged-marker interval. That listing catches
  an `exec` or an OSC 7501 reporter exiting inside an unchanged group.
- **ConPTY.** Windows has no marker, so a missing marker never counts as unchanged. ConPTY panes
  keep the 2 s activity-driven listings however long they stream. Tests pin all three behaviours.

## COMMANDS
```bash
cargo test --manifest-path src-tauri/Cargo.toml --lib terminal::
cargo test --manifest-path src-tauri/Cargo.toml --test terminal_throughput_regression
```
