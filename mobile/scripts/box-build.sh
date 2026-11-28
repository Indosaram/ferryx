#!/usr/bin/env bash
set -euo pipefail
export PATH="$HOME/.bun/bin:$HOME/.cargo/bin:/opt/homebrew/bin:/usr/local/bin:$PATH"
cd "$(dirname "$0")/.."

echo "== toolchain =="
command -v bun >/dev/null 2>&1 || { curl -fsSL https://bun.sh/install | bash; }
export PATH="$HOME/.bun/bin:$PATH"
command -v cargo >/dev/null 2>&1 || { curl -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal; }
export PATH="$HOME/.cargo/bin:$PATH"
bun --version; cargo --version
rustup target add aarch64-apple-ios aarch64-apple-ios-sim 2>&1 | tail -2

echo "== cargo proxy (box VM egress) =="
mkdir -p ~/.cargo
if [ -n "${http_proxy:-}" ]; then
  cat > ~/.cargo/config.toml <<CFG
[http]
proxy = "${http_proxy}"
timeout = 120
CFG
  echo "cargo proxy set"
else
  echo "no http_proxy; direct"
fi

echo "== git proxy (box VM egress) =="
if [ -n "${http_proxy:-}" ]; then
  git config --global http.proxy "${http_proxy}"
  git config --global https.proxy "${http_proxy}"
  git config --global url."https://github.com/".insteadOf "git@github.com:"
  echo "git proxy set"
else
  echo "no http_proxy; direct"
fi

echo "== tauri cli (local) =="
bun add -d @tauri-apps/cli@^2.0.0 2>&1 | tail -2
ls node_modules/@tauri-apps/cli/tauri.js >/dev/null && echo "cli ok"

echo "== patch tauri conf =="
python3 - <<'PY'
import json, pathlib
p = pathlib.Path("src-tauri/tauri.conf.json")
d = json.loads(p.read_text())
b = d.setdefault("build", {})
b["frontendDist"] = "../ui-dist"
b["beforeBuildCommand"] = ""
p.write_text(json.dumps(d, indent=2))
print("frontendDist =", b["frontendDist"])
PY

echo "== js deps =="
bun install --frozen-lockfile 2>&1 | tail -3

echo "== ensure dirs =="
mkdir -p src-tauri/gen/apple/Externals/arm64 src-tauri/gen/apple/Externals/x86_64 src-tauri/gen/apple/assets

echo "== clear stale generated CarPlay sources =="
rm -rf src-tauri/gen/apple/CarPlay

echo "== ios init =="
FERRYX_CARPLAY=1 APPLE_DEVELOPMENT_TEAM=5DUM8WPB4C bun run ios:init 2>&1 | tail -4

echo "== tauri ios build (simulator, debug) =="
set +e
bun scripts/tauri.mjs ios build --debug --target aarch64-sim > /tmp/ios-build.log 2>&1
BUILD_RC=$?
set -e
echo "build rc=$BUILD_RC"
grep -E "error:|warning: .*CarPlay|\.swift:[0-9]+:[0-9]+|BUILD (OK|FAILED)" /tmp/ios-build.log | head -30 || true
tail -6 /tmp/ios-build.log
if [ "$BUILD_RC" -ne 0 ]; then exit "$BUILD_RC"; fi

APP=src-tauri/gen/apple/build/arm64-sim/Ferryx.app
echo "== VERIFY: app bundle =="
ls -d "$APP" || { echo "MISSING APP"; exit 1; }
echo "-- entitlements:"
codesign -d --entitlements :- "$APP" 2>/dev/null | grep -iE "carplay|application-identifier|aps-environment" || echo "(none)"
echo "-- Info.plist CarPlay scene:"
plutil -extract UIApplicationSceneManifest xml1 -o - "$APP/Info.plist" 2>/dev/null | grep -iE "CPTemplate|CarPlay" || echo "(none)"
echo "-- CarPlay swift symbols:"
nm -a "$APP/Ferryx" 2>/dev/null | grep -ci carplay || true
echo "-- CarPlay files compiled:"
find src-tauri/gen/apple -name 'CarPlay*.swift' -o -name 'FerryxCarPlay*' | head -8
echo "== BUILD OK =="
