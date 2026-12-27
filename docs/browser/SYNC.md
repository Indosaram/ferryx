# Browser sync

Shared profiles, Spaces, pinned folders, shared tabs, bookmarks (with folders), history, and
browser settings sync between a user's devices end-to-end encrypted. The account service stores
per-object ciphertext it cannot read. Saved passwords and agent secrets sync through the vault's
paired-host sync and encrypted account mailbox (`vault` collection, see
[AGENT_VAULT.md](../vault/AGENT_VAULT.md#encrypted-account-mailbox-sync)). Private profiles,
private tabs, cookies, site data, and extensions never sync.

| Part | Where |
| --- | --- |
| Record encryption, recovery secret | `crates/ferryx-browser/src/browser/sync/crypto.rs` |
| Hybrid logical clock, fractional index | `crates/ferryx-browser/src/browser/sync/hlc.rs`, `rank.rs` |
| Record shapes, merge rules, shared CRDT merge | `crates/ferryx-browser/src/browser/sync/model.rs`, `merge.rs`, `shared_merge.rs` |
| One sync cycle | `crates/ferryx-browser-host/src/browser/sync/engine.rs` |
| Turning sync on, key sharing, recovery, reset | `crates/ferryx-browser-host/src/browser/sync/keys.rs` |
| Per-device state (cursor, mirror, settings, clocks) | `crates/ferryx-browser/src/browser/sync/state.rs` |
| Daemon-owned shared browser registry (`registry.sqlite`) | `crates/ferryx-remote-gateway/src/daemon/browser_registry.rs` (`browserRegistryV1`) |
| Daemon-owned sync loop and `BrowserLibrary` (`browserSyncV1`) | `crates/ferryx-daemon/src/daemon/browser_sync.rs` |
| CLI for daemon-owned sync | `crates/ferryx-cli/src/cli/browser_sync.rs` (`ferryx-cli browser sync`) |
| Account service client, vault broker, key slot | `crates/ferryx-browser-host/src/browser/sync/transport.rs` |
| Sealed key copies between vault devices | `crates/ferryx-vault/src/browser_sync_keys.rs` (owner methods `browser_sync.seal_key` / `browser_sync.unseal_key`) |
| Server routes, long-poll, and storage | `crates/ferryx-account/src/browser_sync.rs`, schema v5 in `crates/ferryx-account/src/store_sqlite/schema.rs` |
| Desktop Tauri bridge | `crates/ferryx-browser-desktop/src/ipc_browser_registry.rs`, `crates/ferryx-browser-desktop/src/ipc_browser_sync.rs` |
| UI registry model, sync bridge, Settings > Browser > Sync | `ui/src/lib/browserRegistryModel.ts`, `ui/src/lib/browserRegistry.ts`, `ui/src/lib/browserSync.ts`, `ui/src/components/settings/BrowserSyncGroup.tsx` |

## What syncs

| Data | Local store | Synced collection | Merge |
| --- | --- | --- | --- |
| Shared profiles | `<data>/browser/registry.sqlite` (`profiles` + device-local `profile_dirs`) | `profiles` (one record per profile id) | HLC LWW per profile + base-62 fractional `rank`. Built-in `"default"` is protected; private profiles are never stored or synced |
| Shared Spaces | `<data>/browser/registry.sqlite` (`spaces`) | `spaces` (one record per Space id) | HLC LWW per Space + base-62 fractional `rank`. Built-in `"space-default"` is protected |
| Shared pinned folders | `<data>/browser/registry.sqlite` (`folders`) | `folders` (one record per folder id) | HLC LWW per folder + base-62 fractional `rank`; missing parents and parent cycles project to top-level at read time |
| Shared tabs | `<data>/browser/registry.sqlite` (`shared_tabs` + device-local `instances`) | `sharedTabs` (one record per `tabId`) | Independent HLC LWW registers for placement (`placementStamp`) and content (`contentStamp`); closing sets a final `closedStamp` tombstone |
| Bookmarks and folders | `<data>/browser/bookmarks.json` (store version 2) | `bookmarks` (one record per GUID) | Last writer wins per record by `(updatedAt, deviceId)`. Deletes are tombstones (90-day TTL), followed by deterministic tree repair |
| History | `<data>/browser/history.sqlite` (schema version 1) | `history` (one record per URL GUID + cleared ranges) | Visits are unioned and capped at the newest 50 per URL. Tombstones and cleared ranges delete visits at or inside them; 90-day / 5,000-URL upload window |
| Legacy per-device open tabs | `state.sqlite` | `tabs` (one record per device) | Kept for backward compatibility with older clients; each device writes only its own record |
| Browser settings | `localStorage` `ferryx.settings.browser`, clocks in `state.sqlite` | `settings` (one record per setting key) | Last writer wins per key (clock 0 for unchanged defaults) |
| Saved passwords & agent secrets | The vault (`<vault home>/vault.db`) | Paired-host sync + `vault` collection (double-sealed, blind IDs) | Causal multi-value register (MVR) with explicit conflict resolution. See [AGENT_VAULT.md](../vault/AGENT_VAULT.md#encrypted-account-mailbox-sync) |

Not synced, and why:

- **Cookies and site data.** They are opaque engine stores (the system webview's data store, or the
  Chromium profile under `<data>/browser-cef/<profile>`) bound to the engine and OS that wrote
  them, and a synced session cookie is a credential that would outlive the device it was issued to.
  Each device signs in on its own (while a single machine's desktop app and headless daemon share
  named Chromium profiles through `<profile dir>/ferryx-owner.lock`).
- **Extensions.** Install state belongs to Chromium's profile (`Default/Extensions`, `Preferences`)
  and differs per engine and OS.
- **Private profiles and private tabs** are never stored in `registry.sqlite`, never recorded in
  history, and never uploaded.
- **Local profile directories, downloads, and live runtime instances** stay device-local in
  `profile_dirs` and `instances` inside `registry.sqlite`.
- Only `http://` and `https://` URLs sync in `sharedTabs` (and `tabs`); bookmarks may also hold
  `file://` URLs. Any other scheme (such as `javascript:`) is rejected at validation time.

Synced settings: `homePage`, `searchEngine`, `defaultZoom`, `restoreTabsOnLaunch`,
`rememberBrowsingHistory`, `openLinksInBuiltInBrowser`, `linkClickTarget`, `modifierClickTarget`,
`shiftOpensSystemBrowser`, `showTerminalLinkActions`, `localhostWorktreeLabels`, `askWhereToSave`,
`searchSuggestions`, `showBookmarkBar` (`SYNCED_SETTING_KEYS` in `model.rs` and
`SYNCED_BROWSER_SETTING_KEYS` in `browserSync.ts` must match). A setting this device never changed
from its default has clock 0, so a fresh device never overrides the account's settings with its
defaults.

## Shared browser CRDT model (HLC + fractional index)

Shared `profiles`, `spaces`, `folders`, and `sharedTabs` records converge to bit-for-bit identical
state regardless of delivery order (`crates/ferryx-browser/src/browser/sync/shared_merge.rs`):

- **Hybrid logical clock (`hlc.rs`).** Each device persists an `HlcClock` in `registry.sqlite`
  (`meta["hlc"]`). Every mutation stamps `(wallMs, counter, deviceId)` strictly above both the
  local clock and the register it modifies, so a peer with a fast clock cannot freeze an object.
  Incoming remote stamps advance the local clock at most `MAX_CLOCK_DRIFT_MS` (24 hours) past
  `now_ms`, bounding clock contagion.
- **Base-62 fractional indexing (`rank.rs`).** Ordering uses canonical ASCII strings over
  `0-9`, `A-Z`, `a-z` (never ending with `'0'`, max 1,024 bytes, initial midpoint `'V'`), so a
  move or insert between siblings never renumbers other records. Concurrent equal ranks break ties
  deterministically by record id.
- **Split registers on `SharedTabRecord`.** Placement (`spaceId`, `profileId`, `section`,
  `folderId`, `rank`) is governed by `placementStamp`, while page content (`url`, `title`,
  `faviconUrl`, `engineHint`, `pageState`, `extra`) is governed by `contentStamp`. Moving a tab on
  one machine while navigating it on another preserves both changes.
- **Unstamped read-time repairs (`project_shared_browser`).** Repairs are pure deterministic
  projections at read time and are never written back as edits:
  - Favorites past `MAX_FAVORITES` (12) overflow into `pinned`.
  - Tabs and folders pointing at a deleted Space project to the first remaining Space.
  - Tabs pointing at a deleted folder clear `folderId`.
  - Folders with missing parents or parent cycles read as top-level folders.
  - Spaces pointing at a deleted profile read as profile `"default"`.
- **180-day tombstones and stale offline pull.** Tombstones for shared profiles, Spaces, folders,
  and tabs are kept for 180 days (`SHARED_TOMBSTONE_TTL_MS`). A device offline longer than 180 days
  (`OFFLINE_FULL_PULL_THRESHOLD_MS`) runs `reconcile_after_stale_offline_pull`: it pulls the full
  remote state and uploads only local edits made after `last_sync_at`, so expired tombstones are
  never resurrected.

### Sleep/wake, localhost, and protected-close rules

- **Sleep and wake (`instances`).** Synced tabs live in `registry.sqlite` on every machine, while
  live webview/Chromium runtimes are tracked in the device-only `instances(tab_id, browser_id,
  owner, state, ...)` table (`owner`: `"desktop"` or `"headless"`, `state`: `"asleep"` or
  `"live"`). Tabs arriving from another machine start `"asleep"` on this machine (no webview or
  engine memory allocated) and wake to `"live"` when clicked or claimed by an agent. Unloading /
  sleeping a tab drops only its local runtime instance and leaves the shared tab open everywhere.
- **Localhost (`originMachineId`).** Every `SharedTabRecord` carries `originMachineId` (and
  optional `originWorkspaceKey`), preserving which machine opened a `localhost` / loopback tab and
  preventing first-sync deduplication from collapsing two machines' `http://localhost:...` tabs
  together.
- **Protected records and final tab close.** Built-in `"default"` profile and `"space-default"`
  Space cannot be deleted (`PROTECTED_RECORD`). Closing a shared tab sets a final `closedStamp`
  tombstone that beats any placement or content stamp across every device; reopening a closed tab
  always allocates a fresh `tabId`, so stale edits cannot revive a closed tab (`TAB_CLOSED`).

### One-time migration and first-sync name merge

- **One-time desktop import (`prepareLocalRegistryImport`).** On first launch against a
  `browserRegistryV1` daemon, the desktop exports pre-sync `localStorage`
  (`ferryx.browser.store:v1` + `ferryx.settings.browser`) into one deterministic, idempotent
  `ImportSnapshot` recorded under `meta["import_done:<seed>"]`. Private tabs and archive entries
  are stripped before saving the sanitized backup (`ferryx.browser.store:v1.pre-sync`), and
  existing Chromium profile folder names are preserved in `profile_dirs(profile_id, dir_id)`
  without moving or deleting any directory.
- **First-sync reconciliation (`reconcile_first_sync`).** When a device merges with an existing
  account for the first time:
  1. Duplicate local profiles that each own a local directory on this machine are disambiguated by
     numbering (`disambiguate_local_duplicate_profiles`) so no local cookie jar is silently merged.
  2. Remaining profiles, Spaces, and folders with matching trimmed case-insensitive names merge
     deterministically (lowest id wins, remapping child references and `profile_dirs`).
  3. Duplicate tabs with the same `(url, spaceId, section)` and identical non-empty
     `originMachineId` collapse to the lowest `tabId`; tabs with different `originMachineId` stay
     distinct.

## Daemon-owned registry and sync (`browserRegistryV1` + `browserSyncV1`)

The Ferryx daemon owns both `<data>/browser/registry.sqlite` and the single sync loop, so browser
state stays current even when no desktop window is open:

- **Single-daemon ownership (`registry.lock`, `sync.lock`).** Exclusive advisory file locks guard
  `registry.sqlite` and the sync loop. During a rolling daemon handover, the predecessor
  pauses sync, checkpoints SQLite WAL, closes the database, and releases both locks before
  committing handover; the successor opens the exact same revision cleanly.
- **Change notifications.** Every committed `registry.sqlite` transaction increments `revision` and
  emits `browserRegistryChanged { revision }`; sync cycles emit `browserSyncChanged` (and
  `browserLibraryChanged` when bookmarks or history changed).
- **Long-poll loop (`crates/ferryx-daemon/src/daemon/browser_sync.rs`).** The daemon long-polls
  `GET /api/account/v1/sync/changes?since=<cursor>&limit=500&waitMs=25000` (25 s server wait, below
  30 s proxy idle timeouts), debounces local edits by 300 ms before pushing, falls back to 30 s
  polling when a server omits `"longPoll"` from `SyncMeta.features`, and backs off exponentially
  from 30 s to 30 min on transient errors.
- **Old-app pause.** While an older desktop app without `browserSyncV1` is attached
  (`appSeen == Old`), the daemon pauses its sync loop, closes `BrowserLibrary`, and releases
  `sync.lock`. When that app disconnects, the daemon reloads `BrowserLibrary` from disk and pulls
  the daemon-only cursor before pushing.
- **Silent auto-join.** A signed-in daemon silently joins browser sync only when all four
  conditions hold: (1) the account already has a sync key, (2) this machine's vault device is
  approved and can unseal the key (or already holds it), (3) `sync_opt_out == false`, and (4) the
  signed-in account matches the account these tabs belong to (otherwise `accountMismatch`).
- **CLI control.** Manage daemon-owned sync from any terminal or headless host:

  ```
  ferryx-cli browser sync status [--json]
  ferryx-cli browser sync enable [--device-name <name>] [--show-secret] [--replace-account] [--json]
  ferryx-cli browser sync recover <secret> [--json]
  ferryx-cli browser sync now [--json]
  ferryx-cli browser sync disable [--delete-server-data] [--json]
  ```

  `enable` hides the recovery secret by default; pass `--show-secret` only when recording it safely.

## Encryption and vault mailbox cross-reference

- One 32-byte root key per account, the **sync key**, generated by the first device that turns sync
  on. It lives in the OS keystore (Keychain, DPAPI, Secret Service) as `browser-sync-<accountId>`,
  never on the server.
- Every record is encrypted per-object with XChaCha20-Poly1305 under a key derived from the root
  with HMAC-SHA256 and a fresh 24-byte random nonce. The associated data is
  `"ferryx-browser-sync-record-v1\0" || collection || 0 || recordId || 0 || version(be64)`, so the
  server cannot move a blob to another record or replay an old blob under a newer version.
- The server knows only a public **key id** (a domain-separated SHA-256 prefix of the key). Every
  write names it in `X-Ferryx-Sync-Key-Id`, so a device holding a replaced key cannot write blobs
  other devices cannot read.
- **Vault encrypted account mailbox (`vault` collection).** The agent/password vault shares this
  encrypted sync store under an independent per-account storage quota (`FERRYX_VAULT_SYNC_QUOTA_BYTES`,
  default 32 MiB), double-sealing age-encrypted signed vault items, device introductions, and
  synced policies under the account sync key with HMAC-blinded record IDs. See
  [AGENT_VAULT.md](../vault/AGENT_VAULT.md#encrypted-account-mailbox-sync).

### Getting the key onto another device

1. **From another device, through the vault.** Approved, unrevoked vault devices
   (`ferryx-vault::device_sync`) receive a sealed copy of the sync key in the `keys` collection
   under each recipient's vault device id: age-encrypted to the recipient's X25519 key and signed
   with the sender's Ed25519 key over a domain separator, the account id, and the key id.
2. **The recovery secret.** Shown once when sync is turned on (and on request after confirmation,
   or with `ferryx-cli browser sync enable --show-secret`): `FXS1-` followed by the key in
   Crockford base32 plus a 16-bit checksum, grouped by five.

**Reset and unified machine removal.** Rotating the sync key (`PUT /api/account/v1/sync/key` with
compare-and-set) deletes old ciphertext on the server, generates a new key and recovery secret,
seals the new key only to currently active unrevoked vault devices, and re-uploads active browser
and vault records. Removing a synced machine runs this unified 5-step revocation + rotation
workflow across both vault and browser sync (see
[AGENT_VAULT.md](../vault/AGENT_VAULT.md#unified-machine-removal-and-key-rotation)).

## Server

Routes on the account service (`ferryx-account`), authenticated with the existing account session
bearer token. Errors are structured `{ code, message, details }`.

| Route | Purpose |
| --- | --- |
| `GET /api/account/v1/sync/meta` | Account id, key id, feed cursor, usage and quotas, devices, and `features` (`["longPoll", "sharedTabs", "vault"]`) |
| `PUT /api/account/v1/sync/key` | Compare-and-set of the key id `{ expectedKeyId, keyId }`; `409 SYNC_KEY_CONFLICT` when another device won. Replacing a key deletes every record |
| `DELETE /api/account/v1/sync` | Turn sync off for the whole account: key id, records, and devices |
| `DELETE /api/account/v1/sync/collections/{name}` | Delete every record in one collection (used to clear `vault` mailbox records when `vault.accountSync` is turned off) |
| `PUT/DELETE /api/account/v1/sync/devices/{deviceId}` | Register or refresh a device (name, last seen); remove one and its sealed key |
| `GET /api/account/v1/sync/changes?since=&limit=&waitMs=` | Change feed after a cursor, oldest first, at most 500 per page. Optional `waitMs` (up to `25000`) parks until a write arrives (40 parked waiters max per account, `429` beyond; read-only standbys recheck every 5 s) |
| `GET /api/account/v1/sync/records/{collection}/{id}` | Read one record (used to fetch sealed keys and chunked vault blobs) |
| `POST /api/account/v1/sync/records` | Write a batch of up to 200 records naming `expectedVersion` (0 for new). Any stale version refuses the whole batch with `409 SYNC_CONFLICT` and `details.conflicts[].currentVersion` |

Allowed collections: `bookmarks`, `history`, `tabs`, `settings`, `keys`, `profiles`, `spaces`,
`folders`, `sharedTabs`, `vault`. Storage is one row per `(account, collection, record id)` with a
server version and a per-account sequence number. Limits: 64 KiB per record, 4 MiB per request body
(route-level), 20 devices per account, 64 MiB browser quota (`FERRYX_SYNC_QUOTA_BYTES`), 32 MiB
independent vault quota (`FERRYX_VAULT_SYNC_QUOTA_BYTES`), and 100,000 records
(`FERRYX_SYNC_QUOTA_RECORDS`), refused with `413 SYNC_QUOTA_EXCEEDED` only when a write would grow
usage past them.

## Known limits

- Bookmark and history tombstones are kept for 90 days; shared profile/Space/folder/tab tombstones
  are kept for 180 days (past 180 days offline, a stale full pull avoids resurrecting deleted
  shared records).
- Bookmark/settings LWW still uses device wall clocks; shared `profiles`, `spaces`, `folders`, and
  `sharedTabs` use the bounded-drift HLC (24 h cap).
- A device that changed a setting before turning sync on publishes that value as a new edit, so it
  wins over the account's value.
- Removing a synced machine from either Settings > Browser > Sync or Settings > Vault > Devices
  runs the same unified removal workflow: it confirms that un-uploaded edits on that machine will
  be lost, revokes both vault and browser sync access, rotates the account sync key, and informs
  the owner that the recovery secret changed (or that rotation is pending if offline).

## Deploying the server

The routes ship in `ferryx-account`; nothing else needs a new process. To roll it out:

1. Build the headless binary as usual (`cargo build --release --no-default-features --features server --bin
   ferryx-account`) and back up the account store directory (`FERRYX_ACCOUNT_DATA_DIR`).
2. Restart the primary `ferryx-account`. On open it migrates the store to schema version 5 (additive
   tables only). A warm standby answers `503 SYNC_UNAVAILABLE` for sync writes until promoted and
   opened writable, and rechecks every 5 s for parked long-poll reads.
3. Optional: set `FERRYX_SYNC_QUOTA_BYTES`, `FERRYX_VAULT_SYNC_QUOTA_BYTES`, or
   `FERRYX_SYNC_QUOTA_RECORDS` in the service environment to change per-account quotas.
4. If a reverse proxy sits in front of the service, allow request bodies of at least 4 MiB on
   `POST /api/account/v1/sync/records` and read timeouts above 30 s for `waitMs=25000` long-poll
   requests (for example `client_max_body_size 4m;` and `proxy_read_timeout 60s;` in nginx).
5. Check with a signed-in session: `GET /api/account/v1/sync/meta` answers `200` with
   `features: ["longPoll", "sharedTabs", "vault"]`.
