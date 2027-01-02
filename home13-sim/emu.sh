set -uo pipefail
export PATH="$HOME/.local/bin:$HOME/.bun/bin:$HOME/.cargo/bin:/opt/homebrew/bin:$PATH" LANG=en_US.UTF-8 LC_ALL=en_US.UTF-8
d="$HOME/.cache/home13-sim"; rm -rf "$d"; mkdir -p "$d"/{shots,UI,App,bus,mail,account,home,data,run}; chmod 700 "$d/run"
here=/tmp/home13-sim; P=18970; U=18969
emit(){ echo "@@FILE $1"; gzip -9c "$2" | base64 | tr -d '\n'; echo; echo "@@END"; }
relay=$HOME/code/ferryx-wt/.target-slot-1/debug/ferryx-relay; cli=$HOME/.cache/home13-cli/ferryx-cli; [ -x "$cli" ] || { mkdir -p "$(dirname "$cli")"; curl -sfLo "$cli" https://github.com/Indosaram/ferryx/releases/download/v2026.1229.1/ferryx-cli-linux-amd64-headless && chmod +x "$cli"; }; [ -x "$relay" ] || { echo "no relay"; exit 1; }
# The daemons this driver started: only they have files open under its own folder.
mine(){ grep -l "home13-sim/data" /proc/[0-9]*/environ 2>/dev/null | cut -d/ -f3; }
left=$(mine); echo "left from earlier runs: $(echo $left)"; [ -z "$left" ] || { ps -o pid,etime,args -p $(echo $left | tr ' ' ,) | cut -c1-150; kill $left; sleep 2; left=$(mine); [ -z "$left" ] || kill -9 $left; }

"$cli" --version 2>/dev/null | head -1

FERRYX_ACCOUNT_DATA_DIR="$d/account" FERRYX_RELAY_DATA_DIR="$d/account" FERRYX_MAIL_DIR="$d/mail" FERRYX_ACCOUNT_ORIGIN="http://127.0.0.1:$P" FERRYX_DEPLOYMENT_MODE=selfhost NO_COLOR=1 RUST_LOG=info "$relay" --port $U >"$d/relay.log" 2>&1 & echo $! >"$d/pids"
echo none > "$d/bus/mode"
bun $here/proxy.mjs $P $U "$d/bus/mode" >"$d/proxy.log" 2>&1 & echo $! >>"$d/pids"
for i in $(seq 1 40); do curl -s -o /dev/null -m 2 "http://127.0.0.1:$P/login" && break; sleep 0.5; done; echo "relay answers: $(curl -s -o /dev/null -w '%{http_code}' -m 5 "http://127.0.0.1:$P/login")"
echo "login/request: $(curl -s -m 20 -w ' %{http_code} %{time_total}s' -H 'Content-Type: application/json' -d '{"email":"probe@example.com"}' "http://127.0.0.1:$P/api/account/v1/login/request" | sed -E 's/[A-Za-z0-9_-]{20,}/<hidden>/g' | cut -c1-200)"; find "$d" -name 'magic-link-*.txt' | wc -l
# A network of its own for each computer: the gateway port of this host belongs to its real Ferryx.
net(){ cat "$d/net$1.pid"; }
socat UNIX-LISTEN:"$d/relay.sock",fork TCP:127.0.0.1:$P & echo $! >>"$d/pids"
for n in 1 2; do D="$d" N=$n P=$P HOME13="$d" unshare -Urn bash -c 'ip link set lo up; echo $$ > "$D/.net$N"; mv "$D/.net$N" "$D/net$N.pid"; exec socat TCP-LISTEN:$P,bind=127.0.0.1,fork,reuseaddr UNIX-CONNECT:"$D/relay.sock"' & echo $! >>"$d/pids"; done
for n in 1 2; do for i in $(seq 1 50); do [ -s "$d/net$n.pid" ] && break; sleep 0.1; done; done; echo "networks $(net 1) $(net 2)"
fx(){ n=$1; shift; env -u FERRYX_BUILD_HOST PATH="$d/bin:$PATH" HOME="$d/home$n" FERRYX_DATA_DIR="$d/data$n" FERRYX_RUNTIME_DIR="$d/run$n" FERRYX_LEGACY_RUNTIME_DIR="$d/run$n-old" FERRYX_DIRECT_LOCAL_PORT=$((18970+n)) GIT_CONFIG_GLOBAL="$d/gitconfig" FERRYX_ENROLL_DEVICE_KEY=0 nsenter -t "$(net $n)" -U -n --preserve-credentials "$@"; }
sock(){ find "$d/run$1" -name daemon.sock | head -1; }
printf '[user]\n name = QA\n email = qa@example.com\n[init]\n defaultBranch = main\n' > "$d/gitconfig"; export GIT_CONFIG_GLOBAL="$d/gitconfig"
mkdir -p "$d/bin"; echo "#include <unistd.h>
int main(int c,char**v){if(c>1&&v[1][0]==48)return 0;for(;;)pause();}" > "$d/a.c"; for a in claude codex; do cc -o "$d/bin/$a" "$d/a.c"; done; "$d/bin/claude" 0; echo "agent stand-in rc=$?"
repo(){ p="$d/repos/$1"; id=$1; shift; mkdir -p "$p"; git -C "$p" init -q; echo "# $id" > "$p/README.md"; printf '.ferryx-worktrees\n' > "$p/.gitignore"; git -C "$p" add .; git -C "$p" commit -qm "Start"; for w in "$@"; do git -C "$p" worktree add -q -b "ferryx/$id/$w" "$p/.ferryx-worktrees/$id/$w"; done; }
repo shop checkout-flow login-form; repo site pricing-page; mkdir -p "$d/repos/notes"; echo hello > "$d/repos/notes/todo.txt"
start(){ fx $1 "$cli" --daemon >>"$d/daemon$1.log" 2>&1 </dev/null & echo $! > "$d/daemon$1.pid"; for i in $(seq 1 80); do [ -n "$(sock $1)" ] && python3 $here/reg.py "$(sock $1)" list >/dev/null 2>&1 && return; sleep 0.25; done; }
reg(){ python3 $here/reg.py "$(sock $1)" register "$2" "$d/repos/$2" >>"$d/servant.log" 2>&1; }
run(){ n=$1; shift; fx $n "$cli" session run --json "$@" >>"$d/servant.log" 2>&1; }
report(){ echo "== report $1"; for n in 1 2; do echo "-- computer $n"; fx $n "$cli" session list --json 2>&1 | head -c 1500; echo; done; for r in shop site; do git -C "$d/repos/$r" worktree list | sed "s#$d##g"; done; git -C "$d/repos/shop" branch --list 'ferryx/*'; find "$d/data1" "$d/data2" -type f \( -name '*layout*' -o -name '*view*' \) -exec shasum {} \; | sed "s#$d##g"; }
join(){ n=$1; name=$2; mkdir -p "$d/home$n" "$d/data$n" "$d/run$n"; chmod 700 "$d/run$n"; : >"$d/up$n.log"; ( fx $n "$cli" up --no-service --origin "http://127.0.0.1:$P" --name "$name" >"$d/up$n.log" 2>&1 </dev/null; echo "up rc=$?" >>"$d/up$n.log"; python3 -c "import json,sys;p=sys.argv[1];c=json.load(open(p));c['port']=int(sys.argv[2]);json.dump(c,open(p,'w'))" "$d/data$n/remote/remote-config.json" $((18990+n)); start $n
  if [ $n = 1 ]; then reg 1 shop; reg 1 notes; run 1 --workspace-id shop --cwd "$d/repos/shop/.ferryx-worktrees/shop/login-form" -- claude 99999; run 1 --workspace-id shop --cwd "$d/repos/shop/.ferryx-worktrees/shop/login-form"; else reg 2 site; run 2 --workspace-id site --cwd "$d/repos/site/.ferryx-worktrees/site/pricing-page" -- codex 99999; fi; echo ready > "$d/bus/joined$n" ) &
  for i in $(seq 1 60); do c=$(grep -oE '[A-Z0-9]{4}-[A-Z0-9]{4}' "$d/up$n.log" 2>/dev/null | head -1); [ -n "$c" ] && break; sleep 0.5; done; echo "$c" > "$d/bus/.c"; mv "$d/bus/.c" "$d/bus/code"; }
servant(){ while :; do
  if [ -e "$d/bus/mail" ]; then f=$(find "$d" -name 'magic-link-*.txt' | sort | tail -1); l=$(grep -ohE 'http://127[^"< ]*login[?]code=[A-Za-z0-9_.-]+' "$f" 2>/dev/null | head -1); [ -n "$l" ] && { rm "$d/bus/mail"; echo "$l" > "$d/bus/.l"; mv "$d/bus/.l" "$d/bus/link"; }; fi
  [ -e "$d/bus/join1" ] && { rm "$d/bus/join1"; join 1 Studio; }
  [ -e "$d/bus/join2" ] && { rm "$d/bus/join2"; join 2 Laptop; }
  [ -e "$d/bus/stop" ] && { rm "$d/bus/stop"; kill $(grep -l "home13-sim/data2" /proc/[0-9]*/environ 2>/dev/null | cut -d/ -f3) 2>/dev/null; echo 1 > "$d/bus/stopped"; }
  [ -e "$d/bus/start" ] && { rm "$d/bus/start"; start 2; run 2 --workspace-id site --cwd "$d/repos/site/.ferryx-worktrees/site/pricing-page"; echo 1 > "$d/bus/started"; }
  [ -e "$d/bus/big" ] && { rm "$d/bus/big"; repo big $(seq -f 'task-%03g' 1 500); reg 2 big; echo 1 > "$d/bus/big-ready"; }
  [ -e "$d/bus/report" ] && { t=$(cat "$d/bus/report"); rm "$d/bus/report"; report "$t" >> "$d/report.log" 2>&1; echo 1 > "$d/bus/reported"; }
  sleep 0.3; done; }
servant & echo $! >>"$d/pids"
trap 'mine | xargs -r kill 2>/dev/null; kill $(cat "$d/pids" 2>/dev/null) 2>/dev/null' EXIT
export BUS="$d/bus"
export EMU=$HOME/.cache/home13-emu; mkdir -p $EMU; for x in emulator platform-tools x86_64; do [ -d $EMU/$x ] || cp -al $HOME/.cache/acc12-emu/$x $EMU/; done; mkdir -p $EMU/shots $EMU/avd; rm -f $EMU/shots/*; cd $EMU; df -h . | tail -1; ls -l /dev/kvm
R=https://dl.google.com/android/repository
[ -x emulator/emulator ] || { f=$(curl -s $R/repository2-3.xml | grep -oE 'emulator-linux_x64-[0-9]+\.zip' | sort -t- -k3 -n | tail -1); echo "emulator $f"; curl -sfo e.zip $R/$f && bsdtar xf e.zip; rm -f e.zip; }
[ -x platform-tools/adb ] || { curl -sfLo p.zip $R/platform-tools-latest-linux.zip && bsdtar xf p.zip; rm -f p.zip; }
[ -d x86_64 ] || { f=$(curl -s $R/sys-img/google_apis_playstore/sys-img2-3.xml | grep -oE 'x86_64-36_r[0-9]+\.zip' | sort -V | tail -1); echo "image $f"; curl -sfo s.zip $R/sys-img/google_apis_playstore/$f && bsdtar xf s.zip; rm -f s.zip; }
cat > /tmp/home13-s3.mjs <<'E'
import { S3Client } from "bun";
import { readFileSync } from "node:fs";
import { homedir } from "node:os";
const env = { ...process.env };
try { for (const line of readFileSync(homedir() + "/.config/sccache/s3.env", "utf8").split("\n")) { const m = /^(?:export )?([A-Z_]+)=["']?([^"']*)["']?$/.exec(line.trim()); if (m) env[m[1]] ??= m[2]; } } catch {}
const endpoint = env.SCCACHE_ENDPOINT, bucket = env.SCCACHE_BUCKET ?? "ferryx-sccache";
const s3 = new S3Client({ accessKeyId: env.AWS_ACCESS_KEY_ID, secretAccessKey: env.AWS_SECRET_ACCESS_KEY, bucket, region: env.SCCACHE_REGION ?? "auto", endpoint: endpoint?.startsWith("http") ? endpoint : "https://" + endpoint });
const [op, key, file] = process.argv.slice(2);
if (op === "put") await s3.write(key, Bun.file(file)); else if (op === "get") await Bun.write(file, s3.file(key)); else await s3.delete(key);
console.log(op, key, "ok", file ? Bun.file(file).size : "");
E
bun /tmp/home13-s3.mjs get home13/qa.apk $EMU/qa.apk; rm -f /tmp/home13-s3.mjs
export ANDROID_SDK_ROOT=$EMU ANDROID_HOME=$EMU ANDROID_AVD_HOME=$EMU/avd ANDROID_EMULATOR_HOME=$EMU ANDROID_ADB_SERVER_PORT=5139
mkdir -p avd/qa.avd system-images/android-36/google_apis_playstore platforms; [ -e system-images/android-36/google_apis_playstore/x86_64 ] || ln -s $EMU/x86_64 system-images/android-36/google_apis_playstore/x86_64
printf 'avd.ini.encoding=UTF-8\npath=%s\ntarget=android-36\n' $EMU/avd/qa.avd > avd/qa.ini
printf 'AvdId=qa\nabi.type=x86_64\nhw.cpu.arch=x86_64\nhw.cpu.ncore=4\nhw.ramSize=3072\nhw.lcd.density=420\nhw.lcd.width=1080\nhw.lcd.height=2340\nhw.keyboard=no\nhw.camera.back=emulated\nhw.gpu.enabled=yes\nhw.gpu.mode=swiftshader_indirect\nimage.sysdir.1=system-images/android-36/google_apis_playstore/x86_64/\ntag.id=google_apis_playstore\nPlayStore.enabled=true\ndisk.dataPartition.size=4G\n' > avd/qa.avd/config.ini
emulator/emulator -avd qa -port 5588 -no-window -no-audio -no-boot-anim -no-snapshot -gpu swiftshader_indirect > emu.log 2>&1 & pid=$!
trap 'mine | xargs -r kill 2>/dev/null; kill $(cat "$d/pids" 2>/dev/null) 2>/dev/null; kill $pid; $EMU/platform-tools/adb kill-server' EXIT
for i in $(seq 1 150); do [ "$(platform-tools/adb -s emulator-5588 shell getprop sys.boot_completed 2>/dev/null | tr -d '\r')" = 1 ] && break; sleep 2; done; for i in $(seq 1 60); do platform-tools/adb -s emulator-5588 shell pm path android >/dev/null 2>&1 && break; sleep 2; done; echo "booted rc=$?"; tail -3 emu.log | cut -c1-200
cp $here/emu.mjs emu.mjs; bun build --no-bundle emu.mjs >/dev/null || exit 3; timeout 2400 bun emu.mjs 2>&1 | cut -c1-2000; rc=${PIPESTATUS[0]}; echo "EMU rc=$rc"
strip(){ sed -E 's/[A-Z0-9]{4}-[A-Z0-9]{4}/<code>/g; s/(code=|token[":= ]+|Bearer )[A-Za-z0-9_.-]{8,}/\1<hidden>/g' "$1" | cut -c1-260; }
echo "=== report"; strip "$d/report.log"; for n in 1 2; do grep -iE "gateway|relay" "$d/data$n/logs/daemon.log" | tail -4 | cut -c1-240; done; echo "=== servant"; strip "$d/servant.log" | tail -14; for n in 1 2; do echo "=== up $n"; strip "$d/up$n.log" | tail -4; echo "=== daemon $n"; strip "$d/daemon$n.log" | tail -5; done
cd $EMU/shots; for f in *.png; do command -v magick >/dev/null && magick $f -resize x1200 $f; done; tar cf ../shots.tar *.png; emit shots ../shots.tar; exit $rc
