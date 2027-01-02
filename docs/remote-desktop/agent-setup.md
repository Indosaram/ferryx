# Connect an agent to Ferryx Remote Desktop

Ferryx exposes Remote Desktop to coding agents through a single daemon-owned authority
(`remoteDesktopAgentV1`) on this machine and on every paired Machine+Control host. You do not
need a separate client binary, a manual PIN, or open network ports.

For LAN/QA setups without the Ferryx daemon, the standalone `ferryx-rd-client` fallback is
documented at the bottom of this guide.

## 1. Enable Remote Desktop hosting

In the Ferryx desktop app, open **Settings > Remote Desktop** on the target machine and verify:

- **Allow remote desktop** is turned on.
- **Allow agent control** is turned on (on by default).
- **Allow input** and **Allow clipboard** are enabled if the agent needs to click, type, or
  transfer clipboard text (when **Allow input** is off, read-only observation such as `status`,
  `info`, `screenshot`, and `wait-change` still works).

On macOS, grant Screen Recording and Accessibility permissions to Ferryx when prompted.

## 2. Register the `ferryx-rd` MCP server

Register `ferryx-browser`, `ferryx-vault`, and `ferryx-rd` together for your coding agent
(`claude`, `codex`, `opencode`, or `mhc`):

```sh
ferryx-cli mcp register claude   # or codex, opencode, mhc, --all
ferryx-cli mcp status
```

To register only the Remote Desktop MCP server:

```sh
ferryx-cli rd mcp register claude
ferryx-cli rd mcp status
```

Each registered `ferryx-rd` stdio server runs `ferryx-cli rd mcp` and exposes 24 tools
(`rd_status`, `rd_get_screen_info`, `rd_take_screenshot`, `rd_wait_for_screen_change`,
`rd_switch_display`, `rd_mouse_*`, `rd_key_*`, `rd_hotkey`, `rd_type_text`, `rd_release_all`,
`rd_clipboard_*`, `rd_driver_*`, `rd_request_help`, `rd_handoff_status`). Every tool accepts an
optional `host` parameter to target any paired machine.

## 3. Managed `ferryx-computer-use` skill

Ferryx automatically installs the managed `ferryx-computer-use` skill alongside the base `ferryx`
skill when installing agent hooks:

- Claude Code: `~/.claude/skills/ferryx-computer-use/SKILL.md`
- Codex / shared agents: `~/.agents/skills/ferryx-computer-use/SKILL.md`

Source file: [`src-tauri/resources/agent-skills/ferryx-computer-use/SKILL.md`](../../src-tauri/resources/agent-skills/ferryx-computer-use/SKILL.md).

It teaches coding agents:
- Surface routing (prefer `ssh`/`agents`/`browser`/`vault` before pixel-level RD)
- Driver lease claiming/heartbeating/releasing and emergency `release-all`
- Observe -> Act -> `wait-change` -> Verify loops with `--max-edge`, `--crop`, and cursor overlay
- OS-aware shortcuts (`hostOs`: `Command` on macOS vs `Control` on Windows/Linux) and bulk Unicode
  typing / clipboard paste
- Human handoff (`rd handoff request --reason "..."`) for passwords, 2FA, CAPTCHAs, and OS prompts

## 4. CLI smoke check

```sh
# Local desktop
ferryx-cli rd status
ferryx-cli rd info
ferryx-cli rd screenshot --max-edge 1280

# Paired host (works even from thin/headless ferryx-cli builds without FFmpeg)
ferryx-cli <host> rd status
ferryx-cli <host> rd screenshot --max-edge 1280
```

For mutating actions, claim a driver lease and release it when finished:

```sh
ferryx-cli rd driver claim
ferryx-cli rd move --x 0.5 --y 0.5 --normalized
ferryx-cli rd release-all
ferryx-cli rd driver release
```

### Sharing a desktop

A share lets one other device of the account use a desktop for a limited time. It works only
through the relay.

```sh
ferryx-cli [<host>] rd share issue --scope <watch|control> --ttl <secs> [--label <text>]
ferryx-cli [<host>] rd share list
ferryx-cli [<host>] rd share revoke <share-id>
ferryx-cli <host> rd share join '#join=<share-id>.<secret>' [--open]
ferryx-cli <host> rd share open <share-id>
```

`issue` prints `ticket` (`<share-id>.<secret>`) and `link` (`#join=<ticket>`) once; `list` never
shows them again. The ticket works once, within 10 minutes or the share's `--ttl`, whichever is
shorter. The link names no machine and may follow any address, so the viewer also names the machine
that issued it. Quote the link: a shell drops everything after an unquoted `#`.

`join --open` joins the share and shows the desktop in the running Ferryx app on the viewer's
machine; `open` shows it again later, until the share ends. A `watch` share is view-only.

## 5. Standalone `ferryx-rd-client` fallback (LAN / QA)

When running standalone `ferryx-rd-host` and `ferryx-rd-client` directly without the Ferryx
daemon:

```sh
# Pair once against a standalone host with a bootstrap PIN
mkdir -p "$HOME/.config/ferryx-rd"
ferryx-rd-client --host HOST --pin PIN \
  --pairing-store "$HOME/.config/ferryx-rd/pairings.json" \
  --frames 10 --timeout-secs 60
```

Run standalone stdio MCP (`18` `remote_*` tools):

```sh
ferryx-rd-client --host HOST --pairing-id PAIRING-ID \
  --pairing-store "$HOME/.config/ferryx-rd/pairings.json" --mcp
```

Or run the loopback HTTP API (`GET /api/v1/health`, `/api/v1/screen/info`,
`/api/v1/screen/screenshot?format=png&max_edge=1280`, `POST /api/v1/screen/display`,
`GET/POST /api/v1/clipboard`, `POST /api/v1/input/action`, `POST /api/v1/session/disconnect`):

```sh
ferryx-rd-client --host HOST --pairing-id PAIRING-ID \
  --pairing-store "$HOME/.config/ferryx-rd/pairings.json" --agent-server 19735
```
