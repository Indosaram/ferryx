---
title: User Guide
description: A task-oriented walkthrough of Ferryx - first run, workspaces and worktrees, panes and tabs, remote access, and running coding agents side by side.
---

This guide walks through the parts of Ferryx you use every day. The screenshots come from the
live demo on the [Ferryx home page](/), which mounts the real sidebar, tab bar, and split
terminal view against a mocked backend. For the concepts behind each section, see the
[introduction](/docs/introduction/); for every key binding, see
[keyboard shortcuts](/docs/shortcuts/). Shortcuts below use macOS keys; on Windows and Linux,
use Ctrl in place of ⌘.

## First run

1. Download the build for your platform from the
   [releases page](https://github.com/Indosaram/ferryx/releases/latest) and check it against the
   published `SHA256SUMS.txt`. Platform notes: [macOS](/blog/ferryx-install-macos/),
   [Windows](/blog/ferryx-install-windows/) (signed on the [Microsoft Store](https://apps.microsoft.com/detail/9NLHQL5JNLM4) or `winget install --source msstore 9NLHQL5JNLM4`; the direct `.exe` installer is not code-signed, so SmartScreen
   warns on first run), [Linux](/blog/ferryx-install-linux/).
2. Launch Ferryx and add a project folder with the **+** button at the top of the sidebar. The
   project appears in the sidebar with its primary checkout listed as `main`.
3. Press ⌘T to open a terminal tab. It starts your shell in the selected checkout.

![Ferryx after first run: the sidebar lists a project with its main checkout and a worktree, a terminal tab runs an agent, and a browser tab sits beside it](/images/docs/guide/panes.png)

Terminal sessions belong to a headless background daemon, not the window. Closing or reloading
the window does not stop them; the window reattaches and replays recent output when it comes
back.

## Workspaces and worktrees

A workspace groups the tabs, panes, and sessions of one project. ⌘1 through ⌘9 switch between
workspaces and ⌘B shows or hides the sidebar.

Each line under a project is a checkout. The primary checkout is marked `primary`; every other
line is a Git worktree on its own branch, so an agent working there cannot touch the files of
another. Worktrees that Ferryx creates live under `.ferryx-worktrees/<workspace-id>/<slug>` on a
branch named `ferryx/<workspace-id>/<slug>`, and existing worktrees of the repository are
detected and listed too. Selecting a line opens (or focuses) a terminal in that checkout.

![Selecting the feature/live-demo worktree in the sidebar opens a terminal in that checkout](/images/docs/guide/worktrees.png)

When a worktree's work is merged, remove it from the sidebar so its directory and branch do
not pile up; see [cleaning up agent worktrees](/blog/clean-up-agent-worktrees/) and the
[Git worktree workflow](/use-cases/git-worktree-workflow/).

## Panes and tabs

- ⌘T opens a terminal tab and ⌘⇧B opens a browser tab in the focused pane.
- ⌘D splits the focused pane to the right; ⌘⇧D splits it down.
- Drag a tab onto another pane, or onto the edge of a pane, to move it or to create a split.
- Drag the divider between panes to resize them.
- ⌘K opens the command palette when you would rather search for an action than remember a key.

The first screenshot above shows a terminal pane and a browser pane side by side; the
browser tab uses the platform WebView, so documentation or a preview build can sit next to the
session that produces it. The layout is saved automatically and restored on the next launch;
if it ever restores wrong, see [recovering a corrupted workspace layout](/blog/recover-corrupted-layout/).

## Remote

Ferryx can reach terminals on other machines in two ways:

- **A phone with the Ferryx mobile app.** Sign in to your Ferryx account in the app with an email
  magic link. The app renders the same sessions in a layout built for a narrow screen.
  [Pair Ferryx with your phone](/blog/pair-ferryx-with-phone/) covers the steps.
- **Another computer running Ferryx or the headless `ferryx-cli` daemon.** Install
  `ferryx-cli`, start `ferryx-cli --daemon`, and link the machine to your account with
  `ferryx-cli account login --email <address>`. Settings > Remote Access > Paired machines lists
  it afterwards. See [headless Linux host setup](/blog/headless-linux-host-setup/).

![The demo at phone width shows a single terminal, as the narrow layout does](/images/docs/guide/remote-narrow.png)

Paired sessions travel through an outbound relay, so neither side needs an open port. Between two
Ferryx machines that can reach each other over UDP, a session moves onto a direct encrypted QUIC
path and falls back to the relay if that path breaks. To operate the relay yourself, follow the
[self-hosted relay guide](/docs/self-hosted-relay/). Pairing a machine grants the paired side
the ability to run programs as the daemon's user, so only pair machines you control; the
[privacy declaration](/privacy/) describes what crosses the relay. If pairing fails, use the
[pairing troubleshooting checklist](/blog/pairing-troubleshooting/).

## Agents

Coding agents such as Claude Code, Codex, and Antigravity run in a terminal like any other
command. The **+** button on a tab bar opens a new terminal tab in that pane, from which you
start an agent; give each agent its own worktree so parallel runs do not collide.

![An agent running in a terminal tab, with its prompt and status line at the bottom of the pane](/images/docs/guide/agents.png)

Ferryx ships status-detection manifests for common agents, so a tab can show whether its agent
is working, waiting on you, or idle, and the attention counter (the Dock badge on macOS) tells
you when one needs input. See the [agent support matrix](/blog/agent-support-matrix/) and
[running coding agents in parallel](/use-cases/parallel-ai-agents/). If an agent seems frozen,
start with [when an agent looks stuck](/blog/agent-appears-stuck/), and for anything else use
the [troubleshooting index](/docs/troubleshooting/).

## Telegram

The supervisor can take your requests in a private Telegram chat, as it does in Slack or Discord.
Telegram stays off until you give the hub a bot token and your Telegram user id. The hub
long-polls the Telegram Bot API, so no public URL, webhook, or open port is needed. The commands
below are the same as `ferryx-cli hub ...` on a headless machine.

1. **Create a bot.** In Telegram, message [@BotFather](https://t.me/BotFather), send `/newbot`,
   and copy the token it gives you. Treat it like a password: anyone holding it controls the bot.
2. **Store the token.** Run `ferryx hub telegram set-token` in a terminal outside Ferryx panes
   and paste the token, or pipe it in (`ferryx hub telegram set-token < token-file`). It is read
   from standard input so it never appears in your shell history, and it is stored in
   `~/.ferryx/hub/secrets/telegram-bot-token` with owner-only permissions. It is never written
   to the hub database or to logs. `ferryx hub telegram clear-token` removes it. The
   `FERRYX_HUB_TELEGRAM_TOKEN` (or `FERRYX_HUB_TELEGRAM_TOKEN_FILE`) environment variable works
   too.
3. **Name the owner.** Find your numeric Telegram user id (for example with
   [@userinfobot](https://t.me/userinfobot)) and run `ferryx hub telegram set-owner <id>`. Only
   that user's messages in a private chat with the bot are handled; messages in groups, in
   channels, or from anyone else are ignored and get no answer.
4. **Choose the home platform (optional).** `ferryx hub telegram set-owner <id> --home` also sets
   `OMON_HOME_PLATFORM=telegram`, so owner notices, approval requests, and supervisor reports go
   to Telegram instead of Slack. Without it Telegram is an extra chat beside your home platform.
5. **Apply and check.** Run `ferryx hub stop` and then `ferryx hub start`; your terminals keep
   running. A home platform change applies when the Ferryx daemon next starts (after an app
   update or a reboot). Send your bot any message (Telegram does not let a bot write to you
   first) and run `ferryx hub status`. Its `telegram` block shows whether a token is set
   (`configured`), whether an owner id is set (`owner`), and whether the connector is `running`
   and `polling`.

What works in the Telegram chat:

- Each message you send is a turn of the supervisor conversation: ask for work, ask about running
  goals, or answer its questions. Goals you start there report back in the same chat.
- With Telegram as the home platform, approval requests arrive with buttons; pressing one
  answers the prompt. A button from an older screen of the same prompt is refused.
- Replying to a notice sends your reply to that notice's pane.
- A message you forward from someone else is treated as quoted text: the supervisor can read it
  and report status, but it never starts work or types into a pane because of it.
- Long replies are split at Telegram's 4096-character limit.

If `ferryx hub status` (and the supervisor panel) say another poller or a webhook holds the
bot's updates, Telegram answered with HTTP 409: another program is reading the same bot. Stop
it, or if a webhook is set on the bot, remove it with the Bot API's `deleteWebhook` method;
Ferryx uses long polling only. If status counts held Telegram messages, their send timed out
without a confirmation from Telegram; they are not sent again, so a message never arrives twice,
and you may need to check the chat for them.
