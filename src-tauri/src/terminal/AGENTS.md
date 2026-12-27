# src-tauri/src/terminal

<!-- Domain: PTY sessions, output hub, retained history, daemon screen mirror, foreground detection -->

## OVERVIEW
Everything between a PTY master and the daemon's subscribers: spawning and adopting sessions,
reading output, sequencing it, keeping what a reattach or a restarted GUI needs, and the one
daemon-side parse of each session's screen.

## WHERE TO LOOK
The local core (every file named below except `service.rs`) lives in `crates/ferryx-terminal/src/`;
this module re-exports it and keeps the service, the paired and remote adapters and the agent
startup policy. The core reaches the daemon only through `SpawnWorktrees`,
`AgentIntegrationSetting`, `GridFrameSink`, `ProgramStatusPublisher`, the Windows pane adopter and
the QA hooks, all connected here.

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
- **Fan-out**. Subscribers receive the reader's own allocation as `Bytes` (no per-subscriber copy)
  over one broadcast per session (64 chunks deep; `Lagged` is recovered through `ReplayGap`).
- **ScreenMirror** (`screen_mirror.rs`). The only daemon-side libghostty instance per session. Full
  attaches ship its screen, and `SubscribeGrid` frames, the title signal (`screen_title`, titles
  capped at 1024 bytes), the agent observer (`visible_screen_text`) and the reference-chat screen
  cache all read it. Its scrollback is compressed once the session goes quiet. Never build a
  second private parser for a session in the daemon.

## FOREGROUND DETECTION
- The process listing is read in process: Linux `/proc`, macOS one `sysctl(KERN_PROC_ALL)`,
  Windows one `NtQuerySystemInformation(SystemProcessInformation)`. No `ps` or `powershell.exe`
  fork, so this CPU now shows up in the daemon's own numbers, where it used to be in reaped
  children (see `docs/perf/README.md`).
- A busy pane asks for a listing at most once per `FOREGROUND_LISTING_INTERVAL` (2 s,
  `src-tauri/src/daemon/server.rs`). Sampling frequency is not a state timeout: only positive process evidence
  changes state.

## COMMANDS
```bash
cargo test --manifest-path src-tauri/Cargo.toml --lib terminal::
cargo test --manifest-path src-tauri/Cargo.toml --test integration terminal_throughput_regression::
```
