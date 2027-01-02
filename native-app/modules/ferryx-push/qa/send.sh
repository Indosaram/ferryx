#!/usr/bin/env bash
# Hands the app on a connected Android phone a push, as FCM would, without FCM: one of the alerts that
# Rust sealed for the shared vectors. Needs a build with FERRYX_PUSH_QA=1.
#
#   qa/send.sh <app id> <key | alert | tampered | clear | mail-signal>
#
# Start with "key", which gives the app the key of the vectors. An alert opens once: sent again it is
# a replay. Clearing the app's data starts over.
set -euo pipefail
app=${1:?usage: send.sh <app id> <key|alert|tampered|clear|mail-signal>}
what=${2:?usage: send.sh <app id> <key|alert|tampered|clear|mail-signal>}
vectors="$(dirname "$0")/../../../../contracts/notification-wire-vectors.json"
send() { # <name> <value> ...
  local arguments=""
  while [ $# -gt 0 ]; do arguments+=" --es $1 '$2'"; shift 2; done
  # 32: also while the app is stopped, as FCM does not but a check may want.
  adb shell "am broadcast -f 32 -n $app/com.ferryx.push.qa.PushQaReceiver$arguments"
}
case "$what" in
  key) send grant "$(jq -r .sealedPush.alert.apns.envelope.grant "$vectors")" sealKey "$(jq -r .sealedPush.masterKeyB64url "$vectors")" ;;
  alert | clear) send envelope "$(jq -c ".sealedPush.$what.apns.envelope" "$vectors")" ;;
  tampered) send envelope "$(jq -c '.sealedPush.alert.apns.envelope | .seq = 99' "$vectors")" ;;
  mail-signal) send kind gmail-changed ;;
  *) echo "send.sh: unknown push $what" >&2; exit 2 ;;
esac
