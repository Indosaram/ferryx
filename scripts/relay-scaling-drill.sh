#!/usr/bin/env bash
# Relay scaling drill: follows docs/relay-scaling.md on disposable processes.
#
# Every step runs a command block taken from the document, unchanged, in the shell of the host that
# the block names. Three directories stand in for the hosts: control, node-1 and node-2. The drill
# sets the values a reader would set for them, and replaces only what a build host cannot give:
#   paths       /etc/ferryx, /etc/systemd, /var/lib/ferryx and the installed binary are moved into
#               the directory of the host
#   systemctl   runs the ExecStart, environment and drop-ins of the installed units
#   TLS, DNS    the relays listen on plain HTTP on loopback, because a certificate needs a public
#               name; --port and --tls-domain are dropped when a unit starts
#   sudo, id, useradd, install   no root
# The relays are real. A stand-in daemon follows its routes like a real one: it opens the new home
# first and leaves the old one when its last session there ends.
#
# It first starts the relay from before the nodes, upgrades it, and at the end rolls it back.
# In between it adds two nodes, moves two machines and drains a node on which one session never ends.
#
# Usage: scripts/relay-scaling-drill.sh --relay-bin <path> --old-relay-bin <path> [--evidence-dir <dir>]
#   --old-relay-bin  a ferryx-relay from before account schema version 11, for example from b0ef0fb3a
# Evidence: runbook.log (every block with its output) and drain-timeout.log (the session that never
# ends). Needs Linux, bun, curl and sqlite3. Takes about 15 minutes: the drain has to be 10 minutes old.
set -euo pipefail
# The relay and daemons started here must not see this machine's own Ferryx settings.
fx_lib=$(cd "$(dirname "$0")/lib" && pwd)
. "$fx_lib/test-env.sh"
eval "$(fx_scrub_script "$fx_lib/test-inputs.txt")"

SCRIPTS="$(cd "$(dirname "$0")" && pwd)"
DOC="$SCRIPTS/../docs/relay-scaling.md"
RELAY_BIN=""
OLD_RELAY_BIN=""
EVIDENCE_DIR=""
while [[ $# -gt 0 ]]; do
  case "$1" in
    --relay-bin) RELAY_BIN="$(realpath "$2")"; shift 2 ;;
    --old-relay-bin) OLD_RELAY_BIN="$(realpath "$2")"; shift 2 ;;
    --evidence-dir) mkdir -p "$2"; EVIDENCE_DIR="$(realpath "$2")"; shift 2 ;;
    *) echo "unknown option: $1" >&2; exit 2 ;;
  esac
done
[[ -x "$RELAY_BIN" && -x "$OLD_RELAY_BIN" ]] || {
  echo "usage: $0 --relay-bin <path> --old-relay-bin <path> [--evidence-dir <dir>]" >&2
  exit 2
}
[[ "$(uname -s)" == Linux ]] || { echo "the drill needs Linux" >&2; exit 2; }

DRILL="$(mktemp -d)"
SHIM="$DRILL/shim"
RUNBOOK="$DRILL/runbook.log"
DRAIN="$DRILL/drain-timeout.log"
REAL_INSTALL="$(command -v install)"
export DRILL REAL_INSTALL
mkdir -p "$SHIM"

cleanup() {
  local rc=$?
  set +e
  echo "=== drill exit code: $rc" | tee -a "$RUNBOOK" >&2
  if [[ -n "$EVIDENCE_DIR" ]]; then
    cp "$RUNBOOK" "$DRAIN" "$EVIDENCE_DIR/" 2>/dev/null
    for host in control node-1 node-2; do
      cp "$DRILL/$host/run/services.log" "$EVIDENCE_DIR/$host-services.log" 2>/dev/null
    done
  fi
  cat "$DRILL"/*.pid "$DRILL"/*/run/*.pid 2>/dev/null | xargs -r kill -9 2>/dev/null
  rm -rf "$DRILL"
  exit "$rc"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

say() { echo "== drill: $*" | tee -a "$RUNBOOK" >&2; }
die() { echo "drill failed: $*" | tee -a "$RUNBOOK" >&2; exit 1; }

# until_ok <seconds> <what> <command...>: polls a condition up to a deadline.
until_ok() {
  local deadline=$((SECONDS + $1)) what="$2"
  shift 2
  until "$@" > /dev/null 2>&1; do
    ((SECONDS < deadline)) || die "timed out waiting for $what"
    sleep 0.5
  done
}

# ---- shims ----

cat > "$SHIM/lib.sh" <<'EOF'
# Moves the system paths of a command, a unit or an environment file into the directory $1 of a host.
# A path that is already inside another host's directory was written there for this one.
to_root() {
  sed -E "s#($DRILL/(control|node-[12]))?(/etc/(ferryx|systemd)|/usr/local/bin/ferryx-relay|/var/lib/ferryx)#$1\\3#g"
}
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
printf '#!/bin/sh\nexit 1\n' > "$SHIM/id"
printf '#!/bin/sh\nexit 0\n' > "$SHIM/useradd"
cat > "$SHIM/systemctl" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
shopt -s nullglob
. "$DRILL/shim/lib.sh"
units="$DRILL_ROOT/etc/systemd/system"
run="$DRILL_ROOT/run"

alive() { [[ -r "/proc/$1/stat" && "$(awk '{print $3}' "/proc/$1/stat")" != Z ]]; }

stop() {
  [[ -s "$run/$1.pid" ]] || return 0
  local pid deadline=$((SECONDS + 10))
  pid="$(cat "$run/$1.pid")"
  kill -TERM "$pid" 2>/dev/null || true
  while alive "$pid"; do
    ((SECONDS < deadline)) || kill -KILL "$pid"
    sleep 0.05
  done
  rm "$run/$1.pid"
}

start() {
  if [[ -s "$run/$1.pid" ]] && alive "$(cat "$run/$1.pid")"; then return 0; fi
  local unit line file
  unit="$(cat "$units/$1" "$units/$1.d/"*.conf | to_root "$DRILL_ROOT")"
  local -a cmd assignments=()
  read -ra cmd <<<"$(sed -n 's/^ExecStart=\(..*\)/\1/p' <<<"$unit" | tail -n 1)"
  while IFS= read -r line; do assignments+=("$line"); done < <(sed -n 's/^Environment=//p' <<<"$unit")
  while IFS= read -r file; do
    while IFS= read -r line; do assignments+=("$line"); done < <(to_root "$DRILL_ROOT" < "$file")
  done < <(sed -n 's/^EnvironmentFile=-\{0,1\}//p' <<<"$unit")
  if [[ "${cmd[0]}" == */ferryx-relay ]]; then cmd=("${cmd[0]}" --port "$(cat "$DRILL_ROOT/port")"); fi
  # The relay refuses a certificate cache without --tls-domain.
  setsid env -i PATH="$PATH" NO_COLOR=1 "${assignments[@]}" env -u FERRYX_RELAY_TLS_CACHE_DIR "${cmd[@]}" \
    < /dev/null >> "$run/services.log" 2>&1 &
  echo $! > "$run/$1.pid"
}

verb="$1"
shift
now=0
names=()
for arg in "$@"; do
  if [[ "$arg" == --now ]]; then now=1; else names+=("$arg"); fi
done
echo "=== systemctl $verb $*" >> "$run/services.log"
[[ "$verb" != daemon-reload ]] || exit 0
for name in "${names[@]}"; do
  [[ -f "$units/$name" ]] || { echo "Unit $name not found." >&2; exit 5; }
  case "$verb" in
    enable) [[ $now -eq 0 ]] || start "$name" ;;
    disable) [[ $now -eq 0 ]] || stop "$name" ;;
    start) start "$name" ;;
    stop) stop "$name" ;;
    restart) stop "$name"; start "$name" ;;
    *) echo "systemctl shim: unsupported verb $verb" >&2; exit 1 ;;
  esac
done
EOF
chmod +x "$SHIM"/*
export PATH="$SHIM:$PATH"

# ---- accounts, the stand-in daemon and its clients ----

cat > "$DRILL/client.mjs" <<'EOF'
import crypto from "node:crypto";
import { existsSync, readdirSync, readFileSync, renameSync, writeFileSync } from "node:fs";
import { join } from "node:path";

const { DRILL, CONTROL_ORIGIN, DATA_DIR } = process.env;
const [verb, ...args] = process.argv.slice(2);
const RETRY_MS = 500;
const file = (name) => join(DRILL, name);
const socketUrl = (origin, path) => origin.replace("http", "ws") + path;
const login = () => readFileSync(file("login"), "utf8");

function save(name, value) {
  writeFileSync(file(name + ".partial"), JSON.stringify(value));
  renameSync(file(name + ".partial"), file(name));
}

async function post(origin, path, body, bearer) {
  const response = await fetch(origin + path, {
    method: "POST",
    headers: { "content-type": "application/json", ...(bearer ? { authorization: "Bearer " + bearer } : {}) },
    body: JSON.stringify(body),
  });
  return { status: response.status, body: await response.json() };
}

async function ask(path, body, bearer) {
  const answer = await post(CONTROL_ORIGIN, path, body, bearer);
  if (answer.status >= 300) throw new Error(path + " " + answer.status + ": " + JSON.stringify(answer.body));
  return answer.body;
}

function identity(machineId) {
  const key = crypto.createPrivateKey(readFileSync(file(machineId + ".pem")));
  const publicKey = crypto.createPublicKey(key).export({ format: "der", type: "spki" }).subarray(-32).toString("base64");
  const sign = (parts) => crypto.sign(null, Buffer.from(parts.join(":")), key).toString("base64");
  return { publicKey, sign };
}

// One session through the relay at origin, whose far end echoes. onEcho gets the number that came back.
async function openSession(machineId, origin, onEcho, onClose) {
  const { status, body } = await post(origin, "/api/v1/attach/session", { machineId }, login());
  if (status !== 200) throw new Error("attach " + status + ": " + JSON.stringify(body));
  const socket = new WebSocket(socketUrl(origin, "/tunnel/opaque/" + body.sessionId));
  socket.onopen = () => socket.send(Buffer.from("1"));
  socket.onmessage = ({ data }) => onEcho(Number(Buffer.from(data).toString()), socket);
  socket.onclose = ({ code, reason }) => onClose(reason || code);
}

const verbs = {
  async "sign-up"(email) {
    const mail = join(DATA_DIR, "mail");
    const seen = new Set(existsSync(mail) ? readdirSync(mail) : []);
    await ask("/api/account/v1/login/request", { email });
    const codes = readdirSync(mail)
      .filter((name) => !seen.has(name))
      .map((name) => readFileSync(join(mail, name), "utf8").match(/code=([\w-]+)/)?.[1])
      .filter(Boolean);
    if (codes.length !== 1) throw new Error("expected one login mail, got " + codes.length);
    const { token } = await ask("/api/account/v1/login/consume", { code: codes[0] });
    writeFileSync(file("login"), token, { mode: 0o600 });
  },

  async enroll(machineId, displayName) {
    const pair = crypto.generateKeyPairSync("ed25519");
    writeFileSync(file(machineId + ".pem"), pair.privateKey.export({ format: "pem", type: "pkcs8" }), { mode: 0o600 });
    const { publicKey, sign } = identity(machineId);
    const { code } = await ask("/api/account/v1/enrollment-codes", {}, login());
    const { nonce, timestamp } = await ask("/api/account/v1/machines/enroll/challenge", { machineId });
    const codeHash = crypto.createHash("sha256").update(code).digest("hex");
    await ask("/api/account/v1/machines/enroll", {
      apiVersion: 1,
      enrollmentCode: code,
      machineId,
      displayName,
      publicKey,
      attachPublicKey: crypto.randomBytes(32).toString("base64"),
      platform: "linux",
      appVersion: "drill",
      nonce,
      timestamp,
      signature: sign(["ferryx-account-enroll-v1", machineId, CONTROL_ORIGIN, codeHash, nonce, timestamp]),
    });
  },

  // Runs until it is killed. "<machine>.route" holds the route it serves now.
  async machine(machineId, displayName) {
    const { publicKey, sign } = identity(machineId);
    let directory;
    let home;
    let route = null;

    // Resolves once the relay admitted this machine.
    const open = (origin, headers, onFrame) =>
      new Promise((resolve, reject) => {
        const socket = new WebSocket(socketUrl(origin, "/tunnel/control"), {
          headers: { "x-ferryx-daemon-capabilities": "homeRelayV1", ...headers },
        });
        const channel = { socket, sessions: 0, onEnd: () => {} };
        const pings = setInterval(() => socket.ping(), 15_000);
        let answers = 0;
        socket.onmessage = ({ data }) => {
          const frame = JSON.parse(data);
          answers += 1;
          if (answers === 1) {
            const { audience, nonce, timestamp } = frame;
            const signature = sign(["ferryx-control-v1", machineId, audience, nonce, timestamp]);
            socket.send(JSON.stringify({ machineId, displayName, publicKey, signature, timestamp }));
          } else if (answers === 2) {
            if (frame.success) resolve(channel);
            else socket.close();
          } else if (frame.session_id) {
            channel.sessions += 1;
            const data = new WebSocket(socketUrl(origin, "/tunnel/data/" + frame.session_id));
            data.onmessage = (message) => data.send(message.data);
            data.onclose = () => {
              channel.sessions -= 1;
              leave(channel);
            };
          } else onFrame?.(frame);
        };
        socket.onclose = () => {
          clearInterval(pings);
          reject(new Error("the relay closed the channel"));
          channel.onEnd();
        };
      });

    const leave = (channel) => {
      if (channel !== home && channel !== directory && channel.sessions === 0) channel.socket.close();
    };
    const report = (state) => {
      directory.socket.send(JSON.stringify({ type: "homeRelayStateV1", routeEpoch: route.routeEpoch, state }));
    };

    // Opens the new home first; the old one goes when its last session ends.
    async function follow(next) {
      route = next;
      while (route === next) {
        const headers = { "x-ferryx-route-epoch": String(next.routeEpoch) };
        const channel = next.nodeId === "node-0" ? directory : await open(next.origin, headers).catch(() => null);
        if (route !== next) {
          if (channel && channel !== directory) channel.socket.close();
          return;
        }
        if (channel) {
          const previous = home;
          home = channel;
          if (channel !== directory) {
            channel.onEnd = () => {
              if (home !== channel) return;
              home = directory;
              report("fallback");
              void follow(next);
            };
          }
          report("home");
          save(machineId + ".route", next);
          if (previous) leave(previous);
          return;
        }
        await Bun.sleep(RETRY_MS);
      }
    }

    for (;;) {
      const opened = await open(CONTROL_ORIGIN, {}, (frame) => {
        if (frame.type !== "homeRelayV1") return;
        const { nodeId, origin, routeEpoch } = frame;
        void follow({ nodeId, origin, routeEpoch });
      }).catch(() => null);
      if (!opened) {
        await Bun.sleep(RETRY_MS);
        continue;
      }
      if (!home || home === directory) home = opened;
      directory = opened;
      if (!route) save(machineId + ".route", { nodeId: "node-0" });
      const ended = new Promise((resolve) => { directory.onEnd = resolve; });
      directory.socket.send(JSON.stringify({ type: "homeRelayRouteV1", ...(route ? { route } : {}) }));
      await ended;
    }
  },

  // A session that never ends by itself. "<name>.session" counts what came back.
  async session(machineId, origin, name) {
    const state = { echoed: 0, closed: null };
    await openSession(
      machineId,
      origin,
      (count, socket) => {
        state.echoed = count;
        save(name + ".session", state);
        setTimeout(() => socket.send(Buffer.from(String(count + 1))), 1000);
      },
      (reason) => {
        state.closed = String(reason);
        save(name + ".session", state);
        process.exit(0);
      },
    );
  },

  // A new session carries data.
  async carries(machineId, origin) {
    setTimeout(() => { console.error("no answer through " + origin); process.exit(1); }, 10_000);
    await openSession(machineId, origin, () => process.exit(0), (reason) => { throw new Error("closed: " + reason); });
  },

  // The answer to a request for a session, without its details.
  async attach(machineId, origin) {
    const { status, body } = await post(origin, "/api/v1/attach/session", { machineId }, login());
    console.log(status, body.code ?? "-");
  },
};
await verbs[verb](...args);
EOF

# ---- the document ----

# block <first line>: the document's command block that starts with this comment.
block() {
  awk -v fence='```' -v first="# $1" '
    { line = $0; sub(/^ */, "", line) }
    !inside && line == fence "bash" { indent = length($0) - length(line); starting = 1; next }
    starting { starting = 0; inside = 1; wanted = (line == first) }
    inside && line == fence { inside = 0; next }
    inside && wanted { print substr($0, indent + 1); found = 1 }
    END { if (!found) { print "no block starts with \"" first "\"" > "/dev/stderr"; exit 1 } }
  ' "$DOC"
}

# settings <node>: what a reader sets for these hosts.
settings() {
  cat <<EOF
CONTROL_ORIGIN=$CONTROL_ORIGIN
DATA_DIR=$DATA_DIR
RELAY_USER=$(id_name)
BINARY=$DRILL/control/usr/local/bin/ferryx-relay
NODE=$1
NODE_HOST=127.0.0.1
NODE_ORIGIN=$(origin_of "$1")
EOF
}
id_name() { command -p id -un; }
origin_of() { echo "http://127.0.0.1:$(cat "$DRILL/$1/port")"; }

# run_block <host> <node> <first line>: runs a block of the document in a shell on that host.
run_block() {
  local host="$1" node="$2" title="$3" rc=0 script
  script="$(block "$title" | (. "$SHIM/lib.sh" && to_root "$DRILL/$host"))"
  { echo; echo "=== on $host, for $node"; echo "$script"; echo "--- output"; } >> "$RUNBOOK"
  # As in the document: the settings, the admin command, then the block.
  { settings "$node"; block "control: the admin command"; echo "$script"; } > "$DRILL/$host/run/block.sh"
  (cd "$DRILL/$host/home" && DRILL_ROOT="$DRILL/$host" bash -e "$DRILL/$host/run/block.sh") > "$DRILL/output" 2>&1 || rc=$?
  { cat "$DRILL/output"; echo "--- exit code $rc"; } >> "$RUNBOOK"
  [[ $rc -eq 0 ]] || die "\"$title\" failed on $host: $(tail -n 3 "$DRILL/output")"
}

# refuses <pattern> <command...>: the command must fail and say why.
refuses() {
  local pattern="$1" rc=0
  shift
  "$@" > "$DRILL/refusal" 2>&1 || rc=$?
  echo "refused as it should be (exit code $rc): $(tail -n 1 "$DRILL/refusal")" >> "$RUNBOOK"
  [[ $rc -ne 0 ]] || die "$*: expected a refusal"
  grep -q "$pattern" "$DRILL/refusal" || die "$*: no $pattern in: $(cat "$DRILL/refusal")"
}

# ---- conditions ----

healthy() { [[ "$(curl -sf --max-time 5 "$(origin_of "$1")/healthz")" == *"\"role\":\"$2\""* ]]; }
client() { bun "$DRILL/client.mjs" "$@"; }
pid_of() { cat "$DRILL/$1/run/ferryx-relay-node.service.pid"; }

# node_where <node> <condition on n>: "node list" shows the node like that.
node_where() {
  relay node list | bun -e '
    const { nodes } = JSON.parse(await Bun.stdin.text());
    const n = nodes.find((node) => node.nodeId === process.argv[1]);
    process.exit(n && new Function("n", "return " + process.argv[2])(n) ? 0 : 1);
  ' "$1" "$2"
}
# json <file> <expression on v>: prints a value of a state file.
json() { bun -e 'const v = JSON.parse(await Bun.file(process.argv[1]).text()); console.log(new Function("v", "return " + process.argv[2])(v));' "$1" "$2"; }
serves() { [[ "$(json "$DRILL/$1.route" v.nodeId)" == "$2" ]]; }
epoch_of() { json "$DRILL/$1.route" v.routeEpoch; }
echoes() { [[ "$(json "$DRILL/endless.session" "v.closed === null && v.echoed >= $1")" == true ]]; }
ended() { [[ "$(json "$DRILL/endless.session" v.closed)" != null ]]; }
answers() { [[ "$(client attach "$1" "$2")" == "$3" ]]; }

# anonymous <file>: nothing in it says whose machines these are, and it holds no token.
anonymous() {
  if grep -qF -f "$DRILL/identities" "$1"; then die "$1 names an account, a token or a machine"; fi
}
identity() { [[ -n "$1" ]] || die "an identity to look for is empty"; echo "$1" >> "$DRILL/identities"; }

read_metrics() {
  run_block control node-1 "control: read the metrics"
  cp "$DRILL/output" "$DRILL/metrics"
  anonymous "$DRILL/metrics"
}

# ---- three hosts and a relay from before the nodes ----

read -r -a PORTS < <(bun -e 'const s = [0, 0, 0].map((port) => Bun.serve({ port, fetch: () => new Response() })); console.log(s.map((x) => x.port).join(" ")); s.forEach((x) => x.stop(true));')
for host in control node-1 node-2; do
  mkdir -p "$DRILL/$host/run" "$DRILL/$host/home" "$DRILL/$host/etc/systemd/system" "$DRILL/$host/usr/local/bin" "$DRILL/$host/var/lib"
  echo "${PORTS[0]}" > "$DRILL/$host/port"
  PORTS=("${PORTS[@]:1}")
done
CONTROL_ORIGIN="$(origin_of control)"
DATA_DIR="$DRILL/control/var/lib/ferryx/account-data"
export CONTROL_ORIGIN DATA_DIR

mkdir -p "$DATA_DIR" "$DRILL/control/var/lib/ferryx/relay" "$DRILL/control/etc/ferryx"
cp "$OLD_RELAY_BIN" "$DRILL/control/usr/local/bin/ferryx-relay"
sed -e "s#@USER@#$(id_name)#; s#@DEPLOYMENT_MODE@#selfhost#; s#@PUBLIC_HOSTNAME@#relay.ferryx.dev#; s#@PORT@#443#" \
  -e 's#@DATA_DIR@#/var/lib/ferryx/account-data#; s#@RELAY_DATA_DIR@#/var/lib/ferryx/relay#; s#@BINARY@#/usr/local/bin/ferryx-relay#' \
  -e 's#@TLS_CACHE_DIR@#/var/lib/ferryx/relay-tls#' \
  "$SCRIPTS/relay/ferryx-relay.service" > "$DRILL/control/etc/systemd/system/ferryx-relay.service"
printf '[Service]\nExecStart=/bin/sleep infinity\n' > "$DRILL/control/etc/systemd/system/litestream.service"
cat > "$DRILL/control/etc/ferryx/relay.env" <<EOF
FERRYX_ACCOUNT_ORIGIN=$CONTROL_ORIGIN
FERRYX_ACCOUNT_RELAY_ORIGIN=$CONTROL_ORIGIN
RUST_LOG=info
EOF

names() { sed -n 's/^\([A-Z_]*\)=.*/\1/p'; }
[[ "$(block "every host: settings" | names)" == "$(settings node-1 | names)" ]] ||
  die "the settings of the document are not the ones that the drill knows"
# The drill's own look at the nodes uses the document's admin command too.
eval "$(settings node-1)"
eval "$(block "control: the admin command")"

say "the relay from before the nodes"
DRILL_ROOT="$DRILL/control" systemctl start ferryx-relay.service litestream.service
until_ok 20 "the old relay" healthy control primary
client sign-up before-upgrade@example.test

# ---- upgrade, add, assign ----

say "upgrade the relay"
cp "$RELAY_BIN" "$DRILL/control/home/ferryx-relay"
run_block control node-1 "control: keep a copy and install the new binary"
until_ok 20 "the upgraded relay" healthy control primary
client sign-up owner@example.test
identity owner@example.test
identity "$(cat "$DRILL/login")"
identity "$(cat "$DATA_DIR/relay-admin-token")"
for machine in drill-machine-a drill-machine-b; do
  client enroll "$machine" "Label of $machine"
  identity "$machine"
  client machine "$machine" "Label of $machine" &
  echo $! > "$DRILL/$machine.pid"
  until_ok 20 "$machine on control" serves "$machine" node-0
done

add_node() {
  say "add $1"
  run_block control "$1" "control: register the node"
  identity "$(cat "$DRILL/control/home/$1.token")"
  # The scp of the document.
  mv "$DRILL/control/home/$1.token" "$DRILL/control/home/$1.env" "$DRILL/$1/home/"
  cp "$DRILL/control/usr/local/bin/ferryx-relay" "$DRILL/$1/home/"
  run_block "$1" "$1" "node: install and start"
  until_ok 20 "$1" healthy "$1" node
  run_block control "$1" "anywhere: ask the node"
  until_ok 15 "the heartbeat of $1" node_where "$1" 'n.state === "active" && n.heartbeatAgeSecs <= 10 && n.machines === 0'
}
add_node node-1
add_node node-2
run_block control node-1 "control: list the nodes"
anonymous "$DRILL/output"

say "assign both machines to node-1"
for machine in drill-machine-a drill-machine-b; do
  MACHINE="$machine" run_block control node-1 "control: move one machine to the node"
  until_ok 40 "$machine on node-1" serves "$machine" node-1
done
until_ok 20 "both machines in the list" node_where node-1 'n.assignedMachines === 2 && n.machines === 2'
client carries drill-machine-b "$(origin_of node-1)"
highest="$(epoch_of drill-machine-b)"

# ---- drain with a session that never ends ----

client session drill-machine-a "$(origin_of node-1)" endless &
echo $! > "$DRILL/endless.pid"
until_ok 20 "the endless session" echoes 3
until_ok 20 "the endless session in the list" node_where node-1 'n.sessions === 1'
drain_note() { echo "$(date -u +%FT%TZ) $*" >> "$DRAIN"; }
drain_status() {
  drain_note "node-1 as listed: $(relay node list | bun -e 'console.log(JSON.stringify(JSON.parse(await Bun.stdin.text()).nodes.find((n) => n.nodeId === "node-1")))')"
  drain_note "endless session: $(cat "$DRILL/endless.session")"
}

say "drain node-1 to node-2 while one session never ends"
node_pid="$(pid_of node-1)"
drain_note "the process of node-1 is $node_pid; ordering the drain"
TARGET=node-2 run_block control node-1 "control: drain the node"
for machine in drill-machine-a drill-machine-b; do
  until_ok 60 "$machine on node-2" serves "$machine" node-2
done
epochs="$(printf '%s\n' "$(epoch_of drill-machine-a)" "$(epoch_of drill-machine-b)" | sort -n | xargs)"
[[ "$epochs" == "$((highest + 1)) $((highest + 2))" ]] || die "expected one new route epoch per machine after $highest, got $epochs"
until_ok 20 "the refusal on the drained node" answers drill-machine-a "$(origin_of node-1)" "409 HOME_RELAY_MOVED"
client carries drill-machine-a "$(origin_of node-2)"
until_ok 30 "only the endless session on node-1" node_where node-1 \
  'n.state === "draining" && n.drain.targetNodeId === "node-2" && n.assignedMachines === 0 && n.machines === 1 && n.sessions === 1 && !n.drainOverdue'
refuses NODE_DRAINING relay route assign drill-machine-b node-1
drain_status

say "wait until the drain is 10 minutes old"
for _ in $(seq 11); do
  deadline=$((SECONDS + 60))
  until node_where node-1 n.drainOverdue || ((SECONDS >= deadline)); do sleep 2; done
  drain_status
  if node_where node-1 n.drainOverdue; then break; fi
done
node_where node-1 'n.drainOverdue && n.drainingSecs >= 600 && n.machines === 1 && n.sessions === 1' ||
  die "the overdue drain is not reported with what remains"
until_ok 15 "the report in the log of control" grep -q "relay node is still draining" "$DRILL/control/run/services.log"
drain_note "log of control: $(grep "relay node is still draining" "$DRILL/control/run/services.log")"
[[ "$(grep -c "relay node is still draining" "$DRILL/control/run/services.log")" == 1 ]] || die "control reported the drain more than once"
run_block control node-1 "control: list the nodes"
anonymous "$DRILL/output"
read_metrics
for sample in 'drain_overdue{node="node-1"} 1' 'sessions{node="node-1"} 1' 'state{node="node-1",state="draining"} 1' 'assigned_machines{node="node-2"} 2'; do
  grep -qxF "ferryx_relay_node_$sample" "$DRILL/metrics" || die "no sample $sample in the metrics"
done

# Nothing ends the session after the report either.
until_ok 60 "20 more answers in the endless session" echoes "$(($(json "$DRILL/endless.session" v.echoed) + 20))"
kill -0 "$node_pid" || die "the process of node-1 has ended"
[[ "$(pid_of node-1)" == "$node_pid" ]] || die "node-1 was restarted"
node_where node-1 'n.state === "draining" && n.sessions === 1' || die "the drain ended by itself"
drain_status
drain_note "the session and process $node_pid are still alive after the report; the operator stops the node now"

run_block node-1 node-1 "node: stop the process"
until_ok 20 "the end of the endless session" ended
drain_note "endless session after the stop: $(cat "$DRILL/endless.session")"
client carries drill-machine-a "$(origin_of node-2)"
until_ok 70 "node-1 down" node_where node-1 'n.state === "down" && n.machines === null && n.sessions === null'

# ---- back into service, and the small rollbacks ----

say "start node-1 again and cancel a drain"
run_block node-1 node-1 "node: start the process"
# It was down, and the order to drain it still stands.
until_ok 30 "node-1 draining again and empty" node_where node-1 'n.state === "draining" && n.assignedMachines === 0'
run_block control node-1 "control: cancel the drain"
node_where node-1 'n.state === "active" && !n.drain' || die "the drain from before the stop was not cancelled"
# Without a TARGET, as the document says.
run_block control node-1 "control: drain the node"
node_where node-1 'n.state === "draining" && n.drain.targetNodeId === "node-0"' || die "node-1 is not draining to node-0"
# A short stop does not end the drain.
run_block node-1 node-1 "node: stop the process"
stopped_at="$(date +%s)"
run_block node-1 node-1 "node: start the process"
until_ok 30 "node-1 still draining after a short stop" node_where node-1 "n.state === \"draining\" && n.lastHeartbeat > $stopped_at"
run_block control node-1 "control: cancel the drain"
node_where node-1 'n.state === "active" && !n.drain' || die "the drain was not cancelled"

say "roll one node back"
run_block control node-2 "control: drain the node to node-0"
for machine in drill-machine-a drill-machine-b; do
  until_ok 60 "$machine on control" serves "$machine" node-0
done
until_ok 30 "node-2 empty" node_where node-2 'n.assignedMachines === 0 && n.machines === 0 && n.sessions === 0'
client carries drill-machine-a "$CONTROL_ORIGIN"
run_block control node-2 "control: cancel the drain"

say "roll all nodes back"
MACHINE=drill-machine-b run_block control node-2 "control: move one machine to the node"
until_ok 40 "drill-machine-b on node-2" serves drill-machine-b node-2
run_block control node-1 "control: switch home routing off"
until_ok 20 "control without home routing" healthy control primary
until_ok 60 "drill-machine-b on control" serves drill-machine-b node-0
until_ok 60 "both nodes empty" node_where node-2 'n.assignedMachines === 0 && n.machines === 0'
client carries drill-machine-b "$CONTROL_ORIGIN"
refuses HOME_RELAY_UNSUPPORTED relay route assign drill-machine-b node-2
run_block control node-1 "control: switch home routing on again"
until_ok 20 "control with home routing" healthy control primary

# ---- revoke, rotate ----

say "revoke node-2 while it serves a machine, and node-1 while it is empty"
until_ok 60 "node-2 heard again" node_where node-2 'n.state === "active" && n.machines === 0'
until_ok 60 "drill-machine-b connected again" relay route assign drill-machine-b node-2
until_ok 40 "drill-machine-b on node-2" serves drill-machine-b node-2
for node in node-2 node-1; do
  run_block control "$node" "control: revoke the node"
  until_ok 60 "drill-machine-b on control" serves drill-machine-b node-0
  refuses NODE_REVOKED relay node activate "$node"
  refuses NODE_REVOKED relay node add "$node" "$(origin_of "$node")"
  run_block "$node" "$node" "node: remove the relay"
  if healthy "$node" node; then die "$node still answers"; fi
  [[ -z "$(ls -A "$DRILL/$node/etc/ferryx")" ]] || die "$node keeps its settings or its token"
done
read_metrics
if grep -q 'node="node-[12]"' "$DRILL/metrics"; then die "the metrics still show a revoked node"; fi

say "rotate the admin token"
cp "$DATA_DIR/relay-admin-token" "$DRILL/old-admin-token"
run_block control node-1 "control: rotate the admin token"
until_ok 20 "control after the rotation" healthy control primary
relay node list > /dev/null
refuses UNAUTHORIZED env FERRYX_RELAY_CONTROL_ORIGIN="$CONTROL_ORIGIN" FERRYX_RELAY_ADMIN_TOKEN_FILE="$DRILL/old-admin-token" "$RELAY_BIN" node list
refuses ADMIN_TOKEN_MISSING env FERRYX_RELAY_CONTROL_ORIGIN="$CONTROL_ORIGIN" FERRYX_RELAY_ADMIN_TOKEN_FILE="$DRILL/no-such-token" "$RELAY_BIN" node list
# Nothing listens there since node-1 was removed.
refuses CONTROL_UNREACHABLE env FERRYX_RELAY_CONTROL_ORIGIN="$(origin_of node-1)" FERRYX_RELAY_ADMIN_TOKEN_FILE="$DATA_DIR/relay-admin-token" "$RELAY_BIN" node list

# ---- roll the binary back ----

say "roll the relay binary back"
xargs kill < <(cat "$DRILL"/drill-machine-*.pid)
free_port="$(cat "$DRILL/node-1/port")"
refuses ACCOUNT_STORE_SCHEMA_TOO_NEW env -i HOME="$DRILL" FERRYX_DEPLOYMENT_MODE=selfhost FERRYX_ACCOUNT_DATA_DIR="$DATA_DIR" \
  timeout 20 "$OLD_RELAY_BIN" --port "$free_port"
run_block control node-1 "control: put the old binary and database back"
until_ok 20 "the old relay" healthy control primary
cmp "$OLD_RELAY_BIN" "$BINARY" || die "the old binary is not back"
emails="$(sqlite3 "$DATA_DIR/account-store.sqlite3" "SELECT email FROM users")"
[[ "$emails" == before-upgrade@example.test ]] || die "expected only the account from before the upgrade, got: $emails"
kept="$(sqlite3 "$(echo "$DATA_DIR"/after-upgrade.*)/account-store.sqlite3" "SELECT count(*) FROM users WHERE email = 'owner@example.test'")"
[[ "$kept" == 1 ]] || die "the database from after the upgrade is gone"
client sign-up after-rollback@example.test
say "done"
