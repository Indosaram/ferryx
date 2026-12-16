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
| `FERRYX_ACCOUNT_DATA_DIR` | no | Store directory, default `~/.ferryx/account`. Holds `account-store.json` at mode 0600. |
| `FERRYX_MAIL_DIR` | no | Where the file mailer writes magic links. Development only. |
| `FERRYX_ACCOUNT_BIND` | no | Listen address, default `127.0.0.1:43822`. |
| `FERRYX_ACCOUNT_LOGIN_PER_HOUR` | no | Login requests per email per hour, default 5. |
| `FERRYX_ACCOUNT_MAX_BODY_BYTES` | no | Request body limit, default 4096. |

The service requires an explicit `FERRYX_ACCOUNT_ORIGIN` or saved `account-origin` file; without either it refuses to start with `ACCOUNT_ORIGIN_UNSET`. CLI clients instead default to `https://relay.ferryx.dev`. Use `--origin`, `FERRYX_ACCOUNT_ORIGIN`, or a saved origin to select a self-hosted service.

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
| `POST` | `/api/account/v1/device/request` | Starts email-based headless device authorization. |
| `POST` | `/api/account/v1/device/poll` | Polls an issued device authorization until approved. |
| `GET` | `/api/account/v1/device/approve` | Approves a pending device authorization through the email link. |
| `POST` | `/api/account/v1/logout` | Bearer-authenticated. Revokes that session. |
| `POST` | `/api/account/v1/enrollment-codes` | Bearer-authenticated. Issues a single-use enrollment code bound to the account and origin, 10 minutes. |
| `GET` | `/api/account/v1/machines` | Bearer-authenticated. Lists the machines owned by that account. |
| `POST` | `/api/account/v1/machines/enroll/challenge` | `{"machineId": "..."}`. Returns a nonce to sign. |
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

The standalone `ferryx-account` binary has no CORS layer, so a browser or desktop webview on
another origin cannot call it directly. The relay embeds the same router behind its CORS
middleware (`relay_cors_middleware` in `src-tauri/src/remote/relay_server.rs`), which is how the
desktop app reaches it on `relay.ferryx.dev`.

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

## What replaced the PIN

`ferryx pair generate` and the Remote Access pairing-code button no longer issue credentials. They
answer `ACCOUNT_LOGIN_REQUIRED` (the CLI exits 2) and point at account enrollment. The pairing
exchange itself still exists and still works: it is what redeems an account-issued capability into a
device token on the target machine.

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
ciphertext it cannot read. Devices paired by PIN have no attach key; they get a `REPAIR_REQUIRED`
prompt to re-enroll through the account.

The relay refuses every plaintext route with `E2E_REQUIRED` (HTTP 426) by default. An operator
can set `FERRYX_RELAY_REQUIRE_E2E=0` to serve plaintext temporarily; each such request logs a
deprecation warning.

Tests: `an_e2e_host_proxy_request_never_reaches_the_relay_in_plaintext`,
`a_legacy_client_without_e2e_still_works_and_logs_deprecation`,
`a_relay_requiring_e2e_refuses_plaintext_with_a_typed_error`, and
`ui/src/remote/remoteClient.relayE2E.test.ts`.

## Commercial billing and operations

Commercial deployments serving paid managed relays connect to Lemon Squeezy for subscription
checkout, quantity adjustments, and webhook synchronization. For complete deployment setup,
systemd drop-in configuration, SQLite storage maintenance, and 7-day grace period enforcement,
see the [Billing Operations Runbook](billing-operations.md).
