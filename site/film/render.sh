#!/usr/bin/env bash
# Renders the product film and writes the web copy the landing page plays.
# The web copy is silent. assets/bgm.wav, the music for the full render, is not in the repository.
# Needs the hyperframes CLI, ffmpeg and ImageMagick. Run from site/: bun run film
set -euo pipefail
cd "$(dirname "$0")"

cp ../public/plates/coast.webp assets/coast.webp
hyperframes render . --fps 60 --quality high --output renders/ferryx-demo.mp4

out=../public/media
mkdir -p "$out"
ffmpeg -y -v error -i renders/ferryx-demo.mp4 -c:v libx264 -preset veryslow -crf 25 -profile:v high -pix_fmt yuv420p \
  -an -movflags +faststart "$out/ferryx-demo.mp4"
ffmpeg -y -v error -i renders/ferryx-demo.mp4 -frames:v 1 -f image2pipe -c:v png - | magick png:- -quality 80 "$out/ferryx-demo-poster.webp"
