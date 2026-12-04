# Agent vault

Ferryx hosts the `keyferryx` broker inside its own daemon, so coding agents can use secrets
without ever receiving them. The agent asks for a lease; the broker checks policy, asks you for
an OS presence confirmation, and uses the value inside its own process. The agent gets a lease
token, never the secret.

This page describes the working tree on `feat/agent-vault-v2-20261128`. Some of what follows is
committed (broker host, owner IPC, MCP registration) and some is not yet committed (`vault/cli.rs`,
the unified browser store, the per-session export in `pty.rs`, cloud secret migration, device sync,
and remote leases). Code paths are cited so a reader can check each statement against the tree; a
fresh checkout of the branch alone will not contain the uncommitted files.

## What runs where

| Piece | Location |
| --- | --- |
| Broker host | `src-tauri/src/vault/broker_host.rs` (`VaultBrokerHost`, `VaultBrokerSlot`) |
| Owner IPC dispatch | `src-tauri/src/vault/owner_ipc.rs` |
| MCP registration | `src-tauri/src/vault/mcp_register.rs` |
| `ferryx-cli vault` family and `vault mcp` server | `src-tauri/src/vault/cli.rs`, `src-tauri/src/vault/cli/` |
| Cloud provider secret migration | `src-tauri/src/vault/cloud_secrets.rs`, `src-tauri/src/cloud_host/secrets.rs` |
| Multi-device enrollment and sync | `src-tauri/src/vault/device_sync/`, `src-tauri/src/remote/vault_sync_api.rs` |
| Remote sealed leases | `src-tauri/src/vault/remote_lease.rs`, `src-tauri/src/vault/remote_service.rs` |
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
`src-tauri/src/vault/broker_host.rs`). Revocation deliberately bypasses the owner presence prompt,
because a normal pane exit must not raise a biometric dialog; it removes only the calling
principal's grants.

Presence is Touch ID or the login password on macOS (LocalAuthentication), Windows Hello on
Windows, and polkit on Linux. There is no terminal yes/no fallback.

## Owner operations

Dispatched through `VaultOwnerV1`:

`approvals.list`, `approvals.decide`, `item.add`, `item.update`, `item.delete`, `reveal`,
`import`, `policy.apply`, `policy.show`, `revoke`, `audit.tail`, `audit.verify`,
`audit.stats`.

Two more are answered by the daemon itself, without a presence prompt, because they only edit
agent configuration files and never touch a secret:

- `mcp.list` returns per-agent registration state.
- `mcp.set` takes `{ agent, enabled }` and registers or removes the `ferryx-vault` MCP server.
  A missing boolean `enabled` is `INVALID_ARGUMENT`; an unknown agent name is
  `AGENT_UNSUPPORTED`.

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

Registration is opt-in per agent and reversible. `src-tauri/src/vault/mcp_register.rs` never
runs on its own; a caller must invoke `install`, `uninstall`, or `uninstall_all` after an
explicit user action.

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
- `claude` and `codex` registration uses the vendor CLI (`claude mcp add`, `codex mcp add`)
  when it is available, and falls back to a merged config write otherwise.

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
  without a Secret Service. It is a test and CI affordance, not a recommended default.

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

`vaultSyncV1` is served on the paired-host machine channel by `src-tauri/src/remote/vault_sync_api.rs`
and dispatched by `src-tauri/src/vault/owner_ipc.rs` over `src-tauri/src/vault/device_sync/`. Every
route requires the machine `Control` scope; enrollment and removal additionally require OS presence.

- `device.join` records a pending join and returns the host's **public** keys only. The joining
  device derives the six-digit code itself from those keys and its own request; the host derives
  the same code independently. Neither side is handed the value the other compares against.
- `device.approve` / `devices.approve_join` re-derive the code from the stored pending join and
  compare it with what the user confirmed. A mismatch is `SAS_MISMATCH`; an absent code is
  `SAS_NOT_CONFIRMED`. Both leave the pending join in place so the user can retry.
- A second device cannot replace a pending join (`JOIN_PENDING`); the same device may re-request.
- The host cannot remove its own device row.

## Remote sealed leases

`vaultRemoteLeaseV1` (`src-tauri/src/vault/remote_lease.rs`) keeps the vault off a remote machine
entirely. The vault-owning master evaluates policy and obtains broker-side presence, then seals one
time-bounded lease plus its value to the remote machine's X25519 attach public key over
`sealed_offer`; the remote holds unsealed grants only in `Zeroizing` memory and honours
`VaultRevokeV1` immediately. `Purpose::Http` is refused for remote delivery
(`HTTP_EXECUTED_ON_MASTER_ONLY`), so header injection never leaves the master.

## What this page does not cover

The pinned `keyferryx` core still has no socket-reachable `status`, `devices`, or `policy.check`
handler. Ferryx answers `status` in `owner_ipc::dispatch`, but `ferryx-cli vault devices` forwards
the pinned CLI's `devices` verb, which sends the bare method `devices`; that name is not in
`is_device_sync_method` and has no arm in `dispatch_owner`, so it reports method-not-available. Use
`devices.list` or `devices.pending_joins` through the owner IPC, or the Devices panel in the UI.

## Related

- [PASSWORD_VAULT.md](../browser/PASSWORD_VAULT.md) for the browser login store.
- `keyferryx` `THREAT_MODEL.md` for the full threat model of the core library.
