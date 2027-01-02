#!/usr/bin/env bash
# Pick one idle build host and claim it for a live owner process.
#   scripts/build-remote.sh <slug> -- <command...>   # the normal way: picks, runs, releases
#   FERRYX_BUILD_OWNER_PID=<pid> scripts/pick-build-host.sh   # claim held while <pid> is alive
#   FERRYX_BUILD_OWNER_PID=<pid> scripts/pick-build-host.sh --release <host>   # end it early
# A claim always names its owner pid and ends when that process exits, so a host is never
# held by a claim nobody can account for. A host whose remote command outlived its driver
# is seen through that command's heartbeat on the host (fx_remote_run_script), not
# through a lease. Leases (`until <epoch>`) are only read, for claims an older picker
# wrote; `--release <host> --lease <epoch>` still ends one of those.
# A roster line with `slots=<n>` takes up to n claims at once; stdout is still the host
# name alone, stderr names the slot, and --release finds the caller's own slot.
# Two optional filters narrow the roster before any claim or idle check:
#   FERRYX_BUILD_OS=linux|darwin|windows (or `--os <os>` as the first argument; win32 is
#     accepted for windows)   only lines running that OS: a line's `os=` field,
#     else its transport (ssh-darwin, ssh-win32, ssh-unix/instabox/cloud/codespace = linux), else for a
#     relay line `uname -s` asked through `ferryx-cli exec`. A line whose OS stays unknown
#     (unknown transport, failed probe) is skipped. Unset, every line is a candidate.
#   FERRYX_BUILD_NO_CLOUD=1   cloud lines are skipped (boxes are small and Linux only).
#   FERRYX_BUILD_NO_METERED=1   instabox and codespace lines are skipped, for unattended runs.
#   FERRYX_BUILD_RAM_FLOOR_GB=<n>   the least free RAM this job needs. A roster floor may raise
#     it, never lower it; cloud lines are skipped because a box's RAM is not probed.
#   FERRYX_BUILD_RELAY_PROBE_TIMEOUT=<secs>   timeout in seconds (1..3600, default 30) for
#     relay resources, OS, and build-count probes (cold relay tunnels over VPN can take >12 s).
#   FERRYX_BUILD_ONLY_HOST=<name>   for tests: consider only that roster line. It is still
#     probed, filtered and claimed like any other.
set -u
HERE=$(cd "$(dirname "$0")" && pwd)
. "$HERE/lib/build-host-claims.sh" || { echo "picker: claim library missing: $HERE/lib/build-host-claims.sh" >&2; exit 2; }
# The revision the local daemon's handshake must name: DAEMON_PROTOCOL_VERSION in
# crates/ferryx-daemon-client/src/daemon/protocol.rs. Change both together.
FX_DAEMON_PROTOCOL_VERSION=6
MIN_FREE_GB=${MIN_FREE_GB:-8}
MIN_DISK_GB=${MIN_DISK_GB:-15}
MAX_LOAD_PER_CORE=${MAX_LOAD_PER_CORE:-0.5}
tmo() { local t=$1; shift; perl -e 'alarm shift; exec @ARGV' "$t" "$@"; }
LOCKDIR=$(fx_lockdir); mkdir -p "$LOCKDIR" || { echo "picker: cannot create lock dir $LOCKDIR" >&2; exit 2; }
HOSTS_FILE=${FERRYX_BUILD_HOSTS_FILE:-$HOME/.config/ferryx/build-hosts}

if [ "${1:-}" = "--release" ]; then
  [ -n "${2:-}" ] || { echo "usage: $0 --release <host> [--lease <epoch>]" >&2; exit 2; }
  fx_valid_host "$2" || { echo "picker: cannot release '$2': not a usable host name" >&2; exit 2; }
  owner=${FERRYX_BUILD_OWNER_PID:-}; lease=
  if [ "${3:-}" = "--lease" ]; then
    case "${4:-}" in ''|*[!0-9]*) echo "usage: $0 --release <host> --lease <epoch>" >&2; exit 2 ;; esac
    owner=; lease=$4
  fi
  rc=0; fx_claim_release_host "$2" "$owner" "$lease" || rc=$?
  case "$rc" in
    0) exit 0 ;;
    5) slots=$(fx_claim_names "$2" | grep -vxF "$2" | tr '\n' ' ')
       echo "picker: refusing to release $2: the claim is live and not this caller's (claim: $(cat "$LOCKDIR/$2" 2>/dev/null))${slots:+ (slot claims: ${slots% })}; a lease is released with --lease <epoch> as printed when it was taken, a pid claim with its FERRYX_BUILD_OWNER_PID" >&2; exit 5 ;;
    *) echo "picker: cannot release '$2': the claim could not be removed" >&2; exit 1 ;;
  esac
fi
WANT_OS=${FERRYX_BUILD_OS:-}
if [ "${1:-}" = "--os" ]; then
  # An explicit empty value is a usage error, never a silently disabled filter.
  [ $# -eq 2 ] && [ -n "$2" ] || { echo "usage: $0 --os <linux|darwin|windows>" >&2; exit 2; }
  WANT_OS=$2
fi
[ "$WANT_OS" != win32 ] || WANT_OS=windows
case "$WANT_OS" in
  ''|linux|darwin|windows) ;;
  *) echo "picker: FERRYX_BUILD_OS/--os must be linux, darwin or windows (got '$WANT_OS')" >&2; exit 2 ;;
esac
OWNER=${FERRYX_BUILD_OWNER_PID:-}
case "$OWNER" in ''|*[!0-9]*) OWNER="" ;; esac
[ "${OWNER:-0}" -gt 0 ] 2>/dev/null || OWNER=""
fx_pid_alive "$OWNER" || {
  echo "picker: a claim needs a live owner process; run the build with scripts/build-remote.sh <slug> -- <command...>, or set FERRYX_BUILD_OWNER_PID to the live pid that drives it and holds the host until it exits" >&2
  exit 2
}
NO_CLOUD=${FERRYX_BUILD_NO_CLOUD:-}
NO_METERED=${FERRYX_BUILD_NO_METERED:-}
RAM_FLOOR=${FERRYX_BUILD_RAM_FLOOR_GB:-0}
case "$RAM_FLOOR" in *[!0-9]*) echo "picker: FERRYX_BUILD_RAM_FLOOR_GB must be a whole number of GB (got '$RAM_FLOOR')" >&2; exit 2 ;; esac
RELAY_PROBE_TIMEOUT=${FERRYX_BUILD_RELAY_PROBE_TIMEOUT:-30}
case "$RELAY_PROBE_TIMEOUT" in
  ''|*[!0-9]*|0*|[0-9][0-9][0-9][0-9][0-9]*)
    echo "picker: FERRYX_BUILD_RELAY_PROBE_TIMEOUT must be a positive integer in 1..3600 (got '$RELAY_PROBE_TIMEOUT')" >&2
    exit 2 ;;
esac
if [ "$RELAY_PROBE_TIMEOUT" -gt 3600 ]; then
  echo "picker: FERRYX_BUILD_RELAY_PROBE_TIMEOUT must be a positive integer in 1..3600 (got '$RELAY_PROBE_TIMEOUT')" >&2
  exit 2
fi
ONLY_HOST=${FERRYX_BUILD_ONLY_HOST:-}; only_seen=0

# relay_os <cli> <target>: the OS of a relay host, asked through the same `ferryx-cli exec`
# channel build-remote.sh runs commands on, with the same ferryx-cli and host name it uses.
# Prints nothing when the host cannot be asked.
relay_os() {
  fx_uname_os "$(tmo "$RELAY_PROBE_TIMEOUT" "$1" exec --host "$2" -n -- /bin/sh -c 'uname -s' </dev/null 2>/dev/null | tr -d '\r' | tail -1)"
}

# relay_builds <cli> <target> <platform>: how many cargo/rustc/zig processes run on a relay
# host, asked through `ferryx-cli exec` because the resources call lists no processes.
# Prints `?` when the host cannot be asked (no execV1), which keeps it from reading as idle.
relay_builds() {
  local n
  case "$3" in
    windows) n=$(tmo "$RELAY_PROBE_TIMEOUT" "$1" exec --host "$2" -n -- powershell -NoProfile -NonInteractive -Command '@(Get-Process -Name cargo,rustc,zig -ErrorAction SilentlyContinue).Count' </dev/null 2>/dev/null) ;;
    *) n=$(tmo "$RELAY_PROBE_TIMEOUT" "$1" exec --host "$2" -n -- /bin/sh -c 'pgrep -x "cargo|rustc|zig" | wc -l' </dev/null 2>/dev/null) ;;
  esac || n=
  n=$(printf '%s' "$n" | tr -d '\r ' | tail -1)
  case "$n" in ''|*[!0-9]*) n='?' ;; esac
  printf '%s\n' "$n"
}

# relay_probe_line <cli> <target>: turns the relay resources line on stdin
# (<cores> <load> <freeRAM> <freeDisk> <runs> <platform>) into a probe line, with the
# build count from relay_builds. Prints nothing when the resources call failed.
relay_probe_line() {
  local pc pl pm pd pr pp
  read -r pc pl pm pd pr pp || return 1
  [ -n "${pp:-}" ] || return 1
  echo "$pc $pl $pm $pd $(relay_builds "$1" "$2" "$pp") $pr"
}

# A full temp dir fails every mktemp, so the probe reports such a host as having no free disk. On
# Linux build-remote.sh moves a run's temporary files to the home disk; only the sccache setup and the
# heartbeat still use /tmp there, and 32 MB is enough for them. Elsewhere a run needs 256 MB.
PROBE_UNIX='c=$(nproc 2>/dev/null || sysctl -n hw.ncpu); l=$(uptime | sed "s/.*load average[s]*: *//; s/[ ,].*//"); 
if [ "$(uname)" = Darwin ]; then m=$(vm_stat | awk "/page size/{p=\$8} /Pages free|Pages inactive/{s+=\$NF} END{printf \"%d\", s*p/1073741824}"); else m=$(awk "/MemAvailable/{printf \"%d\", \$2/1048576}" /proc/meminfo); fi;
d=$(df -k ~ | awk "NR==2{printf \"%d\", \$4/1048576}"); tf=$(df -k "${TMPDIR:-/tmp}" 2>/dev/null | awk "NR==2{printf \"%d\", \$4/1024}"); tn=256; [ "$(uname)" != Linux ] || [ -n "${TMPDIR:-}" ] || tn=32; [ "${tf:-0}" -ge "$tn" ] || d=0; b=$(pgrep -x -c "cargo|rustc|zig" 2>/dev/null) || b=$(pgrep -x "cargo|rustc|zig" | wc -l | tr -d " ");
n=$(date +%s); r=; for f in $(ls '"$FX_RUN_DIR"' 2>/dev/null); do t=$(cat '"$FX_RUN_DIR"'/$f 2>/dev/null); case "$t" in ""|*[!0-9]*) continue ;; esac; if [ $((n - t)) -lt '"$FX_RUN_FRESH"' ]; then r="$r$f,"; else rm -f '"$FX_RUN_DIR"'/$f; fi; done;
echo "$c $l $m $d $b ${r:--}"'

probe() {
  # <transport> <target> <host> <slots> <cli> <machine>. The roster lives in HOSTS_FILE, outside the
  # repo: it is one person's infrastructure, not part of the product.
  # Prints: <cores> <load> <freeRAM> <freeDisk> <builds> <runs> [headroom], where <runs> is
  # the comma-terminated list of claim names with a fresh heartbeat on the host, or `-`.
  # <load> or <builds> is `?` when the host cannot report it.
  case "$1" in
    ssh-unix)   tmo 12 ssh -n -o ConnectTimeout=5 -o BatchMode=yes -o ClearAllForwardings=yes "$2" "$PROBE_UNIX" 2>/dev/null ;;
    ssh-darwin) tmo 12 ssh -n -o ConnectTimeout=5 -o BatchMode=yes -o ClearAllForwardings=yes "$2" "zsh -lc '$PROBE_UNIX'" 2>/dev/null ;;
    ssh-win32)
      # Windows has no /proc and no uptime load field, so the numbers come from
      # PowerShell. It is fed on stdin: the remote COMSPEC may be pwsh (so a
      # one-line -Command string is re-parsed and mangled) and -EncodedCommand
      # would bury a base64 blob in this script. stdin needs neither. `-Command -`
      # only runs a line once the next one arrives, so the script ends with a blank
      # line: without it the final Write-Output never runs and the host reads as unreachable.
      tmo 40 ssh -o ConnectTimeout=8 -o BatchMode=yes -T "$2" "powershell -NoProfile -NonInteractive -Command -" 2>/dev/null <<'PWSH' | tr -d '\r' | tail -1
$ProgressPreference='SilentlyContinue'
$c=[int](Get-CimInstance Win32_ComputerSystem).NumberOfLogicalProcessors
$cpu=(Get-CimInstance Win32_Processor|Measure-Object -Property LoadPercentage -Average).Average
$l=[math]::Round($c*[double]$cpu/100,2)
$m=[int]((Get-CimInstance Win32_PerfFormattedData_PerfOS_Memory).AvailableMBytes/1024)
$d=[int]((Get-PSDrive C).Free/1GB)
$b=@(Get-Process -Name cargo,rustc,zig -ErrorAction SilentlyContinue).Count
# Git Bash's /tmp is %TEMP%, so this is the directory fx_remote_run_script writes; 90 is
# FX_RUN_FRESH (this heredoc is quoted, so it cannot expand it).
$rd=Join-Path $env:TEMP 'ferryx-build-runs'
$now=[DateTimeOffset]::UtcNow.ToUnixTimeSeconds()
$r=''
if (Test-Path $rd) {
  Get-ChildItem -File $rd | Where-Object { -not $_.Name.StartsWith('.') } | ForEach-Object {
    $t="$(Get-Content -Raw $_.FullName -ErrorAction SilentlyContinue)".Trim()
    if ($t -match '^\d+$') {
      if ($now - [int64]$t -lt 90) { $r += $_.Name + ',' } else { Remove-Item -Force $_.FullName -ErrorAction SilentlyContinue }
    }
  }
}

# `-Command -` reads stdin line by line and runs a multi-line block only once a blank
# line ends it; without the blank line above, nothing after the block ever runs.
if (-not $r) { $r='-' }
Write-Output "$c $l $m $d $b $r"

PWSH
      ;;
    codespace)
      # A running codespace is probed like any ssh host. A stopped or not-yet-created one has
      # nothing running and the whole machine free, so its line comes from the machine type
      # ($6) without starting it: only build-remote.sh starts (or creates) it.
      cs=$(fx_codespace_lookup "$2" "$3")
      if [ "${cs#* }" = Available ]; then
        tmo 60 gh codespace ssh -c "${cs%% *}" -- "$PROBE_UNIX" </dev/null 2>/dev/null | tail -1
      else
        tmo 20 gh api "repos/$2/codespaces/machines" \
          -q ".machines[] | select(.name == \"$6\") | \"\(.cpus) 0 \(.memory_in_bytes / 1073741824 | floor) \(.storage_in_bytes / 1073741824 | floor) 0 -\"" 2>/dev/null
      fi
      ;;
    instabox)   tmo 40 instabox exec "$2" -- 'echo "$(nproc) $(cut -d" " -f1 /proc/loadavg) $(awk "/MemAvailable/{printf \"%d\",\$2/1048576}" /proc/meminfo) $(df -k /data | awk "NR==2{printf \"%d\",\$4/1048576}") $(pgrep -x -c "cargo|rustc|zig")"' 2>/dev/null | tail -1 ;;
    salad)
      k=$(python3 -c 'import json,sys;print(json.load(open(sys.argv[1]))["api_key"])' "$HOME/.config/salad/credentials.json" 2>/dev/null) || return 1
      [ -n "$k" ] || return 1
      r=$(tmo 15 curl -s -H "Salad-Api-Key: $k" -H 'Accept: application/json' "https://api.salad.com/api/public/organizations/$2/quotas" 2>/dev/null) || return 1
      q=$(printf '%s' "$r" | sed -n 's/.*"container_replicas_quota":\([0-9]*\).*/\1/p')
      u=$(printf '%s' "$r" | sed -n 's/.*"container_replicas_used":\([0-9]*\).*/\1/p')
      [ -n "$q" ] && [ -n "$u" ] || return 1
      echo "0 0 0 $((q - u)) 1 - headroom"
      ;;
    relay|ferryx-relay)
      tmo "$((10#$RELAY_PROBE_TIMEOUT + 5))" python3 - "$2" "$3" "$4" "$FX_RUN_DIR" "$FX_RUN_FRESH" "$FX_DAEMON_PROTOCOL_VERSION" "$RELAY_PROBE_TIMEOUT" <<'PY' 2>/dev/null | relay_probe_line "$5" "$2"
import base64, json, os, socket, sys, time, uuid

target, claim, slots, run_dir, fresh = sys.argv[1], sys.argv[2], int(sys.argv[3]), sys.argv[4], int(sys.argv[5])
protocol, probe_timeout = int(sys.argv[6]), int(sys.argv[7])
rdir = os.environ.get("FERRYX_RUNTIME_DIR") or f"/tmp/ferryx-{os.getuid()}"
sock_path = os.path.join(rdir, "daemon.sock")
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.settimeout(probe_timeout)
s.connect(sock_path)
f = s.makefile("rw", encoding="utf-8")

def rpc(req):
    f.write(json.dumps(req) + "\n")
    f.flush()
    line = f.readline()
    if not line:
        raise RuntimeError("eof")
    return json.loads(line)

if rpc({"type": "handshake", "version": protocol, "token": None}).get("type") != "handshakeOk":
    sys.exit(1)
hosts = rpc({"type": "pairedHostList"}).get("hosts", [])
host = next(
    (h for h in hosts if target in (h.get("hostId"), h.get("displayLabel"), h.get("machineId"))),
    None,
)
if not host or not host.get("online") or host.get("authStatus") != "paired":
    sys.exit(1)
res = rpc({
    "type": "pairedHostOperation",
    "request": {"hostId": host["hostId"], "generation": host["generation"], "operation": {"kind": "resources"}},
})
if res.get("type") != "pairedHostOperationOk":
    sys.exit(1)
d = res["response"]["result"]["data"]
cores = int(d.get("cpuCount") or 0)
# Windows reports no load average; its CPU share times the cores is on the same scale (the
# ssh-win32 probe does the same). A host that reports neither has an unknown load.
load_avg, cpu_share = d.get("loadAverage1m"), d.get("cpuUtilization")
if load_avg is not None:
    load = f"{float(load_avg):.2f}"
elif cpu_share is not None and cores > 0:
    load = f"{float(cpu_share) * cores:.2f}"
else:
    load = "?"
mem_total = int(d.get("memoryTotalBytes") or 0)
mem_used = int(d.get("memoryUsedBytes") or 0)
free_ram = max(0, (mem_total - mem_used) // 1073741824)
free_disk = max(0, int(d.get("diskFreeBytes") or 0) // 1073741824)
# Heartbeats of commands build-remote.sh started here (fx_remote_run_script). A read that
# fails is a run that does not exist; the host clock wrote them, so a skew of a few
# seconds against this one is well inside the freshness window.
runs = ""
for k in range(1, slots + 1):
    name = claim if k == 1 else f"{claim}@{k}"
    rd = rpc({
        "type": "pairedHostOperation",
        "request": {"hostId": host["hostId"], "generation": host["generation"], "operation": {
            "kind": "fileRead",
            "request": {"requestId": str(uuid.uuid4()), "path": f"{run_dir}/{name}", "offset": 0, "length": 32, "copy": True},
        }},
    })
    if rd.get("type") != "pairedHostOperationOk":
        continue
    beat = base64.b64decode(rd["response"]["result"]["data"].get("data", "")).decode("ascii", "replace").strip()
    if beat.isdigit() and time.time() - int(beat) < fresh:
        runs += name + ","
print(f"{cores} {load} {free_ram} {free_disk} {runs or '-'} {d.get('platform') or 'unknown'}")
PY
      ;;
    *) return 1 ;;
  esac
}

best=""; best_score=999999; best_prio=-1; best_slots=1; best_runs=""
cloud_hosts=()
if [ ! -f "$HOSTS_FILE" ]; then
  echo "no build-host config at $HOSTS_FILE" >&2
  echo "create it with one host per line: <name> <transport> <target>" >&2
  exit 4
fi

while read -r h transport target f4 f5 _rest; do
  case "$h" in ''|'#'*) continue ;; esac
  [ -n "${target:-}" ] || { echo "$h: malformed line in $HOSTS_FILE" >&2; continue; }
  fx_valid_host "$h" || { echo "$h: invalid host name in $HOSTS_FILE" >&2; continue; }
  if [ -n "$ONLY_HOST" ]; then
    [ "$h" = "$ONLY_HOST" ] || continue
    only_seen=1
  fi

  # A roster line may end with its own free-disk and free-RAM floors. instabox
  # has a 20 GB /data and 7 GB of RAM in total, so the fleet defaults would
  # exclude it forever however much was cleaned: the floor belongs to the host.
  # Bare numbers take the floors positionally (disk, then RAM). A `priority=<n>`
  # field may appear anywhere in that tail: a higher priority beats a host that
  # is merely less loaded, so a preferred box is taken first whenever it is
  # genuinely idle. Equal priorities fall back to load, as before.
  #
  # The fields are `_rest` only: splitting them into separate read variables
  # would shift every floor past the fourth, and a roster line may repeat them
  # for clarity. `_rest` is never re-split by read, so it stays one field.
  fx_roster_fields ${f4:-} ${f5:-} ${_rest:-}
  md=$MD; mr=$MR; prio=$PRIO; nslots=$SLOTS; lram=$RAM_GB
  # MIN_FREE_GB may be 32.5 or 32G, so awk compares it, and only after +0: without that a value
  # with a unit is compared as text, where 9 is more than 32G.
  [ "$RAM_FLOOR" -eq 0 ] || mr=$(awk -v m="$mr" -v f="$RAM_FLOOR" 'BEGIN{print (m+0>f+0)?m+0:f}')
  if [ "$NO_CLOUD" = 1 ] && [ "$transport" = cloud ]; then
    echo "$h: cloud line skipped (FERRYX_BUILD_NO_CLOUD=1)" >&2
    continue
  fi
  if [ "$NO_METERED" = 1 ] && { [ "$transport" = instabox ] || [ "$transport" = codespace ]; }; then
    echo "$h: metered $transport line skipped (FERRYX_BUILD_NO_METERED=1)" >&2
    continue
  fi
  if [ "$RAM_FLOOR" -gt 0 ] && [ "$transport" = cloud ]; then
    # A cloud box's RAM is not probed; the roster's ram=<n> states it. A line with a big
    # enough stated RAM passes the floor; one without ram= is skipped as before.
    if [ -z "$lram" ]; then
      echo "$h: cloud line skipped (box RAM is not probed; add ram=<n> to the line; FERRYX_BUILD_RAM_FLOOR_GB=$RAM_FLOOR)" >&2
      continue
    fi
    if [ "$lram" -lt "$RAM_FLOOR" ]; then
      echo "$h: cloud line skipped (ram=${lram}G < floor ${RAM_FLOOR}G)" >&2
      continue
    fi
  fi
  # The OS filter: the cheap answers (os= field, transport) here, a relay probe only
  # once the host is known to have a free slot.
  los=$OS; [ -n "$los" ] || los=$(fx_transport_os "$transport")
  if [ -n "$WANT_OS" ]; then
    if [ -n "$los" ] && [ "$los" != "$WANT_OS" ]; then
      echo "$h: os $los, not $WANT_OS" >&2
      continue
    fi
    case "$los:$transport" in
      :relay|:ferryx-relay) ;;
      :*) echo "$h: OS of transport $transport is unknown; skipped (FERRYX_BUILD_OS=$WANT_OS)" >&2; continue ;;
    esac
  fi

  # A live or unreadable claim holds its slot; the host is a candidate while any
  # slot is free. `shared` records a live claim on a sibling slot: its build is what
  # the probe will see running, so it must not make the host look busy.
  lock="$LOCKDIR/$h"; held=0; shared=0; free=0; k=1
  while [ "$k" -le "$nslots" ]; do
    case $(fx_claim_state "$LOCKDIR/$(fx_claim_slot_name "$h" "$k")") in
      live) held=$((held+1)); shared=1 ;;
      malformed) held=$((held+1)) ;;
      *) [ "$free" = 0 ] && free=$k ;;
    esac
    k=$((k+1))
  done
  if [ "$free" = 0 ]; then
    if [ "$nslots" = 1 ]; then echo "$h: claimed ($(cat "$lock"))" >&2; else echo "$h: claimed (all $nslots slots)" >&2; fi
    continue
  fi
  # The ferryx-cli that drives this line, chosen as build-remote.sh chooses it: FERRYX_CLI,
  # else the line's cli=<path>, else ferryx-cli on PATH.
  lcli=ferryx-cli
  for tok in ${f4:-} ${f5:-} ${_rest:-}; do
    case "$tok" in cli=?*) lcli=${tok#cli=} ;; esac
  done
  lcli=${FERRYX_CLI:-$lcli}
  # A cloud line is a fresh sandbox per run, not a machine to probe: it is the fallback
  # taken below only when no real host is idle, and its slots cap concurrent boxes.
  if [ "$transport" = cloud ]; then
    cloud_hosts+=("$h $target $nslots $lcli")
    continue
  fi
  if [ -n "$WANT_OS" ] && [ -z "$los" ]; then
    los=$(relay_os "$lcli" "$target")
    if [ -z "$los" ]; then
      echo "$h: OS probe (uname -s via ferryx-cli exec) failed; skipped (FERRYX_BUILD_OS=$WANT_OS)" >&2
      continue
    fi
    if [ "$los" != "$WANT_OS" ]; then
      echo "$h: os $los, not $WANT_OS" >&2
      continue
    fi
  fi
  lmachine=$(fx_line_field machine "$FX_CODESPACE_MACHINE" ${f4:-} ${f5:-} ${_rest:-})
  read -r cores load ram disk busy runs extra < <(probe "$transport" "$target" "$h" "$nslots" "$lcli" "$lmachine") || true
  if [ -z "${cores:-}" ]; then echo "$h: unreachable" >&2; continue; fi
  if [ "${extra:-}" = headroom ]; then
    echo "$h: not a shell target (SaladCloud org; $disk of quota free) - listed for reference, never auto-picked" >&2
    unset cores load ram disk busy runs extra
    continue
  fi
  # A slot whose remote command is still beating on the host is in use whatever the local
  # claims say: its driver died or ran on another machine, and the run itself is the truth.
  free=0; held=0; k=1
  while [ "$k" -le "$nslots" ]; do
    name=$(fx_claim_slot_name "$h" "$k")
    st=$(fx_claim_state "$LOCKDIR/$name")
    case ",${runs:-}," in *",$name,"*) st=live ;; esac
    case "$st" in
      live) held=$((held+1)); shared=1 ;;
      malformed) held=$((held+1)) ;;
      *) [ "$free" = 0 ] && free=$k ;;
    esac
    k=$((k+1))
  done
  if [ "$free" = 0 ]; then
    echo "$h: busy (remote run still alive: ${runs%,})" >&2
    unset cores load ram disk busy runs extra
    continue
  fi
  # With a sibling slot live, the running cargo/rustc/zig are its build, and that one
  # build saturates every core, so neither the build count nor the load may gate a free
  # slot; the RAM and disk floors apply either way.
  # A load or build count the probe could not read (`?`) never passes those checks: an
  # unknown is not idle.
  sh=0; slotinfo=""; known=1
  [ "$shared" = 1 ] && sh=1
  [ "$nslots" -gt 1 ] && slotinfo=" slots=$held/$nslots"
  case "$load" in ''|*[!0-9.]*) known=0 ;; esac
  case "$busy" in ''|*[!0-9]*) known=0 ;; esac
  ok=$(awk -v c="$cores" -v l="$load" -v r="$ram" -v d="$disk" -v b="$busy" -v mr="$mr" -v md="$md" -v ml="$MAX_LOAD_PER_CORE" -v sh="$sh" -v k="$known" 'BEGIN{print (c>0 && r+0>=mr+0 && d+0>=md+0 && (sh==1 || (k==1 && l/c<ml && b==0)))?1:0}')
  echo "$h: cores=$cores load=$load freeRAM=${ram}G/min=${mr}G freeDisk=${disk}G/min=${md}G builds=$busy prio=$prio$slotinfo idle=$ok" >&2
  if [ "$ok" = 1 ]; then
    s=$(awk -v c="$cores" -v l="$load" 'BEGIN{printf "%d", l/c*1000}')

    # Both are metered (instabox credit, codespace core-hours from a monthly quota), so an
    # idle machine of the same priority always wins over them.
    case "$transport" in instabox|codespace) s=$((s+10000)) ;; esac
    if fx_roster_better "$prio" "$s" "$best_prio" "$best_score"; then
      best=$h; best_score=$s; best_prio=$prio; best_slots=$nslots; best_runs=${runs:-}
    fi
  fi
  unset cores load ram disk busy runs extra
done < "$HOSTS_FILE"

if [ -n "$ONLY_HOST" ] && [ "$only_seen" = 0 ]; then
  echo "picker: FERRYX_BUILD_ONLY_HOST=$ONLY_HOST names no line in $HOSTS_FILE" >&2
  exit 2
fi

# No idle machine: take the first cloud line (roster order) whose provider `ferryx-cli cloud`
# reports as configured. build-remote.sh creates the box and deletes it after the run.
if [ -z "$best" ] && [ "${#cloud_hosts[@]}" -gt 0 ]; then
  for line in "${cloud_hosts[@]}"; do
    read -r ch cprov cslots ccli <<<"$line"
    # A ferryx-cli from before the cloud dispatch fix reads `cloud exec` as a host named
    # "cloud", so build-remote.sh could create a box it can never run anything on.
    if tmo 60 "$ccli" cloud exec fx-capability-probe -- true 2>&1 | grep -q 'no paired host named cloud'; then
      echo "$ch: $ccli cannot run \`cloud exec\`; point the line's cli=<path> (or FERRYX_CLI) at a newer ferryx-cli" >&2
      continue
    fi
    providers=$(tmo 60 "$ccli" cloud providers --json 2>/dev/null || true)
    if [ "$cprov" = auto ] || printf '%s' "$providers" | grep -q "\"id\":\"$cprov\"[^}]*\"configured\":true"; then
      echo "$ch: no idle host; using a cloud sandbox on $cprov" >&2
      best=$ch; best_slots=$cslots; best_runs=""
      break
    fi
    echo "$ch: cloud provider $cprov is not configured in ferryx-cli" >&2
  done
fi

# The paid fallback costs money for a real build and is never a probe target.
if [ -z "$best" ]; then
  [ -z "$WANT_OS" ] || echo "no idle host with os $WANT_OS (FERRYX_BUILD_OS=$WANT_OS); wait and retry, never another OS" >&2
  cat >&2 <<'MSG'
no idle free host and no free cloud sandbox slot (roster lines `<name> cloud <provider> slots=<n>`).
Paid fallback, XenoBox macOS runners -> scripts/xenobox-gate.sh <slug> <rev> -- <command...>
  macOS only; prepaid Project-Maho wallet (box status), checked before every run.
Ask the user before spending on it.
MSG
  [ -z "$WANT_OS" ] || echo "(only $WANT_OS hosts were considered)" >&2
  exit 3
fi
# Slots are tried lowest first, so slot 1 - the name an older picker reads - is filled
# before any other; each attempt is the same hard-link acquire as a single-slot host. A
# slot whose remote run is still beating is skipped: that run is using it.
slot=0; k=1
while [ "$k" -le "$best_slots" ]; do
  name=$(fx_claim_slot_name "$best" "$k")
  case ",$best_runs," in *",$name,"*) k=$((k+1)); continue ;; esac
  arc=0; fx_claim_acquire "$name" "pid $OWNER" || arc=$?
  case "$arc" in
    0) slot=$k; break ;;
    2) ;;
    *) echo "$best: cannot write a claim in $LOCKDIR" >&2; exit 2 ;;
  esac
  k=$((k+1))
done
[ "$slot" != 0 ] || { echo "$best: claim taken by another session; retry" >&2; exit 3; }
[ "$best_slots" -gt 1 ] && echo "$best: claimed slot $slot of $best_slots ($LOCKDIR/$(fx_claim_slot_name "$best" "$slot"))" >&2
echo "$best"
