# Relay performance: streamed responses, ws-bridge splice and direct paths

> Status: relays built from `b638e0fbc` on refuse every plaintext `/host/<machine>` route with
> `426 E2E_REQUIRED`. Item 2's relay side is removed there, and item 3 only serves the relay's own
> device-token check. The production relay (`6c6ff556a`) is older and still has both; see
> [Production state](#production-state). Measured numbers are quoted only from the raw evidence
> named next to them.

Three independent changes cut the cost of traffic that goes through the relay, or move it off
the relay:

| Item | What changes | Where it runs | Wire change |
|---|---|---|---|
| 3 | Proxied host HTTP responses stream through the relay instead of being held whole | relay | none |
| 2 | Browser bridge WebSockets are spliced frame by frame instead of being re-encoded twice | daemon, for relays older than `b638e0fbc` | capabilities `wsBridgeV1`, `wsBridgeV2` |
| 1 | Desktop QUIC offer v2 (LAN, NAT and IPv6 candidates); WebRTC direct path for web and mobile webview | daemon, desktop client, web bundle | capabilities `directOfferV2`, `directWebRtcV1` |

Item 1 is described in [direct-peer.md](direct-peer.md). This page covers items 2 and 3,
plus the compatibility matrix, deploy order, rollback and kill switches of all three.

## Item 3: streamed proxied HTTP responses

Code: `src-tauri/src/remote/relay_server.rs` (`http_round_trip`, `StreamingResponse`,
`pump_streamed_body`, `streamed_body`, `filter_response_head`).

The relay used to hold a host's whole HTTP response before it answered. Now it answers as soon as
the final (non-1xx) status line and headers are complete, and passes the body on as it arrives.

A relay built from `b638e0fbc` on forwards no client requests this way: clients reach a host inside
an end-to-end session that the relay only splices. The one request it still sends itself is the
device-token check, `GET /api/v1/devices` (`proxy_http`).

### What streams and what stays buffered

A response streams when all of these hold:

- `FERRYX_RELAY_STREAM_HTTP` is not `0` on the relay (read per request, `stream_http_enabled`).
- The body is still arriving when the head is complete. A response that arrived whole with its
  head is returned buffered.
- The body is framed by `Content-Length` above `STREAM_MIN_BODY` (64 KiB), by chunked transfer
  encoding, or by the end of the connection. A declared length of at most 64 KiB is read whole,
  so its channel goes back to the pool at once. This also keeps callers that read only the
  status (device-token validation) from holding a pooled channel.
- The response has a body. Bodiless statuses take the buffered path.

Everything that does not stream behaves exactly as before.

### Guarantees kept from the buffered path

- **Unanswered requests**: the decision that a pooled channel is dead (no response byte within
  `POOLED_FIRST_RESPONSE_TIMEOUT`, 5 s) and the replay on a fresh channel happen before the head is
  returned, as before.
- **Header filtering**: `filter_response_head` applies the same filtering to streamed and
  buffered responses (hop-by-hop headers, `no-store`, CSP, `nosniff`, removal of
  `set-cookie`/`clear-site-data`/`service-worker-allowed`, `text/html` served as `text/plain`).
- **Cap**: a declared `Content-Length` above `MAX_HTTP_SIZE` (8 MiB) is refused with `502` before
  any byte is sent. A streamed body whose wire bytes pass the cap is aborted.
- **Framing**: with a known length the relay forwards `Content-Length`; a chunked or
  close-delimited body reaches the client as a chunked (HTTP/1.1) or data (HTTP/2) stream. The
  client-visible bytes are the same as the buffered body.

### Body-phase bounds

- Each read from the host waits at most `TRANSFER_TIMEOUT` (30 s).
- `STREAMED_BODY_DEADLINE` (10 min) bounds the whole body.
- The body is pumped by a task into a queue of `STREAM_QUEUE_CHUNKS` (8) pieces of at most
  `STREAM_CHUNK_MAX` (64 KiB). A client that leaves the queue full for `TRANSFER_TIMEOUT` ends
  the body, so a slow client cannot pin the host channel.
- The pump watches the session's suspension reason, so a suspended account's streaming body
  ends like any other relay session.
- The data channel returns to the pool only after a clean framing end of a reusable response.
  An error, an early client drop, the cap, the deadline or a suspension drops the channel.

### Failure after the head

Once the head has been sent, the status cannot change. A failure in the body phase ends the
body with an error (the client's HTTP stack sees an aborted response, never a short body that
looks complete) and logs a warning with `stage="upstream_body_transfer"` and a reason such as
`the host closed the channel mid-body`. Before this change the same failure was a `502`.
Clients treat an aborted body as a transport failure: the paired-host machine client
(`src-tauri/src/paired_host/client.rs`, "response body read failed") and the mobile app's
`remoteFetch` (`ui/src/remote/relayE2E.ts`).

## Item 2: ws-bridge frame splice for browser bridges

Code: `src-tauri/src/remote/protocol.rs` (constants and frames) and
`src-tauri/src/remote/relay_client.rs` (daemon side).

Browser bridge WebSockets (events, browser screencast, DAG stream and terminal) that a plaintext
client opened through the relay used to run through two WebSocket codecs. With ws-bridge the
daemon opens the gateway WebSocket itself and the relay forwards whole frames between the two
sockets.

The relay side was removed together with the plaintext routes in `b638e0fbc`. A relay built from
that commit or later has no browser bridge at all, never sends `"ws_bridge": true` and ignores
`FERRYX_RELAY_WS_SPLICE`. Older relays may still be running, so the daemon keeps its half:

- The daemon adds the request header `x-ferryx-daemon-capabilities: wsBridgeV1, wsBridgeV2`
  (`DAEMON_CAPABILITIES_HEADER`, `DAEMON_WS_BRIDGE_CAPABILITIES`) to its control upgrade, unless
  `FERRYX_RELAY_WS_BRIDGE=0` is set in its environment. It is read at every control connect.
  `wsBridgeV2` (`DAEMON_WS_BRIDGE_BATCHED_CAPABILITY`) says the bridge batches its writes
  (`bd74c2674`); the released daemon v2026.1216.1 sends `wsBridgeV1` alone and flushes every
  message.
- An older relay that splices marks the session notice with `"ws_bridge": true`. Relays before
  `a45c8d841` do so for `wsBridgeV1`, later ones only for `wsBridgeV2`. Without the mark the
  session stays on the duplex byte stream.

### Wire frames on the data half

| Step | Sender | Frame |
|---|---|---|
| Open | relay | Text `{"v":1,"target":"/api/v1/...","authorization":"Bearer <device token>"}` (`WsBridgeOpen`) |
| Answer | daemon | Text `{"v":1,"ready":true}`, or `{"v":1,"ready":false,"status":<http status>}` (`WsBridgeReady`) |
| Data | both | Text, Binary, Ping, Pong and Close (with code and reason) forwarded 1:1 |

- The daemon accepts only targets in the four bridge route families, with a query only on the
  terminal and DAG routes (`ws_bridge_target_allowed`). Anything else is answered
  `ready:false, status:403`. A malformed open is `400`, a gateway it cannot reach `502`, and an
  open that does not finish within `DATA_HANDSHAKE_TIMEOUT` (45 s) is `504`. A gateway refusal
  passes its own status through (for example `401`).
- The daemon opens `ws://<loopback gateway><target>` with the given `Authorization` header, with
  Nagle's algorithm off (`set_nodelay`). The gateway keeps enforcing its own per-route message
  limits.
- The daemon batches its writes (`forward_ws_messages`): messages are queued and flushed only
  when the next one is not already waiting, with at most 32 unflushed messages. Nothing waits on
  a timer, so latency is unchanged; a burst of 1 KiB terminal frames costs one socket write
  instead of one per frame.

## Paired-host connections that survive a drop

Code: `crates/ferryx-remote-core/src/resume_pipe.rs`, `crates/ferryx-remote-core/src/relay_mux.rs`,
`crates/ferryx-paired-host/src/resume_link.rs`, `crates/ferryx-paired-host/src/relay_mux.rs`.

A desktop or CLI client carries all requests to a paired host as channels of one multiplexed
connection. With `FXMUX2` that multiplexer runs on a byte stream that outlives its connection:

- **Negotiation.** The client's first frame asks for `FXMUX2`. A host that predates it refuses, and
  the client uses `FXMUX1` with that host for 10 minutes before asking again. The relay only sees
  ciphertext and needs no change.
- **Drop.** Each side keeps up to 4 MiB of unacknowledged bytes. After a close, a relay restart or
  a network change the client dials again, both ends exchange positions, and only the missing
  bytes are sent. Terminals, exec streams and requests in flight continue; nothing is lost or
  repeated.
- **Limits.** The client gives up after 25 s without a connection and the host frees a detached
  stream after 45 s. A host keeps at most 64 detached or attached streams, 32 per device. After a
  host restart the stream is unknown and its channels end as before.
- **Silent path.** A connection with open channels is pinged after 2 s of silence. When nothing at
  all arrives for 3 s after something was sent, the client dials a replacement next to the current
  connection.
- **Admission.** Every reattach is a new relay session with the usual suspension, licensing and
  revocation checks.

Transfers (`exec`, file contents, socket forwards) use a second connection of the same kind, so
they do not queue in front of typing. It is opened on first use and closed after 60 s without a
channel.

## Compatibility matrix

Mixed versions are the normal state. Every new path switches on only when both sides advertise
it.

| Item | Relay | Daemon / host | Client | Behaviour |
|---|---|---|---|---|
| 3 | old | any | any | Buffered |
| 3 | new | any | any | Streamed, except the cases listed under item 3. From `b638e0fbc` on only the device-token check |
| 3 | new, `FERRYX_RELAY_STREAM_HTTP=0` | any | any | Buffered |
| 2 | `b638e0fbc` or later | any | any | No browser bridge: plaintext routes answer `426 E2E_REQUIRED` |
| 2 | older, with the `wsBridgeV2` fence (`a45c8d841`) | `wsBridgeV2` | any | Frame splice, unless `FERRYX_RELAY_WS_SPLICE=0` |
| 2 | older, with the `wsBridgeV2` fence (`a45c8d841`) | `wsBridgeV1` only (v2026.1216.1, unbatched) or older | any | Duplex bridge |
| 2 | older, `wsBridgeV1` only | sends `wsBridgeV1` | any | Frame splice, also to an unbatched daemon, unless `FERRYX_RELAY_WS_SPLICE=0` (the production setting) |
| 2 | older, any | `FERRYX_RELAY_WS_BRIDGE=0` or older | any | No capability: duplex bridge |
| `FXMUX2` | any | old | new | Refused once: `FXMUX1`, a drop ends its channels as before |
| `FXMUX2` | any | new | old | `FXMUX1` as before |
| `FXMUX2` | any | new | new | Channels survive a drop |
| 1 QUIC | any | old host | new desktop client | No `directOfferV2`: v1 offer as before |
| 1 QUIC | any | new host | old desktop client | v1 offer accepted as before |
| 1 QUIC | any | new host, `FERRYX_DIRECT_OFFER_V2=0` | new | v1 only: capability absent, a v2 offer is refused with `404` |
| 1 QUIC | any | new | new, `FERRYX_DIRECT_OFFER_V2=0` | The client sends v1 |
| 1 QUIC | any | new | new | v2 multi-candidate offer |
| 1 WebRTC | any | old host | new web bundle | No `directWebRtcV1`: relay only, the offer route is never requested |
| 1 WebRTC | any | new host | old web bundle | The old bundle ignores the unknown capability fields and attaches over the relay |
| 1 WebRTC | any | new host, `FERRYX_DIRECT_WEBRTC=0` | new | Capability absent, the offer refused with `404` |
| 1 WebRTC | any | new | new | Direct DataChannel with relay fallback |
| 1 WebRTC | any | new | new, `ferryx.remote.directPath` = `0` | Relay only |

## Kill switches and settings

All switches are read at use time; none needs a rebuild. Any other value, or no value, leaves
the feature on. What turns it off differs:

- `FERRYX_RELAY_STREAM_HTTP` (`src-tauri/src/remote/relay_server.rs`, `stream_http_enabled`),
  `FERRYX_DIRECT_OFFER_V2`
  (`src-tauri/src/paired_host/direct_wire.rs`, `offer_v2_enabled`) and `FERRYX_DIRECT_WEBRTC`
  (`src-tauri/src/remote/webrtc_direct.rs`, `webrtc_direct_enabled`): `0` after trimming
  surrounding whitespace, so ` 0 ` also counts.
- `FERRYX_RELAY_WS_BRIDGE` (`src-tauri/src/remote/relay_client.rs`, `ws_bridge_enabled`): exactly
  `0`, no trimming.
- `ferryx.remote.directPath` (`ui/src/lib/directPathUpgrade.ts`, `isDirectPathEnabled`): exactly
  the string `"0"`.

| Name | Set on | Effect | Read |
|---|---|---|---|
| `FERRYX_RELAY_STREAM_HTTP` | relay | `0` restores fully buffered proxied responses | per request |
| `FERRYX_RELAY_WS_SPLICE` | relay older than `b638e0fbc` | `0` keeps every browser bridge on the duplex path; newer relays ignore it | per browser session |
| `FERRYX_RELAY_WS_BRIDGE` | daemon | `0` stops advertising `wsBridgeV1` and `wsBridgeV2` | at each control connect |
| `FERRYX_RELAY_MUX_RESUME` | client or daemon | `0` offers and serves `FXMUX1` only on that side | client: per connection; daemon: at its start |
| `FERRYX_RELAY_MUX` | client | `0` opens one relay session per request, without a multiplexer | per request |
| `FERRYX_DIRECT_OFFER_V2` | daemon (host) and desktop client | `0`: the host drops `directOfferV2`/`directNatClass` and refuses v2 offers; the client sends v1 | per offer / capabilities read |
| `FERRYX_DIRECT_WEBRTC` | daemon (host) | `0` drops `directWebRtcV1`/`stunServers` and refuses `POST /api/v1/direct/webrtc/offer` with `404` | per request |
| `ferryx.remote.directPath` (app storage) | mobile app | `0` keeps the account connection on the relay; set from the route selector (Auto / Relay) next to the route chip | on change, applied to the live connection |

## Deploy order and rollback

### Item 3 (relay only)

- Deploy: build the release relay on a remote build host, copy it to the relay host, keep the
  previous binary as `/home/ferryx/bin/ferryx-relay.bak-relay-perf-wave2`, replace
  `/home/ferryx/bin/ferryx-relay` atomically and run `sudo systemctl restart ferryx-relay`.
- A relay restart drops live relay sockets; daemons and clients reconnect on their own. Do it
  outside an active Remote Desktop session.
- Rollback without a binary swap: add a drop-in under
  `/etc/systemd/system/ferryx-relay.service.d/` with `Environment=FERRYX_RELAY_STREAM_HTTP=0`,
  then `sudo systemctl daemon-reload` and `sudo systemctl restart ferryx-relay`.
- Full rollback: restore the `.bak-relay-perf-wave2` binary and restart.

### Item 2 (daemon only)

- There is nothing to turn on: a relay built from `b638e0fbc` on has no splice.
- The deployed relay (`6c6ff556a`) splices for any daemon that sends `wsBridgeV1`, including
  unbatched v2026.1216.1 daemons, so it needs `FERRYX_RELAY_WS_SPLICE=0`. The drop-in
  `/etc/systemd/system/ferryx-relay.service.d/80-relay-perf-wave2-ws-splice.conf` sets it. Keep
  that file while a relay older than `b638e0fbc` runs or may be rolled back to; after that it has
  no effect and can be deleted.
- Daemon rollback: `FERRYX_RELAY_WS_BRIDGE=0` in the daemon's environment. The capability
  disappears at the next control reconnect.

### Item 1 (host first, then clients; no relay change)

- The daemon (v2 offer host side, WebRTC endpoint, capabilities) and the desktop client side of
  v2 ship in one desktop release. The v2 client is harmless against old hosts.
- The web bundle with the WebRTC carrier deploys after that release; it is harmless against old
  hosts.
- Rollback: the `ferryx.remote.directPath` setting or a bundle revert puts clients on the relay
  at once; `FERRYX_DIRECT_WEBRTC=0` or `FERRYX_DIRECT_OFFER_V2=0` on the daemon removes the
  capability at the client's next capabilities read.

## Production state

From the deploy and verification evidence (`.omo/evidence/relay-perf-wave2/task-9-relay-perf-wave2.md`,
`task-9a-relay-perf-wave2.md`, `verify-9a.md`, `task-11b-splice-rollback.md`, `verify-18.md`):

- The production relay runs the release binary built from `6c6ff556a` (sha256 `edcbd7cd...049d`).
  Item 3 is on. Item 2 is off: the environment has `FERRYX_RELAY_WS_SPLICE=0`, and neither
  `FERRYX_RELAY_STREAM_HTTP` nor `FERRYX_RELAY_WS_BRIDGE`.
- The previous binary is kept as `ferryx-relay.bak-relay-perf-wave2`.
- Item 2 shipped first with the splice drop-in, because the daemon CPU budget (M6) failed. After
  the daemon batching fix the drop-in was renamed to `.bak-9a` and the relay restarted once.
- Released desktop v2026.1216.1 contains `fbc6c8020` (the daemon advertises `wsBridgeV1`) but not
  the batching fix `bd74c2674`, so this relay spliced for unbatched daemons. At
  2026-12-15T23:43:19Z the drop-in was moved back from `.bak-9a` to `.conf` and the relay
  restarted once. The splice has been off since.
- The splice is not coming back: the next relay deploy has no browser bridge (see
  [Item 2](#item-2-daemon-only)).
- The existing `70-direct-tls.conf` drop-in, DNS and user daemons were not touched.

## Measured results

Staging relay on the production relay host (port 18443, firewalled), harness on a Linux build
host, 20 runs per metric. M1 is one 8 MiB-class proxied response, M2 a 60 s paced browser
terminal stream, M6 the harness daemon's CPU and relay-link bytes for the M2 stream. Raw data
lives under `.omo/evidence/relay-perf-wave2/task-9-relay-perf/` and `task-9a-relay-perf/`.

| Metric (p50 unless noted) | Before | After | Target |
|---|---|---|---|
| M1 identity TTFB | 1007.9 ms | 25.3 ms | <= 198.7 ms |
| M1 chunked TTFB | 1079.4 ms | 80.0 ms | <= 201.7 ms |
| M1 relay RSS delta, identity / chunked | 16132 / 16920 KiB | 68 / 72 KiB | <= 2048 KiB |
| M2 relay CPU-s per MiB | 0.02408 | 0.00608 (-74.7%) | >= 30% lower |
| M2 RTT p95, all samples | 64.79 ms | 54.13 ms | no worse |
| M6 daemon CPU-s per MiB | 0.003583 | 0.003833 (+6.98%; +9.52% against a paired kill-switch run) | <= +10% |
| M6 WAN bytes per payload MiB | 1051288 | 1055009 (+0.35%) | <= +2% |

M1 is from todo 9 (item 3). M2 and M6 are from todo 9a, which includes the daemon batching fix;
before that fix M6 was +158%. The M6 pass is marginal: the paired comparison sits at +9.52%
against the +10% budget, and its 95% confidence interval reaches the budget (`verify-9a.md`
section 2.2). Re-gate M6 with a paired design and more runs rather than a single comparison.

The rollback drill (`task-9-relay-perf-wave2-rollback.json`) ran the identical binary with both
relay switches set: responses were buffered again (identity TTFB 940 ms, a truncated body
answered with `502`) and 5 of 5 bridges took the duplex path.

## Bad-network bench

`scripts/relay-perf/netem.sh` with `src-tauri/examples/relay_path_quality.rs` runs client, relay
and host in separate network namespaces with 30 ms added each way per leg and 0, 2, 5 or 10
percent loss, and measures typing, bulk transfer, desktop-like datagrams and recovery after a
fault. Its header documents the options. Results on the current code and the QUIC decision they
led to are in [relay-quic-decision.md](relay-quic-decision.md).

## Harness

`scripts/relay-perf/run.sh` with `src-tauri/examples/relay_perf.rs`. It runs from a Ferryx
checkout on the operator's machine and drives everything over ssh:

- a transient staging relay as a `systemd-run --user` unit of the relay's service user, with its
  own HOME, account directory and key file, and an iptables DROP for non-loopback traffic to its
  port (the relay always binds `0.0.0.0`); the run fails with exit 4 if the port is reachable
  from outside;
- the harness built and run on an idle Linux build host chosen by `scripts/pick-build-host.sh`,
  reaching the staging relay through `ssh -L`;
- `/proc` sampling of the relay every 200 ms.

```
scripts/relay-perf/run.sh --label after \
  --relay-bin /home/ferryx/perf/relay-perf-wave2/ferryx-relay-after --rev <sha>
```

- `--label` and `--relay-bin` are required; results go to `<out>/<label>/<label>.json`.
- `--split-gateway` reports M6 as gateway and bridge shares.
- M1 and M2 run inside end-to-end sessions, so new numbers do not compare with the table above,
  which was measured through the plaintext routes.
- `RELAY_PERF_VPS` names the ssh alias of the relay host (default `oracle-vps`).
- Exit codes: 0 done, 2 usage or a missing precondition, 3 relay unreachable or no idle Linux
  host, 4 staging port reachable from outside, 1 anything else.
- Pin `--rev` to a pushed SHA. Run outside active Remote Desktop sessions.

### Data nodes and the threshold for adding one

`scripts/relay-perf/run.sh --topology all` compares one relay with a control relay and a data node,
and measures how much one node carries. It runs in a checkout on one Linux host, builds the relay
and the harness, starts every process itself on loopback and stops them again; it uses no ssh and
no relay outside that host.

```
bash scripts/relay-perf/run.sh --topology all --out <dir>
bash scripts/relay-perf/run.sh --write-doc <dir>/results.json
```

The host needs the Ferryx build tools, `taskset` and `ss`, at least 8 CPUs of one kind (4 more
than twice `--relay-cpus`), a hard open-file limit of 65535 and nothing else to do. The run takes
about 20 minutes after the release build. Set `--relay-cpus` to the CPU count of a real node:
the threshold holds for a node of that size and CPU only.

- Each of the 20 pairs measures `single`, `direct-node` and `forwarded` in turn, in a rotating
  order. Attach latency, RTT p50 and p95, throughput, and the CPU, memory and sockets of the relays
  are recorded for each. The comparison is the median of the per-pair ratios.
- The run passes when `direct-node` has at most 5% more RTT p95 and at most 5% less throughput than
  `single`. Otherwise `results.json` says `"pass": false` and the exit code is 5. The overhead of
  `forwarded`, the path of clients that know only the canonical origin, is reported without a limit.
- Sessions are then added to the node until the RTT p95 exceeds 50 ms, output arrives more than 10%
  late or a session fails. The last level before that is what the node carries safely: busy
  terminals give CPU and bandwidth, many quiet ones memory and sockets. `limitedBy` is null when
  the ramp ended first. The harness runs on the same host and can itself be the limit. Loopback has
  neither TLS nor a network card, so a node that terminates TLS carries less per CPU, and its link
  must carry the bandwidth in each direction.
- At the end the node is stopped and the same measurement has to fail without a result (`fail.log`).

Add a node as soon as a relay reaches 60% of any one safe value. `node-0` has to take over the
machines of a failed node, so its load plus that of the largest other node must also stay within
the safe values; the last column is its limit beside a node that is itself at 60%.

`--write-doc` replaces the text between the markers below and refuses a result that did not pass.

<!-- relay-perf:threshold:begin -->
Measured 2026-12-24T07:50:20Z at e48c48492b5d2b34a2484603fe341cac5aa302bf on ab8b19fe38c1 (Intel(R) Xeon(R) Gold 6448H), 2 CPUs per relay, 20 pairs. All traffic was loopback, plain HTTP, without TLS, so a relay that ends TLS itself carries less per CPU.

| One relay | Measured safe | Add a node at | node-0 beside a full node |
|---|---|---|---|
| CPU cores | 1.38 | 0.83 | 0.55 |
| Memory, MiB | 230.13 | 138.08 | 92.05 |
| Sockets | 4176 | 2505.6 | 1670.4 |
| Terminal payload, MiB/s | 1352.09 | 811.26 | 540.84 |

The ramp ended before memory or sockets reached a limit, so those two safe values are lower bounds.

| Against a single relay | direct-node | forwarded |
|---|---|---|
| Attach latency | 71.48% | 132.32% |
| RTT p50 | -2.08% | -2.07% |
| RTT p95 | 0.02% | 0.94% |
| Throughput | 1.9% | 4.03% |
| Relay CPU per byte | -3.7% | 103.85% |
<!-- relay-perf:threshold:end -->
