set -uo pipefail
export PATH="$HOME/.local/bin:$HOME/.bun/bin:$HOME/.cargo/bin:/opt/homebrew/bin:$PATH" LANG=en_US.UTF-8 LC_ALL=en_US.UTF-8
which bun cargo pod
w="$(cd ..; pwd)"; n="$w/native-app"; d="$HOME/.cache/acc12-sim"; rm -rf "$d"; mkdir -p "$d"/{shots,UI,App,bus,mail,account,home,data,run}; chmod 700 "$d/run"
here=/tmp/acc12-sim; P=18980; U=18979
emit(){ echo "@@FILE $1"; gzip -9c "$2" | base64 | tr -d '\n'; echo; echo "@@END"; }
relay=$HOME/code/ferryx-wt/.target-slot-1/debug/ferryx-relay; cli=$HOME/.local/bin/ferryx-cli; [ -x "$relay" ] || { echo "no relay"; exit 1; }
# The daemons this driver started: only they have files open under its own folder.
mine(){ lsof -nP -c ferryx 2>/dev/null | grep '/.cache/acc12-sim/' | awk '{print $2}' | sort -u; }
left=$(mine); echo "left from earlier runs: $(echo $left)"; [ -z "$left" ] || { ps -o pid,etime,args -p $(echo $left | tr ' ' ,) | cut -c1-150; kill $left; sleep 2; left=$(mine); [ -z "$left" ] || kill -9 $left; }
echo "port 18977: $(lsof -nP -iTCP:18977 -sTCP:LISTEN -t | tr '\n' ' ')"
"$cli" --version 2>/dev/null | head -1
(bun install --frozen-lockfile 2>&1 | tail -1)
FERRYX_ACCOUNT_DATA_DIR="$d/account" FERRYX_RELAY_DATA_DIR="$d/account" FERRYX_MAIL_DIR="$d/mail" FERRYX_ACCOUNT_ORIGIN="http://127.0.0.1:$P" FERRYX_DEPLOYMENT_MODE=selfhost NO_COLOR=1 RUST_LOG=info "$relay" --port $U >"$d/relay.log" 2>&1 & echo $! >"$d/pids"
echo none > "$d/bus/mode"
bun $here/proxy.mjs $P $U "$d/bus/mode" >"$d/proxy.log" 2>&1 & echo $! >>"$d/pids"
for i in $(seq 1 40); do curl -s -o /dev/null -m 2 "http://127.0.0.1:$P/login" && break; sleep 0.5; done; echo "relay answers: $(curl -s -o /dev/null -w '%{http_code}' -m 5 "http://127.0.0.1:$P/login")"
echo "login/request: $(curl -s -m 20 -w ' %{http_code} %{time_total}s' -H 'Content-Type: application/json' -d '{"email":"probe@example.com"}' "http://127.0.0.1:$P/api/account/v1/login/request" | sed -E 's/[A-Za-z0-9_-]{20,}/<hidden>/g' | cut -c1-200)"; find "$d" -name 'magic-link-*.txt' | wc -l
if [ -n "${SIM_APP_REUSE:-}" ] && [ -d "$HOME/.cache/acc12-app/ferryx-simulator.app" ]; then app="$HOME/.cache/acc12-app/ferryx-simulator.app"; echo "BUILD reused"; else
bridge=crates/ferryx-mobile-ffi/src/attach_bridge.rs; [ -e "$bridge" ] || bridge=../$bridge
perl -0pi -e 's#(    let host = relay\n\s+\.strip_prefix\("https://"\))#    if let Some(port) = relay.strip_prefix("http://127.0.0.1:") {\n        return Ok((format!("ws://127.0.0.1:{port}/tunnel/opaque/{}", params.session_id), params.session_id.clone()));\n    }\n$1#' "$bridge"; echo "QA loopback lines: $(grep -c 'http://127.0.0.1:' "$bridge")"
(EXPO_PUBLIC_FERRYX_ACCOUNT_ORIGIN="http://127.0.0.1:$P" bash scripts/build-release.sh ios-simulator >"$d/build.log" 2>&1); rc=$?; git checkout -q -- "$bridge"; echo "BUILD rc=$rc"; [ $rc = 0 ] || { tail -40 "$d/build.log" | cut -c1-300; kill $(cat "$d/pids"); exit 1; }
rm -rf "$HOME/.cache/acc12-app"; mkdir -p "$HOME/.cache/acc12-app"; cp -R "$n/dist/release/ios-simulator/ferryx-simulator.app" "$HOME/.cache/acc12-app/"; app="$HOME/.cache/acc12-app/ferryx-simulator.app"; fi
id=$(/usr/libexec/PlistBuddy -c 'Print CFBundleIdentifier' "$app/Info.plist"); echo "APP $id"
real=$(perl -MCwd -e 'print Cwd::abs_path(shift)' "$cli"); for lib in "$(dirname "$real")/ffmpeg" "$(dirname "$real")/../Frameworks" "/Applications/Ferryx.app/Contents/Frameworks"; do [ -e "$lib/libavcodec.63.dylib" ] && { ln -sfn "$lib" "$d/ffmpeg"; echo "ffmpeg linked"; break; }; done; cp "$cli" "$d/ferryx-cli" && codesign --remove-signature "$d/ferryx-cli"; codesign -s - -f "$d/ferryx-cli" 2>&1; cli="$d/ferryx-cli"; xcrun clang -arch arm64 -dynamiclib -o "$d/port.dylib" $here/port.c; echo "port shim rc=$?"
fx(){ env -u FERRYX_BUILD_HOST HOME="$d/home" FERRYX_DATA_DIR="$d/data" FERRYX_RUNTIME_DIR="$d/run" FERRYX_LEGACY_RUNTIME_DIR="$d/run-old" DYLD_INSERT_LIBRARIES="$d/port.dylib" FERRYX_DIRECT_LOCAL_PORT=18978 "$@"; }
servant(){ while :; do
  if [ -e "$d/bus/mail" ]; then f=$(find "$d" -name 'magic-link-*.txt' | sort | tail -1); l=$(grep -ohE 'http://127[^"< ]*login[?]code=[A-Za-z0-9_.-]+' "$f" 2>/dev/null | head -1); [ -n "$l" ] && { rm "$d/bus/mail"; echo "$l" > "$d/bus/.l"; mv "$d/bus/.l" "$d/bus/link"; }; fi
  if [ -e "$d/bus/up" ]; then rm "$d/bus/up"; ( fx "$cli" up --no-service --origin "http://127.0.0.1:$P" --name "Studio" >"$d/up.log" 2>&1 </dev/null; echo "up rc=$?" >>"$d/up.log"; fx "$cli" --daemon >"$d/daemon.log" 2>&1 </dev/null & echo $! > "$d/daemon.pid" ) & 
    for i in $(seq 1 60); do c=$(grep -oE '[A-Z0-9]{4}-[A-Z0-9]{4}' "$d/up.log" 2>/dev/null | head -1); [ -n "$c" ] && break; sleep 0.5; done; echo "$c" > "$d/bus/.c"; mv "$d/bus/.c" "$d/bus/code"; fi
  if [ -e "$d/bus/ask" ]; then rm "$d/bus/ask"; rm -rf "$d/home2" "$d/data2"; mkdir -p "$d/home2" "$d/data2" "$d/run2"; chmod 700 "$d/run2"; : >"$d/up2.log"
    ( env -u FERRYX_BUILD_HOST HOME="$d/home2" FERRYX_DATA_DIR="$d/data2" FERRYX_RUNTIME_DIR="$d/run2" FERRYX_LEGACY_RUNTIME_DIR="$d/run2-old" "$cli" up --no-service --origin "http://127.0.0.1:$P" --name "Laptop" >"$d/up2.log" 2>&1 </dev/null ) &
    for i in $(seq 1 60); do c=$(grep -oE '[A-Z0-9]{4}-[A-Z0-9]{4}' "$d/up2.log" 2>/dev/null | head -1); [ -n "$c" ] && break; sleep 0.5; done; echo "$c" > "$d/bus/.c"; mv "$d/bus/.c" "$d/bus/code"; fi
  if [ -e "$d/bus/start-computer" ]; then rm "$d/bus/start-computer"; fx "$cli" --daemon >>"$d/daemon.log" 2>&1 </dev/null & fi
  if [ -e "$d/bus/stop-computer" ]; then rm "$d/bus/stop-computer"; pkill -f "$d/ferryx-cli"; echo 1 > "$d/bus/stopped"; fi
  if [ -e "$d/bus/revoke" ]; then rm "$d/bus/revoke"; db=$(find "$d/account" -name '*.sqlite*' -o -name '*.db' | grep -v 'wal\|shm' | head -1); echo "sessions removed: $(sqlite3 "$db" 'PRAGMA busy_timeout=5000; DELETE FROM sessions; SELECT changes();' | tail -1)" >> "$d/servant.log"; echo 1 > "$d/bus/revoked"; fi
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
[[app, 'dev.fx.acc12'], [ui, 'dev.fx.acc12.ui']].each { |t, id| t.build_configurations.each { |c| c.build_settings.merge!('PRODUCT_BUNDLE_IDENTIFIER' => id, 'SWIFT_VERSION' => '5.0', 'GENERATE_INFOPLIST_FILE' => 'YES', 'CODE_SIGNING_ALLOWED' => 'NO') } }
ui.build_configurations.each { |c| c.build_settings['TEST_TARGET_NAME'] = 'P' }
p.save
s = Xcodeproj::XCScheme.new; s.add_build_target(app); s.add_test_target(ui); s.set_launch_target(app); s.save_as('P.xcodeproj', 'P', true)
RB
xp=$(ls -d /opt/homebrew/Cellar/cocoapods/*/libexec/gems/xcodeproj-* /opt/homebrew/lib/ruby/gems/*/gems/xcodeproj-* "$HOME"/.gem/ruby/*/gems/xcodeproj-* "$HOME"/.local/share/gem/ruby/*/gems/xcodeproj-* /Library/Ruby/Gems/*/gems/xcodeproj-* 2>/dev/null | head -1); echo "xcodeproj $xp"; head -12 "$(readlink -f "$(which pod)")" | cut -c1-200
gems=$(dirname "$(dirname "$xp")"); rb=$(head -1 "$gems/bin/pod" | sed 's/^#! *//;s/ .*//'); [ -x "$rb" ] || rb=/opt/homebrew/opt/ruby/bin/ruby
GEM_HOME="$gems" "$rb" gen.rb 2>&1 | head -5; echo "ruby $rb"; ls "$xp/lib" | head -3; id -un
[ -d P.xcodeproj ] || { kill $(cat "$d/pids"); exit 1; }
rt=$(xcrun simctl list runtimes | grep -o 'com.apple.CoreSimulator.SimRuntime.iOS-[0-9-]*' | tail -1)
dev=$(xcrun simctl create fx-acc12 "iPhone 16" "$rt")
trap 'mine | xargs kill 2>/dev/null; kill $(cat "$d/pids" "$d/daemon.pid" 2>/dev/null) 2>/dev/null; xcrun simctl delete "$dev" >/dev/null 2>&1' EXIT
xcrun simctl boot "$dev"; xcrun simctl bootstatus "$dev" >/dev/null; xcrun simctl install "$dev" "$app"
export TEST_RUNNER_APP="$id" TEST_RUNNER_BUS="$d/bus" TEST_RUNNER_SHOTS="$d/shots"
one(){ TEST_RUNNER_LOOK="$2" xcodebuild test -project P.xcodeproj -scheme P -destination "id=$dev" -derivedDataPath DD -only-testing:"U/T/$1" >"$d/test-$1.log" 2>&1; rc=$?; echo "TEST $2$1 rc=$rc"; grep -E 'error:|Executed|^FILL' "$d/test-$1.log" | cut -c1-260 | sort -u | head -8; return $rc; }
if one testA_happy light-; then
xcrun simctl ui "$dev" appearance dark; one testB_look dark-
xcrun simctl ui "$dev" appearance light; xcrun simctl ui "$dev" content_size accessibility-extra-large; one testB_look large-
xcrun simctl ui "$dev" content_size large
one testC_states state-; one testD_revoked revoked-
xcrun simctl ui "$dev" appearance dark; one testE_signedOutLook dark-
xcrun simctl ui "$dev" appearance light; xcrun simctl ui "$dev" content_size accessibility-extra-large; one testE_signedOutLook large-
fi
strip(){ sed -E 's/[A-Z0-9]{4}-[A-Z0-9]{4}/<code>/g; s/(code=|token[":= ]+|Bearer )[A-Za-z0-9_.-]{8,}/\1<hidden>/g' "$1" | cut -c1-220; }
echo "=== up"; strip "$d/up.log" | tail -12; echo "=== daemon"; strip "$d/daemon.log" | tail -6; find "$d/data" "$d/home" -name '*.log' | head -5 | while read -r f; do echo "-- $f"; strip "$f" | grep -iE 'relay_client|lease|tunnel|attach' | cut -c1-230 | tail -14; done; echo "=== proxy"; sort "$d/proxy.log" | uniq -c | sort -rn | head -30; echo "=== relay"; strip "$d/relay.log" | grep -iE 'warn|error|control|machine|session' | cut -c1-230 | tail -12; echo "=== servant"; cat "$d/servant.log" 2>/dev/null
[ -e "$d/shots/tree.txt" ] && { echo "=== tree"; grep -E 'identifier|label' "$d/shots/tree.txt" | cut -c1-170 | head -50; }
cd "$d/shots"; for f in *.png; do sips -Z 1200 "$f" >/dev/null 2>&1; done; tar cf ../shots.tar *.png 2>/dev/null; emit shots ../shots.tar
