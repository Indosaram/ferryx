# ferryx_scope/ssh (remote helper)

## OVERVIEW
The remote helper (`ferryx-remote-helper`, built from this directory by `remote-helper/`) owns PTYs
on an SSH host. One daemon per `(host, runtime root)` serves `<versions>/<HELPER_VERSION>/<name>`
over `helper.sock` (Unix) or loopback TCP (Windows), published in `endpoint.json` with a token.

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
- The upgrade waits until the worker pool is idle, no request is parked and every connection is
  idle (no partial frame buffered), up to `waitMs` (default 30 s); on timeout it answers
  `REMOTE_BUSY` and the caller retries later. No client is ever cut mid-attach.
- What survives exec: PID, every PTY child (they stay children of the same PID, so exit codes are
  still reaped), PTY master fds, every held root's listener socket and `runtime.lock`, the agent
  state listener, the requesting connection, owner id, epoch, token, projects, completed spawn
  records, ring contents with sequence numbers, pending input, exit codes and agent state.
  `generation` increments. Inherited fds are passed by number in `resume-<uuid>.json` under the
  primary root; the file is deleted after it is read.
- After exec the helper serves both the old root and the new root (same PID, same sessions); the
  requester gets `{upgraded, pid, generation, helperVersion}` on its original connection.
- If `execve` fails the old image restores `FD_CLOEXEC`, deletes the state file, answers
  `UPGRADE_FAILED: execve ...` and keeps serving everything unchanged.
- Windows has no exec: an older helper is retired and exits when its sessions end; new sessions go
  to the new helper.

## TESTS
- `lifecycle_tests.rs`: idle exit, retire, exit codes, execve failure, busy timeout, and a real
  in-place upgrade of a helper process started from the test binary itself (no bundled helper).
