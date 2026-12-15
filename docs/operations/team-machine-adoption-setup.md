# Team Machine adoption: third-party setup and operations

This guide is for people who clone, build, install or operate Ferryx without the maintainer's
own machines. It covers every Team Machine capability (plan
`team-machine-adoption-20261210`, Waves 1–6 landed at `b1eed85b5`): what it does, what you
must provide, what is off by default, and where the honest limits are.

Nothing here needs a personal host setup. Ferryx never edits your shell dotfiles
(`~/.zshenv`, `~/.zprofile`, `~/.zlogin`, `~/.bashrc`, `~/.profile`, PowerShell `$PROFILE`)
or your repository's `.git/hooks/*` and `.git/config`. Optional tools (`gh`, APNs credentials,
a hub small-lane model) degrade to typed "unavailable" states when they are missing.

## 0. Status of this revision

| Layer | State at `b1eed85b5` |
|---|---|
| Modules, wire shapes, storage formats, defaults in this guide | Landed in Waves 1–6 and covered by the receipts in §14 |
| Entry-point wiring: `ferryx ask` / `why` / `_commit-owner` / `run` dispatch in `main.rs` and `bin/cli.rs`; daemon boot staging of the hook wrappers, `git` shim, initial guard snapshot and login-shell self-check; `lib.rs` command registration (agent accounts, checkpoints and custody, PR create/merge, Land, summary dry run and opt-in, tray and hotkey); tray install; gateway route mounting (web login, phone Land/PR writes, approval receipts); pane custody start-up reconcile and spawn/exit hooks; phone screen-capture reporting, approval-receipt issuance and `inputAck=1` | Wave 7 integration, **wired in this revision**; its consolidated remote gate is **pending final gate** |
| Consolidated cross-platform gates (fault injection, security/privacy, three-OS host and SSH helper, mobile/PWA matrix), macOS arm64 Codemagic gate, Windows host runtime checks | Wave 8 and final verification, **pending final gate** |

Where a section depends on Wave 7 wiring, it says what is wired and what is not. Treat anything
marked *pending final gate* as not yet verified end to end.

`<data>` below is the Ferryx data directory: `FERRYX_DATA_DIR` when set, else `~/.ferryx` on
macOS and Linux, else `%LOCALAPPDATA%\Ferryx` on Windows (`worktree/naming.rs`
`data_dir_with_env`).

---

## 1. Install and quick start

### macOS

* Apple silicon only. The app, CLI, keeper and FFmpeg target `aarch64-apple-darwin`; no
  `x86_64-apple-darwin` or universal app/CLI is built. The only x86_64 macOS artifact is the
  bundled SSH remote helper for Intel Macs you connect to over SSH.
* Build from source with the commands in [`AGENTS.md`](../../AGENTS.md) (`bun` for the UI,
  `cargo` for `src-tauri`; run `bun scripts/fetch-ffmpeg.mjs` once per clone for the LGPL
  FFmpeg SDK used by the default `remote-desktop` feature).
* macOS `path_helper` (run from `/etc/zprofile`) rebuilds `PATH` for login shells. That can put
  `/usr/bin/git` ahead of the Ferryx shim; see §2.4. It is informational, not a failure.

### Linux

* Same build commands. The tray needs a StatusNotifier/AppIndicator host; without one (for
  example stock GNOME without the extension) the tray reports `LINUX_INDICATOR_UNAVAILABLE` and
  the attention count stays in the app (§13).
* Wayland compositors do not let clients grab global keys: the summon hotkey reports
  `WAYLAND_GLOBAL_SHORTCUT_UNSUPPORTED` instead of silently doing nothing.
* Memory pressure comes from PSI (`/proc/pressure/memory`, `some avg10`); a kernel without
  PSI reports pressure as unavailable, never as `Nominal`.

### Windows

* Same build commands. The data directory is `%LOCALAPPDATA%\Ferryx`.
* The `git` shim ships as `git.cmd` and `git.ps1` (§2.4). `git.cmd` runs the real git directly
  for every non-guarded subcommand and calls `git.ps1` only for the guarded ones, through
  `powershell.exe -NoLogo -NoProfile -NonInteractive -ExecutionPolicy Bypass -File`, so a
  machine-wide `Restricted` policy does not block it.
* **Caveat (F-W6-6, pending final gate):** inside a PowerShell pane, Windows PowerShell 5.1 may
  resolve a bare `git` to `git.ps1` rather than `git.cmd`, and a `Restricted` or `AllSigned`
  execution policy refuses to run that script. If you see an execution-policy error from
  `git` in a PowerShell pane, either set `CurrentUser` policy to `RemoteSigned`, or rely on the
  PreToolUse hook (§2.1), which is the primary guard and does not depend on the shim. This is
  scheduled for verification on a Windows host in the final gate.

### Login-shell PATH self-check

Panes prepend `<data>/shims` to `PATH` through their composed environment
(`terminal/spawn_env.rs`). Because a login profile can rebuild `PATH` afterwards, the daemon
runs the pane's login shell once (`command -v git`, bounded by a 3 s timeout) and classifies the
answer (`daemon/git_shim_install.rs` `ShimPathStatus`):

| Status | Meaning |
|---|---|
| `InOrder` | The shim answers first. |
| `Reordered` | Another `git` answers first, typically `/usr/bin/git` after macOS `path_helper`. Shown as an informational notice; the PreToolUse hook still guards agents. Ferryx does not edit your profile to "fix" it. |
| `NotFound` | The login shell resolves no `git` at all. |
| `Unavailable` | The check could not run (`NotConfigured`, `Spawn`, `TimedOut`). |

The daemon runs this self-check in the background during its boot staging of the git guard
(`agent_extension::stage_git_guard`) and only logs the result. A desktop notice for
`Reordered` or `NotFound` is not wired yet (*pending final gate*).

---

## 2. Pre-exec command guard

### 2.1 How it works

Hook-style agents run `ferryx agent-hook <agent> <event>` (or, on an SSH host,
`ferryx-remote-helper agent-hook`; both share `ferryx_scope/ssh/agent_hook_core.rs`). On a
pre-exec event the reporter evaluates the command **locally** with
`agent_guard_core`: no per-call daemon RPC, no network. The decision is printed before the
report is sent, so an unreachable daemon cannot turn a deny into an allow.

Built-in baseline rules are compiled into the binary and always apply, locked:

| Rule id | Refuses |
|---|---|
| `baseline.rm_scope` | Deletion outside the current directory |
| `baseline.dirty_primary` | `git reset --hard`, `stash`, `clean -f`, `checkout --`, `checkout -f`, `restore` in a dirty primary checkout |
| `baseline.opaque_shell` | Command substitution or unparsable shell that needs review (`ask`) |
| `baseline.fork_bomb` | Recursive background process creation |
| `baseline.mkfs` | Filesystem formatting |
| `baseline.dd_device` | Raw device overwrites |
| `baseline.pipe_shell` | Downloaded scripts piped into a shell |

Quoted data (for example a commit message containing `rm -rf /`) is blanked before matching,
and linked worktrees and clean checkouts are never treated as a dirty primary checkout.

### 2.2 Custom rule snapshot

Owner rules are read from the JSON file named by `FERRYX_GUARD_SNAPSHOT` (the canonical
location is `<data>/agent-guard-rules.json`, written owner-only `0600` with an atomic rename,
at most 1 MiB). Schema (`GuardRuleSnapshot`, field names as written):

```json
{
  "version": 1,
  "revision": 7,
  "expires_at_ms": null,
  "allow_baseline_override": false,
  "sha256": "<hex SHA-256 of [version, revision, expires_at_ms, allow_baseline_override, rules]>",
  "rules": [
    {
      "id": "team.no-force-push",
      "match_pattern": "git push*--force*",
      "unless_pattern": null,
      "tools": ["Bash"],
      "cwd_prefix": null,
      "shell_aware": true,
      "primary_checkout_only": false,
      "severity": "block",
      "action": "deny",
      "say": "Force pushes need a human.",
      "locked": false
    }
  ]
}
```

* `severity`: `allow | log | message | warn | interrupt | block`. `action`:
  `allow | log | warn | ask | deny`.
* A rule whose `id` matches an existing rule replaces it only when it is at least as strict;
  baseline rules are locked unless `allow_baseline_override` is `true`. Unknown `baseline.*`
  ids are ignored.
* `agent_guard_core::load_effective_rules` also accepts a second, per-repository snapshot
  merged on top with the same rules. **The shipped hook loads only the global snapshot**;
  per-repository overrides are not wired yet.
* The daemon writes the initial baseline snapshot during its boot staging when none exists
  (an existing snapshot, which carries the owner's rules and revision, is never replaced there)
  and publishes the owner's rules through its agent-guard rules request, one revision past the
  stored one, refusing a stale `expected_revision` with `REQUEST_CONFLICT`. Without a snapshot,
  panes run the baseline only.

### 2.3 Degraded policy

If the snapshot is missing, expired, fails its hash or does not parse, the **baseline still
applies** and the decision carries `policy_degraded` with one of `SNAPSHOT_MISSING`,
`SNAPSHOT_EXPIRED`, `SNAPSHOT_HASH_MISMATCH`, `SNAPSHOT_PARSE_ERROR`. The agent sees
`ferryx guard: policy degraded (<code>); the built-in baseline rules apply` on stderr, the
report carries `degradedPolicyReason`, and an owner-only `agent-guard-degraded.jsonl` line is
appended beside the snapshot.

### 2.4 Provider deny protocol matrix

Only one deny shape was measured. Every other provider is warned, not blocked, rather than
fed a guessed payload (`agent_hook_core.rs` `deny_protocol`):

| Agent | Event | Protocol | Effect of a deny |
|---|---|---|---|
| Claude Code | `PreToolUse` | `ClaudePreToolUseVerified` | Blocked: `hookSpecificOutput.permissionDecision` (`deny`/`ask`) with the reason |
| Codex, Grok, Cline, Crush | `PreToolUse` | `UnverifiedWarnOnly` | Warning on stderr plus `guardEvent` in the report; the command is **not** blocked by the hook |
| Cursor | `preToolUse`, `beforeShellExecution` | `UnverifiedWarnOnly` | Same as above |
| Antigravity | `PreInvocation` | `UnverifiedWarnOnly` | Same as above |
| Any other agent/event | — | none | Guard does not run |

A provider is promoted only with a measured fixture under `cli/fixtures/agent_hook/`.

### 2.5 Secondary `git` PATH shim

Every Ferryx pane puts `<data>/shims` first on `PATH` (`git` for macOS/Linux, `git.cmd` and
`git.ps1` for Windows; SSH hosts get the same templates from the remote helper). The hook is
the primary guard because it also catches agents that allocate their own PTY or call an
absolute `/usr/bin/git`; the shim is defense in depth:

1. Subcommands other than `reset`, `stash`, `clean`, `checkout`, `restore` exec the real git
   immediately, with no extra git process.
2. The real git is `FERRYX_REAL_GIT` when it is an existing file that is not the shim, else the
   first `git` on `PATH` outside the shim directory; none found exits `127`.
3. Recursion is capped by `FERRYX_GIT_SHIM_DEPTH` (`8`); above it the shim exits `126`.
4. Only destructive forms are checked (`reset --hard`; `stash` other than
   `list`/`show`/`create`/`store`/`branch`; `clean -f` without `-n`; `checkout --`;
   `checkout -f`; `restore`), and only for an agent (`FERRYX_AGENT_TOOL=1`) or a non-terminal
   stdin. A `stash` inside a git hook (`FERRYX_GIT_HOOK_ACTIVE=1`) is exempt.
5. It refuses (exit `126`) only in a **primary** checkout with uncommitted or untracked
   changes. Linked worktrees and clean checkouts pass.

Opt out for one command with `FERRYX_GIT_GUARD=off`; the shim then runs the real git and writes
one breadcrumb (timestamp and subcommand only) to `<runtime>/git-guard-bypass.log`.

The daemon stages the shim at start (`daemon/git_shim_install.rs` `stage_git_shims`, in the
background so readiness never waits on disk) and resolves the real git that panes receive as
`FERRYX_REAL_GIT`. The whole staging is skipped while the agent integration is turned off.

---

## 3. `ferryx ask`

```text
ferryx ask "<question>" [--option <text> ...] [--no-wait] [--key <replace_key>] [--timeout <secs>] [--json]
ferryx ask --secret <name> [--reason <text>] [--timeout <secs>] [--raw]
```

* Requires `FERRYX_SESSION_ID` (set in every Ferryx pane); without it the command exits `2`
  (`INVALID_REQUEST`). It works even when agent control is otherwise disabled.
* A question either waits for the winning answer (stdout) or, with `--no-wait`, is delivered
  once to the pane's mailbox at the next idle edge — never both. `--key` replaces an earlier
  open question with the same key. Default timeout 600 s, maximum 24 h.
* `--secret <name>` (`[A-Za-z0-9_.-]`, up to 200 bytes) always waits. The CLI generates an
  ephemeral X25519 key in memory; the phone seals the value to it (X25519 + HMAC-SHA256 KDF +
  XChaCha20-Poly1305, AAD bound to this machine's attach key, the item id and the secret name);
  only this process can open it. The value is printed to stdout once and never logged. If the
  caller times out or is interrupted, the request expires instead of being mailed to the pane.
* Exit codes follow agent control: `0` ok, `2` invalid, `3` not found, `4` refused, `5` other.

**CLI parity.** `ferryx` (desktop binary) and `ferryx-cli` (headless) dispatch `ask`, `why`,
`_commit-owner` and `run --window` to the same handlers in `ferryx_lib::cli::*` (wired in
`main.rs` and `bin/cli.rs`). Hooks call the resolved executable path, never a binary assumed to
be on `PATH`.

On Windows the release desktop `ferryx.exe` is built for the GUI subsystem, so it has no
attached console and prints nothing to the invoking shell. Run interactive CLI commands
(`ask`, `why`, `run --window`) through `ferryx-cli` on Windows (`F-W78-9`).

---

## 4. Notifications, alert discipline and capture privacy

### 4.1 Web Push and APNs

Web Push (VAPID) needs no third-party credentials. APNs is optional and is configured only
through the environment of the process that sends pushes:

| Variable | Meaning |
|---|---|
| `FERRYX_APNS_KEY_FILE` | Path to your Apple `.p8` auth key |
| `FERRYX_APNS_KEY_ID` | Key ID of that `.p8` |
| `FERRYX_APNS_TEAM_ID` | Your Apple Developer team ID |
| `FERRYX_APNS_TOPIC` | Optional; defaults to `com.ferryx.mobile` (use your own bundle id if you re-sign the app) |
| `FERRYX_APNS_SANDBOX` | Read by the mobile shell to pick the sandbox APNs environment |

All three of key file, key ID and team ID must be set together; a partial set is an error,
because silently sending nothing is worse than refusing. With none set APNs is off and Web
Push keeps working wherever it is configured. The private key never reaches a log line.
Generate the `.p8` in your own Apple Developer account; Ferryx ships none.

Live APNs delivery to a physical device needs your credentials and hardware and is recorded as
`hardware-unattached` in automated runs.

### 4.2 Android notification taps

`MainActivity` hands every launch and resume intent to
`com.ferryx.mobile.NotificationTapBridge` (copied into the generated Android project by
`mobile/scripts/init-android.mjs`). The intent extra `ferryx_deep_link` takes the same path as an
iOS tap: the canonical allowlist, the cold-launch slot and the `ferryx:native-open-url` event.
Canonical deep links are `/?panel=decision&session=<ref>` (decisions, asks) and
`/?panel=session&session=<ref>` (finished, error).

### 4.3 What pushes, and how loudly

| Kind | Default | Loudness (`interruptionLevel`) |
|---|---|---|
| `Decision` | on | `time-sensitive` |
| `Error` | on | `active` |
| `Finished` | `FinishedMode::LongTurns` (turns of at least 60 s); also `Off`, `EveryTurn` | `passive` |

Each alert episode lands on at most one surface per subscription (foreground in-app chip or
background push). Payloads carry typed fields only: no screen text, transcript, command,
secret or host path.

### 4.4 Capture detection matrix

| Platform | Capture state | Notes |
|---|---|---|
| iOS companion | `active` from `UIScreen.isCaptured` | Reported automatically with every panel presence report (see below) |
| Android companion | `unknown` | Use the privacy toggle |
| macOS, Windows, Linux desktop | `unknown` | No reliable public API; never reported as "not recording" |
| Any | Manual "privacy silence" toggle | Cross-platform; suppresses alert banners and preview bodies |

There is deliberately no "not recording" state (`notification/capture_guard`).

What is wired today (`F-W78-13`): the gateway's `PanelPresenceRequest` and the web client's
`reportPanelVisible` accept optional `screenCaptured` and `privacySilence` fields, and the
gateway forwards them into `state.set_panel_presence(..., CaptureGuard::from_report(...))`, so
a report that carries them suppresses alerts. The phone sends those reports itself
(`ui/src/remote/panelPresence.ts`): inside the native companion every report first asks the
shell's `get_screen_captured` command and carries `screenCaptured`; reports go out when the
Supervisor panel becomes the screen, on a 45 s heartbeat and on window focus while it stays
the screen, at once when the shell dispatches `ferryx:screen-capture-changed`, and a final one
when the panel stops being the screen. The web app and PWA, and a failed or unsupported probe
(Android), send `screenCaptured: false`; use the privacy toggle there.

---

## 5. Mobile companion vs PWA

The native companion (`com.ferryx.mobile`, iOS and Android) and the HTTPS PWA share one UI but
not the same capabilities. The PWA is honest about what it cannot do.

| Capability | Native companion | HTTPS PWA |
|---|---|---|
| Route | Authenticated race (Noise IK against the pinned machine attach key) across tailnet, mDNS `.local`, up to two LAN IPs and the relay; routes refresh from `GET /api/v1/capabilities` every 5 min while connected and visible | Relay only (`PWA_RELAY_ONLY_MIXED_CONTENT`): an HTTPS page cannot open plain `ws://` LAN sockets |
| Pairing QR | Routes, pinned host key and invite token in the URL fragment; error correction `M`, version `<= 12`; optional routes dropped in a fixed order; core too large fails with `QR_PAYLOAD_TOO_LARGE` | Same QR |
| Secret hand-off (`ferryx ask --secret`) | Saved once on the phone (iOS Keychain with `BiometryCurrentSet`, Android `BiometricPrompt`-gated Keystore); fresh biometric unlock; sealed in Rust, the webview sees only the envelope; no biometric store → `BIOMETRIC_UNAVAILABLE` | Manual type-once entry, sealed with WebCrypto, never persisted; no X25519 in WebCrypto → `WEBCRYPTO_UNAVAILABLE` and nothing is sent |
| Dev-server preview | Loopback-only proxy on `127.0.0.1:0` per site, each connection over its own E2E Noise stream to `/api/v1/tunnel/tcp?preview=true` on the machine's own loopback; HTTP and WebSocket/HMR; `Host` must be exactly `127.0.0.1:<port>`; at most 32 connections, 32 MiB bodies, 10 min idle teardown | `PREVIEW_REQUIRES_NATIVE_COMPANION`; never a plaintext relay URL |
| Stalled loads | Loaders turn into an actionable `stalled` state after 10 s | Same |

No plaintext relay fallback exists for inbox, secrets, search, device diagnostics, preview or
git/GitHub writes: those travel only inside the authenticated E2E tunnel.

Where the phone reaches these:

* **Dev-server preview:** a session's Actions sheet has *Preview dev server*. The companion
  allocates its attach session (or uses the direct route it won) and mints a single-use ticket
  for `PREVIEW_FORWARD_TARGET`; the PWA shows the `PREVIEW_REQUIRES_NATIVE_COMPANION` card with
  the `ferryx-cli tunnel` command instead.
* **Git writes:** the same sheet has *Create pull request*, *Squash merge* and *Land* while the
  E2E channel is up and a managed worktree is selected (§11.5).
* **Fleet:** the phone home has a *Fleet* tab next to Supervisor and Worktrees that reads each
  account computer's `GET /api/v1/resources` over that computer's own tunnel (§10). A computer
  that cannot answer is shown as offline or needing an update, never idle.
* **Terminal input:** gateway terminal sockets from the web client and the companion ask for
  sequenced, acknowledged input (`inputAck=1`, negotiated as `inputAckV1`). A host that does not
  offer it ignores the parameter and the client keeps the legacy input frames.

---

## 6. Commit attribution

* Each pane appends (never clobbers) `GIT_CONFIG_COUNT` / `GIT_CONFIG_KEY_n` /
  `GIT_CONFIG_VALUE_n` entries for `core.hooksPath=<data>/git-hooks` and
  `notes.rewriteRef=refs/notes/ferryx`. Your repository files are never edited.
* Because `core.hooksPath` replaces the whole hooks directory, Ferryx installs a POSIX `sh`
  passthrough wrapper for **all 22 client hooks in `githooks(5)`**. Each wrapper runs your
  repository's own hook first with the original argv, stdin, cwd and exit status. Only
  `prepare-commit-msg` and `post-commit` add attribution, only inside a pane, and only after
  your hook succeeded. On Windows the wrappers run under Git for Windows' bundled `sh.exe`.
* The trailer is `Ferryx-Attribution: <opaque 32-hex token>`, plus `Ferryx-Model:` only when
  the model label is certain. The token is public and maps to the private session id only
  inside `<data>/team-machine-state.v1.json`; backend or provider session ids never enter a
  commit.
* `ferryx why <sha> [--repo <path>] [--json]` reads only local git data and the companion
  state, so it works inside and outside a pane. A token in the commit (trailer, then note) is an
  exact match with confidence `1.0`; otherwise a time/edit-overlap estimate is capped at `0.95`.

> **Push warning.** Ferryx never pushes `refs/notes/ferryx` or `refs/ferryx/checkpoints/*`, and
> no default refspec matches them. A user-run `git push --mirror` or
> `git push origin 'refs/*'` **will** publish them. The notes contain opaque tokens and edited
> file paths; checkpoints contain full working-tree snapshots.

The daemon stages the hook wrappers into `<data>/git-hooks` at start, together with the `git`
shim (§2.5). Staging them on SSH hosts is not verified in this revision (*pending final gate*).

---

## 7. Cross-session history search

* Index: `<data>/history-index.sqlite` (SQLite FTS5, owner-only), built from every supported
  provider's history and every named account home. Default window `30` days, `512 MiB` cap
  with eviction of the oldest indexed rows (source transcripts are never deleted), `1 s` query
  deadline.
* Per-root exclusions, and a purge-and-rebuild (`HistoryIndex::purge_and_rebuild`) that
  applies them. An incomplete scan never prunes rows it did not see.
* Secret-request inbox payloads, vault outputs, device logs and credential files
  (`auth.json`, `credentials.json`, …) are structurally excluded.

> **Disclosure.** Ordinary transcript text is indexed as written. Pattern redaction cannot
> prove that arbitrary shell or agent output is free of secrets. If a secret was ever printed
> into a session, assume it is in the index until you exclude that root and purge-rebuild.

Measured budget: see §14 (100,000 messages, warm p95).

---

## 8. Opt-in rolling session summaries

The free per-session preview line (`last_action` status chip) works without the hub and costs
nothing. Model-written summaries are separate and **off by default**:

1. Set `FERRYX_HUB_SESSION_SUMMARIES=1` (or `true`) in the daemon environment or in
   `~/.ferryx/hub/env` (owner-only `KEY=VALUE` lines; the daemon's own environment wins).
2. Run the dry-run estimate once (`Summarizer::dry_run_summary_estimate`). It reports what a live
   pass would send and cost without calling a model and records
   `dry_run_completed_at_ms`. Live summaries stay off until it has run. The desktop exposes it
   as `cmd_summary_dry_run_estimate`, and the switch in step 1 as `cmd_summary_set_enabled`
   (writes `FERRYX_HUB_SESSION_SUMMARIES` to the hub env file); neither calls a model.

Gates checked before any model call: at least 4 new messages and 10 min since the last
summary, a changed transcript, one in-flight call per session, a known model price, at most
`6,000` estimated input tokens and `300` output tokens, and room under the `$1/day` summary cap,
reserved atomically and nested inside the Judge/owner daily caps. The turn is a fresh stateless
call on the background small lane (`OMON_MODEL_SMALL`), never the owner's own model. Lines that
look like secret prompts (passwords, tokens, OTPs) or are flagged as secret requests are dropped
from the prompt.

---

## 9. Named agent account profiles

* Profiles for Claude and Codex live in `<data>/agent-accounts.json` (owner-only, `0600`), with
  managed credential homes under `<data>/account-homes/<id>` (`0700`, owner-only ACL on
  Windows). Clients name an opaque `account_id`; no raw path or env map is accepted from the UI
  or a remote request. Profiles select `CLAUDE_CONFIG_DIR` / `CODEX_HOME` only.
* Quota probes:
  * Codex `account/rateLimits/read`: at most every 5 min, 10 s timeout.
  * Claude hidden PTY `/usage`: **opt-in per profile, default off**
    (`claude_usage_probe_opt_in`), at most every 15 min, 25 s timeout. Any auth, trust,
    consent or sign-in screen kills it and records `ProbeBlocked`. Enabling it runs the
    Claude CLI on your account on a schedule; check that this fits your plan and the
    provider's terms. Passive statusLine readings arrive without it.
  * `Unknown`, `Stale` and `ProbeDisabled` are never shown as 0% remaining.
* Fallback chain: **empty by default**, which keeps today's behavior exactly. Automatic
  weighted round-robin applies only to hub launches and only within the owner-listed chain;
  out-of-chain switches stay refused. Manual launches on desktop and phone are never refused.
* Model pins are untouched: owner DM and reply threads stay on the owner model, background
  Judge and filters stay on `OMON_MODEL_SMALL`.

The desktop registers the account commands (`cmd_agent_accounts_list`, `_upsert`, `_delete`,
`_set_chain`, `_probe_now`, `_toggle`). On the phone, the Fleet tab switches an account on a
computer through `POST /api/v1/agent-accounts/toggle`, but the gateway has no route that lists
account profiles and agent-control `spawn` takes no account, so the phone shows no account
picker and no per-account switches yet.

---

## 10. Real-resource placement and workload windows

* Each host samples CPU idle share (`cpuIdleRatio`, `0..1`), a normalized
  `MemoryPressureLevel` (`Nominal`/`Warning`/`Critical` from macOS
  `kern.memorystatus_vm_pressure_level`, Linux PSI, Windows `dwMemoryLoad`), memory and free
  disk.
* Placement score: `min(cores * idle, cores - held_cores) + 2 * open_seats`, with
  `seat_cap = max(4, floor(1.5 * cores))`. A host is skipped with a structured reason when its
  sample is older than 90 s or more than 90 s in the future (`STALE_SAMPLE`), it has less free
  disk than `FERRYX_HUB_GUARD_DISK_FREE_MIN_GB` (`INSUFFICIENT_DISK`), pressure is `Critical`, or
  no seat is open. The winning seat is reserved atomically.
* The 1-minute load average (`load_average_1m`) is display-only and never a placement input.
* **Unit change (F-W5-1):** `FERRYX_HUB_GUARD_LOAD_ALERT` (legacy `OMON_GUARD_LOAD_ALERT`) is now
  compared against CPU **busy share in percent** (`(1 - cpuIdleRatio) * 100`, `0..100`), not a
  load average. The default is `150`, so CPU alone never refuses a lane; memory
  (`FERRYX_HUB_GUARD_MEM_FREE_MIN_PCT`, default 20), disk (default 50 GB) and the lane budget
  (`FERRYX_HUB_GUARD_LANES_MAX`, default 6) do. If you set this variable for the old
  load-average meaning, re-express it as a percentage.
* Workload windows:

  ```text
  ferryx run --window heavy|quiet [--timeout <secs>] -- <cmd...>
  ```

  A heavy window serializes machine-saturating work and is reported to placement as held
  cores; a quiet window waits while a heavy one runs. Exit `75` = no window before the timeout
  (default 1 h), `69` = window service unavailable, otherwise the command's own exit code.

---

## 11. Worktrees, GitHub and Land

### 11.1 Custody locks

Managed worktrees get `git worktree lock --reason ferryx:<session>` custody with multiple
holders, persisted so it survives daemon handover. Primary checkouts and imported external Orca
worktrees are never locked.

### 11.2 Retirement, restore, purge

| Tree state on retire | Moved to | Kept |
|---|---|---|
| Clean | `<managed-root>/.trash/<ws-id>/<slug>-<ts>` | Restorable; auto-purged after **14 days** |
| Dirty or unpushed | `<managed-root>/.archive/<ws-id>/<slug>-<ts>` | Until you purge it explicitly after a byte/branch preview |

Disk pressure never deletes anything automatically. Commands:
`cmd_worktree_restore_retired`, `cmd_worktree_preview_purge_retired`,
`cmd_worktree_purge_retired`.

### 11.3 Anchored checkpoints

A checkpoint captures the whole non-ignored working tree through a temporary index (your real
index, `HEAD`, branches and stash are untouched), anchors it with a commit and pins it at
`refs/ferryx/checkpoints/<id>`, so `git gc --prune=now` cannot collect it. Local only; see the
push warning in §6.

### 11.4 `.worktreeinclude` hydration

Put a `.worktreeinclude` in the primary checkout listing gitignore-style relative globs for
untracked local state a new worktree needs:

```text
# copied into every new worktree
node_modules
.env
```

Entries are cloned copy-on-write (`clonefile(2)` on macOS, `FICLONE` on Linux) and fall back to
a streaming copy on Windows, across devices or on non-CoW filesystems. Absolute paths, `..`,
`.git` and negations are rejected; symlinks are never followed; existing files are never
overwritten; the primary checkout is only read.

### 11.5 `gh` setup and PR writes

Install the GitHub CLI and run `gh auth login`. Without it, PR views report
`ToolMissing` or `Unauthenticated` (never "no PR" or "checks passing"); local diff and commit
keep working.

PR writes live in `ipc/github_pr_write.rs` (the read-only `ipc/github_pr.rs` is unchanged) and
use fixed argument arrays only:

```text
gh pr create --repo github.com/<owner>/<name> --head <branch> --base <branch> --title ... --body-file ...
gh pr merge <n> --repo github.com/<owner>/<name> --squash --match-head-commit <sha>
```

Every write is bound to a `WriteConfirmation` whose digest covers repo, head, base, expected
head SHA, action and request id. Hub autonomy (`HubAutonomous`) can never create, merge or land.
A phone caller needs a durable approval for that exact digest. A write whose outcome is unknown
is reported as `OPERATION_OUTCOME_UNKNOWN` and never re-run.

Phone routes (`F-W78-4`): `POST /api/v1/worktrees/land`, `POST /api/v1/github/pr/create` and
`POST /api/v1/github/pr/merge` are mounted on the gateway, reachable only inside the E2E
tunnel, and checked against a fail-closed `CompanionApprovalLedger`.

Approval receipts: `POST /api/v1/approvals/issue` with `{ op, targetDigest, worktreePath }`
(`op` is `land`, `pr_create` or `pr_merge`; the confirmation's own `prCreate` and
`prMergeSquash` are accepted) answers `{ receiptId, op, targetDigest, expiresAtMs }`. A receipt
is bound to the calling device, the op and exactly that confirmation digest, expires after
5 minutes and is consumed by the first write that presents it; `worktreePath` is recorded for
audit only and never resolved. Receipts are kept in `approval-receipts.v1.json` beside the
gateway's auth store. Issuing needs a `Control` device; a loopback browser session also needs
the CSRF header (§12.1). A missing, forged, expired, replayed or mismatched receipt, or a
ledger that cannot be read, is refused with `APPROVAL_RECEIPT_INVALID`.

On the phone, `RemoteGitConfirmSheet` reads the worktree's HEAD, branch and checkout path from
the computer's own worktree listing, shows the confirmation, and on Confirm first requests a
receipt for exactly the digest shown, then sends the write with `approvalReceiptId`. A refused
or lost receipt request sends no write and can simply be retried.

### 11.6 Isolated Land

Land replays the agent branch onto fresh `origin/<base>` in a temporary
`git clone --reference <common-git-dir> --dissociate --no-checkout` under
`<managed-root>/.land-tmp/<id>` (same volume), removed on every exit path. It never reads or
writes the primary checkout's working tree or index. The push is
`git push --atomic origin HEAD:refs/heads/<base>`: never `--force`, never a `+` refspec,
never notes or checkpoint refs. A clean non-fast-forward is re-fetched and replayed at most twice.

PR creation, squash merge and Land are served only by the phone API routes; the desktop has no
commands for them. The desktop registers the checkpoint and custody commands (`cmd_worktree_checkpoint_*`,
`cmd_worktree_restore_retired`, `cmd_worktree_preview_purge_retired`,
`cmd_worktree_purge_retired`). Panes take managed-worktree custody when they spawn and release
it when they exit; at start the daemon releases custody that panes of an earlier run recorded
and never released, and releases nothing when a predecessor that kept sessions cannot list them.

---

## 12. Local browser login and tunnels

### 12.1 Loopback cookie login

The desktop can open the local web client in a browser on the same machine without a PIN:

* A trusted local caller mints a single-use ticket (`POST /api/v1/web-login/ticket`, 60 s, at
  most 256 pending). The ticket travels only in the URL fragment
  (`http://127.0.0.1:<port>/__ferryx/web#ticket=...`); the bootstrap page scrubs it and trades it
  via `POST /__ferryx/web/exchange` for an `HttpOnly; SameSite=Strict` cookie named
  `ferryx_web_session_<port>`, signed with HMAC-SHA256 under a key in
  `<data>/web-login-hmac.json`.
* Sessions expire after **1 hour idle** (sliding, at most 12 h total). Every request must come
  from a loopback peer with a literal loopback `Host`; state-changing requests also need a
  loopback `Origin` and the double-submit `X-Ferryx-Csrf` header (`ferryx_csrf_<port>`).
* **RFC 6265 caveat:** browser cookies are not isolated by port. Any page served from another
  port on `127.0.0.1` shares the cookie jar and can read or overwrite these cookies. The port
  suffix only stops two Ferryx listeners clobbering each other; it is not a security boundary.
* **Instant revocation:** `POST /api/v1/web-login/rotate` (loopback, Bearer token) rotates the
  key and invalidates every browser session at once, without restarting the daemon and without
  touching paired devices.

The gateway mounts these routes (`web_login::web_login_router`).

### 12.2 Preview tickets vs machine forwards

| Target | Constant | Used by | Reaches |
|---|---|---|---|
| `/api/v1/tunnel/tcp/preview` | `PREVIEW_FORWARD_TARGET` | Phone dev-server preview | Literal `127.0.0.1` or `::1` only (no hostnames, no `localhost`, no shorthand IPv4) |
| `/api/v1/tunnel/tcp` | `TCP_FORWARD_TARGET` | `ferryx-cli tunnel`, paired-desktop machine forwards | The generic forward target validation (unchanged) |

Both need a `Machine` + `Control` device (`Mirror` and `View` are refused). A socket ticket
minted for one target is refused on the other.

---

## 13. Desktop shell

* **Tray:** one attention count, fed only by `cmd_notification_set_badge_count`. macOS shows a
  menu-bar title, Windows a tooltip and overlay badge, Linux a StatusNotifier icon or
  `LINUX_INDICATOR_UNAVAILABLE`.
* **Global summon hotkey:** registered through `tauri-plugin-global-shortcut`; refusals come back
  as typed statuses (`WAYLAND_GLOBAL_SHORTCUT_UNSUPPORTED`, `INVALID_ACCELERATOR`,
  `GLOBAL_SHORTCUT_REGISTER_FAILED`, conflict) and never fail start-up.
* **Clipboard:** terminal-originated clipboard reads and writes (OSC 52, OSC 1337, Kitty
  OSC 5522) are always denied in the native terminal, replay and mirror. Explicit Copy/Paste
  keeps working.

The tray is installed during app setup and the global-shortcut plugin is registered there;
`cmd_tray_status` reports the tray state and `cmd_global_hotkey_set` binds the summon hotkey.

On Linux, the IS-20 desktop controls are intentionally offered through the command palette and
keyboard shortcuts rather than as chrome drawn over the native terminal, because GTK offsets
the native terminal's child surface under such overlays. This is a deliberate fallback, not a
missing feature.

---

## 14. Evidence and budget summary

Receipts are the remote gate logs under `.omo/evidence/team-machine-adoption-20261210/` in the
execution checkout (not part of the repository). Figures are copied from them; nothing below is
an estimate.

### 14.1 Quantitative budgets

| Budget | Target | Measured | Receipt |
|---|---|---|---|
| History search, 100,000 indexed messages, warm | p95 `<= 200 ms` | p50 `2.95 ms`, p95 `10.31 ms`, max `75.22 ms` (debug profile, Intel Xeon Gold 6448H) | `task-11-team-machine-adoption-20261210-r3.log`, test `history_index_100k_warm_p95_under_200ms` |
| Pairing QR | EC `M`, version `<= 12`, checked against the encoder's actual matrix version | `pairingQrPayload.test.ts` asserts `QRCode.create(url, { errorCorrectionLevel: "M" }).version` equals the reported version and is `<= 12`; step `T10_TS` 101 passed, 0 failed | `task-10-team-machine-adoption-20261210-r3.log` |

### 14.2 Landed waves

| Wave | Commit | Todos | Verified tests (passed / failed) |
|---|---|---|---|
| 1 | `0365ae75c` | 1–7 | Per-task receipts `task-{1..7}-…-r2.log`; e.g. guard core 22/0, journal 26/0, relay allowlist 6/0 |
| 2 | `c3e09270d` | 8–14 | Per-task receipts `task-{8..14}-…`; worktree suite 165/1, the one failure a pre-existing `chmod 0555` test that fails only as root (re-check scheduled in the final gate) |
| 3 | `1e57c7104` | 15, 16, 18, 21, 25, 33 | Caret verify 215/0, delivery worker 90/0, attribution 13/0 + hooks 15/0 + `why` 7/0, web login 18/0 |
| 4 | `e562c83c6` | 17, 20, 22, 23, 24, 26 | 492 unique passed, 0 failed (`w4-verify-r4.log`) |
| 5 | `558e4ef94` | 19, 27, 28, 29, 30, 32 | 558 unique passed, 0 failed (`w5-verify-r3.log`) |
| 6 | `b1eed85b5` | 31, 34, 35, 36, 38 | 256 unique passed, 0 failed, 1 ignored (`w6-verify-r2.log`) |

### 14.3 Pending final gate

Not yet run, so no figures are claimed:

* The consolidated remote gate for the Wave 7 integration (todos 37, 39, 40). The wiring is in
  this revision; the gate has not run.
* Wave 8 matrices: fault injection (`tm_fault_injection`), security and privacy
  (`tm_security_privacy`), worktree/Land races (`tm_worktree_land_races`), mobile/PWA matrix
  (`tmMobileMatrix.test.tsx`).
* macOS arm64 desktop gate on Codemagic (`clonefile`, sysctl memory pressure, app build).
* Windows host runtime checks, including the PowerShell 5.1 execution-policy caveat (F-W6-6).
* Physical-device checks (Face ID / BiometricPrompt, live APNs delivery), recorded as
  `hardware-unattached` until a provisioned device is attached.
