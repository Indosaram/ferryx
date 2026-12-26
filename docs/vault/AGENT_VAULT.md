# Agent vault

Ferryx hosts the `keyferryx` broker inside its own daemon, so coding agents can use secrets
without ever receiving them. An agent names an item and an operation. The broker checks policy, asks
you, performs the operation and returns the redacted result.

## Using it

| Who | Where |
| --- | --- |
| Agent in a pane or a supervisor task | `ferryx-cli vault http\|exec\|fill\|need`, or the `ferryx-vault` MCP server |
| You, when asked | the approval card in the app, an OS notification, or your phone |
| You, any time | Settings > Vault: items, approvals, grants, providers, phones, which machine's vault to use |

- An item's value lives in the Ferryx vault, or in 1Password or Bitwarden and is read when used.
- You set on each item which hosts may receive it and in which header. An agent cannot change that.
- `need` opens a form on your side. The agent gets the item id, never what you typed.
- "Up to N times without asking" and Settings > Vault > Approvals cover a longer task with a limit
  on time and uses.

The operations and their guarantees are specified in keyferryx `docs/use-layer.md`.

## What runs where

| Piece | Location |
| --- | --- |
| Broker host | `crates/ferryx-vault/src/broker_host.rs` (`VaultBrokerHost`, `VaultBrokerSlot`) |
| Owner IPC dispatch | `crates/ferryx-vault/src/owner_ipc.rs` |
| MCP registration | `crates/ferryx-vault/src/mcp_register.rs` |
| `ferryx-cli vault` family and `vault mcp` server | `crates/ferryx-vault/src/cli.rs`, `crates/ferryx-vault/src/cli/` |
| Cloud provider secret migration | `crates/ferryx-vault/src/cloud_secrets.rs`, `src-tauri/src/cloud_host/secrets.rs` |
| Multi-device enrollment and sync | `crates/ferryx-vault/src/device_sync/`, `crates/ferryx-remote-gateway/src/remote/vault_sync_api.rs` |
| Another machine's vault | `crates/ferryx-vault/src/holder.rs`, `crates/ferryx-remote-gateway/src/remote/server/vault_routes.rs` |
| Phone approvals | `crates/ferryx-vault/src/approvers.rs`, `crates/ferryx-remote-gateway/src/remote/vault_approval_push.rs`, `mobile/src-tauri/src/biometric/approver.rs`, `ui/src/remote/vault/` |
| Supervisor identity | `crates/ferryx-daemon/src/supervisor_pass.rs`, `crates/ferryx-hub/src/vault_pass.rs` |
| Session rendezvous export | `src-tauri/src/terminal/pty.rs` (`VaultSessionEnv`, `apply_vault_env`) |
| Desktop commands | `src-tauri/src/ipc/vault_owner.rs`, `src-tauri/src/ipc/vault_mcp.rs` |
| Approval card | `ui/src/components/VaultApprovalCard.tsx` |
| Settings sections | `ui/src/components/settings/vault/` |
| Wire bridge | `ui/src/lib/vault.ts` |

The broker is a single writer. `VaultBrokerHost::start` acquires `<home>/broker.lock` and holds
it until `stop`; a second host in the same home reports `BROKER_BUSY` and leaves the first
untouched. A successor retries the lock for up to `BROKER_ACQUIRE_TIMEOUT` (10 s) in
`BROKER_ACQUIRE_RETRY` (100 ms) steps, so a rolling daemon handover does not lose the vault.

The broker home is `vault_home()`:

1. `FERRYX_VAULT_HOME` when set.
2. Otherwise `FERRYX_DATA_DIR/vault`.
3. Otherwise the platform app-data directory: `~/Library/Application Support/Ferryx/vault` on
   macOS, `%APPDATA%\Ferryx\vault` on Windows, `$XDG_DATA_HOME/Ferryx/vault` (or
   `~/.local/share/Ferryx/vault`) elsewhere.

A broker failure never stops the Ferryx daemon. The daemon starts degraded with one of
`KEYCHAIN_UNAVAILABLE`, `BROKER_BUSY`, or `BROKER_UNAVAILABLE`, and `VaultBrokerStatus`
reports `ready: false` plus that code.

## Two surfaces, one gate

- **Agent surface.** Published in the daemon runtime directory as `vault-agent.sock`, or as
  `vault-agent.port` plus `vault-agent.token` where there are no Unix sockets. It exposes only
  agent methods. Owner method names are refused there.
- **Owner surface.** There is no separate owner socket. Owner operations arrive as the daemon
  request `VaultOwnerV1 { op }`, are handed to `owner_ipc::dispatch`, and are executed by
  `keyferryx_core::service::owner::dispatch_owner`. That function runs the OS presence check
  inside the broker, so a local client cannot drive the owner surface directly.

The capability `vaultBrokerV1` is advertised only while this daemon generation holds the writer
lock, so a client sees the feature disappear when the broker is not serving.

## Per-session capability

Each agent pane gets its own capability, minted from the daemon before the PTY spawns
(`src-tauri/src/daemon/session_service.rs`, `mint_session_capability`). The principal is
`ferryx:<workspace>:<session>` (`crate::vault::session_principal`). The spawn then exports exactly
two variables, `KEYFERRYX_SOCKET` and `KEYFERRYX_SESSION_TOKEN`, or neither when the broker is not
ready (`apply_vault_env` in `src-tauri/src/terminal/pty.rs`). A pane therefore never inherits a
stale token from the daemon's own environment, and an agent cannot self-declare its principal:
the broker resolves the token to a principal through its signed capability map.

Closing the session revokes the capability and every lease issued to that principal
(`revoke_keeper_vault_capability` on close, `revoke_session_capability` in
`crates/ferryx-vault/src/broker_host.rs`). Revocation deliberately bypasses the owner presence prompt,
because a normal pane exit must not raise a biometric dialog; it removes only the calling
principal's grants.

Presence is Touch ID or the login password on macOS (LocalAuthentication), Windows Hello on
Windows, and polkit on Linux (action `org.keyferryx.approve`, installed by the .deb and .rpm). There
is no terminal yes/no fallback. On a Linux machine without a desktop, an owner command run in a
terminal asks there for the login password through `pkttyagent`.

## Owner operations

Dispatched through `VaultOwnerV1`:

`approvals.list`, `approvals.decide`, `item.add`, `item.update`, `item.delete`, `reveal`,
`import`, `policy.apply`, `policy.show`, `revoke`, `audit.tail`, `audit.verify`,
`audit.stats`.

Three more are answered by the daemon itself, without a presence prompt, because they only edit
agent configuration files and never touch a secret:

- `mcp.list` returns per-agent registration state.
- `mcp.set` takes `{ agent, enabled }` and registers or removes the `ferryx-vault` MCP server.
  A missing boolean `enabled` is `INVALID_ARGUMENT`; an unknown agent name is
  `AGENT_UNSUPPORTED`.
- `mcp.install_detected` registers `ferryx-vault` for every detected agent at once and returns the
  agents it `installed`, those `alreadyEnabled`, and those that `failed`.

Three cloud verbs are Ferryx-only and dispatched in `owner_ipc` rather than forwarded to the pinned
core (`dispatch_cloud_secrets`):

- `cloud.migrate_secrets` reads the named env file (or the daemon default) and writes one
  `api_key` item per provider, tagged `cloud-host`. It installs the internal policy rule beside the
  existing policy instead of replacing it, and the env file is never deleted.
- `cloud.provider_status` reports per-provider presence and requires presence, because it reads
  values.
- `cloud.set_secret` sets or clears one provider key.

`status` is also answered by the daemon (`owner_ipc::dispatch`), reading readiness, device id,
writer epoch and pending approvals straight from the broker, so `ferryx-cli vault status` and
`ferryx-cli vault init` do not depend on an owner `status` handler in the pinned core.

## MCP registration

Registration is started by the user, per agent, and reversible. Starting the daemon or the vault
broker never writes an agent config. The user registers one agent (its toggle in settings, or
`ferryx-cli vault mcp install <agent>`) or all detected agents at once (the install button in
settings, owner `mcp.install_detected`). The latter runs `mcp_register::auto_register`, which
registers `ferryx-vault` for every supported agent that:

- is installed: its MCP config file exists, its config directory exists (`~/.claude` for
  `claude`, the config file's directory for the others), or its CLI (`claude`, `codex`,
  `opencode`, `mhc`) is on `PATH`;
- is not opted out;
- has no `ferryx-vault` entry yet. An existing Ferryx-owned entry is left as is, and an entry the
  user edited is never touched.

Running it again is idempotent.

Turning an agent off in settings (`cmd_vault_mcp_set` / owner `mcp.set` with `enabled: false`) or
running `ferryx-cli vault mcp uninstall <agent|--all>` removes the entry and adds the agent to the
opt-out set in `<vault home>/mcp-auto.json` (`{"optedOut":["codex"]}`, written atomically).
Turning it back on, or `ferryx-cli vault mcp install <agent>`, removes it from the set. A missing
or corrupt opt-out file reads as an empty set, with a warning for the corrupt case. `mcp.list`
reports the set per row as `autoOptedOut`.

Earlier builds registered `mhc` in `~/.maho/agent/mcp.json`. While `mhc` is not registered in its
current file, `mcp.list` names an old file that still holds a Ferryx-owned entry as
`legacyConfigPath`, and settings offers to remove it. Uninstalling always cleans that file too; a
failure there is only logged.

| Agent | Config file | Format |
| --- | --- | --- |
| `claude` | `~/.claude.json` | `mcpServers` JSON |
| `codex` | `~/.codex/config.toml` | `[mcp_servers.<name>]` TOML |
| `opencode` | `$XDG_CONFIG_HOME/opencode/opencode.json` | `mcp` JSON with `type: "local"` |
| `mhc` | resolved by `resolve_mhc_config_path` | `mcpServers` JSON |

The entry is named `ferryx-vault` and runs `ferryx-cli` with the arguments `vault mcp`. On this
branch `ferryx-cli` dispatches `vault` to `crate::vault::cli::run_vault_cli`, so a registered
entry starts the stdio MCP server from the same binary the pane already runs.

Safety rules the implementation enforces:

- The existing file is copied verbatim to `<file>.ferryx-backup-<ts>` before any write.
- Sibling servers such as `mahord` and unrelated settings are preserved.
- An existing `ferryx-vault` entry that the user edited is neither overwritten (`NAME_TAKEN`)
  nor removed on uninstall.
- An entry counts as Ferryx-owned only when it matches the exact Ferryx shape, with any
  `ferryx-cli` executable path, so staged-generation upgrades stay recognized.
- A first `claude` registration uses `claude mcp add` when it is available, and a merged config
  write otherwise. `codex` always uses the config write, with `tool_timeout_sec = 360`: Codex ends
  a tool call after 60 s by default, before the owner had time to answer.
- While a request waits for the owner, the MCP server reports progress every 15 s to clients that
  ask for it, so a client that resets its timeout on progress (OpenCode) keeps waiting.

## Handover and shutdown

`drain_for_handover` clears readiness first, so `vaultBrokerV1` stops advertising before the
socket closes, then stops accepting new agent connections, drains in-flight requests bounded at
`DRAIN_TIMEOUT` (5 s), flushes leases and the audit chain, and drops the writer guard. It is
idempotent. `stop` delegates to it.

`restart_after_abort` re-acquires `broker.lock` after an aborted handover, clears the degraded
status, and restores readiness and `vaultBrokerV1`. It is a no-op while the broker is ready.

## Operator controls

- `FERRYX_DISABLE_VAULT_BROKER` (any value other than `0`) stops this process from starting the
  broker.
- In test builds the broker starts only when `FERRYX_VAULT_HOME` is set, so a test cannot take
  a developer's real vault.
- `KEYFERRYX_ALLOW_FILE_IDENTITY=1` permits the keyferryx file identity fallback on Linux hosts
  without a Secret Service. See [Keeping the vault on an always-on server](#keeping-the-vault-on-an-always-on-server).

## Security boundary

The device identity and the vault plaintext exist only inside the broker process. The agent
runs under the same OS user and can read the user's files, so the boundary is not "the agent
cannot read files". It is: no secret value is ever placed in an agent-controlled channel
except inside a pinned exec child, and no owner operation completes without a fresh OS presence
decision that the broker itself obtains.

For browser fills, the daemon verifies the GUI before forwarding authorization metadata, and
the GUI verifies the daemon against its live owner record. Windows keeps the loopback TCP
transport and attributes each established peer through GetExtendedTcpTable, checks the token
user SID, and verifies the GUI executable against this build or its published pid/start/image.
Missing or unreadable peer facts fail closed. The GUI publishes browser.port.gui in the
per-user runtime directory and does not broaden its inherited ACL.

Known residuals:

- An exec child holds the value in its environment for the life of that process.
- On Linux and Windows a same-user process can read the keystore item; only macOS gets a
  per-binary keychain ACL.
- Root, same-UID ptrace, and code injection into the broker are out of scope.
- An agent that can drive the GUI still cannot pass the OS presence prompt, but it can read
  whatever the owner chooses to show on screen.

## Multi-device enrollment and sync

Pairing a machine is the only step. `crates/ferryx-vault/src/auto_sync.rs` runs in every daemon that
owns a broker: for each paired host with a machine `Control` grant that is online, it enrolls this
vault there and keeps the two in sync. Status per host is `sync.status` (the Devices panel);
`sync.now` runs a round immediately.

- **Enrollment** is `POST /api/v1/vault/join/auto`. The host enrolls the caller's device with no
  code and no presence prompt (a headless host could not show one): the machine `Control` grant the
  owner approved at pairing time is the trust anchor, and it already lets the caller run commands
  on that host. The caller then binds the host's device through the same `joiner::complete_join`
  the code path uses (pull the host snapshot, push its own). An empty vault answers with one signed,
  empty batch, so it can be joined. The enrollment is audited with approver `machine_pairing`.
  `auto_enroll_paired_device` is not an owner-socket method, so a same-user process cannot reach it
  through `VaultOwnerV1`.
- **Device introductions** (`GET /api/v1/vault/devices/introduction`,
  `POST /api/v1/vault/devices/introduce`) exchange each side's signed device registry. The receiver
  accepts one only from an active device whose key verifies the signature. New active devices are
  enrolled and every live item is re-sealed, revocations are applied with the same lease revocation
  and rekey as an owner removal, and a device revoked locally stays revoked. This is what lets an
  item written on one machine be sealed to, relayed to and accepted by every other machine.
- **Sync** pulls the host snapshot and merges it, then pushes this vault's snapshot when its item
  set changed. A round runs every 20 s and after every owner write; a failing host backs off up to
  10 minutes on its own. A record whose writer is not an active device here is skipped (counted in
  `MergeResult.skipped`) instead of failing the batch.
- Removing a host's device in the Devices panel is final for that pairing: the host is not enrolled
  again until it is paired anew. A host that answers with a different vault (reinstalled) is
  enrolled again on the next round.
- The code-confirmed path (`device.join` / `device.approve`, `ferryx-cli vault join`) remains for a
  host reached by URL and bearer rather than through pairing. There the host derives the six-digit
  code from the stored pending join and compares it with what the user confirmed (`SAS_MISMATCH`,
  `SAS_NOT_CONFIRMED`), and a second device cannot replace a pending join (`JOIN_PENDING`).
- The host cannot remove its own device row.

## Using another machine's vault

A machine can use the vault of one machine it is paired with, its holder: Settings > Vault >
Devices, or `ferryx-cli vault holder use <host id>`. It then keeps no copy of your items and takes no
part in vault sync.

- The local broker still identifies the pane or supervisor task that asks. The request goes to the
  holder at `POST /api/v1/vault/use` over the paired end-to-end channel, and you approve there.
- `http` runs on the holder. `exec` and `fill` finish on the asking machine: the holder seals the
  value to that machine's attach key, for the exact program, digest and arguments, or the exact site,
  you approved. A login without a site is never sent to another machine.
  `fill` works for tabs of the desktop app and for the headless tabs of a machine without the app.
- On the holder the asker is `machine:<device id>/<its own principal>`. Only the device id is
  authenticated; the rest is that machine's claim.
- An unreachable holder is `HOLDER_OFFLINE`. The local vault is never used instead.
- A Linux server without a Secret Service can use a holder: its broker then keeps its own signing key
  in `<vault home>/identity.age` (mode 0600). That key opens none of your items.

## Keeping the vault on an always-on server

Agents can only use a holder that is running. To keep them working while your own computer is off,
make a Linux server the holder:

1. On the server, install Ferryx and run `ferryx-cli up`, then sign in with the same account. If you
   installed only `ferryx-cli`, add the approval action:
   `ferryx-cli vault polkit-policy | sudo tee /usr/share/polkit-1/actions/org.keyferryx.approve.policy`.
2. A server without a Secret Service cannot protect the vault key with an OS keystore. Accept a key
   file in `<vault home>/identity.age` (mode 0600, not encrypted) by writing
   `KEYFERRYX_ALLOW_FILE_IDENTITY=1` to `~/.config/environment.d/60-ferryx-vault.conf` and running
   `systemctl --user daemon-reload` before `ferryx-cli up`. Whoever can read that user's files can then
   open the vault, so use a server only you administer.
3. Your items arrive by vault sync from the computers paired with the server. You can also run
   `ferryx-cli vault add` there over SSH; it asks for the login password of that user.
4. Accept your phone with `ferryx-cli vault approver requests` and `ferryx-cli vault approver accept
   <id>`. From then on you approve from the phone.
5. On each machine that should use the server: `ferryx-cli vault holder use <host id>`.

## Approving from a phone

The phone makes an Ed25519 key in its biometric store and asks to be accepted. You accept it once in
Settings > Vault > Approvals, after comparing the code on both screens and confirming with the OS.
From then on the phone signs each answer after its own biometric check. The signature covers the
exact request, the limits you chose and, for `need`, the item you typed. A phone can always refuse a
request; it can approve only after it was accepted. Removing it takes effect at once.

## What this page does not cover

The pinned `keyferryx` core still has no socket-reachable `status` or `policy.check` handler.
Ferryx answers `status` in `owner_ipc::dispatch`, and answers the bare `devices` method the pinned
CLI sends for `ferryx-cli vault devices` with the active device list (the same rows as
`devices.list`).

## Related

- [PASSWORD_VAULT.md](../browser/PASSWORD_VAULT.md) for the browser login store.
- `keyferryx` `THREAT_MODEL.md` for the full threat model of the core library.
