#!/bin/bash
# Hidden-UID checkpoint: builds a minimal plug-in with one hidden output device, installs it,
# checks kAudioHardwarePropertyTranslateUIDToDevice resolves the hidden UID, then removes it.
# Needs passwordless sudo on a disposable macOS host.
set -u
here=$(cd "$(dirname "$0")" && pwd)
aspl=$(cd "$here/../../../third_party/libASPL" && pwd) || exit 2
# macOS 14.4 and later refuse `kickstart -k` on coreaudiod; launchd starts a killed one again.
restart_audio() {
  sudo -n killall coreaudiod || sudo -n launchctl kickstart -k system/com.apple.audio.coreaudiod
}
work=$(mktemp -d); cd "$work" || exit 2
echo "== host: $(hostname) $(sw_vers -productVersion) $(uname -m)"
sudo -n true || { echo "CHECKPOINT: no passwordless sudo"; exit 2; }
cp "$here"/plugin.cpp "$here"/probe.cpp . || exit 2
b=FerryxCheckpoint.driver
mkdir -p $b/Contents/MacOS
clang++ -std=c++17 -arch arm64 -O2 -bundle -I"$aspl/include" -I"$aspl/src" "$aspl"/src/*.cpp plugin.cpp \
  -framework CoreFoundation -framework CoreAudio -o $b/Contents/MacOS/FerryxCheckpoint || exit 2
cat >$b/Contents/Info.plist <<'PL'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>CFBundleExecutable</key><string>FerryxCheckpoint</string>
<key>CFBundleIdentifier</key><string>dev.ferryx.checkpoint</string>
<key>CFBundleName</key><string>FerryxCheckpoint</string>
<key>CFBundlePackageType</key><string>BNDL</string>
<key>CFBundleVersion</key><string>1</string>
<key>CFPlugInFactories</key><dict><key>6C1C3E5A-0E8B-4B4B-9C55-3E1F5E0C0F01</key><string>FerryxCheckpointEntryPoint</string></dict>
<key>CFPlugInTypes</key><dict><key>443ABAB8-E7B3-491A-B985-BEB9187030DB</key><array><string>6C1C3E5A-0E8B-4B4B-9C55-3E1F5E0C0F01</string></array></dict>
<key>AudioServerPlugIn_MachServices</key><array/>
<key>sandboxSafe</key><true/>
</dict></plist>
PL
codesign --force -s - $b || exit 2
clang++ -std=c++17 -arch arm64 probe.cpp -framework CoreFoundation -framework CoreAudio -o probe || exit 2
echo "== lipo: $(lipo -archs $b/Contents/MacOS/FerryxCheckpoint)"
sudo -n rm -rf /Library/Audio/Plug-Ins/HAL/$b
sudo -n cp -R $b /Library/Audio/Plug-Ins/HAL/ || exit 2
restart_audio
rc=1
for _ in $(seq 1 100); do
  out=$(./probe) && { rc=0; break; }
  /bin/sleep 0.1
done
echo "== probe: $out"
echo "== system_profiler mentions checkpoint device: $(system_profiler SPAudioDataType 2>/dev/null | grep -c 'Ferryx Checkpoint')"
sudo -n rm -rf /Library/Audio/Plug-Ins/HAL/$b
restart_audio
for _ in $(seq 1 100); do
  ./probe >/dev/null 2>&1 || break
  /bin/sleep 0.1
done
echo "== after uninstall: $(./probe)"
echo "== HAL dir residue: $(find /Library/Audio/Plug-Ins/HAL -maxdepth 1 -name 'FerryxCheckpoint*' | wc -l | tr -d ' ')"
echo "CHECKPOINT_RESULT=$([ $rc = 0 ] && echo PASS || echo FAIL)"
rm -rf "$work"
exit $rc
