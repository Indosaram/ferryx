# src-tauri/src/daemon

<!-- Score: 12 | Domain: Background PTY daemon, UDS protocol v6, launchd helper -->

## OVERVIEW
Standalone background daemon managing persistent terminal PTY processes, session metadata, and Unix domain socket IPC.

## WHERE TO LOOK
| Task | Location | Notes |
|---|---|---|
| UDS client & reconnect logic | `client.rs` | Server lifecycle (connect or spawn); the client core is in `crates/ferryx-daemon-client/` |
| UDS server & concurrency | `server.rs` | Socket listener, `flock` lockfile, UID validation, session registry |
| Wire protocol serialization | `crates/ferryx-daemon-client/src/daemon/protocol.rs` | Wire schemas v6 (`DaemonRequest`/`Response`), capability names, JSON-line and binary stream frame codecs |
| Keeper-owned sessions (retired keeper; remove in the release after `remove-ssh-remote-helper`) | `keeper_adopt.rs`, `keeper_session.rs`, `keeper_client.rs` | Sessions an earlier build spawned on the keeper, which no longer ships; `keeper_adopt` moves them into the daemon at startup: durable per-session owner, checkpoints, the `KeeperPump` (direct `fd-handoff-v1` reads or `REPLAY` paging). No new spawn goes to the keeper; `keeper_startup` attaches what it holds and writes the routing flag off |
| Agent state from the screen | `agent_observer.rs` | One task per live PTY; reads the hub's `ScreenMirror` (`visible_screen_text`), parses nothing itself |
| Title / cwd metadata events | `session_metadata_events.rs` | Titles come from the mirror's title signal (`screen_title`); output chunks only wake it |
| macOS launchd ownership | `launchd.rs` | One job per runtime generation, `com.ferryx.daemon.<generation key>`, running the staged runtime; `RunAtLoad` only for the newest |
| Wire models with no backend types | `crates/ferryx-daemon-protocol/` | Control-v1, runtime manifest, tunnel messages, capability names and the data-protocol models `protocol.rs` re-exports; requests, responses and stream framing are in `crates/ferryx-daemon-client/` |
| Pane continuity (restore after a crash or reboot) | `crates/ferryx-daemon/src/daemon/pane_continuity/` | `store.rs` files, `records.rs` pane life, `recovery.rs` startup plan, `generation.rs` older-daemon gap, `view.rs` worktree order and pane marks |
| Module entry & exports | `mod.rs` | Public re-exports of client, server, protocol, and launchd |

## CONVENTIONS
- **Daemon Lifetime**: The daemon owns every PTY, so it must outlive the GUI. On macOS a launchd
  agent (`launchd.rs`) owns it and restarts abnormal deaths; everywhere else the daemon is spawned
  detached (`util::detach_launched_child`). Never re-parent it back under the GUI process group.
- **macOS per-generation jobs**: each staged runtime generation (`runtime_stage.rs`) gets its own
  label `com.ferryx.daemon.<key>` (QA: `<FERRYX_DAEMON_SUPERVISOR_NAME>.<key>`) whose
  `ProgramArguments` name the staged copy, never the app bundle. Under owner admission, an Absent
  owner starts the job only by `launchctl bootstrap` (not registered) or plain `kickstart`
  (registered, idle; never `-k`); a Running or Unverifiable job, or an Alive/Unknown owner, gets
  zero launchctl mutations. Older generations (and every plist on autostart opt-out) get
  `RunAtLoad` false and `KeepAlive` false by plist rewrite only, because
  `KeepAlive { SuccessfulExit }` implies `RunAtLoad`; an older plist is deleted only when
  `launchctl print` shows no pid. `unload` exists only in the explicit user uninstall.
- **Socket Security & Isolation**: Sockets reside in `/tmp/ferryx-{uid}/daemon.sock` (`-dev` suffix for debug builds; the pre-rename `/tmp/rorca-{uid}/daemon.sock` is also served for one release, see the root `AGENTS.md`); verifies UID ownership, strictly forbids symlinks, and locks `daemon.lock` via `flock`.
- **Protocol Versioning**: Current protocol is `DAEMON_PROTOCOL_VERSION = 6` (the `qa-protocol-bump` / `qa-protocol-next` QA features build 7; keep the default arm first, QA scripts read it with a regex). New behaviour is negotiated by capability (`GetCapabilities`), not by a version bump.
- **Attach Stream Framing**: a stream is newline-delimited JSON with base64 output `data` unless the client sent `Attach { binaryOutput: true }` and `AttachOk` echoed `binaryOutput: true` (`binaryStreamV1`). Then every message is a binary frame with a 20-byte header (kind, flags, sequence, payload length, little endian), an optional read timestamp, and the payload: raw output bytes, or the JSON object for control messages. The acknowledgement, not the advertisement, switches the framing, so a legacy peer or an older daemon stays on JSON. Clients always ask; never assume binary without the ack.
- **One Parser Per Session**: the output hub's `ScreenMirror` is the daemon's only VT parser for a session. Full attaches, `SubscribeGrid` (`gridFramesV1`, local owner socket only), titles and the agent observer read it. Do not add another private terminal engine for a session.
- **Retry-Safety Classification**: Idempotent reads/spawns/handshakes are retry-safe; mutating commands (`write`, `resize`, `signal`, `close`, `saveSession`) are NEVER retried if the connection drops post-send.

## ANTI-PATTERNS
- **DO NOT Auto-Respawn Missing Sessions**: Only `pane_continuity` may restore a pane, only after confirmed abnormal loss, and never a closed or exited one. Every other missing session, on cold restore or epoch mismatch, stays gone; no replacement shell is spawned for it.
- **DO NOT Treat Query Failures as Empty Lists**: Connection errors during session polling must bubble up; do not collapse failures to `[]` which destroys live session tracking.
- **NEVER Skip Socket Path & UID Validation**: Socket operations must reject paths outside the daemon runtime dir (`/tmp/ferryx-{uid}/`, or the legacy `/tmp/rorca-{uid}/`) or owned by different UIDs.
- **NEVER Forcibly Kill or Restart Daemon on App Replacement**: When deploying release bundles, replacing `/Applications/Ferryx.app`, or relaunching the GUI, never terminate `ferryx --daemon` unless strictly required (e.g. breaking daemon protocol mismatch). Daemon death drops PTY master file descriptors in the kernel and immediately terminates all running terminal processes and agent tasks.

## PANE CONTINUITY
- **Files**: `pane-layouts.v1.json`, `pane-records.v1.json` and `workspace-views.v1.json` sit beside
  `remote_sessions.json`, 0600 on Unix (no mode or ACL is set on Windows), one writer per file. State is on disk before the daemon
  acknowledges it (a new pane still opens if its record cannot be written). An unreadable file is
  renamed to `<name>.corrupt-<ms>` and read as empty, except that a pane records file whose header
  parses keeps every readable record: it is copied aside under that name, then replaced atomically. They never hold terminal output,
  environment variables, tokens or command arguments.
- **Record sync**: size, directory and agent of the live panes are read and written about 1 s after a
  pane prints, reads input, is resized or its agent changes, at most once a second, and checked once
  more 1 s later. Nothing changed means no write and no wake of the records' followers. A daemon whose panes
  do nothing makes one pass per 60 s, for a script that changes directory without printing. Do not
  add a shorter timer: an idle daemon must stay quiet (`scripts/perf/perf-gate.mjs idle`).
- **Shell**: a record keeps the pane's shell and a restored pane opens in it. If that program is
  gone, the pane uses the default shell and prints a notice.
- **Abnormal loss**: a `running` or `restoring` record found by a start without a handover, whose
  session was not adopted, routed to an older daemon or held by a retired keeper, and with nothing
  left running (pid plus start time): for an agent pane only a living agent counts, for a shell
  pane any recorded process. A pane parked for a missing directory is judged again. A survivor or
  an unreachable older daemon means `interrupted` with Retry, never a resume. After a handover,
  queued `restoring` records continue under their planned id.
- **Ended panes**: `closing`, `closed` and `exited` are never restored automatically; an abnormal
  exit, or an agent's end, within 30 s before the shutdown marker, a reboot or the daemon's last sign
  of life becomes `interrupted`. The last one counts when a cold start finds neither marker nor
  reboot (a kill of the whole process group): it is the records file's date, which each record sync
  pass renews once it is 10 s old. An idle daemon makes a pass per 60 s, so an ordinary failed exit up
  to about 90 s before a kill is kept too. `hibernated` wakes only on request.
- **Survivors**: starting a conversation whose agent still runs is refused with
  `AGENT_SESSION_CONFLICT` (`AGENT_CONTINUE_CONFLICT` for a local continue) and
  `details.survivorPid`, `details.survivorCommand`; Retry on that pane is refused with
  `PANE_NOT_RESTORABLE`. Closing the pane ends its recorded processes after the close has
  passed its checks, and on Unix also an agent found in the pane's session; on Windows an agent
  found only by its command line is left running.
- **Processes still ending** (any OS): a pane whose restore a recorded process or its agent blocks
  shows as restoring and is judged once that ends, at the latest 5 s after readiness; one still
  running then, or without a readable command, is a survivor. Each pane waits on its own, holding
  no spawn guard or restore slot.
- **Windows**: agents are also found by their resume command line. A recorded agent that is gone with nothing
  left under its shell counts as ended. A child is never older than its parent (pids are reused),
  and only an orphan of the same logon session, born after the pane's shell, may count for the pane.
- **Process listing failed** (any OS): "could not look" is never "gone". An agent pane waits, holding
  no spawn guard or restore slot, and is judged again once a listing works; a client's resume gets
  the retryable `MACHINE_SERVICE_UNAVAILABLE`. It does not wait if a recorded process already
  proves a survivor (on Unix one that is not just a shell, on Windows any that still runs): it is
  parked as `processSurvived` and needs Retry.
- **Older release in between** (`generation.rs`): seen by a crash-log start line without
  `continuity=1`, a `remote_sessions.json` that differs from the stamp in the records header, or a
  newer `owner.json` of another epoch without the continuity mark (a marked `owner.json` carries the
  unmarked one it replaced). Linux and macOS clear
  `owner.json` with the runtime dir at reboot, leaving the first two. Running and restoring records
  the daemon could resume then become `interrupted` (`olderVersionRan`); an agent it cannot resume
  is judged by its process instead, giving `processSurvived` or `agentNotResumable`.
  A handover from an older release shows it through the predecessor's epoch: unheld records that had not ended are left not running, and stored layouts
  are emptied once the new header is on disk (`layouts_stale` makes a later start finish this).
- **Startup order**: stamp the generation header, then plan recovery, holding the spawn and
  conversation claims, before any client is accepted; spawn after readiness, 3 panes at a time. While
  the header cannot be written, nothing is planned and layout puts are refused. `attempts` is written
  before each spawn, and 2 attempts without 10 minutes of survival wait for an explicit retry.
  Planning also reads `paired_ssh_panes.json`, so SSH panes are not taken for unrecorded leaves.
- **Ids**: a dead session id is never reused. A lost pane gets a new UUID; the records
  (`replacementId`) are written before the layouts, and each start applies the mapping again.
  Describing or attaching a replaced id answers not-found with `details.replacementSessionId`.
- **One resumer**: the daemon alone resumes panes marked `continuity.owned`; clients render and
  rebind them. Other panes keep the client path. Shell commands are never run again.
- **Seen by clients**: list rows of current SSH panes carry no continuity. `inventoryInvalidated`
  (paired clients) and `local_panes_changed` (this machine's windows) fire when a pane becomes
  unsaved and when it is saved again; clients do not poll.
- **Recorded end**: a client ends a remote pane only on its owner's word (`paneEnded` on a session
  lookup, `endedOnTarget` in an SSH status, `exited`, or an ended continuity). A pane with no record
  is lost and may be resumed once, through the owner's claim.
- **Conversation claim**: A launch whose resume flag is directly followed by a valid conversation id, or joined
  to it with `=`, claims it like a resume does; a fork, or an id given any other way, claims nothing.
- **Close**: a close of a replaced id follows only `recoveredFrom` links, never to a session the pane
  was merely pointed at because it already ran the conversation.
- **Shared layout**: a document per workspace and worktree holds tabs and pane trees whose leaves
  name a leaf id and a backend session id, with optional metadata. A put is compare-and-set on its
  revision. The owner rewrites replaced ids, drops removed panes and keeps leaves hidden by a pending
  close. The owner's own desktop publishes a worktree's first document without a capability check,
  and an empty one counts. A paired client publishes one only to an owner with `paneContinuityV1`,
  after reading revision 0 and a complete session list, and never an empty one. A desktop's put for
  an SSH project is forwarded to the target. The document's tab order is shared by every window,
  while tab groups and which group holds a tab stay local to each window.
- **One controller per pane**: an attach refused with `CONTROL_CONFLICT` is not retried by itself. "Use
  here" makes one attach with `takeover=1`, only if the refusal offered it; the flag is never saved, so a
  reconnect or restart never takes a pane back. A press the owner did not answer, or that named a session it
  replaced, is sent again by the window (`ui/src/lib/takeoverPresses.ts`, paired and SSH projects) once the owner
  refuses the pane anew, for 60 s and while the pane stays shown and untouched. `takenGeneration` in the refusal
  must rule out that the holder's user took the pane since: 0 is a holder that attached by itself, and a
  refusal without it (an older daemon) is never answered again.
- **Layouts and marks**: the records are the source of replaced ids, and every start applies them
  to the layouts again. `view.rs` keeps each workspace's worktree order and its panes' unread and
  needs-input marks. A mark is keyed by layout leaf, so it survives a new session id, and goes when
  no saved layout holds the leaf or the record says the pane was closed.
- **Sidebar with no desktop window**: `GET /api/v1/workspace/sidebar` returns the saved `model` with
  `live: false` and `removedProjects`; the reader overlays what the daemon holds now and does not
  add a removed project back from its registry rows.
- **Capabilities**: `paneContinuityV1` turns client recovery off for owned panes and promises the
  `removePanes` close key, so advertise it only when the daemon does both. `workspaceViewV1`
  covers worktree order and pane marks. Wire fields are optional; no protocol version bump.

### Pending paired closes

A user close of a paired session is saved, before it is sent, in `paired-close-intents.v1.json` (beside the paired SSH
aliases, 0600 on Unix, atomic replace; a file that does not parse is renamed `.corrupt-<ms>`) and
resent with the same request id until the owner answers. It also ends when the host is removed; a
refusal drops it and shows the pane again. After `OPERATION_OUTCOME_UNKNOWN` it is resent once per send under a new id saved first, whether or
not the owner still lists the session, because the owner may run the pane under a later id; if the
owner cannot give a complete list, it stays pending. A close saved without a target whose id the
owner does not list is sent under a fresh request id each time. One close per host is
sent at a time, and the user is answered after 5 s at most while sending goes on. A daemon that does
this advertises `pairedCloseIntentV1`;
clients send the deferred close only then, because an older daemon just detaches the proxy. See
`crates/ferryx-daemon/src/daemon/paired_close.rs`.

`paired_ssh_aliases.json` maps a former pane id to the current one for SSH panes the target daemon
restored. It is replaced atomically under a cross-process lock; no file mode is set. `paired_ssh_adopted_panes.json` marks panes opened on
another desktop's session, so Remove Project detaches them instead of ending them.

## KEEPER DATA PATH
- The daemon opens every new PTY master itself (`terminal/pty.rs`), and a rolling handover moves
  it to the successor over SCM_RIGHTS (`handover_socket.rs`). The keeper only serves sessions an
  earlier build spawned on it.
- A keeper-owned session's bytes reach the hub through `KeeperPump`. With `fd-handoff-v1` it sends
  `ACQUIRE_PTY` and reads the duplicated master itself, appending every read to the keeper's
  shared-memory `RawLog` before forwarding it. Without the capability (an older keeper, a handover
  in progress, a refused acquire) it pages the same log with fenced `REPLAY`s. A gap from either
  path resets the receiver's parser before any later byte.
- One keeper connection carries every acquire, and its lifetime is the claim: if the daemon dies,
  the keeper sees EOF and takes every PTY back. A handover releases them first (`RELEASE_PTY`).
  A live daemon never closes it while a direct reader holds a PTY: a broken or desynchronised
  connection is poisoned, every reader is stopped, and the last one to give its PTY back closes it.
  A `RELEASE_PTY` answered `UNKNOWN_SESSION` is not a broken call: `close` sent `KILL` while the
  reader held the PTY, the keeper retired the session, and the connection stays open.
- A direct reader waits on readiness only (the master, the handoff stop channel, the session's
  close); its one timer is a pending checkpoint, so an idle keeper session costs no wakeups.
- Checkpoints are produced here (the daemon parses; the keeper never does): one per 2 MiB of
  session output or 60 s, whichever comes first (`CheckpointCadence`).

## CONTROL CHANNEL (control-v1)
- `control.rs` (now `crates/ferryx-daemon-protocol/src/control.rs`, re-exported as `daemon::control`) is FROZEN: schema v1 is additive-only forever (new optional fields and new ops only; never remove, rename or retype). `src-tauri/tests/fixtures/control-v1.json` pins it.
- Every DAEMON_PROTOCOL_VERSION bump must keep control v1 working; the control channel is how a client of another revision talks to this daemon.

## COMMANDS
```bash
cargo test --manifest-path src-tauri/Cargo.toml daemon::
cargo test --manifest-path src-tauri/Cargo.toml --test integration daemon_persistence_contract:: -- --test-threads=1
```
