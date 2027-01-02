set -uo pipefail
export PATH="$HOME/.local/bin:$HOME/.bun/bin:$HOME/.cargo/bin:/opt/homebrew/bin:$PATH" LANG=en_US.UTF-8 LC_ALL=en_US.UTF-8
which bun cargo pod
w="$(cd ..; pwd)"; n="$w/native-app"; d="$HOME/.cache/home13-sim"; rm -rf "$d"; mkdir -p "$d"/{shots,UI,App,bus,mail,account,home,data,run}; chmod 700 "$d/run"
here=/tmp/home13-sim; P=18970; U=18969
emit(){ echo "@@FILE $1"; gzip -9c "$2" | base64 | tr -d '\n'; echo; echo "@@END"; }
relay=$HOME/code/ferryx-wt/.target-slot-1/debug/ferryx-relay; cli=$HOME/.local/bin/ferryx-cli; [ -x "$relay" ] || { echo "no relay"; exit 1; }
# The daemons this driver started: only they have files open under its own folder.
mine(){ lsof -nP -c ferryx 2>/dev/null | grep '/.cache/home13-sim/' | awk '{print $2}' | sort -u; }
left=$(mine); echo "left from earlier runs: $(echo $left)"; [ -z "$left" ] || { ps -o pid,etime,args -p $(echo $left | tr ' ' ,) | cut -c1-150; kill $left; sleep 2; left=$(mine); [ -z "$left" ] || kill -9 $left; }
echo "port 18977: $(lsof -nP -iTCP:18977 -sTCP:LISTEN -t | tr '\n' ' ')"
"$cli" --version 2>/dev/null | head -1
(bun install --frozen-lockfile 2>&1 | tail -1)
FERRYX_ACCOUNT_DATA_DIR="$d/account" FERRYX_RELAY_DATA_DIR="$d/account" FERRYX_MAIL_DIR="$d/mail" FERRYX_ACCOUNT_ORIGIN="http://127.0.0.1:$P" FERRYX_DEPLOYMENT_MODE=selfhost NO_COLOR=1 RUST_LOG=info "$relay" --port $U >"$d/relay.log" 2>&1 & echo $! >"$d/pids"
echo none > "$d/bus/mode"
bun $here/proxy.mjs $P $U "$d/bus/mode" >"$d/proxy.log" 2>&1 & echo $! >>"$d/pids"
for i in $(seq 1 40); do curl -s -o /dev/null -m 2 "http://127.0.0.1:$P/login" && break; sleep 0.5; done; echo "relay answers: $(curl -s -o /dev/null -w '%{http_code}' -m 5 "http://127.0.0.1:$P/login")"
echo "login/request: $(curl -s -m 20 -w ' %{http_code} %{time_total}s' -H 'Content-Type: application/json' -d '{"email":"probe@example.com"}' "http://127.0.0.1:$P/api/account/v1/login/request" | sed -E 's/[A-Za-z0-9_-]{20,}/<hidden>/g' | cut -c1-200)"; find "$d" -name 'magic-link-*.txt' | wc -l
if [ -n "${SIM_APP_REUSE:-}" ] && [ -d "$HOME/.cache/home13-app/ferryx-simulator.app" ]; then app="$HOME/.cache/home13-app/ferryx-simulator.app"; echo "BUILD reused"; else
bridge=crates/ferryx-mobile-ffi/src/attach_bridge.rs; [ -e "$bridge" ] || bridge=../$bridge
perl -0pi -e 's#(    let host = relay\n\s+\.strip_prefix\("https://"\))#    if let Some(port) = relay.strip_prefix("http://127.0.0.1:") {\n        return Ok((format!("ws://127.0.0.1:{port}/tunnel/opaque/{}", params.session_id), params.session_id.clone()));\n    }\n$1#' "$bridge"; echo "QA loopback lines: $(grep -c 'http://127.0.0.1:' "$bridge")"
(EXPO_PUBLIC_FERRYX_ACCOUNT_ORIGIN="http://127.0.0.1:$P" bash scripts/build-release.sh ios-simulator >"$d/build.log" 2>&1); rc=$?; git checkout -q -- "$bridge"; echo "BUILD rc=$rc"; [ $rc = 0 ] || { tail -40 "$d/build.log" | cut -c1-300; kill $(cat "$d/pids"); exit 1; }
rm -rf "$HOME/.cache/home13-app"; mkdir -p "$HOME/.cache/home13-app"; cp -R "$n/dist/release/ios-simulator/ferryx-simulator.app" "$HOME/.cache/home13-app/"; app="$HOME/.cache/home13-app/ferryx-simulator.app"; fi
id=$(/usr/libexec/PlistBuddy -c 'Print CFBundleIdentifier' "$app/Info.plist"); echo "APP $id"
real=$(perl -MCwd -e 'print Cwd::abs_path(shift)' "$cli"); for lib in "$(dirname "$real")/ffmpeg" "$(dirname "$real")/../Frameworks" "/Applications/Ferryx.app/Contents/Frameworks"; do [ -e "$lib/libavcodec.63.dylib" ] && { ln -sfn "$lib" "$d/ffmpeg"; echo "ffmpeg linked"; break; }; done; cp "$cli" "$d/ferryx-cli" && codesign --remove-signature "$d/ferryx-cli"; codesign -s - -f "$d/ferryx-cli" 2>&1; cli="$d/ferryx-cli"; xcrun clang -arch arm64 -dynamiclib -o "$d/port.dylib" $here/port.c; echo "port shim rc=$?"
fx(){ n=$1; shift; env -u FERRYX_BUILD_HOST PATH="$d/bin:$PATH" HOME="$d/home$n" FERRYX_DATA_DIR="$d/data$n" FERRYX_RUNTIME_DIR="$d/run$n" FERRYX_LEGACY_RUNTIME_DIR="$d/run$n-old" DYLD_INSERT_LIBRARIES="$d/port.dylib" FERRYX_DIRECT_LOCAL_PORT=$((18970+n)) GIT_CONFIG_GLOBAL="$d/gitconfig" FERRYX_ENROLL_DEVICE_KEY=0 "$@"; }
sock(){ find "$d/run$1" -name daemon.sock | head -1; }
printf '[user]\n name = QA\n email = qa@example.com\n[init]\n defaultBranch = main\n' > "$d/gitconfig"; export GIT_CONFIG_GLOBAL="$d/gitconfig"
mkdir -p "$d/bin"; for a in claude codex; do cp /bin/sleep "$d/bin/$a"; codesign -s - -f "$d/bin/$a" 2>/dev/null; done; "$d/bin/claude" 0; echo "agent stand-in rc=$?"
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
  [ -e "$d/bus/stop" ] && { rm "$d/bus/stop"; kill $(lsof -t "$d/data2"/* "$d/run2"/* 2>/dev/null | sort -u) 2>/dev/null; echo 1 > "$d/bus/stopped"; }
  [ -e "$d/bus/start" ] && { rm "$d/bus/start"; start 2; run 2 --workspace-id site --cwd "$d/repos/site/.ferryx-worktrees/site/pricing-page"; echo 1 > "$d/bus/started"; }
  [ -e "$d/bus/big" ] && { rm "$d/bus/big"; repo big $(seq -f 'task-%03g' 1 500); reg 2 big; echo 1 > "$d/bus/big-ready"; }
  [ -e "$d/bus/report" ] && { t=$(cat "$d/bus/report"); rm "$d/bus/report"; report "$t" >> "$d/report.log" 2>&1; echo 1 > "$d/bus/reported"; }
  sleep 0.3; done; }
servant & echo $! >>"$d/pids"
cp $here/T.swift "$d/UI/T.swift"
echo 'import SwiftUI
@main struct A: App { var body: some Scene { WindowGroup { Text("driver") } } }' > "$d/App/A.swift"
cd "$d"; cat > gen.rb <<'RB'
require 'xcodeproj'
p = Xcodeproj::Project.new('P.xcodeproj')
app = p.new_target(:application, 'P', :ios, '16.4'); ui = p.new_target(:ui_test_bundle, 'U', :ios, '16.4')
app.add_file_references([p.new_file('App/A.swift')]); ui.add_file_references([p.new_file('UI/T.swift')]); ui.add_dependency(app)
[[app, 'dev.fx.home13'], [ui, 'dev.fx.home13.ui']].each { |t, id| t.build_configurations.each { |c| c.build_settings.merge!('PRODUCT_BUNDLE_IDENTIFIER' => id, 'SWIFT_VERSION' => '5.0', 'GENERATE_INFOPLIST_FILE' => 'YES', 'CODE_SIGNING_ALLOWED' => 'NO') } }
ui.build_configurations.each { |c| c.build_settings['TEST_TARGET_NAME'] = 'P' }
p.save
s = Xcodeproj::XCScheme.new; s.add_build_target(app); s.add_test_target(ui); s.set_launch_target(app); s.save_as('P.xcodeproj', 'P', true)
RB
xp=$(ls -d /opt/homebrew/Cellar/cocoapods/*/libexec/gems/xcodeproj-* /opt/homebrew/lib/ruby/gems/*/gems/xcodeproj-* "$HOME"/.gem/ruby/*/gems/xcodeproj-* "$HOME"/.local/share/gem/ruby/*/gems/xcodeproj-* /Library/Ruby/Gems/*/gems/xcodeproj-* 2>/dev/null | head -1); echo "xcodeproj $xp"; head -12 "$(readlink -f "$(which pod)")" | cut -c1-200
gems=$(dirname "$(dirname "$xp")"); rb=$(head -1 "$gems/bin/pod" | sed 's/^#! *//;s/ .*//'); [ -x "$rb" ] || rb=/opt/homebrew/opt/ruby/bin/ruby
GEM_HOME="$gems" "$rb" gen.rb 2>&1 | head -5; echo "ruby $rb"; ls "$xp/lib" | head -3; id -un
[ -d P.xcodeproj ] || { kill $(cat "$d/pids"); exit 1; }
rt=$(xcrun simctl list runtimes | grep -o 'com.apple.CoreSimulator.SimRuntime.iOS-[0-9-]*' | tail -1)
dev=$(xcrun simctl create fx-home13 "iPhone 16" "$rt")
trap 'mine | xargs kill 2>/dev/null; kill $(cat "$d/pids" "$d"/daemon*.pid 2>/dev/null) 2>/dev/null; xcrun simctl delete "$dev" >/dev/null 2>&1' EXIT
xcrun simctl boot "$dev"; xcrun simctl bootstatus "$dev" >/dev/null; xcrun simctl install "$dev" "$app"
export TEST_RUNNER_APP="$id" TEST_RUNNER_BUS="$d/bus" TEST_RUNNER_SHOTS="$d/shots"
one(){ TEST_RUNNER_LOOK="$2" xcodebuild test -project P.xcodeproj -scheme P -destination "id=$dev" -derivedDataPath DD -only-testing:"U/T/$1" >"$d/test-$1.log" 2>&1; rc=$?; echo "TEST $2$1 rc=$rc"; grep -E 'error:|Executed|^FILL' "$d/test-$1.log" | cut -c1-260 | sort -u | head -8; return $rc; }
if one testA_happy light-; then
xcrun simctl ui "$dev" appearance dark; one testB_look dark-
xcrun simctl ui "$dev" appearance light; xcrun simctl ui "$dev" content_size accessibility-extra-large; one testB_look large-
xcrun simctl ui "$dev" content_size large
one testC_dropout fail-; one testD_many many-
fi
strip(){ sed -E 's/[A-Z0-9]{4}-[A-Z0-9]{4}/<code>/g; s/(code=|token[":= ]+|Bearer )[A-Za-z0-9_.-]{8,}/\1<hidden>/g' "$1" | cut -c1-260; }
echo "=== report"; strip "$d/report.log"; echo "=== servant"; strip "$d/servant.log" | tail -20; for n in 1 2; do echo "=== up $n"; strip "$d/up$n.log" | tail -4; echo "=== daemon $n"; strip "$d/daemon$n.log" | tail -6; done
[ -e "$d/shots/tree.txt" ] && { echo "=== tree"; grep -E 'identifier|label' "$d/shots/tree.txt" | cut -c1-170 | head -60; }
cd "$d/shots"; for f in *.png; do sips -Z 1200 "$f" >/dev/null 2>&1; done; tar cf ../shots.tar *.png 2>/dev/null; emit shots ../shots.tar
