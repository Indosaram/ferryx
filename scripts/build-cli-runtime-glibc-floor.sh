#!/usr/bin/env bash
# Build the system libraries the distributable headless ferryx-cli bundles next to its FFmpeg
# libraries, against a glibc floor with zig: libpipewire-0.3 (Linux remote-desktop capture/audio),
# libva + libva-drm (VAAPI, NEEDED by the floor FFmpeg) and libdrm (NEEDED by libva-drm).
#
# Why: the release host's copies of these are built for its own, newer glibc (2.34+ symbols), so
# linking against or shipping them defeats the CLI's glibc floor, and an older server often lacks
# them (or has a libva too old for FFmpeg 9, e.g. no vaMapBuffer2 on Debian 10). Without them the
# CLI cannot even start: ld.so fails before main.
#
# Only client libraries are built: no PipeWire daemon, session manager, D-Bus or systemd, and no
# GPU drivers. At runtime they talk to the destination host's PipeWire daemon over its socket and
# dlopen that host's SPA plugins, PipeWire modules and VA drivers. Those live in
# distribution-specific directories, so every search path compiled in here lists the Debian/Ubuntu
# multiarch dir, the Fedora/RHEL/SUSE lib64 dir and the Arch lib dir.
#
# Usage: bash scripts/build-cli-runtime-glibc-floor.sh NEW_ABSOLUTE_PREFIX NEW_ABSOLUTE_BUILD_DIRECTORY
# Environment:
#   FERRYX_CLI_RUNTIME_GLIBC  glibc floor for zig's target triple (default 2.28)
#   FERRYX_CLI_RUNTIME_JOBS   ninja -j value (default 4)
# Output: PREFIX/lib/{libpipewire-0.3.so.0,libva.so.2,libva-drm.so.2,libdrm.so.2} (RUNPATH $ORIGIN),
# their unversioned link names, and PREFIX/build-receipt.txt.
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

# PipeWire matches the headers the Rust bindings (libspa-sys/pipewire-sys) are generated from on the
# release host; keep it in step with that host's pipewire package.
pipewire_version=1.6.8
pipewire_sha256=8181172a1d95131f6af8bbc0b98f90b2a33349b042b84c3ce57dd5d11348cc58
libva_version=2.22.0
libva_sha256=467c418c2640a178c6baad5be2e00d569842123763b80507721ab87eb7af8735
libdrm_version=2.4.124
libdrm_sha256=543544aeadf0c8bea920d00f75e5dc2ff2ac3702e034651a11db40d3ec38becf
meson_version=1.9.1
ninja_version=1.13.0
glibc=${FERRYX_CLI_RUNTIME_GLIBC:-2.28}
jobs=${FERRYX_CLI_RUNTIME_JOBS:-4}

fetch() {
  curl --fail --location --max-time 300 "$1" -o "$2"
  if [[ $(sha256sum "$2" | cut -d' ' -f1) != "$3" ]]; then
    printf '%s: checksum mismatch\n' "$2" >&2
    exit 1
  fi
  mkdir -p "$4"
  tar -xf "$2" -C "$4" --strip-components=1
}
fetch "https://gitlab.freedesktop.org/pipewire/pipewire/-/archive/$pipewire_version/pipewire-$pipewire_version.tar.gz" pipewire.tar.gz "$pipewire_sha256" src-pipewire
fetch "https://github.com/intel/libva/archive/refs/tags/$libva_version.tar.gz" libva.tar.gz "$libva_sha256" src-libva
fetch "https://gitlab.freedesktop.org/mesa/drm/-/archive/libdrm-$libdrm_version/drm-libdrm-$libdrm_version.tar.gz" libdrm.tar.gz "$libdrm_sha256" src-libdrm

python3 -m venv meson-venv
meson-venv/bin/pip install --quiet --disable-pip-version-check "meson==$meson_version" "ninja==$ninja_version"
meson=$work/meson-venv/bin/meson
# meson runs the ninja from the same venv, so no host ninja package is needed.
export PATH="$work/meson-venv/bin:$PATH"

mkdir -p zig-bin
printf '#!/bin/sh\nexec zig cc -target x86_64-linux-gnu.%s "$@"\n' "$glibc" > zig-bin/cc
printf '#!/bin/sh\nexec zig c++ -target x86_64-linux-gnu.%s "$@"\n' "$glibc" > zig-bin/c++
printf '#!/bin/sh\nexec zig ar "$@"\n' > zig-bin/ar
# pkg-config sees only what this script installed into stage/, so no host library leaks in.
printf '#!/bin/sh\nPKG_CONFIG_SYSROOT_DIR=%s PKG_CONFIG_LIBDIR=%s exec pkg-config "$@"\n' "$work/stage" "$work/stage/usr/lib/pkgconfig" > zig-bin/pkg-config
chmod +x zig-bin/cc zig-bin/c++ zig-bin/ar zig-bin/pkg-config
cat > cross.ini <<EOF
[binaries]
c = '$work/zig-bin/cc'
cpp = '$work/zig-bin/c++'
ar = '$work/zig-bin/ar'
strip = 'strip'
pkg-config = '$work/zig-bin/pkg-config'
[host_machine]
system = 'linux'
cpu_family = 'x86_64'
cpu = 'x86_64'
endian = 'little'
EOF
# Each step's output goes to a log in the build dir, not to stdout: run over a non-blocking SSH
# pipe, meson's Python gets EAGAIN on its thousands of "Installing ..." lines and aborts the install
# (BlockingIOError: write could not complete without blocking). The log tail is printed on failure.
build() {
  local name=$1 src=$2
  shift 2
  local log="$work/build-$name.log"
  if ! { "$meson" setup "build-$name" "$src" --cross-file cross.ini --prefix=/usr --libdir=lib --buildtype=release "$@" &&
    ninja -C "build-$name" -j"$jobs" &&
    DESTDIR="$work/stage" ninja -C "build-$name" install; } >"$log" 2>&1 </dev/null; then
    tail -40 "$log" >&2
    printf '%s build failed; full log: %s\n' "$name" "$log" >&2
    return 1
  fi
  printf '%s built\n' "$name"
}

build libdrm src-libdrm -Dauto_features=disabled -Dintel=disabled -Dradeon=disabled -Damdgpu=disabled \
  -Dnouveau=disabled -Dvmwgfx=disabled -Dfreedreno=disabled -Dvc4=disabled -Detnaviv=disabled \
  -Dexynos=disabled -Domap=disabled -Dtegra=disabled -Dcairo-tests=disabled -Dman-pages=disabled \
  -Dvalgrind=disabled -Dtests=false -Dinstall-test-programs=false
build libva src-libva -Dwith_x11=no -Dwith_glx=no -Dwith_wayland=no -Dwith_win32=no -Denable_docs=false \
  -Ddisable_drm=false -Ddriverdir=/usr/lib/x86_64-linux-gnu/dri:/usr/lib64/dri:/usr/lib/dri
# auto_features=disabled turns off every optional dependency; the options below are the ones that
# default to enabled. spa-plugins and audioconvert stay on because the build graph requires them.
# PLUGINDIR/MODULEDIR become colon-separated lists (pipewire.c and impl-module.c split them on ':'),
# so the bundled libpipewire finds the destination host's SPA plugins and modules on every layout.
pw_layouts() { printf '"/usr/lib/x86_64-linux-gnu/%s:/usr/lib64/%s:/usr/lib/%s"' "$1" "$1" "$1"; }
sed -i \
  -e "s|^cdata.set_quoted('MODULEDIR', modules_install_dir)|cdata.set('MODULEDIR', '$(pw_layouts pipewire-0.3)')|" \
  -e "s|^cdata.set_quoted('PLUGINDIR', spa_plugindir)|cdata.set('PLUGINDIR', '$(pw_layouts spa-0.2)')|" \
  src-pipewire/meson.build
grep -q "cdata.set('MODULEDIR', '\"" src-pipewire/meson.build
grep -q "cdata.set('PLUGINDIR', '\"" src-pipewire/meson.build
build pipewire src-pipewire -Dauto_features=disabled -Dsession-managers=[] -Dexamples=disabled -Dtests=disabled \
  -Dinstalled_tests=disabled -Ddocs=disabled -Dman=disabled -Dsystemd-user-service=disabled \
  -Dpipewire-alsa=disabled -Dpipewire-jack=disabled -Dpipewire-v4l2=disabled \
  -Dspa-plugins=enabled -Daudioconvert=enabled -Daudiomixer=disabled -Dcontrol=disabled \
  -Daudiotestsrc=disabled -Dsupport=disabled -Dvideoconvert=disabled -Dvideotestsrc=disabled \
  -Dbluez5-backend-hsp-native=disabled -Dbluez5-backend-hfp-native=disabled \
  -Dbluez5-backend-ofono=disabled -Dbluez5-backend-hsphfpd=disabled -Ddbus=disabled \
  -Dflatpak=disabled

for lib in libpipewire-0.3.so.0 libva.so.2 libva-drm.so.2 libdrm.so.2; do
  cp -L "$work/stage/usr/lib/$lib" "$prefix/lib/$lib"
  # Each finds its bundled siblings (libva-drm -> libva, libdrm) next to itself.
  patchelf --set-rpath '$ORIGIN' "$prefix/lib/$lib"
  ln -sf "$lib" "$prefix/lib/${lib%.so.*}.so"
done

max_glibc=
for lib in "$prefix"/lib/*.so.*; do
  lib_max=$(objdump -T "$lib" | awk '/\*UND\*/' | { grep -oE 'GLIBC_[0-9]+(\.[0-9]+)+' || true; } | sort -V | tail -1)
  if [[ -n $lib_max && $(printf '%s\n' "GLIBC_$glibc" "$lib_max" | sort -V | tail -1) != "GLIBC_$glibc" ]]; then
    printf '%s requires %s; maximum permitted is GLIBC_%s\n' "$lib" "$lib_max" "$glibc" >&2
    exit 1
  fi
  max_glibc=$(printf '%s\n' "$max_glibc" "$lib_max" | sort -V | tail -1)
done
printf 'PIPEWIRE=%s %s\nLIBVA=%s %s\nLIBDRM=%s %s\nGLIBC_FLOOR=%s\nMAX_GLIBC=%s\n' \
  "$pipewire_version" "$pipewire_sha256" "$libva_version" "$libva_sha256" "$libdrm_version" "$libdrm_sha256" \
  "$glibc" "$max_glibc" > "$prefix/build-receipt.txt"
