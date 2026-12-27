#!/usr/bin/env bash
# Signed App Store archive for the CarPlay voice surface.
# Runs from the MONOREPO ROOT on the box VM: box uploads tracked files only, so the UI is
# built here from `ui/` rather than shipped as a prebuilt `mobile/ui-dist`.
#
# Signing assets are handed in through the environment, never baked into this file:
#   SIGN_P12, SIGN_P12_PASS, SIGN_PROFILE  the distribution .p12, its password, and the
#                                          App Store .mobileprovision
#   ASC_KEY_B64, ASC_KEY_ID, ASC_ISSUER    optional TestFlight upload credentials
#   FERRYX_GOOGLE_IOS_CLIENT_ID, FERRYX_MAIL_GMAIL_TOPIC
#                                          mail settings (mobile/README.md); the end of the
#                                          build log warns about a missing one
set -euo pipefail
SIGN_P12="${SIGN_P12:-/tmp/dist.p12}"
SIGN_P12_PASS="${SIGN_P12_PASS:-}"
SIGN_PROFILE="${SIGN_PROFILE:-/tmp/dist.mobileprovision}"
for f in "$SIGN_P12" "$SIGN_PROFILE"; do
  [ -f "$f" ] || { echo "missing signing asset: $f" >&2; exit 2; }
done
export PATH="$HOME/.bun/bin:$HOME/.cargo/bin:/opt/homebrew/bin:/usr/local/bin:$PATH"
# Two levels up from mobile/scripts/ is the repo root. A mobile-only upload has no ui/
# sibling, and naming the real missing input beats a confusing "No such file or directory".
HERE="$(cd "$(dirname "$0")" && pwd)"
if [ -d "$HERE/../../ui" ]; then ROOT="$(cd "$HERE/../.." && pwd)"; else ROOT="$(cd "$HERE/.." && pwd)"; fi
cd "$ROOT"

echo "== toolchain =="
command -v bun >/dev/null 2>&1 || curl -fsSL https://bun.sh/install | bash
export PATH="$HOME/.bun/bin:$PATH"
command -v cargo >/dev/null 2>&1 || curl -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal
export PATH="$HOME/.cargo/bin:$PATH"
bun --version; cargo --version
rustup target add aarch64-apple-ios 2>&1 | tail -1

echo "== proxies =="
if [ -n "${http_proxy:-}" ]; then
  mkdir -p ~/.cargo
  printf '[http]\nproxy = "%s"\ntimeout = 120\n' "${http_proxy}" > ~/.cargo/config.toml
  git config --global http.proxy "${http_proxy}"
  git config --global https.proxy "${http_proxy}"
  git config --global url."https://github.com/".insteadOf "git@github.com:"
fi

echo "== signing assets =="
KC=~/Library/Keychains/sign.keychain-db
security delete-keychain "$KC" 2>/dev/null || true
security create-keychain -p sign "$KC"
security set-keychain-settings -lut 21600 "$KC"
security unlock-keychain -p sign "$KC"
security import "$SIGN_P12" -k "$KC" -P "$SIGN_P12_PASS" -T /usr/bin/codesign -T /usr/bin/security
security set-key-partition-list -S apple-tool:,apple:,codesign: -s -k sign "$KC" 2>&1 | tail -1
security list-keychains -d user -s "$KC" ~/Library/Keychains/login.keychain-db /Library/Keychains/System.keychain
mkdir -p ~/Library/MobileDevice/Provisioning\ Profiles
PROF_UUID=$(security cms -D -i "$SIGN_PROFILE" | plutil -extract UUID raw -o - -)
PROF_NAME=$(security cms -D -i "$SIGN_PROFILE" | plutil -extract Name raw -o - -)
cp "$SIGN_PROFILE" ~/Library/MobileDevice/Provisioning\ Profiles/$PROF_UUID.mobileprovision
echo "-- profile: $PROF_NAME ($PROF_UUID)"
echo "-- identities:"; security find-identity -p codesigning "$KC" 2>&1 | grep -c "Apple Distribution" || true

echo "== ui bundle =="
cd "$ROOT/ui"
bun install --frozen-lockfile 2>&1 | tail -1
bun run --bun tsc 2>&1 | tail -3
bun run --bun vite build --config vite.mobile.config.ts 2>&1 | tail -4
cd "$ROOT"
rm -rf mobile/ui-dist && cp -R ui/dist-mobile mobile/ui-dist
du -sh mobile/ui-dist

echo "== mobile deps =="
cd "$ROOT/mobile"
bun add -d @tauri-apps/cli@^2.0.0 2>&1 | tail -1
bun install --frozen-lockfile 2>&1 | tail -1

echo "== conf =="
python3 - <<'PY'
import json, pathlib
p = pathlib.Path("src-tauri/tauri.conf.json")
d = json.loads(p.read_text())
b = d.setdefault("build", {})
b["frontendDist"] = "../ui-dist"
b["beforeBuildCommand"] = ""
p.write_text(json.dumps(d, indent=2))
print("frontendDist", b["frontendDist"])
PY

echo "== dirs =="
rm -rf src-tauri/gen/apple/CarPlay
mkdir -p src-tauri/gen/apple/Externals/arm64 src-tauri/gen/apple/Externals/x86_64 src-tauri/gen/apple/assets

echo "== ios init =="
FERRYX_CARPLAY=1 APPLE_DEVELOPMENT_TEAM=5DUM8WPB4C APPLE_PROVISIONING_PROFILE="$PROF_NAME" bun run ios:init 2>&1 | tail -2

echo "== export options =="
# The Tauri template ships `method: debugging`, which cannot export an App Store profile.
# The heredoc is quoted so nothing else expands, then the profile name is substituted:
# Xcode resolves the profile by name, and a literal `$PROF_NAME` matches nothing.
cat > src-tauri/gen/apple/ExportOptions.plist <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>method</key>
    <string>app-store-connect</string>
    <key>destination</key>
    <string>export</string>
    <key>signingStyle</key>
    <string>manual</string>
    <key>teamID</key>
    <string>5DUM8WPB4C</string>
    <key>provisioningProfiles</key>
    <dict>
        <key>com.ferryx.mobile</key>
        <string>__PROFILE_NAME__</string>
    </dict>
    <key>uploadSymbols</key>
    <true/>
    <key>stripSwiftSymbols</key>
    <true/>
</dict>
</plist>
PLIST
python3 - "$PROF_NAME" <<'PY'
import pathlib, sys
name = sys.argv[1]
p = pathlib.Path("src-tauri/gen/apple/ExportOptions.plist")
p.write_text(p.read_text().replace("__PROFILE_NAME__", name))
PY
echo "method=app-store-connect profile=$PROF_NAME"

echo "== release build (signed) =="
set +e
APPLE_DEVELOPMENT_TEAM=5DUM8WPB4C APPLE_PROVISIONING_PROFILE="$PROF_NAME" bun scripts/tauri.mjs ios build --target aarch64 > /tmp/rel.log 2>&1
RC=$?
set -e
echo "rc=$RC"
grep -E "error:|Finished|IPA" /tmp/rel.log | head -16 || true
tail -6 /tmp/rel.log
if [ "$RC" -ne 0 ]; then exit "$RC"; fi

echo "== VERIFY =="
IPA=$(find src-tauri/gen/apple -name "*.ipa" -newermt "-40 minutes" | head -1)
echo "ipa=$IPA"
ls -la "$IPA" || true
if [ -n "$IPA" ]; then
  bun scripts/check-release-secrets.mjs "$IPA"
  rm -rf /tmp/x && mkdir -p /tmp/x
  unzip -q "$IPA" -d /tmp/x
  APP=$(find /tmp/x/Payload -maxdepth 1 -name "*.app" | head -1)
  echo "app=$APP"
  echo "-- entitlements:"; codesign -d --entitlements :- "$APP" 2>/dev/null | grep -iE "carplay|application-identifier|beta-reports" || echo "(none)"
  echo "-- signature:"; codesign -dv "$APP" 2>&1 | grep -E "Authority|Identifier" | head -3
  echo "-- CarPlay scene in Info.plist:"; plutil -extract UIApplicationSceneManifest xml1 -o - "$APP/Info.plist" 2>/dev/null | grep -c "CarPlay" || true
fi
echo "== RELEASE OK =="

# A box job runs on a fresh VM, so the IPA exists only inside the job that built it.
# Build and upload therefore have to be one job; a separate upload job finds no artifact.
if [ -n "${ASC_KEY_B64:-}" ]; then
  echo "== upload to TestFlight =="
  mkdir -p ~/private_keys
  printf '%s' "$ASC_KEY_B64" | base64 -d > ~/private_keys/AuthKey.p8
  chmod 600 ~/private_keys/AuthKey.p8
  xcrun altool --upload-app -f "$IPA" --type ios \
    --apiKey "$ASC_KEY_ID" --apiIssuer "$ASC_ISSUER" 2>&1 | tail -16
  echo "== UPLOAD DONE =="
else
  echo "(no ASC_KEY_B64; skipping upload)"
fi
