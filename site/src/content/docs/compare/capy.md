---
title: "Ferryx vs Capy: Local-First Daemon or Cloud-First Agent Swarms"
description: "Capy pairs a cross-platform desktop app with cloud microVMs, agent swarms and macOS computer use. Compare it with Ferryx's local-first daemon workspace."
draft: false
---

[Capy](https://capy.ai/) (by Scrapybara) is a closed-source, cloud-first agent workspace whose desktop app bridges your local machine with cloud microVMs, enabling parallel agent swarms, inline GitHub PR workflows, and per-device macOS computer use. [Ferryx](https://github.com/Indosaram/ferryx) is an MIT-licensed, local-first desktop terminal workspace in Rust on Tauri v2 where your own daemon owns sessions, worktrees, secrets, and remote desktop streams.

Facts as of 2027-01-02: checked on 2027-01-02 against [capy.ai](https://capy.ai/), [docs.capy.ai](https://docs.capy.ai/), and prior static inspection of the macOS `Capy-0.8.0-arm64.dmg` binary (see [`docs/FERRYX_VS_AGENT_DESKTOP_APPS_2026-11-15.md`](https://github.com/Indosaram/ferryx/blob/main/docs/FERRYX_VS_AGENT_DESKTOP_APPS_2026-11-15.md)). Ferryx facts are from [v2026.1229.1](https://github.com/Indosaram/ferryx/releases/tag/v2026.1229.1) and the [product facts](/docs/facts/) page. Anything marked "not stated by the project" was not found in the project's own site or documentation on that day.

## Availability at a glance

| | Ferryx | Capy |
| :--- | :--- | :--- |
| Platforms | macOS arm64, Windows x64, Linux x64, headless `ferryx-cli`, Tauri mobile (store pending) | Desktop apps for macOS, Windows and Linux, plus web client ([capy.ai](https://capy.ai/)) |
| Architecture | Local Rust PTY daemon + Tauri v2 UI + native `libghostty-vt` / WGPU terminal; optional self-hosted relay and BYO cloud sandboxes | Electron desktop app bridging local worktrees to Capy's cloud microVMs over an encrypted WebSocket device tunnel; Ghostty VT in WASM ([capy.ai](https://capy.ai/), [docs](https://docs.capy.ai/)) |
| Agents | Any CLI agent in PTYs (status detection for <!-- agents:count -->16<!-- /agents:count -->, OSC 7501); hidden-pane `PaneHost` supervisor across macOS, Linux, and Windows | Cloud-orchestrated coding agents and multi-agent swarms switching between cloud microVMs and paired local folders ([capy.ai](https://capy.ai/)) |
| Computer use | Cross-platform (macOS, Windows, Linux) `ferryx-cli rd` & `ferryx-rd` MCP over local and paired hosts with single-driver leases | Per-device macOS computer use via bundled helper (`kappu-macos`) and cloud virtual desktops ([docs](https://docs.capy.ai/)) |
| Review & PR | No built-in diff viewer or Git write UI; read-only PR/CI badges | Thread-owned pull requests, inline GitHub comments, squash merge, and cloud checkpoints ([docs](https://docs.capy.ai/)) |
| Source & telemetry | MIT License (OSI open source; trademarks in `TRADEMARK.md`); zero third-party telemetry | Proprietary closed source; open-source license not stated by the project ([capy.ai](https://capy.ai/)) |

## Where the two actually differ

**Who owns the control plane.** Capy is cloud-first: its cloud reaches into your paired computer over an outbound tunnel so threads can bounce seamlessly between cloud microVMs and local worktrees, and agents keep running in the cloud when your laptop sleeps. Ferryx is local-first: your own daemon owns every PTY, layout, and secret broker (`ferryx-vault`), and when you want disposable Linux boxes you bring your own provider accounts through `ferryx-cli cloud` with secrets kept on your host via a zero-secret HTTP proxy.

**Auditability and lock-in.** Capy's desktop client and cloud control plane are proprietary and require a vendor account. Ferryx is MIT open source (client, CLI, and self-hosted relay), and you bring your own CLI agent subscriptions and cloud sandbox providers.

**Computer use scope.** Both offer desktop GUI automation for agents, with different footprints: Capy pairs cloud virtual desktops with a macOS helper, whereas Ferryx exposes `ferryx-rd` MCP across macOS, Windows, and Linux on both local and paired remote machines.

## What Capy does better

Capy's managed cloud microVMs mean swarms keep running with your laptop shut, with no sandbox provider setup on your side. Its web client, Slack deep-links, inline GitHub PR review flow, and cloud checkpoints give teams a turnkey hosted experience that local-first Ferryx does not sell.

## When Capy is the better choice

Choose Capy if you want a managed cloud platform where agent swarms run in hosted microVMs, swap smoothly to local folders, and handle PR review end to end. Choose Ferryx if you want public source code, local-first daemon ownership, zero vendor lock-in, native `libghostty-vt`/WGPU terminals, cross-platform remote desktop, and a local zero-read secret vault.

## Where to read next

Compare other tools on the [Ferryx comparison index](/compare/), check every Ferryx claim on the [product facts](/docs/facts/) page, or download a build from the [GitHub releases page](https://github.com/Indosaram/ferryx/releases/latest).
