#!/usr/bin/env bash
# Bad-network bench for the paired relay path (plan relay-path-quality, todos 6 and 12).
#
# Builds client, relay and host network namespaces inside `unshare -Urnm` (no root needed),
# links client<->relay and relay<->host through veth pairs and applies `tc netem` of 30 ms each
# way per leg (120 ms round trip), with the requested loss on the client leg. Nothing has a route
# outside these namespaces, so the production relay cannot be reached.
#
# Usage:
#   netem.sh [--loss 0|2|5|10] [--bin-dir DIR] [--workload echo|echo+bulk|media|direct]
#            [--fault none|close|blackhole SECS|address-change|relay-restart]
#            [--runs N] [--secs N] [--out DIR]
#   netem.sh exec -- COMMAND [ARGS...]   run COMMAND in the client namespace (loss 0)
#   netem.sh ctl blackhole-on|blackhole-off|address-change   (used by the bench and the tests)
#
# Binaries, built beforehand from the revision being measured:
#   cargo build --release --manifest-path src-tauri/Cargo.toml --no-default-features \
#     --features server --bin ferryx-relay --example relay_path_quality
#
# Exit: 0 all runs passed, 1 a run or the setup failed, 2 sch_netem or user namespaces are
# missing, 64 usage.
set -euo pipefail

SELF=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/$(basename "${BASH_SOURCE[0]}")
ROOT=$(cd "$(dirname "$SELF")/../.." && pwd)
DELAY=30ms

die() {
  echo "netem.sh: $*" >&2
  exit 1
}
unsupported() {
  echo "netem.sh: $*" >&2
  exit 2
}
usage() {
  sed -n '2,/^set -euo/p' "$SELF" | sed '$d;s/^# \{0,1\}//' >&2
  exit 64
}

# qdisc PID DEV LOSS_PERCENT
qdisc() {
  nsenter -t "$1" -n tc qdisc replace dev "$2" root netem delay "$DELAY" loss "$3%" limit 100000
}
client_leg() {
  qdisc "$RPQ_RELAY_PID" rc0 "$1"
  qdisc "$RPQ_CLIENT_PID" c0 "$1"
}

if [[ ${1:-} == ctl ]]; then
  : "${RPQ_CLIENT_PID:?}" "${RPQ_RELAY_PID:?}" "${RPQ_LOSS:?}"
  case ${2:-} in
    blackhole-on) client_leg 100 ;;
    blackhole-off) client_leg "$RPQ_LOSS" ;;
    address-change)
      current=$(nsenter -t "$RPQ_CLIENT_PID" -n ip -4 -o addr show dev c0 | awk '{print $4; exit}')
      if [[ $current == 10.77.1.2/24 ]]; then next=10.77.1.3/24; else next=10.77.1.2/24; fi
      # Removing the address drops the default route with it, so both are restored.
      nsenter -t "$RPQ_CLIENT_PID" -n ip addr del "$current" dev c0
      nsenter -t "$RPQ_CLIENT_PID" -n ip addr add "$next" dev c0
      nsenter -t "$RPQ_CLIENT_PID" -n ip route replace default via 10.77.1.1
      ;;
    *) usage ;;
  esac
  exit 0
fi

MODE=bench
LOSS=0
BIN_DIR=${CARGO_TARGET_DIR:-$ROOT/src-tauri/target}/release
ARGS=("$@")
REST=()
if [[ ${1:-} == exec ]]; then
  [[ ${2:-} == -- && $# -ge 3 ]] || usage
  MODE=exec
  REST=("${@:3}")
else
  while (($#)); do
    case $1 in
      --loss)
        LOSS=${2:-}
        shift 2 || usage
        ;;
      --bin-dir)
        BIN_DIR=${2:-}
        shift 2 || usage
        ;;
      -h | --help) usage ;;
      *)
        REST+=("$1")
        shift
        ;;
    esac
  done
fi
case $LOSS in 0 | 2 | 5 | 10) ;; *) usage ;; esac

for tool in unshare nsenter ip tc awk git mktemp; do
  command -v "$tool" >/dev/null || unsupported "$tool is not installed"
done

if [[ $MODE == bench ]]; then
  [[ -x $BIN_DIR/ferryx-relay && -x $BIN_DIR/examples/relay_path_quality ]] ||
    die "missing $BIN_DIR/ferryx-relay or $BIN_DIR/examples/relay_path_quality (see the build command in this script)"
fi

if [[ -z ${RPQ_INSIDE:-} ]]; then
  # The PID namespace makes every process started below die with this script.
  unshare -Urnm --pid --fork --mount-proc true 2>/dev/null ||
    unsupported "user namespaces are unavailable (unshare -Urnm failed)"
  work=$(mktemp -d "${TMPDIR:-/tmp}/rpq.XXXXXX")
  status=0
  RPQ_INSIDE=1 RPQ_WORK=$work unshare -Urnm --pid --fork --kill-child --mount-proc \
    bash "$SELF" "${ARGS[@]}" || status=$?
  rm -rf "$work"
  exit "$status"
fi

# This shell stays in the relay namespace for the whole run: `nsenter -t $$` must keep meaning it.
ip link set lo up
tc qdisc add dev lo root netem delay 1ms 2>/dev/null ||
  unsupported "sch_netem is unavailable (load it on the host with: sudo modprobe sch_netem)"
tc qdisc del dev lo root

# Sets NS_PID to a process holding a fresh network namespace; the line it prints proves the
# namespace exists.
new_netns() {
  local fd
  exec {fd}< <(exec unshare -n sh -c 'echo $$; exec sleep infinity')
  read -r -u "$fd" NS_PID || die "cannot create a network namespace"
}
new_netns
client_pid=$NS_PID
new_netns
host_pid=$NS_PID

export RPQ_CLIENT_PID=$client_pid RPQ_RELAY_PID=$$ RPQ_HOST_PID=$host_pid
export RPQ_RELAY_IP=10.77.1.1 RPQ_HOST_RELAY_IP=10.77.2.1 RPQ_LOSS=$LOSS RPQ_CTL=$SELF

# link RELAY_DEV PEER_DEV PEER_PID SUBNET
link() {
  ip link add "$1" type veth peer name "$2"
  ip link set "$2" netns "$3"
  ip addr add "$4.1/24" dev "$1"
  # One segment per packet, so netem loses packets and not whole offload bursts.
  ip link set "$1" gso_max_segs 1 up
  nsenter -t "$3" -n ip link set lo up
  nsenter -t "$3" -n ip addr add "$4.2/24" dev "$2"
  nsenter -t "$3" -n ip link set "$2" gso_max_segs 1 up
  nsenter -t "$3" -n ip route add default via "$4.1"
}
link rc0 c0 "$client_pid" 10.77.1
link rh0 h0 "$host_pid" 10.77.2
echo 1 >/proc/sys/net/ipv4/ip_forward
client_leg "$LOSS"
qdisc "$RPQ_RELAY_PID" rh0 0
qdisc "$host_pid" h0 0

status=0
if [[ $MODE == exec ]]; then
  nsenter -t "$client_pid" -n "${REST[@]}" || status=$?
else
  if [[ -z ${RPQ_REVISION:-} ]]; then
    RPQ_REVISION=$(git -c safe.directory="$ROOT" -C "$ROOT" rev-parse HEAD)
    if [[ -n $(git -c safe.directory="$ROOT" -C "$ROOT" status --porcelain) ]]; then
      RPQ_REVISION+=-dirty
    fi
  fi
  export RPQ_REVISION RPQ_RELAY_BIN=$BIN_DIR/ferryx-relay
  mkdir -p "$RPQ_WORK/client"
  HOME=$RPQ_WORK/client FERRYX_DATA_DIR=$RPQ_WORK/client/data \
    nsenter -t "$client_pid" -n "$BIN_DIR/examples/relay_path_quality" "${REST[@]}" || status=$?
fi
exit "$status"
