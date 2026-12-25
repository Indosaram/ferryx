#!/bin/bash
# Removes the installed FerryxMic.driver and restarts coreaudiod. Must run as root.
# Safe to run when nothing is installed.
set -euo pipefail

hal=/Library/Audio/Plug-Ins/HAL
name=FerryxMic.driver

[ "$(id -u)" -eq 0 ] || { echo "uninstall.sh: must run as root" >&2; exit 2; }

rm -rf "$hal"/.FerryxMic.install.*
if [ -e "$hal/$name" ]; then
  rm -rf "${hal:?}/$name"
  # macOS 14.4 and later refuse `kickstart -k` on coreaudiod; launchd starts a killed one again.
  killall coreaudiod || launchctl kickstart -k system/com.apple.audio.coreaudiod
  echo "removed $hal/$name"
else
  echo "FerryxMic is not installed"
fi
