#!/bin/bash
# Installs or removes the FerryxMic HAL plug-in. The app compiles this text in and hands it to
# `/bin/bash -p -c` as root, so no user-writable file is ever executed.
#   install <FerryxMic.driver> | uninstall | verify <FerryxMic.driver>
# Exit: 30 signature rejected, 31 changed but audio needs a restart, 32 no driver bundle, 33 not root.
set -euo pipefail
export PATH=/usr/bin:/bin:/usr/sbin:/sbin

hal=/Library/Audio/Plug-Ins/HAL
name=FerryxMic.driver
requirement='=anchor apple generic and identifier "dev.ferryx.FerryxMic" and certificate 1[field.1.2.840.113635.100.6.2.6] exists and certificate leaf[field.1.2.840.113635.100.6.1.13] exists and certificate leaf[subject.OU] = "5DUM8WPB4C"'

verify() {
  codesign --verify --strict --deep -R "$requirement" "$1" || exit 30
}

restart_audio() {
  killall coreaudiod || launchctl kickstart -k system/com.apple.audio.coreaudiod || exit 31
}

require_root() {
  [ "$(id -u)" -eq 0 ] || exit 33
}

case "${1:-}" in
  verify)
    verify "$2"
    ;;
  install)
    require_root
    src=${2%/}
    [ -f "$src/Contents/Info.plist" ] && [ ! -L "$src" ] || exit 32
    mkdir -p "$hal"
    stage=$(mktemp -d "$hal/.FerryxMic.install.XXXXXX")
    # A run that dies between the two renames puts the previous driver back before cleaning up.
    restore() {
      if [ -e "$stage/previous" ] && [ ! -e "$hal/$name" ]; then
        mv "$stage/previous" "$hal/$name" || return
      fi
      rm -rf "$stage"
    }
    trap restore EXIT
    ditto "$src" "$stage/$name"
    chown -R root:wheel "$stage/$name"
    # ditto carries the source's ACLs and modes; either could let a user rewrite the driver.
    chmod -RN "$stage/$name"
    chmod -R u=rwX,go=rX "$stage/$name"
    # Only the root-owned copy is verified: the source can change under the user's feet.
    verify "$stage/$name"
    if [ -e "$hal/$name" ]; then mv "$hal/$name" "$stage/previous"; fi
    mv "$stage/$name" "$hal/$name"
    restart_audio
    ;;
  uninstall)
    require_root
    rm -rf "$hal"/.FerryxMic.install.*
    if [ -e "$hal/$name" ]; then
      rm -rf "${hal:?}/$name"
      restart_audio
    fi
    ;;
  *)
    exit 2
    ;;
esac
