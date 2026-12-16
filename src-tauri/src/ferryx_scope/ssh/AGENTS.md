# ferryx_scope/ssh (remote helper)

## OVERVIEW
The remote helper (`ferryx-remote-helper`, built from this directory by `remote-helper/`) owns PTYs
on an SSH host. One daemon per `(host, runtime root)` serves `<versions>/<HELPER_VERSION>/<name>`
over `helper.sock` (Unix) or loopback TCP (Windows), published in `endpoint.json` with a token.

## EVENT LOOP (`reactor.rs`)
- One thread owns every socket the helper serves (the IPC listener, each bridge connection, the
  agent-state listener and its report connections) and, on Unix, every PTY master. Blocking work
  (spawn, git, file I/O) runs on a pool of at most `WORKERS` (4) threads, started on demand.
- A long poll (`pty.read` / `dag.next` with `waitMs`, a `pty.write` the child is not reading) is
  parked in the loop, not held on a thread. Every off-thread state change (worker, DAG watcher,
  ConPTY reader) wakes the poller after the change, and parked requests are re-checked every turn.
- Requests on one connection or mux channel are answered strictly in order; the bridge relies on
  it. Ending a connection never ends a PTY: sessions belong to the runtime.
- A PTY gets at most 16 reads per readiness event, so one chatty pane cannot starve the others.
- One desktop daemon keeps one SSH connection per host; `bridge --mux` (`process/mux.rs`) carries
  every pane, DAG watcher and control RPC over it as separate channels.
- DAG subscriptions on one journal directory share one watcher (`dag_stream.rs`) that sleeps on
  filesystem notifications (polling once a second only where they are unavailable), with a full
  content-hash sweep every 5 minutes.

## RETIRE VS TRANSFER
- **Drain** (`hygiene::drain`, driven by the desktop over SSH once a host is reached through its
  daemon): a helper whose `pty.list` is empty gets its own `retire` (Unix: a Perl client on its
  socket, since `bridge` does not forward `retire`; Windows: its loopback endpoint), so a session
  that slips in after the check survives; only a helper older than `retire` (or a host without
  Perl) gets SIGTERM, after another empty `pty.list`. Its `r/<tag>/<digest>` roots and unused
  `versions/<tag>` trees are then removed, never through a symlink or reparse point. Any session, or
  a `pty.list` that errors or times out, keeps the helper and its root untouched. The standalone
  helper build leaves the module out (`cfg(ferryx_remote_helper)`, set by `remote-helper/build.rs`).
- `retire` transfers nothing: the old helper keeps its sessions until they end, and new sessions
  go to the new helper. It is the only path on Windows.
- `upgrade` transfers everything to the new binary in the same PID (PTYs, listeners, client
  connections, state), as the migration contract below describes. `retire` never kills a PTY;
  `upgrade` keeps every PTY unless both the new image and the fallback re-exec fail (see below).

## HELPER LIFECYCLE
- **Idle exit**: a daemon with no live PTY and no open connection exits after `IDLE_EXIT_AFTER`
  (600 s); `FERRYX_HELPER_IDLE_EXIT_SECS` overrides it (`0` = never). It unpublishes
  `endpoint.json`/`helper.sock` for every root it holds before exiting.
- **`retire` op** (all platforms): refuses new `pty.spawn` with `REMOTE_RETIRED`, keeps serving
  existing sessions, and exits once the last one ends. Never kills a PTY.
- **`upgrade{binary, root?, waitMs?}` op** (Unix only; Windows answers `UNSUPPORTED`): re-executes
  the same PID as `binary` with `daemon --root <root> --host-id <host> --resume-state <file>`.

## MIGRATION CONTRACT (in-place upgrade)
- The GUI starts the bundled helper with `start ... --upgrade-older` (`ssh/helper_setup.rs`). A
  `start` that finds live helpers of an older CalVer for the same host under sibling version dirs
  sends each `upgrade` (Unix) or `retire` (Windows) instead of leaving them running.
- Before exec, the old helper runs `binary --resume-state-format` and requires exactly
  `STATE_FORMAT` (`upgrade.rs`). A binary that cannot resume this format is refused with
  `UPGRADE_FAILED` and nothing changes. **Bump `STATE_FORMAT` whenever `ResumeState` changes
  incompatibly**; a new binary must keep accepting every format it advertises.
- While the upgrade waits, requests keep being dispatched and answered; the upgrade waits for
  them. It execs only when, in one event-loop turn, the worker pool is idle, no request is parked
  and every connection has an empty read and write buffer (no partial frame, no queued reply,
  no busy or half-received mux channel), and no agent-state report connection is still being
  read (those are not carried; each ends within `TOTAL_DEADLINE`). If that never holds within
  `waitMs` (default 30 s) it answers `REMOTE_BUSY` and the caller retries later.
- Every client connection survives the exec: plain connections and mux bridge connections (token
  and open channel ids) are carried by fd and restored as connections in the new image, so no
  client is disconnected; bytes a client sends during the exec wait in its socket. Not carried:
  DAG subscriptions and other per-connection subscriptions (clients re-subscribe).
- What survives exec: PID, every PTY child (they stay children of the same PID, so exit codes are
  still reaped), PTY master fds, every held root's listener socket and `runtime.lock`, the agent
  state listener, every client connection, owner id, epoch, token, projects, completed spawn
  records, ring contents with sequence numbers, pending input, exit codes and agent state.
  `generation` increments. Inherited fds are passed by number in `resume-<uuid>.json` under the
  primary root; the file is deleted after it is read, and any left by a crashed upgrade is
  deleted when a helper next takes the root's lock.
- `FD_CLOEXEC` is cleared only while `hygiene::FORK_GUARD` is held; anything that forks in the
  helper takes that lock, so no child inherits the handed-over descriptors.
- The new image does every fallible step (parse, decode, agent listener on a dup, runtime dir,
  event loop) in `upgrade::resume` before it owns any inherited fd, holding `FORK_GUARD`;
  `Resumed::commit` then adopts them and cannot fail, and nothing after it exits before
  serving. If `resume` fails, every inherited fd is still open at its number and the new image
  re-executes the previous binary once on its own primary root with
  `FERRYX_HELPER_RESUME_FALLBACK=<reason>`; that image takes every session back, does not bind
  the new root, and answers the requester `UPGRADE_FAILED: the new helper could not resume`.
  Only if that re-exec itself fails does the process exit.
- After exec the helper serves both the old root and the new root (same PID, same sessions); the
  requester gets `{upgraded, pid, generation, helperVersion}` on its original connection.
- If `execve` fails the old image restores `FD_CLOEXEC`, deletes the state file, answers
  `UPGRADE_FAILED: execve ...` and keeps serving everything unchanged.
- Windows has no exec: an older helper is retired and exits when its sessions end; new sessions go
  to the new helper.

## TESTS
- `hygiene_drain_tests.rs`: the desktop's drain of helpers that own no session
  (`hygiene::drain`): empty vs occupied vs failed `pty.list`, shared processes, and the real
  survey/action scripts run with `/bin/sh` against Perl fake helpers (Linux and macOS): `retire`,
  the SIGTERM fallback, a session racing `retire`, the `pty.list` watchdog and symlinked dirs.
- `lifecycle_tests.rs`: idle exit, retire, exit codes, execve failure, busy timeout, a real
  in-place upgrade of a helper process started from the test binary itself (no bundled helper),
  a late resume failure handed back to the previous binary (`RESUME_FAILURE_TEST_ENV`), and an
  upgrade held by an in-flight agent-state report.
