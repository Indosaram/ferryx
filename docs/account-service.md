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
`src-tauri/src/remote/relay_server.rs`), so the desktop app (`tauri://localhost`) and the mobile
app can call either one cross-origin.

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
SSH grant into a device token. The relay does not serve the exchange.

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

## Mail decision sync (Schema v15)

An end-to-end encrypted record store for the owner's mail decisions: snooze, reminders, muted
threads, sender decisions, rules, templates, signatures and alert settings. Mail, subjects,
passwords, OAuth tokens and the fast-alert switch and its consent are never synced. It has its own
tables, so turning browser sync off or replacing its key cannot erase it.

All routes take the session bearer. Records are opaque: the service learns their count, sizes,
times and which are tombstones.

| Method | Path | Behavior |
| --- | --- | --- |
| `GET` | `/api/account/v1/mail-sync/meta` | Account id, key id (or none), cursor, usage and quota. |
| `POST` | `/api/account/v1/mail-sync/key` | `{"keyId"}`. Create-once; a second device gets `409 MAIL_SYNC_KEY_EXISTS`. |
| `GET` | `/api/account/v1/mail-sync/changes?since=` | Records changed after the cursor, paged. |
| `POST` | `/api/account/v1/mail-sync/records` | Batch write with the `x-ferryx-mail-sync-key-id` header and each record's expected version. `409 MAIL_SYNC_CONFLICT` writes nothing. |
| `DELETE` | `/api/account/v1/mail-sync` | Deletes records and key (lost key). |

Limits: 64 KiB per record, 100 records per batch, 8 MiB and 20,000 records per account
(`MAIL_SYNC_QUOTA_EXCEEDED`). A client keeps a record over the size limit on the device and reports
`MAIL_SYNC_RECORD_TOO_LARGE`, so it does not hold back the others. Tombstones are kept 90 days; a device away longer reads the whole
store again.

The client is `ferryx-mail` (`decision_sync`). The key is 32 random bytes made on the first
device and given to another one as a recovery code or its QR; records use XChaCha20-Poly1305 with
the record id and version as associated data. Accounts are named by a keyed hash of the address,
messages by Message-ID or the provider's remote id. The latest change per record wins. The desktop
and phone apps hand their account session to the mail engine; a paired computer's mail screen
cannot reach these methods.

## Content-Free Mail Alert Registry (Schema v13, host watchers v14)

The account service, standalone or embedded in `ferryx-relay` on the account role (data nodes
serve none of it), hosts a mail alert registry under `/api/account/v1/mail-alerts/*`. Phones need
no Ferryx account.

| Method | Path | Signed | Body |
| --- | --- | --- | --- |
| `POST` | `/register` | no | `publicKey` (base64url Ed25519), `pushPlatform` (`apns`, `fcm`), `pushToken`, `apnsEnv` (`sandbox`, `production`; APNs only) |
| `POST` | `/confirm` | yes | `nonce` delivered to the push token |
| `GET`, `POST` | `/mailboxes` | yes | create: `provider` (`gmail`, `outlook`, `imap`, `pop3`), `collapseId` (required), `googleIdToken`, `clientState`, `watcherCapabilityHash` (base64), `providerSubscriptionId`, `expiresAt`, `pulseFlag` |
| `PATCH`, `DELETE` | `/mailboxes/{handle}` | yes | patch: any create field except `provider`, `collapseId` and `googleIdToken` |
| `POST` | `/checkin` | yes | empty; answers `200` with `mailboxes`: `mailboxHandle`, `watchState`, `watchStateNum`; and `alertsOff` |
| `DELETE` | `/device` | yes | empty |

Signed requests carry `X-Ferryx-Device-Key`, `X-Ferryx-Timestamp`, `X-Ferryx-Nonce` and
`X-Ferryx-Signature` over `METHOD\nPATH\nBODY_SHA256_HEX\nTIMESTAMP\nNONCE` (test vector in
`crates/ferryx-account/src/mail_alerts/signed_request_vectors.json`). The timestamp may differ
from server time by 300 seconds, and a nonce is stored for as long as its timestamp is accepted.

A registration changes nothing until it is confirmed. A rotated push token is registered and
confirmed again with the same key. Confirming a token that another device already holds (a
reinstall) removes that older device.

A check-in answer lists every mailbox of the device with its watch state (`active`,
`login-rejected`, `provider-refused`, `disabled`, `unreachable`, `missing`, or `null` before the
watcher reports) and a number that grows with every report; the phone ignores a lower number.
Listed and created mailboxes carry the same values as `serverWatchState` and `serverWatchStateNum`.

`alertsOff` is `true` while this relay sends no signal: the alert disable switch is set, or no push
provider is configured. A phone treats a missing field as `false`, shows accounts that depend on
relay signals as unavailable, and checks in on every run until the field is `false` again. A
switched-off mailbox watcher is reported per mailbox, as the `disabled` watch state. A phone learns
either at its next check-in, at most 6 hours apart while nothing else forces one.

`DELETE /mailboxes/{handle}` answers `204` when nothing of the mailbox remains and `202` while the
watcher has not acknowledged its deletion; repeating it answers `202` until then and `404` after.

The phone creates each mailbox's `collapseId`: a random opaque value of 32 to 64 characters from
`A-Za-z0-9_-`. It is sent to APNs as the collapse ID of that mailbox's arrival signals. FCM gets no
collapse key for them: it keeps only four per device, so a key per mailbox would lose signals.

Configuration, set in `/etc/ferryx/relay.env` on the primary and the standby with the same values:

- `FERRYX_MAIL_ALERT_TOKEN_KEY`: 32 bytes, hex or base64; encrypts push tokens at rest.
- `FERRYX_MAIL_ALERT_HMAC_KEY`: 32 bytes, hex or base64; keys the HMAC of normalized Gmail addresses.
- `FERRYX_MAIL_ALERT_GOOGLE_AUDIENCES`: comma-separated OAuth client IDs accepted in Google ID
  tokens. Google's signing keys are fetched from Google and cached.

Without the two keys, or without a push sender for registration, routes answer
`503 MAIL_ALERT_UNAVAILABLE`. A standby answers `503 ACCOUNT_STORE_READ_ONLY`, including for
listing, which records a replay nonce. Devices are limited to 20 mailboxes and expire after 60 days
without check-in. Removing a mailbox or device keeps its pending watcher deletion. Addresses, plain
push tokens and request bodies are never stored or logged.

### Gmail and Outlook changes

The phone watches its own mailboxes with its own tokens: Gmail `users.watch` on `INBOX`, and a
Graph Inbox `created` subscription without resource data, under a separate delegated
`Mail.ReadBasic` consent. The relay holds no provider token. Its webhooks are served by
`ferryx-relay`:

| Path | Caller | Answer |
| --- | --- | --- |
| `POST /api/mail/v1/gmail/push` | Pub/Sub push with an OIDC token | `204`; `401` for a token that is not the configured account's, `403` for another subscription |
| `POST /api/mail/v1/outlook/{handle}` | Graph change notifications | `202`; `200 text/plain` for `validationToken` |
| `POST /api/mail/v1/outlook/{handle}/lifecycle` | Graph lifecycle notifications | as above |

Changes of one mailbox are sent as one signal per 10 seconds. A Gmail address is HMACed to find
its mailboxes and discarded with the `historyId`. A Graph notification counts only when its
`clientState` matches the stored hash; `reauthorizationRequired`, `subscriptionRemoved` and
`missed` become `subscription-action` signals (`reauthorize`, `recreate`, `resync`). A standby, or
a relay without push credentials, answers `503` so the provider retries.

A mailbox listing carries `sharedWithOtherDevices`; a phone calls `users.stop`, which ends the
watch for every device, only when it is `false`.

Documented limit: Graph refuses a second subscription with the same `changeType` and resource
(`409 Conflict`), so only one phone at a time gets Outlook change signals for an account. The
other reports `MAIL_WATCH_OTHER_DEVICE`, keeps finding mail on its periodic sync, and takes over on
a later run once the first subscription is removed or expires.

A signal waiting for its 10 second window is held in memory and is lost if the relay restarts.
The phone's next periodic or foreground sync finds the mail.

Gmail configuration. All three relay settings are needed, or the Gmail webhook answers `503`:

- `FERRYX_MAIL_ALERT_PUBSUB_AUDIENCE`: the audience set on the push subscription.
- `FERRYX_MAIL_ALERT_PUBSUB_SERVICE_ACCOUNT`: the service account that signs the push token.
- `FERRYX_MAIL_ALERT_PUBSUB_SUBSCRIPTION`: `projects/<project>/subscriptions/<name>`.

The topic lives in Google project `789444705286`, and only
`gmail-api-push@system.gserviceaccount.com` is granted publish access on it. Its name is given to
phone builds as `FERRYX_MAIL_GMAIL_TOPIC`; without it Gmail watching reports
`MAIL_WATCH_UNCONFIGURED`.

### Mail signal delivery

`ferryx-relay` sends the signals through `crates/ferryx-push` (APNs over HTTP/2 and FCM HTTP v1).
The standalone `ferryx-account` binary has no sender, so its registration answers 503.

- `FERRYX_APNS_KEY_FILE`, `FERRYX_APNS_KEY_ID`, `FERRYX_APNS_TEAM_ID`: the APNs `.p8` key; set all
  three or none. `FERRYX_APNS_TOPIC` defaults to `com.ferryx.mobile`.
- `FERRYX_FCM_SERVICE_ACCOUNT_FILE`: the Firebase service-account key file (JSON).
- `FERRYX_MAIL_ALERT_GMAIL_FILTERING`: `1` only after Apple grants the notification-filtering
  entitlement; Gmail then sends a mutable alert instead of a background push.

A platform without credentials is unavailable: registration on it answers
`503 MAIL_ALERT_UNAVAILABLE` and nothing is sent.

`FERRYX_MAIL_ALERTS_DISABLE_FILE` names the alert disable switch: while that file exists the relay
sends no signal and no registration challenge, and check-ins answer `alertsOff`. Operations, metrics and recovery are in
[operations/mail-alerts-runbook.md](operations/mail-alerts-runbook.md).

There are eight payloads, pinned in `crates/ferryx-push/fixtures/`: `registration-nonce`,
`gmail-changed`, `outlook-arrived`, `watched-arrived`, `subscription-action`, `refresh-pulse`,
`attention-notice` and `sealed-envelope`. Transient failures are retried with backoff until the
signal expires; a token the provider reports as gone deletes its device.

### Server mailbox watcher (fast alerts)

`crates/ferryx-mail-watch` is a separate service on its own host and host account that watches the
IMAP and POP3 mailboxes of users who turned fast alerts on. The relay never holds a usable mail
password: the phone seals protocol, host, port, user name and password to the watcher's public key
(`crates/ferryx-mail-seal`, shared test vector `src/test_vector.json`), bound to its device,
mailbox handle and an increasing version. App builds pin the key with
`FERRYX_MAIL_WATCH_KEY_ID` and `FERRYX_MAIL_WATCH_PUBLIC_KEY`; without them sealing is typed
unconfigured. To rotate, add the new `<key id>.key` to the watcher, ship builds that pin it, and
remove the old file once no supported build uses it.

Phone routes, signed like the other registry routes:

| Method | Path | Answer |
| --- | --- | --- |
| `PUT` | `/mailboxes/{handle}/watch` | body: the envelope. `200` with `watchState`, `watchStateNum`; `409 WATCH_DELETION_PENDING`, `409 STALE_VERSION`, `422` with `PROVIDER_UNCONFIRMED`, `PROVIDER_REFUSED`, `ADDRESS_NOT_ALLOWED`, `PORT_NOT_ALLOWED`, `UNKNOWN_KEY`, `BAD_ENVELOPE` or `WATCH_NOT_SUPPORTED`; `429 RATE_LIMITED`; `503` when the watcher is unconfigured, unreachable or switched off |
| `DELETE` | `/mailboxes/{handle}/watch` | removes only the server watch, never the mailbox: `202` until the watcher acknowledged, then `204` |

Internal channel, `Authorization: Bearer <shared token>`: the relay calls `POST /v1/watches` on the
watcher; the watcher calls `/watcher/sync` every minute (heartbeat; pending deletions and check-ins,
acknowledged by the next call), `/watcher/signal` (`200` only when APNs or FCM accepted) and
`/watcher/state`. After 15 minutes without a heartbeat the relay marks active mailboxes
`unreachable`.

Relay settings: `FERRYX_MAIL_WATCH_URL` (HTTPS) and `FERRYX_MAIL_WATCH_TOKEN_FILE`.

Watcher settings:

- `FERRYX_MAIL_WATCH_DATA_DIR`: its database. Never back it up; after a loss mailboxes report
  `missing` and phones upload again.
- `FERRYX_MAIL_WATCH_TRANSPORT_KEY_DIR`: transport private keys (base64, mode 0600), outside the data
  directory and never backed up with it.
- `FERRYX_MAIL_WATCH_KEY_COMMAND`: the managed key service outside the host, as a program with
  `wrap` and `unwrap` verbs over stdin and stdout. `FERRYX_MAIL_WATCH_LOCAL_KEY_FILE` with
  `FERRYX_MAIL_WATCH_ALLOW_LOCAL_KEY=1` is for tests and staging only.
- `FERRYX_MAIL_WATCH_RELAY_ORIGIN`, `FERRYX_MAIL_WATCH_TOKEN_FILE`, `FERRYX_MAIL_WATCH_LISTEN`
  (loopback, behind the host's TLS proxy), `FERRYX_MAIL_WATCH_MAX_MAILBOXES`.
- `FERRYX_MAIL_WATCH_DISABLE_FILE`: the global switch. While the file exists nothing is watched and
  every mailbox reports `disabled`.

A login the server refuses is never repeated: the password is discarded and the mailbox reports
`login-rejected`. A `BYE`, a disconnect or silence after the password was sent may be how a server
refuses it, so the watcher tries once more after 10 minutes and treats a second unanswered login the
same way. A restart does not shorten the wait. Failures before the password is sent, and replies
that name a temporary reason, are retried as outages.

Providers are recognised by the typed host, its CNAME chain and its MX records. Only Naver is
allowed today (fixed five-minute checks, no IDLE); the other listed providers are unconfirmed until
the owner records a terms check in `src/providers.rs`. Other public servers are accepted. Servers are
reached only at public addresses on ports 993, 143 (STARTTLS), 995 and 110 (STLS) with a publicly
trusted certificate. Registrations are limited per device and client address, failed logins also
per account on a host.

### Alerts without a fast alert: timed relay work

The relay runs this once a minute (never on a standby):

- **Refresh pulse.** Every device that checked in within 14 days gets a content-free
  `refresh-pulse` every 30 minutes, at an offset derived from its device ID. Host or server
  watching does not stop it, so Gmail and Outlook subscriptions keep renewing.
- **Expiry notice.** A mailbox whose `expiresAt` is under 24 hours away and was not renewed sends
  its device one `attention-notice` per expiry, however many mailboxes lapse together. It names no
  account. The phone shows the same notice when a watch newly needs the user.
- **Lost computer.** See below.

### A paired computer as watcher

A computer can watch one account of a phone instead of the server watcher, never both.

| Method | Path | Authentication | Result |
| --- | --- | --- | --- |
| `PUT` | `/api/account/v1/mail-alerts/mailboxes/{handle}/host-watcher` | signed | body: `capabilityHash` (base64 SHA-256). `200` with `watchState`, `watchStateNum`; `409 SERVER_WATCH_ACTIVE` or `WATCH_DELETION_PENDING` while any server record remains |
| `DELETE` | `/api/account/v1/mail-alerts/mailboxes/{handle}/host-watcher` | signed | revokes the capability, `204` |
| `POST` | `/api/mail/v1/host-watch/{handle}/checkin` | `Bearer <capability>` | `204` |
| `POST` | `/api/mail/v1/host-watch/{handle}/signal` | `Bearer <capability>` | body: a `push_seal` envelope of kind `new-mail`. `200` when APNs or FCM accepted, `410`, `502`; `400 UNSEALED_REJECTED` for anything else |

A revoked or unknown capability answers `401 HOST_WATCH_REVOKED`. While a computer watches, a
server watch and a `watcherCapabilityHash` are refused with `409 HOST_WATCHER_ACTIVE`. The computer
checks in every 15 minutes; after 45 minutes of silence the relay sends the phone `watcher-lost`,
and `resync` once it is back. Only the relay holds push credentials.

The phone hands the computer the capability over the paired encrypted route:
`PUT /api/v1/mail/watcher` with `accountEmail`, `phoneAccountId`, `mailboxHandle`, `relayUrl`,
`capability` (`204`; `409 MAIL_ACCOUNT_NOT_READY` or `MAIL_SEAL_KEY_MISSING`), and
`DELETE /api/v1/mail/watcher/{handle}`. Sender and subject travel only inside the envelope; its
`mail_key` is the phone's announced-message key, so one message alerts once.
