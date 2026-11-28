#!/usr/bin/env bash
# Generate the Xcode project inside the VM, then archive an unsigned device build into box-out/.
set -euo pipefail
export PATH="$HOME/.bun/bin:$HOME/.cargo/bin:/opt/homebrew/bin:/usr/local/bin:$PATH"
cd "$(dirname "$0")/.."
command -v bun >/dev/null 2>&1 || curl -fsSL https://bun.sh/install | bash
export PATH="$HOME/.bun/bin:$PATH"
# The Rust build phase reads build.frontendDist, so the UI bundle must exist before the archive
# runs; a mobile-only upload has no ui/ sibling to build it from.
if [ ! -d ui-dist ]; then echo "ui-dist missing: run `bun run --cwd ui build:mobile` and copy to mobile/ui-dist"; exit 1; fi
python3 - <<'PY'
import json, pathlib
p = pathlib.Path("src-tauri/tauri.conf.json")
d = json.loads(p.read_text()); b = d.setdefault("build", {})
b["frontendDist"] = "../ui-dist"; b["beforeBuildCommand"] = ""
p.write_text(json.dumps(d, indent=2))
print("frontendDist", b["frontendDist"])
PY
bun add -d @tauri-apps/cli@^2.0.0 2>&1 | tail -1
bun install --frozen-lockfile 2>&1 | tail -1
mkdir -p src-tauri/gen/apple/Externals/arm64 src-tauri/gen/apple/Externals/x86_64 src-tauri/gen/apple/assets
rm -rf src-tauri/gen/apple/CarPlay
FERRYX_CARPLAY=1 APPLE_DEVELOPMENT_TEAM=5DUM8WPB4C bun run ios:init 2>&1 | tail -2
echo "== unsigned device archive =="
xcodebuild -project src-tauri/gen/apple/ferryx-mobile.xcodeproj   -scheme ferryx-mobile_iOS -configuration release -sdk iphoneos   -destination 'generic/platform=iOS'   -archivePath /tmp/Ferryx.xcarchive archive   CODE_SIGNING_ALLOWED=NO CODE_SIGNING_REQUIRED=NO CODE_SIGN_IDENTITY="" 2>&1 | tail -6
APP=$(find /tmp/Ferryx.xcarchive/Products/Applications -maxdepth 1 -name "*.app" | head -1)
echo "app=$APP"
mkdir -p box-out
cd /tmp && zip -qry "$OLDPWD/box-out/Ferryx-unsigned.zip" "$(basename "$(dirname "$APP")")"
ls -la "$OLDPWD/box-out/"
echo "== UNSIGNED OK =="
