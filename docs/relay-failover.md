# Hosted relay: warm standby, failover and status page

`relay.ferryx.dev` runs on two hosts:

| Role | Host | Account database | Litestream |
|------|------|------------------|------------|
| Primary | primary VPS (`ferryx-relay.service`, direct TLS on port 443) | writable | `replicate` to cross-provider/region S3 (7d retention) |
| Warm standby | standby VPS (`ferryx-relay.service` + `standby.conf` drop-in) | read-only replica, refreshed every minute | disabled |

The account database is `<FERRYX_ACCOUNT_DATA_DIR>/account-store.sqlite3`
(`crates/ferryx-account/src/store_sqlite/mod.rs`, `STORE_SQLITE_FILENAME`). Never use
`relay.checka.cc`; the tooling rejects it.

## One writer, always

Exactly one host writes account data. The standby's data directory carries the marker file
`standby.readonly`. While it exists, `ferryx-relay`:

- refuses every non-GET account request with HTTP 503 and the typed body
  `{"code":"ACCOUNT_STORE_READ_ONLY","details":{"role":"standby"}}`;
- refuses every store write (`mutate_transaction`, `save`) with the same code, which also covers
  GET handlers that write;
- does not start the suspension and revocation sweep or the commercial billing notices;
- answers `GET /healthz` with `{"ok":true,"role":"standby"}` (the primary says `"primary"`).

Relay tunnels (control, data, client sessions) work on the standby too, so once DNS moves to
the promoted host, paired machines keep working through a failover (while the primary still holds
DNS, machines continue reaching the primary). On a commercial standby the entitlement check behind every tunnel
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
in `crates/ferryx-account/src/supervisor_lease.rs`:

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
answers lease requests like this (`answer_standby_lease` in `crates/ferryx-relay/src/relay_server.rs`):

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
bun scripts/relay-failover.mjs backup-status   --config ~/ferryx-relay-failover.json
bun scripts/relay-failover.mjs dns primary     --config ~/ferryx-relay-failover.json --apply
bun scripts/relay-failover.mjs promote-standby --config ~/ferryx-relay-failover.json --apply
bun scripts/relay-failover.mjs resume-primary  --config ~/ferryx-relay-failover.json --apply   # cancel a stopped promotion
bun scripts/relay-failover.mjs resume-primary  --confirm-standby-off --config ~/ferryx-relay-failover.json --apply   # same, standby lost
bun scripts/relay-failover.mjs demote primary  --config ~/ferryx-relay-failover.json --apply
```

With `standby.ssh` or `standby.ip` unset, standby plans print `blockedOn: STANDBY_HOST_MISSING`
and `--apply` refuses to run. `bun test scripts/relay-failover.test.mjs` pins the plans against
`scripts/fixtures/relay-failover/`; regenerate a fixture with the dry run when a plan changes
on purpose.

Paths must be absolute and written without `.`, `..` or a trailing slash. `tlsCacheDir` is replaced
with `rm -rf`, so it needs a directory of its own whose path names `ferryx`: it may not contain, equal
or sit inside another configured path, the staged TLS directory or a system directory, and no part of
its path may be a symbolic link on the host.

Secrets never enter a plan, argv, or log. SSH logins for `primary.ssh` and `standby.ssh`
must be root or have passwordless `sudo`, because `deploy-standby` reads mode-`0700` `ferryx`
directories via `sudo rsync` (`copy-signing-key`) and runs `ferryx-machine-keys-sync.sh` and
`ferryx-tls-stage-sync.sh` as root (`copy-relay-keys`, `copy-tls-cache`) while managing systemd
units. The copies and the sync timers run `ssh <standby.ssh>` as root on the primary, so root there
needs a key and a known host entry for the standby. Both hosts need `sqlite3`, `curl`, `tar`, `rsync`
and `sha256sum`. Redeploying
restarts `litestream.service`, `ferryx-relay.service`, and enabled timers so updated units take
effect. Before `deploy-standby`, create on both hosts:

- `/etc/ferryx/litestream.env`: `LITESTREAM_ACCESS_KEY_ID`, `LITESTREAM_SECRET_ACCESS_KEY` for
  the S3-compatible bucket named in the config (hosted in a different provider or region from the
  primary, with `retention: 168h`);
- `/etc/ferryx/relay.env` on the standby: a copy of the primary's private relay environment
  (machine tokens, mail and Lemon Squeezy keys).

Before it changes anything, `deploy-standby` requires that:

- the target is not a primary: it does not answer `"role":"primary"`, does not run Litestream, and has
  no account database or running relay without `standby.readonly`. No flag bypasses this. After a
  failover it means that `primary` and `standby` still have to be swapped in the config;
- the configured primary answers `"role":"primary"`, has no marker, and its `/etc/litestream.yml`, if it
  has one, names the replica path of this config. If you changed the bucket or path on purpose, move
  that file away first;
- the configured paths on the primary hold the account database, the signing key, a certificate
  and `machine_keys.json`. Pass `--new-relay` only if no machine has ever enrolled; the
  key sync then fails each minute until the first machine does;
- the relay binary is a Linux executable for the standby's architecture. It must also start on the
  standby before it replaces the installed one.

`deploy-standby` also copies the account signing key and the relay machine key registry from
the primary, so grants and control-channel keys verify on either host. On the primary it enables:

- `ferryx-machine-keys-sync.timer` (every 60 s): replaces `machine_keys.json` on the standby by
  atomic rename, so machines without an account keep their key binding after a promotion. The
  receiver must carry `standby.readonly`, so an old primary that boots again cannot overwrite the
  registry of the host that replaced it;
- `ferryx-tls-stage-sync.timer` (every 6 h): refreshes the root-only (`0700`) copy of the
  canonical TLS certificate cache at `/var/lib/ferryx-relay-tls-staged`, so renewed certificates
  are staged before a promotion without exposing private keys to the standby relay.

Both hosts run `ferryx-backup-status.timer` (every 60 s). On the primary its service fails when the
replica is missing or unreadable, or when a write has been missing from it for more than 120 s. An
idle relay does not fail: the check compares the newest replica time with the last change of the
database files, and before it reports `BACKUP_STALE` it restores the replica and compares the contents.
It also compares them when both times are the same second, because a write in that second may be missing.
A write that has not arrived yet is watched until it does or passes the limit, so one check can take
two minutes. A standby cannot be behind its own replica; there the check fails only when the replica
is missing or unreadable. `relay-failover.mjs backup-status` runs the same check on the primary over
SSH; it is read-only, so it runs without `--apply`, and it exits non-zero when the check fails.

**The timer notifies nobody.** A failing check only leaves `ferryx-backup-status.service` in the failed
state on that host (`systemctl --failed`, `journalctl -u ferryx-backup-status`). Until alerting is
connected to it, someone has to look.

## First-time setup

The primary may have been installed by hand, so take its settings from the running host instead of
from the example config.

1. Read what the relay really runs with. Files alone can be stale, so read the merged unit too:

   ```bash
   systemctl cat ferryx-relay.service                 # unit file and every drop-in
   systemctl show ferryx-relay.service -p User -p ExecStart -p Environment -p EnvironmentFiles -p DropInPaths
   ```

   Fill `user`, `binary`, `dataDir` (`FERRYX_ACCOUNT_DATA_DIR`), `relayDataDir` (`FERRYX_RELAY_DATA_DIR`),
   `tlsCacheDir` (`FERRYX_RELAY_TLS_CACHE_DIR` or `--tls-cache-dir`),
   `publicHostname` and `port` from it. If `FERRYX_RELAY_KEY_FILE` is set, the key registry is outside
   `relayDataDir`; move it to `<relayDataDir>/machine_keys.json` and remove the variable first.
   `GET /healthz` must already answer `"role":"primary"`; upgrade an older relay before going on.
2. Carry the other settings over. `deploy-standby` installs its own `ferryx-relay.service` on the standby
   and leaves the primary's unit alone. Every `Environment=` value, drop-in setting and extra argument
   that is not in `scripts/relay/ferryx-relay.service` must go into `/etc/ferryx/relay.env` on the
   standby, together with the primary's own environment files (mode `0600`, copied without printing
   them). Resource limits and other unit options need the same drop-in on the standby; do not name it
   `standby.conf`, which promotion removes.
3. Prepare DNS and the firewall. The standby gets its own certificate over TLS-ALPN-01: before the
   first start, `standby.directHostname` needs a DNS-only `A` record (no `AAAA`) pointing at
   `standby.ip`, and port 443 must be reachable from the internet without a proxy in front. The
   certificate for `publicHostname` is not requested again; it is copied from the primary. If the relay
   listens on another port than 443, that port has to receive the traffic for 443.
4. Install the tools on both hosts, create `/etc/ferryx/litestream.env` on both and
   `/etc/ferryx/relay.env` on the standby, and give root on the primary an SSH key and a known host
   entry for the standby.
5. A primary that never had Litestream needs nothing more: `deploy-standby` downloads the pinned
   version, checks its SHA-256, writes `/etc/litestream.yml` and the unit, and waits up to 60 s for the
   first snapshot in the bucket. Writes made before that snapshot are part of it. The bucket path must
   be empty or belong to this database. If another Litestream already runs there, merge its other
   databases elsewhere first, because the file is replaced.
6. Get a Linux binary. Without `--relay-bin` the tool builds one here, which works only on a Linux
   machine of the standby's architecture. Elsewhere, for example on a Mac, build it on such a machine
   (`cargo build --manifest-path crates/ferryx-relay/Cargo.toml --release --bin ferryx-relay`) and pass the file:

   ```bash
   bun scripts/relay-failover.mjs deploy-standby --config ~/ferryx-relay-failover.json --relay-bin ./ferryx-relay         # dry run
   bun scripts/relay-failover.mjs deploy-standby --config ~/ferryx-relay-failover.json --relay-bin ./ferryx-relay --apply
   ```
7. Afterwards run `backup-status`, and open `https://<standby.directHostname>/healthz` from outside: it
   must answer `"role":"standby"` with a valid certificate.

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
its configured relay. The data channel of a session goes to the relay that announced the session. For a machine
on a data node ([relay-scaling.md](relay-scaling.md)) that is normally the node: the daemon keeps a control
channel there, next to the one to its configured relay.

## Failover drill

Promotion of the account server is manual, so stopping the live primary without promoting the
standby causes an outage rather than automatic switchover. The readiness checks during
`deploy-standby` (`standby-health` with `curl --resolve` on `standby.directHostname`, and
`standby-refuses-writes` expecting `ACCOUNT_STORE_READ_ONLY`) verify the live standby without
interrupting the primary.

`scripts/relay-failover-drill.sh --relay-bin <path> [--evidence-dir <dir>]` rehearses the whole
procedure on a Linux host with `sqlite3` and a real `ferryx-relay` (built from
`crates/ferryx-relay/Cargo.toml`) and Litestream 0.3.13, pinned by SHA-256. It needs no root and touches no real host. Every
step goes through the real CLI with `--apply`: deploy, kill the primary under a fixed-rate writer,
promote with `--confirm-power-off`, boot the old primary again, demote it, let the backup alarm
fire, and fail back. Before that it loses the standby at three steps of a promotion and once after DNS
moved, brings the old primary back each time, and lets the standby return. In between it injects the cases that must be refused: a primary that answers ssh
but cannot be stopped, a replica that rejects writes, a deployment with the roles not swapped, and a
replica that is too old. Shims stand in for `ssh`, `sudo`, `systemctl`, the S3 bucket, TLS and the
Cloudflare API; the header of the script lists them. The run fails unless the newest restored write
is at most 60 s older than the kill, `PRAGMA integrity_check` is `ok`, the lease epoch rises by
exactly one, and a machine registered during the drill is admitted after the promotion.

## Promotion and failback

`promote-standby` follows the D13 sequence (after preflighting Cloudflare DNS to confirm exactly
one `A` record and no `AAAA`/`CNAME` records exist for `publicHostname`):

1. `verify-standby-role`: requires `standby.readonly` on the target and, when its `/healthz`
   answers, `"role":"standby"`; refuses to promote a host that already acts as primary.
2. `verify-tls-cache` and `verify-standby-dirs`: require a non-empty
   `/var/lib/ferryx-relay-tls-staged` and directories that are safe to replace. These checks run before
   the fence, so a standby that cannot take over never causes an outage.
3. `probe-primary` asks the old primary to answer over SSH, which decides how it is taken out:
   - It answers. `verify-replication` first requires that it replicates to the path in this config and
     is at most 30 s behind, and `sync-machine-keys` copies `machine_keys.json` to the standby; nothing is
     stopped if either fails. `fence-primary` then stops the sync jobs,
     `ferryx-relay.service` and `litestream.service`, which ships the last writes as it stops, and
     verifies that both units are down and nothing answers on the relay port. `prove-last-write`
     restores the replica on the stopped primary and compares it with the stopped database, so an
     acknowledged write cannot get lost unnoticed. `final-machine-keys` copies `machine_keys.json` once
     more, with the machine keys the relay accepted after the last copy. A primary without that file has
     none to copy. `--confirm-power-off` skips none of this.
   - SSH cannot connect at all (timeout, no route). Power the host off in the provider console,
     confirm it is powered off, and rerun with `--apply --confirm-power-off`. The relay port of
     `primary.ip` must be silent too. The tool prints the time of the newest replicated write. Compare it
     with when the outage began: writes that the old primary accepted in between are lost, and so are
     machine keys it accepted after the last run of `ferryx-machine-keys-sync.timer`. If that
     write is older than 60 s now, `--accept-stale-replica` is needed too. The age includes the
     outage so far and any idle time, and it does not say how many writes are missing.
   - Anything else is refused with `PRIMARY_NOT_PROVEN_OFF`, whatever the flags: a refused connection,
     a failed login or host key, a dropped session, an unknown name or a jump host do not show that the
     host is off. `primary.ssh` has to connect directly for the power-off path to work.

   A primary that answers SSH but cannot replicate (`verify-replication` or `prove-last-write` fails and
   Litestream or the bucket access cannot be repaired) cannot be promoted away from while it runs. Its
   newest writes are only on its own disk. If it can still serve, keep it (`resume-primary` if it was
   fenced). Otherwise power it off in the provider console, confirm it is off, and use the power-off path
   above. The writes after the printed time are then lost unless that disk is recovered.
4. `stop-restore-timer` and `stop-relay`: stops `ferryx-standby-restore.timer` and
   `ferryx-relay.service` before the store turns writable, and disables both. A standby that loses power
   from here on starts neither a relay nor a replicator when it returns, until step 12.
5. `final-restore`: stops any in-flight `ferryx-standby-restore.service` run, then runs a fresh
   restore while `standby.readonly` is still present, and requires a database afterwards.
6. `remove-marker`: removes `standby.readonly`.
7. `bump-lease-epoch`: runs `ferryx-relay bump-lease-epoch` (with `FERRYX_ACCOUNT_DATA_DIR`)
   to raise the supervisor lease epoch in one write transaction.
8. `install-tls-cache`: copies `/var/lib/ferryx-relay-tls-staged/.` into the standby's TLS
   cache directory, removes `/etc/systemd/system/ferryx-relay.service.d/standby.conf`, and
   reloads systemd.
9. `promoted-litestream-config` and `start-replication`: writes `/etc/litestream.yml` for the next
   replica generation (`<path>/gen-<N+1>`), records that generation atomically in the failover
   config, then starts `litestream.service` and `ferryx-relay.service`. Because each
   promotion moves to a new replica path, an un-disabled old primary that boots later after
   `--confirm-power-off` cannot write into the live replica.
10. `promoted-health`: polls `curl -sf --max-time 5 --resolve <publicHostname>:<port>:127.0.0.1`
    against `/healthz` with a bounded 60 s deadline and requires `"role":"primary"`.
11. `update-dns`: updates the Cloudflare DNS-only A record (`ttl: 60`, `proxied: false`) to the
    promoted host's IPv4 address only after the health check succeeds, then reads DNS back to
    verify the record set and values.
12. `enable-promoted`: enables `litestream.service` and `ferryx-relay.service`, so the promoted host
    serves again after a reboot. `dns standby --apply` does this too.

If promotion stops part way, what to do depends on the step it stopped at:

- before `fence-primary`: nothing was stopped. Fix the cause and rerun;
- `fence-primary` to `final-restore`: fix the cause and rerun, or put the old primary back into service
  with `resume-primary --apply`;
- `remove-marker` to `promoted-litestream-config`: the promoted relay has not started, so put the
  marker back (`sudo -u <user> touch <dataDir>/standby.readonly`), then rerun or resume as above;
- `start-replication` or later: do not rerun or resume. The host is the writer now. Fix the failing
  unit there, check `/healthz` for `"role":"primary"`, and finish with `dns standby --apply`.
  Until `enable-promoted` has run, the units do not start at boot. If the host was restarted after a stop
  at `update-dns` or `enable-promoted`, start them there first:
  `sudo systemctl restart litestream.service ferryx-relay.service`;
- `CLOUDFLARE_UNAVAILABLE` at any step: see "Cloudflare cannot be reached";
- the standby itself is lost, at any step after the fence: see "The standby is lost during a promotion".

The error message prints these commands with the hosts and the config path filled in.

`resume-primary` enables and starts the old primary's relay, replicator and sync timers, waits for
`"role":"primary"`, and puts the standby back to following it. It refuses with `STANDBY_PROMOTED` when
the standby has no marker, replicates, or answers as primary, or when the replica generation has moved
on; putting the marker back by hand does not hide that last one. After a resume, wait until
`backup-status` succeeds before promoting again: the promotion needs a replica that has caught up.

### The standby is lost during a promotion

The old primary is fenced and the standby is gone, so nothing serves. Power the standby off in the
provider console, confirm it is off, and run:

```bash
bun scripts/relay-failover.mjs resume-primary --confirm-standby-off --config ~/ferryx-relay-failover.json --apply
```

If the old primary was powered off for the promotion, start it first. The flag skips nothing on a standby
that answers SSH: it is asked as usual. For a standby that does not, the command

1. needs the same proof as `--confirm-power-off`: SSH cannot connect at all, and the relay port of
   `standby.ip` is silent from the old primary. Anything else is `STANDBY_NOT_PROVEN_OFF`;
2. requires that `publicHostname` still points at `primary.ip`. If it does not, the command refuses with
   `DNS_NOT_AT_PRIMARY` and the manual procedure below applies;
3. requires that the old primary was never demoted and uses the replica of this config;
4. raises the lease epoch by two, above the epoch the standby may have started;
5. records an unused replica generation in the config, two above the recorded one, and points the old
   primary at it. The standby may have used the generation in between;
6. starts the old primary and waits for `"role":"primary"`.

This works from every step between the fence and `update-dns`. Run it again if it stops part way. Then
wait until `backup-status` succeeds.

A standby that returns later starts neither its relay nor Litestream, because the promotion enables them
only after DNS moved. Make it a standby again with `demote standby --apply`; it discards what that host
wrote. If it is gone for good, put a new host into the config and run `deploy-standby --apply`.

### Cloudflare cannot be reached

`CLOUDFLARE_UNAVAILABLE` means that the Cloudflare API did not answer: no connection, no answer within
30 s, or an HTTP 5xx. Nothing is wrong with the command, so run it again once
<https://www.cloudflarestatus.com> shows the API working. An HTTP 4xx is not an outage; it names what to fix,
usually the token or the zone.

DNS keeps answering with the last address during an API outage. What to do in a long one depends on
where the command stopped:

- `promote-standby` before `fence-primary`: nothing was stopped. If the primary still serves, wait.
  If it is dead, the promotion waits for the API too, because a promoted host that DNS does not name
  serves nobody.
- `promote-standby` at `update-dns`: the promoted host is the writer and is already running. Keep it
  running, start its units again if it restarts (see above), and repeat `dns standby --apply` until it
  succeeds. If the Cloudflare dashboard works while the API does not, change the `A` record of
  `publicHostname` there to the address of the promoted host, TTL 60, DNS only, and run the
  command later: it also enables the units. Do not start the old primary meanwhile.
- `resume-primary --confirm-standby-off`: the command asks Cloudflare whether DNS still names the old
  primary, because the lost standby may hold writes if it does not. Retry it. When the outage is too long to
  wait for, and only if the promotion stopped **before** `update-dns`, nothing has changed DNS, and you can
  do by hand what the command does:

  1. Check that the standby is powered off and that two public resolvers still give the address of the
     old primary: `dig +short A relay.ferryx.dev @1.1.1.1` and `dig +short A relay.ferryx.dev @8.8.8.8`.
     With any other answer stop here and wait for the API.
  2. In a root `bash` on the old primary, set the variables of "The standby was lost after DNS moved",
     step 2, and run:

     ```bash
     systemctl stop ferryx-relay.service litestream.service
     sudo -u "$RELAY_USER" env FERRYX_ACCOUNT_DATA_DIR="$DATA_DIR" "$BINARY" bump-lease-epoch &&
       sudo -u "$RELAY_USER" env FERRYX_ACCOUNT_DATA_DIR="$DATA_DIR" "$BINARY" bump-lease-epoch &&
       sed -i "s#^        path: .*#        path: $REPLICA/gen-$((GENERATION + 2))#" /etc/litestream.yml &&
       systemctl enable --now litestream.service ferryx-relay.service ferryx-machine-keys-sync.timer ferryx-tls-stage-sync.timer
     ```
  3. Set `litestream.generation` in the failover config to `GENERATION + 2`, and check that
     `https://<publicHostname>/healthz` answers `"role":"primary"`.
  4. Keep the standby powered off until `demote standby --apply` can run.

  If the promotion stopped **at** `update-dns`, the request may have reached Cloudflare without an answer.
  Follow "The standby was lost after DNS moved" instead; its last step, `dns primary --apply`, waits for
  the API.

### The standby was lost after DNS moved

Clients were sent to the promoted standby, so it may hold writes that the old primary does not have.
`resume-primary` refuses. If the host can be started again, do that: it is the writer. Run
`dns standby --apply` if the promotion stopped at `enable-promoted`, after starting both units there
(`systemctl restart litestream.service ferryx-relay.service`).

If it is lost for good, move its replicated writes to the old primary.

> **The lost standby must stay powered off, or off the network, from step 1 until `demote standby --apply`
> has run on it.** It still holds the certificate of `publicHostname` and its units are enabled, so it
> comes back as a second writer and serves every client that still has its address. Whatever is
> written on it after step 1 is discarded by the demotion and cannot be recovered. If it can only be
> started on the network, block port 443 to it in the provider firewall first and leave SSH open.

1. Power the standby off, confirm it is off, and start the old primary if it was powered off.
2. In a root `bash` on the old primary, set these from the failover config. `GENERATION` is the recorded
   `litestream.generation`:

   ```bash
   DATA_DIR=/var/lib/ferryx/account-data   # primary.dataDir
   RELAY_USER=ferryx                       # primary.user
   BINARY=/usr/local/bin/ferryx-relay      # primary.binary
   REPLICA=account-store                   # litestream.path
   GENERATION=2
   ```

   Then run this in the same shell. It stops at the first error:

```bash
set -euo pipefail  # on the old primary
DB="$DATA_DIR/account-store.sqlite3"
systemctl disable --now ferryx-relay.service litestream.service
sed -i "s#^        path: .*#        path: $REPLICA/gen-$GENERATION#" /etc/litestream.yml
(set -a; . /etc/ferryx/litestream.env; litestream restore -config /etc/litestream.yml -o "$DATA_DIR/recovered.sqlite3" "$DB")
ASIDE="$(mktemp -d "$DATA_DIR/before-recovery.XXXXXX")"
for file in "$DB" "$DB-wal" "$DB-shm" "$DATA_DIR/.account-store.sqlite3-litestream"; do
  if [ -e "$file" ]; then mv "$file" "$ASIDE/"; fi
done
mv "$DATA_DIR/recovered.sqlite3" "$DB"
chown "$RELAY_USER:$RELAY_USER" "$DB"
chmod 600 "$DB"
sudo -u "$RELAY_USER" env FERRYX_ACCOUNT_DATA_DIR="$DATA_DIR" "$BINARY" bump-lease-epoch
sed -i "s#^        path: .*#        path: $REPLICA/gen-$((GENERATION + 1))#" /etc/litestream.yml
systemctl enable --now litestream.service ferryx-relay.service ferryx-machine-keys-sync.timer ferryx-tls-stage-sync.timer
```

3. Set `litestream.generation` in the failover config to `GENERATION + 1`, then run
   `dns primary --apply`. It refuses unless the old primary serves and uses that generation.
4. When `backup-status` succeeds, demote or replace the lost standby as above. If it returns by itself,
   take it off the network and run `demote standby --apply` at once: until then it accepts writes that are
   discarded.

If the restore finds no replica, the standby never replicated and its writes exist only on its own disk.
The old database is still in place. To give those writes up, run the last three commands, with
`bump-lease-epoch` twice, and go on with step 3.

`dns` and `demote` are guarded the same way: `dns` refuses a target that is not the live primary, and
`demote` refuses unless the *other* host is, because the demoted host's database is replaced by the
replica. Live means no marker, `"role":"primary"`, and a Litestream config with the current generation,
so an old primary that boots again does not count.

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

When the old primary comes back, it still has its units enabled if it was powered off rather than
fenced, so run `demote primary --apply` at once. It stops replication, adds `standby.readonly` and
`standby.conf`, points `/etc/litestream.yml` at the current replica generation, and restarts the
host as a warm standby. Writes the old primary accepted after the promotion are discarded.

Then swap the `primary` and `standby` objects in the failover config and run
`deploy-standby --apply`. The config now names the hosts by the roles they have, the new primary
stages its TLS cache and machine keys on the new standby, and `backup-status` checks the new
primary. To fail back later, run `promote-standby --apply` with that swapped config. Without the swap,
`promote-standby` refuses, because its target is already the primary.

Never remove a marker by hand while the other host is writable, and never start a promoted relay
before `bump-lease-epoch` succeeded.

## Data nodes, the admin token and older binaries

[relay-scaling.md](relay-scaling.md) covers the data nodes next to these two hosts. For a failover:

- The nodes and the machine routes are in the account database, so they move with it. Nodes connect to
  `publicHostname` and follow DNS; nothing is changed on them. `bump-lease-epoch` also reissues every route,
  so that a daemon never prefers a route from before the promotion. DNS can lead a node to the old host for
  a while, so the promoted relay waits 150 s for the first heartbeat of each node, instead of the usual 45 s,
  before it calls the node `down` and takes its machines back to `node-0`. The same holds after every start
  of control.
- The admin token of `ferryx-relay node` and `route` is `<dataDir>/relay-admin-token` and is not
  replicated. A promoted host creates its own at its first start. To rotate it, replace the file and
  restart the relay; relay-scaling.md, "Rotate the admin token", has the commands.
- Starting a newer relay may upgrade the account database, and migrations only go forward. A relay
  binary older than the one that last opened the database may refuse it and not start, on the primary
  as well as on a standby that already received the replica. Upgrade the standby first. A rollback
  needs the old binary **and** a database from before the upgrade; relay-scaling.md, "Roll back the
  relay binary", has the commands.

## Status page

`status-page/worker.js` is a Cloudflare Worker on `status.ferryx.dev`. A cron trigger probes
`/healthz` on every configured host each minute and stores per-host daily counts in D1; the page shows
current state, role and 90-day uptime per host, and `/api/status` returns the same data as JSON.

The hosts come from two variables in `status-page/wrangler.jsonc`, both JSON in a string:

- `HOSTS`, `[{"name","url"}]`: `relay.ferryx.dev` and the direct names of the primary and the standby.
  At least one is required.
- `NODES`, `[{"nodeId","origin"}]`: the data nodes, as `ferryx-relay node list` prints them. `[]` when
  there are none.

A host listed twice, an unreadable list and the retired `relay.checka.cc` are refused. The checks are
stored by name, so a renamed host starts a new history. Deploy after each change (owner action):

```bash
bunx wrangler d1 create ferryx-status          # put the id into status-page/wrangler.jsonc
bunx wrangler deploy -c status-page/wrangler.jsonc
```

`bun test status-page/` covers the probe, the aggregation and the rendered page.
