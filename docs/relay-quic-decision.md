# Should the relay carry QUIC?

Measured 2026-12-24. Verdicts at 2 percent loss:

| Traffic | Rule | Measured | Verdict |
|---|---|---|---|
| Remote desktop | GO if the relay's p95 datagram age minus the 60 ms one-way delay exceeds 100 ms | 7404 - 60 = 7344 ms | **GO** |
| Terminals | GO if the relay's `echo+bulk` typing p95 exceeds 1.5 times the direct path's typing p95 under the same traffic (`direct-echo+bulk`) | 201 ms on the relay; the direct side was not measured | **UNDECIDED** |

The relay still speaks WebSocket over TCP only. Nothing here adds a transport.

## Measurements

The network is client - relay - host with 30 ms added each way on each leg (120 ms round trip)
and loss on the client leg in both directions. Every row is 20 runs of 10 s. Each run gives a
p50 and a p95; the table shows the median of the runs' p50, the median of their p95 and the worst
p95, in ms. Typing is a keystroke's round trip, media is a 1200-byte datagram's age on arrival at 10 Mbit/s, and bulk is
the mean download speed in MiB/s (0.00 means below 0.005). In `direct` the forwarder also lets
UDP through, so typing runs on the direct QUIC path, next to the 10 Mbit/s media stream and without
a download. Its typing numbers therefore do not compare with `echo` or `echo+bulk`, which carry no
media.

| Workload | Loss % | Typing p50 | Typing p95 | Worst | Media p50 | Media p95 | Worst | Bulk |
|---|---|---|---|---|---|---|---|---|
| echo | 0 | 121 | 124 | 129 | - | - | - | - |
| echo | 2 | 121 | 182 | 230 | - | - | - | - |
| echo | 5 | 123 | 241 | 341 | - | - | - | - |
| echo | 10 | 179 | 451 | 1055 | - | - | - | - |
| echo+bulk | 0 | 121 | 125 | 138 | - | - | - | 12.57 |
| echo+bulk | 2 | 121 | 201 | 230 | - | - | - | 0.03 |
| echo+bulk | 5 | 120 | 256 | 326 | - | - | - | 0.00 |
| echo+bulk | 10 | 165 | 447 | 1013 | - | - | - | 0.00 |
| media | 0 | - | - | - | 60 | 66 | 102 | - |
| media | 2 | - | - | - | 2477 | 7404 | 8038 | - |
| media | 5 | - | - | - | 3456 | 8051 | 8755 | - |
| media | 10 | - | - | - | 3765 | 8385 | 8814 | - |
| direct | 0 | 122 | 153 | 161 | 63 | 97 | 165 | - |
| direct | 2 | 184 | 313 | 394 | 4619 | 8606 | 9102 | - |
| direct | 5 | 209 | 442 | 578 | 4617 | 9003 | 9320 | - |
| direct | 10 | 177 | 451 | 918 | 5085 | 9210 | 9426 | - |

Per-run values: [perf/relay-quic-decision-2026-12-24.json](perf/relay-quic-decision-2026-12-24.json).
All rows come from revision `6d5163d72` on one Arch Linux host. Later commits on the branch
change reconnection, route liveness and an error text; these workloads inject no disconnect.

```bash
cargo build --release --manifest-path src-tauri/Cargo.toml --no-default-features \
  --features server --bin ferryx-relay --example relay_path_quality
scripts/relay-perf/netem.sh --bin-dir <dir> \
  --workload <echo|echo+bulk|media|direct|direct-echo|direct-echo+bulk> \
  --loss <0|2|5|10> --runs 20 --out <out>
```

## Reading the numbers

- Terminals: undecided. The relay's 201 ms was measured next to a download and the direct path's
  313 ms next to the media stream, so the two say nothing about each other. `direct-echo` and
  `direct-echo+bulk` run the relay's typing workloads on the direct path and have not been run yet. A run of
  theirs fails if its typing or its download went over the relay.
  The verdict turns to GO if the `direct-echo+bulk` typing p95 at 2 percent loss is below
  201 / 1.5 = 134 ms on this setup.
- Media falls seconds behind on the direct QUIC path too (8606 ms at 2 percent), because the
  bench sends its datagrams down one reliable stream on both paths. Moving that stream to QUIC
  would not help. The GO holds only for unreliable QUIC datagrams, where late media is dropped
  instead of queued, and that has not been measured. The separate plan has to measure it first.
- Bulk transfers nearly stop at 2 percent loss. QUIC was not measured for bulk, so this page
  decides nothing about it.

## Shape of the separate plan, `relay-quic-datagrams`

- Desktop and host only; browsers stay on WebSocket.
- QUIC datagrams for media.
- A separate UDP port on each home node.
- The same admission, suspension and licensing checks as WebSocket.
- WebSocket starts 250 ms after QUIC, and a network that blocks UDP is remembered for 10 minutes.
- Work starts only after `relay-scale-out` is on main.
