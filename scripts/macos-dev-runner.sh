#!/usr/bin/env bash
set -euo pipefail

SCRIPT_SOURCE="${BASH_SOURCE[0]:-$0}"
SCRIPT_DIR="$(cd "$(dirname "$SCRIPT_SOURCE")" && pwd)"
ROOT_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"

if [[ "$(uname -s)" != "Darwin" || "${1:-}" != "run" ]]; then
    exec cargo "$@"
fi

cargo_args=()
app_args=()
seen_dash_dash=false

for arg in "$@"; do
    if [[ "$seen_dash_dash" == true ]]; then
        app_args+=("$arg")
    elif [[ "$arg" == "--" ]]; then
        seen_dash_dash=true
    elif [[ "$arg" == "run" && ${#cargo_args[@]} -eq 0 ]]; then
        cargo_args+=("build")
    else
        cargo_args+=("$arg")
    fi
done

cargo "${cargo_args[@]}"

if [[ -d "$ROOT_DIR/src-tauri" ]]; then
    SRC_TAURI_DIR="$ROOT_DIR/src-tauri"
else
    SRC_TAURI_DIR="$ROOT_DIR"
fi

TARGET_DIR="${CARGO_TARGET_DIR:-$SRC_TAURI_DIR/target}/debug"
if [[ ! -d "$TARGET_DIR" && -d "$ROOT_DIR/target/debug" ]]; then
    TARGET_DIR="$ROOT_DIR/target/debug"
fi

APP_DIR="$TARGET_DIR/Ferryx.app"
CONTENTS_DIR="$APP_DIR/Contents"
MACOS_DIR="$CONTENTS_DIR/MacOS"
RESOURCES_DIR="$CONTENTS_DIR/Resources"

mkdir -p "$MACOS_DIR" "$RESOURCES_DIR"

# `cp -f` truncates and rewrites the destination in place. When a previously launched Ferryx is still
# running from this path, mutating its executable's pages makes the kernel invalidate the code
# signature and SIGKILL it ("Code Signature Invalid", zero stack frames). Writing to a temp file and
# renaming is atomic: the running process keeps its original inode and survives the rebuild.
install_atomic() {
    local src="$1" dest="$2" tmp
    tmp="$(mktemp "${dest}.XXXXXX")"
    cp -f "$src" "$tmp"
    chmod --reference="$src" "$tmp" 2>/dev/null || chmod "$(stat -f '%OLp' "$src")" "$tmp"
    mv -f "$tmp" "$dest"
}

install_atomic "$TARGET_DIR/ferryx" "$MACOS_DIR/ferryx"

# `cargo tauri dev` never emits an Info.plist for the debug profile; only `tauri build`
# (release bundling) does. A clean or rebuilt target/ therefore has no
# `$TARGET_DIR/Contents/Info.plist` to copy, which used to abort the run with
# "cp: .../Contents/Info.plist: No such file or directory". Synthesize the minimal dev
# plist once per target dir so a fresh checkout can always assemble the dev bundle. A plist written
# before the ATS exception existed is written again, or plain-http pages keep failing in dev.
DEV_PLIST="$TARGET_DIR/Contents/Info.plist"
if [[ ! -f "$DEV_PLIST" ]] || ! grep -q '<key>NSCalendarsFullAccessUsageDescription</key>' "$DEV_PLIST"; then
    mkdir -p "$(dirname "$DEV_PLIST")"
    cat > "$DEV_PLIST" <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleDevelopmentRegion</key><string>English</string>
    <key>CFBundleDisplayName</key><string>Ferryx</string>
    <key>CFBundleExecutable</key><string>ferryx</string>
    <key>CFBundleIdentifier</key><string>com.ferryx.app</string>
    <key>CFBundleInfoDictionaryVersion</key><string>6.0</string>
    <key>CFBundleName</key><string>Ferryx</string>
    <key>CFBundlePackageType</key><string>APPL</string>
    <key>CFBundleShortVersionString</key><string>0.0.0-dev</string>
    <key>CFBundleVersion</key><string>0.0.0-dev</string>
    <key>CFBundleIconFile</key><string>icon</string>
    <key>NSCameraUsageDescription</key><string>Websites you open in Ferryx's built-in browser can use the camera after you allow them, for example for video calls.</string>
    <key>NSMicrophoneUsageDescription</key><string>Ferryx's built-in browser, supervisor voice call, and Remote Desktop microphone use the microphone after you allow them.</string>
    <key>NSCalendarsFullAccessUsageDescription</key><string>The supervisor reads your calendars to answer schedule questions and brief you, and adds an event only after you approve it.</string>
    <key>NSCalendarsUsageDescription</key><string>The supervisor reads your calendars to answer schedule questions and brief you, and adds an event only after you approve it.</string>
    <key>NSLocalNetworkUsageDescription</key><string>Ferryx discovers paired computers and connects to local remote-desktop and terminal gateways on your network.</string>
    <key>NSBonjourServices</key><array><string>_maho-rd._tcp</string></array>
    <key>LSApplicationCategoryType</key><string>public.app-category.developer-tools</string>
    <key>LSMinimumSystemVersion</key><string>10.15</string>
    <key>NSHighResolutionCapable</key><true/>
    <key>NSAppTransportSecurity</key><dict><key>NSAllowsArbitraryLoadsInWebContent</key><true/></dict>
    <key>CFBundleURLTypes</key>
    <array>
        <dict>
            <key>CFBundleURLName</key><string>Web site URL</string>
            <key>CFBundleTypeRole</key><string>Viewer</string>
            <key>CFBundleURLSchemes</key><array><string>http</string><string>https</string></array>
        </dict>
    </array>
</dict>
</plist>
PLIST
fi
install_atomic "$TARGET_DIR/Contents/Info.plist" "$CONTENTS_DIR/Info.plist"
install_atomic "$SRC_TAURI_DIR/icons/icon.icns" "$RESOURCES_DIR/icon.icns"

# Prefer a configured Developer ID identity (preserving TCC grants across debug rebuilds),
# falling back to an installed Ferryx team identity or ad-hoc "-" for contributors.
SIGN_ID="${APPLE_SIGNING_IDENTITY:-}"
if [[ -z "$SIGN_ID" ]]; then
    SIGN_ID="Developer ID Application: Indo Yoon (5DUM8WPB4C)"
    # Not `| grep -q`: it stops at the match, and under pipefail the lookup it cuts off counts as failed.
    if [[ "$(security find-identity -v -p codesigning 2>/dev/null || true)" != *"$SIGN_ID"* ]]; then
        SIGN_ID="-"
    fi
fi
codesign --force --sign "$SIGN_ID" --entitlements "$SRC_TAURI_DIR/Entitlements.plist" "$APP_DIR"

if (( ${#app_args[@]} )); then
    exec "$MACOS_DIR/ferryx" "${app_args[@]}"
fi

exec "$MACOS_DIR/ferryx"
