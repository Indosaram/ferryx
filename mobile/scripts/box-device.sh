#!/usr/bin/env bash
# Development-signed build for a physical iPhone. The job runs on a box Mac, so the signing
# assets and the publish token are handed in through the environment rather than baked in:
#   SIGN_P12, SIGN_P12_PASS, SIGN_PROFILE  paths to the .p12, its password, and the
#                                          .mobileprovision to sign with
#   GH_TOK                                 token for publishing the .ipa to a GitHub release
#                                         (skipped when unset)
# Locally, `mobile/scripts/box-signed.sh` copies those assets into the upload and calls this.
set -euo pipefail
SIGN_P12="${SIGN_P12:-/tmp/ids.p12}"
SIGN_P12_PASS="${SIGN_P12_PASS:-}"
SIGN_PROFILE="${SIGN_PROFILE:-/tmp/dev.mobileprovision}"
for f in "$SIGN_P12" "$SIGN_PROFILE"; do
  [ -f "$f" ] || { echo "missing signing asset: $f" >&2; exit 2; }
done
export PATH="$HOME/.bun/bin:$HOME/.cargo/bin:/opt/homebrew/bin:/usr/local/bin:$PATH"
HERE="$(cd "$(dirname "$0")" && pwd)"
if [ -d "$HERE/../../ui" ]; then ROOT="$(cd "$HERE/../.." && pwd)"; else ROOT="$(cd "$HERE/.." && pwd)"; fi
cd "$ROOT"

command -v bun >/dev/null 2>&1 || curl -fsSL https://bun.sh/install | bash
export PATH="$HOME/.bun/bin:$PATH"
command -v cargo >/dev/null 2>&1 || curl -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal
export PATH="$HOME/.cargo/bin:$PATH"
rustup target add aarch64-apple-ios 2>&1 | tail -1
[ -n "${http_proxy:-}" ] && { mkdir -p ~/.cargo; printf '[http]\nproxy = "%s"\ntimeout = 120\n' "${http_proxy}" > ~/.cargo/config.toml; git config --global http.proxy "${http_proxy}"; git config --global https.proxy "${http_proxy}"; git config --global url."https://github.com/".insteadOf "git@github.com:"; }

echo "== signing =="
KC=~/Library/Keychains/dev.keychain-db
security delete-keychain "$KC" 2>/dev/null || true
security create-keychain -p dev "$KC"
security set-keychain-settings -lut 21600 "$KC"
security unlock-keychain -p dev "$KC"
security import "$SIGN_P12" -k "$KC" -P "$SIGN_P12_PASS" -T /usr/bin/codesign -T /usr/bin/security >/dev/null
security set-key-partition-list -S apple-tool:,apple:,codesign: -s -k dev "$KC" >/dev/null 2>&1 || true
security list-keychains -d user -s "$KC" ~/Library/Keychains/login.keychain-db /Library/Keychains/System.keychain
mkdir -p ~/Library/MobileDevice/Provisioning\ Profiles
UUID=$(security cms -D -i "$SIGN_PROFILE" | plutil -extract UUID raw -o - -)
NAME=$(security cms -D -i "$SIGN_PROFILE" | plutil -extract Name raw -o - -)
cp "$SIGN_PROFILE" ~/Library/MobileDevice/Provisioning\ Profiles/$UUID.mobileprovision
echo "profile: $NAME ($UUID)"

echo "== ui =="
# A mobile-only upload ships the prebuilt bundle at ui-dist/; a repo-root upload has ui/ and
# builds it. Test both locations rather than inferring from ROOT.
if [ -d "$ROOT/ui-dist" ]; then
  echo "using shipped ui-dist"
elif [ -d "$ROOT/ui" ]; then
  cd "$ROOT/ui"
  bun install --frozen-lockfile 2>&1 | tail -1
  bun run --bun tsc 2>&1 | tail -2
  bun run --bun vite build --config vite.mobile.config.ts 2>&1 | tail -3
  cd "$ROOT"
  rm -rf mobile/ui-dist && cp -R ui/dist-mobile mobile/ui-dist
else
  echo "no ui-dist and no ui/: the UI bundle is missing from the upload"; exit 1
fi

echo "== mobile =="
# ROOT is already the mobile package for a mobile-only upload, and the repo root otherwise.
if [ -d "$ROOT/mobile/src-tauri" ]; then cd "$ROOT/mobile"; else cd "$ROOT"; fi
bun add -d @tauri-apps/cli@^2.0.0 2>&1 | tail -1
bun install --frozen-lockfile 2>&1 | tail -1
python3 - <<'PY'
import json, pathlib
p = pathlib.Path("src-tauri/tauri.conf.json")
d = json.loads(p.read_text()); b = d.setdefault("build", {})
b["frontendDist"] = "../ui-dist"; b["beforeBuildCommand"] = ""
p.write_text(json.dumps(d, indent=2))
PY
rm -rf src-tauri/gen/apple/CarPlay
mkdir -p src-tauri/gen/apple/Externals/arm64 src-tauri/gen/apple/Externals/x86_64 src-tauri/gen/apple/assets

echo "== init =="
FERRYX_CARPLAY=1 APPLE_DEVELOPMENT_TEAM=5DUM8WPB4C APPLE_PROVISIONING_PROFILE="$NAME" APPLE_CODE_SIGN_IDENTITY="Apple Development" bun run ios:init 2>&1 | tail -2

echo "== export options (development) =="
cat > src-tauri/gen/apple/ExportOptions.plist <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>method</key><string>debugging</string>
<key>signingStyle</key><string>manual</string>
<key>teamID</key><string>5DUM8WPB4C</string>
<key>provisioningProfiles</key><dict><key>com.ferryx.mobile</key><string>__PROFILE_NAME__</string></dict>
</dict></plist>
PLIST
python3 - "$NAME" <<'PY'
import pathlib, sys
p = pathlib.Path("src-tauri/gen/apple/ExportOptions.plist")
p.write_text(p.read_text().replace("__PROFILE_NAME__", sys.argv[1]))
PY

echo "== build =="
set +e
APPLE_DEVELOPMENT_TEAM=5DUM8WPB4C APPLE_PROVISIONING_PROFILE="$NAME" bun scripts/tauri.mjs ios build --target aarch64 > /tmp/dev.log 2>&1
RC=$?
set -e
echo "rc=$RC"
grep -E "error:|Finished|Exported|\.ipa" /tmp/dev.log | head -12
[ "$RC" -ne 0 ] && { tail -12 /tmp/dev.log; exit "$RC"; }

IPA=$(find src-tauri/gen/apple -name "*.ipa" -newermt "-40 minutes" | head -1)
echo "ipa=$IPA"; ls -la "$IPA"
mkdir -p "$ROOT/box-out"
cp "$IPA" "$ROOT/box-out/Ferryx-dev.ipa"
echo "copied to box-out/Ferryx-dev.ipa"
# box's artifact channel truncates at ~10 KB, so a multi-MB bundle cannot come back that way.
# box artifacts truncate at ~10 KB and the VM egress proxy blocks generic file hosts, so the
# build and its handoff must happen in one job: publish to a GitHub release the caller fetches.
echo "== publish =="
if [ -n "${GH_TOK:-}" ]; then
  TAG="carplay-dev-$(date +%Y%m%d-%H%M%S)"
  # A dev build must never become the repository's "Latest" release: install.sh and the relay
  # resolve `releases/latest/download/...`, which then 404s on every product artifact.
  GH_TOKEN="$GH_TOK" gh release create "$TAG" "$IPA" --repo Indosaram/ferryx \
    --prerelease --latest=false \
    --title "$TAG" --notes "CarPlay dev build for device install" 2>&1 | tail -2
  echo "TAG=$TAG"
else
  echo "(no GH_TOK; skipping publish)"
fi
echo "== DEV IPA OK =="
