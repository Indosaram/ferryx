#!/usr/bin/env bash
# Runs test shards of a bundle made by shard.mjs on a disposable Linux machine, without compiling.
# sandbox.mjs sends it with REV SHARDS INDEX FLEET_MACHINE set, and writes BUNDLE_URL and RESULT_URL
# (presigned URLs, no keys) to ENVFILE, so that they are never on a command line.
# Whatever happens, one result.tgz (result.json, shard JSON and logs) is PUT to RESULT_URL.
set -euo pipefail

# Default checkout path the bundle binaries embed; overridden dynamically when bins.json
# records a container checkout path (e.g. /__w/ferryx/ferryx).
CHECKOUT=${FLEET_CHECKOUT:-/home/runner/work/ferryx/ferryx}
DISTRO="ubuntu 24.04"
ROOTFS_URL=https://cdimage.ubuntu.com/ubuntu-base/releases/24.04/release/ubuntu-base-24.04.5-base-amd64.tar.gz
ROOTFS=/ubuntu2404
SELF=/tmp/fleet-box.sh
ENVFILE=/tmp/fleet-box.env

distro() { (. /etc/os-release && echo "$ID $VERSION_ID"); }

# curl reads the URL from stdin, so it never appears in a process list or log.
fetch() { printf 'url = "%s"\n' "$1" | curl -fsS --retry 3 -K - "${@:2}"; }

# Any other image runs everything inside an Ubuntu 24.04 root instead.
enter_rootfs() {
  if [ "$(id -u)" != 0 ]; then
    sudo -n true || { echo "box: image is $(distro), not $DISTRO, and there is no root for a chroot" >&2; exit 1; }
    exec sudo -E bash "$SELF" bootstrap
  fi
  echo "box: image is $(distro), not $DISTRO, using a chroot"
  mkdir -p "$ROOTFS"
  fetch "$ROOTFS_URL" -L | tar -xz -C "$ROOTFS"
  mount -t proc proc "$ROOTFS/proc"
  mount -o rbind /sys "$ROOTFS/sys"
  mount -o rbind /dev "$ROOTFS/dev"
  cp /etc/resolv.conf "$ROOTFS/etc/resolv.conf"
  cp "$SELF" "$ROOTFS$SELF"
  echo "$ROOTFS" > /tmp/fleet-root
  exec chroot "$ROOTFS" /usr/bin/env HOME=/root PATH=/usr/sbin:/usr/bin:/sbin:/bin bash "$SELF" bootstrap
}

bootstrap() {
  [ "$(distro)" = "$DISTRO" ] || enter_rootfs
  if [ "$(id -u)" = 0 ]; then
    export DEBIAN_FRONTEND=noninteractive
    apt-get update -qq
    apt-get install -y -qq --no-install-recommends sudo >/dev/null
    id runner >/dev/null 2>&1 || useradd -m -s /bin/bash runner
    echo 'runner ALL=(ALL) NOPASSWD:ALL' > /etc/sudoers.d/runner
  elif ! id runner >/dev/null 2>&1; then
    sudo useradd -m -s /bin/bash runner
    echo 'runner ALL=(ALL) NOPASSWD:ALL' | sudo tee /etc/sudoers.d/runner >/dev/null
  fi
  # The outer user reads the results from here.
  if [ "$(id -u)" = 0 ]; then chmod 755 /home/runner; else sudo chmod 755 /home/runner; fi
  local as=(runuser -u runner --)
  [ "$(id -u)" = 0 ] || as=(sudo -E runuser -u runner --)
  exec "${as[@]}" env HOME=/home/runner PATH="$PATH" bash "$SELF" run
}

phase() { echo "box: phase $1 at ${SECONDS}s"; }

# Unpacked as it arrives, so the disk never holds the archive too.
unpack_bundle() {
  fetch "$BUNDLE_URL" | tar -xz
  echo "box: R2 get ok"
}

run() {
  sudo apt-get update -qq
  # openssh-client and -server: the hosted runners have both and the ssh tunnel tests run them.
  sudo env DEBIAN_FRONTEND=noninteractive apt-get install -y -qq --no-install-recommends \
    ca-certificates curl git iproute2 openssh-client openssh-server tar gzip unzip time >/dev/null
  sudo mkdir -p /run/sshd
  # The LAN-mode remote tests need a private IPv4, which a runner has and some microVMs do not.
  if ! ip -4 -o addr show | grep -qE 'inet (10\.|192\.168\.|172\.(1[6-9]|2[0-9]|3[01])\.)'; then
    local dev
    dev=$(ip -4 route show default | awk '{print $5; exit}')
    if [ -n "$dev" ]; then
      sudo ip addr add 10.213.0.1/32 dev "$dev"
      echo "box: added a private address on $dev"
    else
      echo "box: no private IPv4 and no default route; the LAN-mode tests will fail"
    fi
  fi
  phase checkout
  sudo mkdir -p "$CHECKOUT"
  # A box whose disk is too small unpacks into memory instead; the path the binaries embed stays.
  if [ -n "${FLEET_TMPFS:-}" ]; then
    sudo mount -t tmpfs -o "size=$FLEET_TMPFS" tmpfs /home/runner/work
    sudo mkdir -p "$CHECKOUT"
  fi
  sudo chown -R "$(id -u):$(id -g)" /home/runner/work
  cd "$CHECKOUT"
  git init -q .
  git fetch -q --depth 1 https://github.com/Indosaram/ferryx.git "$REV"
  git checkout -q --detach FETCH_HEAD
  git submodule update -q --init --recursive --depth 1
  phase deps
  # The same set the hosted runners install before running shards.
  # shellcheck source=../farm-test/lib.sh
  source scripts/farm-test/lib.sh
  ensure_bun
  ensure_tauri_linux_deps
  ensure_ferryx_linux_deps
  phase bundle
  unpack_bundle
  # If the bundle was compiled inside a container (e.g. /__w/ferryx/ferryx), symlink its
  # recorded checkout path to $CHECKOUT so embedded CARGO_MANIFEST_DIR paths resolve identically.
  if [ -f fleet-out/bins.json ]; then
    recorded=$(bun -e 'const b=JSON.parse(require("node:fs").readFileSync("fleet-out/bins.json","utf8")); if (b.checkout) console.log(b.checkout);' 2>/dev/null || true)
    if [ -n "$recorded" ] && [ "$recorded" != "$CHECKOUT" ] && [ ! -e "$recorded" ]; then
      sudo mkdir -p "$(dirname "$recorded")"
      sudo ln -sfn "$CHECKOUT" "$recorded"
    fi
  fi
  # They let their holder write this box's result; the outer process keeps its own copy.
  unset BUNDLE_URL RESULT_URL
  git config --global user.name ferryx-ci
  git config --global user.email ferryx-ci@users.noreply.github.com
  git config --global init.defaultBranch main
  mkdir -p /tmp/fleet-tmp
  export TMPDIR=/tmp/fleet-tmp GIT_CEILING_DIRECTORIES=/tmp/fleet-tmp
  phase tests
  /usr/bin/time -f %M -o fleet-peak-rss bun scripts/test-fleet/shard.mjs run \
    --from fleet-out --shards "$SHARDS" --index "$INDEX" --out fleet-results
}

# The outermost process: whatever the inner stages did, report it.
main() {
  local rc=0 out=${FLEET_OUT:-/tmp/fleet-result} root=""
  # Exported, so the chroot and the runner user inherit the URLs.
  if [ -f "$ENVFILE" ]; then
    set -a
    # shellcheck source=/dev/null
    . "$ENVFILE"
    set +a
    # A test must not be able to read the URLs back from the file.
    rm -f "$ENVFILE"
  fi
  rm -rf "$out" /tmp/fleet-root
  mkdir -p "$out"
  bash "$SELF" bootstrap >"$out/box.log" 2>&1 || rc=$?
  [ -f /tmp/fleet-root ] && root=$(cat /tmp/fleet-root)
  if ! cp "$root$CHECKOUT"/fleet-results/shard-* "$out/" 2>>"$out/box.log"; then
    echo "box: there is no shard result" >>"$out/box.log"
    [ "$rc" != 0 ] || rc=1
  fi
  local rss
  rss=$(tail -n 1 "$root$CHECKOUT/fleet-peak-rss" 2>/dev/null || true)
  printf '{"rc":%d,"seconds":%d,"peakRssKb":%d,"image":"%s","glibc":"%s","chroot":%s,"cpus":%d,"memKb":%d,"diskFreeKb":%d}\n' \
    "$rc" "$SECONDS" "${rss:-0}" "$(distro)" "$(getconf GNU_LIBC_VERSION 2>/dev/null || echo musl)" \
    "$([ -n "$root" ] && echo true || echo false)" "$(nproc)" \
    "$(awk '/^MemTotal/{print $2}' /proc/meminfo)" "$(df -Pk /tmp | awk 'NR==2{print $4}')" >"$out/result.json"
  tar -czf "$out.tgz" -C "$out" .
  fetch "$RESULT_URL" -T "$out.tgz"
  echo "box: result uploaded, rc=$rc"
}

case "${1:-main}" in
  main) main ;;
  bootstrap) bootstrap ;;
  run) run ;;
esac
