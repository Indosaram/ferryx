#!/usr/bin/env bash
# Multi-node relay measurement (plan relay-scale-out, todo 12). Started by run.sh when its first
# argument is --topology or --write-doc.
#
# It runs in a checkout on one Linux host and leaves nothing behind but --out:
#   1. builds ferryx-relay and the harness (src-tauri/examples/relay_perf.rs) from this checkout;
#   2. starts, on loopback, a relay in its default role, a control relay with one data node, and a
#      harness daemon behind each, and assigns the second daemon's machine to the node;
#   3. measures 20 pairs: attach latency, RTT p50/p95, throughput, and CPU, RSS and sockets of the
#      relays, for single, direct-node and forwarded in turn;
#   4. adds sessions to the node until it is overloaded, and derives when to add another node;
#   5. stops the node and proves that the harness then fails and writes no result.
#
#   scripts/relay-perf/run.sh --topology all --out <dir>
#   scripts/relay-perf/run.sh --write-doc <dir>/results.json
#
# Options:
#   --topology NAME    all, or only one of single, direct-node, forwarded (no comparison, no
#                      threshold and no verdict then)
#   --out DIR          results.json, samples.jsonl, fail.log and the process logs; must not hold a
#                      results.json yet
#                      (<checkout>/.omo/evidence/relay-scale-out/task-12)
#   --pairs N          pairs, 20 or more (20)
#   --relay-cpus N     CPUs of each relay process (2); use the CPU count of a real node
#   --port N           first of three free ports (18443)
#   --write-doc FILE   writes the threshold of a passing results.json into
#                      docs/relay-performance.md; needs jq
#
# Host: Linux with the Ferryx build tools, taskset and ss, at least 2 x --relay-cpus + 4 CPUs of
# one kind, a hard open-file limit of 65535 or more, and nothing else running. The relays listen
# on every interface, as they always do; they accept only this run's random token.
# Time: about 13 minutes for 20 pairs, up to 7 for the ramps, after the release build.
# Exit: 0 done and passed; 2 usage or a missing precondition; 3 a relay is not reachable or the
# host is busy; 5 direct-node is more than 5% worse than single (results.json says pass: false);
# 1 anything else.
set -euo pipefail

HERE=$(cd "$(dirname "$0")" && pwd)
REPO=$(cd "$HERE/../.." && pwd)
DOC=${RELAY_PERF_DOC:-$REPO/docs/relay-performance.md}

usage() { sed -n '2,35p' "$0" >&2; exit 2; }
log() { printf '%s %s\n' "$(date -u +%FT%TZ)" "$*" >&2; }
fail() { local code=$1; shift; log "FAILED: $*"; exit "$code"; }

write_doc() {
  local results=$1 block begin='<!-- relay-perf:threshold:begin -->' end='<!-- relay-perf:threshold:end -->'
  jq -e '.pass == true' "$results" >/dev/null || fail 2 "$results is not a passing result of --topology all"
  grep -qxF "$begin" "$DOC" && grep -qxF "$end" "$DOC" || fail 2 "$DOC has no relay-perf:threshold block"
  block=$(jq -r '
    def r: . * 100 | round / 100;
    def pct: (. - 1) * 100 | r | "\(.)%";
    def row(name; key): "| \(name) | \(.capacity.safe[key] | r) | \(.capacity.addNodeAt[key] | r) | \(.capacity.node0LimitBesideFullNode[key] | r) |";
    def change(name; key): "| \(name) | \(.comparison.directNode[key] | pct) | \(.comparison.forwarded[key] | pct) |";
    "Measured \(.generatedAtMs / 1000 | floor | todate) at \(.meta.revision) on \(.meta.host) (\(.meta.cpu)), \(.meta.relayCpus) CPUs per relay, \(.pairs) pairs. All traffic was \(.meta.network), without TLS, so a relay that ends TLS itself carries less per CPU.",
    "",
    "| One relay | Measured safe | Add a node at | node-0 beside a full node |",
    "|---|---|---|---|",
    row("CPU cores"; "cpuCores"),
    row("Memory, MiB"; "rssMib"),
    row("Sockets"; "sockets"),
    row("Terminal payload, MiB/s"; "bandwidthMibS"),
    (if .capacity.many.limitedBy == null then
      "", "The ramp ended before memory or sockets reached a limit, so those two safe values are lower bounds."
    else empty end),
    "",
    "| Against a single relay | direct-node | forwarded |",
    "|---|---|---|",
    change("Attach latency"; "attach"),
    change("RTT p50"; "rttP50"),
    change("RTT p95"; "rttP95"),
    change("Throughput"; "throughput"),
    change("Relay CPU per byte"; "bulkCpu")
  ' "$results")
  BEGIN_MARK=$begin END_MARK=$end BLOCK=$block awk '
    $0 == ENVIRON["END_MARK"] { inside = 0 }
    !inside
    $0 == ENVIRON["BEGIN_MARK"] { print ENVIRON["BLOCK"]; inside = 1 }
  ' "$DOC" >"$DOC.partial"
  mv "$DOC.partial" "$DOC"
  log "wrote the threshold into $DOC"
}

topology='' out=$REPO/.omo/evidence/relay-scale-out/task-12 pairs=20 relay_cpus=2 port=18443
while [ $# -gt 0 ]; do
  case "$1" in
    --write-doc) [ $# = 2 ] || usage; write_doc "$2"; exit 0 ;;
    --topology) topology=${2:?}; shift 2 ;;
    --out) out=${2:?}; shift 2 ;;
    --pairs) pairs=${2:?}; shift 2 ;;
    --relay-cpus) relay_cpus=${2:?}; shift 2 ;;
    --port) port=${2:?}; shift 2 ;;
    *) usage ;;
  esac
done
case "$topology" in all|single|direct-node|forwarded) ;; *) usage ;; esac
for n in "$pairs" "$relay_cpus" "$port"; do
  case "$n" in ''|0*|*[!0-9]*) fail 2 "positive number expected, got '$n'" ;; esac
done
[ "$pairs" -ge 20 ] || fail 2 "--pairs must be at least 20"
[ ! -e "$out/results.json" ] || fail 2 "$out/results.json already exists; results are never overwritten"

[ "$(uname -s)" = Linux ] || fail 2 "the measurement needs Linux"
PATH=$PATH:$HOME/.cargo/bin
for tool in cargo git taskset ss; do
  command -v "$tool" >/dev/null || fail 2 "precondition missing: $tool"
done
ulimit -n 65535 2>/dev/null || fail 2 "precondition missing: a hard open-file limit of 65535 (it is $(ulimit -Hn))"
allowed=$(awk '/^Cpus_allowed_list:/ {print $2}' /proc/self/status)
mapfile -t cpus < <(for range in ${allowed//,/ }; do seq "${range%-*}" "${range#*-}"; done)
[ "${#cpus[@]}" -ge $((2 * relay_cpus + 4)) ] \
  || fail 2 "precondition missing: $((2 * relay_cpus + 4)) CPUs for --relay-cpus $relay_cpus (there are ${#cpus[@]})"
join() { local IFS=,; echo "$*"; }
# The single relay and the node are never busy at the same time, so they take turns on the same
# CPUs. Control has its own, as on its own host, and so have the daemons and the client.
node_cpus=$(join "${cpus[@]:0:relay_cpus}")
control_cpus=$(join "${cpus[@]:relay_cpus:relay_cpus}")
load_cpus=$(join "${cpus[@]:2*relay_cpus}")

single_port=$port control_port=$((port + 1)) node_port=$((port + 2))
for p in "$single_port" "$control_port" "$node_port"; do
  [ -z "$(ss -Htln "sport = :$p")" ] || fail 2 "precondition missing: port $p is in use"
done
single=http://127.0.0.1:$single_port control=http://127.0.0.1:$control_port node=http://127.0.0.1:$node_port

mkdir -p "$out"
out=$(cd "$out" && pwd)
state=$(mktemp -d)
pids=()
cleanup() {
  local rc=$?
  trap - EXIT INT TERM HUP
  for pid in "${pids[@]}"; do kill "$pid" 2>/dev/null || true; done
  wait || true
  rm -rf "$state"
  exit "$rc"
}
trap cleanup EXIT
trap 'exit 130' INT TERM HUP

log "building ferryx-relay and the harness"
(cd "$REPO" && cargo build --manifest-path crates/ferryx-relay/Cargo.toml --release --bin ferryx-relay)
(cd "$REPO" && cargo build --manifest-path src-tauri/Cargo.toml --release --no-default-features --example relay_perf)
relay_target=${CARGO_TARGET_DIR:-$REPO/crates/ferryx-relay/target}
harness_target=${CARGO_TARGET_DIR:-$REPO/src-tauri/target}
# Copies, because another build in a shared target directory may replace the originals.
(cd "$REPO" && cp "$relay_target/release/ferryx-relay" "$harness_target/release/examples/relay_perf" "$state/")
harness=$state/relay_perf

umask 077
token_file=$state/token
od -An -N24 -tx1 /dev/urandom | tr -d ' \n' >"$token_file"

# start_relay <name> <cpus> <environment...>: leaves its pid in $started. Relays see nothing of
# this shell's environment.
start_relay() {
  local name=$1 relay_on=$2; shift 2
  mkdir -p "$state/$name"
  taskset -c "$relay_on" env -i HOME="$state/$name" MALLOC_ARENA_MAX=2 NO_COLOR=1 \
    RUST_LOG=warn,ferryx_relay::relay_server=debug \
    FERRYX_RELAY_AUDIENCE=127.0.0.1 "$@" \
    "$state/ferryx-relay" >"$out/$name.log" 2>&1 &
  started=$!
  pids+=("$started")
}
# start_account_relay <name> <cpus> <role> <port> <origin>
start_account_relay() {
  start_relay "$1" "$2" FERRYX_RELAY_ROLE="$3" FERRYX_RELAY_PORT="$4" FERRYX_ACCOUNT_ORIGIN="$5" \
    FERRYX_DEPLOYMENT_MODE=selfhost FERRYX_ACCOUNT_DATA_DIR="$state/$1/account" \
    FERRYX_RELAY_KEY_FILE="$state/$1/machine_keys.json" \
    FERRYX_RELAY_MACHINE_TOKENS="$(cat "$token_file")"
  "$harness" probe --relay "$5" --timeout-secs 30 >&2
}
admin() {
  env -i HOME="$state/control" FERRYX_ACCOUNT_DATA_DIR="$state/control/account" \
    "$state/ferryx-relay" "$@" --control-origin "$control"
}
# The daemons and the client share a home, which holds the attach key of both ends.
harness_home=$state/harness-home
mkdir "$harness_home"
# start_daemon <machine id> <relay origin>
start_daemon() {
  local machine=$1 pid
  mkdir -p "$state/$machine"
  taskset -c "$load_cpus" env -i HOME="$harness_home" "$harness" daemon --relay "$2" \
    --machine-id "$machine" --token-file "$token_file" --identity \
    >"$state/$machine/ready" 2>"$out/$machine.log" &
  pid=$!
  pids+=("$pid")
  timeout 30 bash -c "until grep -qx READY '$state/$machine/ready'; do kill -0 $pid 2>/dev/null || exit 1; sleep 0.1; done" \
    || { cat "$out/$machine.log" >&2; fail 3 "the daemon of $machine is not connected to $2"; }
}

start_account_relay single "$node_cpus" all "$single_port" "$single"
single_pid=$started
start_account_relay control "$control_cpus" control "$control_port" "$control"
control_pid=$started
admin node add node-1 "$node" | sed -n 's/.*"token": *"\([0-9a-f]*\)".*/\1/p' >"$state/node-token"
[ -s "$state/node-token" ] || fail 1 "control issued no node token"
# The node only needs a valid Ed25519 key here, because nobody signs in with an account: this is
# the public key of RFC 8032 section 7.1, test 1.
start_relay node "$node_cpus" FERRYX_RELAY_ROLE=node FERRYX_RELAY_PORT="$node_port" \
  FERRYX_RELAY_CONTROL_ORIGIN="$control" FERRYX_RELAY_NODE_ID=node-1 \
  FERRYX_RELAY_NODE_TOKEN_FILE="$state/node-token" \
  FERRYX_RELAY_ACCOUNT_PUBLIC_KEY=11qYAYKxCrfVS/7TyWQHOg7hcvPapiMlrwIaaPcHURo=
node_pid=$started
"$harness" probe --relay "$node" --timeout-secs 30 >&2
start_daemon relay-perf-single "$single"
start_daemon relay-perf-node "$control"
admin route assign relay-perf-node node-1 >&2

# A build or another job on this host would be measured too.
idle_percent() {
  local -a a b
  read -r -a a </proc/stat; sleep 5; read -r -a b </proc/stat
  local i total=0
  for i in 1 2 3 4 5 6 7 8; do total=$((total + b[i] - a[i])); done
  echo $((100 * (b[4] + b[5] - a[4] - a[5]) / total))
}
idle=0
for _ in $(seq 60); do
  idle=$(idle_percent)
  [ "$idle" -lt 95 ] || break
done
[ "$idle" -ge 95 ] || fail 3 "the host stays busy: $idle% idle"

cpu=$(awk -F': *' '/^model name/ {gsub(/["\\]/, "", $2); print $2; exit}' /proc/cpuinfo)
cat >"$state/meta.json" <<META
{"revision":"$(git -C "$REPO" rev-parse HEAD)","host":"$(uname -n)","kernel":"$(uname -sr)","cpu":"${cpu:-$(uname -m)}",
 "relayCpus":$relay_cpus,"nodeCpuList":"$node_cpus","controlCpuList":"$control_cpus","loadCpuList":"$load_cpus",
 "idlePercentBefore":$idle,"network":"loopback, plain HTTP",
 "relaySha256":"$(sha256sum "$state/ferryx-relay" | cut -d' ' -f1)"}
META

# measure <topology> <result file> <samples file>
measure() {
  taskset -c "$load_cpus" env -i HOME="$harness_home" "$harness" topology --topology "$1" --pairs "$pairs" \
    --single "$single" --single-pid "$single_pid" --single-log "$out/single.log" \
    --control "$control" --control-pid "$control_pid" --control-log "$out/control.log" \
    --node "$node" --node-pid "$node_pid" --node-log "$out/node.log" \
    --token-file "$token_file" --clk-tck "$(getconf CLK_TCK)" --meta "$state/meta.json" \
    --out "$2" --samples "$3"
}

log "measuring $topology: $pairs pairs of about 13 s for each topology"
rc=0
measure "$topology" "$out/results.json" "$out/samples.jsonl" >&2 || rc=$?
# The caller may only have this output: a gate's worktree is deleted when it ends.
for file in samples.jsonl results.json; do
  [ ! -e "$out/$file" ] || { echo "== $file begin"; cat "$out/$file"; echo "== $file end"; }
done
[ "$rc" = 0 ] || fail "$rc" "the measurement exited $rc"

log "stopping the node: the same measurement has to fail now"
kill "$node_pid"
wait "$node_pid" || true
rc=0
measure "$topology" "$state/node-stopped.json" "$state/node-stopped.jsonl" >"$out/fail.log" 2>&1 || rc=$?
echo "exit $rc" >>"$out/fail.log"
echo "== fail.log begin"; cat "$out/fail.log"; echo "== fail.log end"
[ "$rc" != 0 ] || fail 1 "the harness passed without a node"
[ ! -e "$state/node-stopped.json" ] || fail 1 "the harness wrote a result without a node"
log "done: $out/results.json"
