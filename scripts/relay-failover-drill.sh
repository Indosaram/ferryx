#!/usr/bin/env bash
# Failover drill on disposable processes: deploy, replicate, kill the primary, promote, let the
# old primary boot again, demote it, and fail back.
#
# Every step runs through the real scripts/relay-failover.mjs CLI with --apply, so the generated
# commands, unit files and host scripts are the ones production gets. Two directories stand in
# for the two hosts. Shims on PATH replace only what a build host cannot give:
#   ssh, scp    run the command locally, with system paths moved into that host's directory;
#               a powered-off host answers 255 like a real unreachable one
#   systemctl   runs the ExecStart, environment, conditions and drop-ins of the installed units
#   litestream  the pinned binary, with the generated S3 replica mapped to a local directory
#   curl        maps the hostname the relay was started for to its plain-HTTP local port
#   sudo, chown, install   no root
# The relay runs without TLS, because a certificate needs a public hostname. Timers do not fire;
# the drill starts the services they trigger.
#
# Usage: scripts/relay-failover-drill.sh --relay-bin <path> [--evidence-dir <dir>]
# Needs Linux, bun, curl, rsync and sqlite3. Takes about eight minutes, mostly waiting out the 120 s
# backup limit twice: once idle, where nothing may fail, and once with replication stopped.
set -euo pipefail
# The relay and daemons started here must not see this machine's own Ferryx settings.
fx_lib=$(cd "$(dirname "$0")/lib" && pwd)
. "$fx_lib/test-env.sh"
eval "$(fx_scrub_script "$fx_lib/test-inputs.txt")"

SCRIPTS="$(cd "$(dirname "$0")" && pwd)"
LITESTREAM_VERSION=0.3.13
RELAY_BIN=""
EVIDENCE_DIR=""
while [[ $# -gt 0 ]]; do
  case "$1" in
    --relay-bin) RELAY_BIN="$(realpath "$2")"; shift 2 ;;
    --evidence-dir) mkdir -p "$2"; EVIDENCE_DIR="$(realpath "$2")"; shift 2 ;;
    *) echo "unknown option: $1" >&2; exit 2 ;;
  esac
done
[[ -x "$RELAY_BIN" ]] || { echo "usage: $0 --relay-bin <path> [--evidence-dir <dir>]" >&2; exit 2; }
case "$(uname -s)-$(uname -m)" in
  Linux-x86_64) LS_ARCH=linux-amd64; LS_SHA=eb75a3de5cab03875cdae9f5f539e6aedadd66607003d9b1e7a9077948818ba0 ;;
  Linux-aarch64) LS_ARCH=linux-arm64; LS_SHA=9585f5a508516bd66af2b2376bab4de256a5ef8e2b73ec760559e679628f2d59 ;;
  *) echo "the drill needs Linux on x86_64 or aarch64" >&2; exit 2 ;;
esac

cd "$SCRIPTS/.."
DRILL="$(mktemp -d)"
SHIM="$DRILL/shim"
CONFIG="$DRILL/config.json"
FAILURES="$DRILL/failures.log"
REAL_CURL="$(command -v curl)"
REAL_INSTALL="$(command -v install)"
export DRILL RELAY_BIN REAL_CURL REAL_INSTALL
mkdir -p "$SHIM" "$DRILL/bin" "$DRILL/replica"

save_evidence() {
  [[ -n "$EVIDENCE_DIR" ]] || return 0
  cp "$FAILURES" "$DRILL"/*.out "$EVIDENCE_DIR/" 2>/dev/null || true
  for host in primary standby; do
    tail -n 200 "$DRILL/$host/run/"*.log > "$EVIDENCE_DIR/$host-services.log" 2>/dev/null || true
  done
}
cleanup() {
  local rc=$?
  set +e
  save_evidence
  cat "$DRILL"/*.pid "$DRILL"/*/run/*.pid 2>/dev/null | xargs -r kill -9 2>/dev/null
  chmod -R u+w "$DRILL/replica"
  rm -rf "$DRILL"
  exit "$rc"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

say() { echo "== drill: $*" >&2; }
die() { echo "drill failed: $*" >&2; exit 1; }

# until_ok <seconds> <what> <command...>: polls a condition up to a deadline.
until_ok() {
  local deadline=$((SECONDS + $1)) what="$2"
  shift 2
  until "$@" >/dev/null 2>&1; do
    ((SECONDS < deadline)) || die "timed out waiting for $what"
    sleep 0.2
  done
}

"$REAL_CURL" -fsSL -o "$DRILL/litestream.tar.gz" \
  "https://github.com/benbjohnson/litestream/releases/download/v$LITESTREAM_VERSION/litestream-v$LITESTREAM_VERSION-$LS_ARCH.tar.gz"
echo "$LS_SHA  $DRILL/litestream.tar.gz" | sha256sum -c - >&2
tar -xz -C "$DRILL/bin" -f "$DRILL/litestream.tar.gz" litestream

# ---- shims ----

cat > "$SHIM/lib.sh" <<'EOF'
# Moves the system paths a host command uses into that host's directory. A path that already
# points into the other host's directory comes from a command that one host sends to the other.
to_root() {
  sed -E -e "s#($DRILL/(primary|standby))?(/etc/|/usr/local/bin/ferryx-|/var/lib/ferryx-relay-tls-staged|/tmp/ferryx-relay)#$1\\3#g" \
    -e "s#/usr/local/bin/litestream#$DRILL/shim/litestream#g"
}

# power_off <host>: its processes die at once and ssh cannot connect any more.
power_off() {
  touch "$DRILL/$1.off"
  cat "$DRILL/$1/run/"*.pid 2>/dev/null | xargs -r kill -9 2>/dev/null || true
  rm -f "$DRILL/$1/run/"*.pid
}
EOF
cat > "$SHIM/ssh" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
. "$DRILL/shim/lib.sh"
while [[ "$1" == -* ]]; do
  if [[ "$1" == -o ]]; then shift 2; else shift; fi
done
host="${1#drill-}"
shift
if [[ -e "$DRILL/$host.off" || ! -d "$DRILL/$host" ]]; then
  echo "ssh: connect to host drill-$host port 22: No route to host" >&2
  exit 255
fi
export DRILL_ROOT="$DRILL/$host"
command="$(printf '%s' "$*" | to_root "$DRILL_ROOT")"
# "$DRILL/lose" holds "<exit code> <part of a command>": the standby runs that command, then loses power.
if [[ "$host" == standby && -e "$DRILL/lose" ]] && read -r code part < "$DRILL/lose" && [[ "$*" == *"$part"* ]]; then
  bash -c "$command"
  power_off standby
  rm "$DRILL/lose"
  exit "$code"
fi
exec bash -c "$command"
EOF
cat > "$SHIM/scp" <<'EOF'
#!/usr/bin/env bash
target="${2#drill-}"
exec cp "$1" "$DRILL/${target%%:*}${target#*:}"
EOF
cat > "$SHIM/sudo" <<'EOF'
#!/usr/bin/env bash
if [[ "$1" == "-u" ]]; then shift 2; fi
exec "$@"
EOF
cat > "$SHIM/install" <<'EOF'
#!/usr/bin/env bash
args=()
while [[ $# -gt 0 ]]; do
  case "$1" in
    -o | -g) shift 2 ;;
    *) args+=("$1"); shift ;;
  esac
done
exec "$REAL_INSTALL" "${args[@]}"
EOF
printf '#!/bin/sh\nexit 0\n' > "$SHIM/chown"
cat > "$SHIM/curl" <<'EOF'
#!/usr/bin/env bash
# The relay answers only for the hostname it was started with, as its certificate would. The
# address in --resolve picks the host. A stopped relay refuses the connection instead.
args=()
root="$DRILL_ROOT"
while [[ $# -gt 0 ]]; do
  case "$1" in
    --resolve)
      case "$2" in
        *:192.0.2.10) root="$DRILL/primary" ;;
        *:192.0.2.20) root="$DRILL/standby" ;;
      esac
      shift 2
      ;;
    https://*)
      rest="${1#https://}"
      if [[ -e "$root/run/ferryx-relay.service.pid" && "${rest%%/*}" != "$(cat "$root/run/tls-domain")" ]]; then
        echo "curl: (60) no certificate for ${rest%%/*}" >&2
        exit 60
      fi
      args+=("http://127.0.0.1:$(cat "$root/port")/${rest#*/}")
      shift
      ;;
    *) args+=("$1"); shift ;;
  esac
done
exec "$REAL_CURL" "${args[@]}"
EOF
cat > "$SHIM/litestream" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
args=()
while [[ $# -gt 0 ]]; do
  args+=("$1")
  if [[ "$1" == "-config" ]]; then
    case "$2" in /etc/*) source="$DRILL_ROOT$2" ;; *) source="$2" ;; esac
    mapped="$(mktemp "$DRILL_ROOT/run/litestream.XXXXXX")"
    sed -e 's/- type: s3$/- type: file/' -e '/^        \(bucket\|endpoint\|region\|force-path-style\):/d' \
      -e "s|^        path: |        path: $DRILL/replica/|" "$source" > "$mapped"
    args+=("$mapped")
    shift
  fi
  shift
done
exec "$DRILL/bin/litestream" "${args[@]}"
EOF
cat > "$SHIM/systemctl" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
shopt -s nullglob
. "$DRILL/shim/lib.sh"
units_dir="$DRILL_ROOT/etc/systemd/system"
run="$DRILL_ROOT/run"

running() { [[ -s "$run/$1.pid" ]] && kill -0 "$(cat "$run/$1.pid")" 2>/dev/null; }

stop() {
  running "$1" || return 0
  local pid deadline=$((SECONDS + 20))
  pid="$(cat "$run/$1.pid")"
  kill -TERM "$pid"
  while kill -0 "$pid" 2>/dev/null; do
    ((SECONDS < deadline)) || kill -KILL "$pid"
    sleep 0.05
  done
  rm -f "$run/$1.pid"
}

start() {
  [[ "$1" == *.service ]] || return 0
  running "$1" && return 0
  local unit condition line file
  unit="$(cat "$units_dir/$1" "$units_dir/$1.d/"*.conf | to_root "$DRILL_ROOT")"
  condition="$(sed -n 's/^ConditionPathExists=//p' <<<"$unit")"
  case "$condition" in
    '') ;;
    !*) [[ ! -e "${condition#!}" ]] || return 0 ;;
    *) [[ -e "$condition" ]] || return 0 ;;
  esac
  local -a cmd assignments=()
  read -ra cmd <<<"$(sed -n 's/^ExecStart=\(..*\)/\1/p' <<<"$unit" | tail -n 1)"
  # The relay refuses a TLS cache directory without --tls-domain, which is dropped below.
  while IFS= read -r line; do assignments+=("$line"); done < <(sed -n '/FERRYX_RELAY_TLS_CACHE_DIR/d; s/^Environment=//p' <<<"$unit")
  while IFS= read -r file; do
    while IFS= read -r line; do assignments+=("$line"); done < "$file"
  done < <(sed -n 's/^EnvironmentFile=-\{0,1\}//p' <<<"$unit")
  if [[ "$1" == ferryx-relay.service ]]; then
    # "<binary> --port <port> --tls-domain <domain>": keep the domain for the curl shim.
    printf '%s' "${cmd[4]}" > "$run/tls-domain"
    cmd=("${cmd[0]}" --port "$(cat "$DRILL_ROOT/port")")
  fi
  if grep -q '^Type=oneshot' <<<"$unit"; then
    env "${assignments[@]}" "${cmd[@]}" </dev/null 2>&1 | tee -a "$run/$1.log" >&2
    return
  fi
  env "${assignments[@]}" "${cmd[@]}" </dev/null >>"$run/$1.log" 2>&1 &
  echo $! > "$run/$1.pid"
}

if [[ "$*" == "show -p ActiveState --value "* ]]; then
  if running "$5"; then echo active; else echo inactive; fi
  exit 0
fi
if [[ -e "$run/stuck" && "$*" == "disable --now ferryx-relay.service" ]]; then
  echo "Failed to disable unit: Connection timed out" >&2
  exit 1
fi
verb="$1"
shift
now=0
units=()
for arg in "$@"; do
  case "$arg" in
    --now) now=1 ;;
    --quiet) ;;
    *) units+=("$arg") ;;
  esac
done
for unit in "${units[@]}"; do
  echo "$verb $unit" >> "$run/systemctl.log"
  case "$verb" in
    is-active) running "$unit" || exit 3 ;;
    enable) touch "$run/$unit.enabled"; [[ $now -eq 0 ]] || start "$unit" ;;
    disable) rm -f "$run/$unit.enabled"; [[ $now -eq 0 ]] || stop "$unit" ;;
    start) start "$unit" ;;
    stop) stop "$unit" ;;
    restart) stop "$unit"; start "$unit" ;;
    *) echo "systemctl shim: unsupported verb $verb" >&2; exit 1 ;;
  esac
done
EOF
chmod +x "$SHIM"/*
export PATH="$SHIM:$PATH"

# ---- client side: mail login, writer, machine control channel, Cloudflare API ----

cat > "$DRILL/client.mjs" <<'EOF'
import crypto from "node:crypto";
import { Database } from "bun:sqlite";
import { appendFileSync, existsSync, readdirSync, readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";

const [verb, ...args] = process.argv.slice(2);
const host = (name) => join(process.env.DRILL, name);
const origin = (name) => "http://127.0.0.1:" + readFileSync(join(host(name), "port"), "utf8").trim();
// Read-write, because SQLite cannot open a WAL database read-only when its -shm file is missing.
const openStore = (db) => new Database(db, { readwrite: true });
const mailDir = (name) => join(host(name), "var/lib/ferryx/account-data/mail");

async function post(name, path, body) {
  const response = await fetch(origin(name) + path, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify(body),
  });
  if (!response.ok) throw new Error(path + " " + response.status + ": " + (await response.text()));
  return response.json();
}

async function signUp(name, email) {
  const dir = mailDir(name);
  const seen = new Set(existsSync(dir) ? readdirSync(dir) : []);
  await post(name, "/api/account/v1/login/request", { email });
  const codes = readdirSync(dir)
    .filter((file) => !seen.has(file))
    .map((file) => readFileSync(join(dir, file), "utf8").match(/code=([\w-]+)/)?.[1])
    .filter(Boolean);
  if (codes.length !== 1) throw new Error("expected one login mail, got " + codes.length);
  await post(name, "/api/account/v1/login/consume", { code: codes[0] });
}

const verbs = {
  "sign-up": signUp,

  // Numbered accounts at a fixed 200 ms rate, until the relay stops answering.
  async writer(name, log) {
    const started = Date.now();
    for (let seq = 1; ; seq++) {
      try {
        await signUp(name, "drill-" + seq + "@example.test");
      } catch (error) {
        console.error("writer stopped at " + seq + ": " + error.message);
        return;
      }
      appendFileSync(log, JSON.stringify({ seq, atMs: Date.now() }) + "\n");
      await Bun.sleep(Math.max(0, started + seq * 200 - Date.now()));
    }
  },

  // First use enrolls a new key with the relay token; later uses must be known by key alone.
  async machine(name, machineId, enroll) {
    const keyFile = host(machineId + ".pem");
    if (enroll) {
      const pair = crypto.generateKeyPairSync("ed25519");
      writeFileSync(keyFile, pair.privateKey.export({ format: "pem", type: "pkcs8" }));
    }
    const key = crypto.createPrivateKey(readFileSync(keyFile));
    const publicKey = crypto.createPublicKey(key).export({ format: "der", type: "spki" }).subarray(-32).toString("base64");
    const socket = new WebSocket(origin(name).replace("http", "ws") + "/tunnel/control");
    const messages = [];
    let wake = () => {};
    socket.onmessage = (event) => { messages.push(JSON.parse(event.data)); wake(); };
    socket.onclose = () => { messages.push({ error: "socket closed" }); wake(); };
    const next = async () => {
      while (messages.length === 0) await new Promise((done) => { wake = done; });
      return messages.shift();
    };
    const deadline = setTimeout(() => { console.error("control channel timed out"); process.exit(1); }, 10_000);
    const { nonce, timestamp, audience } = await next();
    const transcript = ["ferryx-control-v1", machineId, audience, nonce, timestamp].join(":");
    socket.send(JSON.stringify({
      ...(enroll ? { enrollmentToken: "drill-machine-token" } : {}),
      machineId,
      displayName: machineId,
      publicKey,
      timestamp,
      signature: crypto.sign(null, Buffer.from(transcript), key).toString("base64"),
    }));
    const answer = await next();
    clearTimeout(deadline);
    socket.close();
    if (!answer.success) throw new Error("control admission refused: " + JSON.stringify(answer));
  },

  has(db, email) {
    const found = openStore(db).query("SELECT 1 FROM users WHERE email = ?").get(email);
    if (!found) throw new Error(email + " is not in " + db);
  },

  epoch(db) {
    console.log(openStore(db).query("SELECT MAX(epoch) AS e FROM supervisor_relay_epoch").get().e);
  },

  "swap-roles"(path) {
    const config = JSON.parse(readFileSync(path, "utf8"));
    [config.primary, config.standby] = [config.standby, config.primary];
    writeFileSync(path, JSON.stringify(config, null, 2));
  },

  cloudflare(state, port) {
    let record = { id: "record", type: "A", name: "relay.ferryx.dev", content: "192.0.2.10", ttl: 60, proxied: false };
    const requests = [];
    const save = () => writeFileSync(state, JSON.stringify({ record, requests }));
    save();
    const server = Bun.serve({
      hostname: "127.0.0.1",
      port: 0,
      async fetch(request) {
        requests.push(request.method);
        if (request.method === "PUT") record = { id: "record", ...(await request.json()) };
        save();
        return Response.json({ success: true, result: request.method === "GET" ? [record] : record });
      },
    });
    writeFileSync(port, String(server.port));
  },

  // Compares what the writer had acknowledged at the kill with what the promoted host holds.
  measure(db, writes, killedAtMs, epochBefore) {
    const store = openStore(db);
    const acked = readFileSync(writes, "utf8").trim().split("\n").map((line) => JSON.parse(line));
    const restored = store.query("SELECT email FROM users WHERE email GLOB 'drill-[0-9]*'").all()
      .map((row) => Number(row.email.match(/\d+/)[0])).sort((a, b) => a - b);
    const newest = acked.find((write) => write.seq === restored.at(-1)) ?? acked.at(-1);
    const gaps = acked.slice(1).map((write, i) => write.atMs - acked[i].atMs);
    const result = {
      writerIntervalMs: 200,
      writerLongestGapMs: Math.max(...gaps),
      writerRanUntilMsBeforeKill: Number(killedAtMs) - acked.at(-1).atMs,
      acknowledgedWrites: acked.length,
      restoredWrites: restored.length,
      restoredWithoutHoles: restored.every((seq, i) => seq === i + 1),
      newestRestoredAgeAtKillSeconds: (Number(killedAtMs) - newest.atMs) / 1000,
      integrityCheck: Object.values(store.query("PRAGMA integrity_check").get())[0],
      leaseEpochBefore: Number(epochBefore),
      leaseEpochAfter: store.query("SELECT MAX(epoch) AS e FROM supervisor_relay_epoch").get().e,
    };
    console.log(JSON.stringify(result, null, 2));
    const ok = result.restoredWrites > 0 && result.restoredWithoutHoles && result.writerLongestGapMs < 1000 &&
      result.writerRanUntilMsBeforeKill < 1000 && result.newestRestoredAgeAtKillSeconds <= 60 &&
      result.integrityCheck === "ok" && result.leaseEpochAfter === result.leaseEpochBefore + 1;
    if (!ok) throw new Error("the restored database does not meet the recovery target");
  },
};
await verbs[verb](...args);
EOF
client() { bun "$DRILL/client.mjs" "$@"; }
failover() { bun "$SCRIPTS/relay-failover.mjs" "$@" --config "$CONFIG"; }
health() { [[ "$("$REAL_CURL" -sf --max-time 5 "http://127.0.0.1:$(cat "$DRILL/$1/port")/healthz")" == *"\"role\":\"$2\""* ]]; }
db_of() { echo "$DRILL/$1/var/lib/ferryx/account-data/account-store.sqlite3"; }
keys_of() { echo "$DRILL/$1/var/lib/ferryx/relay/machine_keys.json"; }

# replica_has <host> <email>: restores the replica that host's litestream.yml names and looks.
replica_has() {
  rm -f "$DRILL/probe.sqlite3"
  ssh "drill-$1" "litestream restore -config /etc/litestream.yml -o '$DRILL/probe.sqlite3' '$(db_of "$1")'" && client has "$DRILL/probe.sqlite3" "$2"
}

# refuses <title> <pattern> <command...>: the command must fail and say why.
refuses() {
  local title="$1" pattern="$2" rc=0
  shift 2
  "$@" > "$DRILL/refusal" 2>&1 || rc=$?
  { echo "=== $title"; echo "exit=$rc"; tail -n 12 "$DRILL/refusal"; echo; } >> "$FAILURES"
  [[ $rc -ne 0 ]] || die "$title: expected a failure"
  grep -q "$pattern" "$DRILL/refusal" || die "$title: no $pattern in: $(cat "$DRILL/refusal")"
}

# ---- two hosts and a running primary ----

read -r PORT_A PORT_B < <(bun -e 'const s = [0, 0].map((port) => Bun.serve({ port, fetch: () => new Response() })); console.log(s.map((x) => x.port).join(" ")); s.forEach((x) => x.stop(true));')
for host in primary standby; do
  root="$DRILL/$host"
  mkdir -p "$root/run" "$root/tmp" "$root/etc/ferryx" "$root/etc/systemd/system" "$root/usr/local/bin" "$root/bin"
  echo "FERRYX_RELAY_MACHINE_TOKENS=drill-machine-token" > "$root/etc/ferryx/relay.env"
  echo "LITESTREAM_ACCESS_KEY_ID=unused-by-the-file-replica" > "$root/etc/ferryx/litestream.env"
done
echo "$PORT_A" > "$DRILL/primary/port"
echo "$PORT_B" > "$DRILL/standby/port"
host_config() {
  local lib="$DRILL/$1/var/lib"
  cat <<EOF
{ "name": "$1", "provider": "drill", "region": "$1", "ssh": "drill-$1", "user": "$(id -un)",
  "binary": "$DRILL/$1/bin/ferryx-relay", "dataDir": "$lib/ferryx/account-data",
  "relayDataDir": "$lib/ferryx/relay", "tlsCacheDir": "$lib/ferryx/relay-tls",
  "directHostname": "$2.ferryx.dev", "ip": "$3" }
EOF
}
cat > "$CONFIG" <<EOF
{ "schemaVersion": 1, "publicHostname": "relay.ferryx.dev", "deploymentMode": "selfhost", "port": 443,
  "primary": $(host_config primary relay-1 192.0.2.10),
  "standby": $(host_config standby relay-2 192.0.2.20),
  "litestream": { "version": "$LITESTREAM_VERSION", "provider": "drill", "region": "replica", "bucket": "drill",
    "path": "account-store", "endpoint": "https://replica.example.test", "retention": "168h" },
  "cloudflare": { "mode": "dns", "zone": "ferryx.dev", "zoneId": "drill" } }
EOF
bun "$DRILL/client.mjs" cloudflare "$DRILL/dns.json" "$DRILL/cloudflare.port" &
echo $! > "$DRILL/cloudflare.pid"
until_ok 10 "the Cloudflare stand-in" test -s "$DRILL/cloudflare.port"
CLOUDFLARE_API_BASE_URL="http://127.0.0.1:$(cat "$DRILL/cloudflare.port")"
export CLOUDFLARE_API_BASE_URL CLOUDFLARE_API_TOKEN=drill-placeholder
dns_target() { bun -e 'console.log(JSON.parse(await Bun.file(process.argv[1]).text()).record.content)' "$DRILL/dns.json"; }

LIB="$DRILL/primary/var/lib/ferryx"
mkdir -p "$LIB/account-data" "$LIB/relay" "$LIB/relay-tls"
cp "$RELAY_BIN" "$DRILL/primary/bin/ferryx-relay"
echo "certificate 1" > "$LIB/relay-tls/relay.ferryx.dev"
failover demote primary | bun -e 'console.log(JSON.parse(await Bun.stdin.text()).steps.find((s) => s.id === "relay-unit").content)' \
  > "$DRILL/primary/etc/systemd/system/ferryx-relay.service"
ssh drill-primary "sudo systemctl enable --now ferryx-relay.service"
until_ok 20 "the primary relay" health primary primary
client sign-up primary before-deploy@example.test

# ---- deploy, replicate, kill ----

deploy() { failover deploy-standby --apply --relay-bin "$RELAY_BIN"; }
say "deploy-standby"
refuses "deployment without a machine key registry" "MACHINE_KEYS_MISSING" deploy
client machine primary early-machine enroll
refuses "deployment of a file that is not a Linux binary" "BINARY_MISMATCH" \
  failover deploy-standby --apply --relay-bin "$SCRIPTS/relay-failover.mjs"
[[ ! -e "$(dirname "$(db_of standby)")" && ! -e "$DRILL/primary/etc/litestream.yml" ]] || die "a refused deployment changed a host"
deploy > "$DRILL/deploy.out" 2>&1 || { cat "$DRILL/deploy.out" >&2; die "deploy-standby"; }
health standby standby || die "the deployed standby does not report role=standby"
grep -q '"early-machine"' "$(keys_of standby)" || die "the machine key registry was not copied"

STATUS="$("$REAL_CURL" -s -o "$DRILL/enroll.body" -w '%{http_code}' -X POST -H 'content-type: application/json' -d '{}' \
  "http://127.0.0.1:$PORT_B/api/account/v1/machines/enroll")"
{ echo "=== enrollment on the unpromoted standby"; echo "http=$STATUS"; cat "$DRILL/enroll.body"; echo; echo; } >> "$FAILURES"
[[ "$STATUS" == 503 ]] && grep -q ACCOUNT_STORE_READ_ONLY "$DRILL/enroll.body" || die "the standby answered an enrollment with $STATUS"

# ---- promotions that would split or lose data ----

promote() { failover promote-standby --apply "$@"; }
resume() {
  failover resume-primary --apply > "$DRILL/resume-$1.out" 2>&1 || { cat "$DRILL/resume-$1.out" >&2; die "resume-primary"; }
  health primary primary || die "the resumed primary does not report role=primary"
  health standby standby || die "resume-primary changed the standby's role"
  [[ "$(dns_target)" == 192.0.2.10 ]] || die "a cancelled promotion changed DNS"
}

say "a primary that answers ssh but cannot be stopped, with --confirm-power-off"
touch "$DRILL/primary/run/stuck"
refuses "promotion with a reachable primary that cannot be fenced" "FENCE_FAILED" promote --confirm-power-off
rm "$DRILL/primary/run/stuck"
resume fence

say "a planned promotion while the replica refuses writes"
client sign-up primary replicated@example.test
until_ok 20 "a fresh replica" replica_has primary replicated@example.test
chmod -R a-w "$DRILL/replica"
client sign-up primary unreplicated@example.test
refuses "planned promotion with an unreplicated last write" "REPLICA_DIFFERS" promote
grep -q "resume-primary" "$DRILL/refusal" || die "the refusal does not say how to resume the old primary"
[[ -e "$(dirname "$(db_of standby)")/standby.readonly" ]] || die "the marker was removed before the last write was proven"
chmod -R u+w "$DRILL/replica"
resume replication
client has "$(db_of primary)" unreplicated@example.test || die "the resumed primary lost its last write"
until_ok 30 "replication to resume" replica_has primary unreplicated@example.test

# ---- the standby is lost in the middle of a promotion ----

. "$SHIM/lib.sh"
# boot <host>: only the units that are enabled start.
boot() {
  local enabled
  rm "$DRILL/$1.off"
  for enabled in "$DRILL/$1/run/"*.enabled; do
    enabled="$(basename "$enabled" .enabled)"
    ssh "drill-$1" "systemctl start $enabled"
  done
}
generation() { bun -e 'console.log(JSON.parse(await Bun.file(process.argv[1]).text()).litestream.generation ?? 1)' "$CONFIG"; }
standby_follows() { ssh drill-standby "systemctl start ferryx-standby-restore.service" && client has "$(db_of standby)" "$1"; }
standby_rejoins() {
  failover demote standby --apply > "$DRILL/rejoin-$1.out" 2>&1 || { cat "$DRILL/rejoin-$1.out" >&2; die "demote standby after $1"; }
  health standby standby || die "the returned standby does not report role=standby"
  until_ok 20 "the returned standby to follow the primary" standby_follows "$2"
}

# lost_at <step> <exit code> <command part>: see "$DRILL/lose" above.
lost_at() {
  local step="$1" before
  say "the standby is lost at $step"
  before="$(generation)"
  client sign-up primary "before-$step@example.test"
  echo "$2 $3" > "$DRILL/lose"
  refuses "promotion whose standby is lost at $step" "PROMOTION_STOPPED: $step:" promote
  [[ -e "$DRILL/standby.off" ]] || die "the standby was not lost at $step"
  if health primary primary; then die "the old primary was not fenced"; fi
  grep -q -- "resume-primary --confirm-standby-off --config $CONFIG --apply" "$DRILL/refusal" || die "the refusal does not name the command for a lost standby"
  refuses "resuming with a lost standby, unconfirmed" "STANDBY_UNREACHABLE" failover resume-primary --apply
  failover resume-primary --confirm-standby-off --apply > "$DRILL/resume-lost-$step.out" 2>&1 || { cat "$DRILL/resume-lost-$step.out" >&2; die "resume-primary without a standby"; }
  health primary primary || die "the resumed primary does not report role=primary"
  client has "$(db_of primary)" "before-$step@example.test" || die "the resumed primary lost a write"
  client sign-up primary "after-$step@example.test"
  until_ok 20 "the resumed primary's replica" replica_has primary "after-$step@example.test"
  echo "generation at $step: before=$before after=$(generation)" >> "$FAILURES"

  boot standby
  if health standby primary || health standby standby; then die "the returned standby serves before it is demoted"; fi
  if [[ -s "$DRILL/standby/run/litestream.service.pid" ]]; then die "the returned standby replicates"; fi
  if [[ ! -e "$(dirname "$(db_of standby)")/standby.readonly" ]]; then
    refuses "--confirm-standby-off while the standby answers" "STANDBY_PROMOTED" failover resume-primary --confirm-standby-off --apply
  fi
  health primary primary || die "the returned standby stopped the primary"
  (($(client epoch "$(db_of primary)") > $(client epoch "$(db_of standby)"))) || die "the resumed primary's lease epoch is not above the lost standby's"
  [[ "$(dns_target)" == 192.0.2.10 ]] || die "DNS moved to the returned standby"
  standby_rejoins "$step" "after-$step@example.test"
}
lost_at final-restore 255 "systemctl start ferryx-standby-restore.service"
lost_at promoted-litestream-config 0 "rm -f /etc/systemd/system/ferryx-relay.service.d/standby.conf"
lost_at start-replication 255 "systemctl restart litestream.service ferryx-relay.service"

say "the standby is lost after DNS moved: the manual procedure"
promote > "$DRILL/promote-then-lost.out" 2>&1 || { cat "$DRILL/promote-then-lost.out" >&2; die "promote-standby"; }
client sign-up standby after-dns@example.test
until_ok 20 "the promoted host's replica" replica_has standby after-dns@example.test
power_off standby
refuses "resuming the old primary after DNS moved" "DNS_NOT_AT_PRIMARY" failover resume-primary --confirm-standby-off --apply
grep -q "The standby was lost after DNS moved" "$DRILL/refusal" || die "the refusal does not name the manual procedure"
MANUAL="$(sed -n '/^set -euo pipefail  # on the old primary$/,/^```$/p' docs/relay-failover.md | sed '$d')"
[[ -n "$MANUAL" ]] || die "the manual procedure is missing from docs/relay-failover.md"
NEXT=$(($(generation) + 1))
ssh drill-primary "DATA_DIR='$LIB/account-data' RELAY_USER='$(id -un)' BINARY='$DRILL/primary/bin/ferryx-relay' REPLICA=account-store GENERATION=$(generation)
$MANUAL" > "$DRILL/manual.out" 2>&1 || { cat "$DRILL/manual.out" >&2; die "the manual procedure"; }
bun -e 'const [path, next] = process.argv.slice(1); const c = JSON.parse(await Bun.file(path).text()); c.litestream.generation = Number(next); await Bun.write(path, JSON.stringify(c, null, 2));' "$CONFIG" "$NEXT"
until_ok 20 "the recovered primary" health primary primary
failover dns primary --apply > "$DRILL/dns-back.out" 2>&1 || { cat "$DRILL/dns-back.out" >&2; die "dns primary"; }
[[ "$(dns_target)" == 192.0.2.10 ]] || die "DNS does not point back at the old primary"
client has "$(db_of primary)" after-dns@example.test || die "the manual procedure lost a write of the promoted host"
client sign-up primary after-manual@example.test
until_ok 20 "the recovered primary's replica" replica_has primary after-manual@example.test
boot standby
standby_rejoins manual after-manual@example.test

say "write at a fixed rate"
bun "$DRILL/client.mjs" writer primary "$DRILL/writes.jsonl" 2> "$DRILL/writer.out" &
WRITER=$!
echo "$WRITER" > "$DRILL/writer.pid"
client machine primary drill-machine enroll
echo "certificate 2" > "$LIB/relay-tls/relay.ferryx.dev"
ssh drill-primary "systemctl start ferryx-machine-keys-sync.service ferryx-tls-stage-sync.service"
wrote() { [[ "$(wc -l < "$DRILL/writes.jsonl")" -ge "$1" ]]; }
until_ok 60 "50 writes" wrote 50
failover backup-status > "$DRILL/backup-status-healthy.out" || die "backup-status on a healthy primary"

say "kill the primary"
kill -9 "$(cat "$DRILL/primary/run/ferryx-relay.service.pid")" "$(cat "$DRILL/primary/run/litestream.service.pid")"
KILLED_AT_MS="$(date +%s%3N)"
touch "$DRILL/primary.off"
wait "$WRITER"
EPOCH="$(client epoch "$(db_of standby)")"

# ---- promote ----

say "promotion must stop when it cannot be safe"
STAGED="$DRILL/standby/var/lib/ferryx-relay-tls-staged"
[[ "$(stat -c %a "$STAGED")" == 700 ]] || die "the staged TLS cache is not mode 0700"
mv "$STAGED" "$DRILL/staged"
mkdir "$STAGED"
refuses "promotion with an empty staged TLS cache" "verify-tls-cache" promote --confirm-power-off
if grep -q '^\[fence-primary\]' "$DRILL/refusal"; then die "promotion reached the fence without a staged certificate"; fi
rmdir "$STAGED"
mv "$DRILL/staged" "$STAGED"
refuses "promotion while the old primary is unreachable" "FENCE_FAILED" promote
health standby standby || die "a refused promotion changed the standby"
[[ "$(dns_target)" == 192.0.2.10 ]] || die "a refused promotion changed DNS"

say "promote with a confirmed power-off"
promote --confirm-power-off > "$DRILL/promote.out" 2>&1 || { cat "$DRILL/promote.out" >&2; die "promote-standby"; }
health standby primary || die "the promoted host does not report role=primary"
[[ "$(dns_target)" == 192.0.2.20 ]] || die "DNS does not point at the promoted host"
grep -q "certificate 2" "$DRILL/standby/var/lib/ferryx/relay-tls/relay.ferryx.dev" || die "the renewed certificate was not installed"
grep -q '"drill-machine"' "$(keys_of standby)" || die "the machine registered during the drill is missing"
client machine standby drill-machine
client measure "$(db_of standby)" "$DRILL/writes.jsonl" "$KILLED_AT_MS" "$EPOCH" > "$DRILL/measure.json" || { cat "$DRILL/measure.json" >&2; die "recovery target"; }
client sign-up standby after-promotion@example.test
until_ok 20 "the promoted host's replica" replica_has standby after-promotion@example.test
refuses "resuming the old primary after the promotion" "STANDBY_PROMOTED" failover resume-primary --apply

# ---- the old primary boots again ----

say "the old primary boots again with its units still enabled"
rm "$DRILL/primary.off"
ssh drill-primary "systemctl start ferryx-relay.service litestream.service"
until_ok 20 "the rebooted old primary" health primary primary
client sign-up primary stale-writer@example.test
client machine primary stale-machine enroll
until_ok 20 "the old primary's own replica" replica_has primary stale-writer@example.test
KEYS_BEFORE="$(sha256sum < "$(keys_of standby)")"
refuses "machine key sync from the rebooted old primary" "receiver is not a standby" \
  ssh drill-primary "systemctl start ferryx-machine-keys-sync.service"
[[ "$(sha256sum < "$(keys_of standby)")" == "$KEYS_BEFORE" ]] || die "the old primary changed the live key registry"
replica_has standby after-promotion@example.test || die "the live replica lost a write"
if client has "$DRILL/probe.sqlite3" stale-writer@example.test 2>/dev/null; then die "the old primary wrote into the live replica"; fi
refuses "promoting a host that is already primary" "swap primary and standby" promote
refuses "deployment over the live primary, old primary running" "TARGET_IS_PRIMARY" deploy
refuses "demoting the live primary while the old one runs" "NOT_LIVE_PRIMARY" failover demote standby --apply
refuses "pointing DNS at the replaced primary" "NOT_LIVE_PRIMARY" failover dns primary --apply

# ---- demote, freshness alarm, planned failback ----

say "demote the old primary and fail back"
failover demote primary --apply > "$DRILL/demote.out" 2>&1 || { cat "$DRILL/demote.out" >&2; die "demote primary"; }
follow() { ssh drill-primary "systemctl start ferryx-standby-restore.service" && client has "$(db_of primary)" after-promotion@example.test; }
until_ok 20 "the demoted host to follow the new primary" follow
refuses "deployment over the live primary, old primary demoted" "TARGET_IS_PRIMARY" deploy
health standby primary || die "a refused deployment changed the live primary"
client has "$(db_of standby)" after-promotion@example.test || die "a refused deployment replaced the live database"
[[ "$(dns_target)" == 192.0.2.20 ]] || die "a refused command changed DNS"
client swap-roles "$CONFIG"
deploy > "$DRILL/redeploy.out" 2>&1 || { cat "$DRILL/redeploy.out" >&2; die "deploy-standby with swapped roles"; }

say "leave the relay idle past the 120 s limit"
client sign-up standby before-idle@example.test
until_ok 20 "a fresh replica" replica_has standby before-idle@example.test
idle_past_limit() {
  failover backup-status > "$DRILL/backup-status-idle.out" 2>&1 || { cat "$DRILL/backup-status-idle.out" >&2; die "backup-status failed on an idle relay"; }
  IDLE_AGE="$(sed -n 's/.* age_seconds=\([0-9]*\) .*/\1/p' "$DRILL/backup-status-idle.out")"
  ((IDLE_AGE > 125))
}
IDLE_AGE=0
DEADLINE=$((SECONDS + 300))
until idle_past_limit; do
  ((SECONDS < DEADLINE)) || die "the relay never stayed idle for 125 s"
  sleep 5
done

say "stop Litestream while writes go on and wait for the alarm"
ssh drill-standby "systemctl stop litestream.service"
client sign-up standby before-alarm@example.test
STOPPED_AT=$SECONDS
stale() { ! failover backup-status; }
until_ok 200 "backup-status to fail" stale
ALARM_AFTER=$((SECONDS - STOPPED_AT))
refuses "backup-status with Litestream stopped" "BACKUP_STALE" failover backup-status
refuses "the timer's freshness check with Litestream stopped" "BACKUP_STALE" \
  ssh drill-standby "systemctl start ferryx-backup-status.service"

say "an unreachable primary with a stale replica"
touch "$DRILL/standby.off"
refuses "power-off confirmed while the relay still answers" "PRIMARY_NOT_PROVEN_OFF" promote --confirm-power-off
rm "$DRILL/standby.off"
ssh drill-standby "systemctl stop ferryx-relay.service"
touch "$DRILL/standby.off"
refuses "promotion from a replica older than 60 s" "REPLICA_TOO_OLD" promote --confirm-power-off
rm "$DRILL/standby.off"
health primary standby || die "a refused promotion changed the standby"
ssh drill-standby "systemctl start ferryx-relay.service"
until_ok 20 "the primary relay" health standby primary

mv "$DRILL/replica" "$DRILL/replica.aside"
mkdir "$DRILL/replica"
refuses "backup-status without a replica" "BACKUP_" failover backup-status
rmdir "$DRILL/replica"
mv "$DRILL/replica.aside" "$DRILL/replica"
ssh drill-standby "systemctl start litestream.service"
client sign-up standby after-alarm@example.test
until_ok 20 "replication to resume" replica_has standby after-alarm@example.test
client sign-up standby last-write@example.test

promote > "$DRILL/failback.out" 2>&1 || { cat "$DRILL/failback.out" >&2; die "failback"; }
health primary primary || die "the original host does not report role=primary after failback"
client has "$(db_of primary)" last-write@example.test || die "a planned failback lost the last write"
[[ "$(client epoch "$(db_of primary)")" == $((EPOCH + 2)) ]] || die "failback did not raise the lease epoch by one"
[[ "$(dns_target)" == 192.0.2.10 ]] || die "DNS does not point back at the original host"

{
  echo "{"
  echo "  \"host\": \"$(uname -sr) $(uname -m)\","
  echo "  \"litestream\": \"$LITESTREAM_VERSION\","
  echo "  \"idleReplicaAgeSecondsWithoutAlarm\": $IDLE_AGE,"
  echo "  \"backupAlarmSecondsAfterUnreplicatedWrite\": $ALARM_AFTER,"
  echo "  \"machineRegisteredDuringDrillAdmittedAfterPromotion\": true,"
  echo "  \"oldPrimaryKeptOutOfLiveReplica\": true,"
  echo "  \"plannedFailbackKeptLastWrite\": true,"
  tail -n +2 "$DRILL/measure.json"
} > "$DRILL/drill.json"
[[ -z "$EVIDENCE_DIR" ]] || cp "$DRILL/drill.json" "$EVIDENCE_DIR/"
cat "$DRILL/drill.json" "$FAILURES"
say "passed"
