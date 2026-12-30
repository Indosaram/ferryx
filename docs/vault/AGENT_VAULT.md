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

The broker is `crates/keyferryx-core` and `crates/keyferryx` in this repository, absorbed from
keyferryx (see `THIRD_PARTY_NOTICES.md`); these copies are the source of truth. The operations and
their guarantees are specified in `crates/keyferryx-core/src/service/use_layer.rs`.

## What runs where

| Piece | Location |
| --- | --- |
| Broker host | `crates/ferryx-vault/src/broker_host.rs` (`VaultBrokerHost`, `VaultBrokerSlot`) |
| Owner IPC dispatch | `crates/ferryx-vault/src/owner_ipc.rs` |
| MCP registration (shared vault + browser registrar) | `crates/ferryx-vault/src/mcp_register.rs`, `crates/ferryx-cli/src/browser_mcp/mcp_registration.rs` |
| `ferryx-cli vault` family and `vault mcp` server | `crates/ferryx-vault/src/cli.rs`, `crates/ferryx-vault/src/cli/` |
| Cloud provider secret migration | `crates/ferryx-vault/src/cloud_secrets.rs`, `src-tauri/src/cloud_host/secrets.rs` |
| Multi-device enrollment & causal MVR sync (`vaultSyncV1` + `vaultCausalV1`) | `crates/ferryx-vault/src/device_sync/`, `crates/ferryx-vault/src/auto_sync.rs`, `crates/ferryx-remote-gateway/src/remote/vault_sync_api.rs` |
| Encrypted account mailbox & unified machine removal | `crates/ferryx-vault/src/account_mailbox_state.rs`, `crates/ferryx-browser-host/src/vault_account_mailbox.rs` |
| Synced agent policy (stricter-wins merge) | `crates/ferryx-vault/src/policy_sync.rs` |
| Remote-attested approvals (`remoteApprovalV1`) | `crates/ferryx-remote-gateway/src/remote/remote_approval.rs`, `src-tauri/src/ipc/remote_approval.rs` |
| Another machine's vault | `crates/ferryx-vault/src/holder.rs`, `crates/ferryx-remote-gateway/src/remote/server/vault_routes.rs` |
| Phone approvals | `crates/ferryx-vault/src/approvers.rs`, `crates/ferryx-remote-gateway/src/remote/vault_approval_push.rs`, `mobile/src-tauri/src/biometric/approver.rs`, `ui/src/remote/vault/` |
| Supervisor identity | `crates/ferryx-daemon/src/supervisor_pass.rs`, `crates/ferryx-hub/src/vault_pass.rs` |
| Session rendezvous export | `src-tauri/src/terminal/pty.rs` (`VaultSessionEnv`, `apply_vault_env`) |
| Desktop commands | `src-tauri/src/ipc/vault_owner.rs`, `src-tauri/src/ipc/vault_mcp.rs` |
| Approval card (local + remote) | `ui/src/components/VaultApprovalCard.tsx`, `ui/src/lib/remoteApprovals.ts` |
| Settings & conflict resolution UI | `ui/src/components/settings/vault/`, `ui/src/components/settings/vault/VaultItemConflictPanel.tsx` |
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

### Panes whose vault is off

A launch profile with `vault: false` gets no capability, and so does every pane it opens: the bar
is inherited by every descendant, and an agent pane keeps it in its stored profile, so a resume has
it too. Such a pane may still report its agent's hooks, ask its supervisor, open child panes (also
vault-off) and read or drive other vault-off panes. Every other daemon request is refused, among
them the owner's agent memory, mail and browser and any other pane's screen, replies or input
(`open_to_vault_barred` in `crates/ferryx-daemon/src/daemon/server/request_dispatch.rs`). The
daemon reads the caller's standing on every such request, not once per connection. A vault-off
pane cannot open a pane on an SSH project, whose own daemon could not keep the bar.

A launch profile (role, instructions, MCP servers, permission, vault) is honoured only by the daemon
that spawns the pane. Paired hosts and SSH projects refuse every profile
(`LAUNCH_PROFILE_REMOTE_REFUSED`), so a supervisor or worker pane with a profile runs only on the
machine whose daemon holds it. This fails closed by design: nothing is spawned without its profile.

The daemon also tells the broker how far it trusts each agent-surface connection
(`CallerTrust`, passed by `crates/ferryx-vault/src/peer_gate.rs`). A process inside a permitted
pane, or at your own terminal, is verified. A process the daemon cannot tie to a pane (no terminal
of its own, as a detached or `setsid` descendant has) is unverified: a policy `allow`, wildcard
included, then asks you instead of answering silently, and listing items needs approval. A
capability it presents still vouches for it. A process inside a vault-off pane, or one presenting
a capability of a pane it does not run in, is refused outright.

## `ferryx-cli vault` commands

`ferryx-cli` dispatches `vault` to `crate::vault::cli::run_vault_cli` (before paired-host prefix
parsing). Running `ferryx-cli vault daemon` is refused with exit 2 because Ferryx hosts the
broker inside `ferryx-cli --daemon`.

### Agent commands (agent socket)

```
ferryx-cli vault status [--json]
ferryx-cli vault whoami
ferryx-cli vault list [--json]
ferryx-cli vault request --item <id> --purpose <purpose> --reason <text> [--json]
ferryx-cli vault exec --item <id> --env <VAR> --lease <token> --program <path> [--json]
ferryx-cli vault http --item <id> --lease <token> --method <METHOD> --url <url> [--header <k:v>] [--body <text>] [--json]
ferryx-cli vault leases [lease_id]
```

- `status` queries the agent socket first, enriches with `sync.status` when available
  (`accountSyncEnabled`, `rotationPending`, `accountLastSync`, `accountPendingCount`, and
  per-device `route`, `lastSync`, `pendingCount`), and falls back to daemon `VaultStatusV1` when
  the broker is degraded.
- `list` prints item metadata summaries only; it never returns secrets.
- `exec` pins the executable path and SHA-256 (`PROGRAM_MISMATCH`, `PROGRAM_CHANGED`) and refuses
  unapproved interpreters (`INTERPRETER_REFUSED`).
- `http` injects the leased header only on allowed hosts, drops it on cross-origin redirects,
  redacts echoed secrets from the response body, and refuses attempts to override the leased
  header (`FORBIDDEN_HEADER_OVERRIDE`).

### Owner commands (presence-gated via daemon `VaultOwnerV1`)

```
ferryx-cli vault init
ferryx-cli vault add <kind> ...
ferryx-cli vault edit <id> ...
ferryx-cli vault rm <id>
ferryx-cli vault reveal <id>
ferryx-cli vault approvals [--watch]
ferryx-cli vault approve <id>
ferryx-cli vault reject <id>
ferryx-cli vault revoke ...
ferryx-cli vault policy <show|apply|check>
ferryx-cli vault audit <tail|verify|stats>
ferryx-cli vault import <kdbx|bitwarden>
ferryx-cli vault import-env [<file>] [--cleanup] [--json]
ferryx-cli vault devices
ferryx-cli vault join begin --host <base-url> --token-stdin [--name <name>]
ferryx-cli vault join confirm --code <XXX-XXX> --token-stdin
ferryx-cli vault join status
ferryx-cli vault join cancel
```

- `vault join` never accepts a bearer in argv (`--token` is refused with exit 2); supply it on
  stdin (`--token-stdin`) or in `FERRYX_VAULT_JOIN_TOKEN`.
- `vault import-env` migrates cloud provider keys from the plaintext env file into the vault
  (never deleting the env file).

### MCP server & registration commands

```
ferryx-cli mcp status [--json]
ferryx-cli mcp register <claude|codex|opencode|mhc|--all> [--json]
ferryx-cli mcp unregister <claude|codex|opencode|mhc|--all> [--json]

ferryx-cli vault mcp
ferryx-cli vault mcp list [--json]
ferryx-cli vault mcp install <agent> [--json]
ferryx-cli vault mcp uninstall <agent|--all> [--json]
```

## Owner operations

Dispatched through `VaultOwnerV1`:

`approvals.list`, `approvals.decide`, `item.add`, `item.update`, `item.delete`, `reveal`,
`import`, `policy.apply`, `policy.show`, `revoke`, `audit.tail`, `audit.verify`, `audit.stats`.

Additional daemon-side owner methods in `crates/ferryx-vault/src/owner_ipc.rs`:

- **MCP registration (no presence prompt):** `mcp.list`, `mcp.set`, `mcp.install_detected`.
- **Sync, policy sync, and conflict resolution:** `status`, `sync.status`, `sync.now`,
  `items.restorable`, `policy.sync_status`, `remote_approvals.list`, `remote_approvals.decide`.
- **Device enrollment & sync:** `device.list` / `devices` / `devices.list`,
  `devices.pending_joins`, `device.join`, `device.approve` / `devices.approve_join`,
  `device.reject`, `device.remove` / `devices.remove`, `device.sync_snapshot`, `device.sync_apply`,
  `device.introduction`, `device.introduce`, `browser_sync.seal_key`, `browser_sync.unseal_key`.
- **Paired/legacy joiner:** `join.status`, `join.cancel`, `join.begin_paired`,
  `join.confirm_paired`, `join.pending_hosts`, `join.confirm`.
- **Cloud provider secrets (`dispatch_cloud_secrets`):** `cloud.migrate_secrets`,
  `cloud.provider_status`, `cloud.set_secret`, `cloud.provider_secret`, `cloud.run_secret`.
- **Remote exec pins:** `remote.pins.list`, `remote.pins.upsert`, `remote.pins.remove`,
  `remote.pins.digest`.

## MCP registration

Registration is always explicit, user-started, and reversible. Starting the daemon, starting the
vault broker, or running `ferryx-cli up` never writes an agent config automatically (`ferryx-cli
up` only prints `ferryx-cli mcp register <claude|codex|opencode|mhc|--all>` as an optional next
step).

- **Unified registration (`ferryx-cli mcp register|unregister|status`):** registers or removes
  BOTH `ferryx-browser` (`ferryx-cli browser mcp`) and `ferryx-vault` (`ferryx-cli vault mcp`)
  together through the single `crates/ferryx-vault/src/mcp_register` registrar.
- **Vault-only registration:** Settings > Vault toggles (`cmd_vault_mcp_set`, `mcp.set`),
  `mcp.install_detected` (`mcp_register::auto_register`), or `ferryx-cli vault mcp install|uninstall`.

Turning an agent off in settings or uninstalling `ferryx-vault` adds the agent to the opt-out set
in `<vault home>/mcp-auto.json` (`{"optedOut":["codex"]}`); installing/registering clears it.
Earlier builds registered `mhc` in `~/.maho/agent/mcp.json`; `mcp.list` surfaces any remaining
Ferryx-owned entry as `legacyConfigPath`, and uninstalling cleans it too.

| Agent | Config file | Format |
| --- | --- | --- |
| `claude` | `~/.claude.json` | `mcpServers` JSON |
| `codex` | `~/.codex/config.toml` | `[mcp_servers.<name>]` TOML |
| `opencode` | `$XDG_CONFIG_HOME/opencode/opencode.json` | `mcp` JSON with `type: "local"` |
| `mhc` | resolved by `resolve_mhc_config_path` | `mcpServers` JSON |

The entry is named `ferryx-vault` and runs `ferryx-cli` with the arguments `vault mcp`.
`ferryx-cli` dispatches `vault` to `crate::vault::cli::run_vault_cli`, so a registered entry starts
the stdio MCP server from the same binary the pane already runs.

Safety rules enforced on every write:

- Existing files are copied verbatim to `<file>.ferryx-backup-<ts>` before any edit.
- Sibling servers such as `mahord` and unrelated settings are preserved byte-for-byte.
- A user-edited `ferryx-vault` or `ferryx-browser` entry is never overwritten (`NAME_TAKEN`) and
  never removed on uninstall.
- An entry counts as Ferryx-owned only when it matches the exact Ferryx shape, with any
  `ferryx-cli` executable path, so staged-generation upgrades stay recognized.
- A first `claude` registration uses `claude mcp add` when it is available, and a merged config
  write otherwise. `codex` always uses the config write, with `tool_timeout_sec = 360`: Codex ends
  a tool call after 60 s by default, before the owner had time to answer.
- While a request waits for the owner, the MCP server reports progress every 15 s to clients that
  ask for it, so a client that resets its timeout on progress (OpenCode) keeps waiting.

## Multi-device enrollment, causal MVR sync, and conflict resolution

Pairing a machine is the only step for paired hosts (`crates/ferryx-vault/src/auto_sync.rs`): for
each online paired host with a machine `Control` grant, the daemon auto-enrolls via
`POST /api/v1/vault/join/auto` (audited with approver `machine_pairing`), exchanges signed device
registries (`GET /api/v1/vault/devices/introduction`, `POST /api/v1/vault/devices/introduce`),
and syncs every 20 s and after every owner write (with per-host exponential backoff up to 10 min).
The SAS code-confirmed path (`ferryx-cli vault join`, `SAS_MISMATCH`, `SAS_NOT_CONFIRMED`,
`JOIN_PENDING`) remains for hosts reached by URL and bearer.

### Causal MVR sync (`vaultCausalV1`)

Devices advertise both `vaultSyncV1` and `vaultCausalV1` (`crates/ferryx-vault/src/device_sync.rs`):

- **No silent drops on concurrent edits.** `keyferryx_core::store` tracks causal ancestors per
  item and keeps concurrent conflicting writes as a multi-value register (MVR, `MergeApplyOutcome`)
  instead of silently discarding one edit by wall clock.
- **Sealed tombstones and restorable deletes.** Deletes carry causal tombstones so a concurrent
  edit vs delete stays visible, and deleted items with restorable heads appear via
  `items.restorable`.
- **Parked undecryptable records.** If a device receives a record sealed before it was enrolled
  (so it cannot decrypt yet), it parks the signed ciphertext intact (up to `MAX_DEVICES` per item)
  and relays it untouched until an enrolled device that can decrypt re-seals it to all active
  devices.
- **Backward compatibility.** When talking to a peer that lacks `vaultCausalV1`,
  `build_sync_batches_for_peer(..., false)` omits causal tombstone fields so older builds verify
  the legacy signature cleanly.
- **Explicit conflict resolution.** Settings > Vault (`VaultItemConflictPanel.tsx`) surfaces
  concurrent versions and restorable deletes so the owner picks or merges the winning version
  after OS presence confirmation.

## Encrypted account mailbox sync

`crates/ferryx-browser-host/src/vault_account_mailbox.rs` complements direct 20 s paired-host sync
so machines do not need to be online at the same time. It rides the `ferryx-account` sync store's
`vault` collection (independent 32 MiB default quota, `FERRYX_VAULT_SYNC_QUOTA_BYTES`; see
[SYNC.md](../browser/SYNC.md)):

- **Explicit preference (`vault.accountSync`).** Persisted in `<vault home>/account-sync.json`.
  Non-secret sync health (`accountSyncEnabled`, `accountLastSync`, `accountPendingCount`,
  `rotationPending`, per-device `route`, `lastSync`, `pendingCount`) is persisted in
  `<vault home>/account-sync-telemetry.json` and reported by `sync.status` and
  `ferryx-cli vault status [--json]`.
- **Double sealing & blind record IDs.** Every signed, age-sealed `SyncItemRecord`,
  `VaultDeviceIntroV1`, or `SealedVaultPolicyRecord` is wrapped in a `VaultMailboxEnvelope` and
  encrypted a second time with the account's `SyncKey` (`XChaCha20-Poly1305` bound to AAD
  `("vault", record_id, server_version)`). Record IDs are domain-separated `HMAC-SHA256(sync_key,
  ...)` tags (`ferryx-vault-item-id-v1\0`, `ferryx-vault-device-id-v1\0device\0`,
  `ferryx-vault-chunk-id-v1\0chunk\0`, `ferryx-vault-policy-id-v1\0policy\0`), hiding item IDs,
  device IDs, versions, titles, and secrets from the account server. Plaintext items, titles,
  private keys, and audit logs are never uploaded.
- **Chunking (> 56 KiB).** Envelopes exceeding `VAULT_INLINE_ENVELOPE_MAX_BYTES` (56 KiB) split
  into immutable content-addressed 36 KiB plaintext chunks (`VAULT_CHUNK_PLAINTEXT_BYTES`, up to
  512 chunks) written ahead of a manifest record and verified by SHA-256 on reassembly.
- **Recipient self-healing.** Envelopes record `recipientDeviceIds` inside the outer ciphertext.
  Any device that can decrypt an item re-seals it whenever an active enrolled device is missing or
  a revoked device is still listed; devices that cannot decrypt park the record safely.

### Unified machine removal and key rotation

Removing a synced machine runs a crash-safe, persisted 5-step state machine
(`<vault home>/removal-rotation.json`) covering both vault and browser sync:

1. `PullAndMerge` — pull latest state before revoking.
2. `RevokeLocally` — revoke the device and its leases in the local vault store.
3. `VaultRekey` — re-seal every live vault item only to remaining active devices.
4. `RotateSyncKey` — apply all known revocations, rotate the account sync key
   (`PUT /api/account/v1/sync/key`, changing the recovery secret), and seal the new key only to
   active unrevoked vault devices.
5. `ReuploadAll` -> `Done` — re-upload active browser and vault records under the new key.

If the account server is unreachable, steps 2 and 3 still finish immediately locally while
`rotationPending` is surfaced in `vault status` and the Vault UI and retried automatically once
the server returns.

## Remote-attested approvals from another machine (`remoteApprovalV1`)

`crates/ferryx-remote-gateway/src/remote/remote_approval.rs` allows pending vault approvals (and
high-risk headless browser approvals via `RemoteBrowserApprovalHook`) on a headless machine to be
answered from another online same-account machine running the Ferryx desktop app:

- **Offer and resolution.** The target emits `remoteApprovalOffered` (and
  `remoteApprovalResolved` once decided or expired so cards on other machines close) over the
  authenticated Machine + Control paired channel. Offers carry a target-issued single-use 32-byte
  nonce, a request digest, and a 120 s lifetime (`REMOTE_APPROVAL_TTL_SECS`).
- **Signed attestation.** Approving runs OS presence on the approving desktop machine and signs an
  Ed25519 envelope over `ferryx-remote-approval-decision-v1\0` (plus a `keyferryx-core`
  `RemoteAttestation` for vault approvals) binding target device id, approval id, request digest,
  nonce, decision (`approve`/`deny`, `interpreterApproved`, `ttl`), expiry, and signer device id,
  posted to `POST /api/v1/vault/approvals/{approval_id}/decide`. Denying requires no local OS
  presence.
- **Strict local-only boundary.** `reveal`, export, device approval, policy changes, and removing
  a device NEVER accept remote attestation and are refused with `APPROVAL_ACTION_LOCAL_ONLY`.
- **Audited typed refusals.** Every verification failure is audited and returned with a stable
  code: `APPROVAL_NONCE_REPLAYED`, `APPROVAL_WRONG_TARGET`, `APPROVAL_DIGEST_MISMATCH`,
  `APPROVAL_SIGNER_REVOKED`, `APPROVAL_EXPIRED`, `APPROVAL_SELF_SIGNED`,
  `APPROVAL_ALREADY_DECIDED`, `APPROVAL_ACTION_LOCAL_ONLY`, `APPROVAL_FORBIDDEN_TRANSPORT`,
  `APPROVAL_SIGNATURE_INVALID`, `APPROVAL_NOT_FOUND`, `APPROVAL_INVALID_REQUEST`,
  `APPROVAL_INTERPRETER_REFUSED`, `APPROVAL_INVALID_TTL`, `APPROVAL_PRESENCE_DENIED`.

## Synced agent policy (stricter-wins merge)

`crates/ferryx-vault/src/policy_sync.rs` syncs portable owner policy across active vault devices as
one signed, age-sealed `SealedVaultPolicyRecord` carried in `VaultMailboxEnvelope::Policy` and
over direct paired-host HTTP (`GET`/`POST /api/v1/vault/policy`):

- **Active-device signer check.** A remote policy applies only when its Ed25519 signature over
  `ferryx-vault-policy-sync-v1\0` verifies against an enrolled, unrevoked vault device in
  `store.devices`. Updates from removed, revoked, or unknown devices or with invalid signatures
  are refused (`POLICY_UNTRUSTED_SIGNER`, `POLICY_BAD_SIGNATURE`) and surfaced via
  `policy.sync_status`.
- **Local-only exclusions.** Rules bound to one machine's sessions or local paths, and the
  internal cloud rule (`ferryx:internal:cloud_host`), are stripped on export, ignored on import,
  and re-attached locally on apply. Leases, session tokens, principals, and audit logs never leave
  the machine.
- **Stricter-wins concurrent merge.** Concurrent edits to matching `(principal, machine, item,
  purpose)` rules merge via a commutative, associative, idempotent join-semilattice:
  `deny > ask > allow`, shorter TTL wins, smaller `max_uses` wins, and `deny`/`ask` rules are
  ordered ahead of `allow` rules so an `allow` never loosens a concurrent `deny` or `ask`.
  Tightened rules are surfaced as `PolicySyncMergeNotice` entries in Settings > Vault > Policy.
- **Broker boundary.** Remote policy applies exclusively through `Broker::apply_synced_policy`
  (locally re-signed, live policy updated, signed audit entry written) and is never exposed through
  `dispatch_owner` or the agent socket.

## Handover, shutdown, and operator controls

`drain_for_handover` clears readiness first, so `vaultBrokerV1` stops advertising before the
socket closes, then stops accepting new agent connections, drains in-flight requests bounded at
`DRAIN_TIMEOUT` (5 s), flushes leases and the audit chain, and drops the writer guard. It is
idempotent. `stop` delegates to it. `restart_after_abort` re-acquires `broker.lock` after an
aborted handover and restores `vaultBrokerV1`.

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
decision that the broker itself obtains (or a verified `remoteApprovalV1` attestation for
non-local-only approvals).

For browser fills, the daemon verifies the GUI before forwarding authorization metadata, and
the GUI verifies the daemon against its live owner record. Windows keeps the loopback TCP
transport and attributes each established peer through GetExtendedTcpTable, checks the token
user SID, and verifies the GUI executable against this build or its published pid/start/image.
Missing or unreadable peer facts fail closed. The GUI publishes `browser.port.gui` in the
per-user runtime directory and does not broaden its inherited ACL.

Known residuals:

- An exec child holds the value in its environment for the life of that process.
- On Linux and Windows a same-user process can read the keystore item; only macOS gets a
  per-binary keychain ACL.
- Root, same-UID ptrace, and code injection into the broker are out of scope.
- An agent that can drive the GUI still cannot pass the OS presence prompt, but it can read
  whatever the owner chooses to show on screen.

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

The `keyferryx` core still has no socket-reachable `status` or `policy.check` handler.
Ferryx answers `status` in `owner_ipc::dispatch`, and answers the bare `devices` method the
CLI sends for `ferryx-cli vault devices` with the active device list (the same rows as
`devices.list`).
## Related

- [SYNC.md](../browser/SYNC.md) for the encrypted account store and browser sync.
- [PASSWORD_VAULT.md](../browser/PASSWORD_VAULT.md) for the browser login store.
- [REMOTE_LEASE_THREAT_MODEL.md](./REMOTE_LEASE_THREAT_MODEL.md) for `vaultRemoteLeaseV1`.
- [Security boundary](#security-boundary) above for the threat model; the broker source is
  `crates/keyferryx-core`.
