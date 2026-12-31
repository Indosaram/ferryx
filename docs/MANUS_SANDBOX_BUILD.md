# Building Ferryx on a Manus sandbox

A Manus free-plan task sandbox is an ephemeral Ubuntu 24.04 VM that can be joined to the tailnet
over Tailscale and reached with `ssh`. It is useful when every machine in
`scripts/pick-build-host.sh` is busy and a Linux build has to happen now. It is **not** a
permanent build host: the sandbox suspends as soon as the Manus task goes idle, which drops SSH.

Verified end to end on 2026-11-05 at `35e91ab`: `ferryx-cli`, `ferryx-relay` and `ferryx-account`
built in 7m 10s and `ferryx-cli --version` printed `ferryx-cli 2026.1101.1`. The Rust, Ghostty and
build commands below were updated on 2026-12-31 for the current toolchain pins and crate layout and
have not been rerun on a sandbox.

## Machine

| Item | Value |
| --- | --- |
| CPU | 6 vCPU — Intel Xeon @ 2.50 GHz, 1 socket / 3 cores / 2 threads per core, KVM full virt |
| RAM | 24 GB (25,004,324 kB `MemTotal`) |
| Swap | 8 GB `/swapfile` — **added by hand**, not in the base image and not in `/etc/fstab` |
| Disk | 48 GB virtio (`/dev/vda`, 52,799,397,888 bytes), single ext4 root |
| OS | Ubuntu 24.04.5 LTS, kernel 6.18.38+, x86_64 |
| GPU | none |
| Network | Tailscale userspace (`100.119.158.87`), DERP relay only, no public IP |
| Access | `ssh manus-sbx` (openssh-server + ed25519 key pushed into `~/.ssh/authorized_keys`) |

The RAM figure is real, but the disk is the binding constraint — see "Disk budget" below.

## Why a plain `cargo build` does not work

The sandbox link is fine for GitHub (6.4 MB/s measured) and useless for crates.io:
`static.crates.io` served 15–24 KB/s. The usual mirrors did no better (`rsproxy` 20 KB/s,
`ustc`/`tuna`/`sjtu` did not respond). Assume the registry is unreachable and vendor from the Mac.

## 1. Prepare the box (once per sandbox)

```bash
sudo apt-get update
sudo apt-get install -y build-essential curl git unzip pkg-config libssl-dev cmake clang \
  libclang-dev libsqlite3-dev libwebkit2gtk-4.1-dev libgtk-3-dev \
  libayatana-appindicator3-dev librsvg2-dev libxdo-dev libsoup-3.0-dev \
  protobuf-compiler rsync
```

Rust. `rust-toolchain.toml` pins 1.100.1 for every Ferryx build host, and `src-tauri/Cargo.toml`
declares `rust-version = "1.93"`. Install the pinned version:

```bash
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --default-toolchain 1.100.1 \
  --component clippy --component rustfmt
```

Zig 0.17.0 is mandatory for the pinned Ghostty terminal. Without a Zig on `PATH` the Ghostty build
step stops before Rust ever compiles a crate:

```bash
curl -fLO https://ziglang.org/download/0.17.0/zig-x86_64-linux-0.17.0.tar.xz
tar xf zig-x86_64-linux-0.17.0.tar.xz -C /opt && mv /opt/zig-x86_64-linux-0.17.0 /opt/zig
sudo ln -sf /opt/zig/zig /usr/local/bin/zig && zig version   # 0.17.0
```

Swap. Added as headroom before the first build; no OOM was observed in the two runs, and 24 GB
carried `-j6` without it. Add it anyway on a smaller sandbox:

```bash
sudo fallocate -l 8G /swapfile && sudo chmod 600 /swapfile
sudo mkswap /swapfile && sudo swapon /swapfile
```

This is not added to `/etc/fstab`, so a reboot clears it. The sandbox only suspends instead of
rebooting, so the swap survives in practice; re-run the three commands after any restart.

The submodules arrive empty and Ghostty is one of them (`src-tauri/vendor/ghostty`), which the
build needs before Zig is ever invoked:

```bash
cd ~/src/ferryx
git submodule update --init --depth 1 src-tauri/vendor/ghostty
git submodule status src-tauri/vendor/ghostty   # EXPECTED_GHOSTTY_SHA in src-tauri/native_terminal/build_ghostty.rs
```

If the box checkout is a shallow export without submodule support, clone and move it instead:

```bash
git clone --filter=blob:none https://github.com/Indosaram/ghostty.git /tmp/ghostty
cd /tmp/ghostty && git checkout 7645eb5efb3c147726fc2104f87f0ac2c49681ee
rm -rf ~/src/ferryx/src-tauri/vendor/ghostty
mv /tmp/ghostty ~/src/ferryx/src-tauri/vendor/ghostty
```

The hash is the pin on 2026-12-31. Take the one for your revision from `EXPECTED_GHOSTTY_SHA`; the
build refuses any other. The pin lives in the Indosaram fork, not in `ghostty-org/ghostty`.

## 2. Vendor on the Mac and transfer

Vendor from **the same commit the box checks out**. A newer local `HEAD` produces a lock that
resolves to crates the older checkout's `Cargo.lock` does not mention, and the offline build fails
with a version-selection error instead of a network error.

```bash
# on the Mac, in a clean clone at the revision the box will build
git clone --depth 1 https://github.com/Indosaram/ferryx.git /tmp/ferryx-src
cd /tmp/ferryx-src/src-tauri
cargo vendor --locked /tmp/vendor-ferryx

# macOS metadata must not ride along: the archive gets ._* junk and drops checksum files
tar --no-xattrs --no-mac-metadata -czf /tmp/vendor-ferryx.tgz -C /tmp vendor-ferryx

# the box needs rsync installed; macOS openrsync has no --append-verify
rsync -a --partial --append -e "ssh -o BatchMode=yes -o ServerAliveInterval=15" \
  /tmp/vendor-ferryx.tgz manus-sbx:/tmp/
```

Unpack and point cargo at it. Both the workspace root and `src-tauri` need the config, because the
two are separate cargo invocations:

```bash
tar xzf /tmp/vendor-ferryx.tgz -C ~/vendor
for d in ~/src/ferryx ~/src/ferryx/src-tauri; do
  cat > "$d/.cargo/config.toml" <<'EOF'
[source.crates-io]
replace-with = "vendored-sources"

[source.vendored-sources]
directory = "/home/ubuntu/vendor/vendor-ferryx"

[net]
offline = true
EOF
done
```

This overwrites the repository's own `.cargo/config.toml` (`FFMPEG_DIR`, `CMAKE_POLICY_VERSION_MINIMUM`,
`OPUS_NO_PKG`). That is intentional for a headless build — `remote-desktop` stays off, so the
FFmpeg SDK is never linked — but do not copy the box's config back into the checkout.

## 3. Build the headless binaries

```bash
cd ~/src/ferryx
cargo build --offline --manifest-path src-tauri/Cargo.toml --no-default-features --bin ferryx-cli -j6
cargo build --offline --manifest-path crates/ferryx-relay/Cargo.toml --bin ferryx-relay -j6
cargo build --offline --manifest-path crates/ferryx-account/Cargo.toml --bin ferryx-account -j6
```

Output lands in `~/src/ferryx/target/debug/`. Copy the three binaries somewhere durable before any
cleanup; they are reproducible from the vendored directory in a few minutes.

No extra hub features are needed: `--no-default-features` leaves the hub, desktop and remote desktop
out. Add `--features cli-full` for the hub, mail, calendar and cloud commands.

## 4. Verify

```bash
~/src/ferryx/target/debug/ferryx-cli --version        # ferryx-cli 2026.1101.1
```

`ferryx-account` and `ferryx-relay` refuse to start without configuration:
`ferryx-account` needs `FERRYX_DEPLOYMENT_MODE` (`commercial` or `selfhost`) plus
`FERRYX_ACCOUNT_ORIGIN`, `ferryx-relay` needs `FERRYX_DEPLOYMENT_MODE`. Getting as far as a bind
attempt means the binary is healthy.

## Disk budget

A 48 GB root is enough for one repository at a time, not two.

| Artifact | Size |
| --- | --- |
| `target` after a debug build | ~17 GB (12 GB `deps`, 4.1 GB `incremental`) |
| `vendor/vendor-ferryx` | 1.5 GB of crate sources |
| The three debug binaries | 2.9 GB together |

A second repository's `target` fills the volume and the build dies with
`No space left on device (os error 28)` partway through `deps`. Reclaim space, in this order:

```bash
cd ~/src/ferryx
rm -rf target/debug/incremental     # 4.1 GB, regenerated
cp target/debug/ferryx-{cli,relay,account} ~/bin/ && rm -rf target
```

## Sleeping and waking

When the Manus task is idle the sandbox suspends and `ssh` times out. Memory and disk survive
**only while the task still exists**; the processes do not. Wake it by sending any message to the
task in the Manus web app, then reconnect once the node is back online (observed ~30 s after one
such wake). Long builds therefore belong in `nohup` with a log file, so a suspend does not lose the
output — but a suspend **does** kill the build, and it has to be restarted (incrementally, from the
last compiled crate).

A suspended task and a deleted task look identical from the tailnet, so reachability alone cannot tell
them apart. What is certain: deleting the Manus task destroys the VM, and the Tailscale peer stays
registered afterwards with a valid `KeyExpiry`. Neither `tailscale status` nor a live key proves the
box exists; only a passing `ssh` does. To decide which case it is, look at the task in the Manus web
app.

Observed on 2026-11-05: the node read `offline, last seen 11h ago` with `KeyExpiry 2027-05-03` while
`ping`, `nc` and `ssh` all timed out and `tailscale ping` got no reply. That state is reachable-but-gone
or suspended-and-not-woken; the tailnet cannot say which.
