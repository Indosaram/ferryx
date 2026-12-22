#!/usr/bin/env bash
set -u
export XDG_RUNTIME_DIR=$(mktemp -d)
pipewire >/dev/null 2>&1 &
for _ in $(seq 100); do pw-cli info 0 >/dev/null 2>&1 && break; sleep 0.1; done
wireplumber >/dev/null 2>&1 &
pipewire-pulse >/dev/null 2>&1 &
for _ in $(seq 100); do pactl info >/dev/null 2>&1 && break; sleep 0.1; done
for s in host_out rdmic_in rdmic_out; do pactl load-module module-null-sink sink_name=$s rate=48000 >/dev/null; done
pactl load-module module-remap-source master=rdmic_in.monitor source_name=rdmic_mic >/dev/null
for _ in $(seq 100); do pactl set-default-sink host_out 2>/dev/null && break; sleep 0.1; done
printf '</usr/share/alsa/alsa.conf>\npcm.!default {\n type pipewire\n playback_node "rdmic_out"\n capture_node "rdmic_mic"\n}\n' > include.conf
printf 'pcm.!default {\n type pipewire\n playback_node "rdmic_out"\n capture_node "rdmic_mic"\n}\nctl.!default {\n type pipewire\n}\n' > alone.conf
for c in include alone; do
  echo "== TRY $c"
  ALSA_CONFIG_PATH=$PWD/$c.conf arecord -D default -f S16_LE -r 48000 -c 1 /dev/null 2>a.err & A=$!
  ALSA_CONFIG_PATH=$PWD/$c.conf aplay -D default -f S16_LE -r 48000 -c 2 /dev/zero 2>p.err & B=$!
  for _ in $(seq 50); do [ "$(pw-link -l | grep -c 'alsa_')" -ge 3 ] && break; sleep 0.1; done
  pw-link -l | grep -B1 -A1 'alsa_'; cat a.err p.err; kill $A $B; wait $A $B
done
