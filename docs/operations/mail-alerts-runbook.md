# Mail alerts: relay and watcher runbook

For the operator of the relay (`ferryx-relay`) and the server mailbox watcher
(`ferryx-mail-watch`). Routes, payloads and settings are described in
[account-service.md](../account-service.md); relay hosts, standby and failover in
[relay-failover.md](../relay-failover.md).

**Status: nothing here has been run.** No build, test, load run, migration rehearsal, key rotation
or restore has been performed for the mail alert release, and nothing is deployed. Every production
deployment, store submission and Google submission needs the owner's explicit go-ahead.

Alerts are only a hint to sync. With alerts fully off, phones and computers still send, receive and
sync mail on their own periodic and foreground syncs.

## Secrets

Relay secrets live in `/etc/ferryx/relay.env` (and files it names) on the primary **and** the
standby, root-owned, mode 0600, with the same values. Never put them in the repository, a command
line or a log. Keep an offline copy of the two 32-byte keys: the database replica is useless for
alerts without them.

| Secret | Setting | Where it comes from | Rotation |
| --- | --- | --- | --- |
| Push token key | `FERRYX_MAIL_ALERT_TOKEN_KEY` | `openssl rand -base64 32` | Forces every phone to register again, see below |
| Gmail address HMAC key | `FERRYX_MAIL_ALERT_HMAC_KEY` | `openssl rand -base64 32` | Same procedure |
| APNs key | `FERRYX_APNS_KEY_FILE`, `_KEY_ID`, `_TEAM_ID` | Apple developer console | Create the new key, install it, restart, check `delivered` grows, then revoke the old one |
| FCM service account | `FERRYX_FCM_SERVICE_ACCOUNT_FILE` | Firebase console | Add a second key, install, restart, check, delete the old key |
| Google audiences | `FERRYX_MAIL_ALERT_GOOGLE_AUDIENCES` | Google project 789444705286 | Add new client IDs before shipping apps that use them |
| Pub/Sub settings | `FERRYX_MAIL_ALERT_PUBSUB_AUDIENCE`, `_SERVICE_ACCOUNT`, `_SUBSCRIPTION` | Google project | Not secrets; change together with the push subscription |
| Relay-watcher token | `FERRYX_MAIL_WATCH_TOKEN_FILE` on both sides | `openssl rand -base64 48` | Set the watcher disable switch, replace both files, restart both, remove the switch |

### Rotating the token or HMAC key

There is no re-encryption: stored push tokens and address HMACs are bound to the old keys. Rotation
removes the registrations, and each phone registers again at its next run (it receives
`401 DEVICE_NOT_FOUND`, forgets its registration and starts over).

1. Set the alert disable switch.
2. Take a database backup (below).
3. Stop `ferryx-relay`, install the new key in `relay.env` on both hosts.
4. On the primary, keep the watcher deletions and remove the devices:

   ```bash
   sqlite3 "$FERRYX_ACCOUNT_DATA_DIR/account-store.sqlite3" <<'SQL'
   PRAGMA foreign_keys = ON;
   BEGIN IMMEDIATE;
   INSERT INTO mail_alert_pending_watcher_deletions
     (deletion_id, mailbox_handle, watcher_capability_hash, created_at)
     SELECT lower(hex(randomblob(16))), mailbox_handle, watcher_capability_hash, unixepoch()
     FROM mail_alert_mailboxes WHERE watcher_capability_hash IS NOT NULL;
   DELETE FROM mail_alert_challenges;
   DELETE FROM mail_alert_devices;
   COMMIT;
   SQL
   ```

5. Start the relay and remove the switch. Alerts stay off for a phone until it next runs.

### Rotating the watcher's transport key (the credential key)

Phones seal credentials to a public key pinned in the app.

1. Generate 32 random bytes, base64, mode 0600, as `<new key id>.key` in
   `FERRYX_MAIL_WATCH_TRANSPORT_KEY_DIR`; keep the old file. Restart the watcher.
2. `ferryx-mail-watch public-key <file>` prints the public key. Ship app builds with
   `FERRYX_MAIL_WATCH_KEY_ID` and `FERRYX_MAIL_WATCH_PUBLIC_KEY` set to it.
3. Remove the old file only when no supported build pins it. A phone still on it gets
   `UNKNOWN_KEY`.

The managed wrapping key (behind `FERRYX_MAIL_WATCH_KEY_COMMAND`) is rotated inside the key
service; the program must still unwrap data keys wrapped by earlier versions. To retire a version
completely, have phones upload again: set the watcher disable switch, delete the watcher data
directory, remove the switch.

## Database backup

- Relay: the registry is in `account-store.sqlite3`, already replicated by Litestream (7 days of
  retention) and checked by `ferryx-backup-status`. For a point-in-time copy before a change:
  `sqlite3 "$DB" ".backup '$DB.pre-change'"`, mode 0600; delete it when the change is accepted,
  and within 7 days in any case.
- Watcher: **never back up** `FERRYX_MAIL_WATCH_DATA_DIR` or the transport key directory, and
  exclude both from host images and snapshots. After a loss, mailboxes report `missing` and
  phones upload again.

## Standby

- Give the standby the same `relay.env` values, APNs and FCM files and relay-watcher token, or
  alerts stop at promotion.
- A standby refuses registry writes (`503 ACCOUNT_STORE_READ_ONLY`, listing included) and starts no
  expiry sweeper, pulse schedule or watcher heartbeat monitor.
- The disable switch is a local file: set it on **both** hosts, or a promotion turns alerts on again.
- After a promotion restored from the replica, a registration made after the last replicated write
  is gone; that phone registers again.

## Migration

The release moves the account store from schema 12 to 15 (registry 13, host watchers 14, mail
decision sync 15). Migrations are forward-only and run when a writable relay starts.

1. Rehearse on staging with a copy of the production database: start the new binary, check
   `/healthz`, restart it, check again, and run `scripts/relay/mail-compat.mjs`.
2. Back up the database.
3. Upgrade the **standby** binary first. An old standby cannot read a migrated replica.
4. Upgrade the primary. Configure mail alert settings only after it is healthy.

**Rollback means disabling alerts, never running an older relay.** An older binary refuses a store
with a newer schema and exits. Do not restore the pre-migration copy over a live database: it loses
every account change made since. To back out, set the disable switch (or remove the mail settings
and restart) and fix forward.

## Alert disable switch

Relay: `FERRYX_MAIL_ALERTS_DISABLE_FILE=/etc/ferryx/mail-alerts.off` in `relay.env` (the setting
needs one restart; creating or removing the file does not).

```bash
touch /etc/ferryx/mail-alerts.off   # off
rm /etc/ferryx/mail-alerts.off      # on
```

While set: no signal and no registration challenge is sent (registration answers
`503 MAIL_ALERT_UNAVAILABLE`), and each dropped signal logs a warning. Registration management,
check-in and deletion keep working. Gmail and Outlook signals are dropped and repaired by the next
sync; watcher arrivals are retried by the watcher and delivered after the switch is removed.

A phone that is already registered learns it from `alertsOff` in its next check-in answer (at most
6 hours later) and shows the accounts that depend on relay signals as unavailable. A relay with push
credentials for only one platform answers `alertsOff: false` to phones of the other.

Watcher: `FERRYX_MAIL_WATCH_DISABLE_FILE`. Within a minute of the file appearing nothing is
watched, mailboxes report `disabled` and their phones are told (unless the relay switch is also
set). Passwords stay stored, encrypted. Removing the file resumes.

## Watcher host

A separate host (in Korea for production) and host account from the relay.

- Listens on loopback behind the host's TLS proxy. Outbound: the relay, DNS, and ports 993, 143,
  995 and 110.
- Data and transport key directories owned by the service account, mode 0700, not backed up.
- Disable core dumps and swap of the service (`LimitCORE=0`, `MemorySwapMax=0` in its systemd
  unit), so no password reaches disk in clear.
- Production requires `FERRYX_MAIL_WATCH_KEY_COMMAND`. No adapter for a concrete key service exists
  yet; the local key file is for tests and staging only. A call that takes longer than 10 seconds
  is killed and the registration or login that needed it fails, so the program must not leave the
  work to a child that outlives it.
- Only Naver is allowed today. Another preset provider is enabled only after the owner records its
  terms check in `crates/ferryx-mail-watch/src/providers.rs`.
- Login and registration limits are in memory and reset on restart. After a restart every mailbox
  logs in at once.

## Breach response

On suspicion that the watcher host, its keys or its database were exposed:

1. **Stop watching:** create the watcher disable file, then stop the service. If the host is not
   trusted, power it off and remove `FERRYX_MAIL_WATCH_URL` from the relay.
2. **Destroy the key:** disable and schedule destruction of the wrapping key in the key service and
   revoke the host's access to it; delete the data and transport key directories and any image of
   them.
3. **Tell users to revoke app passwords:** every user with fast alerts must revoke the app password
   (or change the mailbox password) at their provider and create a new one. The app has no broadcast
   message for this: use release notes, the site and account mail. The `disabled` notice the app
   shows does not say to revoke anything.
4. Replace the relay-watcher token.
5. Rebuild on a clean host with new transport and wrapping keys and ship builds pinning the new key.
   Phones upload again only with the new passwords.

For a relay exposure: set the disable switch, rotate APNs, FCM and both 32-byte keys (above), and
revoke the relay-watcher token. The relay holds no mail password, OAuth token, body or subject.

## Retention and deletion

| Data | Deleted |
| --- | --- |
| Registration challenge | 10 minutes |
| Device with its mailboxes and nonces | on request, on a dead push token, or after 60 days without check-in (hourly sweep) |
| Pending watcher deletion | when the watcher acknowledges it |
| Watcher record and password | on deletion, on a rejected login, when the relay no longer knows the mailbox, or 30 days without a relay check-in |
| Litestream replica | deleted rows survive up to the 7-day retention |

A device that has not checked in for 14 days gets no refresh pulse.

## Metrics without identifiers

Relay: `GET /internal/admin/v1/metrics` with the admin bearer token.

| Metric | Meaning |
| --- | --- |
| `ferryx_relay_mail_signals_total{outcome}` | `delivered`, `gone`, `unavailable`, `failed`; registration challenges are not counted |
| `ferryx_relay_mail_delivered_seconds_total` | divide its rate by the `delivered` rate for the mean send time |
| `ferryx_relay_mail_alerts_disabled` | what the last send saw |

They are absent when no push credential is configured; treat absence as an alarm. They reset on
restart.

Watcher: `GET /v1/metrics` on its loopback listener with the relay-watcher token:
`ferryx_mail_watch_mailboxes{state}`, `ferryx_mail_watch_disabled`,
`ferryx_mail_watch_unreported_states`.

Watch for: any growth of `failed` or `unavailable`; a rising share of `unreachable`,
`login-rejected` or `provider-refused`; unreported states that stay above zero. Nothing sends an
alarm by itself.

## Load tests

Ignored by default; run on a Linux build host (memory is read from `/proc`).

```bash
cargo test --release --manifest-path crates/ferryx-relay/Cargo.toml --test mail_load -- --ignored --nocapture
cargo test --release --manifest-path crates/ferryx-mail-watch/Cargo.toml --test load -- --ignored --nocapture
```

| Test | Load | Fails when | Reports |
| --- | --- | --- | --- |
| `mail_load` | 10,000 registered devices, one pulse cycle, 100 signals/s for 60 s, loopback APNs | a signal is not accepted or not received, a device gets other than one pulse, p95 >= 2 s, peak RSS >= 1 GiB | counts, p95, slowest pulse tick, RSS |
| `load` | 10,000 mailboxes (half IMAP IDLE, half POP3), two arrivals and a restart, fake servers | a mailbox never signals, p95 delay over 3 min (IMAP) or 10 min (POP3), RSS grows over 50% after the first round, peak >= 2 GiB | lost, repeated, p95, RSS |

The memory ceilings are provisional: they include the fake peers and no baseline exists. The watcher
delays are in paused Tokio time (the watcher's own schedule), not network time. Not loaded: the Gmail
and Outlook webhook routes, FCM, TLS, and the sealed upload route.

## Compatibility

```bash
bun scripts/relay/mail-compat.mjs --old <relay built from origin/main> --new <relay built from the branch>
```

| Combination | Expected | Covered by |
| --- | --- | --- |
| old phone or computer, new relay | existing routes answer as before | `mail-compat.mjs` (health, version, account session and login request only) |
| new phone, old relay | registration fails; mail works | `mail-compat.mjs` (refusal); what the phone shows needs a device |
| new phone, new relay without alert settings | `503 MAIL_ALERT_UNAVAILABLE` | `mail-compat.mjs` |
| old relay on a migrated store | refuses to start | `mail-compat.mjs` |
| old store, new relay, restart | migrates and serves | `mail-compat.mjs` |
| old phone, new computer | paired-computer mail works as before | **open**: no test drives a released phone build |
| new phone, old computer | paired-computer mail works; new controls hidden or typed unsupported | **open**: needs the released desktop and a phone |
| new computer, old relay | mail works; decision sync and scheduled hand-off report unavailable | **open**: needs the desktop against the old relay |

The three open rows need released builds and devices. They are not passed.
