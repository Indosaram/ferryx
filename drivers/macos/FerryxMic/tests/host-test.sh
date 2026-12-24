#!/bin/bash
# End-to-end check of FerryxMic on a disposable macOS host with passwordless sudo:
# build, install, device listing, loopback tone, reinstall over an existing install,
# uninstall while a client holds the microphone open, and residue checks.
# Never run it on a machine whose audio setup matters: it restarts coreaudiod.
set -u

here=$(cd "$(dirname "$0")/.." && pwd)
build=${FERRYXMIC_BUILD_DIR:-$here/build}
tool=$build/ferryxmic-loopback
hal=/Library/Audio/Plug-Ins/HAL
work=$(mktemp -d)
failures=0

step() { printf '\n== %s\n' "$*"; }
check() {
  if [ "$1" = 0 ]; then echo "PASS: $2"; else echo "FAIL: $2"; failures=$((failures + 1)); fi
}
profiler_count() { system_profiler SPAudioDataType 2>/dev/null | grep -c "^ *$1:\$"; }
# coreaudiod reloads plug-ins asynchronously after a kickstart; wait for the
# expected probe outcome instead of sleeping a fixed time.
wait_probe() {
  local want=$1 deadline=$(( $(date +%s) + 20 ))
  while :; do
    "$tool" --probe >"$work/probe.json" 2>&1; local rc=$?
    if { [ "$want" = installed ] && [ $rc = 0 ]; } || { [ "$want" = absent ] && [ $rc != 0 ]; }; then
      cat "$work/probe.json"; return 0
    fi
    [ "$(date +%s)" -lt "$deadline" ] || { cat "$work/probe.json"; return 1; }
    /bin/sleep 0.2
  done
}
cleanup() {
  [ -n "${holder:-}" ] && kill -TERM "$holder" 2>/dev/null
  sudo -n bash "$here/uninstall.sh" >/dev/null 2>&1
  rm -rf "$work"
}
trap cleanup EXIT

sudo -n true || { echo "host-test.sh: needs passwordless sudo"; exit 2; }
echo "host: $(hostname) macOS $(sw_vers -productVersion) $(uname -m)"

step "build"
bash "$here/build.sh" || { echo "FAIL: build"; exit 1; }
echo "lipo -archs FerryxMic: $(lipo -archs "$build/FerryxMic.driver/Contents/MacOS/FerryxMic")"

step "baseline"
sudo -n bash "$here/uninstall.sh"
wait_probe absent
before_mic=$(profiler_count "Ferryx Microphone")
before_writer=$(profiler_count "Ferryx Microphone Writer")
echo "system_profiler before: Ferryx Microphone=$before_mic Writer=$before_writer"
check $(( before_mic + before_writer )) "no Ferryx devices before install"

step "install"
sudo -n bash "$here/install.sh" "$build/FerryxMic.driver"
wait_probe installed; check $? "devices resolve after install (writer hidden, versions match)"
after_mic=$(profiler_count "Ferryx Microphone")
after_writer=$(profiler_count "Ferryx Microphone Writer")
echo "system_profiler after: Ferryx Microphone=$after_mic Writer=$after_writer"
check $(( after_mic == 1 ? 0 : 1 )) "system_profiler lists Ferryx Microphone"
check "$after_writer" "system_profiler does not list the writer"
system_profiler SPAudioDataType 2>/dev/null | grep -A8 "^ *Ferryx Microphone:\$"

step "loopback"
"$tool" --loopback; check $? "1 kHz tone written to the writer is recorded from Ferryx Microphone"

step "reinstall over an existing install"
sudo -n bash "$here/install.sh" "$build/FerryxMic.driver"
wait_probe installed; check $? "devices resolve after reinstall"
copies=$(ls -d "$hal"/FerryxMic.driver "$hal"/.FerryxMic.install.* 2>/dev/null | wc -l | tr -d ' ')
echo "HAL entries after reinstall: $copies"
check $(( copies == 1 ? 0 : 1 )) "exactly one FerryxMic bundle, no staging residue"
"$tool" --loopback; check $? "loopback after reinstall"

step "uninstall while a client holds the microphone"
"$tool" --hold >"$work/hold.log" 2>&1 &
holder=$!
deadline=$(( $(date +%s) + 10 ))
until grep -q '^HOLDING$' "$work/hold.log" 2>/dev/null || [ "$(date +%s)" -ge "$deadline" ]; do /bin/sleep 0.1; done
grep -q '^HOLDING$' "$work/hold.log"; check $? "client opened Ferryx Microphone"
t0=$(date +%s)
sudo -n bash "$here/uninstall.sh"; rc=$?
echo "uninstall took $(( $(date +%s) - t0 )) s"
check $rc "uninstall succeeds while the device is open"
wait_probe absent; check $? "devices gone after uninstall"
check "$(profiler_count "Ferryx Microphone")" "system_profiler no longer lists Ferryx Microphone"
kill -TERM "$holder" 2>/dev/null
deadline=$(( $(date +%s) + 10 ))
while kill -0 "$holder" 2>/dev/null && [ "$(date +%s)" -lt "$deadline" ]; do /bin/sleep 0.1; done
if kill -0 "$holder" 2>/dev/null; then
  kill -KILL "$holder"; check 1 "holding client exits after the device disappeared"
else
  wait "$holder"; check $? "holding client exits cleanly after the device disappeared"
fi
holder=""
cat "$work/hold.log"

step "residue"
sudo -n bash "$here/uninstall.sh"
residue=$(ls -d "$hal"/FerryxMic.driver "$hal"/.FerryxMic.install.* 2>/dev/null | wc -l | tr -d ' ')
echo "HAL entries after uninstall: $residue"
check "$residue" "no FerryxMic files left in $hal"
final_mic=$(profiler_count "Ferryx Microphone")
echo "system_profiler final: Ferryx Microphone=$final_mic"
check "$final_mic" "system_profiler clean after uninstall"

echo
echo "RESULT: $([ $failures = 0 ] && echo PASS || echo "FAIL ($failures)")"
[ $failures = 0 ]
