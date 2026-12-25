#!/usr/bin/env bash
# Relay perf runner (plan relay-perf-wave2, todo 1). Measures M1 (one 8 MiB-class proxied
# response, identity and chunked), M2 (a paced browser terminal stream with an echo RTT probe) and
# M6 (harness daemon CPU and relay-link bytes for the M2 stream) against a transient staging relay
# on the production relay host. Run it from a Ferryx checkout; this machine only drives ssh:
#   - the staging relay is a `systemd-run --user` unit of the relay's service user with its own
#     HOME, account dir and key file, so production account and key data are never opened, and
#     an iptables DROP keeps its port (the relay always binds 0.0.0.0) off the network;
#   - the harness (src-tauri/examples/relay_perf.rs) is built and run on a picked Linux build host
#     that reaches the staging relay through `ssh -L`, with this machine's key forwarded by a
#     short-lived agent;
#   - the relay process is sampled from /proc every 200 ms (utime+stime, VmRSS, VmHWM).
#
#   scripts/relay-perf/run.sh --label before --relay-bin /home/ferryx/perf/relay-perf-wave2/ferryx-relay-before
#
# With --topology or --write-doc as its first argument it runs topology.sh instead, which compares
# one relay with a data node on a single host and has its own options.
#
# Options:
#   --label NAME            result name; writes <out>/<label>/<label>.json (required)
#   --relay-bin PATH        relay binary on the relay host (required)
#   --port N                staging relay port (18443)
#   --connect-port N        port the SSH forward targets (default --port; a wrong one proves the
#                           unreachable path)
#   --runs-m1 N             runs per framing (20)       --runs-m2 N   M2 runs (20)
#   --m2-secs N             seconds per M2 stream (60)
#   --rev REV               harness revision to build (relay-perf-wave2)
#   --harness-host NAME     roster host to use instead of picking an idle one
#   --out DIR               result root (<checkout>/.omo/evidence/relay-perf-wave2/relay-perf)
#   --advertise-ws-bridge   pass --advertise-ws-bridge to the harness daemon
#   --truncated             after M1, run the harness `truncated` check (a body cut after 1 MiB)
#                           into raw/truncated.jsonl
#   --split-gateway         run the harness daemon's synthetic gateway on its own named thread and
#                           report M6 as gateway and bridge (relay client) shares as well
# The staging relay logs which bridge path each browser socket took (relay_server debug); the
# result's meta.wsBridgeEffective and meta.bridgePaths are counted from this run's relay journal.
# Env: RELAY_PERF_VPS - ssh alias of the relay host (oracle-vps).
# Exit: 0 done; 2 usage or a missing precondition; 3 relay not reachable or no idle Linux host;
# 4 staging port reachable from outside; 1 anything else.
set -euo pipefail

HERE=$(cd "$(dirname "$0")" && pwd)
REPO=$(cd "$HERE/../.." && pwd)
PICK=$REPO/scripts/pick-build-host.sh
ROSTER=$HOME/.config/ferryx/build-hosts
VPS=${RELAY_PERF_VPS:-oracle-vps}
PERF_DIR=/home/ferryx/perf/relay-perf-wave2
UNIT=ferryx-relay-perf
MACHINE_ID=relay-perf-harness
# Evaluated on the relay host: run as the relay's service user against its user manager.
AS_FERRYX='sudo -n -u ferryx env XDG_RUNTIME_DIR=/run/user/$(id -u ferryx)'

usage() { sed -n '2,39p' "$0" >&2; exit 2; }

case "${1:-}" in --topology|--write-doc) exec bash "$HERE/topology.sh" "$@" ;; esac

label='' relay_bin='' port=18443 connect_port='' runs_m1=20 runs_m2=20 m2_secs=60
rev=relay-perf-wave2 harness_host='' out_root=$REPO/.omo/evidence/relay-perf-wave2/relay-perf advertise=0 truncated=0 split=0
while [ $# -gt 0 ]; do
  case "$1" in
    --label) label=${2:?}; shift 2 ;;
    --relay-bin) relay_bin=${2:?}; shift 2 ;;
    --port) port=${2:?}; shift 2 ;;
    --connect-port) connect_port=${2:?}; shift 2 ;;
    --runs-m1) runs_m1=${2:?}; shift 2 ;;
    --runs-m2) runs_m2=${2:?}; shift 2 ;;
    --m2-secs) m2_secs=${2:?}; shift 2 ;;
    --rev) rev=${2:?}; shift 2 ;;
    --harness-host) harness_host=${2:?}; shift 2 ;;
    --out) out_root=${2:?}; shift 2 ;;
    --advertise-ws-bridge) advertise=1; shift ;;
    --truncated) truncated=1; shift ;;
    --split-gateway) split=1; shift ;;
    *) usage ;;
  esac
done
[ -n "$label" ] && [ -n "$relay_bin" ] || usage
connect_port=${connect_port:-$port}
case "$label" in *[!a-z0-9-]*) echo "--label must be lowercase letters, digits and -" >&2; exit 2 ;; esac
for n in "$port" "$connect_port" "$runs_m1" "$runs_m2" "$m2_secs"; do
  case "$n" in ''|*[!0-9]*) echo "numeric option expected, got '$n'" >&2; exit 2 ;; esac
done
case "$relay_bin$rev" in *[!A-Za-z0-9/._-]*) echo "--relay-bin and --rev may hold only [A-Za-z0-9/._-]" >&2; exit 2 ;; esac

out=$out_root/$label
if [ -e "$out/$label.json" ]; then
  echo "$out/$label.json already exists; results are never overwritten, pick another --label" >&2
  exit 2
fi
mkdir -p "$out/raw"
log() { printf '%s %s\n' "$(date -u +%FT%TZ)" "$*" | tee -a "$out/run.log" >&2; }
fail() { local code=$1; shift; log "FAILED: $*"; exit "$code"; }
vps() { ssh -o BatchMode=yes -o ConnectTimeout=15 "$VPS" "$@"; }
rule="INPUT -p tcp --dport $port ! -i lo -j DROP"

linger=$(vps 'loginctl show-user ferryx -p Linger 2>/dev/null' || true)
[ "$linger" = "Linger=yes" ] \
  || fail 2 "precondition missing: 'loginctl show-user ferryx -p Linger' is '${linger:-unknown}', not Linger=yes (systemd-run --user needs it)"
vps 'sudo -n true' 2>/dev/null || fail 2 "precondition missing: passwordless sudo (sudo -n true) on $VPS (iptables needs it)"
vps "sudo -n test -x '$relay_bin'" || fail 2 "precondition missing: $relay_bin is not an executable file on $VPS"
[ -z "$(vps "sudo -n ss -Htln 'sport = :$port'")" ] || fail 2 "precondition missing: port $port is already in use on $VPS"
[ "$(vps "$AS_FERRYX systemctl --user is-active $UNIT" || true)" != active ] \
  || fail 2 "precondition missing: $UNIT is already running on $VPS"

staging=0 rule_inserted=0 agent_pid='' harness_target='' remote_run=''
relay_pid='' staging_epoch='' journal_fetched=0
RELAY_LOG=warn,ferryx_lib::remote::relay_server=debug
# The unit name is reused by every run, so the journal is scoped to this run's relay process (or,
# before its pid is known, to the time the unit was started).
fetch_journal() {
  local scope="--since=@${staging_epoch:-0}"
  [ -z "$relay_pid" ] || scope="_PID=$relay_pid"
  vps "sudo -n journalctl _SYSTEMD_USER_UNIT=$UNIT.service $scope --no-pager -o short-iso" >"$out/relay-journal.txt" 2>&1
  journal_fetched=1
}
picked=()
release_hosts() {
  local h
  for h in "$@"; do
    if FERRYX_BUILD_OWNER_PID=$$ "$PICK" --release "$h" 2>>"$out/run.log"; then
      log "released build-host claim on $h"
    else
      log "could not release the build-host claim on $h (exit $?)"
    fi
  done
}

teardown() {
  local rc=$?
  trap - EXIT INT TERM HUP
  set +e
  if [ -n "$remote_run" ]; then
    ssh -o BatchMode=yes "$harness_target" "pkill -f -- '$remote_run/relay_perf'; rm -f '$remote_run/token'" 2>/dev/null
  fi
  if [ "$staging" = 1 ]; then
    [ "$journal_fetched" = 1 ] || fetch_journal
    vps "$AS_FERRYX systemctl --user stop $UNIT 2>/dev/null; $AS_FERRYX systemctl --user reset-failed $UNIT 2>/dev/null;
         sudo -n rm -rf $PERF_DIR/home $PERF_DIR/account $PERF_DIR/machine_keys.json $PERF_DIR/token.env"
  fi
  if [ "$rule_inserted" = 1 ]; then
    vps "sudo -n iptables -D $rule"
  fi
  {
    echo "## teardown $(date -u +%FT%TZ) exit=$rc"
    echo "\$ systemctl --user is-active $UNIT"
    vps "$AS_FERRYX systemctl --user is-active $UNIT"; echo "exit $?"
    echo "\$ ss -Htln 'sport = :$port'"
    vps "sudo -n ss -Htln 'sport = :$port'"; echo "exit $? (empty output = port closed)"
    echo "\$ iptables -C $rule"
    vps "sudo -n iptables -C $rule" 2>&1; echo "exit $? (non-zero = rule removed; inserted by this run: $rule_inserted)"
    echo "\$ ls $PERF_DIR"
    vps "sudo -n ls -A $PERF_DIR"
  } >>"$out/teardown.txt" 2>&1
  [ -z "$agent_pid" ] || SSH_AGENT_PID=$agent_pid ssh-agent -k >/dev/null 2>&1
  [ "${#picked[@]}" = 0 ] || release_hosts "${picked[@]}"
  log "teardown done (exit $rc); receipts in $out/teardown.txt"
  exit "$rc"
}
trap teardown EXIT
trap 'exit 130' INT TERM HUP

roster_target() { awk -v h="$1" '$1==h && $2=="ssh-unix" {print $3; exit}' "$ROSTER" 2>/dev/null; }
if [ -n "$harness_host" ]; then
  harness_target=$(roster_target "$harness_host")
  [ -n "$harness_target" ] || fail 2 "$harness_host is not an ssh-unix host in $ROSTER"
else
  unsuitable=()
  for _ in 1 2 3 4 5 6 7 8; do
    rc=0; h=$(FERRYX_BUILD_OS=linux FERRYX_BUILD_NO_CLOUD=1 FERRYX_BUILD_OWNER_PID=$$ "$PICK" 2>>"$out/run.log") || rc=$?
    [ "$rc" = 0 ] || break
    picked+=("$h")
    t=$(roster_target "$h")
    if [ -n "$t" ] && [ "$(ssh -o BatchMode=yes -o ConnectTimeout=10 "$t" uname -s 2>/dev/null)" = Linux ]; then
      harness_host=$h harness_target=$t
      break
    fi
    unsuitable+=("$h")
  done
  # Unsuitable picks were held only so the picker would offer the next host.
  if [ "${#unsuitable[@]}" -gt 0 ]; then
    release_hosts "${unsuitable[@]}"
    picked=(${harness_host:+"$harness_host"})
  fi
  [ -n "$harness_host" ] || fail 3 "no idle ssh-unix Linux build host to run the harness on"
fi
log "harness host: $harness_host ($harness_target)"

identity=$(ssh -G "$VPS" | awk '$1=="identityfile" {print $2; exit}')
identity=${identity/#\~/$HOME}
vps_addr=$(ssh -G "$VPS" | awk '$1=="user" {u=$2} $1=="hostname" {h=$2} END {print u "@" h}')
vps_ip=${vps_addr#*@}
eval "$(ssh-agent -s -t 14400)" >/dev/null
agent_pid=$SSH_AGENT_PID
ssh-add -q "$identity" 2>>"$out/run.log" || fail 1 "cannot load $identity into the run's ssh agent"

token=$(od -An -N24 -tx1 /dev/urandom | tr -d ' \n')
remote_run=$(ssh -o BatchMode=yes "$harness_target" 'd=$HOME/code/ferryx-wt/.evidence/relay-perf-wave2/run-$(date +%Y%m%d%H%M%S)-$$; mkdir -p "$d" && echo "$d"')
printf '%s\n' "$token" | ssh -o BatchMode=yes "$harness_target" "umask 077; cat > '$remote_run/token'"

ssh -o BatchMode=yes "$harness_target" "cat > '$remote_run/harness.sh'" <<'HARNESS'
set -euo pipefail
phase=$1 RUN=$2 rev=$3 label=$4
cd "$RUN"
log() { printf '%s %s\n' "$(date -u +%FT%TZ)" "$*"; }
C=$HOME/code/ferryx T=$HOME/code/ferryx-wt LPORT=18443 W='' pids=()
# Task-private cargo dirs: other lanes may build on this host at the same time.
TARGET=$T/.target-rpw2-1-$$ BUILD_DIR=$T/.build-rpw2-1-$$
cleanup() {
  local rc=$?
  for p in "${pids[@]}"; do kill "$p" 2>/dev/null || true; done
  wait 2>/dev/null || true
  if [ -n "$W" ]; then git -C "$C" worktree remove --force "$W" || true; git -C "$C" worktree prune || true; fi
  rm -rf "$TARGET" "$BUILD_DIR"
  [ "$phase" = build ] && [ "$rc" = 0 ] || rm -f token relay_perf
  exit "$rc"
}
trap cleanup EXIT

if [ "$phase" = build ]; then
export PATH=$HOME/.cargo/bin:$PATH
# Every Ferryx build compiles through sccache (AGENTS.md; build-remote.sh sets hosts up).
fx_scc_env=$(sh "$HOME/.local/bin/sccache-wrap" --fx-env) || { log "sccache is not set up on this host: run any scripts/build-remote.sh command on it first"; exit 1; }
eval "$fx_scc_env"
log "building the harness at $rev"
[ -d "$C/.git" ] || git clone -q https://github.com/Indosaram/ferryx "$C"
W=$T/relay-perf-$label-$(date +%Y%m%d)-$$
git -C "$C" fetch -q origin "$rev"
git -C "$C" worktree add -q --detach "$W" FETCH_HEAD
harness_commit=$(git -C "$W" rev-parse HEAD)
if ! (cd "$W" && git -c protocol.file.allow=always submodule update --init -q src-tauri/vendor/ghostty && cd src-tauri \
      && CARGO_TARGET_DIR=$TARGET CARGO_BUILD_BUILD_DIR=$BUILD_DIR cargo build --release --example relay_perf --no-default-features --features server) >build.log 2>&1; then
  tail -40 build.log; log "harness build failed"; exit 1
fi
cp "$TARGET/release/examples/relay_perf" ./relay_perf
git -C "$C" worktree remove --force "$W"; git -C "$C" worktree prune; W=''
rm -rf "$TARGET" "$BUILD_DIR"
echo "$harness_commit" >harness-commit.txt
log "harness $harness_commit built"
exit 0
fi

vps_addr=$5 vps_ip=$6 relay_pid=$7 port=$8 cport=$9 runs_m1=${10} runs_m2=${11} m2_secs=${12} machine=${13}
advertise=${14} relay_sha=${15} relay_bin=${16} relay_clk=${17} truncated=${18:-0} gateway=${19:-0}
harness_commit=$(cat harness-commit.txt)

if command -v nc >/dev/null 2>&1; then
  outside="nc -z -w 3 $vps_ip $port"; ext=0; nc -z -w 3 "$vps_ip" "$port" >outside.out 2>&1 || ext=$?
else
  outside="bash /dev/tcp/$vps_ip/$port (nc not installed)"; ext=0
  timeout 5 bash -c "exec 3<>/dev/tcp/$vps_ip/$port" >outside.out 2>&1 || ext=$?
fi
{ echo "\$ $outside   # from $(uname -n)"; cat outside.out; echo "exit $ext"; } >outside-reachability.txt
cat outside-reachability.txt
[ "$ext" != 0 ] || { log "staging port $port is reachable from outside; refusing to measure"; exit 4; }

ssh -N -o BatchMode=yes -o ExitOnForwardFailure=yes -o StrictHostKeyChecking=accept-new -o ServerAliveInterval=15 \
  -L "127.0.0.1:$LPORT:127.0.0.1:$cport" "$vps_addr" </dev/null 2>tunnel.err &
pids+=($!)
relay=http://127.0.0.1:$LPORT
./relay_perf probe --relay "$relay" --timeout-secs 15 || { rc=$?; cat tunnel.err; exit "$rc"; }

ws_flag=(); [ "$advertise" = 1 ] && ws_flag=(--advertise-ws-bridge)
[ "$gateway" = 1 ] && ws_flag+=(--gateway-thread)
./relay_perf daemon --relay "$relay" --machine-id "$machine" --token-file token "${ws_flag[@]}" \
  >daemon.out 2>daemon.err &
dpid=$!
pids+=("$dpid")
if ! timeout 30 bash -c "until grep -qx READY daemon.out; do kill -0 $dpid 2>/dev/null || exit 1; sleep 0.1; done"; then
  rc=0; wait "$dpid" || rc=$?
  cat daemon.err
  exit $(( rc ? rc : 1 ))
fi
log "harness daemon $dpid attached to the staging relay"

cat >relay-sampler.sh <<'SAMPLER'
pid=$1
while [ -r "/proc/$pid/stat" ]; do
  read -r -a f <"/proc/$pid/stat"
  echo "$((f[13] + f[14])) $(awk '/^VmRSS:/ {r=$2} /^VmHWM:/ {h=$2} END {print r, h}' "/proc/$pid/status")"
  sleep 0.2
done
SAMPLER
# Each relay sample is stamped with this host's receive time, so every window uses one clock.
ssh -o BatchMode=yes "$vps_addr" "timeout 7200 bash -s -- $relay_pid" <relay-sampler.sh 2>relay-sampler.err \
  > >(while IFS= read -r line; do printf '%s %s\n' "$(date +%s%3N)" "$line"; done >relay-samples.txt) &
pids+=($!)
sample_daemon() {
  local now f g s line gw
  while kill -0 "$dpid" 2>/dev/null; do
    now=$(date +%s%3N)
    read -r -a f <"/proc/$dpid/stat"
    # utime+stime of the --gateway-thread gateway (0 without it); fields after "comm) " start
    # at stat field 3, so utime and stime are [11] and [12].
    gw=0
    for s in /proc/"$dpid"/task/*/stat; do
      read -r line <"$s" 2>/dev/null || continue
      case "$line" in *" (relay-perf-gw) "*) read -r -a g <<<"${line##*) }"; gw=$((gw + g[11] + g[12])) ;; esac
    done
    echo "$now $((f[13] + f[14])) $(awk '/^VmRSS:/ {r=$2} /^VmHWM:/ {h=$2} END {print r, h}' "/proc/$dpid/status") $gw" >>daemon-samples.txt
    ss -Htinp "( dport = :$LPORT )" 2>/dev/null | awk -v now="$now" -v owner="pid=$dpid," '
      $0 !~ /^[ \t]/ { keep = index($0, owner) > 0; n = split($4, a, ":"); port = a[n]; next }
      keep {
        acked = 0; received = 0
        for (i = 1; i <= NF; i++) {
          if ($i ~ /^bytes_acked:/) { sub(/^bytes_acked:/, "", $i); acked = $i }
          else if ($i ~ /^bytes_received:/) { sub(/^bytes_received:/, "", $i); received = $i }
        }
        print now, port, acked, received; keep = 0
      }' >>socket-samples.txt
    sleep 0.2
  done
}
sample_daemon &
pids+=($!)
# Measure only once both samplers report: the relay sampler starts over ssh and can take longer
# than any fixed warm-up, and a run without relay samples has nothing to compare.
if ! timeout 60 bash -c 'until [ -s relay-samples.txt ] && [ -s daemon-samples.txt ]; do sleep 0.1; done'; then
  log "samplers did not report within 60 s"; cat relay-sampler.err; exit 1
fi

common=(--relay "$relay" --machine-id "$machine" --token-file token --out client.jsonl)
log "M1 identity x$runs_m1"
./relay_perf m1 "${common[@]}" --framing identity --runs "$runs_m1"
log "M1 chunked x$runs_m1"
./relay_perf m1 "${common[@]}" --framing chunked --runs "$runs_m1"
if [ "$truncated" = 1 ]; then
  log "truncated body check"
  ./relay_perf truncated --relay "$relay" --machine-id "$machine" --token-file token --out truncated.jsonl \
    || log "truncated check failed (exit $?); see truncated.jsonl"
fi
log "M2 x$runs_m2 (${m2_secs}s each)"
./relay_perf m2 "${common[@]}" --runs "$runs_m2" --secs "$m2_secs"
[ -s relay-samples.txt ] || { log "no relay samples were recorded"; cat relay-sampler.err; exit 1; }
[ -s socket-samples.txt ] || { log "no daemon socket samples were recorded"; exit 1; }

cat >meta.json <<META
{"label":"$label","relayBin":"$relay_bin","relaySha256":"$relay_sha","relayPid":$relay_pid,
 "stagingPort":$port,"connectPort":$cport,"relayMode":"legacy token, FERRYX_DEPLOYMENT_MODE=selfhost, FERRYX_RELAY_REQUIRE_E2E=0, plain HTTP",
 "harnessHost":"$(uname -n)","harnessKernel":"$(uname -sr)","harnessRev":"$rev","harnessCommit":"$harness_commit",
 "advertiseWsBridge":$advertise,"gatewayThread":$gateway,"m1Runs":$runs_m1,"m2Runs":$runs_m2,"m2Secs":$m2_secs,
 "m2BytesPerSec":2097152,"m2MsgBytes":1024,"m2ProbeHz":10,"m2Direction":"host to browser (terminal output)",
 "sampler":"/proc/<pid>/stat utime+stime and /proc/<pid>/status VmRSS/VmHWM every 200 ms; pidstat is not installed on the relay host",
 "relayClock":"each relay sample is stamped with the harness host's receive time",
 "wanBytes":"ss -ti bytes_acked+bytes_received of the harness daemon's sockets to the forwarded relay port (no TLS on staging)",
 "outsideReachability":"$outside exit $ext"}
META
./relay_perf summarize --label "$label" --client client.jsonl --relay-samples relay-samples.txt \
  --daemon-samples daemon-samples.txt --socket-samples socket-samples.txt --relay-clk-tck "$relay_clk" \
  --daemon-clk-tck "$(getconf CLK_TCK)" --m1-runs "$runs_m1" --m2-runs "$runs_m2" --meta meta.json --out "$label.json"
log "summary written"
HARNESS
ssh -A -o BatchMode=yes "$harness_target" bash -l "$remote_run/harness.sh" build "$remote_run" "$rev" "$label" \
  </dev/null >>"$out/harness.log" 2>&1 || fail 1 "harness build failed on $harness_host; see $out/harness.log"

relay_sha=$(vps "sudo -n sha256sum '$relay_bin'" | awk '{print $1}')
relay_clk=$(vps 'getconf CLK_TCK')
{
  echo "## isolation $(date -u +%FT%TZ)"
  echo "relay binary: $relay_bin sha256=$relay_sha"
  echo "\$ sudo iptables -C $rule"
  vps "sudo -n iptables -C $rule" 2>&1 && echo "exit 0 (already present)" || echo "exit $? (absent; inserting)"
} >>"$out/isolation.txt"
if ! vps "sudo -n iptables -C $rule" 2>/dev/null; then
  rule_inserted=1
  vps "sudo -n iptables -I $rule" || fail 1 "cannot insert the iptables DROP rule for port $port"
fi
{
  echo "\$ sudo iptables -C $rule"
  vps "sudo -n iptables -C $rule" 2>&1; echo "exit $?"
  echo "\$ sudo iptables -S INPUT"
  vps 'sudo -n iptables -S INPUT'
} >>"$out/isolation.txt" 2>&1
vps "sudo -n iptables -C $rule" 2>/dev/null || fail 1 "iptables DROP rule for port $port is not in place"

staging=1
staging_epoch=$(( $(date +%s) - 5 ))
printf 'FERRYX_RELAY_MACHINE_TOKENS=%s\n' "$token" | vps "set -e
  sudo -n install -d -o ferryx -g ferryx -m 700 ${PERF_DIR%/*} $PERF_DIR $PERF_DIR/home $PERF_DIR/account
  sudo -n -u ferryx sh -c 'umask 077; cat > $PERF_DIR/token.env'
  $AS_FERRYX systemd-run --user --quiet --collect --unit $UNIT \
    -p EnvironmentFile=$PERF_DIR/token.env \
    --setenv=HOME=$PERF_DIR/home \
    --setenv=FERRYX_ACCOUNT_DATA_DIR=$PERF_DIR/account \
    --setenv=FERRYX_RELAY_KEY_FILE=$PERF_DIR/machine_keys.json \
    --setenv=FERRYX_RELAY_PORT=$port \
    --setenv=FERRYX_DEPLOYMENT_MODE=selfhost \
    --setenv=FERRYX_RELAY_REQUIRE_E2E=0 \
    --setenv=MALLOC_ARENA_MAX=2 \
    --setenv=RUST_LOG=$RELAY_LOG \
    '$relay_bin'" || fail 1 "cannot start the staging unit $UNIT"
if ! vps "for i in \$(seq 1 75); do [ -n \"\$(sudo -n ss -Htln 'sport = :$port')\" ] && exit 0; sleep 0.2; done; exit 1"; then
  vps "sudo -n journalctl _SYSTEMD_USER_UNIT=$UNIT.service -n 30 --no-pager" >>"$out/run.log" 2>&1 || true
  fail 1 "staging relay did not listen on $port within 15s"
fi
relay_pid=$(vps "$AS_FERRYX systemctl --user show -p MainPID --value $UNIT")
case "$relay_pid" in ''|0|*[!0-9]*) fail 1 "staging unit has no main pid" ;; esac
log "staging relay up: pid $relay_pid, port $port, binary $relay_bin ($relay_sha)"

harness_rc=0
ssh -A -o BatchMode=yes "$harness_target" bash -l "$remote_run/harness.sh" measure "$remote_run" "$rev" "$label" \
  "$vps_addr" "$vps_ip" "$relay_pid" "$port" "$connect_port" "$runs_m1" "$runs_m2" "$m2_secs" "$MACHINE_ID" \
  "$advertise" "$relay_sha" "$relay_bin" "$relay_clk" "$truncated" "$split" </dev/null >>"$out/harness.log" 2>&1 || harness_rc=$?

ssh -o BatchMode=yes "$harness_target" "rm -f '$remote_run/token' '$remote_run/relay_perf'; tar -C '$remote_run' -czf - ." \
  | tar -xzf - -C "$out/raw" || log "could not copy the raw results back from $harness_host"
ssh -o BatchMode=yes "$harness_target" "rm -rf '$remote_run'" && remote_run=''
if [ "$harness_rc" != 0 ]; then
  grep -h 'relay not reachable' "$out/harness.log" >&2 || true
  fail "$harness_rc" "harness run exited $harness_rc; see $out/harness.log"
fi
[ -s "$out/raw/$label.json" ] || fail 1 "harness finished without $label.json"
fetch_journal
bridged=$(grep -c 'relay browser bridge opened ws_bridge=true' "$out/relay-journal.txt" || true)
duplex=$(grep -c 'relay browser bridge opened ws_bridge=false' "$out/relay-journal.txt" || true)
effective=false
[ "$bridged" -gt 0 ] && [ "$duplex" = 0 ] && effective=true
jq --argjson bridged "$bridged" --argjson duplex "$duplex" --argjson effective "$effective" \
  --argjson runs "$runs_m2" --arg pid "$relay_pid" --arg log "$RELAY_LOG" \
  '.meta.wsBridgeEffective = $effective
   | .meta.relayRustLog = $log
   | .meta.bridgePaths = {wsBridge: $bridged, duplex: $duplex, m2Runs: $runs,
       source: ("relay-journal.txt, relay_server debug lines of pid " + $pid)}' \
  "$out/raw/$label.json" >"$out/$label.json.partial" || fail 1 "cannot add the bridge paths to $label.json"
rm "$out/raw/$label.json"
mv "$out/$label.json.partial" "$out/$label.json"
log "bridge paths from the relay journal: ws_bridge=true $bridged, ws_bridge=false $duplex (m2 runs $runs_m2)"
log "done: $out/$label.json"
