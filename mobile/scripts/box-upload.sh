#!/usr/bin/env bash
# Upload the signed IPA from the box VM straight to App Store Connect.
set -euo pipefail
cd "$(dirname "$0")/.."
IPA=src-tauri/gen/apple/build/arm64/Ferryx.ipa
ls -la "$IPA"
mkdir -p ~/private_keys
echo "$ASC_KEY_B64" | base64 -d > ~/private_keys/AuthKey.p8
chmod 600 ~/private_keys/AuthKey.p8
echo "== validating =="
xcrun altool --validate-app -f "$IPA" --type ios   --apiKey "$ASC_KEY_ID" --apiIssuer "$ASC_ISSUER" 2>&1 | tail -12
echo "== uploading =="
xcrun altool --upload-app -f "$IPA" --type ios   --apiKey "$ASC_KEY_ID" --apiIssuer "$ASC_ISSUER" 2>&1 | tail -18
echo "== UPLOAD DONE =="
