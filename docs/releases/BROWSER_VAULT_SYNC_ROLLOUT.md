# Browser & Vault Everywhere Rollout Runbook

This is the canonical operator runbook for rolling out shared daemon-owned browser sync
(`browserRegistryV1`, `browserProfileHandoverV1`, `browserSyncV1`), paired remote browser
automation (`browserAgentV1`, `browserLoginHandoffV1`), causal vault sync (`vaultCausalV1`),
the encrypted vault account mailbox (`vault` collection), synced agent policy, and remote-attested
approvals (`remoteApprovalV1`).

> **HARD OPERATOR GATE — DO NOT SKIP**
>
> 1. **No production deployment without explicit owner go.** Deploying `ferryx-account` /
>    `ferryx-relay`, upgrading live machine daemons, releasing desktop apps, or running the live
>    two-machine verification on the owner's real Air and Pro machines (`IS-1`, `IS-3`, `IS-8`,
>    `IS-11`) happens **ONLY after the owner gives explicit go**.
> 2. **Never kill production daemons outside zero-loss handover.** Always upgrade running daemons
>    through `--handover-from` (or the supervised binary upgrade flow). Never run `kill -9` /
>    `pkill` against a live daemon, and never modify live vaults (`vault.db`), browser profiles
>    (`browser-cef/`), or `FERRYX_ACCOUNT_DATA_DIR` without explicit owner approval.
> 3. **Zero-secret logging invariant.** Never print, log, paste into chat, or commit recovery
>    secrets (`FXS1-*`), vault secrets, cookies, `localStorage` entries, page text, item titles,
>    or raw private URLs during rollout, verification, or incident triage.

## Pre-Deploy Gate (Required Before Requesting Owner Go)

Every gate below must pass on the exact release commit before requesting owner go:

1. **Isolated two-machine QA proof passes 100% (`IS-1` through `IS-15`):**
   ```bash
   bun test scripts/qa/browser-vault-everywhere/harness.test.mjs
   bun scripts/qa/browser-vault-everywhere/run.mjs \
     --out-dir .omo/evidence/browser-vault-everywhere/pre-deploy \
     --require-engine
   ```
   Confirm `result.json` reports `"overall": "PASS"`, every `IS-1`..`IS-15` row (including all
   six `IS-15` degraded/rolling-upgrade subchecks) is `"PASS"`, and `"leakScan": { "leakCount": 0, "clean": true }`.
2. **Release artifacts assembled & signed** per [LOCAL_RELEASE_RUNBOOK.md](./LOCAL_RELEASE_RUNBOOK.md):
   - Headless server binaries (`ferryx-account`, `ferryx-relay`) built with
     `--no-default-features --features server` (never bundling desktop or `vault-scripted-presence`).
   - Production desktop app & `ferryx-cli` built **without** `vault-scripted-presence` (OS presence
     boundary strictly enforced: Touch ID / Windows Hello / polkit).
3. **Rollback packages staged and verified:** retain the exact previous known-good binary and
   checksum for `ferryx-account`, `ferryx-relay`, daemon/CLI, and desktop app so every phase can
   be reversed immediately.

---

## Phased Rollout Order

The rollout MUST execute strictly in three ordered phases so every intermediate mixed-version
state remains backward-compatible and zero-loss:

```text
Phase 1: Account service (ferryx-account / ferryx-relay)
   └─> Phase 2: Machine daemons (zero-loss --handover-from)
          └─> Phase 3: Desktop apps (browserRegistryV1 + browserSyncV1 + SetAppSeen(Aware))
```

Never deploy Phase 3 ahead of Phase 2, and never deploy Phase 2 ahead of Phase 1 when expecting
long-poll, `sharedTabs`, or `vault` mailbox sync.

---

### Phase 1 — Account Service First (`ferryx-account` / `ferryx-relay`)

#### 1.1 Pre-Deploy Backup & Integrity Verification (Mandatory)

Before stopping or replacing `ferryx-account` (or combined `ferryx-relay`), take a consistent
offline or SQLite-online backup of `FERRYX_ACCOUNT_DATA_DIR` (`account-store.sqlite3` plus the
account signing key and metadata):

```bash
export ACCOUNT_DIR=/srv/ferryx/account-data
export BACKUP_DIR=/srv/ferryx/backups/account-pre-bve-$(date -u +%Y%m%dT%H%M%SZ)
mkdir -p "$BACKUP_DIR" && chmod 700 "$BACKUP_DIR"

# Consistent SQLite snapshot (safe against live WAL)
sqlite3 "$ACCOUNT_DIR/account-store.sqlite3" ".backup '$BACKUP_DIR/account-store.sqlite3'"
cp -a "$ACCOUNT_DIR/account-signing-key" "$BACKUP_DIR/" 2>/dev/null || true

# Verify backup integrity and current schema version BEFORE deploying
sqlite3 "$BACKUP_DIR/account-store.sqlite3" "PRAGMA integrity_check;"
sqlite3 "$BACKUP_DIR/account-store.sqlite3" "PRAGMA user_version;"
sha256sum "$BACKUP_DIR/account-store.sqlite3" > "$BACKUP_DIR/SHA256SUMS"
```

Do not proceed unless `PRAGMA integrity_check;` returns `ok`.

#### 1.2 Reverse Proxy & Environment Prerequisites

Verify reverse-proxy and service environment settings on the account host:

- **Request body limit:** at least `4m` on `POST /api/account/v1/sync/records`
  (`MAX_SYNC_BODY_BYTES = 4 MiB`; e.g., `client_max_body_size 4m;`).
- **Read timeout:** strictly above `30s` (recommended `proxy_read_timeout 60s;`) to accommodate
  `GET /api/account/v1/sync/changes?waitMs=25000` long-poll requests without premature 504s.
- **Quotas (optional overrides):**
  - `FERRYX_SYNC_QUOTA_BYTES` — browser sync storage quota (default `67108864` / 64 MiB)
  - `FERRYX_VAULT_SYNC_QUOTA_BYTES` — independent `vault` collection quota (default `33554432` / 32 MiB)
  - `FERRYX_SYNC_QUOTA_RECORDS` — per-account record cap (default `100000`)

#### 1.3 Deploy & Verify Phase 1

1. Deploy the new `ferryx-account` (and `ferryx-relay` if co-hosted) binary and restart the
   primary unit cleanly.
2. Confirm startup logs show `FERRYX_ACCOUNT_READY` (or `ferryx-relay listening`) with zero
   migration errors. On open, SQLite schema v5 adds `sync_accounts`, `sync_records`, and
   `sync_devices` additively. Warm standbys stay read-only (`503 SYNC_UNAVAILABLE` on sync writes
   until promoted, rechecking every 5 s on parked long-poll reads).
3. Verify the live sync contract using a signed-in test account bearer (never print the token):
   ```bash
   curl -fsS -H "Authorization: Bearer $TEST_ACCOUNT_TOKEN" \
     "$ACCOUNT_ORIGIN/api/account/v1/sync/meta" | jq '{cursor, quotaBytes, quotaRecords, features}'
   ```
   Confirm `features` contains **all three** strings:
   ```json
   ["longPoll", "sharedTabs", "vault"]
   ```
4. Verify `DELETE /api/account/v1/sync/collections/{name}` is wired (authenticated with
   `X-Ferryx-Sync-Key-Id`, rejecting invalid collection names cleanly with `400`).
5. Confirm older desktop/daemon clients continue syncing existing collections (`bookmarks`,
   `history`, `tabs`, `settings`, `keys`) without error.

#### 1.4 Rollback Procedure — Phase 1 (Account Service)

- **Same SQLite schema version (v5 -> v5 rollback):** stop the new `ferryx-account`, restore the
  previous v5 binary, and restart. Existing `bookmarks`/`history`/`tabs`/`settings`/`keys` keep
  working; newer daemons automatically fall back from `longPoll` to 30 s polling when `longPoll`
  is absent from `SyncMeta.features`, and older clients ignore unknown collections (`profiles`,
  `spaces`, `folders`, `sharedTabs`, `vault`).
- **Across a schema version bump (forward-only guard):** `check_schema_version` intentionally
  refuses starting an older `ferryx-account`/`ferryx-relay` against a newer schema version. To
  roll back across a schema bump, stop the service, restore `$BACKUP_DIR/account-store.sqlite3`
  (verified against `SHA256SUMS`), restore the previous binary, and restart.

---

### Phase 2 — Daemons Second (Zero-Loss Handover)

Deploy the updated `ferryx` / `ferryx-cli` daemon binary to headless servers (e.g., Pro) and
desktop machines **before** upgrading desktop GUI apps.

#### 2.1 Zero-Loss Handover Procedure

Upgrade each running daemon strictly via zero-loss handover (`ferryx --daemon --handover-from <socket>`
or `ferryx-cli service restart` / managed binary upgrade):

1. During `CommitHandover`, the retiring predecessor performs lock teardown in deterministic order:
   - Drains in-flight vault revocations and broker requests (`vault.drain_for_handover()`),
     withdrawing `vaultBrokerV1` and releasing `<vault home>/broker.lock`.
   - Pauses the daemon browser sync loop, closes `BrowserLibrary`, and releases
     `<data>/browser/sync.lock` (`browser_sync.pause_for_handover()`).
   - Checkpoints SQLite WAL, closes `<data>/browser/registry.sqlite`, and releases
     `<data>/browser/registry.lock` (`browser_registry.close_for_handover()`).
   - Replies `CommitHandoverOk`.
2. The successor daemon acquires locks in matching order before advertising readiness:
   - Acquires `<vault home>/broker.lock` (retrying up to 10 s in 100 ms steps) and re-advertises
     `vaultBrokerV1`.
   - Acquires `<data>/browser/registry.lock` and opens `<data>/browser/registry.sqlite` at the
     predecessor's exact `revision`.
   - Starts the daemon browser sync loop holding `<data>/browser/sync.lock`.
   - Hands off `<data>/browser/agent-authority.lock` cleanly whenever a desktop app attaches or
     detaches.
3. If handover aborts before commit (`AbortHandover`), the predecessor re-acquires `broker.lock`,
   re-opens `registry.sqlite` (`registry.lock`), and resumes sync (`sync.lock`) with zero data
   loss.

#### 2.2 Verify Phase 2

On each upgraded machine:

1. **Local daemon capabilities (`GetCapabilities`):** confirm the daemon advertises:
   - `browserRegistryV1`
   - `browserProfileHandoverV1`
   - `browserSyncV1`
   - `vaultBrokerV1`
2. **Paired gateway capabilities** (from a paired Machine + Control peer):
   ```bash
   ferryx-cli <host> capabilities
   ```
   Confirm the capability set includes:
   - `vaultCausalV1`
   - `browserAgentV1`
   - `remoteApprovalV1`
   - `browserLoginHandoffV1`
   - `browserRemoteV1`, `browserHeadlessV1`, `vaultSyncV1`
3. **Sync & Vault status checks:**
   ```bash
   ferryx-cli browser sync status --json
   ferryx-cli vault status --json
   ```
   - On a **headless machine (no desktop app running)**: confirm `browser sync status --json`
     shows `pausedByOldApp: false`, `longPollSupported: true`, `lockHeld: true` (when enabled),
     and `vault status --json` shows `ready: true`, `rotationPending: false`.
   - On a **machine still running an older desktop app** (Phase 2 -> Phase 3 transition window):
     confirm `browser sync status --json` shows `state: "pausedOldApp"`, `pausedByOldApp: true`,
     `lockHeld: false` (`sync.lock` released so the older desktop app keeps owning `BrowserLibrary`
     and legacy sync without conflict), and headless browser opens stay on `remote-headless` with
     `loginState: "separate"`.

#### 2.3 Rollback Procedure — Phase 2 (Daemons)

1. Stage the previous daemon binary and roll back via zero-loss handover (`--handover-from`).
   The new daemon flushes WAL and releases `broker.lock`, `sync.lock`, and `registry.lock` cleanly
   before exit.
2. **Compatibility guarantees during/after daemon rollback:**
   - `<data>/browser/registry.sqlite` remains intact on disk; the older daemon ignores it safely.
   - Newer Phase 3 desktop apps (if any are already running) negotiate capabilities on reconnect,
     detect the absence of `browserRegistryV1` / `browserSyncV1`, and automatically fall back to
     the local browser store and legacy app sync loop (never sending unknown `BrowserSyncCall` or
     `BrowserRegistryGet` frames).
   - Vault peers on older builds lacking `vaultCausalV1` still receive stripped legacy
     `SyncItemRecord` payloads signed with valid legacy Ed25519 signatures
     (`build_sync_batches_for_peer(..., false)`).
   - Older peers ignore unknown account-sync collections (`profiles`, `spaces`, `folders`,
     `sharedTabs`, `vault`) without advancing past or corrupting legacy collections.

---

### Phase 3 — Desktop Apps Third

Roll out the updated macOS, Linux, and Windows desktop builds once Phase 1 and Phase 2 are healthy.

#### 3.1 Expected Startup Sequence on First Launch

1. Desktop app connects to the local daemon, negotiates `browserRegistryV1`,
   `browserProfileHandoverV1`, and `browserSyncV1`.
2. Desktop suppresses its legacy in-app sync loop so the daemon remains sole holder of
   `<data>/browser/sync.lock`.
3. Desktop sends `BrowserRegistryOp::SetAppSeen { state: "aware" }` and opens
   `SubscribeRemoteEvents { clientCapabilities: ["browserSyncV1"] }`.
   - The daemon exits `pausedOldApp`, reloads `BrowserLibrary` from disk, pulls the daemon-only
     cursor before pushing, and permits shared named Chromium profiles (`loginState: "shared"`,
     guarded by `<profile dir>/ferryx-owner.lock`).
4. **Idempotent one-time migration & pre-sync backup:**
   - Desktop writes a sanitized backup of pre-sync `localStorage` to
     `ferryx.browser.store:v1.pre-sync` (private tabs and archives excluded; never overwritten by
     subsequent launches).
   - Desktop applies one deterministic `ImportSnapshot` (`meta["import_done:<seed>"]`), preserving
     local Chromium directory mappings in `profile_dirs(profile_id, dir_id)` without renaming or
     deleting any existing profile directory.
   - On first sync with an existing account, `reconcile_first_sync` disambiguates local duplicate
     profile directories by numbering, merges matching profiles/Spaces/folders by trimmed
     case-insensitive name to the lowest id, and collapses duplicate tabs **only** when
     `originMachineId` matches (preserving distinct `localhost` tabs per machine).
5. The daemon continues writing the legacy per-device `tabs` record for one release so older
   desktop machines on the same account still see open tabs while rolling forward.

#### 3.2 Verify Phase 3

1. Confirm `ferryx-cli browser sync status --json` transitions from `pausedOldApp` to `synced`
   (or `needsKey` / `disabled` if sync has not yet been turned on), with `lockHeld: true` and
   `pausedByOldApp: false`.
2. Verify `ferryx.browser.store:v1.pre-sync` exists in app storage after migration and local tabs,
   Spaces, folders, bookmarks, and history all rendered cleanly.
3. Verify shared Chromium profile handover works (`BrowserProfileHandover` transitions idle
   headless profiles cleanly to desktop, or returns `InUse` while a driver/agent lease or unsaved
   form input is active and emits `browserProfileHandoverReady` once clear).

#### 3.3 Rollback Procedure — Phase 3 (Desktop Apps)

1. Quit the new desktop app and relaunch the previous desktop app version (no daemon restart
   required).
2. The previous desktop app opens `SubscribeRemoteEvents` **without** `browserSyncV1` and without
   `SetAppSeen(Aware)`:
   - The running Phase 2 daemon immediately pauses sync (`state: "pausedOldApp"`), closes
     `BrowserLibrary`, releases `sync.lock`, and keeps headless profiles on `remote-headless`
     (`loginState: "separate"`).
   - The rolled-back app safely re-opens `BrowserLibrary`, reads legacy `ferryx.browser.store:v1`
     (and `ferryx.browser.store:v1.pre-sync` remains preserved on disk if manual restore is ever
     needed), and continues syncing legacy `bookmarks`, `history`, `tabs`, `settings`, and `keys`.
   - `<data>/browser/registry.sqlite` stays untouched on disk so re-upgrading later resumes
     cleanly without losing shared state.

---

## Live Two-Machine Verification Gate (Owner Go Required)

**Do NOT run this section until the owner gives explicit go for live Air/Pro verification.**
Never modify or delete production vault items or user browser profiles during live checks; use
clearly labeled disposable test records (and clean them up afterwards):

| Check | Live Air (A) + Headless Pro (P) Verification | Pass Criterion |
| --- | --- | --- |
| `IS-1` | From Air, run `ferryx-cli <pro> browser list`, `open`, `read`, `snapshot`, `screenshot`, `close` on a test page while no Ferryx desktop app is running on Pro | All verbs succeed over `browserAgentV1`; PNG is non-empty; tab closes cleanly |
| `IS-3` | Open one disposable test tab in Profile 1 on Air; observe arrival on Pro via `ferryx-cli <pro> browser list` / daemon registry | Appears on Pro in matching order within 2 s via long-poll; arrives asleep |
| `IS-8` | Add one disposable test vault item on Air, confirm sync, quit/suspend Air's sync reachability, run `ferryx-cli vault list` on Pro | Pro lists the item metadata (no secrets printed); `account-store.sqlite3` contains zero plaintext item IDs, titles, or secrets |
| `IS-11` | Run `ferryx-cli vault request` on headless Pro for the disposable test item -> confirm remote approval card appears on Air -> approve with Touch ID on Air -> run `ferryx-cli vault exec` on Pro | Lease granted after real OS presence on Air; `vault exec` succeeds on Pro with zero secret output |

Remove the disposable test tab and test vault item once verification passes.

---

## Observability, Health Checks & Incident Response

### Health Check Commands (Safe & Secret-Free)

| Surface | Command | Key Healthy Fields |
| --- | --- | --- |
| Account service | `GET /api/account/v1/sync/meta` | `features: ["longPoll", "sharedTabs", "vault"]`, `usedBytes < quotaBytes`, `recordCount < quotaRecords` |
| Daemon browser sync | `ferryx-cli browser sync status --json` | `state: "synced"`, `signedIn: true`, `enabled: true`, `hasKey: true`, `pausedByOldApp: false`, `longPollSupported: true`, `lockHeld: true`, `lastError: null` |
| Daemon vault & policy sync | `ferryx-cli vault status --json` | `ready: true`, `writer_epoch > 0`, `accountSyncEnabled: true`, `rotationPending: false`, `policySync.lastRefusal: null` |
| Paired capabilities | `ferryx-cli <host> capabilities` | Lists `browserAgentV1`, `browserLoginHandoffV1`, `vaultCausalV1`, `remoteApprovalV1` |

### Incident Response Matrix

| Symptom / Code | Meaning | Immediate Operator Action |
| --- | --- | --- |
| `state: "pausedOldApp"` persists after Phase 3 upgrade | An older desktop binary or stale socket without `browserSyncV1` is still attached | Verify the running desktop app version; quit any stray older Ferryx app instance. Daemon auto-resumes as soon as the un-aware stream disconnects. |
| `state: "accountMismatch"` / `SYNC_ACCOUNT_CHANGED` | Machine signed into a different Ferryx account than the one owning local synced tabs | **Expected safety guard** preventing silent account mixing. Confirm intended account with user before using `ferryx-cli browser sync enable --replace-account`. |
| `rotationPending: true` in `vault status --json` | A machine removal finished local revocation & vault rekey while the account server was unreachable | Restore account service connectivity; the daemon automatically resumes `<vault home>/removal-rotation.json` (`RotateSyncKey -> ReuploadAll -> Done`) on the next sync cycle (`ferryx-cli browser sync now`). |
| `503 SYNC_UNAVAILABLE` on account writes | Traffic is hitting a read-only warm standby replica | Route writes to the primary `ferryx-account` or complete standby promotion (`standby.readonly` removal + restart). |
| `429` on `GET /api/account/v1/sync/changes?waitMs=...` | Account exceeded `MAX_SYNC_PARKED_WAITERS_PER_USER` (40 concurrent long-poll connections) | Check for runaway daemon instances or reconnect loops; verify single-daemon `sync.lock` per host. |
| `BROWSER_PROFILE_IN_USE` | Desktop and headless daemon contended on `<profile dir>/ferryx-owner.lock` | Check for an active driver/agent lease or unsaved form edit holding the headless profile (`BrowserProfileHandover` returns `InUse` with `blockingTabs`); release lease or close blocking tab. |
| `POLICY_UNTRUSTED_SIGNER` / `APPROVAL_SIGNER_REVOKED` | A revoked or unrecognized device attempted to push vault policy or sign a remote approval | Expected fail-closed defense. Inspect `ferryx-cli vault devices` and `ferryx-cli vault audit tail` (never logging secrets) to confirm device revocation state. |
| `APPROVAL_NEEDS_APP` | High-risk headless browser op requested while no desktop app is online on the same account | Open Ferryx desktop on this machine or another paired machine signed into the same account and retry. |
