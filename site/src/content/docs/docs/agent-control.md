---
title: Agent control
description: "How programs and agents talk to Ferryx: OSC 7501 program status, the ferryx-cli MCP server, ferryx-cli agents, and supervisor goals."
---

Ferryx has three surfaces for programs and coding agents: an escape sequence a program prints to
report its own status, an MCP server an agent can call, and the `ferryx-cli` commands behind both.

## Program status: OSC 7501

A program in a pane reports what it is doing with the OSC 7501 Program Status Protocol, and Ferryx
shows it in the sidebar, in notifications and on the phone without reading the screen. A report
is a list of `key=value` pairs separated by colons:

```text
ESC ] 7501 ; state=working:app=cargo:progress=40 ESC \
```

A program can send `ESC ] 7501 ; ? ESC \` first to check for support; Ferryx answers it once per
pane. Sending reports without asking is also fine. Agents that already report this way need no
setup.

### Record rules

Ferryx keeps the records per terminal (`crates/ferryx-terminal/src/program_status.rs`):

- A report replaces the record with the same `id` completely. An empty `id` is the root record.
- `state=clear` removes the record and every record below it (ids nest with `/`); a `clear` with
  an empty id removes every record.
- `app` is inherited from the nearest ancestor record that has one.
- `working`, `blocked` and `idle` records are dropped when a new shell prompt starts or the
  program exits. `done` and `error` records stay until you look at the terminal.
- `kind` (`permission`, `question` or `auth`) is kept only on `blocked` records, and `progress`
  (0 to 100) only on `working` and `blocked` records.
- At most 256 records are kept per terminal; the least recently updated one is evicted first.
- The terminal's summary is the root record when there is one, otherwise the most recently
  updated record.

### Size limits

Report text is untrusted. Control characters and invisible formatting characters (bidi
overrides, zero-width characters, BOM) are stripped before anything is stored, and the decoded
`msg` is capped at 2048 bytes and `title` at 192 bytes, cut on a character boundary. The parser
in libghostty-vt discards a whole report that breaks a wire limit: 4096 bytes for the sequence,
16 bytes for a key, 32 bytes for `app`, and 128 bytes for `id` with at most 8 parts of 32 bytes.

## MCP server: `ferryx-cli mcp`

`ferryx-cli mcp` serves the Ferryx MCP server over stdio, one JSON-RPC message per line, as
`ferryx-hub` (`crates/ferryx-hub/src/mcp.rs`). It talks to the running Ferryx daemon, so start
Ferryx first. Its tools:

| Tool | What it does |
| :--- | :--- |
| `agents.list` | List agent panes and their state; `hosts` lists a fleet |
| `agents.read` | Read one pane: state, pending prompt and screen text |
| `agents.wait` | Block until the pane reaches a state after a cursor, without polling |
| `agents.send` | Type a line into the pane and press Enter; refused if a person just typed |
| `agents.answer` | Answer the pending prompt, checked against its screen revision |
| `agents.stop` | Interrupt the agent's turn with its interrupt key; never kills the process |
| `lane.list`, `lane.transition`, `lane.pause`, `lane.resume`, `lane.drive` | List, move, pause, resume and drive work lanes |
| `lane_report`, `lane_status` | Report on your own lane (worker panes only); read a lane's oversight status |
| `lane_goal_show`, `lane_goal_set`, `lane_goal_approve` | Show, set and approve a lane's goal contract |
| `supervisor.request` | Send owner work and decisions to the supervisor (owner channel only) |
| `tracker.issues` | List tracker issues, or create one |
| `cron.list`, `cron.run` | List scheduled jobs, or run one now |
| `chat.reply` | Submit a report through the owner reporting gate |

Every `agents.*` tool takes an optional `host` to act on a paired host instead of this machine.
Goal control and memory actions of `supervisor.request` are refused when the server runs inside a
Ferryx pane.

Register it with an agent as a stdio server. For Claude Code and Codex:

```sh
claude mcp add --transport stdio ferryx -- ferryx-cli mcp
codex mcp add ferryx -- ferryx-cli mcp
```

Use the absolute path of `ferryx-cli` if it is not on the agent's `PATH`.

## `ferryx-cli agents`

The same pane operations from a shell. Every command prints JSON with `--json`, and `--host`
targets a paired host (which needs agent control turned on there, see
[security](/docs/security/#agent-control-is-off-by-default)):

```text
ferryx-cli agents list [--host <id>] [--json]
ferryx-cli agents read <session> [--host <id>] [--json]
ferryx-cli agents send <session> <text> [--request-id <id>] [--host <id>] [--json]
ferryx-cli agents answer <session> --prompt <id> --revision <rev> (--option <n> | --options <n,m> | --text <t>) [--request-id <id>] [--host <id>] [--json]
ferryx-cli agents stop <session> [--request-id <id>] [--host <id>] [--json]
ferryx-cli agents wait <session> --until <working|blocked|idle|prompt|any> [--instance <id>] [--after <seq>] [--revision <rev>] [--timeout-ms <ms>] [--host <id>] [--json]
ferryx-cli agents events [--instance <id>] [--after <seq>] [--host <id>] [--json]
ferryx-cli agents ack <session> [--host <id>] [--json]
ferryx-cli agents spawn --agent <id> --cwd <dir> [--parent <session>] [--workspace <id>] [--name <n>] [--prompt <text>] [--command <cmd> [--arg <a>]...] [--request-id <id>] [--host <id>] [--json]
```

Reuse the same `--request-id` when retrying a write, so it is applied once.

## `ferryx-cli supervisor goal`

A goal contract is the list of requirements a lane must meet, each with a verifier, plus a mode
(`off`, `supervised` or `full`) and a turn limit:

```text
ferryx-cli supervisor goal set <lane> (--requirement <id>|<text>|<verifier>)... [--requirements-json <json>] [--mode <off|supervised|full>] [--turn-limit <n>] [--json]
ferryx-cli supervisor goal show <lane> [--json]
ferryx-cli supervisor goal mode <lane> <off|supervised|full> [--json]
ferryx-cli supervisor goal approve <lane> [--json]
ferryx-cli supervisor goal discard <lane> [--json]
ferryx-cli supervisor goal accept-revision <id> [--json]
ferryx-cli supervisor goal reject-revision <id> [--json]
```

`ferryx-cli --help` lists every command group, and `ferryx-cli api describe <group>` prints one
group's subcommands as JSON.
