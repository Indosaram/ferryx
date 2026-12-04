# Password vault

Ferryx's built-in browser can save, autofill, list and generate passwords. On this branch the
logins live in the same age-encrypted `keyferryx_core::store::Store` the agent vault uses; the
older AES-256-GCM `browser-vault/vault.json` store is still read for first-open migration and as a
non-destructive fallback.

That unification is in the working tree, not yet committed: `browser/vault/unified.rs`,
`unified_meta.rs`, `migrate.rs`, `legacy.rs`, and `legacy_io.rs` are untracked files, and
`ipc/browser_vault.rs` and `store.rs` carry the uncommitted wiring. A fresh checkout of
`feat/agent-vault-v2-20261128` therefore still has the AES-only store described under "Where the
key lives"; read the unified sections below as the state of this working tree.

## Where the key lives

The unified store encrypts each login to the broker device identity, so the key is the same
`org.keyferryx.device` item described in [AGENT_VAULT.md](../vault/AGENT_VAULT.md). The table below
describes the legacy AES-256-GCM store, which still holds the key for logins that have not been
migrated yet and for the read fallback.

| OS | Legacy key storage |
| --- | --- |
| macOS | The login Keychain. |
| Windows | A DPAPI-protected file, `key-<id>.dpapi`, beside the vault store. Only the same Windows account on the same machine can unprotect it. |
| Linux | The Secret Service (GNOME Keyring, KWallet, and so on). |

On Linux the Secret Service may ask the user to unlock the keyring. Ferryx waits at most 120
seconds for an answer (`PROMPT_TIMEOUT` in `src-tauri/src/browser/vault/keystore/linux.rs`),
then dismisses the prompt and the operation fails instead of hanging. The macOS Keychain
prompt has no Ferryx-side limit.

Opening the vault (the first operation that needs the key) runs on a blocking thread under
its own `opening` lock. The store and pending save-prompt locks are not held while the
keystore call runs, so closing a tab and reporting the vault status never wait on a keystore
prompt. Operations that need the open store (list, fill, save, reveal) wait for the open to
finish, on a blocking thread, never on an async worker.

## Writes

The vault store and the Windows key file are written atomically: the new content goes to a
temporary file, is fsynced, and is renamed over the old file; on macOS and Linux the directory
is then fsynced so the rename itself is durable. A crash leaves either the old or the new file,
never a half-written one.

## Re-authentication before reveal or copy

Showing or copying a saved password asks the OS to confirm the user first, every time:

- macOS: LocalAuthentication with the device-owner policy (Touch ID, Apple Watch or the
  login password).
- Windows: Windows Hello (face, fingerprint or PIN). If Hello is not set up, the request is
  refused.
- Linux: polkit, using Ferryx's own action `com.ferryx.app.vault-reveal`. Its default for an
  active session is `auth_self` (the user's own password, not an administrator's, and not
  remembered between reveals). The .deb and .rpm packages install the policy at
  `/usr/share/polkit-1/actions/com.ferryx.app.vault-reveal.policy` (source:
  `src-tauri/packaging/linux/com.ferryx.app.vault-reveal.policy`).

AppImage and source builds cannot install a system polkit action. Without the action, reveal
and copy are refused (fail closed) until an administrator copies the policy file into
`/usr/share/polkit-1/actions/`. Autofill and saving passwords still work without it.

## Relation to the plan

Plan `.omo/plans/ferryx-daily-browser.md`, todo 9 (port the Maho vault), specifies the
keychain-wrapped key, the save prompt, autofill, the list UI and the generator. It says nothing
about re-authentication for reveal; the re-authentication design above is Ferryx's addition.

## Relation to the agent vault

Saved browser logins and agent secrets share one store. `src-tauri/src/browser/vault/unified.rs`
keeps the `VaultStore` API (`open`, `list`, `matches`, `credential`, `classify`, `save`, `update`,
`delete`) and backs it with `keyferryx_core::store::Store`, storing each login as an
`ItemKind::Login` item with an exact canonical `origin` in `<vault home>/vault.db`. The vault home
is the same `vault_home()` the broker uses, so a login saved by the browser and a secret used by an
agent sit under one device identity.

Broker-authorized browser fills verify the GUI before writing a request. On Windows the
transport remains loopback TCP: the daemon attributes the established connection with the
kernel TCP owner table, checks the process token user SID, and compares its executable with
its own image or the GUI's published pid, start time, and canonical image in browser.port.gui.
The GUI also verifies the connecting daemon against owner.json. Unreadable identities refuse;
the endpoint record inherits the per-user runtime directory ACL without broadening access.

The login item shape (`unified_meta::build_login_item`):

- `title` is the canonical origin; `origin` holds the same string.
- `username` and `secret` carry the credential; both are age-encrypted at rest.
- `fields` holds `_browser_created_at_ms` and `_browser_updated_at_ms`.
- `tags` is `["browser-vault"]`.

Only metadata (id, origin, username, timestamps) is cached in memory. Passwords are decrypted on
demand in `credential` and `classify`.

### Migration

`src-tauri/src/browser/vault/migrate.rs` runs on first open through
`vault::open_or_migrate`, which `src-tauri/src/ipc/browser_vault.rs` calls from every browser vault
command that touches the store (status, list, reveal, update, delete, matches, fill, and the save
prompt; `generate` only builds a password and never opens the vault). The invariants:

- Every legacy record is decrypted and validated before anything is written to `vault.db`.
- If any record fails, migration aborts with `MIGRATION_FAILED`, writes nothing, leaves
  `meta["browser_migrated"]` unset, does not rename `vault.json`, and keeps the legacy store active
  as a non-destructive read fallback (`LegacyStore::open_fallback`).
- After writing, every record is read back from a fresh `Store` handle and checked for exact count
  and per-item `(id, origin, username, password)` equality.
- `meta["browser_migrated"] = "1"` and the rename to `vault.json.migrated-<ts>` (mode 0400 on
  unix) happen only after that verification passes. A crash between the meta write and the rename
  is recovered idempotently on the next open.
- The legacy `vault.json` and its keystore key are never deleted.

Migration re-encrypts into age; it does not reuse AES-GCM envelopes.

`src-tauri/src/browser/vault/legacy.rs` and `legacy_io.rs` keep the AES-256-GCM store readable for
that migration and for the fallback path.
