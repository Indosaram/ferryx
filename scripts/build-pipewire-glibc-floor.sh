#!/usr/bin/env bash
# Build libpipewire-0.3.so.0 against a glibc floor with zig, for the distributable headless
# ferryx-cli. The CLI links libpipewire (Linux remote-desktop capture/audio) and ships a copy
# next to its FFmpeg libraries, because a server without PipeWire installed could not even start
# the binary otherwise. The release host's own libpipewire is built for its newer glibc (2.34+
# symbols), so linking or shipping it would defeat the CLI's glibc floor.
#
# Only the client library is built: no daemon, SPA plugins (other than what the build requires),
# D-Bus, systemd or session manager. At runtime it talks to the destination host's PipeWire
# daemon over its socket and dlopens that host's SPA plugins from /usr/lib/spa-0.2 (hence
# --prefix=/usr). The version matches the headers the Rust bindings are generated from, so keep it
# in step with the release host's pipewire package.
#
# Usage: bash scripts/build-pipewire-glibc-floor.sh NEW_ABSOLUTE_PREFIX NEW_ABSOLUTE_BUILD_DIRECTORY
# Environment:
#   FERRYX_PIPEWIRE_GLIBC   glibc floor for zig's target triple (default 2.28)
#   FERRYX_PIPEWIRE_JOBS    ninja -j value (default 4)
# Output: PREFIX/lib/libpipewire-0.3.so.0, PREFIX/lib/libpipewire-0.3.so and build-receipt.txt.
set -euo pipefail

if [[ $# != 2 || $1 != /* || $2 != /* ]]; then
  printf 'Usage: bash %s NEW_ABSOLUTE_PREFIX NEW_ABSOLUTE_BUILD_DIRECTORY\n' "$0" >&2
  exit 2
fi
prefix=$1
work=$2
if [[ -e $prefix || -e $work || $prefix == "$work" ]]; then
  printf 'Prefix and build directory must be new, separate paths.\n' >&2
  exit 2
fi
mkdir -p -- "$prefix/lib" "$work"
cd "$work"

pipewire_version=1.6.8
pipewire_sha256=8181172a1d95131f6af8bbc0b98f90b2a33349b042b84c3ce57dd5d11348cc58
meson_version=1.9.1
glibc=${FERRYX_PIPEWIRE_GLIBC:-2.28}

curl --fail --location --max-time 300 \
  "https://gitlab.freedesktop.org/pipewire/pipewire/-/archive/$pipewire_version/pipewire-$pipewire_version.tar.gz" \
  -o pipewire.tar.gz
if [[ $(sha256sum pipewire.tar.gz | cut -d' ' -f1) != "$pipewire_sha256" ]]; then
  printf 'pipewire.tar.gz: checksum mismatch\n' >&2
  exit 1
fi
tar -xf pipewire.tar.gz

python3 -m venv meson-venv
meson-venv/bin/pip install --quiet --disable-pip-version-check "meson==$meson_version"

mkdir -p zig-bin
printf '#!/bin/sh\nexec zig cc -target x86_64-linux-gnu.%s "$@"\n' "$glibc" > zig-bin/cc
printf '#!/bin/sh\nexec zig c++ -target x86_64-linux-gnu.%s "$@"\n' "$glibc" > zig-bin/c++
printf '#!/bin/sh\nexec zig ar "$@"\n' > zig-bin/ar
chmod +x zig-bin/cc zig-bin/c++ zig-bin/ar
# pkg-config is disabled so no host library leaks into the floor build.
cat > cross.ini <<EOF
[binaries]
c = '$work/zig-bin/cc'
cpp = '$work/zig-bin/c++'
ar = '$work/zig-bin/ar'
strip = 'strip'
pkg-config = 'false'
[host_machine]
system = 'linux'
cpu_family = 'x86_64'
cpu = 'x86_64'
endian = 'little'
EOF

# auto_features=disabled turns off every optional dependency; the options below are the ones that
# default to enabled. spa-plugins and audioconvert stay on because the build graph requires them.
meson-venv/bin/meson setup build "pipewire-$pipewire_version" --cross-file cross.ini \
  --prefix=/usr --libdir=lib --buildtype=release \
  -Dauto_features=disabled -Dsession-managers=[] -Dexamples=disabled -Dtests=disabled \
  -Dinstalled_tests=disabled -Ddocs=disabled -Dman=disabled -Dsystemd-user-service=disabled \
  -Dpipewire-alsa=disabled -Dpipewire-jack=disabled -Dpipewire-v4l2=disabled \
  -Dspa-plugins=enabled -Daudioconvert=enabled -Daudiomixer=disabled -Dcontrol=disabled \
  -Daudiotestsrc=disabled -Dsupport=disabled -Dvideoconvert=disabled -Dvideotestsrc=disabled \
  -Dbluez5-backend-hsp-native=disabled -Dbluez5-backend-hfp-native=disabled \
  -Dbluez5-backend-ofono=disabled -Dbluez5-backend-hsphfpd=disabled -Ddbus=disabled \
  -Dflatpak=disabled
# libpipewire's file name encodes major*1000 + minor*100 + micro (1.6.8 -> libpipewire-0.3.so.0.1608.0).
IFS=. read -r pw_major pw_minor pw_micro <<<"$pipewire_version"
library="libpipewire-0.3.so.0.$((pw_major * 1000 + pw_minor * 100 + pw_micro)).0"
ninja -C build -j"${FERRYX_PIPEWIRE_JOBS:-4}" "src/pipewire/$library"

cp -L "build/src/pipewire/$library" "$prefix/lib/libpipewire-0.3.so.0"
ln -sf libpipewire-0.3.so.0 "$prefix/lib/libpipewire-0.3.so"
max_glibc=$(objdump -T "$prefix/lib/libpipewire-0.3.so.0" | awk '/\*UND\*/' | { grep -oE 'GLIBC_[0-9]+(\.[0-9]+)+' || true; } | sort -V | tail -1)
if [[ -n $max_glibc && $(printf '%s\n' "GLIBC_$glibc" "$max_glibc" | sort -V | tail -1) != "GLIBC_$glibc" ]]; then
  printf 'libpipewire requires %s; maximum permitted is GLIBC_%s\n' "$max_glibc" "$glibc" >&2
  exit 1
fi
printf 'PIPEWIRE_VERSION=%s\nPIPEWIRE_SHA256=%s\nGLIBC_FLOOR=%s\nMAX_GLIBC=%s\n' \
  "$pipewire_version" "$pipewire_sha256" "$glibc" "$max_glibc" > "$prefix/build-receipt.txt"
