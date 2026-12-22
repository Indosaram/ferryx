#!/usr/bin/env bash
set -u
export XDG_RUNTIME_DIR=$(mktemp -d)
pipewire >/dev/null 2>&1 &
for _ in $(seq 100); do pw-cli info 0 >/dev/null 2>&1 && break; sleep 0.1; done
wireplumber >wp.log 2>&1 &
pipewire-pulse >/dev/null 2>&1 &
for _ in $(seq 100); do pactl info >/dev/null 2>&1 && break; sleep 0.1; done
pactl load-module module-null-sink sink_name=rdmic_in rate=48000 channels=1 channel_map=mono
pactl load-module module-remap-source master=rdmic_in.monitor source_name=rdmic_mic channels=1 channel_map=mono
pactl load-module module-null-sink sink_name=rdmic_out rate=48000
pactl load-module module-loopback source=rdmic_out.monitor sink=rdmic_in latency_msec=40
bun scripts/qa/tmp-levels.mjs make chirps.wav
run() {
  echo "== TRY $1"
  pw-record --raw --target 0 --rate 48000 --channels 2 --format f32 -P '{ node.name=rec }' r.f32 & R=$!
  for _ in $(seq 50); do [ "$(pw-link -i | grep -c '^rec:')" = 2 ] && break; sleep 0.1; done
  i=(); mapfile -t i < <(pw-link -i | grep '^rec:')
  pw-link "$(pw-link -o | grep -m1 '^rdmic_mic:capture_')" "${i[0]}"
  pw-link "$(pw-link -o | grep -m1 '^rdmic_out:monitor_FL')" "${i[1]}"
  eval "$2" & PL=$!
  sleep 1; echo "-- links"; pw-link -l | grep -v '^ *$' | head -60
  wait $PL; echo "play exit=$?"; kill -INT $R; wait $R
  bun scripts/qa/tmp-levels.mjs read r.f32 2
}
pw-link -o
run pw-play-in "pw-play --target rdmic_in chirps.wav"
run pw-play-out "pw-play --target rdmic_out chirps.wav"
run paplay-in "paplay --device=rdmic_in chirps.wav"
cat wp.log | tail -20
