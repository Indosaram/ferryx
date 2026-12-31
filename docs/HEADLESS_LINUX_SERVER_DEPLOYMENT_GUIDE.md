# Headless Linux Server Deployment Guide for Ferryx

> **Current setup (2026-09-28):** Prefer the standalone `ferryx-cli` installer below and
> `ferryx-cli account login --email you@example.com --origin https://your-account-service.example`
> for headless machine enrollment. Run `ferryx-cli --daemon` under a service manager or in
> a dedicated terminal. The older GUI binary dependency discussion below applies
> to `ferryx`, not to the standalone `ferryx-cli`.

This guide explains how to deploy and operate Ferryx in headless daemon mode on a Linux server without a graphical display. It documents mechanics confirmed in the source code, including process execution, Unix domain sockets, file locks, systemd service configuration, remote access network modes, pairing, and troubleshooting. External operational recommendations, such as unit definitions and package installation commands, require adaptation to your environment.

---

## 1. Architectural Overview

Ferryx can run in two primary launch modes:

1. **GUI Mode (Default):** Runs the full Tauri desktop application with its native window and graphical interface (`src-tauri/src/main.rs:37`).
2. **Headless Daemon Mode (`--daemon`):** Launches a foreground Tokio multi-thread runtime without initializing any desktop windowing, GTK, or display subsystems (`src-tauri/src/main.rs:35`, `crates/ferryx-cli/src/cli.rs:7755-7925`). This process runs in the foreground rather than self-daemonizing.

Background terminal PTY processes, workspace state, agent extension hooks, session persistence, and client connections are coordinated by the daemon over a local Unix domain socket (`crates/ferryx-daemon/src/daemon/server/serve_loop.rs:1475-1565,1630-1775`, `crates/ferryx-daemon/src/daemon/server/agent_ingress.rs:1337-1405`). Live child PTY processes do not survive host reboots or daemon restarts. Session layouts and remote session descriptors are saved to disk (`crates/ferryx-daemon/src/daemon/server/construction.rs:163-173,217-222`, `crates/ferryx-daemon/src/daemon/session_service.rs:5553`).

When configured, the daemon also runs the remote gateway HTTP and WebSocket server (`crates/ferryx-remote-gateway/src/remote/server.rs:144-790`, `crates/ferryx-remote-gateway/src/remote/server/gateway_listener.rs:306-360,425-700`). The Ferryx desktop app on another computer can connect over a local network, a Tailscale tailnet, or a reverse relay tunnel. The Ferryx mobile app connects through the default relay (`https://relay.ferryx.dev`) only. The gateway serves no web page; opening its address in a browser answers 404.

### Internal Identifiers and Compatibility Paths

Ferryx maintains compatibility with earlier runtime and branch conventions. The user-facing application name is Ferryx (`src-tauri/tauri.conf.json:3-5`), but several internal filesystem and protocol identifiers retain their existing naming:

* Runtime directory: `/tmp/ferryx-<UID>` (with `/tmp/rorca-<UID>` legacy compatibility) for release builds and `-dev` suffix for debug builds, where `<UID>` is the numeric user ID returned by POSIX `libc::getuid` (`crates/ferryx-foundation/src/runtime_paths.rs:172,182-192`). Note that `libc::getuid` returns the real user ID, not the effective UID (`geteuid`). The path can be overridden with `FERRYX_RUNTIME_DIR` (`:165`).
* Canonical daemon socket: `/tmp/ferryx-<UID>/daemon.sock` (`crates/ferryx-foundation/src/runtime_paths.rs:222`).
* Agent state socket: `/tmp/ferryx-<UID>/agent-state.sock` (`crates/ferryx-foundation/src/runtime_paths.rs:403`).
* Persistent user configuration directory: `~/.ferryx/` (`crates/ferryx-foundation/src/runtime_paths.rs:314`), overridden by `FERRYX_DATA_DIR`.
* Session state path resolution (`crates/ferryx-foundation/src/runtime_paths.rs:344-401`): Linux prioritizes `$XDG_DATA_HOME/rorca/session_state.json`, falling back to `$HOME/.local/share/rorca/session_state.json`. If neither base is found, `dirs_fallback()` appends `rorca/session_state.json` to `$HOME/.rorca`, producing `$HOME/.rorca/rorca/session_state.json`. If no home base can be resolved, it falls back to `<runtime_dir>/session_state.json`. Debug runtime appends `session_state.dev.json` or uses `rorca-dev`. The directory can be redirected with `FERRYX_SESSION_DIR` (`:12-16,345`).
* SSH host registry: Linux defaults to `$XDG_DATA_HOME/com.ferryx.app/ssh_hosts.json` or `$HOME/.local/share/com.ferryx.app/ssh_hosts.json` (`crates/ferryx-foundation/src/runtime_paths.rs:469-481`), or in debug mode `.../com.ferryx.app/dev/ssh_hosts.json`. Only when `FERRYX_DATA_DIR` is set does it relocate to `<FERRYX_DATA_DIR>/ssh_hosts.json`.
* Internal git branch namespace: `<prefix>/<ws-id>/<slug>` (default `ferryx`, legacy `orca`, `crates/ferryx-foundation/src/worktree_naming.rs:58-63`, `crates/ferryx-worktree/src/manager.rs:706-745`).
* Worktree cache directory: `.ferryx-worktrees/` (legacy `.orca-worktrees/`) inside git repositories (`crates/ferryx-foundation/src/worktree_naming.rs:16,56`).

---

## 2. Prerequisites

### Host Environment

* **Architecture:** Linux `x86_64` and `aarch64` have prebuilt `ferryx-cli` binaries.
  * `ferryx-cli-linux-amd64.tar.gz` (default on glibc `x86_64`): full CLI + remote-desktop host + LGPL FFmpeg/PipeWire runtime bundle (glibc 2.28 floor).
  * `ferryx-cli-linux-amd64-headless` (opt-in via `install.sh --headless` / `FERRYX_HEADLESS=1`, or selected automatically on musl-only `x86_64` hosts such as Alpine): thin statically linked `x86_64-unknown-linux-musl` binary (~44 MiB, zero shared library dependencies, no `PT_INTERP`). Leaves out desktop GUI, `hub`, `mail`, `calendar`, `cloud-host`, and `remote-desktop` while keeping PTY/`libghostty-vt`, relay/direct/WebRTC pairing, `ssh`/`exec`/`file cp`/`tunnel`, `worktree`, `agent_detect`/`agent_control`, `vault`, and `browser`.
  * `ferryx-cli-linux-arm64`: thin statically linked `aarch64-unknown-linux-musl` binary (~39 MiB, zero shared library dependencies, no remote desktop).
* **libc floor:** the default `x86_64` remote-desktop bundle requires glibc 2.28 or newer (checked at release time by `check_cli_glibc` in `scripts/lib/release-platforms.mjs`: RHEL/Alma/Rocky 8+, Debian 10+, Ubuntu 20.04+, SLES 15 SP3+). The static musl builds (`ferryx-cli-linux-amd64-headless` and `ferryx-cli-linux-arm64`) have zero libc or shared-library dependencies (checked at release time by `check_cli_static`) and run on Alpine, scratch/distroless containers, and older glibc Linux hosts alike.
* **Init System:** `systemd` is recommended as an external process manager, not a runtime daemon prerequisite.
* **Operating Account:** A standard, non-root user account is recommended. The daemon verifies that the runtime directory is owned by the process real UID (`crates/ferryx-foundation/src/runtime_paths.rs:557-564`), without explicitly blocking `root`. Running as `root` carries operational risks, including root-owned cache and worktree files conflicting with unprivileged workflows.
* **Core Utilities:** `hostname` is resolved via `PATH` lookup with fallback to `"Ferryx machine"` (`crates/ferryx-foundation/src/remote_paths.rs:82-94`). Git is used for worktree operations (`crates/ferryx-worktree/src/manager.rs:4-7`). Shell tools like `curl`, `ss`, `lsof`, and `ip` are suggested diagnostic aids.

### Build and Runtime Dependencies

When building the desktop `ferryx` binary from source on Debian or Ubuntu hosts, install these packages plus the ones in the README's [Linux package list](../README.md#prerequisites) (Meson, Ninja, CMake and the remote desktop headers):

```bash
sudo apt-get update
sudo apt-get install -y --no-install-recommends \
  build-essential \
  curl \
  wget \
  file \
  libssl-dev \
  libasound2-dev \
  libgtk-3-dev \
  libwebkit2gtk-4.1-dev \
  pkg-config \
  git
```

Shared library requirements:
`gtk` and `webkit2gtk` are optional dependencies that the default `desktop` feature of `src-tauri/Cargo.toml` turns on, so their `-sys` crates run `pkg-config` in every build of `ferryx`. `ferryx-cli` built with `--no-default-features` leaves them, FFmpeg and the other desktop libraries out.
These dependencies link shared libraries into the binary. Even though headless launch bypasses display initialization (`src-tauri/src/main.rs:35`), the compiled executable dynamically links against GTK 3 and WebKitGTK 4.1 (`src-tauri/tauri.conf.json:90-98`). The dynamic linker requires these runtime shared libraries (`libgtk-3.so.0`, `libwebkit2gtk-4.1.so.0`) on the host system at process startup.
Package commands in this guide are external recommendations, not tested minimal package sets.

Bundling a Debian package or running `bun tauri build` additionally requires:

```bash
sudo apt-get install -y --no-install-recommends \
  libxdo-dev \
  libayatana-appindicator3-dev \
  librsvg2-dev \
  patchelf
```

For toolchains, install:
* **Rust:** rustup; `rust-toolchain.toml` pins 1.100.1, which rustup installs on first use (`src-tauri` needs at least 1.93).
* **Bun:** 1.4 or newer (`oven-sh/setup-bun` or official installer). Node.js is not needed.
* **Zig:** Exactly `0.17.0` (`REQUIRED_ZIG_VERSION` in `src-tauri/native_terminal/build_ghostty.rs`), required to compile the vendored Ghostty VT component, also for `ferryx-cli`. Download it from https://ziglang.org/download/; a package manager may carry another version, which the build refuses.

---

## 3. Building and Installation

### Option A: Install the Debian Package (`.deb`)

Release pipelines build Debian packages targeting amd64 (`scripts/lib/release-platforms.mjs:609-622`, `src-tauri/tauri.conf.json:51-58,90-99`):

```bash
sudo dpkg -i Ferryx_amd64.deb || sudo apt-get install -f -y
```

This installation expects to place the executable in `/usr/bin/ferryx`. Verify the installed path with `command -v ferryx`.

### Option B: Extract from AppImage

AppImage packages bundle required runtime dependencies. If you deploy on headless hosts without FUSE, extract the bundle:

```bash
chmod +x Ferryx_amd64.AppImage
./Ferryx_amd64.AppImage --appimage-extract
```

Extracted files remain in `squashfs-root`.
Do not copy libraries from `squashfs-root/usr/lib/*` directly into `/usr/local/lib/` or suppress copy errors. Blindly copying libraries bypasses system package tracking and linker configuration.
Instead, install runtime shared libraries (`libgtk-3-0`, `libwebkit2gtk-4.1-0`) through your system package manager. Alternatively, keep the extracted directory intact in an application root such as `/opt/ferryx` and invoke the binary using `LD_LIBRARY_PATH=/opt/ferryx/usr/lib /opt/ferryx/usr/bin/ferryx --daemon`.

### Option B2: One-Line Installer (Recommended for `ferryx-cli`)

```bash
# Default on glibc Linux x86_64 (full CLI + remote-desktop bundle):
curl -fsSL https://relay.ferryx.dev/install.sh | bash

# Thin static musl headless daemon (~44 MiB, zero shared libraries; auto-selected on Alpine/musl):
curl -fsSL https://relay.ferryx.dev/install.sh | sh -s -- --headless
```

The installer detects the OS/architecture, downloads the matching standalone `ferryx-cli`
binary from the relay (falling back to the GitHub release), verifies the Linux ELF header and
the SHA256 checksum listed in the release's `SHA256SUMS`, and installs to `~/.local/bin` (or
`/usr/local/bin` when run as root). On Linux `x86_64`, pass `--headless` (or `FERRYX_HEADLESS=1`)
to install `ferryx-cli-linux-amd64-headless` (also chosen automatically when `/lib/ld-musl-x86_64.so.1`
exists without `/lib64/ld-linux-x86-64.so.2`). On Linux `aarch64` it installs `ferryx-cli-linux-arm64`,
a single static musl binary without remote desktop; other architectures exit with code 2 (use Option C). Pass `--no-up` to install without running `ferryx-cli up`. Override the target
directory with `FERRYX_INSTALL_DIR`, or the download origin with `FERRYX_ORIGIN`.
The same script is served from `https://ferryx.dev/install.sh`.

The Linux artifact is a tarball (`ferryx-cli-linux-amd64.tar.gz`) whose payload installs beside
the binary into `<install dir>/ffmpeg`:

* `ferryx-cli`: the headless daemon plus remote-desktop host, cross-compiled with
  `cargo zigbuild --target x86_64-unknown-linux-gnu.2.28`, so it loads against glibc 2.28 on
  every distribution listed under [Host Environment](#host-environment).
* `ffmpeg/`: the LGPL FFmpeg 9 shared libraries, built by the same zig C toolchain, plus
  `libpipewire-0.3.so.0`. Both are hard `NEEDED` entries of `ferryx-cli`, so the bundle carries
  them: a server with no `pipewire` package installed still starts the binary instead of failing
  in `ld.so` with `libpipewire-0.3.so.0: cannot open shared object file`. The copy is taken from
  the build host, so it is inspected by the same gate; a host whose `libpipewire` needs a symbol
  newer than `GLIBC_2.28` fails the release build instead of shipping a bundle that cannot start.
* `ffmpeg-legal/`, `build-receipt.txt`: licence texts, the FFmpeg configuration and
  `GLIBC_FLOOR=2.28`, the floor the artifact was verified against.

### Option C: Build from Source

You can build either the main `ferryx` binary or the standalone `ferryx-cli` binary.

1. Clone the repository and initialize submodules:
   ```bash
   git clone https://github.com/Indosaram/ferryx.git
   cd ferryx
   git submodule update --init --recursive
   bun install --frozen-lockfile
   bun install --cwd ui --frozen-lockfile
   bun run --cwd ui build
   ```
   The two `bun install` lines and the UI build are only needed for the desktop `ferryx` binary.
   Both binaries compile the vendored Ghostty source (`crates/ferryx-vt/build.rs`, which calls `build_ghostty::build_ghostty_vt`).
   The submodule must be initialized at the pinned commit (`EXPECTED_GHOSTTY_SHA` in `src-tauri/native_terminal/build_ghostty.rs`).

2. Compile the headless `ferryx-cli`, which needs no FFmpeg or desktop libraries:
   ```bash
   cargo build --manifest-path src-tauri/Cargo.toml --release --no-default-features --bin ferryx-cli
   ```
   Or compile the desktop `ferryx` binary. Its default `remote-desktop` feature links the pinned FFmpeg 9 SDK, which is prebuilt for `x86_64` Linux only; on `aarch64`, build FFmpeg with `scripts/build-ffmpeg-lgpl.sh` and set `FFMPEG_DIR` to its prefix instead of running the fetch:
   ```bash
   bun scripts/fetch-ffmpeg.mjs
   cargo build --manifest-path src-tauri/Cargo.toml --release --bin ferryx
   ```

3. Install the binaries you built into your system path:
   ```bash
   sudo install -m 0755 target/release/ferryx /usr/local/bin/ferryx
   sudo install -m 0755 target/release/ferryx-cli /usr/local/bin/ferryx-cli
   ```
   The repository root is a Cargo workspace, so Cargo emits build artifacts under `target/release/` there unless redirected by `CARGO_TARGET_DIR` or `--target`.

---

## 4. Daemon Mechanics, Sockets, and File Locking

The daemon adheres to strict POSIX security and concurrency rules. Understanding these paths avoids startup failures.

### Runtime Directory and Ownership Checks

On Unix platforms, the daemon resolves its runtime directory through this sequence:
1. Environment variable `FERRYX_RUNTIME_DIR` if set (`crates/ferryx-foundation/src/runtime_paths.rs:165`).
2. Default path: `/tmp/ferryx-<UID>` (with `/tmp/rorca-<UID>` legacy compatibility) where `<UID>` is the numeric ID of the calling process (`crates/ferryx-foundation/src/runtime_paths.rs:172,182-192`). In debug builds, the path has a `-dev` suffix.

Before binding sockets, the daemon enforces the following security checks:
* Runtime directory ownership must match the real UID of the calling process returned by `libc::getuid` (`crates/ferryx-foundation/src/runtime_paths.rs:563`), not the effective UID.
* Directory permissions must be strictly `0700` (`rwx------`). Mode validation masks access bits with `0777` (`crates/ferryx-foundation/src/runtime_paths.rs:597`). If permissions differ, the daemon attempts `chmod 0700` and exits with an error if the result does not match `0700`.
* The directory must not be a symbolic link (`crates/ferryx-foundation/src/runtime_paths.rs:499-504`).

### Asymmetric Socket Paths and Validation

The daemon creates two Unix domain sockets inside the runtime directory with different validation levels:

* **Canonical IPC Socket:** `/tmp/ferryx-<UID>/daemon.sock` (`crates/ferryx-foundation/src/runtime_paths.rs:222`). Handles client commands, terminal spawns, workspace updates, and remote configuration. It undergoes strict validation: stale socket removal after lock acquisition (`crates/ferryx-daemon/src/daemon/server/serve_loop.rs:1485`), safe ownership and non-symlink verification (`:1532`), and fatal exit if chmod `0600` fails (`:1534-1535`).
* **Agent State Socket:** `/tmp/ferryx-<UID>/agent-state.sock` (`crates/ferryx-foundation/src/runtime_paths.rs:403`). Acts as an ingest receiver for newline-delimited agent reports (`crates/ferryx-daemon/src/daemon/server/agent_ingress.rs:1381-1405`). It does not receive equivalent strict validation: `spawn_agent_state_listener` (`:1337-1370`) unconditionally removes any existing file, binds the socket, logs a warning on chmod failure without exiting, and returns nonfatally on bind failure. It is not an IPC subscription endpoint for clients.

### Multi-Instance Mutual Exclusion and Locks

To prevent concurrent daemon processes from clobbering state, Ferryx acquires file locks:

1. **Persistent Lock (Optional):** Located at `~/.ferryx/locks/daemon.lock` (or `$FERRYX_DATA_DIR/locks/daemon.lock` at `crates/ferryx-foundation/src/runtime_paths.rs:314`). If neither `FERRYX_DATA_DIR` nor `HOME` resolves, the persistent lock is skipped (`crates/ferryx-daemon/src/daemon/instance_lock.rs:315-326`).
2. **Runtime Lock:** Located at `/tmp/ferryx-<UID>/daemon.lock` (or `$FERRYX_RUNTIME_DIR/daemon.lock` at `crates/ferryx-foundation/src/runtime_paths.rs:231`).

Lock files are opened with mode `0600` (`crates/ferryx-daemon/src/daemon/runtime_fs.rs:50`) using `libc::O_NOFOLLOW` (`:51`) to prevent symlink attacks. The daemon locks them via `libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB)`. If `libc::flock` returns any nonzero code, startup fails immediately with:
`Another daemon instance is already holding the lock.`
This error message is emitted for any flock failure, including operating system errors.

Only after acquiring locks does the daemon clean up any stale canonical socket file from an earlier ungraceful shutdown (`crates/ferryx-daemon/src/daemon/server/serve_loop.rs:1485`) and bind the new listener.

### Readiness Notification via `FERRYX_DAEMON_READY`

When started with `--daemon`, the process initializes its runtime, binds `/tmp/ferryx-<UID>/daemon.sock`, and restores previous session routes (`crates/ferryx-daemon/src/daemon/server/serve_loop.rs:1485-1565`).

The daemon signals readiness over an internal oneshot channel (`crates/ferryx-daemon/src/daemon/server/serve_loop.rs:1717`).
Next, the CLI wrapper awaits that signal on an independent Tokio task and prints this exact token to standard output (`crates/ferryx-cli/src/cli.rs:7906`):

```text
FERRYX_DAEMON_READY
```

The CLI then calls `flush()` on standard output. Any flush error is ignored.

Readiness ordering and listener restoration:
The internal oneshot signal is sent before restoring the remote gateway (`crates/ferryx-daemon/src/daemon/server/serve_loop.rs:1716-1767`). Because the CLI emits the token on an independently scheduled task, stdout delivery does not guarantee wall-clock ordering before remote gateway restoration or client accept loops. The token confirms that the local UDS socket listener has bound.
Gateway restoration failure logs a warning (`crates/ferryx-daemon/src/daemon/server/remote_gateway.rs:391`, `crates/ferryx-daemon/src/daemon/server/serve_loop.rs:1765`) and continues running the client accept loop without terminating the daemon.

---

## 5. Running as a Systemd Service

Running Ferryx under `systemd --user` provides process supervision under your user account. Operational examples below illustrate this setup.

### Step 1: Create the User Service Unit

Create the directory `~/.config/systemd/user/` and save the unit file:

```bash
mkdir -p ~/.config/systemd/user
cat <<'EOF' > ~/.config/systemd/user/ferryx-daemon.service
[Unit]
Description=Ferryx Headless Terminal and Agent Daemon
Documentation=https://github.com/Indosaram/ferryx
After=network.target

[Service]
Type=exec
# Set /usr/bin/ferryx for .deb package installs, or /usr/local/bin/ferryx for source builds
ExecStart=/usr/local/bin/ferryx --daemon
Restart=on-failure
RestartSec=5s

# Standard stream handling
StandardOutput=journal
StandardError=journal

# Process limits
LimitNOFILE=65535
TimeoutStopSec=15s

[Install]
WantedBy=default.target
EOF
```

*Binary Location:* Set `ExecStart` according to your installation method. Official Debian packages place the binary in `/usr/bin/ferryx`. Source builds place it in `/usr/local/bin/ferryx`.

*Unit Type:* `Type=exec` considers startup complete once the process is executed. It does not wait for `FERRYX_DAEMON_READY`. If your systemd version is older than 240, use `Type=simple`.

*Environment:* The systemd user service environment does not automatically inherit interactive shell environment variables from `.bashrc` or `.zshrc` (such as customized `PATH`, SSH agent sockets, or Ferryx overrides). Define necessary environment variables directly in the unit file if required.

### Step 2: Enable User Session Lingering

Depending on system logind configuration, user manager processes may terminate when your last login session closes. To ensure the user service manager starts at boot and persists after logout, enable lingering:

```bash
loginctl enable-linger "$USER"
```

### Step 3: Start and Verify the Service

Reload the user daemon, enable the service, and inspect its status:

```bash
systemctl --user daemon-reload
systemctl --user enable --now ferryx-daemon.service
systemctl --user status ferryx-daemon.service
```

Check the journal to confirm the daemon signaled readiness:

```bash
journalctl --user -u ferryx-daemon.service -b --no-pager
```

You should see `FERRYX_DAEMON_READY` in the log stream.
Headless daemon execution installs one bounded file subscriber that admits every record at INFO or below, from every target (`crates/ferryx-foundation/src/logging.rs:186-226`, `crates/ferryx-cli/src/cli.rs:7772-7778`), capped at 1 MiB under `~/.ferryx/logs/daemon.log` or `$FERRYX_DATA_DIR/logs/daemon.log`. The daemon's own stdout and stderr are not durable (the desktop spawns it with a pipe it never drains, and a handover successor inherits that dead pipe), so this file is the daemon's whole log. Fatal startup errors appear on standard error (`src-tauri/src/main.rs:39`).

### Alternative: System-Wide Unit File

If your server mandates system-wide units under `/etc/systemd/system/`, specify user and group explicitly:

```ini
[Unit]
Description=Ferryx Headless Terminal and Agent Daemon
After=network.target

[Service]
Type=exec
User=your-username
Group=your-username
WorkingDirectory=/home/your-username
Environment="HOME=/home/your-username"
ExecStart=/usr/local/bin/ferryx --daemon
Restart=on-failure
RestartSec=5s
LimitNOFILE=65535
TimeoutStopSec=15s

StandardOutput=journal
StandardError=journal

[Install]
WantedBy=multi-user.target
```

Reload and start via `sudo systemctl daemon-reload && sudo systemctl enable --now ferryx-daemon.service`. Substitute your actual username and paths.

---

### Remote Helper Units and Host Memory Pressure

A remote host runs one transient helper unit per remote-root and host id
(`ferryx-helper-<host>-<digest>.service`, `src-tauri/src/ferryx_scope/ssh/process.rs`).
That unit owns every PTY the host serves, so **anything spawned inside it shares
one cgroup**: every build, test run and agent process started from a Ferryx
terminal on that host.

The helper is launched with `--slice=ferryx-helper.slice`, which sits next to
`app.slice` rather than inside it. This matters because distro and operator
configs commonly mark `app.slice` as the only pool `systemd-oomd` may kill:

```ini
# /usr/lib/systemd/user/app.slice.d/10-oomd.conf  (shipped by omarchy)
[Slice]
ManagedOOMMemoryPressure=kill
ManagedOOMSwap=kill
```

Without the dedicated slice the helper inherits that pool, and a single
memory-hungry build or `vitest` run makes oomd kill the whole unit — every
terminal session on the host dies at once, which looks like an SSH drop. Confirm
the helper escaped the pool:

```bash
systemctl --user show 'ferryx-helper-*.service' -p Slice
# Slice=ferryx-helper.slice
systemctl --user show ferryx-helper.slice -p ManagedOOMSwap -p ManagedOOMMemoryPressure
# both auto -> not a kill candidate
```

`ManagedOOMSwap`/`ManagedOOMMemoryPressure` of `auto` means *not monitored*;
only `kill` units are candidates. `ManagedOOMPreference=avoid` is not a
substitute here: it is only honoured for pressure-based kills, and swap-based
election ignores it.

Running heavy builds or test suites on a host is still a good way to make that
host's oomd kill *something*. Run them outside the helper cgroup by giving them
their own transient unit:

```bash
systemd-run --user --unit=build-$$ --collect --quiet \
  --slice=ferryx-helper.slice --working-directory="$PWD" -- \
  cargo test --lib
```

Even then, keep a memory ceiling so the host does not fall into global swap
exhaustion, where oomd's swap limit (`Swap Used Limit`, default 90%) elects
whichever cgroup it can see:

```bash
systemd-run --user --unit=build-$$ --collect --quiet \
  --slice=ferryx-helper.slice --property=MemoryHigh=8G --property=MemoryMax=12G \
  --working-directory="$PWD" -- cargo test --lib
```

---

## 6. Remote Gateway Configuration

The remote gateway allows the Ferryx desktop and mobile apps to connect to your headless server. There is no browser client.

### Network Modes

Ferryx supports four remote network modes (`RemoteNetworkMode` at `crates/ferryx-remote-core/src/state.rs:14-48`):

| Mode | Identifier in JSON | Description | Listen Address |
| --- | --- | --- | --- |
| **Off** | `"off"` | Remote gateway listener disabled (`crates/ferryx-remote-gateway/src/remote/server/gateway_listener.rs:432-434`). Does not affect outbound connections like SSH sessions or updater checks. | None |
| **Local Network** | `"localNetwork"` | Binds loopback plus the machine primary non-loopback IPv4 address (`crates/ferryx-remote-gateway/src/remote/state.rs:654-665`). If the primary address is public, it binds that public IP rather than an RFC1918 private address. | `127.0.0.1:43821` and `<Resolved-IP>:43821` |
| **Tailscale** | `"tailscale"` | Binds loopback plus an active address within the `100.64.0.0/10` CGNAT block (`crates/ferryx-remote-gateway/src/remote/state.rs:60-63,667-672`). | `127.0.0.1:43821` and `<Tailscale-IP>:43821` |
| **Relay** | `"relay"` | Opens an internal loopback listener and establishes an outbound reverse WebSocket tunnel to a relay coordinator (`crates/ferryx-remote-gateway/src/remote/server/gateway_listener.rs:438-470,636-672`). Opens no external inbound ports. | `127.0.0.1:43821` (outbound tunnel) |

Wildcard address scope: The production gateway listener binds loopback and resolved addresses, never `0.0.0.0` (`crates/ferryx-remote-gateway/src/remote/server/gateway_listener.rs:365-370,466-508`). Other subsystems may use wildcard sockets; the outbound route probe binds UDP `0.0.0.0:0` (`crates/ferryx-remote-gateway/src/remote/state.rs:326`), and the standalone `ferryx-relay` binary binds TCP `0.0.0.0` (`crates/ferryx-relay/src/bin/relay.rs:994-995`).

### Fixed Port Policy and Transport Protocol

The remote gateway port is fixed in the source code to `43821` (`crates/ferryx-daemon/src/daemon/server/remote_gateway.rs:24,331-341`, `REMOTE_GATEWAY_PORT`). While the configuration parser accepts a `"port"` key for wire compatibility, the daemon overwrites custom values with `43821`.

Direct connections to port 43821 on loopback or local networks use plain HTTP and WebSockets over standard TCP (`crates/ferryx-remote-gateway/src/remote/server/gateway_listener.rs:300`).
Ferryx does not terminate TLS on this internal listener (`:16,333`). For untrusted networks, place a TLS-terminating reverse proxy in front of the server.

### Configuring the Gateway on Headless Servers

The Ferryx command-line interface reports remote access with `remote status` and lists authorized devices with `remote pair list`, but does not offer a dedicated `remote enable` subcommand (`crates/ferryx-cli/src/cli.rs:2986-2998`).
Configure remote access separately and enroll the headless machine through the account flow.

To configure other modes on a headless host, write `~/.ferryx/remote/remote-config.json` before starting the daemon (or restart the daemon after editing):

```bash
mkdir -p ~/.ferryx/remote
chmod 0700 ~/.ferryx/remote
```

#### Example 1: Local Network Mode

Save as `~/.ferryx/remote/remote-config.json`:

```json
{
  "mode": "localNetwork",
  "port": 43821,
  "allowControl": true,
  "restartPolicy": "restoreListener"
}
```

The `"allowControl"` key is stored in configuration (`crates/ferryx-remote-core/src/state.rs:36`), but server request authorization evaluates individual `device.permission` (Control vs View) rather than this configuration flag (`crates/ferryx-remote-gateway/src/remote/server/terminal_socket.rs:369-528`).

#### Example 2: Tailscale Mode

Ensure your host has an assigned CGNAT address in `100.64.0.0/10` (`100.64.0.0` through `100.127.255.255`). Save as `~/.ferryx/remote/remote-config.json`:

```json
{
  "mode": "tailscale",
  "port": 43821,
  "allowControl": true,
  "restartPolicy": "restoreListener"
}
```

#### Example 3: Relay Mode

Relay mode connects outbound to a relay coordinator. The default public relay URL is `https://relay.ferryx.dev` (`crates/ferryx-remote-core/src/relay_url.rs:1`). Save as `~/.ferryx/remote/remote-config.json`:

```json
{
  "mode": "relay",
  "port": 43821,
  "allowControl": true,
  "restartPolicy": "restoreListener",
  "relayUrl": "https://relay.ferryx.dev"
}
```

Specify `"relayUrl"` in this configuration file for deterministic restoration across daemon restarts (`crates/ferryx-remote-gateway/src/remote/server/gateway_listener.rs:438-451`). `FERRYX_RELAY_URL` is forwarded by the Linux systemd supervisor allowlist (`crates/ferryx-daemon/src/daemon/supervisor_linux.rs:190`), not read by startup restoration.

Set permissions on the configuration file:

```bash
chmod 0600 ~/.ferryx/remote/remote-config.json
```

### Verifying Gateway Configuration

Use the CLI to inspect the gateway:

```bash
ferryx remote status
```

Output:
```text
status=ok port=43821 daemon=running mode=localNetwork relayConnected=false
```

For JSON format:

```bash
ferryx remote status --json
```

Output:
```json
{"status":"ok","port":43821,"daemon":"running","mode":"relay","relayConnected":true,"relayUrl":"https://relay.ferryx.dev","relayUrlSource":"default"}
```

Live status versus saved config:
`ferryx remote status` asks the running daemon over its local socket and reports the live mode, whether the relay tunnel is connected (`relayConnected`), and the relay URL in effect with its source (`config` for a saved URL, `default` for the built-in relay).
When no daemon answers it prints `status=daemonNotRunning` (`"status":"daemonNotRunning"`, `"daemon":"notRunning"`, `"relayConnected":null`) with the mode saved in `~/.ferryx/remote/remote-config.json`; nothing live is claimed. A daemon that owns the socket but does not answer (for example one still running an older protocol version after an upgrade) is reported as `status=daemonUnreachable` (`"daemon":"unreachable"`).
`ferryx-cli up` and `ferryx account enroll` turn relay mode on after enrolling when the saved mode is `off`; a `localNetwork` or `tailscale` mode chosen earlier is left unchanged.
To confirm that the remote gateway is actively listening, inspect open TCP sockets directly:
```bash
ss -tulpn | grep 43821
```
Or probe the loopback health endpoint:
```bash
curl -i http://127.0.0.1:43821/api/v1/health
```
Probing checks local TCP and loopback HTTP response, not relay tunnel connectivity or overall application health.

---

## 7. Pairing and Client Authentication

Ferryx uses a three-tier credential model:
1. **Machine Identity:** A persistent Ed25519 keypair identifying the host server (`crates/ferryx-foundation/src/remote_paths.rs:70-104`).
2. **Grant:** A single-use capability the account service or `ferryx-cli remote ssh-grant` issues for one client key.
3. **Device Bearer Token:** A long-lived 64-character token issued to paired clients (`crates/ferryx-remote-core/src/auth.rs:140-146,845-885`).

### Step 1: Machine Identity Creation

Machine identity generation is lazy (`crates/ferryx-foundation/src/remote_paths.rs:70-104`). The daemon generates an Ed25519 keypair when first handling a client pairing exchange (`crates/ferryx-remote-gateway/src/remote/server/device_pairing.rs:255`) or establishing signed Relay tunnels (`crates/ferryx-remote-gateway/src/remote/server/gateway_listener.rs:464-472`), not unconditionally on every daemon launch.
When created, it writes `~/.ferryx/remote/identity.json` with permissions `0600` (`crates/ferryx-foundation/src/remote_paths.rs:384-436`). Reading an existing file does not check or repair its permissions (`:70-80`). It stores:
* `machineId`: A UUID v4 string.
* `displayName`: Hostname resolved via `PATH` lookup (`crates/ferryx-foundation/src/remote_paths.rs:82-94`), falling back to `"Ferryx machine"`.
* `publicKey`: Standard base64-encoded 32-byte verifying key.
* `privateKey`: Standard base64-encoded 32-byte signing seed.

### Step 2: Enrolling the headless machine

Run `ferryx-cli account login --email you@example.com --origin https://your-account-service.example`
on the headless host, then open the authorization link sent to that address. The command waits
for approval and enrolls the existing daemon identity. If `FERRYX_ACCOUNT_ORIGIN` is set, omit
`--origin`. See [account service](account-service.md)
for the alternate one-time enrollment-code path. A machine you reach over SSH needs no account: add it
in the desktop app with Add machine > SSH.

### Step 3: Clients

A desktop signed in to the same account adds the machine by itself and redeems its grant inside the
end-to-end encrypted attach tunnel. The Ferryx mobile app signs in
with the same account, but currently only on the default relay (`https://relay.ferryx.dev`), so it cannot
reach a machine enrolled with your own account service yet.

### Listing Paired Devices

To inspect authorized devices:

```bash
ferryx pair list
```

Output:
```text
7c8e...-uuid	Alice Laptop	Control
```

### Revocation Scope

The CLI does not have a device revocation command. Revoking a paired device requires the desktop GUI settings (`ui/src/components/settings/RemoteAccessSection.tsx:252-263`) or calling the HTTP revocation API (`POST /api/v1/devices/{id}/revoke` at `crates/ferryx-remote-gateway/src/remote/server/device_pairing.rs:356-384`). The web remote interface does not offer a device revocation control.

### Device Token Lifetime and Invalidation

Device bearer tokens do not have a fixed expiration date while actively used. Tokens are invalidated in four ways (`crates/ferryx-remote-core/src/auth.rs:789-895,920-1015,1315-1346`):
1. **Explicit Revocation:** Through the desktop UI or HTTP revocation API.
2. **Idle Expiration:** Devices inactive for longer than 30 days (`DEVICE_IDLE_EXPIRY_SECS = 2,592,000` seconds at `:928,990`) are pruned. Validation updates `lastSeenAt`, with writes throttled at `:1006-1012`.
3. **Re-pairing Same Installation:** If a device with an existing `installationId` pairs again, prior tokens for that device are deleted (`:863-865`).
4. **Auth State Deletion While Stopped:** Removing `~/.ferryx/remote/remote-auth.json` before the next daemon start prevents those persisted credentials from being loaded. Deleting it while the daemon is running is not revocation: a missing file leaves the in-memory state intact, and a later save can recreate it (`crates/ferryx-remote-core/src/auth.rs:1499-1536`). Use the revocation API for a running daemon.

### Control versus View Boundaries

Device permissions determine terminal and workspace capabilities:
* Devices with `Control` permission can send keyboard input and interrupts (`crates/ferryx-remote-gateway/src/remote/server/terminal_socket.rs:369-528`, `crates/ferryx-remote-gateway/src/remote/server/grid_socket.rs:481-664`), create and delete worktrees (`crates/ferryx-remote-gateway/src/remote/server/workspace_selection.rs:188-193,234-239`), and switch active workspaces (`:14-19`).
* Terminal resize requests also require Control permission (`crates/ferryx-remote-gateway/src/remote/server/terminal_socket.rs:509-521`, `crates/ferryx-remote-gateway/src/remote/server/grid_socket.rs:637-656`).
* Interrupt actions send the byte `0x03` (VINTR) to the PTY line discipline (`crates/ferryx-terminal/src/session.rs:2187-2189,2273`). This relies on terminal line discipline handling rather than direct SIGINT delivery to every running child process.

---

## 8. Firewall and Port Configuration

Firewall rules below are external operational examples. The Ferryx daemon binds to resolved IP addresses and does not configure firewall chains or interfaces directly.

### Inbound Firewall Rules

* **Local Network Mode (`localNetwork`):**
  Open TCP port `43821` on your local network:
  ```bash
  # UFW (Ubuntu/Debian)
  sudo ufw allow from 192.168.1.0/24 to any port 43821 proto tcp comment 'Ferryx Local Gateway'

  # firewalld (RHEL/Fedora)
  sudo firewall-cmd --zone=home --add-port=43821/tcp --permanent
  sudo firewall-cmd --reload

  # nftables
  nft add rule inet filter input ip saddr 192.168.1.0/24 tcp dport 43821 accept
  ```

* **Tailscale Mode (`tailscale`):**
  Restrict ingress to the Tailscale interface:
  ```bash
  sudo ufw allow in on tailscale0 to any port 43821 proto tcp comment 'Ferryx Tailscale Gateway'
  ```

* **Relay Mode (`relay`):**
  Relay mode binds an internal loopback listener on `127.0.0.1:43821` (`crates/ferryx-remote-gateway/src/remote/server/gateway_listener.rs:466-477`) and initiates an outbound WebSocket connection to the relay server. No external inbound ports are opened. Ensure outbound connections to the relay URL are permitted. The default public relay uses TCP port 443 (`https://relay.ferryx.dev`), but custom relay URLs can use HTTP, WS, or nonstandard ports (`crates/ferryx-remote-relay-client/src/lib.rs:1761-1815`).

---

## 9. Log Locations and Storage Categories

### Standard Stream and Journald Logs

When managed by systemd, stdout and stderr are captured in journald:

```bash
# Follow live daemon logs
journalctl --user -u ferryx-daemon.service -f

# View logs from current boot
journalctl --user -u ferryx-daemon.service -b
```

The headless daemon entry point installs one bounded file subscriber that admits every record at INFO or below, from every target (`crates/ferryx-foundation/src/logging.rs:186-226`, `crates/ferryx-cli/src/cli.rs:7772-7778`), recording to a private, bounded log file (`daemon.log`, max 1 MiB, mode 0600) rather than stdout. Journald captures the readiness token `FERRYX_DAEMON_READY` on stdout (`:7906`) and fatal startup errors on stderr (`src-tauri/src/main.rs:39`).

### Storage Categories on Disk

Ferryx stores data across several categories:

* **Remote Gateway State (`~/.ferryx/remote/` or `$FERRYX_DATA_DIR/remote/`):**
  * `remote-config.json`: Persisted desired network mode, port, and control flags (`crates/ferryx-remote-core/src/state.rs:117-128`, `crates/ferryx-remote-gateway/src/remote/state.rs:2324-2329`).
  * `remote-auth.json`: Paired devices, active tokens, and unredeemed grants (`crates/ferryx-remote-core/src/auth.rs:1499-1536`).
  * `identity.json`: Machine Ed25519 identity keypair and display name (`crates/ferryx-foundation/src/remote_paths.rs:70-104`).
* **Persistent Locks (`~/.ferryx/locks/` or `$FERRYX_DATA_DIR/locks/`):**
  * `daemon.lock`: Inter-process coordination lock (`crates/ferryx-foundation/src/runtime_paths.rs:313-342`).
* **Session Checkpoints:**
  * Session layout state: `$XDG_DATA_HOME/rorca/session_state.json` or `$HOME/.local/share/rorca/session_state.json` (`crates/ferryx-foundation/src/runtime_paths.rs:344-401`). Fallback is `$HOME/.rorca/rorca/session_state.json`.
  * Remote session descriptors: durable `remote_sessions.json` in the data/session directory (`crates/ferryx-daemon/src/daemon/server/construction.rs:163-173,217`).
* **SSH Host Registry:**
  * Linux default: `$XDG_DATA_HOME/com.ferryx.app/ssh_hosts.json` or `$HOME/.local/share/com.ferryx.app/ssh_hosts.json` (`crates/ferryx-foundation/src/runtime_paths.rs:469-481`). Only relocated to `<FERRYX_DATA_DIR>/ssh_hosts.json` when `FERRYX_DATA_DIR` is explicitly set.
* **Worktree Caches:**
  * `.ferryx-worktrees/` (legacy `.orca-worktrees/`) inside git repositories (`crates/ferryx-foundation/src/worktree_naming.rs:16,56`).
* **Client App Storage:**
  * The Ferryx desktop and mobile apps keep UI preferences in their webview's `localStorage`, and the mobile app also keeps its host access tokens there (`getRemoteAuthToken` in `ui/src/lib/remoteClient.ts`). This data stays on the client device and is not affected by server directory deletion.

### Storage Deletion Scope

To reset server state, stop the daemon first to prevent it from rewriting files.
Deleting `~/.ferryx/`, `$HOME/.local/share/rorca/` (or `$XDG_DATA_HOME/rorca/`), and `$HOME/.local/share/com.ferryx.app/` (or `$XDG_DATA_HOME/com.ferryx.app/`) removes configurations, keys, checkpoints, and SSH host records.
Also remove `/tmp/rorca-<UID>/` to clear runtime session descriptors and sockets.
Deleting server directories does not clear the app storage on client devices.

### Environment Variable Overrides

Set environment variables in your systemd unit or shell profile:

* `FERRYX_RUNTIME_DIR`: Relocates `/tmp/ferryx-<UID>` (`crates/ferryx-foundation/src/runtime_paths.rs:165`).
* `FERRYX_DATA_DIR`: Relocates `~/.ferryx/` (`crates/ferryx-foundation/src/runtime_paths.rs:314`) and SSH host registry (`:470`). Does not relocate session checkpoints.
* `FERRYX_SESSION_DIR`: Relocates session checkpoint storage (`crates/ferryx-foundation/src/runtime_paths.rs:12-16,345`, `crates/ferryx-daemon/src/daemon/server/construction.rs:167,217`).
* `FERRYX_RELAY_URL`: Forwarded by the Linux systemd supervisor allowlist (`crates/ferryx-daemon/src/daemon/supervisor_linux.rs:190`). Headless servers should configure `"relayUrl"` in `remote-config.json` (`crates/ferryx-remote-gateway/src/remote/server/gateway_listener.rs:438-451`) or via IPC (`src-tauri/src/ipc/remote.rs:335,353-354`) for deterministic startup restoration.
* `FERRYX_MACHINE_TOKEN`: Supplies a pre-shared token for relay tunnels instead of machine identity signatures (`crates/ferryx-remote-gateway/src/remote/server/gateway_listener.rs:178-186,461-472,639-654`).

---

## 10. Troubleshooting

### Problem 1: "Another daemon instance is already holding the lock"

**Symptom:** Daemon exits during startup with:
```text
Ferryx daemon error: Another daemon instance is already holding the lock.
```

**Cause:** A running process holds the flock on `/tmp/ferryx-<UID>/daemon.lock` or `~/.ferryx/locks/daemon.lock` (`crates/ferryx-daemon/src/daemon/instance_lock.rs:45-57`). File locks are held by open file descriptors in the kernel; terminated processes cannot hold flocks. Any nonzero return code from `libc::flock` emits this error message.

**Resolution:**
1. Check if a ferryx process is running:
   ```bash
   pgrep -a ferryx
   ```
2. Identify which process holds the file lock:
   ```bash
   lsof /tmp/rorca-"$(id -u)"/daemon.lock
   lsof ~/.ferryx/locks/daemon.lock
   ```
3. If an earlier process crashed, its flock was released automatically by the operating system. The daemon cleans up stale sockets once it acquires the lock. Never remove lock files manually while a process is running.

### Problem 2: "Daemon runtime directory has mode ..., expected 700"

**Symptom:** Startup fails with:
```text
Daemon runtime directory /tmp/rorca-1000 has mode ..., expected 700
```
or:
```text
Path /tmp/rorca-1000 is a symlink, which is prohibited for daemon runtime
```

**Cause:** Ferryx validates that `/tmp/ferryx-<UID>` is a real directory owned by your process real UID (`crates/ferryx-foundation/src/runtime_paths.rs:563`). If mode access bits differ from `0700`, the daemon automatically attempts `chmod 0700` (`:586-602`). The error is raised only if the chmod call fails or if permissions still differ.

**Resolution:**
Fix directory ownership and permissions:
```bash
sudo chown "$(id -u):$(id -g)" /tmp/rorca-"$(id -u)"
chmod 0700 /tmp/rorca-"$(id -u)"
```
If `/tmp/rorca-<UID>` is a symlink, remove it:
```bash
rm /tmp/rorca-"$(id -u)"
mkdir -m 0700 /tmp/rorca-"$(id -u)"
```

### Problem 3: Remote Gateway Fails to Bind on Local Network or Tailscale

**Symptom:** Startup completes without listening on port 43821.

**Cause:** The interface resolver could not discover an active non-loopback IP address matching the requested mode (`crates/ferryx-remote-gateway/src/remote/state.rs:654-672`):
* In `localNetwork` mode, the resolver tests a route probe to `8.8.8.8:80` and falls back to inspecting network interfaces via `getifaddrs`. Lack of a default route does not force failure if an active interface has an IPv4 address.
* In `tailscale` mode, the resolver scans for an address within the `100.64.0.0/10` CGNAT block (`100.64.0.0` through `100.127.255.255`). CGNAT detection does not prove that the Tailscale daemon is running or authenticated.

The daemon continues running its local UDS client accept loop (`src-tauri/src/daemon/server.rs`). Remote gateway restoration failure does not terminate the daemon process. Check `~/.ferryx/logs/daemon.log` for gateway restoration warnings.

**Resolution:**
1. In LAN mode, verify that your host has an active non-loopback IPv4 address:
   ```bash
   ip -4 addr show
   ```
2. In Tailscale mode, verify Tailscale status and interface address:
   ```bash
   tailscale status
   ip -4 addr show tailscale0
   ```
3. A failed gateway restore does not prevent local daemon operation. For a future start without remote access, set `"mode": "off"` in `~/.ferryx/remote/remote-config.json`. Avoid restarting a live daemon solely to clear this condition.

### Problem 4: A Saved Machine Asks to Be Added Again

**Symptom:** The client shows that the machine was added with a method Ferryx no longer supports (`REPAIR_REQUIRED`).

**Cause:** The machine was saved by an old PIN pairing, which stored no end-to-end key for it.

**Resolution:** Run `ferryx-cli account login` on the host and sign the client in to the same account, or add the host over SSH. Then remove the old entry with Forget credentials.

### Problem 5: Missing `FERRYX_DAEMON_READY` in Automated Scripts

**Symptom:** Startup wrappers or test harnesses hang waiting for `FERRYX_DAEMON_READY`.

**Cause:** The CLI emits `FERRYX_DAEMON_READY` to stdout only when `handover_from` is `None` and the internal oneshot signal is received from the server task (`crates/ferryx-cli/src/cli.rs:7755-7758,7903-7910`). The signal is sent after the local UDS listener binds, routes are adopted, and remote session descriptors are restored (`crates/ferryx-daemon/src/daemon/server/serve_loop.rs:1717`). Errors prior to listener binding or during route restoration prevent token emission. Fatal errors are printed to standard error (`src-tauri/src/main.rs:39`). Stdout printing runs on a separately scheduled task, so the token confirms a bound local listener rather than completed remote gateway restoration.

**Resolution:**
Monitor both stdout and stderr in your script. Capture stderr to identify initialization errors if the ready token does not arrive. A 10-second wait is an operator timeout choice, not an implementation guarantee.

### Problem 6: `version `GLIBC_2.xx' not found` or `libpipewire-0.3.so.0: cannot open shared object file`

**Symptom:** The freshly installed `ferryx-cli` exits immediately, before printing anything, with
`error while loading shared libraries: libfoo.so: version `GLIBC_2.39' not found` or
`libpipewire-0.3.so.0: cannot open shared object file: No such file or directory`.

**Cause:** The dynamic loader resolves the executable's `NEEDED` entries before `main` runs. A build
made natively on a newer distribution pins the release host's libc (Ubuntu 24.04's glibc 2.39,
which is why 2026.11 artifacts failed on RHEL 8/9, Debian 12 and Ubuntu 22.04), and
`libpipewire-0.3.so.0` is not installed on a minimal headless server. Both are build-time
problems, so releases are gated: `ferryx-cli` and every bundled `.so` are cross-compiled for
glibc 2.28 and the build fails loudly if any undefined symbol above that floor (`GLIBC_2.29` and
newer, or `GLIBC_PRIVATE`) or a missing PipeWire copy would ship.

**Resolution:**
1. Confirm the artifact is the bundle, not an older standalone binary:
   ```bash
   tar -tzf ferryx-cli-linux-amd64.tar.gz | head
   ```
   It must contain `ffmpeg/libpipewire-0.3.so.0` and `build-receipt.txt` with `GLIBC_FLOOR=2.28`.
2. Reinstall with the one-line installer, which stages `<install dir>/ffmpeg` beside the binary.
3. Verify the floor the artifact was built against:
   ```bash
   objdump -T "$(command -v ferryx-cli)" | grep '\*UND\*' | grep -o 'GLIBC_[0-9.]*' | sort -V | tail -1
   ```
   A result above your host's `ldd --version` is a release bug, not a host problem; report it
   rather than installing a newer glibc.
4. `ferryx-cli` needs `libpipewire-0.3.so.0` at load time even when audio capture is unused. The
   bundled copy removes that requirement; installing `pipewire-libs` (or the distribution's
   equivalent) is only necessary when running a binary without the bundle.
