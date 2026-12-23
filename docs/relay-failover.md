# Hosted relay: warm standby, failover and status page

`relay.ferryx.dev` runs on two hosts:

| Role | Host | Account database | Litestream |
|------|------|------------------|------------|
| Primary | primary VPS (`ferryx-relay.service`, direct TLS on port 443) | writable | `replicate` to cross-provider/region S3 (7d retention) |
| Warm standby | standby VPS (`ferryx-relay.service` + `standby.conf` drop-in) | read-only replica, refreshed every minute | disabled |

The account database is `<FERRYX_ACCOUNT_DATA_DIR>/account-store.sqlite3`
(`src-tauri/src/account/store_sqlite/mod.rs`, `STORE_SQLITE_FILENAME`). Never use
`relay.checka.cc`; the tooling rejects it.

## One writer, always

Exactly one host writes account data. The standby's data directory carries the marker file
`standby.readonly`. While it exists, `ferryx-relay`:

- refuses every non-GET account request with HTTP 503 and the typed body
  `{"code":"ACCOUNT_STORE_READ_ONLY","details":{"role":"standby"}}`;
- refuses every store write (`mutate_transaction`, `save`) with the same code, which also covers
  GET handlers that write;
- does not start the commercial suspension and billing notice sweepers;
- answers `GET /healthz` with `{"ok":true,"role":"standby"}` (the primary says `"primary"`).

Relay tunnels (control, data, browser sessions) work on the standby, so paired machines keep
working through a failover. On a commercial standby the entitlement check behind every tunnel
evaluates the replica without persisting the grace transition (and sends no transition notice);
the primary persists it once it is back. Sign-in, enrollment, grants and billing changes wait for the primary
or a promotion. The marker is created before the first restore and removed only by
`promote-standby`.

## Supervisor lease on the relay

The relay decides which machine of an account runs the supervisor. The decision is a lease
row per account in the account database (schema v3): `supervisor_leases` (holder, fence,
`expires_at`, last checkpoint id, released flag, reservation), `supervisor_lease_fences`
(the highest fence ever issued, never lowered) and `supervisor_relay_epoch` (one row, `0`
until the first promotion). Lease rows are never deleted, only marked released. The rules live
in `src-tauri/src/account/supervisor_lease.rs`:

- `TTL_SECS = 120`: every grant and renew is valid for 120 s of relay time.
- `RENEW_SECS = 20`: the holder renews every 20 s.
- `GRACE_SECS = 30`: after expiry, another machine still cannot take the lease for 30 s.
- A fence is `(relay_epoch << 32) | counter`. A new holder always gets a fence above every
  fence recorded for the account; the same holder keeps its fence within one epoch.
- Another machine gets a free lease (released, past `expires_at + GRACE_SECS`, or from an older
  epoch) only if it presents the last recorded checkpoint id, or the lease was released to it
  in this epoch, or it asks with `force`.
- The row's own holder whose fence is from an older epoch (after a promotion) re-acquires
  without the checkpoint check and gets a new fence in the current epoch. A replica restored
  before the holder's newest checkpoint therefore cannot strand the account.
- Startup quarantine: for `TTL_SECS + GRACE_SECS` (150 s) after a writable relay process
  starts, it refuses with `LEASE_HELD` any acquire (including `force`) by a machine other than
  the holder of an un-released row, in any epoch, and a query from such a machine reports the
  lease as held. A holder may have run on renews that another relay answered and this one never
  saw; it stands down before the quarantine ends. A grant that displaces a row, another
  machine's or the requester's own (an older fence), reports `previousExpiresInSecs` as the
  later of the row's `expires_at + GRACE_SECS` and the quarantine end, minus now. The own row
  waits too: a replica that missed an A->B takeover restores A's row, and B may still run unseen
  until the quarantine ends. Outside the quarantine the wait is the row's own expiry plus grace.

Daemons send the requests over their authenticated control channel. The relay takes the
machine and account from the control socket's key, never from the message. Requests are
`SupervisorLeaseAcquire`, `SupervisorLeaseRenew`, `SupervisorLeaseRelease` and
`SupervisorLeaseQuery`; the one reply is `SupervisorLeaseAck` with `outcome`
`granted | renewed | released | refused | unavailable` and a `reasonCode`. A relay that serves
leases lists `supervisorLeaseV1` in the `capabilities` of its control challenge.

| relay | acquire / release | renew | query |
|-------|-------------------|-------|-------|
| primary | decided in one write transaction | extends by `TTL_SECS` | current holder |
| standby (`standby.readonly`) | `unavailable`, `ACCOUNT_STORE_READ_ONLY` | `renewed` only while the replicated row names the same holder, fence and epoch, is not released, and `now + TTL_SECS` does not pass its `expires_at`; never extends the lease | current holder |
| replica that predates schema v3, or no account store | `unavailable`, `LEASE_UNSUPPORTED` | same | same |

The standby never writes and never extends a lease. The primary never learns of a renew the
standby answered, so a lease kept alive past the replicated `expires_at` could still be running
when the primary is back and grants the lease to another machine. So while the primary is down,
the current holder keeps the supervisor at most until the replicated `expires_at` (the last
expiry the primary recorded, at most `TTL_SECS` after its last renew there), then stands down.
No other machine can take the lease over and nothing is released. A move or a takeover waits for
the primary or for a promotion. A read-only store never runs the v3 migration.

In detail, a standby relay (`ferryx-relay` with `standby.readonly` in its data directory)
answers lease requests like this (`answer_standby_lease` in `src-tauri/src/remote/relay_server.rs`):

- `SupervisorLeaseAcquire` and `SupervisorLeaseRelease` get outcome `unavailable` with
  `reasonCode` `ACCOUNT_STORE_READ_ONLY`, without reading the store. This includes a forced
  acquire.
- `SupervisorLeaseRenew` re-reads the replicated row on every request. If the row is released,
  names another machine or fence, or the fence is not in the replica's current epoch, it answers
  `refused` with `LEASE_NOT_HOLDER`. Otherwise, on the standby's clock:
  - `now + TTL_SECS <= expires_at`: `renewed`. The daemon counts a renew as valid for
    `TTL_SECS` less its margin from when it sent it, so its deadline stays before the replicated
    expiry.
  - `now < expires_at`: `unavailable` with `ACCOUNT_STORE_READ_ONLY`. The holder keeps the
    deadline of its last grant, which is before `expires_at`, and stands down when it passes.
  - from `expires_at` on: `refused` with `LEASE_NOT_HOLDER`; the holder stands down at once.

  Every ack reports the replicated expiry, never a later one. The checkpoint id a renew carries
  is not recorded.
- `SupervisorLeaseQuery` reports the replicated holder and expiry.

What this means for daemons while only the standby relay is up:

- The holder stops running the supervisor within `TTL_SECS` of its last renew on the primary,
  even while the standby relay is up.
- A holder's clean `ferryx hub stop` still publishes its final checkpoint, but its release is
  not acknowledged. Its lease runs out on its own (TTL plus grace). No standby daemon can acquire
  it until the primary is back or promoted.
- `ferryx hub move-here` (also with `--force`) cannot acquire the lease. A move that staged an
  import discards it, and the target keeps its own database.
- A standby daemon does not take over automatically, because acquire is unavailable.
- After a promotion, the epoch bump makes the old holder's fence unrenewable; the holder
  re-acquires and gets a new-epoch fence (see "Promotion and failback").
- After failback (the primary relay restarts), the startup quarantine keeps every other machine
  from taking the lease for `TTL_SECS + GRACE_SECS`, so the old holder has stood down before any
  takeover.

Refusal codes in `reasonCode`: `LEASE_HELD` (another machine holds a live or in-grace lease),
`LEASE_CHECKPOINT_MISMATCH` (the lease is free but the caller's checkpoint is not the last
recorded one), `LEASE_NOT_HOLDER` (renew with a wrong holder, fence or epoch, or a released
row), `LEASE_MACHINE_NOT_ENROLLED`, `LEASE_FENCE_EXHAUSTED`, `LEASE_STORE_ERROR`.

### Deploy order for the lease

1. Upgrade the standby relay first. Its store is read-only, so the new binary does not migrate
   it; until the replica carries the v3 tables it answers `LEASE_UNSUPPORTED`.
2. Upgrade the primary. Its first start migrates the account database to v3, and Litestream
   carries the new tables to the standby.
3. Then upgrade the daemons (see `docs/supervisor/unified-cutover.md`).

Never downgrade a relay below the lease version once daemons have seen `supervisorLeaseV1`:
those daemons stay on standby against a relay without the capability instead of starting their
own supervisor.

## Tooling

`scripts/relay-failover.mjs` prints a JSON plan for each command and changes nothing unless
`--apply` is given. Copy `scripts/relay-failover.example.json` to a private path, fill in
`standby.ssh` and `standby.ip` once the standby VPS is ready, and keep the file out of git.

```bash
bun scripts/relay-failover.mjs deploy-standby  --config ~/ferryx-relay-failover.json   # dry run
bun scripts/relay-failover.mjs deploy-standby  --config ~/ferryx-relay-failover.json --apply
bun scripts/relay-failover.mjs dns primary     --config ~/ferryx-relay-failover.json --apply
bun scripts/relay-failover.mjs promote-standby --config ~/ferryx-relay-failover.json --apply
bun scripts/relay-failover.mjs demote primary  --config ~/ferryx-relay-failover.json --apply
```

With `standby.ssh` or `standby.ip` unset, standby plans print `blockedOn: STANDBY_HOST_MISSING`
and `--apply` refuses to run. `bun test scripts/relay-failover.test.mjs` pins the plans against
`scripts/fixtures/relay-failover/`; regenerate a fixture with the dry run when a plan changes
on purpose.

Secrets never enter a plan, argv, or log. Before `deploy-standby`, create on both hosts:

- `/etc/ferryx/litestream.env`: `LITESTREAM_ACCESS_KEY_ID`, `LITESTREAM_SECRET_ACCESS_KEY` for
  the S3-compatible bucket named in the config (hosted in a different provider or region from the
  primary, with `retention: 168h`);
- `/etc/ferryx/relay.env` on the standby: a copy of the primary's private relay environment
  (machine tokens, mail and Lemon Squeezy keys).

`deploy-standby` also copies the account signing key and the relay machine key registry from
the primary, so grants and control-channel keys verify on either host, and stages the primary's
canonical TLS certificate cache root-only (`0700`) at `/var/lib/ferryx-relay-tls-staged` so it is
installed only at promotion.

## Cloudflare DNS failover

Used: **direct TLS with Cloudflare DNS-only A records** (`cloudflare.mode = "dns"`). Each relay
binds port `443` directly via `AmbientCapabilities=CAP_NET_BIND_SERVICE` and `--tls-domain`,
leaving `FERRYX_ACCOUNT_TRUST_PROXY_HEADERS` unset so account rate limits key on the real TCP
peer address. While a host is a warm standby, `/etc/systemd/system/ferryx-relay.service.d/standby.conf`
overrides `ExecStart` to serve its own `directHostname` and certificate.

`relay.ferryx.dev` resolves via a DNS-only (`proxied: false`) A record with a `60` s TTL;
`relay-1.ferryx.dev` and `relay-2.ferryx.dev` stay as direct hostnames for per-host checks.
Any `cloudflare.mode` other than `dns` (including `load-balancer` and `tunnel`) is refused by
the tooling (`CLOUDFLARE_MODE_UNSUPPORTED`).

`promote-standby --apply` and `dns <primary|standby> --apply` read the Cloudflare API token
from `CLOUDFLARE_API_TOKEN`, `CLOUDFLARE_API_TOKEN_FILE`, or `cloudflare.tokenFile` (never from
inline config, plans, argv, or logs), together with `CLOUDFLARE_ZONE_ID` (or `cloudflare.zoneId`).

## Daemon-side failover

Daemons follow `relay.ferryx.dev`, so DNS failover needs no client change. A daemon can also
list extra relay origins in `FERRYX_RELAY_FALLBACK_URLS` (comma-separated, HTTPS only). After a
failed control connection it tries the next origin; after a healthy session ends it returns to
its configured relay. Control and data channels always use the same origin.

## Failover drill

Promotion of the account server is manual, so stopping the live primary without promoting the
standby causes an outage rather than automatic switchover. The readiness checks during
`deploy-standby` (`standby-health` with `curl --resolve` on `standby.directHostname`, and
`standby-refuses-writes` expecting `ACCOUNT_STORE_READ_ONLY`) verify the live standby without
interrupting the primary.

## Promotion and failback

`promote-standby` follows the D13 sequence:

1. `fence-primary`: disables and stops the old primary's `ferryx-relay.service` and
   `litestream.service` and verifies both are inactive. If the fence fails or cannot be
   confirmed, promotion stops immediately without touching DNS. If the host is unreachable,
   power it off in the provider console, confirm it is powered off, and rerun with
   `--apply --confirm-power-off` (a confirmed provider power-off counts as a fence).
2. `stop-restore-timer` and `stop-relay`: stops `ferryx-standby-restore.timer` and
   `ferryx-relay.service` before the store turns writable.
3. `final-restore`: restores the newest replicated state while `standby.readonly` is still
   present.
4. `remove-marker`: removes `standby.readonly`.
5. `bump-lease-epoch`: runs `ferryx-relay bump-lease-epoch` (with `FERRYX_ACCOUNT_DATA_DIR`)
   to raise the supervisor lease epoch in one write transaction.
6. `install-tls-cache`: installs `/var/lib/ferryx-relay-tls-staged` into the standby's TLS
   cache directory, removes `/etc/systemd/system/ferryx-relay.service.d/standby.conf`, and
   reloads systemd.
7. `start-replication`: enables and starts `litestream.service` and starts `ferryx-relay.service`.
8. `promoted-health`: runs `curl --resolve <publicHostname>:<port>:127.0.0.1` against
   `/healthz` and requires `"role":"primary"`.
9. `update-dns`: updates the Cloudflare DNS-only A record (`ttl: 60`, `proxied: false`) to the
   promoted host's IPv4 address only after the health check succeeds.

The epoch bump is what keeps fences safe across a promotion. The restored replica can lag the
old primary, so it may not know the newest fence. After the bump every fence the new primary
issues is in a higher epoch than anything the old primary issued. A lease row from the old epoch
counts as free for acquire and cannot be renewed once it has expired, so a restored row cannot
revive an old holder. The row's holder re-acquires without the checkpoint check, even when the
restored row records an older checkpoint than the one it presents, and gets a new-epoch fence;
any other machine still has to present the recorded checkpoint (or use `force`). The promoted
relay's startup quarantine keeps every machine except the restored row's holder out for
`TTL_SECS + GRACE_SECS` after it starts. Executing daemons refuse any send stamped with an
older fence.

When the old primary comes back, run `demote primary` so it gets `standby.readonly` and
`standby.conf` and rejoins as a warm standby. Never remove a marker by hand while the other
host is writable, and never start a promoted relay before `bump-lease-epoch` succeeded.

## Status page

`status-page/worker.js` is a Cloudflare Worker on `status.ferryx.dev`. A cron trigger probes
`/healthz` on `relay.ferryx.dev`, `relay-1.ferryx.dev` and `relay-2.ferryx.dev` every minute and
stores per-host daily counts in D1; the page shows current state, role and 90-day uptime per
host, and `/api/status` returns the same data as JSON. Deploy (owner action):

```bash
bunx wrangler d1 create ferryx-status          # put the id into status-page/wrangler.jsonc
bunx wrangler deploy -c status-page/wrangler.jsonc
```

`bun test status-page/` covers the probe, the aggregation and the rendered page.
