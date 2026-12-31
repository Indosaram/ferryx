# Ferryx error codes

Every Ferryx IPC, gateway and CLI error is a structured envelope:

```json
{ "code": "SESSION_NOT_FOUND", "message": "…", "details": { … } }
```

- `code` is the stable, machine-readable value (SCREAMING_SNAKE_CASE). Branch on it, never on
  `message`.
- `message` is human-readable and may change between releases.
- `details` carries optional structured context; its keys per code are listed below when they
  exist.

The typed code set is defined in
[`crates/ferryx-foundation/src/ipc_error.rs`](../crates/ferryx-foundation/src/ipc_error.rs)
(`IpcErrorCode`). This document mirrors that enum; when the two disagree, the source wins —
please file a documentation bug. A component may also return a free-form extension code that is
not in the typed set (`IpcErrorCode::Custom`); treat any code you cannot find below as unknown
and report it with the full envelope.

How to use this page: find the code in the error you hit, read its cause, then take the action.
If the action does not resolve it, file a
[bug report](https://github.com/Indosaram/ferryx/issues/new?template=bug_report.yml) with the
code and the full envelope.

## Remote gateway HTTP codes

The remote gateway also returns plain HTTP errors with their own short codes; these do not come
from `IpcErrorCode`:

| Code | Cause | Action |
| --- | --- | --- |
| `TOKEN_EXPIRED` | The device bearer passed its 90-day absolute lifetime, or sat unused for 30 days. | Pair the device again; there is no token refresh after expiry. |
| `INVALID_GRANT` | The pairing exchange presented a machine grant the host does not recognize (wrong, already used, or mistyped code). | Issue a fresh pairing code on the host and retry the exchange. |
| `GRANT_EXPIRED` | The machine grant lived past its validity window. | Issue a fresh pairing code on the host. |
| `PAIRING_RATE_LIMITED` | More than 5 failed exchanges from one source, or 50 across all sources, inside the budget window. | Wait for the window to close, then retry with a fresh pairing code. |

## Terminals and PTY

| Code | Cause | Action |
| --- | --- | --- |
| `PTY_CREATION_ERROR` | The OS refused a new pseudo-terminal (fd exhaustion, cgroup or seat limits). | Close unused terminal sessions; check the host's open-file limit and free process slots, then retry. |
| `PTY_SPAWN_ERROR` | The shell or command could not be started in the new PTY (missing binary, bad cwd, denied exec). | Check the configured shell/command path and the workspace directory, then retry. |
| `SESSION_CAPACITY_EXHAUSTED` | The daemon-wide scrollback budget admits no further session. Details: `{ limit, budgetBytes, minSessionHistoryBytes }`. Never a silent zero-history allotment. | Close idle sessions, or raise the scrollback budget in settings before opening more. |
| `ADMISSION_STORE_UNUSABLE` | The durable session-admission log cannot be trusted, so no session was admitted. Details: `{ detail }`. | Report it; the admission store needs repair before new sessions can start. Existing sessions keep running. |
| `PTY_IO_ERROR` | A read/write against the PTY failed (the child died or the fd was lost underneath the daemon). | The session is usually dead; reopen the pane. If it repeats, file a bug with the daemon log. |
| `PTY_RESIZE_ERROR` | The kernel rejected a terminal resize. | Retry by resizing the pane again; if it persists, report with platform and pane size. |
| `PTY_KILL_ERROR` | The daemon could not terminate the PTY child. | Check the process table for the child and kill it manually; report if the daemon keeps failing. |
| `CHANNEL_ERROR` | An internal daemon channel closed unexpectedly (a worker panicked or was restarted). | Transient: retry the operation. If every call fails, restart the app; report a repeating failure. |

## Sessions and agents

| Code | Cause | Action |
| --- | --- | --- |
| `SESSION_NOT_FOUND` | The named terminal session does not exist (closed, or never created on this daemon). Also returned for a stale native-surface attach tuple, with `details.reason = "stale_tuple"`; older frontends drop it silently. | Reopen the pane or re-list sessions; on `stale_tuple` the frontend automatically re-attaches with its newer tuple. |
| `SESSION_EXPIRED` | A paired-host or machine session passed its lifetime and is gone. | Re-establish the session (reconnect the machine or reopen the workspace). |
| `PARENT_SESSION_MISMATCH` | The operation named a parent session that does not own this child session. | Refresh your view of the workspace and retry against the current session tree. |
| `SESSION_OWNERSHIP_CHANGED` | Ownership of the session moved (handover or another daemon took it) mid-operation. | Retry; the new owner answers. Report if ownership flaps. |
| `AGENT_RESUME_INVALID` | The agent session cannot be resumed as requested (bad resume token or incompatible state). | Start a fresh agent run in the pane. |
| `AGENT_RESUME_UNSUPPORTED` | This agent kind has no resume capability. | Start a new run; resume is not available for it. |
| `AGENT_CONTINUE_UNSUPPORTED` | This agent kind cannot be continued after completion. | Start a new run instead of continuing. |
| `AGENT_CONTINUE_CONFLICT` | The agent is already being continued or is not in a continuable state. | Wait for the current operation to settle, then retry. |
| `AGENT_SESSION_CONFLICT` | Another agent session conflicts with this one on the pane. | Stop or detach the conflicting agent run first. |
| `SESSION_ID_CONFLICT` | A spawn request reused a session id that already exists. | Retry the spawn; the id is regenerated. Report if it repeats. |

## Daemon lifecycle

| Code | Cause | Action |
| --- | --- | --- |
| `DAEMON_PROTOCOL_MISMATCH` | The running daemon speaks a protocol version this client cannot talk to. | Restart the app so the bundled daemon replaces the running one, or match client and daemon versions. |
| `DAEMON_UPGRADE_REQUIRED` | The running daemon predates the request; the change takes effect after a restart. | Restart the app (or the daemon) to pick up the capability. |
| `DAEMON_RETIRING` | The daemon is retiring (RetireWhenIdle / shutdown) and accepts no new session. | Wait for the new daemon owner, or start the app again; existing terminals are untouched. |
| `DAEMON_UPDATE_PENDING` | An update is installed but the running daemon speaks another data protocol; it keeps its terminals and retires when they close. Details: `{ runningVersion, liveSessions }`. | Nothing is lost: let the old daemon retire with its sessions, or close the sessions to finish the handover. |
| `DAEMON_BUSY` | A daemon owner is alive (or cannot be identified) and did not answer in time; nothing was started or replaced. | Retry in a few seconds; if it never answers, the owner is wedged — report with the daemon log. |
| `DAEMON_ACCESS_DENIED` | A daemon endpoint exists but access was denied (socket permission or ownership/trust check failed). Distinct from "daemon not running". | Check the runtime directory ownership and permissions; do not run Ferryx as two different users against the same socket. |
| `DAEMON_DETACH_UNAVAILABLE` | Windows only: the GUI runs in a job object that forbids breakaway, so a detached daemon would die with the GUI; nothing was spawned. | Start Ferryx outside the job object (normal launch, not from a job-controlled parent), or run the daemon standalone first. |

## Workspaces, worktrees, git

| Code | Cause | Action |
| --- | --- | --- |
| `WORKSPACE_NOT_FOUND` | The workspace id is unknown (removed or never registered). | Re-scan or re-add the workspace. |
| `WORKSPACE_ALREADY_REGISTERED` | The workspace path is already registered. | Use the existing workspace entry; remove the duplicate first if it is stale. |
| `WORKSPACE_ID_MISMATCH` | The workspace id in the request does not match the one owning the target. | Refresh the workspace list and retry against the current id. |
| `INVALID_NAMESPACE` | The workspace or worktree namespace is malformed or reserved. | Pick a name with letters, digits, dash or underscore. |
| `WORKTREE_BUSY` | The worktree has a running process or pending operation. | Wait for it to finish or stop the process, then retry. |
| `WORKTREE_LOCKED` | A lock holder owns the worktree exclusively. | Find the holder (its identity is in the message) and release the lock. |
| `WORKTREE_REMOVED_BRANCH_RETAINED` | Removal succeeded but the branch was kept on purpose (unmerged work). | Nothing to fix; merge or delete the branch when done with it. |
| `WORKTREE_REMOVED_PRUNE_FAILED` | The worktree directory was removed but git prune failed. | Run `git worktree prune` in the repository to finish cleanup. |
| `DIRTY_WORKTREE` | The operation needs a clean worktree and there are uncommitted changes. | Commit, stash, or discard the changes, then retry. |
| `WRITER_ALREADY_ACTIVE` | Another writer holds the worktree's exclusive write lane. | Wait for the current write operation to finish. |
| `WRITER_LEASE_OWNER_MISMATCH` | The caller presented a writer lease owned by someone else. | Re-acquire the lease; do not reuse another owner's lease token. |
| `UNMERGED_BRANCH` | The branch has commits not merged to the base ref. | Merge or rebase the branch first, or confirm discarding it. |
| `WORKTREE_NOT_FOUND` | The named worktree does not exist. | Refresh the worktree list; it may have been removed. |
| `WORKTREE_ALREADY_EXISTS` | A worktree with that name already exists. Also seen as the legacy alias `WORKTREE_EXISTS`. | Pick another name, or open the existing worktree. |
| `PATH_OUTSIDE_WORKSPACE` | The path escapes the workspace root jail. | Stay inside the workspace root; symlinked paths must resolve inside it too. |
| `INVALID_PATH` | The path is malformed or points at the wrong kind of entry. | Fix the path (absolute, existing, and of the expected type). |
| `UNSUPPORTED_PATH` | The path is valid but of a kind this operation cannot serve (special file, device, unsupported scheme). | Use a regular file or directory inside the workspace. |
| `WORKTREE_SETUP_COMMAND_INVALID` | The per-repo setup command is empty, malformed, or failed validation. | Fix the setup command in worktree settings. |
| `INVALID_REPO_ROOT` | The directory is not a usable git repository root. | Point the workspace at the repository root, not a subdirectory. |
| `NOT_A_GIT_REPOSITORY` | The target directory has no `.git` at all. | Initialize or clone a repository there first. |
| `BASE_REF_UNAVAILABLE` | The base branch/ref the worktree should fork from does not resolve. | Fetch the base ref (e.g. `git fetch origin main`) and retry. |
| `INVALID_BASE_REF` | The base ref name is malformed or disallowed. | Use an existing branch or tag name. |
| `INVALID_WORKTREE` | The worktree record is inconsistent (missing dir, stale lock, or unknown state). | Refresh; if it persists, remove and recreate the worktree. |
| `GIT_ERROR` | An underlying git command failed; `message` carries git's output. | Read the message; fix the git-side cause (hooks, identity, refs) and retry. |
| `SCAN_CANCELLED` | A workspace/disk scan was cancelled, by the user or by a newer scan. | Harmless; start the scan again if still needed. |
| `DIRECTORY_NOT_FOUND` | The named directory does not exist. | Check the path or rescan the machine. |
| `PROJECT_NOT_FOUND` | The named project does not exist on the target machine. | Refresh the project list. |
| `PROJECT_BUSY` | The project has an operation in flight that excludes this one. | Wait for it to finish and retry. |
| `OUTPUT_LIMIT_EXCEEDED` | The operation's output grew past the cap and was truncated/refused. | Narrow the operation (smaller path set or filter) and retry. |
| `GITHUB_ISSUE_REPOSITORY_MISMATCH` | The GitHub issue operation names a repository that differs from the workspace's repository. | Run it against the workspace's own GitHub repository. |

## Local split reliability

| Code | Cause | Action |
| --- | --- | --- |
| `UNSUPPORTED_CAPABILITY` | The pane split needs a capability this build or platform lacks. | Update the app; if already current, the platform path is not supported — use a non-split pane. |
| `SPAWN_REQUEST_CONFLICT` | A spawn request with the same id is already in flight. | Wait for the in-flight spawn to settle. |
| `SPAWN_REQUEST_EXPIRED` | The spawn request sat unanswered past its validity window. | Retry the split; a fresh request is issued. |
| `SPAWN_EPOCH_CHANGED` | The pane's epoch advanced while the spawn was pending (the pane was replaced). | The old request is void; retry against the current pane. |
| `SPAWN_ATTEMPT_TIMEOUT` | A spawn attempt did not complete in its time budget. | Retry; if repeated, the daemon is overloaded or wedged — report with logs. |
| `SPAWN_CANCELLED` | The spawn was cancelled, typically by a newer split request. | Harmless; retry if the split is still wanted. |

## Paired hosts and machine protocol

| Code | Cause | Action |
| --- | --- | --- |
| `TIMEOUT` | The paired host did not answer inside the deadline. | Check that the host is online and paired; retry. |
| `HOST_UNAVAILABLE` | The paired host is offline, unpaired, or unreachable. | Bring the host up or re-pair it, then retry. |
| `OPERATION_OUTCOME_UNKNOWN` | The connection dropped after the request was sent, so the result is unknown (the operation may have run). | Do not blind-retry; check the target state first, then retry only if it did not run. |
| `OPERATION_NOT_FOUND` | The operation id is unknown to the host (already completed and forgotten, or never existed). | Refresh state from the host instead of polling that id. |
| `OPERATION_RESULT_EXPIRED` | The result was retained past its lifetime and discarded. | Re-run the operation to get a fresh result. |
| `CONTROL_CONFLICT` | Another controller already owns the pane or host's control lane. | Take over explicitly from the other controller, or wait for it to release. |
| `STALE_EPOCH` | The caller's epoch is behind the host's (a takeover or restart happened). | Re-sync and retry with the current epoch. |
| `STALE_GENERATION` | The caller's generation counter is behind the host's. | Refresh state and retry. |
| `PAIRED_PROXY_UNAVAILABLE` | The proxy that forwards to the paired host is down. | Check the pairing/tunnel status on both ends; re-pair if needed. |
| `PAIRED_HOST_REMOTE_ERROR` | The paired host ran the operation and returned its own error; `message`/details carry it. | Read the embedded error and act on that code. |
| `PAIRED_HOST_INVALID_RESPONSE` | The paired host answered with bytes that do not parse as a valid response. | Version skew is the usual cause; update both ends. Report if versions match. |
| `PAIRED_HOST_STALE_GENERATION` | The paired host rejected the generation the request carried. | Re-pair or refresh the pairing session, then retry. |
| `PAIRED_HOST_REDIRECT_REJECTED` | The host refused the redirect target the request proposed. | Use the endpoint the host advertises; do not follow redirects across machines. |
| `UNAUTHORIZED` | The device token lacks the permission or scope the route needs (mirror vs machine, view vs control). | Pair the device with the needed permission, or use an authorized device. |
| `MACHINE_ACCESS_REQUIRED` | The route needs machine-scope access and the caller has mirror scope only. | Pair with a machine grant instead of a mirror grant. |
| `MACHINE_OWNER_UNSUPPORTED` | The operation is not supported for the machine's owner configuration. | Run it from the owning machine, or pick an operation the owner supports. |
| `MACHINE_SERVICE_UNAVAILABLE` | The service backing the machine route is down or starting. | Wait and retry; check the host if it persists. |
| `AUTH_EXPIRED` | The account or pairing credential passed its validity window. | Sign in or pair again. |
| `RATE_LIMITED` | Too many requests inside the rate window. | Back off and retry after the window; batch calls where possible. |
| `CAPACITY_EXCEEDED` | A server-side capacity limit (not the terminal scrollback budget) is full. | Free resources (close sessions/devices) or raise the configured capacity, then retry. |
| `PAYLOAD_TOO_LARGE` | The request body is over the accepted size. | Split the request into smaller pieces. |
| `REQUEST_CONFLICT` | The request conflicts with the current state (e.g. an edit against a resource that changed). | Refresh the resource and retry against current state. |
| `STALE_REVISION` | The revision the request pins no longer matches the target. | Fetch the current revision and re-apply the change. |
| `INVALID_REQUEST` | The request body or parameters fail schema validation. | Fix the request; the message names the offending field. |
| `INVALID_ARGUMENT` | One argument is outside its accepted range or form. | Fix the argument named in the message and retry. |
| `NOT_FOUND` | The named resource does not exist. | Check the id/path; refresh the listing it came from. |
| `METHOD_NOT_ALLOWED` | The HTTP method is not valid for this route. | Use the method the route documents. |
| `PERMISSION_DENIED` | The OS or the sandbox denied the operation. | Grant the OS permission the app asks for, or pick a location the sandbox allows. |

## Process control

| Code | Cause | Action |
| --- | --- | --- |
| `PROCESS_NOT_FOUND` | The pid is gone or never existed. | Refresh the process list. |
| `PROCESS_PROTECTED` | The process is protected (system-owned or Ferryx-critical) and cannot be signalled. | Do not kill it; pick another target. |
| `PROCESS_IDENTITY_MISMATCH` | The pid was reused: the live process is not the one the caller named. | Refresh the process list and re-identify by current identity. |

## Browser

| Code | Cause | Action |
| --- | --- | --- |
| `BROWSER_NOT_FOUND` | The requested browser instance does not exist. | Refresh the browser/tab list. |
| `WEBVIEW_NOT_FOUND` | The native webview backing the browser is gone (closed or crashed). | Recreate the browser view. |
| `BROWSER_URL_INVALID` | The URL does not parse. | Fix the URL and retry. |
| `BROWSER_URL_SCHEME_DENIED` | The URL scheme is not on the allow-list (e.g. `file:`, `javascript:`). | Use an `http(s):` URL, or configure the scheme allow-list. |
| `BROWSER_FIND_FAILED` | In-page find failed (no match handling error). | Retry with a different query; report if find is consistently broken. |
| `BROWSER_DOWNLOAD_FAILED` | The download did not complete. | Retry the download; check disk space and destination permissions. |
| `BROWSER_DOWNLOAD_CANCELLED` | The download was cancelled. | Harmless; start it again if still wanted. |
| `BROWSER_BOUNDS_INVALID` | The requested view bounds are impossible (negative, zero, or beyond the surface). | Resize the view and retry. |
| `BROWSER_CREATE_FAILED` | The webview could not be created (platform webview missing or failed). | On Linux, check WebKitGTK is installed; otherwise report with platform details. |
| `BROWSER_NAVIGATION_FAILED` | The navigation failed (network error, blocked, or crashed renderer). | Check the URL and network; retry. |
| `BROWSER_HISTORY_FAILED` | Reading or writing navigation history failed. | Retry; report if persistent. |
| `BROWSER_COOKIE_IMPORT_FAILED` | Importing cookies from the installed browser failed. | Check the source browser's profile is closed and readable; retry. |
| `BROWSER_CLOSE_FAILED` | The webview refused to close cleanly. | Retry; the webview is force-released on app restart if wedged. |
| `BROWSER_STALE_REF` | The automation reference points at a snapshot the page has moved past. The legacy alias `BROWSER_AUTOMATION_SNAPSHOT_STALE` maps here. | Take a fresh snapshot and re-pick the element. |
| `BROWSER_INVALID_REFERENCE` | The automation target reference does not exist in the current snapshot. The legacy alias `BROWSER_AUTOMATION_TARGET_NOT_FOUND` maps here. | Re-snapshot the page and target a current element. |
| `BROWSER_NO_TAB` | The browser has no open tab to act on. | Open a tab first. |
| `BROWSER_TAB_NOT_FOUND` | The named tab is gone. | Refresh the tab list. |
| `BROWSER_HOST_UNAVAILABLE` | The browser host process is down or starting. | Wait and retry; restart the app if it never comes up. |
| `BROWSER_DIALOG_NOT_FOUND` | The dialog being driven was already dismissed. | Re-query the dialog state. |
| `BROWSER_DIALOG_BLOCKING` | A modal dialog blocks the requested browser action. | Dismiss or answer the dialog first. |
| `BROWSER_AUTOMATION_FAILED` | The automation step failed for a reason not covered by a more specific code. | Read the message; re-snapshot and retry the step. |
| `BROWSER_CLI_UNAVAILABLE` | The browser CLI bridge is not available in this build or session. | Update the app, or drive the browser through the app UI. |
| `BROWSER_WAIT_TIMEOUT` | The awaited page condition did not happen in time. | Retry with a longer wait, or check the page actually reaches the condition. |
| `BROWSER_SCREENSHOT_FAILED` | Capturing the webview pixels failed. | Retry; check the view is visible and not minimized. |
| `BROWSER_PROFILE_ENGINE_UNAVAILABLE` | The tab's site is pinned to the system engine, which keeps no separate store for the tab's profile on this platform (macOS WebKit has only the default store). Details: `{ profile, site, engine }`. | Use a profile the system engine supports, or switch the tab to the bundled engine. |
| `BROWSER_ENGINE_INSTALL_FAILED` | Installing, rolling back or removing the bundled Chromium engine failed. Details: the engine install error, tagged by `reason`. | Retry the install with disk space and network available; the `reason` tag says which phase failed. |
| `BROWSER_IMPORT_FAILED` | Importing browser data (bookmarks, passwords, history) failed. | Check the source browser is closed and its profile readable; retry. |

## Native terminal renderer

| Code | Cause | Action |
| --- | --- | --- |
| `NATIVE_TERMINAL_UNSUPPORTED` | Native terminal support is not compiled into this build (the `native-terminal` cargo feature is disabled). | Use a build with the native terminal enabled; the DOM renderer still works. |
| `NATIVE_RENDERER_UNAVAILABLE` | No GPU adapter or device: the native renderer cannot present, so the UI falls back to the DOM grid renderer instead of leaving a blank surface. | Nothing to fix; install a working GPU driver to get the accelerated renderer back. |

## CLI installation

| Code | Cause | Action |
| --- | --- | --- |
| `CLI_FILE_COLLISION` | The install target is a file where the CLI needs to place something else. | Move the colliding file aside, or install to a different directory. |
| `CLI_DIRECTORY_COLLISION` | The install target is a directory where a file is needed. | Remove or rename the directory, or choose another install prefix. |
| `CLI_PARENT_SYMLINK_DENIED` | A parent component of the install path is a symlink, which the installer refuses to follow. | Install under a real directory, not a symlinked path. |
| `CLI_PLATFORM_UNSUPPORTED` | This platform/arch has no supported CLI install path. | Install manually from the release archive for your platform. |
| `CLI_EXECUTABLE_NOT_FOUND` | The ferryx executable the CLI should point at was not found. | Reinstall or build the app first, then re-run the CLI install. |

## Generic

| Code | Cause | Action |
| --- | --- | --- |
| `IO_ERROR` | An underlying filesystem operation failed; `message` carries the OS error. | Check the path, permissions, and free disk space, then retry. |
| `PARSE_ERROR` | Input (a file, response, or config) could not be parsed. | Fix the malformed input named in the message. |
| `UNSUPPORTED` | The operation is not supported in this build, platform, or configuration. | Check the feature's platform support; no retry will help on this build. |
| `INTERNAL_ERROR` | An invariant broke inside Ferryx; `message` describes where. | Report a bug with the message and logs; a retry rarely helps. |
| `Custom` (any unlisted code) | A component returned a free-form extension code outside the typed set. | Read the message; if the code looks like it should be typed, report it with the full envelope so it can be added to this reference. |
