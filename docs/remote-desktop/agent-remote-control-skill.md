# Standalone Remote Desktop Skill (Superseded for Ferryx Users)

> **Superseded for Ferryx users:** Use the managed Ferryx skill at
> [`src-tauri/resources/agent-skills/ferryx-computer-use/SKILL.md`](../../src-tauri/resources/agent-skills/ferryx-computer-use/SKILL.md)
> (auto-installed into `~/.claude/skills/ferryx-computer-use/SKILL.md` and
> `~/.agents/skills/ferryx-computer-use/SKILL.md`) together with `ferryx-cli rd` / `ferryx-rd` MCP.
>
> This document remains only as a reference for standalone `ferryx-rd-client --mcp` and
> `--agent-server` LAN/QA sessions outside the Ferryx daemon.

## Standalone MCP (`ferryx-rd-client --mcp`)

Launch against a paired standalone host:

```sh
/absolute/path/to/ferryx-rd-client --host HOST --pairing-id PAIRING-ID \
  --pairing-store /absolute/path/to/pairings.json --mcp
```

### Tool reference (18 tools)

Mouse button values are `left`, `right`, and `middle`. Origin `(0, 0)` is top-left.

| Tool | Arguments |
| --- | --- |
| `remote_get_screen_info` | `{}` — returns dimensions, scale, displays, `active_display`, `host_os`, `cursor`, policy flags |
| `remote_take_screenshot` | Optional `format` (`png`/`jpeg`), `quality` (`1..100`), `max_edge`, `crop`, `normalized`, `include_cursor` — returns image + text metadata (`frame_id`, `age_ms`, cursor) |
| `remote_wait_for_screen_change` | Optional `last_frame_id`, `timeout_ms` |
| `remote_switch_display` | Required `display_index` |
| `remote_mouse_move` | Required `x`, `y`; optional `normalized` |
| `remote_mouse_click` | Required `x`, `y`; optional `button`, `count`, `normalized` |
| `remote_mouse_down` | Optional `button` |
| `remote_mouse_up` | Optional `button` |
| `remote_mouse_drag` | Required `start_x`, `start_y`, `end_x`, `end_y`; optional `button`, `steps`, `duration_ms`, `normalized` |
| `remote_mouse_scroll` | Required `dx`, `dy`; optional `x`, `y`, `normalized` |
| `remote_key_press` | Required `key`; optional `hold_ms` (50) |
| `remote_key_down` | Required `key` |
| `remote_key_up` | Required `key` |
| `remote_hotkey` | Required `keys`, e.g. `["Control","Shift","t"]` |
| `remote_type_text` | Required `text`; optional `delay_ms` (20), `paste_mode` (false) |
| `remote_release_all` | `{}` |
| `remote_clipboard_read` | `{}` |
| `remote_clipboard_write` | Required `text` |

## Standalone HTTP alternative (`--agent-server 19735`)

Loopback endpoints:

- `GET /api/v1/health`
- `GET /api/v1/screen/info`
- `GET /api/v1/screen/screenshot?format=png&max_edge=1280&include_cursor=true` (image in `base64`)
- `POST /api/v1/screen/display` with `{"display_index":0}`
- `GET /api/v1/clipboard` and `POST /api/v1/clipboard` with `{"text":"..."}`
- `POST /api/v1/input/action` and `POST /api/v1/input/batch`
- `POST /api/v1/session/disconnect`

Always call `remote_release_all` (or `{"action":"release_all"}`) after an error or before ending
the session. Closing MCP stdin releases tracked inputs automatically.
