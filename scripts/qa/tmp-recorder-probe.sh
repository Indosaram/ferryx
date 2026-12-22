#!/usr/bin/env bash
set -u
export XDG_RUNTIME_DIR=$(mktemp -d)
pipewire >/dev/null 2>&1 & P=$!
for _ in $(seq 100); do pw-cli info 0 >/dev/null 2>&1 && break; sleep 0.1; done
wireplumber >/dev/null 2>&1 & W=$!
for _ in $(seq 100); do pw-metadata 0 >/dev/null 2>&1 && break; sleep 0.1; done
pipewire --version
try() {
  echo "== TRY $1"; shift
  "$@" /tmp/probe.wav 2>rec.err & R=$!
  for _ in $(seq 50); do pw-link -i 2>/dev/null | grep -q . && break; sleep 0.1; done
  echo "alive=$(kill -0 $R 2>/dev/null && echo yes || echo no)"; echo "inputs:"; pw-link -i; echo "nodes:"; pw-cli ls Node | grep -E 'node.name'
  kill -INT $R 2>/dev/null; wait $R; echo "exit=$?"; cat rec.err
}
base="pw-record --rate 48000 --format f32"
try current $base --target 0 --channels 3 -P '{ node.name=rdmic_rec_x }'
try one-channel $base --target 0 --channels 1 -P '{ node.name=rdmic_rec_x }'
try mapped $base --target 0 --channels 3 --channel-map FL,FR,FC -P '{ node.name=rdmic_rec_x }'
try no-autoconnect $base --channels 3 -P '{ node.name=rdmic_rec_x node.autoconnect=false }'
kill $W $P
