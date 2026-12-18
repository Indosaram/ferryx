#!/usr/bin/env bash
# Sign an unsigned Ferryx iOS build (from scripts/ios-build-unsigned.sh) for a development
# device and optionally install it. It compiles nothing. codesign needs the login keychain of a
# GUI (Aqua) session: from a background session (`launchctl managername` = Background) it fails
# with errSecInternalComponent, so run it where that check prints Aqua.
#
#   scripts/ios-sign-install.sh <Ferryx-unsigned.tgz|Ferryx.app> <out-dir> [--device <udid>] [--install]
#
# Env: FERRYX_IOS_PROFILE  .mobileprovision to sign with (default: the newest installed
#                          development profile of team 5DUM8WPB4C that covers com.ferryx.mobile
#                          and lists the device)
#      FERRYX_IOS_IDENTITY codesign identity (default: the profile's first certificate SHA-1)
set -euo pipefail
team=5DUM8WPB4C
bundle_id=com.ferryx.mobile
usage() { echo "usage: $0 <Ferryx-unsigned.tgz|Ferryx.app> <out-dir> [--device <udid>] [--install]" >&2; exit 2; }
[ $# -ge 2 ] || usage
input=$1 out=$2; shift 2
device="" install=0
while [ $# -gt 0 ]; do
  case $1 in
    --device) device=${2:?}; shift 2 ;;
    --install) install=1; shift ;;
    *) usage ;;
  esac
done
[ "$install" = 0 ] || [ -n "$device" ] || { echo "--install needs --device <udid>" >&2; exit 2; }

mkdir -p "$out"
out="$(cd "$out" && pwd)"
work="$out/sign"
rm -rf "$work" && mkdir -p "$work/Payload"
case $input in
  *.tgz|*.tar.gz) tar -xzf "$input" -C "$work/Payload" ;;
  *.app) cp -R "$input" "$work/Payload/" ;;
  *) usage ;;
esac
app="$(find "$work/Payload" -maxdepth 1 -name '*.app' -type d | head -1)"
[ -n "$app" ] || { echo "no .app in $input" >&2; exit 1; }

decode() { security cms -D -i "$1" 2>/dev/null; }
profile_matches() {
  local plist app_id
  plist="$(decode "$1")" || return 1
  app_id="$(plutil -extract Entitlements.application-identifier raw -o - - <<<"$plist" 2>/dev/null)" || return 1
  [ "$(plutil -extract Entitlements.get-task-allow raw -o - - <<<"$plist" 2>/dev/null)" = true ] || return 1
  case $app_id in "$team.$bundle_id"|"$team.*") ;; *) return 1 ;; esac
  [ -z "$device" ] || grep -q "<string>$device</string>" <<<"$plist" || return 1
  [ "$(date -u +%Y-%m-%dT%H:%M:%SZ)" \< "$(plutil -extract ExpirationDate raw -o - - <<<"$plist")" ]
}
profile="${FERRYX_IOS_PROFILE:-}"
if [ -z "$profile" ]; then
  while IFS= read -r p; do
    if profile_matches "$p"; then profile=$p; break; fi
  done < <(ls -t "$HOME/Library/Developer/Xcode/UserData/Provisioning Profiles"/*.mobileprovision \
                 "$HOME/Library/MobileDevice/Provisioning Profiles"/*.mobileprovision 2>/dev/null)
fi
[ -n "$profile" ] || { echo "no development profile for $team.$bundle_id${device:+ with device $device}" >&2; exit 1; }
decode "$profile" > "$work/profile.plist"
echo "profile: $(plutil -extract Name raw -o - "$work/profile.plist") ($profile)"

identity="${FERRYX_IOS_IDENTITY:-}"
if [ -z "$identity" ]; then
  identity="$(python3 - "$work/profile.plist" <<'PY'
import hashlib, plistlib, sys
print(hashlib.sha1(plistlib.load(open(sys.argv[1], "rb"))["DeveloperCertificates"][0]).hexdigest().upper())
PY
)"
fi
security find-identity -v -p codesigning | grep -q "$identity" \
  || { echo "signing identity $identity from the profile is not in the keychain" >&2; exit 1; }

# The app's entitlements are rebuilt from the profile with the concrete bundle id, so a wildcard
# profile works too; capabilities a profile lacks (aps-environment, CarPlay) are then dropped.
python3 - "$work/profile.plist" "$work/entitlements.plist" "$team" "$bundle_id" <<'PY'
import plistlib, sys
ent = plistlib.load(open(sys.argv[1], "rb"))["Entitlements"]
team, bid = sys.argv[3], sys.argv[4]
ent["application-identifier"] = f"{team}.{bid}"
ent["keychain-access-groups"] = [f"{team}.{bid}"]
plistlib.dump(ent, open(sys.argv[2], "wb"))
PY

cp "$profile" "$app/embedded.mobileprovision"
rm -rf "$app/_CodeSignature"
if [ -d "$app/Frameworks" ]; then
  find "$app/Frameworks" -maxdepth 1 \( -name '*.framework' -o -name '*.dylib' \) -print0 \
    | while IFS= read -r -d '' lib; do codesign -f -s "$identity" --timestamp=none "$lib"; done
fi
codesign -f -s "$identity" --timestamp=none --entitlements "$work/entitlements.plist" "$app"
codesign --verify --deep --strict "$app"

ipa="$out/Ferryx-dev.ipa"
rm -f "$ipa"
(cd "$work" && zip -qry "$ipa" Payload)
rm -rf "$out/Ferryx.app" && cp -R "$app" "$out/Ferryx.app"
echo "app: $out/Ferryx.app"
echo "ipa: $ipa"
plutil -p "$out/Ferryx.app/Info.plist" | grep -E 'CFBundleIdentifier|CFBundleShortVersionString|CFBundleVersion'

if [ "$install" = 1 ]; then
  xcrun devicectl device install app --device "$device" --timeout 600 "$out/Ferryx.app"
  xcrun devicectl device process launch --device "$device" "$bundle_id"
fi
