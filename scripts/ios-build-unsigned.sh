#!/usr/bin/env bash
# Build an UNSIGNED iOS device archive of the Ferryx mobile app (com.ferryx.mobile) from a
# checkout of the repository. Runs on a macOS build host with Xcode, xcodegen, bun and a Rust
# toolchain that has the aarch64-apple-ios target. Signing is a separate step
# (scripts/ios-sign-install.sh), so the build needs no Xcode account, identity or profile.
#
#   scripts/ios-build-unsigned.sh [<out-dir>]
#
# Output: <out-dir>/Ferryx-unsigned.tgz (unsigned Ferryx.app, tar+gzip) and build.log.
# <out-dir> defaults to <repo>/../.evidence/ios-unsigned-<short-sha>.
set -euo pipefail
export PATH="$HOME/.bun/bin:$HOME/.cargo/bin:/opt/homebrew/bin:/usr/local/bin:$PATH"
repo="$(cd "$(dirname "$0")/.." && pwd)"
sha="$(git -C "$repo" rev-parse --short=9 HEAD)"
out="${1:-$repo/../.evidence/ios-unsigned-$sha}"
mkdir -p "$out"
out="$(cd "$out" && pwd)"
log="$out/build.log"
: > "$log"
step() { printf '== %s %s\n' "$(date +%H:%M:%S)" "$*" | tee -a "$log"; }

for tool in xcodebuild xcodegen bun cargo; do
  command -v "$tool" >/dev/null || { echo "missing $tool" | tee -a "$log"; exit 2; }
done
rustup target list --installed | grep -qx aarch64-apple-ios \
  || { echo "rust target aarch64-apple-ios missing: rustup target add aarch64-apple-ios" | tee -a "$log"; exit 2; }

step "deps (rev $sha)"
# Root node_modules carries @tauri-apps/cli, which mobile/scripts/tauri.mjs resolves.
(cd "$repo" && bun install --frozen-lockfile) >>"$log" 2>&1
(cd "$repo/ui" && bun install --frozen-lockfile) >>"$log" 2>&1

step "xcode project"
apple="$repo/mobile/src-tauri/gen/apple"
# gen/ is gitignored and init never deletes stale copies; regenerate from the templates.
rm -rf "$apple"
(cd "$repo/mobile" && APPLE_DEVELOPMENT_TEAM=5DUM8WPB4C bun run ios:init) >>"$log" 2>&1

step "archive (unsigned, release, aarch64)"
# tauri's Xcode build phase talks to the CLI that launched it, so the archive must run through
# `tauri ios build`, not raw xcodebuild. tauri launches xcodebuild with its own environment, so
# XCODE_XCCONFIG_FILE does not reach it; the generated project itself is switched to manual,
# signing-disallowed settings so xcodebuild asks for no Xcode account or profile.
python3 - "$apple/ferryx-mobile.xcodeproj/project.pbxproj" <<'PY'
import re, sys
path = sys.argv[1]
keys = ("CODE_SIGNING_ALLOWED", "CODE_SIGN_STYLE", "CODE_SIGN_IDENTITY", "CODE_SIGN_ENTITLEMENTS",
        "PROVISIONING_PROFILE_SPECIFIER", "\"CODE_SIGN_IDENTITY[sdk=iphoneos*]\"")
text = open(path).read()
text = re.sub(r"^\s*(%s) = [^\n]*;\n" % "|".join(re.escape(k) for k in keys), "", text, flags=re.M)
unsigned = ('CODE_SIGNING_ALLOWED = NO;\n\t\t\t\tCODE_SIGN_STYLE = Manual;\n\t\t\t\t'
            'CODE_SIGN_IDENTITY = "";\n\t\t\t\tPROVISIONING_PROFILE_SPECIFIER = "";\n\t\t\t\t')
text, n = re.subn(r"(buildSettings = \{\n\t\t\t\t)", r"\g<1>" + unsigned.replace("\\", "\\\\"), text)
open(path, "w").write(text)
print("unsigned buildSettings blocks:", n)
PY
stamp="$out/.build-start"
touch "$stamp"
set +e
(cd "$repo/mobile" && CARGO_BUILD_RUSTC_WRAPPER="" RUSTC_WRAPPER="" \
  APPLE_DEVELOPMENT_TEAM=5DUM8WPB4C bun run ios:build -- --target aarch64 --ci) >>"$log" 2>&1
rc=$?
set -e
step "tauri ios build exit $rc (non-zero is expected once it reaches export/signing)"

app="$(find "$apple/build" "$HOME/Library/Developer/Xcode/DerivedData"/ferryx-mobile-*/Build/Products/release-iphoneos \
  -name Ferryx.app -type d -prune -newer "$stamp" 2>/dev/null | head -1)"
if [ -z "$app" ]; then
  echo "no archived .app found; see $log" | tee -a "$log"
  grep -E 'error:|error\[' "$log" | head -20
  exit 1
fi
rm -f "$out/Ferryx-unsigned.tgz"
tar -C "$(dirname "$app")" -czf "$out/Ferryx-unsigned.tgz" "$(basename "$app")"
/usr/libexec/PlistBuddy -c 'Print :CFBundleIdentifier' -c 'Print :CFBundleShortVersionString' "$app/Info.plist" | tee -a "$log"
step "done: $out/Ferryx-unsigned.tgz"
