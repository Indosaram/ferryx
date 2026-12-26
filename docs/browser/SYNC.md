# Browser sync

Bookmarks (with folders), history, open Spaces and tabs, and browser settings sync between a user's
devices end-to-end encrypted. The account service stores ciphertext it cannot read. Saved passwords
sync through the vault's own device sync, not through this system. Cookies and extensions do not sync.

| Part | Where |
| --- | --- |
| Record encryption, recovery secret | `src-tauri/src/browser/sync/crypto.rs` |
| Record shapes, merge rules | `src-tauri/src/browser/sync/model.rs`, `merge.rs` |
| One sync cycle | `src-tauri/src/browser/sync/engine.rs` |
| Turning sync on, key sharing, recovery, reset | `src-tauri/src/browser/sync/keys.rs` |
| Per-device state (cursor, mirror, settings, tabs) | `src-tauri/src/browser/sync/state.rs` |
| Account service client, vault broker, key slot | `src-tauri/src/browser/sync/transport.rs` |
| Sealed key copies between vault devices | `crates/ferryx-vault/src/browser_sync_keys.rs` (owner methods `browser_sync.seal_key` / `browser_sync.unseal_key`) |
| Server routes and storage | `src-tauri/src/account/browser_sync.rs`, schema v5 in `account/store_sqlite/schema.rs` |
| Tauri commands, background loop | `src-tauri/src/ipc/browser_sync.rs` |
| UI bridge, Settings > Browser > Sync | `ui/src/lib/browserSync.ts`, `ui/src/components/settings/BrowserSyncGroup.tsx` |

## What syncs

| Data | Local store | Synced as | Merge |
| --- | --- | --- | --- |
| Bookmarks and folders | `<app data>/browser/bookmarks.json` (store version 2) | One record per bookmark or folder, keyed by its GUID | Last writer wins per record by `(updatedAt, deviceId)`. A move is an edit of `parentId`/`position`. Deletes are tombstones. Then the tree is repaired (below) |
| History | `<app data>/browser/history.sqlite` (schema version 1) | One record per URL (GUID derived from the URL, so every device names a URL alike) and one per cleared time range | Visits are unioned and capped at the newest 50 per URL. A URL tombstone deletes visits at or before it; a cleared range deletes the visits inside it. The title follows the newer record |
| Open Spaces and tabs | Maho sidebar state (`ui/src/state/browserStore.ts`), published to `state.sqlite` | One record per device: its Spaces and their web tabs | Not merged. Each device writes only its own record; Settings > Browser > Sync lists other devices' tabs and opens one in a new tab |
| Browser settings | `localStorage` `ferryx.settings.browser`, clocks in `state.sqlite` | One record per setting key | Last writer wins per key |
| Saved passwords | The vault (`vault::device_sync`) | Vault items, sealed to each approved vault device | The vault's own merge. See [AGENT_VAULT.md](../vault/AGENT_VAULT.md#multi-device-enrollment-and-sync) |

Not synced, and why:

- **Cookies and site data.** They are opaque engine stores (the system webview's data store, or the
  Chromium profile under `<app data>/browser-cef/<profile>`) with no stable ids or clocks, they are
  bound to the engine and OS that wrote them, and a synced session cookie is a credential that would
  outlive the device it was issued to. Each device signs in on its own.
- **Extensions.** Install state belongs to Chromium's profile (`Default/Extensions`, `Preferences`)
  and differs per engine and OS. Syncing extension ids to suggest installs is possible later.
- **Profiles, the default profile, scroll positions, downloads.** A profile's data directory exists
  only on the device that made it; scroll positions and the downloads registry are device-local.
- **Private tabs** are never recorded in history and never published as tabs.
- Only `http`/`https` tabs are published; bookmarks may also hold `file://` URLs. A remote record
  with any other scheme (for example `javascript:`) is ignored.

Synced settings: `homePage`, `searchEngine`, `defaultZoom`, `restoreTabsOnLaunch`,
`rememberBrowsingHistory`, `openLinksInBuiltInBrowser`, `linkClickTarget`, `modifierClickTarget`,
`shiftOpensSystemBrowser`, `showTerminalLinkActions`, `localhostWorktreeLabels`, `askWhereToSave`,
`searchSuggestions`, `showBookmarkBar` (`SYNCED_SETTING_KEYS` in `model.rs` and
`SYNCED_BROWSER_SETTING_KEYS` in `browserSync.ts` must match). A setting this device never changed
from its default has clock 0, so a fresh device never overrides the account's settings with its
defaults.

## Data model and migrations

Every record carries a stable id, `updatedAt` (ms), the writing `deviceId`, and a delete is a
tombstone. On disk an empty `deviceId` means "this device", so local edits never need the sync device
id; sync fills it in on upload and clears it again on apply.

- **Bookmarks, store version 1 -> 2.** Folders and bookmarks gain `updatedAt` and `deviceId`;
  `tombstones` is added. A version-1 file loads unchanged and gets `updatedAt = createdAt`; nothing
  is dropped, and the next save writes version 2. Every edit, move (only the records whose parent or
  position actually changed) and delete stamps `updatedAt`; deleting a folder tombstones it and
  everything inside it. Tombstones older than 90 days are dropped on save. Sibling order breaks a
  position tie by id, so every device shows the same order.
- **History, schema version 0 -> 1.** `urls` gains `guid`, `updated_at`, `device_id` (backfilled from
  each row in one transaction, so a failure leaves version 0), plus `tombstones` and
  `cleared_ranges` tables. `delete_url` leaves a tombstone, `clear_range` and `clear_all` leave a
  cleared range. Markers older than the 90-day upload window are pruned after each cycle.
- **Account store, schema version 4 -> 5.** Adds `sync_accounts`, `sync_records`, `sync_devices`,
  all cascading from `users`, so deleting an account deletes its sync data. A read-only standby does
  not migrate; the sync routes answer `503 SYNC_UNAVAILABLE` there until it is promoted.

## Encryption

- One 32-byte root key per account, the **sync key**, generated by the first device that turns sync
  on. It lives in the OS keystore (Keychain, DPAPI, Secret Service) as `browser-sync-<accountId>`,
  never on the server.
- Records are sealed with XChaCha20-Poly1305 under a key derived from the root with HMAC-SHA256, with a
  fresh 24-byte random nonce per record. The associated data is
  `"ferryx-browser-sync-record-v1\0" || collection || 0 || recordId || 0 || version(be64)`, so the
  server cannot serve a blob as another record, or an old blob under a newer version. The plaintext
  also names its own id, checked after decryption.
- The server knows only a public **key id** (a domain-separated SHA-256 prefix of the key). Every
  write names it in `X-Ferryx-Sync-Key-Id`, so a device holding a replaced key cannot write blobs no
  other device can read.

### Getting the key onto another device

1. **From another device, through the vault.** The vault's devices (approved with a six-digit SAS,
   `vault::device_sync`) are the only devices the key is shared with. After each cycle, a device that
   has the key seals a copy to every approved, unrevoked vault device: age-encrypted to the
   recipient's vault X25519 key and signed with the sender's vault Ed25519 key, over a domain
   separator, the account id and the key id. The copy is stored in the `keys` collection under the
   recipient's vault device id. The recipient accepts it only when it is addressed to it and signed by
   a device its own vault approved. A server that wants to slip a device a key of its choosing has no
   approved signing key; the domain prefix keeps the vault's unseal from returning a vault item.
2. **The recovery secret.** Shown once when sync is turned on (and on request after a confirm):
   `FXS1-` followed by the key in Crockford base32 plus a 16-bit checksum, grouped by five. Typing is
   forgiving about case, dashes, spaces and `O`/`I`/`L` look-alikes; a typo fails the checksum.

A device that has sync on but no key stays in "needs key" and keeps looking for a sealed copy each
cycle until one arrives or the user enters the recovery secret.

**Reset** makes a new key and replaces the account's key id with a compare-and-set; the server deletes
every record (they were sealed to the old key) and the resetting device uploads again. Other devices
see `SYNC_KEY_CHANGED`, adopt the new key id, and wait for a sealed copy or the new recovery secret.

## Server

Routes on the account service (`ferryx-account`), authenticated with the existing account session
bearer token. Errors are structured `{ code, message, details }`.

| Route | Purpose |
| --- | --- |
| `GET /api/account/v1/sync/meta` | Account id, key id, feed cursor, usage and quotas, devices |
| `PUT /api/account/v1/sync/key` | Compare-and-set of the key id `{ expectedKeyId, keyId }`; `409 SYNC_KEY_CONFLICT` when another device won. Replacing a key deletes every record |
| `DELETE /api/account/v1/sync` | Turn sync off for the whole account: key id, records and devices |
| `PUT/DELETE /api/account/v1/sync/devices/{deviceId}` | Register or refresh a device (name, last seen); remove one and its sealed key |
| `GET /api/account/v1/sync/changes?since=&limit=` | The change feed after a cursor, oldest first, each record once at its latest version, at most 500 per page |
| `GET /api/account/v1/sync/records/{collection}/{id}` | One record (a new device reads its sealed key this way) |
| `POST /api/account/v1/sync/records` | Write a batch of up to 200 records, each naming `expectedVersion` (0 for new). Any stale version refuses the whole batch with `409 SYNC_CONFLICT` and `details.conflicts[].currentVersion` |

Storage is one row per `(account, collection, record id)` with a server version and a per-account
sequence number that orders the feed. Limits: 64 KiB per record, 4 MiB per request body (route-level,
above the service's small default), 20 devices per account, and per-account quotas of 64 MiB and
100,000 records (`FERRYX_SYNC_QUOTA_BYTES`, `FERRYX_SYNC_QUOTA_RECORDS`), refused with
`413 SYNC_QUOTA_EXCEEDED` only when a write would grow usage past them.

## Client

- **Cycle** (`engine::sync_once`): check the account still uses this device's key; pull the feed
  after the stored cursor, decrypt and verify each record, record its version and a plaintext hash in
  the mirror; merge into the stores inside each store's own lock (so an edit or a visit recorded
  meanwhile is never lost); upload every local record whose plaintext hash differs from the mirror,
  naming the mirrored version. On a conflict the server's versions go into the mirror and the cycle
  pulls, merges and retries (up to 4 times). Then the key is sealed to vault devices that lack a copy.
  A record missing locally is never read as a delete: only tombstones delete.
- **Bookmark tree repair** after the per-record merge: a record whose parent folder no longer exists
  (one device deleted a folder another just added to) moves to "Other bookmarks"; a cycle made by two
  concurrent folder moves is broken by moving the folder with the oldest move to "Other bookmarks".
  Both repairs are new edits, so they reach the other devices, and every device computes the same
  result from the same records.
- **History upload window**: URLs visited in the last 90 days, at most 5,000 per device, and
  tombstones and cleared ranges from the same window.
- **Background loop** (`ipc::browser_sync::start_sync_loop`): every 5 minutes, 5 s after a local
  bookmark, history, tabs or settings change, and with exponential backoff from 30 s to 30 min while
  the network or server fails. All store, keystore and HTTP work runs through `run_blocking`; one
  lock serializes cycles with enable, disable, recover and reset. After a cycle it emits
  `browser_sync_changed` and, when bookmarks or history changed, `browser_library_changed`.
- **UI bridge** (`startBrowserSyncBridge`, primary window only): publishes the Spaces and tabs (2 s
  debounce) and the synced settings, and applies settings that arrived from other devices.
- **Settings > Browser > Sync**: turn on (with a device name), the recovery secret, "needs key" with a
  secret field, last sync and last error in plain words, sync now, devices with their open tabs and
  storage use, remove a device, show the secret, reset the key, turn off (optionally deleting the
  server data for every device). Turning off never deletes local data.

## Known limits

- Tombstones are kept for 90 days. A device offline longer than that can bring a deleted bookmark
  back on its next sync.
- Last writer wins uses device wall clocks. A device with a badly wrong clock can win or lose edits it
  should not; the device id only breaks exact ties.
- A device that had changed a setting before turning sync on publishes that value as a new edit, so it
  wins over the account's value.
- Removing a device from the sync list does not revoke it from the vault; revoke it in Passwords >
  Devices so it stops receiving key copies.

## Deploying the server

The routes ship in `ferryx-account`; nothing else needs a new process. To roll it out:

1. Build the headless binary as usual (`cargo build --release --no-default-features --bin
   ferryx-account`) and back up the account store directory (`FERRYX_ACCOUNT_DATA_DIR`).
2. Restart the primary `ferryx-account`. On open it migrates the store to schema version 5 (additive
   tables only). A warm standby keeps answering `SYNC_UNAVAILABLE` for sync routes until it is
   promoted and opened writable.
3. Optional: set `FERRYX_SYNC_QUOTA_BYTES` / `FERRYX_SYNC_QUOTA_RECORDS` in the service environment
   (systemd drop-in) to change the per-account quotas.
4. If a reverse proxy sits in front of the service, allow request bodies of at least 4 MiB on
   `POST /api/account/v1/sync/records` (for example `client_max_body_size 4m;` in nginx). Caddy has
   no default limit.
5. Check with a signed-in session: `GET /api/account/v1/sync/meta` answers `200` with `keyId: null`
   for an account that never synced.
