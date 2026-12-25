#!/bin/bash
# Installs a FerryxMic.driver bundle into the system HAL plug-in folder and restarts
# coreaudiod so it loads. Must run as root. An existing install is replaced in place.
set -euo pipefail

hal=/Library/Audio/Plug-Ins/HAL
name=FerryxMic.driver

[ $# -eq 1 ] || { echo "usage: install.sh <path/to/FerryxMic.driver>" >&2; exit 2; }
[ "$(id -u)" -eq 0 ] || { echo "install.sh: must run as root" >&2; exit 2; }

src=${1%/}
[ "$(basename "$src")" = "$name" ] || { echo "install.sh: expected a bundle named $name" >&2; exit 2; }
[ -f "$src/Contents/Info.plist" ] && [ -f "$src/Contents/MacOS/FerryxMic" ] \
  || { echo "install.sh: $src is not a FerryxMic driver bundle" >&2; exit 2; }
codesign --verify --strict "$src" || { echo "install.sh: $src has no valid signature" >&2; exit 1; }

mkdir -p "$hal"
stage=$(mktemp -d "$hal/.FerryxMic.install.XXXXXX")
trap 'rm -rf "$stage"' EXIT
ditto "$src" "$stage/$name"
chown -R root:wheel "$stage/$name"
chmod -R go-w "$stage/$name"
rm -rf "${hal:?}/$name"
mv "$stage/$name" "$hal/$name"

# macOS 14.4 and later refuse `kickstart -k` on coreaudiod; launchd starts a killed one again.
killall coreaudiod || launchctl kickstart -k system/com.apple.audio.coreaudiod
echo "installed $hal/$name"
