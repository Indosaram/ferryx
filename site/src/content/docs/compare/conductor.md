---
title: "Ferryx vs Conductor: A Conductor Alternative on Windows and Linux"
description: Conductor is macOS only. Compare it with Ferryx on platforms, local worktrees, session survival, agent support, and Conductor Cloud's paid sandboxes.
---

The first question most people ask about [Conductor](https://www.conductor.build/) has a documented answer: it does not run on your desktop unless that desktop is a Mac. Conductor's install page states that it is a macOS application, not available for Windows or Linux ([conductor.build/docs/installation](https://www.conductor.build/docs/installation)). [Ferryx](https://github.com/Indosaram/ferryx) ships a macOS arm64 DMG, a Windows x64 Microsoft Store package and installer, and x86_64 AppImage and `.deb` packages for Linux, so the same workspace runs on all three.

That is the practical difference. The rest of this page covers what Conductor actually is — including its late-2026 updates and long-running Conductors — and where the two tools genuinely diverge.

## Availability at a glance

| | Ferryx | Conductor |
| :--- | :--- | :--- |
| macOS | arm64 DMG (Apple Silicon, signed and notarized) | macOS desktop app, the only supported desktop OS ([installation](https://www.conductor.build/docs/installation)) |
| Windows | [Microsoft Store](https://apps.microsoft.com/detail/9NLHQL5JNLM4) (signed) and x64 `.exe` installer | Not available ([installation](https://www.conductor.build/docs/installation)) |
| Linux | AppImage and `.deb` (x86_64), plus headless `ferryx-cli` (x86_64 and arm64) | Not available ([installation](https://www.conductor.build/docs/installation)) |
| Licensing | MIT License (OSI open source; trademarks in `TRADEMARK.md`) | Closed source; free local tier plus paid Pro/Teams/Enterprise plans; open-source license not stated by the project ([pricing](https://www.conductor.build/pricing)) |
| Agents | Any command you can start in a shell; status detection ships for <!-- agents:count -->16<!-- /agents:count --> | Claude Code, Codex, Cursor, and OpenCode, plus long-running Conductors ([docs](https://www.conductor.build/docs), [changelog](https://www.conductor.build/changelog)) |
| Mobile | Tauri v2 iOS/Android companion with native push (store release pending) | Conductor for iOS app on paid tiers ([pricing](https://www.conductor.build/pricing), [changelog](https://www.conductor.build/changelog)) |
| Cloud sandboxes | No vendor-hosted cloud; `ferryx-cli cloud` orchestrates BYO sandboxes across 6 providers with a zero-secret HTTP proxy | Conductor Cloud managed Vercel sandboxes on paid plans ([pricing](https://www.conductor.build/pricing)) |

Verified 2027-01-02 against Ferryx [v2026.1229.1](https://github.com/Indosaram/ferryx/releases/tag/v2026.1229.1) and Conductor's [docs](https://www.conductor.build/docs), [pricing](https://www.conductor.build/pricing), and [changelog](https://www.conductor.build/changelog) (tracking `v0.107.x` releases in December 2026 following its November 2026 acquisition announcement and continuation under Meta). Both products move quickly, so check the linked pages before deciding.

## What Conductor actually is

Conductor's headline focuses on running teams of coding agents in the cloud, while its desktop app runs locally on macOS by default. Local workspaces are git worktrees under `~/conductor/workspaces/<repo name>/<workspace name>` ([Git worktrees](https://www.conductor.build/docs/concepts/git-worktrees)).

Conductor Cloud is the paid hosted half: Pro, Teams, and Enterprise plans run cloud workspaces in managed Vercel sandboxes, add multiplayer workspace sharing, API access, and the iOS app, and store cloud workspace chat state on Conductor's servers ([pricing](https://www.conductor.build/pricing)). Late-2026 `v0.107.x` releases also added "Conductors" for long-running background orchestration chats ([changelog](https://www.conductor.build/changelog)).

## Where the two actually differ

**Who owns the session.** Conductor's pricing FAQ notes that local workspace sessions end when your machine shuts off or you close the app, which is why Conductor Cloud exists. In Ferryx, a headless Rust PTY daemon owns every pseudoterminal, so closing or reloading the GUI leaves agents running, daemon-to-daemon handover survives upgrades, and a 512 KiB ring buffer replays missed output or signals a gap.

**Managed cloud vs. BYO sandboxes.** Ferryx does not run a hosted cloud IDE or charge per cloud sandbox. Instead, `ferryx-cli cloud` lets you spin up disposable Linux sandboxes across your own Daytona, Freestyle, GitHub Codespaces, Instabox, E2B, or Blaxel accounts while keeping API keys on your local machine through an authenticated HTTP credential proxy.

**Which agents run.** Conductor bundles and updates a focused roster of Claude Code, Codex, Cursor, and OpenCode ([docs](https://www.conductor.build/docs)). Ferryx runs any CLI agent in a real terminal pane, ships status-detection manifests for <!-- agents:count -->16<!-- /agents:count --> agents plus OSC 7501, and runs autonomous supervisor workflows in hidden daemon panes (`PaneHost`) across all three desktop OSes.

**Where worktrees live.** Conductor stores workspaces outside the repository under `~/conductor/workspaces/`. Ferryx keeps managed worktrees inside it at `.ferryx-worktrees/<workspace-id>/<slug>` on `ferryx/<workspace-id>/<slug>`, jailed to the repository root before creation.

## When Conductor is the better choice

If you are on a Mac and your team wants turnkey managed cloud workspaces that keep working after laptops close, multiplayer workspace sharing, SOC 2 Type II attestation, SSO/SCIM, a published iOS app, and a built-in diff-to-PR merge workflow, Conductor answers those needs directly and Ferryx does not sell a hosted team cloud or built-in diff editor.

Ferryx's counteroffer is straightforward: it runs on Windows and Linux as well as macOS, it is MIT open source for any individual or company, it runs any CLI agent, local sessions outlive the window and daemon upgrades, and you keep full custody of your relays, secrets (`ferryx-vault`), and BYO sandboxes.

## Where to get Ferryx

Ferryx is early software and both projects change weekly, so treat this page as a dated snapshot rather than a standing fact. Current builds are on the [Ferryx releases page](https://github.com/Indosaram/ferryx/releases/latest), and every claim above about Ferryx is sourced on the [product facts](/docs/facts/) page.
