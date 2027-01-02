# Ferryx Remaining-Issues Remediation & 2027 Competitive Parity Plan

- **Date:** 2027-01-02
- **Baseline:** `main` @ `1472427e1` (`v2026.1231.3` / GitHub `v2026.1229.1`)
- **Evidence basis:** [`docs/FERRYX_VS_AGENT_DESKTOP_APPS_2027-01-02.md`](../FERRYX_VS_AGENT_DESKTOP_APPS_2027-01-02.md)
- **Operating premise:** Cross-platform first (macOS arm64, Windows x64, Linux x64 + mobile iOS/Android); preserve Ferryx's intentional scope boundaries (no desktop/mobile Git commit UI or built-in Monaco editor, which were deliberately retired in Dec 2026; zero third-party telemetry; local-first daemon custody).

---

## 0. Executive Summary & Execution Order

Ferryx already leads every measured peer in security/ops integration depth (Zero-Read `ferryx-vault`, cross-platform `ferryx-rd` agent computer-use, `ferryx-cli cloud` zero-secret sandbox proxy, daemon-to-daemon upgrade handover, E2E Sealed Push + Live Activities + CarPlay, and standalone Mail/Calendar).

However, the 2027-01-02 audit revealed **two distinct categories of work** that must be executed in strict order:

1. **Phase 0 — Close Remaining Unfinished / Broken Foundations ("나머지 문제 해결")**: Finish capabilities whose backend or shell already exists but is blocked from reaching users (unpublished mobile stores after web-client removal, unwired worktree checkpoint backend, Windows Supervisor Bot gap, broken doc source anchors & CI guards, and open licensing/distribution decisions).
2. **Phase 1–3 — Close Newly Discovered 2027 Competitive Parity Gaps ("발견된 패리티 달성")**: Match and exceed the concrete features competitors shipped in late 2026 / Jan 2027 (usage-limit auto-resume from T3 Code/Ovis, automatic per-turn code rollback UX from T3 Code/Paseo/MonoCode, one-click remote `localhost` forwarding & reboot scrollback preservation from Tern 1.0, user-Chrome attach & design-mode element picking from Ovis/Orca, watched-PR wake & multi-machine handoff from T3 Code, optional dual-mode structured user panes from Orca, and multi-tracker/extensibility parity).

```text
Phase 0 (Unblock & Finish Foundations)
  P0-1 Mobile Store Release & Instant Install  ──┐
  P0-2 Wire Worktree Checkpoint UI/CLI         ──┼──► Phase 1 (High-Impact 2027 Parity)
  P0-3 Windows Native Supervisor AgentHost     ──┤      P1-1 Auto Per-Turn Checkpoints & Rewind UX
  P0-4 Doc Anchor & Compare CI Gate Repair     ──┤      P1-2 Usage-Limit Reset Auto-Resume
  P0-5 [Decision] License & Distribution Track ──┘      P1-3 Click-to-Forward Remote localhost Links
                                                        P1-4 Reboot Terminal Scrollback Preservation
                                                                │
                                                                ▼
                                                      Phase 2 (Differentiation Parity)
                                                        P2-1 User-Chrome Attach & Element Picker
                                                        P2-2 Watched PR Auto-Wake & Machine Group Handoff
                                                        P2-3 Optional Dual-Mode Structured User Panes
                                                        P2-4 Mobile Terminal Latency & Renderer Gate
                                                                │
                                                                ▼
                                                      Phase 3 (Ecosystem Parity)
                                                        P3-1 Multi-Tracker Intake (Linear/Jira/GitLab)
                                                        P3-2 Rich Surface Blocks & Safe Extension SDK
                                                        P3-3 Windows & Linux ARM64 Desktop Builds
```

---

## Phase 0 — Remaining Issues Remediation (Pre-Parity Blockers)

### P0-1. Mobile Store Publication, Signed Direct APK, and Access-Gap Recovery
- **Why this is #1:** On 2026-12-24 Ferryx retired the standalone web remote client (`12910df6e`), yet all 8 store-publishing checklist items in `mobile/README.md` remain unchecked and no signed release AAB/IPA has been shipped since the 2026-10-19 debug baseline. Meanwhile Zeron (`v0.3.41`), T3 Code (`v0.1.18`), Orca (`v1.4.329`), Ovis (`v0.6.0`), and Paseo (`v0.23.3`) offer immediate App Store / TestFlight / APK installs. Today, Ferryx's richest mobile stack (E2E Sealed Push, iOS Live Activities, CarPlay/Android Auto) is unreachable to non-building users.
- **Current code state:**
  - Native bridges & extensions complete in `mobile/src-tauri/src/{apns.rs, android_notify.rs, push_seal.rs, biometric/, car_bridge/, attach_bridge.rs, preview_proxy.rs, share.rs}` and `crates/ferryx-push/`.
  - Release steps & owner checklist live in `mobile/README.md`.
- **Plan:**
  1. **Immediate (Week 1 — unblock testing):** Cut signed release Android APK + universal AAB (`zipalign -c -P 16` verified) and publish the signed APK on GitHub Releases alongside `SHA256SUMS.txt`; cut signed iOS IPA (`--export-method release-testing`) and open a public **TestFlight** invite link linked from `README.md`, `site/`, and desktop Remote Settings QR/magic-link screen.
  2. **Real-device QA matrix:** Execute and archive real-device QA on physical iOS and Android devices covering: IME/CJK input in `RemoteTerminal` & `MobileKeyDock`, background/foreground Noise IK reconnect, APNs/FCM Sealed Push decryption with app terminated, iOS Live Activity Lock-Screen `AnswerIntent`, biometric vault approval, and standalone Ferryx Mail sync.
  3. **Store production submission:** Complete the 8 owner steps in `mobile/README.md` (Play Console closed track >= 12 testers / 14 days, App Store Connect review demo account + always-on relay/desktop + test mailbox, store disclosures matching `docs/mail/store-disclosures.md`).
  4. **Access-gap safeguard:** Until both stores are live in production, surface clear in-app and site instructions for TestFlight + signed GitHub APK (do **not** resurrect an unmaintained browser client unless store review is blocked).
- **Acceptance criteria:** Public TestFlight link + signed GitHub APK live with checksums; real-device push/reconnect/IME QA evidence committed; App Store & Play Store submissions in review/approved.

### P0-2. Wire Existing Worktree Checkpoint Backend into Desktop UI, CLI, and Remote API
- **Why:** `crates/ferryx-worktree/src/checkpoint.rs` and `crates/ferryx-worktree/src/worktree_custody.rs` already implement GC-safe anchored worktree checkpoints under `refs/ferryx/checkpoints/<created_ms>-<8hex>` using a temporary git index (never touching `.git/index`, `HEAD`, or stash), and `src-tauri/src/ipc/worktree_custody.rs` already registers 4 Tauri commands (`cmd_worktree_checkpoint_{create,list,restore,delete}`). Yet `ui/src/` has **0 callers**, so users get zero value from shipped code.
- **Current code state:**
  - Rust custody core: `crates/ferryx-worktree/src/checkpoint.rs`, `crates/ferryx-worktree/src/worktree_custody.rs`
  - Tauri IPC: `src-tauri/src/ipc/worktree_custody.rs`, `src-tauri/src/lib.rs:2976-2979`
  - Missing: `ui/src/lib/tauri.ts` wrappers, UI panel/menu, `ferryx-cli worktree checkpoint` subcommands, paired/SSH remote forwarding.
- **Plan:**
  1. Add typed invoke wrappers in `ui/src/lib/tauri.ts` for `cmd_worktree_checkpoint_{create,list,restore,delete}`.
  2. Add a lightweight **Checkpoints** popover/drawer on each managed worktree row and pane header (create labeled snapshot, list with timestamp/label, restore with confirmation + automatic pre-restore safety snapshot, delete).
  3. Expose `ferryx-cli worktree checkpoint {create|list|restore|delete}` (JSON-capable) so agents and scripts can snapshot before risky operations.
  4. Extend `worktree_custody.rs` + daemon protocol (`crates/ferryx-daemon-protocol/`) so checkpoints also work on paired remote hosts and SSH worktrees (removing the current `RemoteUnsupported` guard where daemon support is present).
- **Non-goals:** No git diff viewer or commit/push UI (stays intentionally retired).
- **Acceptance criteria:** End-to-end UI + CLI create/list/restore/delete tests pass on macOS, Windows, and Linux; restoring creates an automatic pre-restore safety checkpoint so restore itself is reversible.

### P0-3. Close Remaining Windows Supervisor Parity Gaps (Post-`PaneHost` Cutover)
- **Why (corrected on `HEAD 1472427e1`):** Commit `a3b0852c4` (2026-12-30) already retired `fap-drivers` and moved supervisor, worker, and job runs onto cross-platform hidden daemon PTY panes (`PaneHost`) with `.exe` hardlink + named-pipe Windows command guards (`crates/ferryx-hub-supervisor/src/supervisor/command_guard/windows.rs`). Five concrete Windows gaps remained on `HEAD`:
  1. `ferryx-hub-ops/src/control.rs` & `ferryx-hub-runtime/src/hub_runtime/cli.rs` lacked the Windows named-pipe `ControlPipe` client and `USERPROFILE` home lookup.
  2. `crates/ferryx-hub-supervisor/src/supervisor/one_shot.rs` lacked Windows Job Object process-tree cleanup and `CREATE_NO_WINDOW`.
  3. `crates/ferryx-hub-core/src/child_env.rs` lacked `USERPROFILE`, skipped Windows tool dirs, ran `/bin/sh -lc`, and did not pre-resolve bare executables with `PATHEXT`.
  4. `ui/src/lib/supervisorSetupModel.ts` still showed stale macOS/Linux-only copy.
  5. Pure Windows `command_guard` helpers were gated `#[cfg(windows)]` and untested on macOS/Linux CI.
- **Status (2027-01-02):** All 5 gaps implemented on `feat/parity-win-supervisor-20270102` (merged into `feat/parity-all-20270102`).

### P0-4. Source-Anchor Integrity & Compare-Sources CI Gate
- **Why:** Running `bun scripts/verify-source-anchors.mjs` currently reports 281 broken `path:line` references (mostly in `docs/HEADLESS_LINUX_SERVER_DEPLOYMENT_GUIDE.md` after the 60-crate workspace split moved code from `src-tauri/src/` into `crates/*/`), and `scripts/check-compare-sources.mjs` previously had 21 unsourced table cells across 4 compare pages (fixed in this 2027-01-02 update, but not enforced in CI).
- **Plan:**
  1. Update broken anchors in `docs/HEADLESS_LINUX_SERVER_DEPLOYMENT_GUIDE.md` and other anchor-checked docs to point at current `crates/*/` locations (or add `<!-- anchor-check: off -->` only on historical frozen notes).
  2. Wire `bun scripts/check-compare-sources.mjs site/src/content/docs/compare/*.md` and `bun scripts/verify-source-anchors.mjs` into the site/docs CI workflow so stale unsourced claims fail PRs automatically.
  3. Add all active compare pages to `site/src/seo.test.ts` description checks (not only the original 6 compare pages in `DOC_PAGES`).
- **Acceptance criteria:** Both scripts exit `0` cleanly in CI; `bun test --cwd site` enforces SEO metadata across every `/compare/*` route.

### P0-5. [APPROVED 2027-01-02] Transition to MIT License + `TRADEMARK.md`
- **Owner decision (2027-01-02):** Approved full transition of Ferryx (desktop app, CLI, mobile app, self-hosted `ferryx-relay`) to the OSI-approved **MIT License** with a separate `TRADEMARK.md` policy; optional paid plans apply strictly to the official managed relay service (`relay.ferryx.dev`).
- **Status (2027-01-02):** Executed on `feat/parity-mit-license-20270102` (merged into `feat/parity-all-20270102`), converting `LICENSE`, adding `TRADEMARK.md`, updating all 78 workspace/mobile Cargo manifests + 4 `package.json` files, README/CONTRIBUTING/CLA/ROADMAP, and site docs/pricing/compare pages.

---

## Phase 1 — High-Impact 2027 Competitive Parity

### P1-1. Automatic Per-Turn Worktree Checkpoints & One-Click Rewind UX
- **Parity targets:** T3 Code (`refs/t3/checkpoints/` per-turn restore), Paseo (3-mode per-message rewind: conversation / files / both), MonoCode (`refs/monocode/checkpoints/` + `undo_turn`).
- **Depends on:** P0-2 (Worktree checkpoint UI/CLI).
- **Architecture & design:**
  1. **Turn-boundary capture hook:** Subscribe to daemon turn-start events from `agent-hook` (`crates/ferryx-scope/`) and OSC 7501 (`crates/ferryx-terminal/src/program_status.rs`) transitions (`idle/blocked -> working`). When a managed worktree is dirty or HEAD moved since the last checkpoint, call `create_checkpoint` asynchronously on `run_blocking` with a structured label (`turn:<agent>:<turn_id>`), throttled by a minimum interval & retention ring (default last 30 checkpoints per worktree, auto-pruning older auto-refs while never pruning user-pinned labels).
  2. **Chat & Pane rewind UX:** In `ferryx-reference-chat` / `MobileChatWorkspace` / desktop Chat View turn headers, display a compact rewind action when a matching checkpoint ref exists:
     - **Restore files only** (`worktree_checkpoint_restore`, creating a pre-restore safety snapshot first).
     - **Restore files + fork/rewind conversation** (where the agent CLI supports conversation fork/rewind, or clearly state file-only when PTY-driven).
  3. **Safety guard:** Never run auto-checkpoint inside plain non-git folders or worktrees exceeding configurable size/untracked-file thresholds (skip cleanly with a non-blocking diagnostic).
- **Acceptance criteria:** Running 3 consecutive agent turns in a managed worktree automatically captures 3 GC-safe refs without touching `.git/index`; clicking "Undo turn" restores exact tracked + untracked file state in < 500 ms on a medium repo; retention cap cleans stale auto-refs.

### P1-2. Usage-Limit Reset Auto-Resume (Single- & Multi-Account)
- **Parity targets:** T3 Code (`v0.1.19-nightly`: "Earlier limit recovery — threads set to resume after a usage limit now continue when usage becomes available early"), Ovis (`v0.6.0`: "An agent can go on by itself once a usage limit resets").
- **Current code state:** Ferryx ALREADY has `crates/ferryx-agent-accounts/` (`probe_claude.rs`, `probe_codex.rs`, `routing.rs`) with 5-hour/7-day quota snapshots (`resets_at`) and automatic multi-account fallback routing, plus `crates/ferryx-agent-control/` (`send_queue.rs`) and `crates/ferryx-hub-supervisor/` (`run_queue.rs`).
- **Architecture & design:**
  1. **Limit-hit detection:** Add rate-limit / usage-cap detection patterns in `crates/ferryx-agent-detect/` manifests (Claude Code, Codex, etc.) plus structured error classification in `fap_host.rs` and `ferryx-agent-accounts`. Record `{ session_id, provider, account_id, detected_at, expected_reset_at, resume_policy }`.
  2. **Opt-in Auto-Resume scheduler:** Behind a clear setting (`Settings > Agents > Usage > Auto-resume after limit reset`, default off or per-session toggle pill on the waiting banner):
     - If an owner-approved fallback account in `fallback_chains[provider]` has headroom, offer/execute immediate account handoff (already authorized via `authorize_account_switch`).
     - Otherwise, schedule a bounded poll using `probe_claude` / `probe_codex` around `expected_reset_at` (plus early-recovery checks when `Fresh` headroom rises above 0%), and automatically dispatch a clean continue/resume prompt through `ferryx-agent-control` (fenced against human typing via `fence.rs` and idempotent via `request_id`).
  3. **Supervisor Hub integration:** Parked hub runs transition from `RateLimited` -> `Ready` automatically instead of requiring manual owner intervention, sending a passive notification (never interrupting focused desktop).
- **Acceptance criteria:** Simulated quota-exhausted pane pauses with countdown badge, automatically resumes within 60 s of probe returning `remaining_pct > 0`, and aborts auto-resume if the user manually typed in the pane first.

### P1-3. One-Click Remote `localhost` Port Forwarding into Local Browser
- **Parity targets:** Tern (`v1.0.8`: right-click or click any remote pane's `localhost:<port>` link to forward and open in local browser on macOS, Windows, Linux).
- **Current code state:**
  - Ferryx already has saved SSH tunnels (`crates/ferryx-ssh/`, `docs/SSH_TUNNELS.md`, `SshTunnelsEditor.tsx`) and mobile loopback preview proxy over Noise IK (`mobile/src-tauri/src/preview_proxy.rs`).
  - Missing: ephemeral one-click forwarding directly from desktop terminal link clicks/context menus for **both** SSH hosts and Noise-IK paired hosts.
- **Architecture & design:**
  1. **Link classifier:** Extend desktop terminal URL detection (`ui/src/lib/` link parser shared in `7a5a3f547`) to recognize loopback URLs (`http(s)://localhost:<port>`, `127.0.0.1:<port>`, `[::1]:<port>`) inside any SSH or paired-host pane.
  2. **Ephemeral forward manager:**
     - **SSH pane:** Allocate a free local ephemeral port via the existing `ferryx-ssh` tunnel registry (marked `ephemeral: true`, auto-reaped when the pane/host closes or user stops it).
     - **Paired-host pane:** Reuse the authenticated Noise IK loopback proxy (`crates/ferryx-paired-host/` + `preview_proxy` pattern) on desktop so no SSH port is needed.
  3. **UX:** Right-click menu offers `"Open via local port forward (CEF tab)"` + optional `"Always forward localhost links on this host"` setting; active forwards show a dismissible chip in the pane header.
  4. **Security:** Bind local listener strictly to `127.0.0.1` only; enforce allowlist/confirmation for non-loopback targets so a malicious remote terminal cannot pivot into LAN services.
- **Acceptance criteria:** Clicking `http://localhost:3000` printed in a paired Linux host pane or SSH pane opens the live dev server inside a Ferryx Chromium (CEF) split tab on macOS, Windows, and Linux with zero manual tunnel configuration.

### P1-4. Reboot & Crash Visual Terminal Scrollback Preservation
- **Parity targets:** Tern (`1.0`: restores panes in their directory over their old scrollback after reboot), Rex (`1.0`: restores sessions, tabs, panes, and history after server restart).
- **Current code state:** `crates/ferryx-terminal/src/retained_history.rs` holds in-memory history for GUI restarts, and the durable pane continuity store (`efbec1cda`, `cd77045e9`, `4fcf21aa8`) reopens interrupted shells and resumes 20 resumable CLI agents after reboot — **but does not persist prior visual scrollback to disk**, so reopened panes start visually blank with only a recovery notice.
- **Architecture & design:**
  1. **Bounded encrypted/owner-only scrollback snapshots:** Periodically (debounced on idle / turn end and on graceful daemon shutdown) write a compressed tail snapshot (e.g., last 256 KiB ANSI/plain cells from `ScreenMirror` + `RetainedHistory`, capped globally e.g. 64 MiB LRU) under `<data>/pane-scrollback/<session_id>.bin` (mode `0600`, scrubbed of vault secret tokens via `outbound_redact`).
  2. **Cold-boot replay:** When `4fcf21aa8` reopens an interrupted shell or `cd77045e9` resumes a lost agent pane after host reboot, preload the saved scrollback into `RetainedHistory` followed by a clear visual separator (`--- Session restored after reboot (<timestamp>) ---`) before spawning the fresh shell/agent process.
  3. **Privacy toggle:** Expose `"Save terminal scrollback across reboots"` in Settings (respecting private/incognito workspaces and vault redaction).
- **Acceptance criteria:** Killing the daemon (or simulating host reboot) and restarting Ferryx renders the previous terminal output above the restored shell/agent prompt in native `libghostty-vt`/WGPU and mobile DOM views without corrupting cursor state.

---

## Phase 2 — Differentiation Parity (Browser, Multi-Agent, Structured Sessions, Mobile)

### P2-1. User's Own Chrome Attach & Design-Mode Element Picker
- **Parity targets:** Ovis (`v0.6.0`: agents drive pages inside user's own Chrome with sign-in handoff), Orca (Design Mode: click any DOM element to send HTML, CSS, and cropped screenshot straight into the agent prompt).
- **Current code state:** Ferryx ships CEF-only embedded tabs (`crates/ferryx-browser-host/`), `ferryx-browser` MCP, cookie import, and `BrowserSignInHandoffBar.tsx`.
- **Plan:**
  1. **Design-Mode Element Picker in CEF (fast win):** Add an "Inspect for Agent" toggle in `BrowserToolbar.tsx` that injects a lightweight overlay via `cdp.rs` (`DOM.getOuterHTML`, `CSS.getComputedStyleForNode`, bounding-box `Page.captureScreenshot` clip) and drops a structured context chip directly into the focused agent pane or Chat View composer.
  2. **Optional External Chrome Bridge:** Add an opt-in Chrome extension / Native Messaging or user-authorized CDP bridge so agents can drive pages in the user's already-authenticated Chrome/Arc/Brave window when an enterprise SSO site refuses embedded CEF, keeping the exact same `ferryx-browser` MCP tool surface and `BrowserSignInHandoffBar` approval UX.
- **Acceptance criteria:** Clicking an element in a Ferryx CEF tab attaches `{selector, html, computedStyles, croppedPng}` to the active agent prompt; opt-in external Chrome mode passes `ferryx-browser` snapshot/click/eval smoke tests.

### P2-2. Watched PR Auto-Wake & Cross-Machine Group Handoff
- **Parity targets:** T3 Code (`v0.1.19`: threads wake within seconds when a watched PR is merged/closed; Captain handoffs move whole groups across linked machines), Orca (nested workers & PR review triggers).
- **Current code state:** `crates/ferryx-hub-lanes/` already tracks PR head SHA & CI check state (`c17788758`), and `crates/ferryx-daemon/` syncs layouts and supports desktop pane takeover (`ea02d4690`).
- **Plan:**
  1. **PR Watch Triggers:** Add a `"Watch PR"` subscription on worktree/lane PR badges that polls (ETag/conditional requests) or listens to webhook/CLI events for `merged`, `closed`, `checks_failed`, or `review_requested`, automatically waking the linked agent/supervisor lane with a concise event summary (e.g., auto-fix failed CI or clean up merged worktree).
  2. **Cross-Machine Workspace/Group Handoff:** Extend `ferryx-hub-checkpoint` + paired-host continuity so a user can select a workspace/group of agent panes and run `"Move to <paired host>"` — syncing branch/patch state (or worktree checkpoint ref), creating matching worktrees on the target host, and resuming resumable agent conversations there.
- **Acceptance criteria:** Merging or failing CI on a watched PR wakes the associated lane within 15 s (via ETag poll) without duplicate triggers; moving a 2-pane workspace between two paired daemons transfers uncommitted changes via checkpoint patch and resumes sessions cleanly.

### P2-3. Optional Dual-Mode Structured Sessions in User Panes
- **Parity targets:** Orca (every conversation can run as raw PTY **or** structured SDK/`app-server`/ACP), T3 Code / Paseo / Zeron / MonoCode / Emdash (structured provider protocols).
- **Current code state:** Supervisor Hub uses `fap-drivers` (`AgentHost`) on macOS/Linux (and `WindowsAgentHost` after P0-3), while user panes are PTY-only with a Chat View overlay reading transcript files (`ferryx-reference-chat`).
- **Plan:**
  1. Keep PTY-first as the default for all 17+ CLIs (preserving Ferryx's zero-lock-in terminal advantage).
  2. Add an opt-in **"Structured Engine Mode"** per chat pane backed by the shared `AgentHost` trait (`FapHost` on macOS/Linux, `WindowsAgentHost` from P0-3 on Windows), unlocking:
     - Mid-thread model & harness switching (e.g., hand a thread from Claude to Codex).
     - Native structured tool-call cards, exact token/cost accounting, and zero screen-scraping flakiness.
     - One-click `"Drop to raw terminal"` escape hatch in the same worktree at any time.
- **Acceptance criteria:** User can open a Structured Chat pane, run a turn on Claude, switch model/harness mid-thread to Codex in the same worktree, and switch to raw PTY terminal view seamlessly.

### P2-4. Mobile Terminal Latency Verification & Renderer Gate
- **Parity targets:** Paseo (native mobile terminal grid renderer), Doriterm (`v0.1.193` instant remote Enter delivery verification).
- **Plan:**
  1. Add an immediate remote keystroke/Enter ack echo check in `RemoteTerminal.tsx` + daemon `terminal_socket.rs` so dropped mobile links surface accurate delivery status within < 250 ms instead of delayed timeouts.
  2. Benchmark `RemoteTerminal.tsx` DOM grid on physical iOS and Android devices under 10k-line burst output and rapid CJK IME composition; only invest in a Rust/WGPU or Canvas native mobile grid if measured p95 frame time exceeds 16.7 ms on target hardware (evidence-gated, no premature rewrite).
- **Acceptance criteria:** Measured mobile frame/input report committed; Enter delivery confirmation verified under simulated packet loss.

---

## Phase 3 — Ecosystem & Extensibility Parity

### P3-1. Multi-Provider Issue Tracker Intake (Linear, Jira, GitLab)
- **Parity targets:** Emdash (Linear, Jira, GitHub, GitLab intake), Orca (GitHub + Linear boards).
- **Plan:** Extract a clean `IssueTrackerProvider` trait beside the existing GitHub issue-to-worktree flow (`dbbbbb58`) and `tracker.issues` MCP tool (`crates/ferryx-hub-agent/src/mcp.rs`), implementing read + create-worktree-from-issue adapters for **Linear** (GraphQL), **GitLab** (REST), and **Jira** (REST), storing credentials strictly in `ferryx-vault`.

### P3-2. Safe Rich Surface Blocks & Workspace Action Extensions
- **Parity targets:** Tern (Surface Protocol + Luau plugins), Zeron (hot-reloading Luau plugins/templates), cmux (extensions/themes).
- **Plan:**
  1. Add per-project declarative **Workspace Actions** (`.ferryx/actions.json` — setup/test/dev/lint commands runnable from sidebar & command palette with confirmation, no arbitrary untrusted code execution).
  2. Define an opt-in **OSC Rich Block protocol** (extending Ferryx's OSC 7501 parser in `crates/ferryx-terminal/`) so CLIs and agents can emit structured inline cards (Mermaid diagrams, tables, approval forms, progress bars) rendered safely by Ferryx's existing Markdown/KaTeX/Mermaid components without embedding a scripting VM first.

### P3-3. Native Windows & Linux ARM64 Desktop Builds
- **Parity targets:** Doriterm (Windows arm64 & Linux arm64), GOAT 2 (Windows arm64 & Linux arm64), Zeron (Linux arm64).
- **Current state:** `ferryx-cli` already builds for Linux arm64; desktop bundles ship x64 only for Windows and Linux (`ROADMAP.md` "Later").
- **Plan:** Provision one Linux arm64 and one Windows arm64 build host in the build-host roster, build pinned `libghostty-vt.a` + LGPL FFmpeg 9 SDK + CEF artifacts for both targets, and attach signed/checksummed arm64 desktop artifacts to calendar releases.

---

## Summary Priority Matrix

| Phase | ID | Item | User Impact | Effort | Primary Peer Benchmark |
| --- | --- | --- | --- | --- | --- |
| **P0** | P0-1 | Mobile store publication + TestFlight/APK + real-device QA | Critical | M | Zeron, T3 Code, Orca, Ovis, Paseo |
| **P0** | P0-2 | Wire existing `refs/ferryx/checkpoints/*` backend to UI/CLI | High | S | T3 Code, MonoCode, Paseo |
| **P0** | P0-3 | Windows native Supervisor `AgentHost` (Option A) | High | M | Orca, T3 Code, Zeron, Tern |
| **P0** | P0-4 | Fix 281 broken doc source anchors + compare CI gate | Medium | S | Repo hygiene |
| **P0** | P0-5 | [Decision] License & distribution strategy | Strategic | Decision | All OSI MIT/Apache peers |
| **P1** | P1-1 | Automatic per-turn worktree checkpoints & rewind UX | High | M | T3 Code, Paseo, MonoCode |
| **P1** | P1-2 | Usage-limit reset auto-resume (single + multi-account) | High | S-M | T3 Code `v0.1.19`, Ovis `v0.6.0` |
| **P1** | P1-3 | One-click remote `localhost` link port forwarding | High | M | Tern `v1.0.8` |
| **P1** | P1-4 | Reboot/crash visual terminal scrollback preservation | Medium-High | M | Tern `1.0`, Rex `1.0` |
| **P2** | P2-1 | CEF Design-Mode element picker + opt-in user Chrome bridge | High | M | Orca, Ovis `v0.6.0` |
| **P2** | P2-2 | Watched PR auto-wake + cross-machine workspace handoff | Medium-High | M | T3 Code `v0.1.19` |
| **P2** | P2-3 | Optional dual-mode structured sessions in user panes | Medium-High | L | Orca, T3 Code, Zeron |
| **P2** | P2-4 | Mobile instant Enter ack + native renderer benchmark gate | Medium | S-M | Doriterm `v0.1.193`, Paseo |
| **P3** | P3-1 | Multi-tracker intake (Linear, GitLab, Jira) | Medium | M | Emdash, Orca |
| **P3** | P3-2 | Declarative workspace actions + OSC rich blocks | Medium | M-L | Tern, Zeron, cmux |
| **P3** | P3-3 | Windows & Linux ARM64 desktop artifacts | Medium | M | Doriterm, GOAT 2, Zeron |
