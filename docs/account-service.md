# Ferryx account service

The account service is how two of your own machines meet without copying a PIN. A machine enrolls
the daemon identity it already has; the account hands out one-time pairing capabilities, and the
target daemon keeps issuing the device token exactly as before.

This document does not switch the account domain. `ferryx.dev` is not configured here; the origin is
whatever you set in `FERRYX_ACCOUNT_ORIGIN`.

## Binary

`ferryx-account` runs the HTTP service. It is a separate process from `ferryx-relay` and from the
desktop daemon.

```bash
FERRYX_ACCOUNT_ORIGIN=https://account.example \
FERRYX_ACCOUNT_DATA_DIR=~/.ferryx/account \
FERRYX_MAIL_DIR=/var/lib/ferryx/mail \
ferryx-account
```

It prints `FERRYX_ACCOUNT_READY <addr>` on stdout once bound.

## Configuration

| Variable | Required | Meaning |
| --- | --- | --- |
| `FERRYX_ACCOUNT_ORIGIN` | yes | Public origin of this service. Must be `https`, or `http` on loopback. A `ferryx.dev` host is refused unless `FERRYX_ACCOUNT_ORIGIN_ALLOW_FERRYX_DEV=1`. |
| `FERRYX_ACCOUNT_DATA_DIR` | no | Store directory, default `~/.ferryx/account` (`%USERPROFILE%\.ferryx\account` on Windows). Holds the SQLite store `account-store.sqlite3` (mode 0600 on unix, directory 0700) and the signing key. A legacy `account-store.json` found there is imported once and renamed `account-store.json.migrated-<timestamp>`. |
| `FERRYX_MAIL_DIR` | no | Where the file mailer writes magic links. Development only. |
| `FERRYX_ACCOUNT_BIND` | no | Listen address, default `127.0.0.1:43822`. |
| `FERRYX_ACCOUNT_LOGIN_PER_HOUR` | no | Login requests per email per hour, default 5. |
| `FERRYX_ACCOUNT_MAX_BODY_BYTES` | no | Request body limit, default 4096. |

The service requires an explicit `FERRYX_ACCOUNT_ORIGIN` or saved `account-origin` file; without either it refuses to start with `ACCOUNT_ORIGIN_UNSET`. CLI clients instead default to `https://relay.ferryx.dev`. Use `--origin`, `FERRYX_ACCOUNT_ORIGIN`, or a saved origin to select a self-hosted service.

The two binaries that serve the account API read the same `FERRYX_ACCOUNT_DATA_DIR` but default
to different directories: `ferryx-account` to `~/.ferryx/account`, and `ferryx-relay` (which
embeds the account service and keeps its mail spool there) to `~/.ferryx/account-data`. Without
the variable the two open different stores, so set it explicitly when moving an account store
from one binary to the other.

## Mail

The service writes a magic link through a `Mailer`. The shipped implementation is `FileMailer`, which
writes the link to `FERRYX_MAIL_DIR` — suitable for development and for operator scripts that pick the
file up and deliver it themselves. A production transport is deliberately not named in the code:
supply a `Mailer` behind whatever provider you choose. When delivery fails, the endpoint answers
`503 MAIL_FAILED` for every address and no login code is stored.

## Endpoints

| Method | Path | Notes |
| --- | --- | --- |
| `GET` | `/api/account/v1/public-key` | Returns the account service public key. |
| `GET` | `/api/account/v1/health` | Service health probe. |
| `POST` | `/api/account/v1/login/request` | `{"email": "..."}`. Always `202` when the mail went out, whether or not the address exists. |
| `POST` | `/api/account/v1/login/consume` | `{"code": "..."}`. Creates the account on first success, returns an opaque session bearer in the body only. |
| `POST` | `/api/account/v1/device/request` | `{"email": "..."}`. Starts email-based headless device authorization. Throttled per requesting address and per recipient (`429 DEVICE_RATE_LIMITED`). |
| `POST` | `/api/account/v1/device/poll` | Polls an issued device authorization until approved. |
| `GET` | `/api/account/v1/device/approve` | The emailed link. Shows the user code and an approve button; it never approves by itself, so a mail scanner opening the link changes nothing. |
| `POST` | `/api/account/v1/device/approve` | Form `code` and `token` from that page. Approves the pending device authorization; approving twice is a no-op. |
| `POST` | `/api/account/v1/logout` | Bearer-authenticated. Revokes that session. |
| `POST` | `/api/account/v1/enrollment-codes` | Bearer-authenticated. Issues a single-use enrollment code bound to the account and origin, 10 minutes. |
| `GET` | `/api/account/v1/machines` | Bearer-authenticated. Lists the machines the account may manage: its own, plus its teammates' for a team owner or admin. Each row carries `ownedByCaller`; grants are issued only for owned machines. |
| `POST` | `/api/account/v1/machines/enroll/challenge` | `{"machineId": "..."}`. Returns a nonce to sign, valid 120 s. A machine may hold several; only the enroll that answers a nonce consumes it. Throttled per address (`429 RATE_LIMITED`). |
| `POST` | `/api/account/v1/machines/enroll` | Signed with the machine's existing Ed25519 key. Consumes the enrollment code. |
| `POST` | `/api/account/v1/machines/{machineRecordId}/grants` | Bearer-authenticated. Returns a one-time pairing capability, never a device token. |
| `GET` | `/api/account/v1/sidebar?afterRevision=<n>` | Bearer-authenticated. The account's sidebar document, see below. |
| `PUT` | `/api/account/v1/sidebar` | Bearer-authenticated. Compare-and-set write of the sidebar document. |

The service stores only hashes of login codes, pairing capabilities, and session bearers. Machine
private keys never reach it.

## Sidebar document

Each account has one sidebar document that every signed-in desktop reads, so all of them list the
same projects in the same order with the same collapsed groups:

```json
{
  "schemaVersion": 1,
  "projects": [
    { "key": "<machineId>/<workspaceId>", "machineId": "...", "workspaceId": "...",
      "label": "...", "remoteHash": "<optional sha256 hex of the normalized git remote>" }
  ],
  "collapsedKeys": ["<key>"],
  "showWorktrees": null,
  "importedMachines": ["<machineId>"]
}
```

The document names a project only by the owning machine's id and that machine's own workspace id.
It never carries a local path or a git remote URL, and unknown fields are refused. Ids follow the
workspace registry rule (nonempty, no `/`, `\`, `~`, whitespace, control characters or leading `-`,
at most 1024 bytes); Unicode letters are allowed. At most 400 projects, labels at most 200 bytes,
`remoteHash` exactly 64 lowercase hex characters, unique keys, and `collapsedKeys` must name listed
projects. A violation answers `400 INVALID_SIDEBAR` (`400 BAD_REQUEST` for malformed JSON or an
unknown field).

- `PUT` takes `{"expectedRevision": n, "machineId": "...", "document": {...}}`. The first write
  uses `expectedRevision: 0` and stores revision 1. A wrong revision answers
  `409 SIDEBAR_CONFLICT` with the stored `{revision, document}` in `details.current`. A body over
  64 KiB answers `413 SIDEBAR_TOO_LARGE`.
- `GET` without `afterRevision` answers `{revision, document}` at once, or
  `{"revision": 0, "document": null}` before the first write. With `afterRevision=<n>` it answers
  at once when the stored revision differs from `n`; otherwise it waits up to 25 s for a write and
  then answers `200 {"unchanged": true, "revision": n}`. It never answers `304`, and every answer
  carries `Cache-Control: no-store`, because the hosted relay sits behind Cloudflare. Deleting the
  account ends a waiting `GET`.
- On a read-only standby `PUT` answers `503 ACCOUNT_STORE_READ_ONLY`. A waiting `GET` re-reads
  the replica every 5 s and answers as soon as its revision moves. A standby replica restored
  before schema v6 answers `503 SIDEBAR_UNAVAILABLE`.

The standalone `ferryx-account` binary answers CORS preflights and adds the same CORS headers
the relay adds when it embeds the router (`relay_cors_middleware` in
`src-tauri/src/remote/relay_server.rs`), so the desktop app (`tauri://localhost`) and the remote
web client can call either one cross-origin.

## Enrolling a machine

On the machine that should join, run the device authorization flow with the account service
origin configured. It sends an email link and waits for approval without inbound SSH or a GUI:

```bash
ferryx-cli account login --email you@example.com --origin https://account.example
```

`--origin` can be omitted if `FERRYX_ACCOUNT_ORIGIN` or the saved account origin is set.
For an account session that has already issued a one-time enrollment code, the explicit
code path also remains available:

```bash
ferryx-cli account enroll --code <code> --origin https://account.example
```

The command signs the challenge with the daemon identity already present in the canonical remote
directory, writes `account-enrollment.json` beside `identity.json` at mode 0600, and prints the
account id, machine record id, relay origin, and enrollment epoch. It never rewrites `identity.json`,
never clears `remote-auth.json`, and never signals a running terminal session.

`--origin` overrides `FERRYX_ACCOUNT_ORIGIN` for that one command.

## Machine identity and duplicates

A machine's account identity is a random Ed25519 keypair in `identity.json`, so any reinstall that
loses the remote data directory used to enroll as a brand-new machine and leave the old record
behind forever. To recognise that reinstall, the enrolling client attaches a *device key* to the
enrollment request.

The device key is the lowercase hex SHA-256 of the UTF-8 bytes
`"ferryx-device-key-v1\0" + <normalized account origin> + "\0" + <raw OS machine id, trimmed, lowercased> + "\0" + <OS user>`.
The raw machine id never leaves the process: it is not logged, not sent, and not persisted; only
the hash crosses the wire, unsigned like `displayName`. The raw id comes from `IOPlatformUUID`
(`/usr/sbin/ioreg -rd1 -c IOPlatformExpertDevice`) on macOS, the first non-empty of
`/etc/machine-id` and `/var/lib/dbus/machine-id` on Linux (an empty, `uninitialized` or all-zero
value counts as unreadable), and the `MachineGuid` registry value under
`HKLM\SOFTWARE\Microsoft\Cryptography` on Windows. The OS user is the numeric uid on unix (so
the daemon and the CLI agree whatever their environment) and the lowercased `USERNAME` on
Windows. The origin is normalized with the account origin normalizer before hashing.

No key is produced, and enrollment then behaves exactly as before this change, when:

- the machine id cannot be read or is a placeholder,
- the process runs in a Linux container (`/.dockerenv`, `/run/.containerenv`, or a non-empty
  `container` environment variable), because images share a baked machine id,
- `FERRYX_ENROLL_DEVICE_KEY=0` is set. Cloud sandbox slots both enroll and start their detached
  daemon with this variable in the environment, since pooled boxes must never claim or backfill a
  device identity. Enrolling with `FERRYX_ENROLL_DEVICE_KEY=0` or `DeviceKeyPolicy::Omit` also
  persists `deviceKeyOmitted: true` in the local `account-enrollment.json` record so future
  control-channel connects never backfill a device key even without the environment variable.

Because the key includes the origin and the OS user, a hash from another account service or
another user never collides. All reads and subprocess calls for the key run on blocking threads.

### Offline-only takeover

The enroll endpoint matches in three tiers: first the machine id, then owner plus public key,
then the device key. The device-key tier considers every record with the same owner and the same
non-empty key. If *any* of them is live, the request creates a new record: a live match means a
second install (a cloned VM, a copied disk) is running beside the first, and the two must stay
apart. Only when every same-device record is offline does the enrolling machine take over the
most recently seen one (ties broken by enrollment time, then record id, so the choice is
deterministic): the record keeps its `machineRecordId`, moves to the new machine id, and its
enrollment epoch increments. "Live" is decided by the relay's control-channel registry alone —
a `lastSeenAt` that still looks fresh is not trusted — so a standalone `ferryx-account`, which
sees no control channels, treats every record as live and never takes one over; it still stores
the key. The lookup runs before the plan machine-limit check, so a reinstall at the plan limit
still enrolls (the takeover reuses the slot instead of consuming a new one).

A takeover is a reinstall: the old install's supervisor leases are released (as on revoke) rather
than handed to a process that never held them, pending machine requests are re-pointed to the new
machine id, and the takeover is logged with the old and new machine ids. An older client that
sends no key never wipes the stored one. A malformed key (anything but 64 lowercase hex) is
treated as absent.

### Backfill on control-channel admission

Machines enrolled before device keys existed have `device_key = NULL` and never re-enroll on
their own. Without a backfill, their first reinstall after upgrading would still create a
duplicate because the takeover tier only matches keyed records.

When an enrolled machine authenticates its relay control channel (`ControlAuth`), it includes an
optional `deviceKey` computed for its enrolled account origin (honouring `FERRYX_ENROLL_DEVICE_KEY=0`,
container opt-outs, and a persisted `deviceKeyOmitted: true` flag in `account-enrollment.json`, and
omitted when not enrolled for that relay). On admission, once the
machine's Ed25519 signature and enrolled public key are verified, the relay runs a targeted
single-row `UPDATE` that stores `device_key` only when the authenticated machine's active record
still has `device_key IS NULL`. Backfill never overwrites a non-NULL key, never touches revoked
records, ignores malformed keys, logs read-only standby refusals at debug level, and never fails
control admission. Headless hosts therefore backfill automatically with no owner browser session,
and their very first reinstall afterwards takes over the existing record.

`lastSeenAt` is real: the relay refreshes it when an account machine's control channel is
admitted (including a reconnect) and every 120 s while that channel stays open, with a 60 s
minimum gap between writes so a reconnect storm does not become a write storm. It is never
touched on close — a fresh `lastSeenAt` reads as online for 300 s, so a close-touch would show a
disconnected machine as online for five minutes. The write is a targeted single-row `UPDATE`
(never a whole-store rewrite) on a blocking thread; a read-only standby logs the refusal at debug
level. Settings shows this value as "Last seen".

### Reconcile prune

A daemon that removes a machine from the account does not clean up other machines' inventories.
Each daemon's periodic reconcile therefore prunes its own: after a successful, authoritative
machine list (an HTTP 200 whose body is a JSON array — anything else skips the prune), every
paired-host inventory row that came from the account (carries an attach binding), belongs to the
same relay origin, and whose machine id is not in the list and is not the local installation is
forgotten, and the UI is notified. Rows without an attach binding and rows of another origin are
never forgotten, a machine with a reconcile already in flight is skipped, and nothing is pruned
when the list fails or is not authoritative. One accepted side effect: signing into a different
account on the same relay forgets the previous account's rows; they return when you sign back in.

A machine whose own record vanished (it was removed while it stayed signed in) re-enrolls by
itself on the next reconcile. It sends its device key when its identity was regenerated — the
takeover above then reuses its old record — and omits the key when the record was revoked or
already taken over at a higher epoch, so two installs sharing a key never keep taking one record
from each other. A terminal refusal such as `ACCOUNT_MACHINE_CLAIMED` parks the machine until the
next sign-in or daemon restart; transient failures and a suspended account (`402`, which clears
when the owner pays) are retried on the next pass. A team admin's daemon never asks for grants on
teammates' machines (`ownedByCaller: false`). Removing a machine for good therefore means
signing out on it, which the removal confirmation in Settings says.

### Rollout and cleanup

Every new wire field (`deviceKey` on the enroll request, on `ControlAuth`, and on machine views)
is optional in both directions without bumping protocol versions, so old clients against a new
service and new clients against an old service keep working; the SQLite store gains the
`device_key` column through a forward-only schema migration that a read-only standby skips.
Deploying the updated production relay is an owner action — see the "Production relay build"
section of `docs/releases/LOCAL_RELEASE_RUNBOOK.md`.

Nothing here deletes or expires existing account records by itself. Pre-existing keyless
duplicates that your account already collected (and are no longer connecting to backfill) are
cleaned up deliberately via Settings > Remote machines (offline machines carry a Remove action)
or `ferryx-cli account machines remove <id>`; `ferryx-cli account machines remove --duplicates`
catches duplicates that share a non-empty device key or a matching machine id or public key, and
never marks live (`online: true`) device-key records as duplicates (when a device-key group has live
records, every live record is kept and only offline siblings are flagged).

## No PIN registration

A machine is added with the account or over SSH; there is no PIN for it in the app, the CLI, the
daemon or the relay. `POST /api/v1/pair/exchange` on a machine's own gateway redeems an account or
SSH grant into a device token. It also takes the 6-digit code from Settings > Remote Access, which
only opens that one machine's gateway in a browser on the same network. The relay does not serve
the exchange.

## Relay traffic

Reachability is unchanged: local network, Tailscale, relay, and a saved SSH forward all remain ways to
reach a daemon. The account design runs one end-to-end handshake before any gateway byte so the relay
forwards ciphertext and cannot read terminal content or the pairing capability.

The handshake itself lives in `src-tauri/src/remote/attach_crypto.rs` and is covered by tests that
splice a recording proxy between the two ends: the recorded bytes never contain the planted payload,
an unbound device key is rejected, a substituted machine key cannot complete the handshake, and a
plaintext client cannot attach.

That handshake now carries relay-proxied web and paired-host traffic. Updated web and desktop
clients that hold an attach key reach the `/host/...` APIs and WebSockets only through
`POST /api/v1/attach/session?e2e=1` followed by `/tunnel/opaque/{id}`, and the relay splices
ciphertext it cannot read. A machine saved by an old PIN pairing has no attach key;
the client answers `REPAIR_REQUIRED` without contacting the relay and asks for the machine to be
added again with the account.

The relay refuses every plaintext route with `E2E_REQUIRED` (HTTP 426).

Tests: `an_e2e_host_proxy_request_never_reaches_the_relay_in_plaintext`,
`a_legacy_client_without_e2e_still_works_and_logs_deprecation`,
`a_relay_requiring_e2e_refuses_plaintext_with_a_typed_error`, and
`ui/src/remote/remoteClient.relayE2E.test.ts`.

## Commercial billing and operations

Commercial deployments serving paid managed relays connect to Lemon Squeezy for subscription
checkout, quantity adjustments, and webhook synchronization. For complete deployment setup,
systemd drop-in configuration, SQLite storage maintenance, and 7-day grace period enforcement,
see the [Billing Operations Runbook](billing-operations.md).
