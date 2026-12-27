# Running the supervisor bot on Windows

Status: not supported, no work in progress (2026-12-26). This records why, what the options are and
which one to take. It comes from reading the source of fap-drivers at the pinned commit
`171784a`, Bun 1.4.0 and libuv. Nothing here was run on Windows.

## Where things stand

The bot starts every agent through fap-drivers (`crates/ferryx-hub/src/supervisor/fap_host.rs`).
On Windows `fap_assets.rs` refuses with `UnsupportedPlatform`, `scripts/fetch-fap.mjs` fetches
nothing, and setup tells the owner to run the bot on macOS or Linux. The agents are not the
obstacle: the Windows app already ships `mhc.exe`.

## fap-drivers

[sisyphuslabs/fap-drivers](https://github.com/sisyphuslabs/fap-drivers) is the reference
implementation of the For Agent Protocol (FAP), made by [Sisyphus Labs](https://sisyphuslabs.ai)
under the MIT licence. The repository was created on 2026-12-19. We bundle one commit of it and
Bun 1.5.0, both pinned in `src-tauri/resources/fap/pin.json`.

## What stops it on Windows

Paths are under `scripts/src/` in fap-drivers.

| Where | Problem |
|---|---|
| `wire/acp/openat-ffi.ts` | Loads `libc.so.6` when the module is imported, and every call imports it, so even listing the harnesses fails |
| `core/process/process-identity.ts` | Reads a process's start time from `/proc` or `ps`; without it a call with an idempotency key is refused, and the hub always sends one |
| `core/process/child.ts`, `exec-harness.ts` | Start every agent through `/bin/sh` and `process.execve`, which throws on Windows |
| `core/process/private-pipe.ts` | Uses `mkfifo` to hand over credentials |
| `core/env-secrets/mcp-servers.ts` | Accepts an MCP command only when it starts with `/` |
| `core/process/group-ending.ts` | Kills process groups by negative pid, which does nothing on Windows, so agents would be left running |
| `core/thread-store/inbox-bell.ts` | Uses unix sockets under `/tmp` to steer a run |

## Options

| Option | For | Against |
|---|---|---|
| **A. A Windows host of our own in Rust (recommended)** | The user installs nothing extra; the bundled mhc works first | Each agent needs its own adapter; a hub restart ends running turns |
| B. Port fap-drivers | The same agents and behaviour as macOS and Linux | More than 10 files, including security-sensitive file containment. Kept as our patch, it must be redone at every pin bump; accepted upstream, it need not be |
| C. Run it in WSL | Little change to fap-drivers | The user must install WSL, a distribution and the agents inside it |

Take A when Windows users should get the bot. Whether Sisyphus Labs plans Windows support has not
been checked; ask before starting, because that would make B the better choice.

## Outline of option A

1. Add a host that implements `AgentHost` and `CoreHost`, and choose it in `core_agent::start` on
   Windows. macOS and Linux keep `FapHost`.
2. Use one turn driver, generic over its input and output so its tests run on Linux, and a small
   adapter per agent. No agent may be special: mhc/omo RPC mode first, then `claude` (print mode
   with stream-json) and `codex` (`codex exec --json`).
3. Keep a record per thread, so a conversation continues after a hub restart.
4. Send prompts on stdin. npm installs `.cmd` files, and a prompt must never be an argument of
   `cmd.exe`.
5. Hand over credentials through the environment only, never in arguments or on disk.
6. Stop a run by asking the agent to abort, then kill its whole process tree.
7. Give the shell command guard (`command_guard.rs`) Windows shims. It installs `/bin/sh` scripts
   on unix only; until then, autonomy rules do not cover an agent's own shell on Windows.
8. Remove the "not supported on Windows" refusals and messages where they stop being true.

## To check on a real Windows computer

- The pinned mhc runs in RPC mode, and whether its shell tool needs Git Bash.
- The core's tool calls (`ferryx.exe core-tools`) work from that shell.
- Stopping a run leaves no process behind.
- A signed-in agent completes a command from request to report.
