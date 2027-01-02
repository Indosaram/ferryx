#!/usr/bin/env bash
# Diagnosis only: upgrade-run.sh "NAME|run.mjs options"... Runs inside the farm container.
set -uo pipefail
export FERRYX_NO_PREFLIGHT=1; git rev-parse HEAD
(apt-get update -qq; apt-get install -y -qq mesa-vulkan-drivers libgl1-mesa-dri libegl1 libgles2) >/dev/null 2>&1
git config --global --add safe.directory '*'
git fetch -q --depth 1 origin 16bd078158ef772178d6bd7d3c86848b57886a27
mkdir -p /tmp/ev /run/systemd/system; rm -f /.dockerenv; unset container
worst=0
for entry in "$@"; do
  name=${entry%%|*}; read -ra opts <<< "${entry#*|}"
  echo "LIVE-BEGIN $name ${opts[*]} $(date -u +%T)"
  bun scripts/qa/all-device-sync/run.mjs "${opts[@]}" --until handover --build /tmp/adsb --evidence /tmp/ev/$name 2>&1 | grep -v "^  \|^ *$" | cut -c1-1800
  rc=${PIPESTATUS[0]}; echo "LIVE-EXIT $name $rc $(date -u +%T)"; [ $rc = 0 ] || worst=$rc
  jq -c '{failures,handovers:[.handovers[]?|{round,build,code,ms,out,error}],error}' /tmp/ev/$name/report.json | cut -c1-20000 | sed "s/^/REPORT $name /"
  jq -c '.steps[]|{step,sessions:.sessions.sessions,tabs:[.documents|to_entries[]|select((.value.tabs|length)>0)|{key,ids:[.value.tabs[].id]}]}' /tmp/ev/$name/report.json | sed "s/^/STEP $name /"
  grep -a 'SESSION\|DOCUMENT' /tmp/ev/$name/logs/scenario.log | cut -c1-3000
  sed 's/\x1b\[[0-9;]*m//g' $(find /tmp/ev/$name/logs/machines/machine-a -name daemon.log) | grep -v agent_memory | cut -c1-360 | head -1500 | sed "s/^/FULL $name /"
  (cd /tmp/ev/$name/logs; find machines runtime -name '*.log' -size +0 | grep -i 'machine-a\|runtime\|/a/' | while read -r f; do
    case $f in *handover-successor*|*units*) cat "$f";; *) grep -a 'handover\|Handover\|pause\|transfer\|WARN\|ERROR\|panick' "$f" | tail -250;; esac | cut -c1-700 | sed "s#^#LOG $name $f: #"
  done) | sed 's/\x1b\[[0-9;]*m//g'
  # Who detached or attached each pane of desktop A, and when; the rotated files come first.
  find /tmp/ev/$name/logs -name 'desktop-a-ferryx-switch-debug*' | sort -r | xargs -r cat | grep -a '"terminal\.surface\.\(detach\|attach\|skipped\|cover\)' | tail -600 | cut -c1-900 | sed "s/^/SWITCH $name /"
  for l in /tmp/ev/$name/logs/build*.log; do [ -s /tmp/adsb/new/build.json ] || { echo "== $l"; tail -30 "$l"; }; done
done
perl -MFcntl -e 'for (*STDOUT,*STDERR){fcntl($_,F_SETFL,fcntl($_,F_GETFL,0)&~O_NONBLOCK)}'
exit $worst
