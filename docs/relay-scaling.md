# Hosted relay: data nodes

One control relay, `relay.ferryx.dev`, holds the accounts and serves every machine by default. Data
nodes next to it carry the tunnels of the machines an operator assigns to them. This page adds,
drains, revokes and rolls back a node. Replacing the control host itself is in
[relay-failover.md](relay-failover.md).

Nodes are for the hosted service only. A self-hosted relay stays one process and needs nothing from
this page.

`scripts/relay-scaling-drill.sh` runs the commands below, taken from this file, on disposable
processes. Each block starts with a comment that says where it runs; the drill finds it by that line,
so change both together.

## How it works

- **Control** is the relay with the account database. It is also the node `node-0`: a machine without a
  route is on `node-0`. It is the only process that writes the database.
- **A node** (`FERRYX_RELAY_ROLE=node`) serves tunnels only. It has no accounts and no database,
  and asks control over HTTPS with its own token. Its address is
  `https://<node-id>.relay.ferryx.dev`.
- **A route** sends one machine to one node. Every change gives it a higher route epoch, and daemons and
  clients follow the highest one. A daemon opens the new path before it leaves the old one, so new
  sessions work throughout; a session that is open stays on the old node until it ends.
- Only an operator sends machines to a node. Control does one thing by itself: a node without a
  heartbeat for 45 s becomes `down` and its machines go back to `node-0`. After control itself started, a
  node has 150 s for its first heartbeat. When the node returns it is `active` again, or still `draining`
  if you had ordered that, without its machines.
- When control is down, nodes keep live sessions and accept known clients for 10 minutes. After that,
  new connections are refused until control returns.

| State | Takes new machines | Meaning |
|---|---|---|
| `active` | yes | Normal |
| `draining` | no | Gives its machines to the drain target, open sessions continue |
| `down` | no | Silent for 45 s, or revoked (`"revoked": true`) |

## Before you start

You need a Linux host with a public IPv4 address, `ferryx-relay` built from the same revision as the one
on control ([release runbook](releases/LOCAL_RELEASE_RUNBOOK.md), "Production relay build"), and SSH to
both hosts. A new server, a DNS change and a restart in production each need the owner's approval.

Control and nodes need synchronised clocks: `timedatectl` must show `System clock synchronized: yes` on each.
When a node's clock is more than 120 s off control's, the node ignores the client addresses that control
sends along. Clients that control forwards then share the limits of control's address, and the node logs
`ignored a forwarded address that control did not sign`.

Set these in a `bash` on each host you use, with the values of your installation:

```bash
# every host: settings
CONTROL_ORIGIN=https://relay.ferryx.dev
DATA_DIR=/var/lib/ferryx/account-data   # FERRYX_ACCOUNT_DATA_DIR of control
RELAY_USER=ferryx                       # the user control runs as
BINARY=/usr/local/bin/ferryx-relay      # the binary control runs
NODE=node-1                             # the node to work on: lowercase letters, digits and "-"
NODE_HOST=node-1.relay.ferryx.dev
NODE_ORIGIN=https://node-1.relay.ferryx.dev
```

`systemctl show ferryx-relay.service -p User -p ExecStart -p Environment` on control shows the first ones. If
that shows no `RUST_LOG`, add `RUST_LOG=info` to `/etc/ferryx/relay.env` before the next restart, so that
`journalctl -u ferryx-relay` has what control does with the nodes.
On control, also define the command that administers the running relay:

```bash
# control: the admin command
relay() {
  sudo -u "$RELAY_USER" env FERRYX_RELAY_CONTROL_ORIGIN="$CONTROL_ORIGIN" \
    FERRYX_RELAY_ADMIN_TOKEN_FILE="$DATA_DIR/relay-admin-token" "$BINARY" "$@"
}
```

It talks to the running process and prints JSON. A refusal prints `ferryx-relay: <CODE>: <message>` and
exits 1; "Error codes" below explains them. Control creates the admin token file at its first start.
If control runs with `FERRYX_RELAY_ADMIN_TOKEN_FILE` or `FERRYX_RELAY_ADMIN_TOKEN`, that token counts and
the file in the data directory does not.

## Upgrade the relay

Upgrade control first, then the nodes. The first start of a newer relay may upgrade the
account database, and **there is no way back without a copy of the database**: a binary older than the
one that last opened the database may refuse it and not start. So copy both first. With a warm standby, upgrade the standby
before control ([relay-failover.md](relay-failover.md)).

With the new binary at `./ferryx-relay`:

```bash
# control: keep a copy and install the new binary
sudo systemctl stop ferryx-relay.service
sudo -u "$RELAY_USER" sqlite3 "$DATA_DIR/account-store.sqlite3" ".backup '$DATA_DIR/before-upgrade.sqlite3'"
sudo chmod 600 "$DATA_DIR/before-upgrade.sqlite3"
sudo cp -p "$BINARY" "$BINARY.before-upgrade"
sudo install -m 755 ./ferryx-relay "$BINARY"
sudo systemctl start ferryx-relay.service
```

This interrupts the machines on `node-0` for as long as the relay is stopped; they reconnect by themselves.
Go on when `curl -fsS "$CONTROL_ORIGIN/healthz"` answers `"role":"primary"`. If a command fails, start the
old relay again with `sudo systemctl start ferryx-relay.service` before you look for the cause.

To upgrade a node, drain it, install the binary on it and restart its unit, then activate it and assign the
machines again.

## Add a node

1. Create a DNS-only `A` record (no proxy, no `AAAA`) for `$NODE_HOST` with the node's address, and open
   port 443 on the node to the internet. The node gets its own certificate over that port. It needs
   outgoing HTTPS to control and nothing else.

2. Register the node. This prints its token once, into a file that only you can read; control stores
   only a hash of it.

   ```bash
   # control: register the node
   (
     set -euo pipefail
     umask 077
     public_key="$(curl -fsS "$CONTROL_ORIGIN/api/account/v1/public-key" | sed 's/.*"publicKey": *"\([^"]*\)".*/\1/')"
     relay node add "$NODE" "$NODE_ORIGIN" > "$NODE.json"
     sed -n 's/.*"token": *"\([^"]*\)".*/\1/p' "$NODE.json" > "$NODE.token"
     rm "$NODE.json"
     cat > "$NODE.env" <<EOF
   FERRYX_RELAY_ROLE=node
   FERRYX_RELAY_NODE_ID=$NODE
   FERRYX_RELAY_NODE_TOKEN_FILE=/etc/ferryx/relay-node.token
   FERRYX_RELAY_CONTROL_ORIGIN=$CONTROL_ORIGIN
   FERRYX_RELAY_AUDIENCE=$NODE_HOST
   FERRYX_RELAY_ACCOUNT_PUBLIC_KEY=$public_key
   EOF
   )
   ```

3. Copy `$NODE.token`, `$NODE.env` and the binary to the node, into one directory, for example with
   `scp -p "$NODE.token" "$NODE.env" "$BINARY" <node>:`. Then delete the two files on control. The token
   must not go into a chat, a ticket or a log.

4. In that directory on the node, install and start it. The unit runs on port 443 without root:

   ```bash
   # node: install and start
   id ferryx > /dev/null 2>&1 || sudo useradd --system --home-dir /var/lib/ferryx --shell /usr/sbin/nologin ferryx
   sudo install -d -o ferryx -g ferryx -m 700 /var/lib/ferryx
   sudo install -d -m 755 /etc/ferryx
   sudo install -o ferryx -g ferryx -m 600 "$NODE.token" /etc/ferryx/relay-node.token
   sudo install -m 644 "$NODE.env" /etc/ferryx/relay-node.env
   sudo install -m 755 ferryx-relay /usr/local/bin/ferryx-relay
   sudo tee /etc/systemd/system/ferryx-relay-node.service > /dev/null <<EOF
   [Unit]
   Description=Ferryx relay data node
   After=network-online.target
   Wants=network-online.target

   [Service]
   Type=simple
   User=ferryx
   WorkingDirectory=/
   Environment=HOME=/var/lib/ferryx
   Environment=RUST_LOG=info
   Environment=FERRYX_RELAY_TLS_CACHE_DIR=/var/lib/ferryx/relay-tls
   EnvironmentFile=/etc/ferryx/relay-node.env
   AmbientCapabilities=CAP_NET_BIND_SERVICE
   ExecStart=/usr/local/bin/ferryx-relay --port 443 --tls-domain $NODE_HOST
   Restart=always
   RestartSec=3s
   LimitNOFILE=65535

   [Install]
   WantedBy=multi-user.target
   EOF
   sudo systemctl daemon-reload
   sudo systemctl enable --now ferryx-relay-node.service
   rm "$NODE.token" "$NODE.env"
   ```

5. From any other computer, the node must answer with `"role":"node"` and a valid certificate:

   ```bash
   # anywhere: ask the node
   curl -fsS "$NODE_ORIGIN/healthz"
   ```

   If it does not, `journalctl -u ferryx-relay-node` on the node names the missing or wrong setting.

6. Within 10 s the node appears with a small `heartbeatAgeSecs` in the list. It serves nobody until a
   machine is assigned to it.

   ```bash
   # control: list the nodes
   relay node list
   ```

7. Add the node to `NODES` in `status-page/wrangler.jsonc` and deploy the status page
   ([relay-failover.md](relay-failover.md), "Status page").

## Assign machines

`ferryx-cli account machines --json` shows the machines of an account, each with its `machineId`. Set `MACHINE` to one of them:

```bash
# control: move one machine to the node
relay route assign "$MACHINE" "$NODE"
relay route show "$MACHINE"
```

The machine has to be online and new enough (`MACHINE_OFFLINE`, `HOME_RELAY_UNSUPPORTED` otherwise). It
opens a channel to the node within about 10 s, then new sessions go there. Start with a few machines and
watch them before you move more. `relay route list` shows every route, and
`relay route assign "$MACHINE" node-0` takes a machine back.

## Watch the nodes

`relay node list` shows for each node, `node-0` first:

| Field | Meaning |
|---|---|
| `state`, `revoked` | See the table above |
| `heartbeatAgeSecs` | Seconds since the last heartbeat; normally at most 10, `down` at 45 |
| `assignedMachines` | Machines with a route to the node, online or not. Not shown for `node-0` |
| `machines` | Machines connected to the node now |
| `sessions` | Open sessions on the node, as of its last heartbeat |
| `drain`, `drainingSecs`, `drainOverdue` | A drain: its target and start, how long it runs, and whether something remains after 10 minutes |

`machines` and `sessions` are `null` for a node that control does not hear, because the numbers are unknown
then. The same data is available for Prometheus. The request needs the admin token; the command passes it
on standard input, so it does not show up in the process list:

```bash
# control: read the metrics
sudo sed 's/^/authorization: Bearer /' "$DATA_DIR/relay-admin-token" |
  curl -fsS -H @- "$CONTROL_ORIGIN/internal/admin/v1/metrics"
```

| Metric | Labels |
|---|---|
| `ferryx_relay_node_state` | `node`, `state`; 1 for the current state, 0 for the others |
| `ferryx_relay_node_heartbeat_age_seconds`, `_assigned_machines`, `_machines`, `_sessions`, `_draining_seconds`, `_drain_overdue` | `node` |

Node ids are the only names in the list and the metrics. Neither has account emails, tokens or machine
names. A revoked node has no metrics, and a node that is not heard has no `_machines` and `_sessions`
samples. In Prometheus, set `authorization: {credentials_file: ...}` for the scrape. Useful alerts are
`ferryx_relay_node_state{state="down"} == 1`, `ferryx_relay_node_heartbeat_age_seconds > 30` and
`ferryx_relay_node_drain_overdue == 1`. Nothing sends an alert by itself.

## Drain a node

Drain a node before you stop, upgrade or remove it. Set `TARGET` to the node that takes the machines.
Leave it unset and they go to `node-0`.

```bash
# control: drain the node
relay node drain "$NODE" ${TARGET:+"$TARGET"}
```

From then on the node takes no new machine. Control moves its machines one after the other, those that are
offline too. A new session for a moved machine is refused on the old node with
`HOME_RELAY_MOVED`, which also names the new one, and the client goes there. Sessions that are open
continue on the old node. If the target is drained, goes `down` or is revoked meanwhile, the remaining
machines go to `node-0`.

Repeat `relay node list`:

- `assignedMachines` is above 0: **do not stop the node.** These machines have no new route yet. Stopping
  the node now cuts them off as if it had failed, and they end up on `node-0` instead of the target. The
  number falls to 0 by itself; how long that takes depends on how many machines there are.
- `assignedMachines` is 0, but `machines` or `sessions` is not: every machine has its new route. What is left
  are sessions that were open before.
- All three are 0: the node is empty. Stop it.

When something remains after 10 minutes, `drainOverdue` becomes `true` and control logs
`relay node is still draining` once, with the ids of the machines that are still connected. That is a report
and not a deadline: the drain goes on, and the rules above stay the same.

**The drain never closes a session and never stops the node.** A session that never ends, for example
an open terminal, stays there until it reaches its own limit: 1 hour, or 24 hours for remote desktop. It can
take that long until the node is empty. Once `assignedMachines` is 0, you decide whether to wait for the
sessions or to stop the node now. Stopping it cuts what is left; those clients reconnect through the new node.
Ordering the drain again starts the 10 minutes again, and can name another target.

```bash
# node: stop the process
sudo systemctl disable --now ferryx-relay-node.service
```

After 45 s the node is `down`. To use it again, start it:

```bash
# node: start the process
sudo systemctl enable --now ferryx-relay-node.service
```

The drain is still in force, however long the node was stopped: with its first heartbeat the node is
`draining` again and takes no machines. Activate it to end the drain. The same command cancels a drain
while the node is still running. Machines that have moved stay where they are:

```bash
# control: cancel the drain
relay node activate "$NODE"
```

## Revoke a node

Revoking makes a node's token worthless, for good. Do it when a node is gone or when its token may have
leaked. If the node is healthy, drain and stop it first; otherwise its machines move to `node-0` at once.

```bash
# control: revoke the node
relay node revoke "$NODE"
```

Then remove it from the host. Do not leave a revoked node running, because sessions that are open on it
only end with the process:

```bash
# node: remove the relay
sudo systemctl disable --now ferryx-relay-node.service
sudo rm -f /etc/systemd/system/ferryx-relay-node.service /etc/ferryx/relay-node.env /etc/ferryx/relay-node.token
sudo systemctl daemon-reload
```

Delete the DNS record, take the node out of `NODES` of the status page and deploy that. A revoked id stays
in the list and cannot be registered again (`NODE_REVOKED`). To replace a leaked token, add a node
with a new id, drain to it, and revoke the old one. The host can be the same after the old relay is
removed from it.

## Roll back

From the smallest step to the largest:

1. **One machine:** `relay route assign "$MACHINE" node-0`.
2. **One node:** drain it without a target. All its machines go back to `node-0`.

   ```bash
   # control: drain the node to node-0
   relay node drain "$NODE"
   ```

3. **All nodes:** switch home routing off on control. Control then gives every machine a new route to
   `node-0`, tells the daemons, and sends machines nowhere else. The restart interrupts the machines that are
   on `node-0` for a few seconds.

   ```bash
   # control: switch home routing off
   sudo mkdir -p /etc/systemd/system/ferryx-relay.service.d
   printf '[Service]\nEnvironment=FERRYX_RELAY_HOME_ROUTING=0\n' |
     sudo tee /etc/systemd/system/ferryx-relay.service.d/home-routing.conf > /dev/null
   sudo systemctl daemon-reload
   sudo systemctl restart ferryx-relay.service
   ```

   Keep the nodes running until `relay node list` shows 0 for `assignedMachines` and `machines` on each. To
   switch it on again, remove the file and restart. Machines have to be assigned again:

   ```bash
   # control: switch home routing on again
   sudo rm /etc/systemd/system/ferryx-relay.service.d/home-routing.conf
   sudo systemctl daemon-reload
   sudo systemctl restart ferryx-relay.service
   ```

### Roll back the relay binary

A binary older than the one that last opened the database may not start on it:
`ACCOUNT_STORE_SCHEMA_TOO_NEW: the account store has schema version <N>, newer than the <M> this binary knows; run a newer relay`.
So always put both back together. Going back needs the old binary **and** the database from before the upgrade. **Everything written since is lost**: new
accounts, enrolled machines, sign-ins, billing changes and every node and route. So prefer the steps above, and
use this one only when the new binary itself is broken.

1. Switch home routing off as above and wait until the nodes are empty, if the new binary still runs. Then
   stop the node processes.
2. Put both back:

   ```bash
   # control: put the old binary and database back
   (
     set -euo pipefail
     sudo test -f "$DATA_DIR/before-upgrade.sqlite3"
     sudo test -x "$BINARY.before-upgrade"
     sudo systemctl stop ferryx-relay.service litestream.service
     ASIDE="$(sudo -u "$RELAY_USER" mktemp -d "$DATA_DIR/after-upgrade.XXXXXX")"
     for file in account-store.sqlite3 account-store.sqlite3-wal account-store.sqlite3-shm .account-store.sqlite3-litestream; do
       if sudo test -e "$DATA_DIR/$file"; then sudo mv "$DATA_DIR/$file" "$ASIDE/"; fi
     done
     sudo cp -p "$DATA_DIR/before-upgrade.sqlite3" "$DATA_DIR/account-store.sqlite3"
     sudo install -m 755 "$BINARY.before-upgrade" "$BINARY"
     sudo -u "$RELAY_USER" env FERRYX_ACCOUNT_DATA_DIR="$DATA_DIR" "$BINARY" bump-lease-epoch
     sudo systemctl start litestream.service ferryx-relay.service
   )
   ```

   `bump-lease-epoch` keeps supervisor leases and routes from after the upgrade from winning over new
   ones. If a standby was promoted since the upgrade, run it once more for each promotion before the
   relay starts. Without Litestream on the host, leave `litestream.service` out.
3. The database from after the upgrade is in `after-upgrade.*`. Keep it until you are sure that nobody
   needs a write from it.

Without the copy, restore one with Litestream from a time before the upgrade
(`litestream restore -timestamp <RFC 3339> -o "$DATA_DIR/before-upgrade.sqlite3" "$DATA_DIR/account-store.sqlite3"`, 7
days are kept), give it to `$RELAY_USER`, and go on with step 2.

## Rotate the admin token

Rotate it when it may have leaked, or when someone who knew it leaves. The relay reads it once at its
start, so replace the file and restart:

```bash
# control: rotate the admin token
sudo -u "$RELAY_USER" sh -c 'umask 077; head -c 32 /dev/urandom | od -An -v -tx1 | tr -d " \n" > "$1.new" && mv "$1.new" "$1"' sh "$DATA_DIR/relay-admin-token"
sudo systemctl restart ferryx-relay.service
```

Until the restart the old token still works and the new one does not. Give the new one to
Prometheus. The restart interrupts the machines on `node-0` for a few seconds and does not touch the
nodes. A promoted standby has its own token.

## When to add a node

Look at control and at each node when they are busiest, and compare their CPU, memory, sockets and bandwidth
with the measured safe values of one relay. These are in [relay-performance.md, "Data nodes and the threshold
for adding one"](relay-performance.md#data-nodes-and-the-threshold-for-adding-one), together with the CPU and
the size of the relay they hold for. While that block has no numbers there is no threshold; measure first.

- **Add a node as soon as one relay reaches 60% of any one safe value.**
- `node-0` takes over the machines of a node that fails. So its own load plus that of the largest other node
  must stay within the safe values. If it does not, move machines from `node-0` or from that node to another.
- Drain a node when the others stay within both rules without it.

Machines on nodes take their traffic off control completely, except for clients that do not know nodes yet:
their traffic passes control on its way to the node.

## Error codes

| Code | Cause | What to do |
|---|---|---|
| `UNAUTHORIZED` | Wrong admin token, or a rotated file without a restart | Check `$DATA_DIR/relay-admin-token`, restart |
| `ADMIN_TOKEN_MISSING` | The command found no admin token: the file cannot be read or is empty | Check `DATA_DIR` and `RELAY_USER`, and that control has started once |
| `CONTROL_UNREACHABLE` | Control did not answer the command | Check `CONTROL_ORIGIN` and that control runs. The change may have been made, so look at `relay node list` before you repeat it |
| `INVALID_NODE_ID`, `INVALID_NODE_ORIGIN`, `INVALID_MACHINE_ID` | Not a valid id; not an `https` origin of its own; a drain to the node itself | Correct the argument |
| `NODE_ALREADY_EXISTS`, `NODE_ORIGIN_IN_USE` | A node with this id, or with this origin, is registered | Use another id or origin |
| `NODE_UNKNOWN` | No such node | `relay node list` |
| `NODE_REVOKED` | The node was revoked for good; its id cannot be added again either | Use a new id |
| `NODE_DRAINING`, `NODE_DOWN` | The node takes no machines now | Activate a node that is `draining`, start one that is `down`, or use another |
| `MACHINE_OFFLINE` | The machine has no channel to control | Retry when it is online |
| `HOME_RELAY_UNSUPPORTED` | Home routing is switched off on control, or the machine's Ferryx is too old for nodes | Switch home routing on again ("Roll back"), or update the machine; until then it stays on `node-0` |
| `ACCOUNT_STORE_READ_ONLY` | This control relay is a warm standby | Use the primary |
| `ACCOUNT_STORE_SCHEMA_TOO_NEW` | The binary is older than the database | "Roll back the relay binary" |
| `HOME_RELAY_MOVED` | A client or daemon came to the wrong node | None; it follows the new route |
| `NODE_UNAUTHORIZED` (node log) | The token is wrong or revoked | Install the right token, or add a new node |
