#!/usr/bin/env bash
# Checks this Linux host for what scripts/qa/all-device-sync/run.mjs needs and installs what is
# missing: packages with root or passwordless sudo, tauri-driver into a directory of the run.
#   setup.sh TOOLS_DIR
# Prints KEY=PATH lines for run.mjs on stdout; everything else goes to stderr. Stops with the name
# of the missing tool when it may not install it.
set -euo pipefail

say() { printf 'setup: %s\n' "$*" >&2; }
die() { say "$*"; exit 1; }

[ "$(uname -s)" = Linux ] || die "Linux only"
[ $# -eq 1 ] || die "usage: setup.sh TOOLS_DIR"
mkdir -p "$1"
tools=$(cd "$1" && pwd -P)

first_file() {
  local file
  for file in "$@"; do
    if [ -x "$file" ]; then printf '%s\n' "$file"; return 0; fi
  done
  return 1
}
# WebKitGTK keeps its driver and its small browser out of PATH on some distributions.
locate() {
  command -v "$1" 2>/dev/null && return 0
  first_file /usr/lib/webkit2gtk-4.1/"$1" /usr/lib/*/webkit2gtk-4.1/"$1" \
    /usr/libexec/webkit2gtk-4.1/"$1" /usr/lib/*/libexec/webkit2gtk-4.1/"$1"
}

if command -v pacman >/dev/null; then
  manager=pacman
elif command -v apt-get >/dev/null; then
  manager=apt
else
  manager=none
fi
package_of() {
  case "$manager:$1" in
    pacman:Xvfb) echo xorg-server-xvfb ;;
    pacman:openbox | apt:openbox) echo openbox ;;
    pacman:dbus-daemon) echo dbus ;;
    pacman:xdotool | apt:xdotool) echo xdotool ;;
    pacman:WebKitWebDriver | pacman:MiniBrowser) echo webkit2gtk-4.1 ;;
    apt:Xvfb) echo xvfb ;;
    apt:dbus-daemon) echo dbus-x11 ;;
    apt:WebKitWebDriver) echo webkit2gtk-driver ;;
  esac
}

if [ "$(id -u)" -eq 0 ]; then
  root=()
elif sudo -n true 2>/dev/null; then
  root=(sudo -n)
else
  root=(false)
fi

missing=() packages=()
for tool in Xvfb openbox dbus-daemon xdotool WebKitWebDriver MiniBrowser; do
  locate "$tool" >/dev/null && continue
  missing+=("$tool")
  package=$(package_of "$tool")
  [ -n "$package" ] || die "missing tool: $tool (no package known for it here)"
  packages+=("$package")
done
if [ ${#missing[@]} -gt 0 ]; then
  [ "${root[*]:-}" != false ] || die "missing tool: ${missing[*]} (packages: ${packages[*]}); no right to install"
  say "installing ${packages[*]}"
  if [ "$manager" = pacman ]; then
    "${root[@]}" pacman -S --needed --noconfirm "${packages[@]}" >&2
  else
    "${root[@]}" apt-get update -qq >&2
    "${root[@]}" env DEBIAN_FRONTEND=noninteractive apt-get install -y -qq --no-install-recommends "${packages[@]}" >&2
  fi
  for tool in "${missing[@]}"; do
    locate "$tool" >/dev/null || die "missing tool: $tool (still absent after installing its package)"
  done
fi

for tool in git cargo curl python3; do
  command -v "$tool" >/dev/null || die "missing tool: $tool"
done

driver=$(command -v tauri-driver || first_file "$tools/bin/tauri-driver") || {
  say "building tauri-driver into $tools"
  cargo install tauri-driver --locked --root "$tools" >&2
  driver="$tools/bin/tauri-driver"
}

# A desktop opens no browser tab without the Chromium engine: the published one this source names.
engine=$(first_file "$tools"/engine/ferryx_engine "$tools"/engine/*/ferryx_engine) || {
  source=$(cd "$(dirname "$0")/../../.." && pwd -P)/crates/ferryx-browser/src/browser/engine_install.rs
  manifest=$(grep -A1 '^pub const MANIFEST_URL' "$source" | grep -o 'https://[^"]*') || die "no engine address in $source"
  say "fetching the browser engine of $manifest"
  curl -fsSL --retry 3 "$manifest" -o "$tools/engine.json"
  read -r url sha < <(python3 -c 'import json, sys
artifact = json.load(open(sys.argv[1]))["platforms"][sys.argv[2]]
print(artifact["url"], artifact["sha256"])' "$tools/engine.json" "linux-$(uname -m)")
  curl -fsSL --retry 3 "$url" -o "$tools/engine.zip"
  echo "$sha  $tools/engine.zip" | sha256sum --check --quiet >&2 || die "the browser engine does not match its manifest"
  python3 - "$tools/engine.zip" "$tools/engine" <<'EOF'
import os, sys, zipfile
with zipfile.ZipFile(sys.argv[1]) as archive:
    for entry in archive.infolist():
        file = archive.extract(entry, sys.argv[2])
        if entry.external_attr >> 16 and not entry.is_dir():
            os.chmod(file, entry.external_attr >> 16 & 0o777)
EOF
  rm "$tools/engine.zip"
  engine=$(first_file "$tools"/engine/ferryx_engine "$tools"/engine/*/ferryx_engine) ||
    die "missing tool: ferryx_engine (not in $url)"
}

printf 'tauriDriver=%s\nwebKitWebDriver=%s\nminiBrowser=%s\nbrowserEngine=%s\n' \
  "$driver" "$(locate WebKitWebDriver)" "$(locate MiniBrowser)" "$(dirname "$engine")"
