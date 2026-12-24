# PROJECT KNOWLEDGE BASE

**Generated:** 2026-08-28T15:47:10Z
**Commit:** ac103c2
**Branch:** main

## OVERVIEW
Ferryx: multi-workspace terminal and Git worktree manager with desktop and remote web clients.
Rust Tauri v2 + Tokio headless daemon + Axum gateway + libghostty-vt/WGPU native terminal; React + TypeScript hook-based workspace state and native surface bridge.

## STRUCTURE
```
ferryx/
├── src-tauri/          # Rust backend: headless PTY daemon, Tauri IPC, Axum remote server
│   ├── src/daemon/    # UDS protocol v6 daemon; macOS launchd agent owns its lifetime
│   ├── src/ipc/       # Tauri command handlers, run_blocking, 20-byte binary stream framing
│   ├── src/remote/    # Axum gateway, device tokens, active desktop session lock
│   ├── src/terminal/  # PTY readers, output hub (RawLog ring + RetainedHistory + screen mirror), Ghostty config
│   ├── src/native_terminal/ # libghostty-vt FFI and WGPU child view rendering engine
│   ├── src/worktree/  # Git worktree isolation in .ferryx-worktrees/ with root jail (naming.rs)
│   └── src/notification/ # OS notification dispatch, Rodio audio player, Dock badge sync
└── ui/                 # React frontend (Tauri desktop app & standalone remote web client)
    ├── src/components/ # Workspaces, settings modals, and DnD pane split overlays
    ├── src/lib/        # Tauri IPC bridges, native surface lifecycle and transport
    └── src/state/      # React workspace hook, binary pane split trees, layout restoration
```

## WHERE TO LOOK
| Task | Location | Notes |
|------|----------|-------|
| Headless PTY Daemon & Sockets | `src-tauri/src/daemon/` | UDS v6 server at `/tmp/ferryx-{uid}/daemon.sock`, flock sync |
| Binary IPC & Command Layer | `src-tauri/src/ipc/` | Typed Tauri commands, 20-byte stream headers, `run_blocking` |
| Remote Gateway & Auth | `src-tauri/src/remote/` | Axum server, account and SSH machine grants, 6-digit code only for a browser on this machine's own gateway, active desktop session lock |
| Cloud Host Sandboxes | `src-tauri/src/cloud_host/` | 6 provider adapters, pinned omo bootstrap, catalog/reaper, relay slots, `ferryx-cli cloud` |
| Terminal Output Hub & PTY | `src-tauri/src/terminal/` | `portable-pty`, per-session heap `RawLog` recovery ring (512 KiB, `ReplayGap`), `RetainedHistory`, one `ScreenMirror` |
| PTY Keeper (retired) | `crates/ferryx-ptykeeper/`, `src-tauri/src/daemon/keeper_*.rs` | No longer shipped or installed. Kept only for `daemon::keeper_adopt`, which moves the PTYs a still-running keeper owns into the daemon over SCM_RIGHTS at startup, and for the `RawLog` record format |
| SSH Remote Scope | `src-tauri/src/ferryx_scope/ssh/` | Agent hook/guard and git hook/shim staging for SSH targets, plus the drain client for helpers older builds left running; no remote helper is installed |
| Hub Runtime | `src-tauri/src/hub_runtime.rs` | Supervisor hub; a stopped hub stays parked until `hub start` or a supervisor surface opens it |
| CPU/Memory Perf Gate | `scripts/perf/perf-gate.mjs` | idle/busy/gui scenarios, `--compare` against baselines; see `docs/perf/README.md` |
| Native Terminal Engine | `src-tauri/src/native_terminal/` | `libghostty-vt` FFI, WGPU child view rendering across OS targets |
| Worktree Git Management | `src-tauri/src/worktree/` | `<prefix>/<ws-id>/<slug>` branch allocation (`naming.rs`), root jail safety |
| Split Crates | `crates/ferryx-{foundation,remote-chat,browser,vault,cloud-host}` | Extracted from `src-tauri`, which re-exports them at the old module paths; listed in `crates/split-crates.txt` |
| Native OS Notifications | `src-tauri/src/notification/` | Rodio audio cues, macOS Cocoa Dock badges, preflight checks |
| UI Component Hierarchy | `ui/src/components/` | Multi-pane split views, DnD tab transplants, native surface canvas bridge |
| UI IPC & Output Scheduling | `ui/src/lib/` | Native terminal lifecycle, PTY event bus and transport, IPC error mapping |
| Workspace State & Layouts | `ui/src/state/` | React reducer store, binary pane trees, layout serialization, HMR retention |
| UI Desktop vs Remote Entry | `ui/src/main.tsx` | Checks `window.__TAURI_INTERNALS__` to load Desktop vs RemoteApp |

## CODE MAP
| Symbol | Type | Location | Refs | Role |
|--------|------|----------|------|------|
| `terminalEvents` | Module | `ui/src/lib/terminalEvents.ts` | High | Multiplexes terminal events and output backlog |
| `nativeTerminalLifecycle` | Module | `ui/src/lib/nativeTerminalLifecycle.ts` | High | Manages native terminal surface attachment and visibility |
| `useWorkspaceStore` | Hook | `ui/src/state/workspaceStore.ts` | High | React reducer for binary pane split trees and session IDs |
| `TerminalOutputHub` | Struct | `src-tauri/src/terminal/output_hub.rs` | High | Sequences each PTY chunk into the session's `RawLog` ring, `RetainedHistory` and `ScreenMirror`; fans it out as `Bytes` |
| `run_blocking` | Function | `src-tauri/src/ipc/` | High | Spawns synchronous disk/git operations onto dedicated blocking threads |

## CONVENTIONS
- **Cross-Platform Premise**: Every implementation must assume cross-platform execution (macOS, Windows, Linux). Never land macOS-only input/IME/shell paths without a portable abstraction; platform-specific code must be isolated behind explicit platform modules with working fallbacks on all other targets.
- **Storage Keys**: Use canonical `ferryx.*` key prefix; auto-migrates legacy `rorca.*` and `orca.*` keys on read.
- **Thread Safety**: All synchronous disk I/O, Git subprocesses, and OS dialogs must run via `crate::ipc::run_blocking`.
- **Identity Triad**: Strict separation between visual `leafId`, frontend `sessionId`, and daemon `backendSessionId`.
- **Worktree Isolation**: Managed worktrees reside in `.ferryx-worktrees/<ws-id>/<slug>` on branch `<prefix>/<ws-id>/<slug>`, where `<prefix>` defaults to `ferryx` and is configurable per repo in `<data>/worktree-settings.json` (`cmd_worktree_settings_get/set`). `crates/ferryx-foundation/src/worktree_naming.rs` is the single source of these names; never hardcode them elsewhere. A repo that already has `.orca-worktrees` keeps the `orca` prefix and dir unless the user sets a prefix. Every parser also accepts the legacy `.orca-worktrees` dir, the `orca/` prefix and the old SSH `.orca-worktrees/wt-<slug>` layout; existing worktrees and branches are never moved or renamed.
- **Agent Worktree Location (dev/verify checkouts)**: Every throwaway checkout an agent creates for development, verification, gates, or QA must be a `git worktree` of the host's canonical clone under ONE fixed root per host, never a loose copy or extracted tarball in `$HOME`, `/tmp`, `%TEMP%`, or ad-hoc names (`ferryx-*-2026xxxx`, `task*`, `wt-*`, `herdr-*`, `plv-*`, `fx-*`):
  | Host | Canonical clone | Worktree root | Cargo target |
  |------|-----------------|---------------|--------------|
  | macOS (this Mac) | `/Volumes/T9-Mac/project/ferryx` | `/Volumes/T9-Mac/project/ferryx-wt/<slug>` | shared `src-tauri/target` or `/tmp/ferryx-<slug>-target` |
  | omarchy (Linux) | `~/code/ferryx` | `~/code/ferryx-wt/<slug>` | `~/code/ferryx-wt/.target` (shared) |
  | maho-win (Windows) | `C:\Users\sook\ferryx` | `C:\Users\sook\ferryx-wt\<slug>` | `C:\Users\sook\ferryx-wt\.target` (shared) |
  - Create with `git -C <canonical> worktree add <root>/<slug> <rev>`; `<slug>` is `<topic>-<yyyymmdd>` (lowercase, `-` only). Create the canonical clone first if it is missing.
  - Remove when the task ends (pass or fail): `git -C <canonical> worktree remove --force <root>/<slug>` then `git -C <canonical> worktree prune`. Delete per-worktree cargo targets with it. Keep logs/evidence only under `<root>/.evidence/<slug>`.
  - Release builds stay in `~/ferryx-releases/` (managed by the release runbook); the relay UI stays in `~/ferryx-relay-web` on omarchy (referenced by `ferryx-relay.service`). Neither is a worktree root.
  - Never leave a worktree behind at the end of a session; before finishing, run `git -C <canonical> worktree list` on every host you touched and report what remains.
- **Build Host Selection (remote builds/tests/gates)**: Run every cargo/bun build, test, or gate on a remote host through `scripts/build-remote.sh <slug> -- <command...>` from the canonical clone on this Mac: it picks the host with `scripts/pick-build-host.sh`, claims it, runs the command there and releases the claim when it ends. Never default to a fixed host. The roster is **not** in this repo: it lives in `~/.config/ferryx/build-hosts` (override with `FERRYX_BUILD_HOSTS_FILE`), one host per line as `<name> <transport> <target>` with transports `ssh-unix`, `ssh-darwin`, `ssh-win32`, `instabox`, `relay`, `codespace` and `cloud`. A `<name> codespace <owner/repo> [machine=<type>] [idle=30m] [retention=24h]` line is one reused GitHub codespace (display name `<name>`, default `premiumLinux`) that `build-remote.sh` creates and provisions on first use, reaches through `gh codespace ssh` and stops after every run; the picker probes it only while it is running, ranks it below any idle machine of the same priority (it spends the account's monthly Codespaces core-hours), and `gh` needs the `codespace` scope. With no roster the picker exits 4 and says so. It prints the least-loaded idle host (load/core < 0.5, free RAM >= 8 GB, free disk >= 15 GB, no cargo/rustc/zig running). `--os <linux|darwin|windows>` (or `FERRYX_BUILD_OS`; `win32` is accepted for windows; `scripts/build-remote.sh --os` forwards it) considers only hosts of that OS - `ssh-unix`/`instabox`/`cloud`/`codespace` are linux, `ssh-darwin` darwin, `ssh-win32` windows, a `relay` line is asked `uname -s` through `ferryx-cli exec`, an `os=<os>` roster field overrides the transport on any line, and a line whose OS stays unknown is skipped - so a high-priority host cannot starve the other OSes; `FERRYX_BUILD_NO_CLOUD=1` skips cloud lines; use it instead of a subset roster, and expect exit 3 when no host of that OS is idle. A brand-new Arch/Omarchy Linux host is prepared with `scripts/provision-linux-build-host.sh` (pacman deps, rust 1.100.1, bun, zig 0.17.0, canonical clone, ghostty submodule, FFmpeg SDK, `ui/dist`, and the `~/bin/fx-run` systemd runner).
  - The picked host is claimed in `/tmp/ferryx-build-host-locks/<host>` as `pid <owner>`, and other sessions skip it for exactly as long as that owner process lives. A claim always names a live owner: the picker refuses to claim (exit 2) without `FERRYX_BUILD_OWNER_PID` set to a live pid, and `build-remote.sh` passes its own. There are no wall-clock leases, so no claim can outlive the build that took it and nobody ever has to ask who holds a host: a live owner pid is the answer. To end a pid claim early, `FERRYX_BUILD_OWNER_PID=<pid> scripts/pick-build-host.sh --release <host>`. An `until <epoch>` lease is only ever written by an older picker; it is honoured until it runs out, and `--release <host> --lease <epoch>` still ends one.
  - A remote command that outlives its driver (a killed or signalled `build-remote.sh`, a dropped link, a missing exit marker) is tracked on the host, not through the claim: `build-remote.sh` runs every command under a heartbeat that rewrites `/tmp/ferryx-build-runs/<claim>` (Windows: `%TEMP%\ferryx-build-runs`) every 20 s while the command runs and removes it when it ends. The picker's probe reads those files on the host; a slot whose heartbeat is younger than 90 s is busy for every picker on every machine (`<host>: busy (remote run still alive: ...)`), and an older one is deleted as dead. So `build-remote.sh` always releases its claim when it exits.
  - The claim file keeps its two-field format (`pid <pid>` or `until <epoch>`) so an older picker reads a claim written here as held. Claims made by this code are written via an exclusive hard link, so two runs of *this* code cannot both win a host, and a claim is never removed by name: it is taken away by `mv` under a per-host guard (`.guard`, a hard link whose contents are the holder's pid) and only after a re-read proves it is still the one the caller means to remove, so a release cannot drop a claim a concurrent run installed in the same instant. **Host exclusivity is not established against an older picker**: it checks the lock and then writes it with a truncating redirect and an unconditional `rm`, so it can still replace or remove a live claim at any moment. No check in these scripts closes that, and a single session must not treat a host as safely exclusive while an unpatched picker may be sharing it. A claim that cannot be read or parsed is treated as held, never free, and only becomes reapable after `FERRYX_BUILD_CLAIM_GRACE` seconds (default 120); a pid claim whose owner died waits out the same window. Only an acquire that wants the host reaps those states; a release never does. `--release` removes a claim only when its `pid` field is the caller's own pid or, with `--lease <epoch>`, when it is exactly the `until <epoch>` lease the caller was handed; an ownerless `--release` (`-`) otherwise removes only an `until` lease whose time has passed - a live claim, a dead owner's pid claim, and an unparsable claim all exit 5. `--force` is still accepted and changes none of that. `scripts/build-remote.sh` owns its claim for its process lifetime and releases it on every exit path, including INT/TERM/HUP and a missing exit marker (the heartbeat above covers a command still running), and a release that refuses is reported as exit 5/1 rather than discarded. Exit 5 means the claim is not yours; do not force it.
  - A roster line may add `slots=<n>` (default 1; `slots=1` behaves exactly as before) so one large host runs up to n builds at once. Slot 1 keeps the `<host>` claim file an older picker reads and is filled first; slot k>1 is `<host>@<k>`, each slot with its own guard and the same acquire/release rules. While any slot holds a live claim or a fresh remote heartbeat, the host stays eligible for a free slot whatever its load and running cargo/rustc/zig (one build saturates every core, so any load gate would block the second slot) as long as the RAM/disk floors hold; with no live claim the idle checks above apply. stdout is still only the host name and stderr names the slot. `--release <host>` (pid, or `--lease <epoch>` for an older picker's lease) removes only the caller's own slot. `scripts/build-remote.sh` holds and releases whichever slot it got, exports `FERRYX_BUILD_HOST`, `FERRYX_BUILD_CLAIM`, `FERRYX_BUILD_SLOT` (1..n), and defaults `CARGO_TARGET_DIR` to `<worktree-root>/.target-slot-$FERRYX_BUILD_SLOT` (unless the caller sets `CARGO_TARGET_DIR` or `FERRYX_SLOT_TARGET=0`) so concurrent slots never contend on `.cargo-lock` while sharing `~/.cache/sccache` via `sccache-wrap`. Never clear `RUSTC_WRAPPER=` to work around `sccache`: `scripts/sccache/sccache-wrap` probes S3 with a 1 s timeout, falls back automatically to local disk cache when S3 is unreachable, and fails open to direct `rustc` if `sccache` itself cannot start. When running targeted `ferryx-hub` unit tests, pass `--lib` (`cargo test --manifest-path crates/ferryx-hub/Cargo.toml --lib -- <filter>`) so Cargo links only the library test binary instead of all 10 crate binaries.
  - Cloud sandboxes are the automatic fallback, not a question for the user: a roster line `<name> cloud <provider> slots=<n>` (provider = a configured `ferryx-cli cloud` provider such as `daytona`, `blaxel`, `e2b`, or `auto`) is never probed and is picked only when no real host is idle, first configured line in roster order, at most `<n>` boxes at once. An optional `cli=<path>` (or `FERRYX_CLI`) names the `ferryx-cli` to drive it; a build older than the `cloud exec` dispatch fix is refused, not handed a box. `scripts/build-remote.sh` then acquires a fresh box, provisions it with `scripts/lib/linux-build-provision.sh` (shared with `build-on-sbx.sh`), clones the pushed revision (`FERRYX_BUILD_REV`, default `HEAD`; an unpushed revision is refused) to `~/code/ferryx`, runs the command from `~` detached while streaming its log, and deletes the box on every exit path. Boxes are Linux only and small (measured 2026-12-13: Daytona at most 4 vCPU / 8 GB / 10 GB disk, Blaxel at most 4 GB RAM, E2B's default template 2 vCPU / 512 MB and one hour per box), and at the current account tiers none of them finishes a Ferryx cargo build (Daytona's egress allowlist blocks `deps.files.ghostty.org`, E2B's base box runs out of memory, Blaxel's disk is carved from its 4 GB RAM quota), so keep cloud lines out of the roster until a provider is sized and opened up for it.
  - maho-mac runs one Ferryx build at a time, enforced on the host: `scripts/lib/cargo-host-lock.pl` stands in for `~/.cargo/bin/cargo` there, so a build started over ssh or `ferryx-cli exec` waits for the running one (`FERRYX_BUILD_LOCK_WAIT`, default 7200 s) and then exits 75. `~/.local/bin/ferryx-build-lock status` names the owner. Never call a toolchain's cargo by path or through `rustup run` there; that skips the lock. Its roster line stays `slots=1`.
  - Exit code 3 means no idle host (of the requested OS, with `--os`) and no free cloud slot: wait and retry, or ask the user before using paid XenoBox. Never start a second build on a host the picker reported as busy or claimed.
- **Every Build Uses sccache**: every cargo build, check, test and clippy - local hosts, `scripts/build-remote.sh` on every transport (ssh-unix/darwin, ssh-win32, instabox, relay, cloud), `build-on-sbx.sh`, `xenobox-gate.sh` and every CI job that compiles Rust - compiles through sccache 0.21.0. `build-remote.sh` runs `scripts/sccache/ensure-host.sh` on the host first (it installs or refreshes `~/.local/bin/sccache-wrap` through `install-host.sh` and replaces `~/.config/sccache/s3.env` with this Mac's over stdin when it differs), exports `RUSTC_WRAPPER` from `sccache-wrap --fx-env` (the wrapper on Linux/macOS; `sccache.exe` plus the wrapper's chosen settings on Windows, where cargo cannot run a shell wrapper), refuses to build with exit 6 when the setup fails, and ends each run with the cache location, the run's requests/hits/misses, and a WARNING when a host configured for S3 fell back to its local disk cache. The shared cache is the Cloudflare R2 bucket `ferryx-sccache` over TLS (region `auto`, key prefix `ferryx-v2`, 30-day expiry); `sccache-wrap` defaults to it whenever `s3.env` holds the bucket token (`AWS_ACCESS_KEY_ID`/`AWS_SECRET_ACCESS_KEY`), and the canonical token file on this Mac is `~/.config/ferryx/r2-sccache.env`. Keys only match across hosts on the same rustc release, so `rust-toolchain.toml` pins one (1.100.1) for every host, CI job and XenoBox run; rustup installs it on first use. Bump it there and in the explicit pins (`.github/workflows`, `codemagic.yaml`, `scripts/provision-linux-build-host.sh`, `scripts/lib/linux-build-provision.sh`, `scripts/farm-test/lib.sh`) together. CI uses `.github/actions/configure-sccache`. Never set `RUSTC_WRAPPER=`, `CARGO_BUILD_RUSTC_WRAPPER=` or `FERRYX_SCCACHE_DISABLE=1` to bypass it; a broken cache is fixed, not skipped (the wrapper already fails open on its own when S3 is unreachable). Release scripts keep the host's configured wrapper and do not export one (`release-platforms.test.mjs`).
- **XenoBox Is For macOS Checks Only**: XenoBox (GitHub Actions label `xenobox-macos-latest`, prepaid per-minute wallet) serves GitHub organizations only, so a `runs-on: xenobox-*` job on `Indosaram/ferryx` (a personal account) queues forever; never add one there. Every XenoBox run goes through `scripts/xenobox-gate.sh <slug> <rev> -- <command...>` (or `--script <file>`): it checks the `Project-Maho` wallet with `box status` and refuses with exit 8 below `--min-minutes` (default 90), pushes one gate commit to `ci/xenobox-<slug>` on the single private mirror `Project-Maho/ferryx-rdgate` (never a new repo per lane: the runner's cargo target cache and actions cache are per repo), watches it with `gh run view` every 60 s or more, downloads the log and artifacts, and deletes the branch on every exit path. The gate commit keeps `<rev>`'s tree, drops its workflows and adds `.github/workflows/xenobox-gate.yml` plus `.xenobox-gate/command.sh`, so lanes never write workflows. The workflow sets up `rust-toolchain.toml`'s rustc, Zig 0.17.0, Bun, submodules, the FFmpeg SDK, ghostty's pinned zig packages (`scripts/zig-prefetch.sh` downloads them with curl into `zig-pkg/<hash>`, cached on the submodule revision, because the runner's egress proxy answers zig's own fetch with HTTP 501), the shared R2 sccache (failing when credentials exist but the job is not on S3) and a cargo target cache keyed on the lockfiles. When the wallet runs dry XenoBox force-cancels the run with only "The run was canceled forcefully by @xenobox-dev[bot]"; the script re-checks the wallet and exits 9 (wallet exhausted, top up at https://xenobox.dev/console). The XenoCI CLI/API (`xenocast`, `box exec`) is retired (HTTP 410). Use XenoBox only for checks that need macOS and no idle `darwin` build host is available; ask the user before spending.
- **Binary Stream Framing**: 20-byte fixed header; stream pumps coalesce bursts (`10ms` interval or `32KB` max). This is the Tauri IPC framing (`src-tauri/src/ipc/`). Daemon attach streams have their own 20-byte binary frame, used only after `AttachOk` acknowledges `binaryOutput` (see `src-tauri/src/daemon/AGENTS.md`).
- **macOS Is arm64 Only**: Every macOS app, CLI and FFmpeg build targets `aarch64-apple-darwin` only. Never build `x86_64-apple-darwin` or `universal-apple-darwin` app/CLI slices and never `lipo` them together, in releases, local notarized builds or ad-hoc build scripts. The only x86_64 macOS artifact is the release asset `ferryx-cli-darwin-amd64` (a thin x86_64 `ferryx-cli` built without `remote-desktop`, since an x86_64 FFmpeg build stays forbidden, and signed with the same Developer ID), which serves Intel Macs reached over SSH. No remote helper is bundled any more.
- **Remote Desktop Is Default**: `remote-desktop` (`crates/ferryx-rd`) is in `src-tauri` default features and links LGPL FFmpeg 9 via `FFMPEG_DIR` (`.cargo/config.toml` → `src-tauri/resources/ffmpeg/sdk`, filled by `bun scripts/fetch-ffmpeg.mjs` from the sha256-pinned `pin.json` `sdk` prerelease). Headless bins (`ferryx-cli`, `ferryx-relay`, `ferryx-account`) always build with `--no-default-features`; `ferryx-relay` and `ferryx-account` also need `--features server` (their `required-features`), which keeps them out of the desktop bundle. Never ship GPL/nonfree/OpenH264 FFmpeg; release hosts build FFmpeg from source via `scripts/build-ffmpeg-lgpl.sh`.
- **One-Shot Commands on a Paired or Relay Host**: run them with `ferryx-cli exec --host <id> -n -- <cmd>` (`execV1` over the paired end-to-end tunnel). It spawns one child without a PTY, so stdin is not a terminal, and it exits with the remote command's own status (255 when the connection is lost before the exit). Use terminal panes only for interactive TUIs.

## OUTPUT PATH & EFFICIENCY
The cpu-mem efficiency overhaul (plan `cpu-mem-efficiency-overhaul-20261209`) shaped the terminal
output path. `docs/perf/README.md` has the details and the measurements.
- **One parse per session in the daemon**: `ScreenMirror` is the only daemon-side libghostty
  instance per session. Full attaches, `SubscribeGrid` frames (`gridFramesV1`), titles and the agent
  observer all read it; never add a second private parser for a session.
- **RawLog everywhere**: the hub's recovery ring is a heap `RawLog` from `ferryx-ptykeeper`. A
  session adopted from a retired keeper uses the same record format in shared memory. `RetainedHistory` is separate
  and keeps the longer history a full replay uses.
- **Binary attach streams**: clients send `Attach { binaryOutput: true }`, and the stream switches
  to binary frames only when `AttachOk` echoes it. Older daemons and legacy-peer routes stay on
  JSON + base64. This needed no protocol version bump.
- **Keeper fd handoff (macOS, sessions an earlier build spawned on the retired keeper)**: with
  `fd-handoff-v1` the daemon gets a duplicate of the PTY master
  (`ACQUIRE_PTY`) and appends every read to the keeper's shared-memory `RawLog` before using it,
  so output does not cross the keeper socket and a daemon crash loses at most one read, which is
  reported as a gap. Without it the daemon pages the log with `REPLAY`.
- **No `ps` forks**: foreground detection lists processes in process (`terminal/foreground/`).
- **Hub lazy start**: a hub the owner stopped is parked; only `control.sock` runs until
  `hub start` or a supervisor surface needs it.
- **Remote desktop lazy start**: daemon boot never starts the in-process remote desktop host
  or probes a display. The first `pair`, `pair_local` or stream request starts it; on Windows
  that request alone retries the DXGI output probe with backoff for up to 20 s.
- **Measure, do not guess**: run `scripts/perf/perf-gate.mjs` on the same host and build profile
  for both sides of a comparison.

## ANTI-PATTERNS (THIS PROJECT)
- NEVER execute synchronous disk I/O or git commands on async Tokio runtime threads; use `run_blocking`.
- NEVER allow worktree paths outside the repository root jail (`WorktreeIdentity`).
- NEVER destroy daemon PTY processes or unmount native surfaces during pane drag-and-drop or Vite HMR.
- NEVER forcibly restart or kill the background daemon (`ferryx --daemon`) when building a release, replacing the app bundle, or launching the new application unless strictly necessary (e.g. an incompatible daemon protocol version mismatch). The daemon owns all PTY master file descriptors; terminating it immediately kills all active terminal sessions and running agent workflows.
- NEVER hardcode legacy storage prefixes (`orca.*`, `rorca.*`); use `ferryx.*` from `ui/src/lib/storageKeys.ts`.
- NEVER match backend IPC errors with regex string matching; parse structured `{ code, message, details }`.
- NEVER leave native child webviews unmasked during active tab/pane drag gestures.
- NEVER discard, revert, or overwrite uncommitted working-tree changes that your own session did not author — check `git status` / `git diff` first; any uncommitted diff is another session's live work. Forbidden: `git reset --hard`, `git checkout -- <path>` / `git restore <path>`, `git clean`, `git stash`, or rewriting a file back to its HEAD version to "clean up".
- NEVER edit a file from a stale in-memory copy; re-read it immediately before editing so you do not silently clobber changes another session just wrote.

## UNCOMMITTED WORK SAFETY (MULTI-SESSION)
Multiple agent sessions may share this single working tree at the same time. Uncommitted changes belong to whichever session produced them and must survive until their author (or the user) commits or discards them.

1. **Survey before you touch anything.** Run `git status` and `git diff` at session start and before each write phase. Treat every dirty file you did not author in THIS session as another session's active work — read-only.
2. **No destructive git ops while the tree is dirty with foreign work.** `git reset`, `git restore/checkout -- <path>`, `git stash`, `git clean`, and branch switches that would drop changes are forbidden unless the user explicitly asks and the affected files are yours.
3. **Re-read before edit; re-verify after edit.** After any write, confirm your change landed (`rg` the exact lines). If a later check shows your fix vanished, assume a concurrent session reverted it — re-apply and report, do not assume the user is wrong.
4. **Conflicts resolve forward, not backward.** If uncommitted foreign work conflicts with your change, layer your edit on top of the current file content or wait/ask the user. Never resolve a conflict by restoring the HEAD version.
5. **Report risk.** When you finish work that lives uncommitted in a shared tree, tell the user it is uncommitted and vulnerable to concurrent sessions, and offer to commit.

## UNIQUE STYLES
- **Dual Launch Modes**: CLI `--daemon` runs headless Tokio daemon (emits `FERRYX_DAEMON_READY`); GUI attaches via UDS.
- **Dual Runtime Frontend**: `ui/src/main.tsx` dynamically routes to `App.tsx` (Tauri desktop) or `RemoteApp.tsx` (web/mobile).
- **Hardware-Accelerated Native Terminal**: `libghostty-vt` with WGPU child surfaces (`NSView`/`HWND`/`XSubwindow`/`wl_subsurface`).
- **Active Desktop Lock**: Axum WebSocket endpoint binds to current desktop session; switching focus disconnects remote client.

## COMMANDS
JS/TS runs on Bun only: never invoke `node`, `npx`, `npm`, or `NODE_OPTIONS`. Use `bun install`, `bun run`, `bunx`, and run Node-shebang tools on the Bun runtime with `bun --bun <tool>` (the `ui` scripts already do this).

```bash
# Frontend Dev / Build / Test
bun run --cwd ui dev
bun run --cwd ui build
bun run --cwd ui test

# Backend Desktop Dev / Build / Test
# Never run these on the MacBook Pro (Indoui-MacBookPro-3): it is not a build host and cargo there is blocked.
# Run them through scripts/build-remote.sh <slug> -- <command> (maho-mac etc.) or scripts/farm-test.sh (GitHub Actions).
cd src-tauri && cargo tauri dev
bun scripts/fetch-ffmpeg.mjs   # once per clone: LGPL FFmpeg 9 SDK for the default remote-desktop feature
cargo check --manifest-path src-tauri/Cargo.toml
cargo test --manifest-path src-tauri/Cargo.toml --lib

# Run Headless PTY Daemon
cargo run --manifest-path src-tauri/Cargo.toml -- --daemon
```

## REMOTE BUILDS: GITHUB ACTIONS FARM-TEST

When a Linux/macOS/Windows cargo check or test should fan out onto fresh GitHub-hosted runners (using this repository's own `.github/workflows/farm-test.yml` and shared S3 `sccache`), dispatch through `scripts/farm-test.sh`:

```bash
# Run a targeted check/test on a fresh GitHub-hosted runner (each call is its own runner)
scripts/farm-test.sh --ref main -- 'cargo test --manifest-path src-tauri/Cargo.toml --lib -- daemon::session_service'
scripts/farm-test.sh --ref wip/my-branch --detach -- 'cargo check --manifest-path crates/ferryx-rd/ferryx-rd-proto/Cargo.toml'
scripts/farm-test.sh --attach <RUN_ID>
```

- Workflow: `.github/workflows/farm-test.yml` (`workflow_dispatch`, `permissions: contents: read`; reads `vars.SCCACHE_S3_ENDPOINT`, `secrets.SCCACHE_S3_ACCESS_KEY_ID`, `secrets.SCCACHE_S3_SECRET_ACCESS_KEY`).
- Recipes: `scripts/farm-test/{lib.sh,ferryx-test.sh,ferryx-build.sh}` (sets up swap/SDK cleanup, Zig `0.17.0`, Bun, Tauri/PipeWire/FFmpeg Linux deps); the workflow sets up `sccache` through `.github/actions/configure-sccache` on every OS and fails without the shared bucket.
- Host `sccache` setup: `scripts/sccache/{install-host.sh,sccache-wrap,s3.toml}` (expects `~/.config/sccache/s3.env` with the R2 bucket token, never committed).

Linux build facts that cost a full experiment to learn — apply them when a remote build fails:

- **Disk is the real limit.** `crate-type = ["staticlib", "cdylib", "rlib"]` builds `libferryx_lib.a` at several GB and fills a 119 GB disk. Set `CARGO_PROFILE_DEV_DEBUG=0` and, on small disks, reduce `crate-type` to `["rlib"]`.
- **System deps beyond the CI list:** `libpipewire-0.3-dev libspa-0.2-dev` (libspa-sys), `libclang-dev clang` (bindgen), and the ffmpeg dev packages. On Debian multiarch, ffmpeg headers live under `/usr/include/x86_64-linux-gnu/`; symlink `libav*`/`libsw*` into `/usr/include/` if bindgen reports them missing.
- **Zig 0.17.0 is required** (`REQUIRED_ZIG_VERSION`). Match it exactly; a partial version prefix also fails.
- **Never delete `.git`.** `build_ghostty.rs` verifies the ghostty submodule SHA with `git rev-parse HEAD`, so a `.git`-less checkout fails with `Failed to resolve git HEAD in submodule`.
- **Remote builds only see GitHub HEAD.** Uncommitted local edits and untracked files are not included.

## GATES, SPLIT CRATES & BUILD HOST DISK
### Gate preflight and split crates
- `scripts/build-remote.sh` and `scripts/farm-test.sh` run rustfmt first (exit 10), then `cargo check` with tests (exit 11), before an expensive cargo test. `FERRYX_PREFLIGHT_CHECK=auto|always|never` controls the check; `--no-preflight` or `FERRYX_NO_PREFLIGHT=1` skips both.
- `crates/split-crates.txt` lists the crates split out of `src-tauri`. Each has its own `[workspace]` and a committed lockfile; `.gitignore` ignores `Cargo.lock`, so add a new one with `git add -f`. Never move them under one workspace root: with equal metadata hashes in a shared target, cargo can run another worktree's build.
- A split keeps `cargo check` of `src-tauri` about as slow as before (any real edit re-checks `ferryx_lib`), so after an edit in a split crate, run that crate's own tests first: `cargo test --locked --manifest-path crates/<crate>/Cargo.toml` (measured on nirvana-build after a one-function edit: 1.5-4 s to rebuild, against about 103 s for the `src-tauri --lib` test build). `src-tauri --lib` no longer contains them, so a full gate runs both.

### Test fleet
- `bun scripts/test-fleet/fleet.mjs --ref <rev> [--os linux|darwin|windows] [--shards 24] [--gha 6] [--hosts 1] [--host-shards 8]` runs the whole `src-tauri --lib` suite on hosted runners and our build hosts at once. The revision must be pushed.
- GitHub compiles the test binary once and hands it to its runners; every build host compiles its own, because the binary embeds source paths and links that machine's libraries. Hosts go through `build-remote.sh`, so claims and sccache apply as usual.
- PASS means every listed test ran exactly once and none failed. Shards of a lost machine are run again once; a failed test is not retried. A test still running after ten minutes is recorded as failed (`STUCK` in the log) and the rest of its shard continues. Results and logs are in `~/.cache/test-fleet/<run>`.
- The renderer (real GPU) and omo CLI tests that `ci-native-tests.sh` skips are skipped here too. Integration tests and the split crates are not covered.

### Batch gate
- Merge several finished branches and gate once: repeat `--ref <branch>` (`--base`, default `origin/main`). The merge happens in a throwaway worktree and `ci/*` ref. Exit 12: merge conflict. Exit 13: worktree setup failed and the command did not run. `--attribute` reruns each ref alone after a failure.
- An unfiltered `src-tauri --lib` run goes to a real host through `build-remote.sh`; hosted runners die on it. Use `farm-test.sh` for checks and filtered tests.

### Build host disk
- `ferryx-disk-janitor.timer` runs every 2 hours on each Linux build host and is installed by `provision-linux-build-host.sh` and `build-remote.sh`. `DRY_RUN=1` lists without deleting. It keeps targets in use, and worktrees with changes or commits missing from the remote.
- Every worktree adds its own incremental variant of a crate to a shared target, so each crate keeps only its 2 newest (1 below 30 GB free), regardless of age.
- The shared target records which checkout built it last; a run from another checkout recompiles the in-root crates and reruns their build scripts.
- Cargo always runs through `sccache-wrap` on Linux and macOS, even when a command exports a bare `sccache`. Not covered: Windows and `cargo --config build.rustc-wrapper`.

## LOCAL RELEASES
- Releases are local-only: GitHub Actions may run pull-request checks, while the site deploys
  separately to Cloudflare Workers; hosted workflows must
  never build, sign, assemble, or publish release artifacts. This boundary is enforced from
  source by `scripts/release-workflow-policy.mjs`.
- Use [`docs/releases/LOCAL_RELEASE_RUNBOOK.md`](docs/releases/LOCAL_RELEASE_RUNBOOK.md) as the
  canonical CLI and safety procedure. Never substitute a tag-triggered or manually dispatched
  hosted release workflow.

## NOTES
- Headless daemon UDS socket lives at `/tmp/ferryx-{uid}/daemon.sock` (`-dev` suffix for debug builds), locked with `flock`.
- For one release the daemon also serves the pre-rename `/tmp/rorca-{uid}/daemon.sock` (same
  protocol, 0600 socket in a 0700 dir, guarded by that dir's `daemon.lock`) so older GUIs still
  connect, and new clients fall back to it when only a pre-rename daemon is running. Under a
  `FERRYX_RUNTIME_DIR` override the legacy dir exists only if `FERRYX_LEGACY_RUNTIME_DIR` names
  one. Remove `get_legacy_runtime_dir` and its callers in the release after.
- For one release after `remove-ssh-remote-helper` the tree keeps three retirement paths, each
  for peers an older build left running: the SSH helper drain client
  (`ssh/helper_setup.rs` `drain_idle_helpers`, `ferryx_scope/ssh/hygiene.rs` `drain`), the
  legacy helper mux codec in `ssh/mux_client.rs`, and keeper adoption (`daemon/keeper_adopt.rs`
  with the other `daemon/keeper_*` modules, the keeper rollback refusal in `daemon/rollback.rs`,
  `crates/ferryx-ptykeeper` and the keeper rollback floor in `scripts/lib/release-keeper.mjs`).
  Remove all of them in the release after, except `ferryx_ptykeeper::rawlog`: `terminal/output_hub.rs`
  uses it as the ring record format, so move it into `src-tauri` before the crate goes.
- PTY ring buffer overflow emits `ReplayGap` to signal terminal re-sync requirements.
