# Ferryx Local Release Runbook

This is the canonical operator procedure for Ferryx releases. Release artifacts are built,
signed, assembled, and published from operator-controlled machines; GitHub Actions is not a
release producer. Ordinary pull-request checks remain enabled; the site deploys separately
to Cloudflare Workers (see [site migration](../SITE_DOMAIN_MIGRATION.md)).

> **Coordinator status (2026-09-08):** Hardened and fully validated.
> Real multi-host builds (`macbook`, `omaki`, `maho-win`), coordinator-only updater signing,
> read-only `xcrun notarytool` preflight, universal binary and codesign verification, double-approval
> publish gates, and immutable digest bindings are fully implemented and verified across 180+ automated tests.

## Release topology and invariants

| Host | Role | Required output |
| --- | --- | --- |
| `macbook` | Local coordinator, universal macOS builder, signing/notarization host, assembler, verifier, publisher | signed/notarized arm64 updater archive, universal DMG, and universal CLI |
| `omaki` | SSH Linux x86_64 builder | raw AppImage updater payload, DEB, and x86_64 CLI (signed by coordinator where applicable) |
| `maho-win` | SSH Windows x64 builder | unsigned Store-ingestion MSIX; NSIS updater installer (-setup.exe, signed by coordinator) when migration is selected |

Every host builds the same 40-character source commit recorded in `plan.json`. Ghostty is a
separate local Git repository named by `ghosttyRepository`; its `HEAD` must equal the
`EXPECTED_GHOSTTY_SHA` committed in `src-tauri/native_terminal/build_ghostty.rs` at that source
commit. Do not rely on whatever checkout happens to be present on a builder.

Each host has a dedicated release root outside the working repository. The coordinator creates
`<root>/<runId>` and refuses an existing workspace. `minFreeBytes` is an operator-configured
budget checked by preflight, **not a measured or proven minimum**. The example currently uses
30 GiB for `macbook` and 20 GiB each for `omaki` and `maho-win`; tune only from measured isolated
builds, never by describing a smaller value as safe.

The required plan identity is:

```text
tag:          vYYYY.MMDD.N
app/updater:  YYYY.(MM * 100 + DD).N
MSIX:         YYYY.(MM * 100 + DD).N.0
```

For example, `v2026.1024.1` maps to app version `2026.1024.1` and MSIX version
`2026.1024.1.0`, and `v2026.0908.1` maps to `2026.908.1`. `prepare` validates the calendar date
and records all three values. All host receipts must repeat the plan's `runId`, source SHA, and
app version.

### Tag scheme

Every new release tag is `vYYYY.MMDD.N`: a four-digit year (2026 or later), the zero-padded month
and day of a real calendar date, and a revision `N` of 1..65535 without leading zeros, counting
releases of that day. `scripts/release-tag-policy.mjs` enforces it, and `release-local.mjs prepare`
refuses any other tag before it reads the config, touches git, or builds. Check a tag by hand with:

```bash
bun scripts/release-tag-policy.mjs "$TAG"   # exit 0 = conforming, 1 = rejected
```

Tags made before this policy (`0.1.0`, `v0.1.0`, and the `vYYYY.MM.DD.N` series such as
`v2026.08.26.1`-`.11`) are published and stay in place: never delete, move, or re-point them.
They are listed as legacy in `CHANGELOG.md`, and the version tools still parse the
`vYYYY.MM.DD.N` form so plans and receipts of those releases keep validating. The app versions
both forms produce are the same, so the change does not reorder updates.

### Relay CLI download staging

The relay serves only the directory explicitly selected by `FERRYX_DOWNLOADS_DIR`.
After assembling a release, stage its CLI artifacts together with their checksums and version:

```sh
sh scripts/stage-relay-downloads.sh "$RUN/publish" 2026.1112.3 /srv/ferryx/downloads-2026.1112.3
```

The destination must not exist. The script copies CLI artifacts, hashes the copied bytes into
`SHA256SUMS`, and writes `VERSION`. Only after it succeeds, configure `FERRYX_DOWNLOADS_DIR` to
that directory and restart the relay. Do not copy binaries into a live staging directory.
`GET /download/version` reports the relay build `version` and staged CLI `staged` version
(or null). `/download/{artifact}?version=2026.1112.3` serves staging only for that version,
otherwise redirecting to the corresponding `v2026.1112.3` GitHub release. Installers accept
`FERRYX_VERSION=2026.1112.3` and fetch checksums through the same origin as each binary candidate.

### Update channels

The in-app updater has two channels, chosen in Settings > General > Software Update > "Update
channel". Stable is the default.

| Channel | Manifest (asset of the latest GitHub release) |
| --- | --- |
| Stable | `latest.json` (the `plugins.updater.endpoints` entry in `src-tauri/tauri.conf.json`) |
| Beta | `latest-beta.json`, then `latest.json` when no beta manifest is published |

Endpoints are fixed in `src-tauri/src/ipc/updater.rs` (`STABLE_UPDATE_ENDPOINT`,
`BETA_UPDATE_ENDPOINT`); the UI sends only the channel name. To ship a beta, assemble the release
as usual, copy its signed `latest.json` to `latest-beta.json` in `$RUN/publish` before publishing,
and keep the stable `latest.json` pointing at the last stable build. Both manifests are signed with
the same updater key, so a beta never bypasses signature verification.

## One-time host configuration

Copy `scripts/release-hosts.example.json` to a private, non-repository JSON file and adapt only
the permitted fields. It must contain `repository`, the standalone `ghosttyRepository`,
`repo: "Indosaram/ferryx"`, and exactly these hosts:

```json
{
  "schemaVersion": 1,
  "repository": "/absolute/path/to/ferryx",
  "ghosttyRepository": "/absolute/separate/path/to/ghostty",
  "repo": "Indosaram/ferryx",
  "hosts": {
    "macbook": {
      "ssh": null,
      "platform": "darwin",
      "root": "/absolute/dedicated/ferryx-release-builds",
      "minFreeBytes": 32212254720,
      "notaryProfile": "profile-name",
      "signingIdentity": "Developer ID Application identity"
    },
    "omaki": {
      "ssh": "user@host",
      "platform": "linux",
      "root": "/absolute/dedicated/ferryx-releases",
      "minFreeBytes": 21474836480
    },
    "maho-win": {
      "ssh": "ssh-alias",
      "platform": "win32",
      "root": "C:/absolute/dedicated/ferryx-releases",
      "minFreeBytes": 21474836480
    }
  }
}
```

Windows paths in this JSON use forward slashes. Optional `path`, `expectedTools`, and
`buildTimeoutMinutes` (positive integer minutes of compile budget for the host build step; defaults
to `180`, i.e. 3 hours, and the step's timeout adds twice `FERRYX_RELEASE_FOREIGN_BUILD_WAIT_MINUTES`
for the cargo-target lock and foreign-build waits described below, so waiting never eats compile
time; script staging and bundle/artifact transfers keep short timeouts) fields are
supported. Non-release host entries in `hosts` (such as a SaladCloud `salad` entry) are ignored
with a stderr warning rather than aborting `prepare`. Never put credentials, tokens, passwords,
private keys, or credential-file paths in the config, plan, receipts, command arguments, or logs;
the config parser rejects credential-like fields and values.

### Linux host over the Ferryx relay

A Linux build host that has no SSH but is paired with this Mac's Ferryx daemon can be used by
adding `"transport": "relay"` to the `omaki` entry (the only host that accepts `transport`;
the default is `"ssh"`). `ssh` then names the paired host's `displayLabel` or `machineId` as
shown by `ferryx-cli remote hosts --json`:

```json
"omaki": {
  "ssh": "bb0cbcf0d1d3",
  "transport": "relay",
  "platform": "linux",
  "root": "/home/user/ferryx-releases",
  "minFreeBytes": 21474836480,
  "path": "/opt/cargo/bin:/opt/bun/bin:/opt/zig-x86_64-linux-0.17.0"
}
```

`scripts/lib/release-relay.mjs` talks to the local daemon socket (`/tmp/ferryx-$UID/daemon.sock`
or `$FERRYX_RUNTIME_DIR`) and uses only the paired file and terminal operations, so hosts that do
not advertise `execV1` work too. Each probe or build script is uploaded into a private `0700`
directory under the host's `/tmp`, started in a terminal session, and its exit status, stdout and
stderr are read back; the session, the directory and any `/tmp` project registration it made are
removed afterwards. The run starts in its own process group (`setsid`, or `perl` `setpgrp` on
macOS, which has no `setsid`), so a timeout sends SIGTERM to the script and every compiler it
started; a release run interrupted by SIGINT, SIGTERM or SIGHUP does the same before it removes
the run directory. Hosts that advertise `execV1` still take this path, because `execV1` on hosts
already deployed does not stop a remote command's whole process group when its client goes away.
A host that answers `closeSession` with `OPERATION_OUTCOME_UNKNOWN` is sent `exit` in that
shell instead; any other refusal is not. `unregisterProject` is retried while it reports
`PROJECT_BUSY` or `STALE_REVISION`, and all of the cleanup, retries included, stops after 30 s.
Cleanup that still fails, including a run directory the host kept, is a `Warning:` on stderr: it
never discards the result of a script that ran, and a failing script still fails. Bundles and artifacts move in
32 KiB write / 256 KiB read chunks over 6 parallel connections (the host admits 8 file mutations
at once; 32 hit `CAPACITY_EXCEEDED`), each request retried up to 30 times while the host answers
`CAPACITY_EXCEEDED` or `RATE_LIMITED`, and are checked by size and sha256 against `sha256sum` on
the host. Expect roughly 1-2 MiB/s up and 3 MiB/s down. A host that is offline or not paired fails
preflight by name.

### macOS compile on a remote Darwin build host

The macOS compile can run on another arm64 Mac so nothing is compiled on the release Mac. Add
`buildSsh` (an SSH destination) and `buildRoot` (an absolute path on that host) to the
`macbook` entry, which keeps `"ssh": null`; with `buildSsh` set, `path` names PATH entries on the
build host:

```json
"macbook": {
  "ssh": null,
  "platform": "darwin",
  "root": "/Volumes/T9-Mac/ferryx-release-builds",
  "minFreeBytes": 32212254720,
  "notaryProfile": "FerryxNotary",
  "signingIdentity": "Developer ID Application: Indo Yoon (5DUM8WPB4C)",
  "buildSsh": "i552267@100.65.239.35",
  "buildRoot": "/Users/I552267/ferryx-releases",
  "path": "/Users/I552267/.local/zig-0.17.0:/Users/I552267/.cargo/bin:/Users/I552267/.local/bin:/opt/homebrew/bin"
}
```

`build --host macbook` then uploads the source and ghostty bundles to `<buildRoot>/<runId>`,
checks out the plan's commit and ghostty pin there, and runs `scripts/release-macos-prebuilt.sh`
(unsigned: it unsets every signing variable) with `CARGO_TARGET_DIR=<buildRoot>/cargo-target`.
The output comes back as one archive, checked against the sha256 the build host printed, and is
imported exactly like `FERRYX_MACOS_PREBUILT`: keeper install, dSYM gate, Developer ID signing,
notarization, stapling, DMG and updater archive all run on this Mac, and the identity, notary
profile and updater key never reach the build host. The remote workspace is removed afterwards;
the shared cargo target and FFmpeg cache stay for the next release. Preflight checks the build host
over SSH (arm64 Darwin, free space under `buildRoot` against `minFreeBytes`, bun, zig, rustc and
cargo on `path`, and the WebRTC build's tools and downloads, see "Preflight all three hosts") and on this Mac only bun and the signing setup. `FERRYX_MACOS_PREBUILT`, when
set, still wins. Without `buildSsh` the macbook stage compiles locally as before.

With `FERRYX_MACOS_BUILD_RELAY=<paired host>` (the `displayLabel` or `machineId` of a build host
paired with this Mac's daemon, e.g. `maho-mac`) the same compile, upload and download go over
`scripts/lib/release-relay.mjs` instead of ssh/scp, still under `buildRoot` with
`CARGO_TARGET_DIR=<buildRoot>/cargo-target`; `buildSsh` must still be set because the config
parser only accepts `buildRoot` with it, and preflight still probes the build host over SSH, so
the build host must also be reachable over SSH: the relay path does not serve a host reachable
only through the relay.

On maho-mac `scripts/lib/cargo-host-lock.pl` is installed as `~/.cargo/bin/cargo`: one Ferryx build
runs there at a time, whether it came from a release, `scripts/build-remote.sh`, ssh or
`ferryx-cli exec`. The macOS release script holds that lock from before its first compile until it
exits. It waits `FERRYX_RELEASE_FOREIGN_BUILD_WAIT_MINUTES` for another Ferryx build and then
fails; it does not compile alongside it. `ferryx-build-lock status` on the host names the owner.

Every generated remote build script (Linux, Windows, and the macOS build-host script) first takes
the host's cargo-target lock (`<root>/cargo-target.lock`, or `<buildRoot>/cargo-target.lock` for
the macOS build host) and holds it until the script exits, so two releases never share one target
between their first compile and their last copy-out. On Linux and macOS the lock is a directory
holding the owner's pid, released by the script's exit trap and reclaimed from an owner that is
gone; on Windows it is an exclusively opened file the OS releases when the script exits.
`scripts/release-macos-prebuilt.sh` uses the lock its calling script holds, and takes it itself
when run on its own. A release that finds the lock held waits up to
`FERRYX_RELEASE_FOREIGN_BUILD_WAIT_MINUTES` (default 60; `0` fails at once) and then fails.

Holding the lock, the script then waits while `cargo` or `rustc` processes of another session
compile on that host, so a release does not share cores with someone else's build or test.
Processes in the script's own process group are not counted, and a `cargo`/`rustc` counts only
while it or a process under it (build script, C compiler, linker) is runnable and its CPU time
advanced by at least 5% of a 5-second sample, i.e. 0.25 s. CPU time is read at a resolution that
keeps that floor: on Linux from `/proc/<pid>/stat` (state and utime+stime in clock ticks, since
`ps time` there counts whole seconds), on macOS from `ps` state and `time` (hundredths of a
second), on Windows from Win32_Process CPU time (100 ns units). A stopped or zombie process, an idle `cargo run`, or a suspended pane's build
does not hold the release. It logs what it waits for every 5 minutes on
stderr and, after the same `FERRYX_RELEASE_FOREIGN_BUILD_WAIT_MINUTES` (`0` turns this wait off),
compiles anyway with a warning. The release scripts never set or clear `RUSTC_WRAPPER`: the host's
sccache wrapper stays in effect. A release removes only its run's workspace, never the per-host
`cargo-target`; `release-macos-prebuilt.sh` prunes `deps/` and `build/` entries older than two
days from it when less than 25 GiB is free.

On Windows the per-host cargo target is not under the root. The `voice-processing` feature
compiles bundled WebRTC and abseil sources about 220 characters below the target directory, and
MSVC's `cl.exe` cannot open a path past `MAX_PATH`, so the Windows build uses
`%SystemDrive%\fxt\<hash>`, where `<hash>` is the first 8 hex digits of the SHA-256 of the host's
`root`. It is kept across releases like the other hosts' `cargo-target`. A Windows build without
a `root` uses a per-workspace `%SystemDrive%\fxt\<hash>` and removes it when it ends, after the
signing secret and signing variables are cleared. Windows preflight checks the free space of the
system drive, as well as the root's drive, against `minFreeBytes`. Releases no longer read the
`<root>\cargo-target` that earlier releases filled (tens of GB): remove it once by hand on each
Windows build host, while no release runs there, with
`Remove-Item -LiteralPath <root>\cargo-target -Recurse -Force`.

Preserve continuity with the updater public key already committed at
`src-tauri/tauri.conf.json` and with the established macOS Developer ID identity. Moving releases
off CI is not a reason to rotate either identity. Key rotation is a separate migration project.

Signing material is supplied only through the process environment or existing OS keychain
profiles. Relevant variable names are `TAURI_SIGNING_PRIVATE_KEY`,
`TAURI_SIGNING_PRIVATE_KEY_PATH`, and `TAURI_SIGNING_PRIVATE_KEY_PASSWORD`; never print or paste
their values. The signer syntax is positional:

```text
cargo tauri signer sign <FILE>
```

`-f` means `--private-key-path`; it is not the file being signed. Tauri help displays signing
environment defaults, so inspect it only with the secret variables removed:

```bash
env -u TAURI_SIGNING_PRIVATE_KEY \
  -u TAURI_SIGNING_PRIVATE_KEY_PATH \
  -u TAURI_SIGNING_PRIVATE_KEY_PASSWORD \
  cargo tauri signer sign --help
```

## Per-release procedure

The version goes to `main` before anything ships, including builds installed only on this Mac:

```bash
bun scripts/sync-version.mjs --tag vYYYY.MMDD.N   # Cargo.toml, tauri.conf.json, Cargo.lock
git commit -am "chore(release): bump the app version to YYYY.MMDD.N" && git push origin HEAD:main
```

`build-notarized-local.mjs` (with and without `--finalize-only`) and `release-local.mjs publish`
refuse a version newer than the one on `origin/main`.

Run all coordinator commands from the configured Ferryx repository on `macbook`. Choose paths
that are new and dedicated to this release:

```bash
export RELEASE_CONFIG="$HOME/.config/ferryx/release-hosts.json"
export TAG="v2026.1024.1"
export COMMIT="<reviewed-sha-or-ref>"
export RUN="$HOME/ferryx-release-runs/$TAG"
```

Do not export secret values into shell tracing, command transcripts, or shared terminal logs.

### 0. Move the pinned mhc to the latest release

Every desktop build runs the supervisor runtime mhc at the version pinned in
`src-tauri/resources/mhc/pin.json`: Windows packages bundle it, and macOS and Linux installs
download that release at hub setup. `prepare` refuses a commit whose pin is behind the latest
[Indosaram/mhc](https://github.com/Indosaram/mhc) release, so bump the pin before choosing
`$COMMIT`:

```bash
bun scripts/bump-mhc.mjs --check   # exit 0 = pin is the latest release
bun scripts/bump-mhc.mjs           # verify the latest release with the pinned minisign key, re-pin
git add src-tauri/resources/mhc/pin.json && git commit -m "chore(mhc): pin <tag>"
```

The bump verifies every asset's signature against the pinned public key (a release signed with
another key fails; rotating the key is a separate, reviewed edit of `pin.json`) and records the
new sha256 values. Triples the new release no longer publishes are dropped from the pin with a
warning; a release missing `aarch64-apple-darwin`, `x86_64-unknown-linux-gnu` or
`x86_64-pc-windows-msvc` fails the bump. Run the hub tests on the bump commit like any change.

To ship the pinned mhc anyway (a hotfix, or the latest mhc is known bad), pass
`--allow-stale-mhc "<reason>"` to `prepare`; the reason is recorded under `mhc` in
`source-inputs.json`. `prepare` also refuses when it cannot look the latest release up (`gh
release view`), unless that flag is given.

### 1. Prepare an immutable release identity

During the current legacy-client transition, explicitly select the NSIS migration channel:

```bash
bun scripts/release-local.mjs prepare \
  --config "$RELEASE_CONFIG" \
  --tag "$TAG" \
  --commit "$COMMIT" \
  --out "$RUN" \
  --nsis-migration
```

This creates a new run directory and records `plan.json`, `prepare-state.json`, and
`source-inputs.json`. Review the resolved SHA, tag/app/MSIX mapping, Ghostty pin, updater public
key identity, and channels. Once prepared:

- do not edit the source checkout, Ghostty checkout, config, plan, state, or source-input files;
- do not reuse the run for another tag, SHA, channel choice, or configuration;
- do not manually stamp versions in the shared checkout; stamping belongs in isolated sources;
- retain the exact config bytes used by `prepare` (its SHA-256 is recorded in state).

The current implementation records the config digest but does not yet enforce it later. Until
that enforcement is validated, independently compare the current config digest with
`prepare-state.json` before every stage or abandon the run on any change.

Omitting `--nsis-migration` creates a Store-only Windows plan: it requires MSIX but neither an
NSIS artifact nor a `windows-x86_64` updater entry. Such a manifest does **not** update legacy
NSIS clients. Use Store-only only after a separately approved end to legacy updater support.

### Supervisor runtime (mhc): installed on demand, bundled on Windows

macOS and Linux release packages do not bundle mhc or its bun. `ferryx hub setup` installs the pinned runtime
(`src-tauri/resources/mhc/pin.json`) into `~/.ferryx/hub/runtime/mhc/<triple>/{mhc,bun}` with the
same checks `scripts/fetch-mhc.mjs` makes (mhc sha256 + minisign signature with the pinned key
and tag; bun sha256 + `SHASUMS256.txt`). A failed install shows as `MHC_INSTALL_FAILED` in
`ferryx hub setup --status` and `ferryx hub status`.

Windows release packages bundle it, because the Microsoft Store forbids an app from downloading
executables: the Windows build in `scripts/lib/release-platforms.mjs` runs
`fetch-mhc.mjs --target x86_64-pc-windows-msvc`, adds the `mhc` resource to the NSIS overlay and
packages the MSIX with `-BundleMhc`. The macOS and Linux release builds and the local notarized
build (`scripts/build-notarized-local.mjs`) download and package no mhc.

For an offline package that ships the runtime, build with the overlay config, which restores the
`fetch-mhc.mjs` step in `beforeBuildCommand` and the `mhc` resource. The `--config` path is
relative to the repository root, so run the command from the repository root (not from
`src-tauri/`):

```bash
# from the repository root
cargo tauri build --config src-tauri/tauri.offline-mhc.conf.json
```

The matching opt-ins elsewhere: `bun scripts/build-notarized-local.mjs <worktree> --offline-mhc`
(fetches the runtime first and passes the same `--config`), and `scripts/build-msix.ps1
-BundleMhc` (requires `src-tauri/resources/mhc/payload/x86_64-pc-windows-msvc`, from
`bun scripts/fetch-mhc.mjs --target x86_64-pc-windows-msvc`, and copies it into the package).

The hub prefers a bundled mhc over the installed one, so an offline package never downloads.

### Agent runtime (Bun + fap-drivers): bundled on macOS and Linux

The macOS arm64 and Linux apps ship a pinned Bun (1.5.0 or newer) and
`sisyphuslabs/fap-drivers` at a pinned commit (`src-tauri/resources/fap/pin.json`), so users
install nothing. Windows packages ship neither. `scripts/fetch-fap.mjs` verifies the sha256 of
the source archive, the Bun zip (also against `SHASUMS256.txt`) and Bun's licence; the release
builds run it themselves, so there is no manual step. The build hosts need access to github.com
and raw.githubusercontent.com.

Release checks, all of which fail the build:

- macOS: a Developer ID finalize refuses an app without the whole runtime and its licence files,
  and signs the nested `Resources/fap/<triple>/bun/bun` with
  `src-tauri/resources/mhc/bun.entitlements.plist` before sealing the app.
- Linux: `fetch-fap.mjs --verify-linux` checks that the `.deb` lists every file and that the Bun
  extracted from the AppImage runs and reports the pinned version.

To move a pin, review the upstream changes and licences, then:

```bash
bun scripts/bump-fap.mjs --bun-tag bun-vX.Y.Z --fap-commit <40-hex sha>
git add src-tauri/resources/fap/pin.json && git commit -m "chore(fap): bump the agent runtime pin"
```

A source checkout used with `cargo tauri dev` needs `bun scripts/fetch-fap.mjs` once.

### Remote desktop: the LGPL FFmpeg payload

The remote desktop engine (`crates/ferryx-rd`, cargo feature `remote-desktop`, part of the
default features in `src-tauri/Cargo.toml`) links FFmpeg 9 dynamically, so every desktop release
ships FFmpeg's shared libraries. There is no opt-in: each `build` stage builds FFmpeg from the
pinned source on its host, links against that prefix (`FFMPEG_DIR`, which overrides the dev SDK
path in `.cargo/config.toml`), and bundles it. `ferryx-account` and `ferryx-relay` are built from
their standalone crates (`crates/ferryx-account` and `crates/ferryx-relay`) and link no FFmpeg.
`ferryx-cli` links it where an LGPL FFmpeg can be built for its target:

| `ferryx-cli` asset | `remote-desktop` | Why |
| --- | --- | --- |
| `ferryx-cli-linux-amd64` | yes, FFmpeg and PipeWire in the `.tar.gz` bundle | zig cross-build against glibc 2.28 (`build-cli-runtime-glibc-floor.sh`) |
| `ferryx-cli-darwin-arm64` | yes, dylibs in the `.tar.gz` bundle | the same arm64 FFmpeg the app ships |
| `ferryx-cli-linux-arm64` | no | `pin.json` has no aarch64 Linux SDK, and `build-ffmpeg-lgpl.sh` / `build-cli-runtime-glibc-floor.sh` cross-build FFmpeg and PipeWire for x86_64 only |
| `ferryx-cli-darwin-amd64` | no | AGENTS.md "macOS Is arm64 Only" forbids an x86_64 FFmpeg build |
| `ferryx-cli-windows-amd64.exe` | no | FFmpeg builds on `maho-win`, but the CLI would then load its DLLs at start and `install.ps1` installs one `.exe`; a bare `.exe` exits `0xC0000135` without them, as the RD client did. Shipping it needs a zip and an `install.ps1` that unpacks it |

The three assets without remote desktop are the daemon for SSH targets: one self-contained file
each, with no bundle. They need `rustup target add aarch64-unknown-linux-gnu` on `omaki` and
`rustup target add x86_64-apple-darwin` on the macbook (or its Darwin build host).

Each host stages `src-tauri/resources/ffmpeg/payload/<triple>/` (gitignored) through
`scripts/stage-ffmpeg.mjs` before building and runs `stage-ffmpeg.mjs --check` again right before
`tauri build`. The build stops if the payload or its `build-receipt.txt` is missing, if the
receipt does not name the pinned source tarball (`src-tauri/resources/ffmpeg/pin.json`), if the
configuration contains `--enable-gpl`, `--enable-nonfree`, `--enable-libx264`, `--enable-libx265`,
`--enable-libxvid`, `--enable-libfdk-aac` or `--enable-libopenh264`, or if any staged file differs
from `stage.json`. No release payload contains OpenH264 on any OS.

| Host | FFmpeg source | Where it lands | Load path |
| --- | --- | --- | --- |
| `macbook` | `scripts/build-ffmpeg-lgpl.sh` for arm64 only (`FERRYX_FFMPEG_ARCH=arm64`); cached under `<root>/ffmpeg-cache/lgpl-<script sha>-<arch>`; the payload's `sdk/` (arm64 headers + arm64 dylibs) is `FFMPEG_DIR` for the arm64 slice | `Ferryx.app/Contents/Frameworks/*.dylib` (`bundle.macOS.frameworks` overlay), legal files in `Contents/Resources/ffmpeg-legal/` | install names `@rpath/...`; `src-tauri/build.rs` adds `@executable_path/../Frameworks` (and the daemon-helper equivalents) when `CARGO_FEATURE_REMOTE_DESKTOP` is set |
| `omaki` | `scripts/build-ffmpeg-lgpl.sh` with `FERRYX_FFMPEG_OPENH264=0`; cached under `<root>/ffmpeg-cache`; the prefix is `FFMPEG_DIR` | deb/AppImage `usr/lib/Ferryx/ffmpeg/*.so.N`, legal in `usr/lib/Ferryx/ffmpeg-legal/`; deb gains `libva2`, `libva-drm2` | `patchelf --set-rpath '$ORIGIN'` on each library; binary rpath `$ORIGIN/../lib/Ferryx/ffmpeg` |
| `maho-win` | `scripts/build-ffmpeg-lgpl.sh` run by MSYS2 bash with `--toolchain=msvc` (NVENC, AMF, D3D11VA, Media Foundation `h264_mf`/`hevc_mf`; no OpenH264); cached under `<root>\ffmpeg-cache\lgpl-<script sha>-win64` | DLLs beside `ferryx.exe` in NSIS (resource overlay) and MSIX (`build-msix.ps1 -FfmpegPayloadDir`), legal in `ffmpeg-legal\`; headers + import libs in the payload's `sdk\` become `FFMPEG_DIR` for the link | Windows DLL search order (application dir) |

The macOS FFmpeg dylibs are loose Mach-O files, so `finalizeMacosBundle` signs them with the
hardened runtime before the outer app, and they are inside the notarized app and DMG with no
extra steps. After bundling, `verifyMacosFfmpegBundle` checks the Frameworks dylibs, their
`@rpath` install names, the binary's rpath and that the binary links FFmpeg only through
`@rpath`. The Linux build checks with `dpkg-deb -c` that the libraries and receipt are in the deb.

Prerequisites: macOS needs Xcode command line tools and `nasm` (for the x86_64 slice); Linux
needs `nasm`, `pkg-config`, `libva-dev`, `patchelf`, a C toolchain, `make`, `clang`/`libclang-dev`
(bindgen) and the capture stack headers listed in the README's Linux prerequisites. The first
release on a host compiles FFmpeg (tens of minutes per slice); later builds reuse the cache until
`build-ffmpeg-lgpl.sh` changes.

Windows (`maho-win`) prerequisites, one-time:

- Visual Studio Build Tools with the "Desktop development with C++" workload (MSVC x64 and a
  Windows SDK, which provides the Media Foundation and D3D11 headers). The build finds it with
  `vswhere` and imports `vcvars64.bat` before calling MSYS2, so `cl.exe` and `link.exe` are on
  the inherited `PATH`.
- MSYS2 at `C:\msys64` (or set `FERRYX_MSYS2_ROOT`), with
  `pacman -S --needed make nasm pkgconf diffutils tar xz curl`. Only its shell and Unix tools are
  used; the compiler is MSVC (`--toolchain=msvc`), so the DLLs and `.lib` import libraries match
  Rust's `x86_64-pc-windows-msvc`. Make sure MSYS2's `link.exe` (coreutils) does not shadow MSVC's:
  the inherited `PATH` puts the Visual Studio directories first.
- No GPU SDKs: NVENC and AMF are loaded at runtime from the display driver, and the build only
  needs the pinned header packages that `build-ffmpeg-lgpl.sh` downloads.
- `ffmpeg-sys-next` needs `libclang` for bindgen: set `LIBCLANG_PATH` to the LLVM install's
  `bin` directory (on `maho-win`, `C:\Users\sook\ferryx-wt\.llvm\bin`) in the host config `path`
  or the user environment.

To stage by hand (for example to inspect a payload):

```bash
bash scripts/build-ffmpeg-lgpl.sh "$PWD/.ffmpeg" "$PWD/.ffmpeg-build"     # Linux: FERRYX_FFMPEG_OPENH264=0; Windows: MSYS2 shell with vcvars64 env
bun scripts/stage-ffmpeg.mjs --target x86_64-unknown-linux-gnu --prefix "$PWD/.ffmpeg"
bun scripts/stage-ffmpeg.mjs --target <triple> --check
```

**License obligations per release.** Every desktop package installs `THIRD_PARTY_NOTICES.md` and the
abseil license under `legal/` (`bundle.resources` in `src-tauri/tauri.conf.json`,
`scripts/build-msix.ps1` for the MSIX); the release stops when the macOS app, the `.deb` or the MSIX
lacks one. The CLI archives do not carry them, so also ship `THIRD_PARTY_NOTICES.md` with the release
notes, and attach the corresponding FFmpeg source to the GitHub release: the tarball named in
`pin.json` `source.url` (sha256 `source.sha256`); it is the source of all three platforms. Every bundle
already carries `ffmpeg-legal/build-receipt.txt` (exact configure flags) and `SOURCE.txt` (source
location and written offer). Never enable `--enable-gpl`, `--enable-nonfree` or
`--enable-libopenh264`: the stage step refuses it. To move FFmpeg, update `ffmpeg_version` and
`ffmpeg_sha256` in `build-ffmpeg-lgpl.sh` and `source` in `pin.json` together; the build caches
are keyed on the script's hash, so every host rebuilds.

**Developer SDKs.** Dev, test and CI builds do not compile FFmpeg: `scripts/fetch-ffmpeg.mjs`
downloads a prebuilt LGPL SDK (`pin.json` `sdk`) from a dedicated, non-latest prerelease of this
repository (`ffmpeg-sdk-<version>-<n>`). Those archives are `build-ffmpeg-lgpl.sh` output
(Linux without OpenH264, macOS arm64, Windows MSVC) plus `build-receipt.txt`, which the
fetch checks against the pinned source and the LGPL flag rules. When FFmpeg moves, build the
three archives the same way, publish them under a new `ffmpeg-sdk-*` prerelease tag (never mark
it latest), and update `sdk.tag` and every `sdk.assets[*].sha256` in `pin.json`.

### 2. Preflight all three hosts

```bash
bun scripts/release-local.mjs preflight \
  --config "$RELEASE_CONFIG" \
  --plan "$RUN/plan.json"
```

Require overall `ok: true`. Review host/architecture, SSH reachability, configured free-space
budget, toolchain probes, Linux WebKitGTK/GTK/ALSA packages, Windows MSVC linker/MakeAppx, and
macOS signing identity/notary profile. It also checks what the bundled WebRTC echo cancellation
build needs on every compile host: meson >= 0.63, ninja, `cp` (on Windows a directory holding
`cp.exe`, such as Git's `usr/bin`, in the host's `path`), `llvm-tools` for the toolchain
`rust-toolchain.toml` pins (not on Windows), and that the host can download the sources listed in
"Voice-processing build dependencies and provenance". Each gap is a failure naming the host and
the missing item; `bun scripts/build-notarized-local.mjs <worktree> --check` checks the same for
a build on this Mac. A green preflight proves only these probes; it does not
certify that a package can be built, signed, notarized, installed, or run.

### 3. Build and collect receipts

Run each exact host command against the same run and config:

```bash
bun scripts/release-local.mjs build --config "$RELEASE_CONFIG" --run "$RUN" --host macbook --approve-notarization
bun scripts/release-local.mjs build --config "$RELEASE_CONFIG" --run "$RUN" --host omaki
bun scripts/release-local.mjs build --config "$RELEASE_CONFIG" --run "$RUN" --host maho-win
```

`--approve-notarization` is a specific approval for Apple submission, not publication approval.
Do not provide it until the source identity and macOS outputs are ready for Apple. When provided,
the coordinator submits to `xcrun notarytool`, staples tickets, and verifies staple validation with
`xcrun stapler`. When omitted, notarization credentials are removed from the build environment.

A validated implementation builds only under each configured dedicated root, stages only
receipt-listed outputs back into `$RUN/artifacts`, and writes one receipt per host under
`$RUN/receipts`. It never replaces `/Applications/Ferryx.app`, installs an MSIX/DEB/AppImage,
restarts or kills `ferryx --daemon`, or launches a release/debug binary or GUI. Those actions can
destroy active terminal sessions or contaminate acceptance evidence.

### 4. Assemble and verify locally

For a production release, use the public key from committed Tauri configuration (do not pass the
test-only `--pubkey` override). `assemble` signs `SHA256SUMS` with the updater key, so export the
same `TAURI_SIGNING_PRIVATE_KEY` (or `TAURI_SIGNING_PRIVATE_KEY_PATH`) and
`TAURI_SIGNING_PRIVATE_KEY_PASSWORD` used for updater signing. Install the SBOM generator once with
`cargo install cargo-cyclonedx --locked`; `minisign`, `npm` and `bun` must be on `PATH`.

```bash
bun scripts/release-local.mjs assemble --run "$RUN"
bun scripts/release-local.mjs verify --run "$RUN"
```

Assembly requires the macOS updater + DMG + universal CLI, Linux AppImage + DEB + x86_64 CLI,
Windows MSIX, and, when selected, NSIS. It verifies receipt identity, paths, sizes, hashes, updater signatures, target uniqueness,
and the selected channel matrix before creating stable aliases, `latest.json`, and
`SHA256SUMS.txt`. `verify` checks listed bytes and independently re-derives the publish directory.
Inspect the final inventory; no MSI or architecture-specific macOS DMG is part of this contract.

### Release provenance

`assemble` then adds the provenance assets (`scripts/release-provenance.mjs`) to `$RUN/publish`,
and `publish` uploads them with every other file:

| Asset | Content |
| --- | --- |
| `ferryx-src-tauri.cdx.json` | CycloneDX 1.5 SBOM of the Rust app (`cargo cyclonedx --target all` on `src-tauri/Cargo.toml`) |
| `ferryx-ui.cdx.json` | CycloneDX 1.5 SBOM of the UI runtime dependencies (`bunx @cyclonedx/cyclonedx-npm --omit dev`) |
| `provenance.json` | Tag, commit, `sourceDateEpoch`, Ghostty pin, the plan's toolchain constraints, and per host the recorded toolchain versions and the assets it built (name, kind, size, SHA-256) |
| `SHA256SUMS` | SHA-256 of every other release asset, in `shasum -a 256 -c` format |
| `SHA256SUMS.minisig` | minisign signature of `SHA256SUMS` by the updater key (`plugins.updater.pubkey` in `src-tauri/tauri.conf.json`) |
| `ferryx.rb`, `ferryx-cli.rb` | Homebrew cask (`Ferryx_aarch64.dmg`) and linux x64 formula (`ferryx-cli-linux-amd64`), rendered by `scripts/release-packaging.mjs` from `SHA256SUMS.txt` with the tag's version and hashes |

Both SBOMs are generated from a clean `git archive` of `plan.json.commitSha`, never from the working
checkout. Which host builds which asset:

| Host | Assets |
| --- | --- |
| `macbook` | `Ferryx_aarch64.app.tar.gz` (+`.sig`), `Ferryx_aarch64.dmg`, `ferryx-cli-darwin-arm64`, `ferryx-cli-darwin-amd64` (Developer ID signed) |
| `omaki` | `Ferryx_amd64.AppImage` (+`.sig`), `Ferryx_amd64.deb`, `ferryx-cli-linux-amd64`, `ferryx-cli-linux-arm64` |
| `maho-win` | `Ferryx_x64.msix`, `ferryx-cli-windows-amd64.exe`, and `Ferryx_x64-setup.exe` (+`.sig`) when NSIS migration is selected |
| `macbook` (coordinator) | `latest.json`, `SHA256SUMS.txt`, `ferryx.rb`, `ferryx-cli.rb`, the SBOMs, `provenance.json`, `SHA256SUMS`, `SHA256SUMS.minisig` |

Reproducible build inputs are the commit, the Ghostty pin and `sourceDateEpoch` from `plan.json`,
the committed `src-tauri/Cargo.lock` and `ui/bun.lock`, and the toolchain versions each host
reports in its receipt (copied into `provenance.json`). Signing fails closed: without the updater
key, or with a key that does not match the committed public key, `assemble` removes `publish/`
and exits non-zero. `verify` checks the signature and every checksum in `SHA256SUMS` before the
byte-for-byte re-derivation.

Anyone can verify a release independently:

```bash
gh release download "$TAG" --repo Indosaram/ferryx --dir ferryx-release && cd ferryx-release
minisign -Vm SHA256SUMS -P RWTLZ1zCtZ3JEO3XhjZZ6Uq3rQtEz2FbBcfxxl/+aFlNKJepqoQNj2Zm
shasum -a 256 -c SHA256SUMS
```

`bun scripts/release-provenance.mjs pubkey` prints that `-P` value from the committed config, and
`bun scripts/release-provenance.mjs verify --dir ferryx-release` runs both checks. Every check
must exit 0; a single changed byte fails `shasum -c`.

### 4b. Session survival gate

A release is not drafted until session survival is proven on all three platforms for the exact
release commit. Run the daemon-lifetime QA harness from a worktree checked out at
`plan.json.commitSha` on each QA host. It runs against isolated QA OS jobs and a QA bundle only;
never point it at the live daemon:

```bash
# mac (isolated QA jobs on this Mac), linux (omarchy), windows (maho-win)
node scripts/qa/daemon-lifetime/run.mjs --platform mac     --only Q01,Q02,Q03,Q03b,Q07,Q08,Q08b,Q11,Q14
node scripts/qa/daemon-lifetime/run.mjs --platform linux   --only Q01,Q02,Q03,Q03b,Q07,Q08,Q08b,Q11,Q14
node scripts/qa/daemon-lifetime/run.mjs --platform windows --only Q01,Q02,Q03,Q07,Q08b,Q11,Q14
```

Windows skips the ids that `scripts/qa/daemon-lifetime/lib/summary.mjs` does not list for it
(`Q03b`, `Q08`). Copy each run's `summary.json` (its path is the last line the harness logs) to
`$RUN/survival/<platform>/summary.json`, and the footprint benchmark result from
`bench/footprint/run.mjs` (todo 17, IS-8 per release) to `$RUN/survival/footprint.json`. Then:

```bash
bun scripts/release-local.mjs survival-gate --run "$RUN"
```

The gate (`scripts/lib/release-survival.mjs`) writes `$RUN/survival/survival-report.md`: a
scenario x platform table of PASS/FAIL with kept/before live session counts. It refuses with a
typed code when:

| Code | Cause |
| --- | --- |
| `SURVIVAL_SUMMARY_MISSING` | a platform has no `survival/<platform>/summary.json` |
| `SURVIVAL_SUMMARY_INVALID` | the file is not a daemon-lifetime summary for that platform |
| `SURVIVAL_STALE_COMMIT` | the summary `commit` field is not `plan.json.commitSha` |
| `SURVIVAL_FAIL` | any gate scenario is FAIL on any platform |
| `SURVIVAL_SCENARIO_NOT_PASSED` | a gate scenario is BLOCKED, NOT_RUN or absent |
| `SURVIVAL_FOOTPRINT_MISSING` | `survival/footprint.json` is missing or not JSON |

Any FAIL blocks the release. `publish` runs the same gate before its first network call, so a
failing gate never creates a draft. Owner override: when a QA host is unreachable, the owner may
pass `--survival-waiver "<reason>"` to both `survival-gate` and `publish`. A waiver covers only
evidence that could not be produced (missing summary, a not-run scenario, missing footprint);
it never covers a FAIL, a stale commit or an invalid summary. The waiver and its reason are
printed in `survival-report.md`, and `publish` appends the report to `RELEASE_NOTES.md`, so both
appear in the GitHub release body. Until todo 17 lands `footprint.json`, use
`--survival-waiver "footprint pending todo 17"`.

### 4c. Crash symbolication gate

The daemon crash report cannot name a crash site unless the shipped binary's dSYM was archived
under the same build UUID, and nothing proves that until a real crash of the release binary is
symbolicated. Run the acceptance harness on `macbook` against the built artifacts, after
`build --host macbook` and before `assemble`:

```bash
# The shipped bytes, exactly as packed: the harness refuses /Applications/... and must not be
# pointed at the live install.
QA_APP="$RUN/.dsym-acceptance/Ferryx.app"
mkdir -p "$RUN/.dsym-acceptance" && tar -xzf "$RUN/artifacts/darwin/Ferryx_aarch64.app.tar.gz" -C "$RUN/.dsym-acceptance"

bun scripts/qa/dsym-symbolication-acceptance.mjs \
  --binary "$QA_APP/Contents/MacOS/ferryx" \
  --dsym "$RUN/dsyms" \
  --out "$RUN/symbolication" --json | tee "$RUN/symbolication.json"
```

It runs the binary's own `daemon crash-report` collector, forces a `SIGSEGV` in a daemon started
under an isolated runtime (`FERRYX_RUNTIME_DIR`, `FERRYX_DATA_DIR`, `FERRYX_SESSION_DIR` and `HOME`
all point inside the run's temp root; no OS job is installed), then does two things:

- **positive run** -- symbolizes the forced crash with the archived dSYM via `symbolicatecrash`
  and requires at least one **named frame belonging to the binary itself**. A named
  `libsystem_*` frame does not count, and `???` or `ferryx +<offset>` counts as anonymous.
- **negative run** -- symbolizes the same crash with a deliberately mismatched dSYM and requires
  the gate to reject it with `DSYM_UUID_MISMATCH` **and** to name no frame. A gate that only
  reports `DSYM_MISSING`, or one that resolves a name from the wrong dSYM, fails.

Exit codes: `0` accepted, `1` rejected (the dSYM gate refused, or symbolication named no frame), `2`
usage or unsafe target (the harness refuses `/Applications/...`, so it can never crash the live
install), `3` host gap (no `symbolicatecrash`, no report from ReportCrash, or the daemon never
announced `FERRYX_DAEMON_READY`). A `3` on `macbook` means the host cannot prove the release, so
it blocks publication the same way a `1` does. Result files `report.json`,
`positive-symbolicated.txt` and `mismatch-symbolicated.txt` land in `--out` and are attached to
the release evidence.

`release-local publish` enforces this evidence: it reads `$RUN/symbolication/report.json`, requires
`verdict: "PASS"` with every named check true, a non-zero named-frame count, the negative run
refused with `DSYM_UUID_MISMATCH` naming nothing, and the report's binary UUIDs to match
`$RUN/dsyms/manifest.json`. A missing report is a refusal, not a skip, and unlike the survival gate
there is no waiver. Run `release-local symbolication-gate --run "$RUN"` to check it before you
attempt publication; the same gate runs inside `publish` before the first network call.

### 5. Draft review, publication approval, and remote verification

Before any network mutation, create and push the reviewed tag by an explicit operator action and
confirm it resolves to `plan.json.commitSha`. Pushing a tag does not trigger a release build.

The intended approval sequence is:

1. create/upload a **draft** release;
2. download the authenticated draft inventory and compare every byte with `$RUN/publish`;
3. stop for a separate human publication approval;
4. make the verified draft public;
5. verify public metadata.

The current parser exposes the following publish command and requires both approval signals:

```bash
FERRYX_APPROVE_PUBLISH=1 \
  bun scripts/release-local.mjs publish --run "$RUN" --approve-publish [--survival-waiver "<reason>"]
```

The coordinator validates remote tag closure, creates a draft release on GitHub, uploads the
exact assembly publish inventory, downloads the draft assets into a temporary directory, and
asserts byte-for-byte equality before undrafting. Both `FERRYX_APPROVE_PUBLISH=1` and
`--approve-publish` are required to publish. Never place a GitHub token on argv or enable tracing
around publish.

After separately approved publication, run:

```bash
bun scripts/release-local.mjs verify-remote --run "$RUN"
```

This verifies public `latest.json` version and availability of `SHA256SUMS.txt`. Final validation
must also establish exact remote inventory/byte checking if not already guaranteed by the
published implementation.

Reliability page: once the release is public, `publish` copies the survival table,
`$RUN/survival/footprint.json` and the optional `$RUN/survival/throughput.json`
(`bench/throughput/run.mjs`) into `site/src/data/reliability/`, with the waiver it was given.
Review and commit those files; the site build fails without them. If that step failed, or a result
arrives later, rerun it with
`bun scripts/release-local.mjs reliability-data --run "$RUN" [--survival-waiver "<reason>"]`, passing
the same waiver `publish` used. A result the run did not produce (for example no `throughput.json`)
is shown as not published, never as an older release's numbers.

Homebrew: the release carries the rendered `ferryx.rb` (cask) and `ferryx-cli.rb` (formula);
the templates live in `packaging/homebrew/`. No tap is published yet. Once the
`Indosaram/homebrew-ferryx` tap exists, copy the two files from the public release into its
`Casks/` and `Formula/` directories. Windows package-manager installs go through the Store
listing (`winget install --source msstore 9NLHQL5JNLM4`); no winget-pkgs manifest is authored.

Microsoft Partner Center submission is manual and separately approved. The local release may
produce an unsigned `Ferryx_x64.msix` for Store ingestion, but attaching it to GitHub or making a
GitHub Release public does not submit it to the Store. Verify the reserved Store identity and
MSIX version, then obtain Store-submission approval before uploading in Partner Center.

### 6. Store submission

The Microsoft Store is the signed Windows channel: the Store signs the MSIX it publishes, so Store
installs show no SmartScreen warning. No code-signing certificate is bought and SignPath is not
used. Every release with a Windows build must therefore produce `Ferryx_x64.msix` at the plan's
canonical quad version (`plan.json.msixVersion`, e.g. `2026.1024.1.0`).

`assemble` enforces this. When a `maho-win` receipt or Windows artifacts exist, it reads the
receipt's MSIX, opens its `AppxManifest.xml`, and refuses to assemble with a typed error:
`STORE_MSIX_MISSING` (no MSIX), `STORE_MSIX_INVALID` (no readable manifest), or
`STORE_MSIX_VERSION_MISMATCH` (Identity version is not the canonical quad). On success,
`assemble` and `publish` both print:

```text
Store submission pending: <msixVersion>
```

That line is a to-do, not a status. After publication, submit the release's `Ferryx_x64.msix` to
the existing product `9NLHQL5JNLM4` by following
[MS_STORE_RESUBMISSION_RECOVERY.md](MS_STORE_RESUBMISSION_RECOVERY.md), either through the
Partner Center UI or with `msstore submission`. Executors use the `ferryx-store-resubmission`
skill (Maho/Aside browser, per the owner's rules). Submission acceptance is not certification,
and certification is not public availability. Check the public listing with:

```bash
bun scripts/store-listing-status.mjs
```

It reports `live` only when `https://apps.microsoft.com/detail/9NLHQL5JNLM4` serves the Ferryx
product page. Until it reports `live`, the site and READMEs keep the `.exe` row labeled "not
code-signed; Store version pending certification" and do not link the Store. Once it is live, make
the Store the first Windows download in `site/src/lib/downloads.ts`, `README.md`, and
`README.zh-CN.md`, keep the `.exe` as a secondary unsigned installer, and document
`winget install --source msstore 9NLHQL5JNLM4`.

## Installing locally onto this Mac

`release-local.mjs` never replaces `/Applications/Ferryx.app`. Any local install
MUST go through the notarization guard:

```bash
node scripts/install-macos-app.mjs --bundle <path/to/notarized/Ferryx.app>
```

The guard fails closed unless the bundle is Developer-ID signed for team
`5DUM8WPB4C`, Gatekeeper-accepted with `source=Notarized Developer ID`, and
stapled. Ad-hoc `cargo tauri build` output is rejected (this is how the
2026-09-22 non-notarized install happened: a plain build was copied straight
into /Applications). The escape hatch (`FERRYX_ALLOW_UNSIGNED_INSTALL=1` plus
`--allow-unsigned`) exists for throwaway QA only and prints a warning.

Install safety rules enforced by the script:

- The live bundle is renamed (never deleted) into
  `/Applications/.ferryx-previous-<ts>/` so draining daemons keep executing
  their inode and their PTY sessions.
- After installing, launch the GUI (`open -a Ferryx`) directly and confirm
  `initial.ok` in `/tmp/ferryx-<uid>/boot-trace.log`. On startup the GUI stages
  `Contents/Helpers/Ferryx Daemon.app` into
  `~/Library/Application Support/Ferryx/daemon-runtime/<key>/Ferryx Daemon.app`
  and sends `control-v1` `RequestUpgrade` over `/tmp/ferryx-<uid>/control.sock`
  so launchd starts `com.ferryx.daemon.<key>` (`com.ferryx.app.daemon`) as the
  handover successor.
- **Do not** trigger legacy protocol-5
  `{"type":"upgradeBinary","newBinaryPath":"/Applications/Ferryx.app/Contents/MacOS/ferryx"}`
  on macOS: that spawns the daemon from the GUI bundle (`com.ferryx.app`)
  outside launchd, makes the newly launched GUI skip `RequestUpgrade` because
  the version already matches, and drops macOS TCC permissions granted to
  `com.ferryx.app.daemon` (for example Accessibility for Remote Desktop input).
  If a manual handover is needed after `Ferryx Daemon.app` is staged (such as
  recovering a daemon stuck on `/Applications/Ferryx.app/Contents/MacOS/ferryx`),
  send `control-v1` `RequestUpgrade` to `/tmp/ferryx-<uid>/control.sock` instead:
  `{"control":1,"op":"RequestUpgrade","staged_executable":"$HOME/Library/Application Support/Ferryx/daemon-runtime/<key>/Ferryx Daemon.app/Contents/MacOS/ferryx","generation_key":"<key>"}`.
- Confirm the handover moved every session and landed on `Ferryx Daemon.app`:
  the predecessor logs
  `Transferred sessions to the successor over the handover socket` with `requested=<N>
  transferred=<M>` (`transfer_sessions_reply` in `src-tauri/src/daemon/server.rs`) in
  `~/.ferryx/logs/daemon.log`, and the live daemon process runs from
  `daemon-runtime/<key>/Ferryx Daemon.app/Contents/MacOS/ferryx` under launchd
  (`com.ferryx.daemon.<key>`). Require `requested == transferred`. A shortfall
  (for example `requested=20 transferred=18`) means sessions were lost in the
  handover: stop and record it before continuing.
- Never `kill` a draining daemon: it retires itself when its sessions end.
  The first launch after a notarized install may take several extra seconds
  (Gatekeeper validation) - the readiness budget widening on main covers this.

For a fully signed, notarized, stapled local build without a release run, use
`bun scripts/build-notarized-local.mjs <detached-worktree>` (builds from the
worktree at merged main HEAD with `APPLE_SIGNING_IDENTITY`, assembles the daemon
helper bundle, re-signs inside-out, submits to notarytool, staples, and refuses
to finish without `spctl` reporting `Notarized Developer ID`). `--check` runs
only its preflight.

When the compile was already done on the build host, skip it here:

```bash
scp -r "$HOST:<clone>/target/release/bundle/macos/Ferryx.app" /tmp/Ferryx.app
rsync -r "$HOST:<clone>/src-tauri/resources/ffmpeg/payload/aarch64-apple-darwin/" /tmp/ffmpeg-payload/
bun scripts/build-notarized-local.mjs --finalize-only /tmp/Ferryx.app --ffmpeg-payload /tmp/ffmpeg-payload
```

`--finalize-only` compiles nothing and runs no preflight: it never spawns
`bun install`, a fetch script, or `cargo tauri build`. It runs only the
packaging steps on the copied bundle (the daemon helper, the FFmpeg runtime into
`Contents/Frameworks`, the dylib signing, then the re-sign/notarize/staple
pass), so the bundle it finalizes is byte-for-byte the one the build host
compiled. It still needs the `FerryxNotary` keychain profile and the signing
identity on this Mac, and it refuses a bundle or payload directory that is
missing. The payload directory is the host's
`src-tauri/resources/ffmpeg/payload/aarch64-apple-darwin` (`runtime/`, `legal/`,
`stage.json`); the dylibs it contains are re-signed here, so a host-signed copy
is fine.

## Daemon runtime layout (independent daemon lifetime)

The terminal daemon does not run from the GUI executable inside the installed app.
Each platform runs it from an immutable, generation-keyed copy outside the app install,
under its own OS job, so replacing, moving or updating the app never changes or stops a
running daemon.

### macOS daemon helper bundle

Every macOS release ships a complete, signed helper bundle inside the app:

```text
Ferryx.app/Contents/Helpers/Ferryx Daemon.app/
  Contents/MacOS/ferryx      copy of Ferryx.app/Contents/MacOS/ferryx
  Contents/Info.plist        CFBundleIdentifier com.ferryx.app.daemon, CFBundleExecutable ferryx,
                             CFBundlePackageType APPL, LSUIElement true,
                             CFBundleShortVersionString = the app version
```

It is built at packaging time by `assembleDaemonHelper` in `scripts/macos-daemon-helper.mjs`,
called by both `release-local.mjs build --host macbook` and `build-notarized-local.mjs` after
the Tauri bundle exists and before `finalizeMacosBundle`, so the helper is inside the notarized,
stapled app, the DMG and the updater archive. It first records the outer app's entitlements
(`codesign -d --entitlements :-`) into `outer-entitlements.plist` in the run directory (an
empty file means none; today the app has none), then signs the helper as a bundle.
`finalizeMacosBundle` signs inside-out: the helper payload under `Contents/Resources/helpers`, then the
bundled helper manifest is re-derived from those signed bytes, then every other loose Mach-O file, then
each bundle under `Contents/Helpers/*.app`, and only then the outer app, passing the recorded entitlements
to both bundle signatures when present, never `--deep`. Signing a helper changes its length and SHA-256, so
the manifest rewrite has to land before the outer seal; doing it afterwards leaves the app sealed over
stale bytes and Apple rejects it as `Invalid` (2026-11-18: `codesign --verify --strict` reported
`file modified: Contents/Resources/helpers/manifest.json`). It fails if the outer app's entitlements
afterwards differ from the recorded ones, and deep-verifies the sealed app (`codesign --verify --deep
--strict`) before zipping anything for notarization; a bundle that does not verify stops the run there.
QA debug bundles use the same function with the ad-hoc identity `-` (no secure timestamp).

At runtime nothing builds or edits a bundle: the daemon runtime stager copies
`Ferryx Daemon.app` byte-for-byte (`ditto`) into the generation directory and verifies it
with `codesign --verify --strict`. A build without the helper is refused (`HelperMissing`);
a staged copy that fails verification is refused (`SignatureInvalid`); there is no fallback
to the GUI executable.

### Generation keys and per-generation OS jobs

A generation key is `<version>-<first 8 hex of the SHA-256 of the staged executable>`, so two
builds with the same version still get different keys. A generation directory is written once
(temp dir, fsync, hash check, atomic rename) and never overwritten while anything runs from it.

| Platform | Runtime root | Staged executable | OS job per generation |
| --- | --- | --- | --- |
| macOS | `~/Library/Application Support/Ferryx/daemon-runtime` | `<key>/Ferryx Daemon.app` | launchd `com.ferryx.daemon.<key>` (`~/Library/LaunchAgents/<label>.plist`) |
| Linux | `$XDG_DATA_HOME/ferryx/daemon-runtime` (`~/.local/share`) | `<key>/ferryx` | systemd --user `ferryx-daemon-<key>.service` |
| Windows | `%LOCALAPPDATA%\Ferryx\daemon-runtime` | `<key>\ferryx-daemon.exe` | scheduled task `Ferryx\Daemon-<key>` |

With `FERRYX_DATA_DIR` set (isolated QA) the root is `$FERRYX_DATA_DIR/daemon-runtime`. Only the
newest generation autostarts at login; older jobs lose their login trigger without being
stopped. Old generation directories are removed only when no process runs from them and no
registered job references them; the newest two are always kept.

### Legacy single-job migration

Installs before this change used one job: `com.ferryx.daemon` (macOS), `ferryx-daemon.service`
(Linux), `Ferryx\Daemon` (Windows). The new app never stops a live legacy daemon. If it is
running, or its state cannot be verified, its job stays loaded and running and only loses its
login autostart; the newest generation is registered for the next login. A live legacy daemon
keeps serving until it ends on its own (logout or reboot) or the user explicitly restarts
terminals; the newest generation takes over at that point. A legacy job with no daemon is
removed. Expect the old daemon to stay in Activity Monitor / `ps` after the first update; that
is by design.

### Control channel freeze rule

Besides the data protocol (`DAEMON_PROTOCOL_VERSION`), the daemon serves a version-stable
control channel, `control.sock` in the runtime dir on Unix and `control.port` + `control.token`
on Windows. Its schema `control-v1` (ops `Hello`, `Inventory`, `RequestUpgrade`,
`RetireWhenIdle`, `Shutdown`) is frozen and additive-only forever: new optional fields and new
ops are allowed; no removal, rename or type change. The handover wire (`handover-v1`) is frozen
the same way. Any later `DAEMON_PROTOCOL_VERSION` bump must keep control v1 working, because it
is the only way a newer app can inspect, upgrade, retire or stop an older daemon. The fixtures
`src-tauri/tests/fixtures/control-v1.json` and `handover-v1.json` fail the suite on a breaking
change; never edit them to make a change pass.

### Windows pending rule

Windows cannot move terminals between daemon processes. When an update changes the daemon
protocol, the app never shuts down, terminates or replaces the running daemon. It shows
"Update installed; N terminals still running on the previous version" and asks the old daemon
to retire once idle; the old generation exits by itself when its last terminal closes, and the
newest generation starts then. The only destructive path is the user pressing "Restart
terminals now" and confirming the exact terminal count; if the count changed, nothing stops and
the count is re-read. When the old daemon cannot report its count, the button stays disabled.

### Post-build release check (macOS)

Before installing or publishing a macOS release artifact, run on the final `Ferryx.app` (and on
the copy inside the DMG when checking the DMG):

```bash
APP="<path/to>/Ferryx.app"
HELPER="$APP/Contents/Helpers/Ferryx Daemon.app"
codesign --verify --deep --strict --verbose=2 "$APP"
codesign --verify --deep --strict --verbose=2 "$HELPER"
spctl --assess --type execute -vv "$APP"
spctl --assess --type execute -vv "$HELPER"
```

All four must exit 0, and both `spctl` results must report `source=Notarized Developer ID`. A
missing helper bundle, a helper that fails verification, or a helper Gatekeeper rejects blocks
the release: the app could not stage a daemon runtime on users' machines.

### The PTY keeper is retired

No release ships the PTY keeper. At startup the daemon adopts every PTY a running keeper still
owns (`daemon::keeper_adopt`), asks it to exit, and then deletes its launchd plist
(`~/Library/LaunchAgents/com.ferryx.ptykeeper.plist`) and its `~/.ferryx/keeper/<version>/`
generations. A keeper that still owns a PTY the daemon could not adopt is left running and the
daemon logs `KEEPER_ADOPT_PARTIAL`.

Both macOS build paths therefore refuse a bundle that still carries `Contents/Resources/keeper`
(`refreshBundleSidecars` in `scripts/lib/release-platforms.mjs`), and
`scripts/assert-updater-archive-layout.mjs` refuses a packed `Ferryx.app.tar.gz` with any member
under that directory.

`keeper.oldestSafeRollbackVersion` in `latest.json` (and `compatibility`/`sessionKeeper` in
`provenance.json`) comes from the checked-in ledger `packaging/keeper/releases.json`
(`scripts/lib/release-keeper.mjs`). The floor is the ledger's **oldest** entry, so the ledger must
record every keeper release. If it does not, the ledger stays empty and each release publishes
itself as the floor, so the floor advances on every cut and a user can never roll back even one
version.

### Publish ordering is crash-safe

`publish` records the keeper **before** the release goes public, not after. The two systems cannot
be updated atomically, so the ordering decides what a crash in between leaves behind:

- Append before undraft (what `publish` now does): a crash leaves a ledger entry for a release that
  may still be a draft. The floor stays pinned, and the leftover intent file makes the gap visible.
- Append after undraft (the old behaviour): a crash leaves a **public** release whose append was
  never written. That tag's floor is then derived by fallback and the floor silently walks forward,
  unfixable afterwards because its `latest.json` is already covered by its own `SHA256SUMS`.

Two files are involved, both beside the ledger:

- `packaging/keeper/releases.json` — tracked, the source of the floor.
- `packaging/keeper/releases.json.pending` — untracked, present only while a publish is in flight.
  It is written before the ledger and deleted only after the undraft is confirmed.

The ledger write is atomic (temp file, `fsync`, rename, directory `fsync`), so a crash mid-write
leaves either the old bytes or the new bytes — never a truncated file that would parse as an empty
ledger and re-floor the release.

### If a publish is interrupted

`assemble` refuses with `KEEPER_PUBLISH_UNFINISHED` while an intent file exists, because the next
floor must not be derived from a release that may never have shipped. Resolve it with:

```bash
bun scripts/release-local.mjs reconcile
```

`reconcile` asks GitHub for the tagged release's state and then acts; it never publishes and never
pushes a tag.

| GitHub state | `reconcile` action |
|---|---|
| public | keeps the ledger entry (it shipped), clears the intent |
| still a draft | withdraws the premature ledger entry, clears the intent — re-run `publish` |
| tag absent | same as draft |
| unreachable / ambiguous | throws `KEEPER_RECONCILE_UNKNOWN`, changes nothing |

After a successful reconcile, commit the ledger before the next cut.

### Operator step (required every keeper release)

`publish` writes the working tree only; the coordinator never commits for you. **Commit
`packaging/keeper/releases.json` after every keeper publish.** `assemble` refuses with
`KEEPER_LEDGER_UNCOMMITTED` when the ledger records a release that is not committed at `HEAD`,
because a floor the next clone cannot reproduce will silently walk forward.

```bash
git add packaging/keeper/releases.json
git commit -m "chore(release): record keeper generation <version>"
```

An empty ledger (the first keeper release) is accepted since there is no floor to lose yet, but the
file must exist on disk. Do not commit a `.pending` file; it is ignored and must stay local.

Rollback no longer reads this floor. `ferryx-cli service rollback <version>` calls
`rollback::run_rollback`, whose `decide_rollback` refuses while any keeper-owned session is live
(a keeper session the daemon could not adopt) and otherwise allows any staged generation. The ledger
and the published `keeper.oldestSafeRollbackVersion` are kept so older builds that still read the
floor see the same value.

## Mobile (Android/iOS)

The mobile companion (`mobile/`) follows the same local-only rule: AABs and IPAs are built,
signed, and uploaded from the owner's machine. No GitHub Actions workflow may build, sign, or
upload them, and no Play/App Store credential (upload keystore, `keystore.properties`, App Store
Connect API key, `APPLE_*` signing secrets) may appear in `.github/workflows`. `bun
scripts/release-workflow-policy.mjs` (covered by `scripts/release-workflow.test.mjs`) must still
pass after any workflow change.

Mobile is versioned separately from the three-host desktop plan: store version `1.0.0` (semver)
plus a strictly increasing Android `versionCode` (`FERRYX_ANDROID_VERSION_CODE`) and iOS build
number (`--build-number`). It is not part of `plan.json`, `release-local.mjs`, receipts, or the
updater manifest; stores update the app.

1. Start from a reviewed, clean commit. Run `bun run --cwd mobile test` and
   `bun run --cwd ui build:mobile`. Export the mail settings
   ([mobile/README.md](../../mobile/README.md#mail-settings)): for iOS
   `FERRYX_GOOGLE_IOS_CLIENT_ID` and `FERRYX_MAIL_GMAIL_TOPIC`; for Android
   `FERRYX_MICROSOFT_ANDROID_SIGNATURE_HASH`, `FERRYX_GOOGLE_SERVER_CLIENT_ID` and
   `FERRYX_MAIL_GMAIL_TOPIC`. A build without one succeeds with that sign-in or alert switched
   off, and names it in a `WARNING:` line at its start and end; upload such a build only when
   that is intended.
2. Android: with JDK 17, SDK 36, and `NDK_HOME` set to NDK `28.2.13676358`, and with the upload
   keystore described by `mobile/keystore.properties` or `FERRYX_ANDROID_KEYSTORE_PROPERTIES`, run
   `bun run android:init` and
   `bun run android:build -- --aab --target aarch64 --target armv7 --target x86_64` from `mobile/`.
   The Gradle log must not show `WARNING: Ferryx release signing disabled`; `jarsigner -verify`
   and `zipalign -c -P 16 -v 4` (16 KB alignment) must pass.
3. iOS: with `APPLE_DEVELOPMENT_TEAM` set, run `bun run ios:init` and
   `bun run ios:build -- --export-method app-store-connect --build-number <n>`, then validate and
   upload the IPA with Transporter or `xcrun altool`.
4. Store submission (Play closed testing/production, TestFlight/App Review) is a separate,
   owner-approved step, the same as Partner Center for MSIX. The full command reference and the
   owner checklist are in [mobile/README.md](../../mobile/README.md#release-build-owner-machine-only).

## Browser engine (Chromium) release

The Chromium engine that browser tabs use (`crates/ferryx-browser-engine`) is not inside
Ferryx: the app downloads it on demand from Settings > Browser > Chromium Engine. It ships as
its own GitHub release, `browser-engine-<ENGINE_VERSION>`, separate from the app tags (it does
not use the `vYYYY.MMDD.N` scheme and never becomes "latest"). Like every release it is built,
signed and published locally with `scripts/browser-engine/release-engine.mjs`; no hosted
workflow may run it.

What the app checks before it installs an engine (`src-tauri/src/browser/engine_install.rs`):

- `manifest.json.sig` is a detached ed25519 signature (base64) over the exact
  `manifest.json` bytes, made by a key listed in `TRUSTED_MANIFEST_KEYS`. A missing or
  wrong signature refuses the install (`unsigned` / `badSignature`).
- `manifest.json` `version` equals the app's `ENGINE_VERSION` (`versionMismatch`).
- The archive's size and SHA-256 equal the manifest entry (`partial`, `oversized`,
  `checksumMismatch`); a full disk is reported as `diskFull`.
- The new engine goes into `<data>/browser-engine/<version>_<sha12>`; the `active` pointer
  switches only after it unpacked completely, the engine it replaced is kept for rollback
  (Settings shows "Use <version>"), and older ones are removed.

### One-time: the manifest signing key

The release key (created 2026-12-18 with `release-engine.mjs keygen`, which signs
`156.2.0-ferryx.3` and later) is in `TRUSTED_MANIFEST_KEYS`:

- private key: `~/.config/ferryx/engine-key/engine-manifest.key` on the owner's Mac
  (PKCS#8 PEM, file mode 0600, directory 0700). Never commit it or copy it into a log.
- public key (base64 of the 32 raw bytes, also in `engine-manifest.pub` beside it):
  `jz0m4medX7T8ZT1GUl9Un/jZDhvuRkPogbHeeV4m56M=`
- fingerprint (SHA-256 of those 32 bytes):
  `ac996e2a089a5d6fd26dec3334c17fb6f28e4f4379c33187c40591e62e2721df`

The previous key (created 2026-11-02, public key `E4hDSjwJ9pydchacNAataX+j2/nWHaZ3csiXV7VrTKs=`,
fingerprint `0ea02f0520f6f2554d110ad9e5c236919642b62fbb034280a6578f0b95f2465c`) signed the
published `ferryx.1` and `ferryx.2` manifests. Its private half
(`~/ferryx-releases/engine-signing/engine-release-ed25519.pem`) is gone from the owner's Mac
(searched 2026-12-15 and 2026-12-18), so it can sign nothing new; its public key stays listed
for one release so builds that still fetch those manifests keep verifying them. Rotating did not
break a shipped app: each app pins its own `MANIFEST_URL`, so only a build that names
`ferryx.3`, and therefore carries the new key, ever fetches a manifest the new key signed.

Check that a key file matches the fingerprint with
`openssl pkey -in <pem> -pubout -outform DER | tail -c 32 | shasum -a 256`. The test
`a_manifest_signed_with_the_release_key_verifies_with_the_shipped_key` checks a manifest that
this key signed (`src-tauri/src/browser/fixtures/engine-release/`) against the compiled-in keys,
and `stage-engine.mjs` reads the same `TRUSTED_MANIFEST_KEYS` from `engine_install.rs`. Pass
the key path as `--key` to `manifest` below.

To make a new key instead (rotation):

```bash
bun scripts/browser-engine/release-engine.mjs keygen --out "$HOME/.config/ferryx/engine-key"
```

This writes `engine-manifest.key` (PKCS#8 PEM, mode 0600) outside the repository and prints the
public key. Put the printed line into `TRUSTED_MANIFEST_KEYS` in `engine_install.rs` together
with the engine version bump that the new key will sign: an app that does not list the key
refuses the engine, and an app that pins an older engine never fetches the new manifest. Back
the private key up the same way as the updater key; never commit it, never pass it on argv in a
shared terminal log. Drop the old key one release later.

Debug builds (only) also trust a key from `FERRYX_BROWSER_ENGINE_PUBLIC_KEY`, so QA can install
an engine signed with a throwaway key from a test server set by
`FERRYX_BROWSER_ENGINE_MANIFEST_URL`.

### Per engine release

Bump `ENGINE_VERSION` (and `MANIFEST_URL`) in `engine_install.rs` and the engine crate version
together when the engine changes, then on each OS:

```bash
export ENGINE_OUT="$HOME/ferryx-releases/engine-$(date +%Y%m%d)"   # one fresh dir per release

# macOS on this Mac: Developer ID, hardened runtime, then notarize and staple.
bun scripts/browser-engine/release-engine.mjs build --out "$ENGINE_OUT" \
  --identity "Developer ID Application: Indo Yoon (5DUM8WPB4C)" \
  --notarize --notary-profile FerryxNotary

# macOS on maho-mac, which has the Developer ID identity but no FerryxNotary profile: build and
# sign there (no --notarize), copy engine-macos-aarch64.{zip,json} into $ENGINE_OUT on this Mac,
# then notarize, staple and re-record it here.
bun scripts/browser-engine/release-engine.mjs build --out "$ENGINE_OUT" \
  --identity "Developer ID Application: Indo Yoon (5DUM8WPB4C)"
bun scripts/browser-engine/release-engine.mjs notarize --dir "$ENGINE_OUT" --notary-profile FerryxNotary

# Linux x86_64 (a Linux build host): never code-signed, recorded as such.
bun scripts/browser-engine/release-engine.mjs build --out "$ENGINE_OUT"

# Windows (maho-win), with an Authenticode certificate in the user store:
bun scripts/browser-engine/release-engine.mjs build --out "$ENGINE_OUT" --signtool-cert <thumbprint>
# Without --signtool-cert the engine is built unsigned and recorded as such
# ("codeSigned": false in engine-windows-x86_64.json; `manifest` warns about it).
```

`build` runs `bundle-engine --release`, signs inside out (framework libraries, the framework,
each helper app with `entitlements/helper.plist` except the base `ferryx_engine Helper.app`,
which gets `entitlements/utility-helper.plist` (adds `disable-library-validation` so the
on-device translation service can load Google-signed TranslateKit), the outer app with
`entitlements/engine.plist`:
allow-jit and unsigned executable memory for V8, camera and microphone for pages), checks
`codesign --verify --deep --strict` and records `spctl`, zips with `ditto` (symlinks and modes
kept), and writes `engine-<platform>.zip` plus `engine-<platform>.json`. From an agent's
background session the login keychain is locked, so run `notarize` (and `build --notarize`)
through a `launchctl bootstrap gui/$(id -u)` job. Copy the Windows and Linux pairs into the
same `$ENGINE_OUT` on the Mac, then sign the manifest and check it as the app will:

```bash
bun scripts/browser-engine/release-engine.mjs manifest --dir "$ENGINE_OUT" \
  --key "$HOME/.config/ferryx/engine-key/engine-manifest.key"
bun scripts/browser-engine/release-engine.mjs verify --dir "$ENGINE_OUT" \
  --public-key "$(cat "$HOME/.config/ferryx/engine-key/engine-manifest.pub")"
# the app's own verifier, same check in Rust (on a build host, not this Mac):
cargo run --manifest-path src-tauri/Cargo.toml --example verify_engine_manifest -- \
  "$ENGINE_OUT" "$(cat "$HOME/.config/ferryx/engine-key/engine-manifest.pub")"
```

Publishing is a separate, owner-approved step. Without `--publish` the command only prints the
`gh` commands; with it, it creates the release as a draft, uploads `manifest.json`,
`manifest.json.sig` and the archives, downloads the draft and compares every byte, and only then
makes it public (`--latest=false`, so the app's updater `latest.json` is untouched). It refuses
to run under CI and fails if the release already exists (no `--clobber`).

```bash
bun scripts/browser-engine/release-engine.mjs publish --dir "$ENGINE_OUT" \
  --public-key "$(cat "$HOME/.config/ferryx/engine-key/engine-manifest.pub")" --publish
```

Published so far: `browser-engine-156.2.0-ferryx.1` and `ferryx.2` (2026-12-09, previous key)
and `ferryx.3` (2026-12-18, current key); `docs/browser/ENGINES.md` lists them.

Then install from a released app build on each OS (Settings > Browser > Chromium Engine >
Download) and open a browser tab. If a published engine is bad, publish a fixed one under a new
`ENGINE_VERSION`; users can switch back with "Use <previous>" meanwhile. Never replace assets of
a published engine release.

## Virtual microphone drivers (FerryxMic)

The Remote Desktop host exposes a "Ferryx Microphone" input device. Windows and macOS need a
driver Ferryx builds and signs; Linux needs none (the host publishes a PipeWire `Audio/Source`
node at run time, so nothing is packaged).

The bundle never carries an unsigned driver. `scripts/drivers/stage-mic-drivers.mjs` runs in the
tauri `beforeBuildCommand` and in every release driver (Windows NSIS overlay, the local macOS
build and `release-macos-prebuilt.sh`). It empties
`src-tauri/resources/drivers/<os>/payload/` (the directory `tauri.windows.conf.json` /
`tauri.macos.conf.json` bundle as `drivers/<os>/`) and copies the signed package in only when:

- `src-tauri/resources/drivers/<os>/signed/ferryxmic-signed.json` exists and lists exactly the
  files present, byte for byte (sha256);
- its `sourceTree` equals `git rev-parse HEAD:drivers/windows/FerryxMic` (Windows) or
  `HEAD:drivers/macos` (macOS), so a driver source change needs a new signing round. On macOS a
  different tree is accepted while `buildInputs` still matches: it covers all of `drivers/macos`
  except `FerryxMic/install.sh`, `FerryxMic/uninstall.sh` and `FerryxMic/tests/`, which the driver
  is not built from;
- the OS check passes: Windows `Get-AuthenticodeSignature` Valid with signer
  `CN=Microsoft Windows Hardware Compatibility Publisher` on the `.cat` and `.sys`, and the
  `.inf` and `.sys` are members of that signed catalog (`signtool verify /pa /c`); macOS
  `codesign --verify --strict --deep`, a Developer ID Application authority, the hardened runtime,
  `xcrun stapler validate` and the installer's own requirement
  (`src-tauri/src/ipc/remote_desktop_host_mic.sh verify`, which pins the signing team).

No signed package: the build logs that it omits the driver and the host shows the virtual
microphone as unavailable (`host_unsupported`). The exception is a Developer ID macOS release:
its finalize step refuses an app without the driver (local, debug and ad-hoc builds, Windows and
Linux are unaffected). A package that is present but fails any check stops the build. The signed packages are committed (they are Microsoft- or Apple-signed binaries,
not secrets); certificates, thumbprints and API secrets never are. The MSIX (Microsoft Store)
build never includes the driver: the Store edition is a viewer only and its manifest declares
`<DeviceCapability Name="microphone" />` for the viewer's microphone.

### Windows: attestation signing

Status 2026-12-21: BLOCKED. The owner has a Partner Center account but no EV code-signing
certificate, and Partner Center accepts only EV-signed attestation CABs. Until one exists every
Windows build omits the driver. Test-signing is not a substitute: never enable test-signing on
maho-win or any production host.

One-time prerequisites:

1. **EV code-signing certificate**, issued to the registered business that owns the Partner
   Center account (DigiCert, Sectigo, GlobalSign, SSL.com, Certum, ...). Since 2023 the private
   key must live on a FIPS 140-2 Level 2 hardware token or a cloud HSM; the CA verifies the
   business (registration documents, phone callback, D-U-N-S or equivalent), which takes days.
   With a token, the certificate shows up in `Cert:\CurrentUser\My` once the vendor's
   middleware (SafeNet Authentication Client, ...) is installed. With a cloud HSM, sign the CABs
   with the vendor's tool (see `-CabOnly` below).
2. **Windows Hardware Developer Program**: in Partner Center, register for the hardware program
   and associate the EV certificate (Partner Center asks you to sign a file with it).
3. **Hardware API access**: Partner Center -> Account settings -> User management -> Microsoft
   Entra applications: add an app registration with the **Manager** role and create a client
   secret (they expire; at most 24 months). Note the tenant id, client id and secret.
4. The signing machine needs the Windows SDK (signtool), the WDK (driver build) and PowerShell.

Per driver change (on the owner's Windows machine, never on CI or a shared build host):

```powershell
# 1. Build the unsigned x64 + ARM64 driver from a clean, committed checkout. Each out\<arch>\
#    gets a source-tree.txt with the source it was built from; a build of uncommitted source gets none.
powershell -File drivers\windows\FerryxMic\build.ps1

# 2. Build both attestation CABs, EV-sign them, submit them through the hardware API, wait for
#    Microsoft's signature and replace src-tauri\resources\drivers\windows\signed\.
$env:FERRYX_EV_CERT_THUMBPRINT = '<40-hex thumbprint>'   # or pass -CertThumbprint
$env:FERRYX_PC_TENANT_ID = '<tenant id>'
$env:FERRYX_PC_CLIENT_ID = '<client id>'
$env:FERRYX_PC_CLIENT_SECRET = '<secret>'                 # session only; never stored
powershell -File scripts\drivers\sign-windows-mic.ps1
```

The script refuses to start (exit 1, with the reason) when the build output is missing or for
the wrong architecture, the build, a CAB or a resumed submission has no source record or was built from
another driver tree than `HEAD`'s, `drivers/windows/FerryxMic` has uncommitted changes, no EV certificate is
selected or it is not an EV code-signing certificate with a private key, the API credentials are
missing, or it runs on CI. Microsoft typically signs within minutes; when it takes longer than
`-TimeoutMinutes` (default 180) the script prints the argument to continue polling, e.g.
`-Resume "x64:<product>:<submission>,arm64:<product>:<submission>"`; keep the quotes, because
PowerShell splits an unquoted list into separate arguments. Resume in the same checkout: the source
of each submission is recorded in `drivers\windows\FerryxMic\out\submissions\`. A failed submission
prints Partner Center's messages.

Cloud HSM or a manual upload: `sign-windows-mic.ps1 -CabOnly -CertThumbprint ...` stops after
building the CABs (`drivers\windows\FerryxMic\out\attestation\FerryxMic-{x64,arm64}.cab`); sign
them with the HSM tool, keep each `FerryxMic-<arch>.cab.source-tree.txt` beside its CAB, then
`sign-windows-mic.ps1 -SignedCabDir <dir>` checks the source record and the EV signature and submits
them. In the hardware dashboard instead: Submit new hardware, leave both test-signing
boxes unchecked, request the Windows 10 2004+ and Windows 11 signatures for the CAB's
architecture, download the signed zip when done, then place it as described above with the same
manifest (the script is the supported path).

Verify, then commit the signed package:

```powershell
$pkg = 'src-tauri\resources\drivers\windows\signed'
signtool verify /pv /kp /v "$pkg\x64\FerryxMic.cat"     # Microsoft Windows Hardware Compatibility Publisher
signtool verify /pv /kp /v "$pkg\arm64\FerryxMic.cat"
bun scripts\drivers\stage-mic-drivers.mjs --target x86_64-pc-windows-msvc
git add $pkg; git commit -m "build(rd): FerryxMic attestation-signed driver <DriverVer>"
```

Load check (todo 14): on a Windows 11 host with Memory Integrity on, install from host settings
(or `ferryx rd-host --install-mic-driver <resources>\drivers\windows\FerryxMic.inf`) and confirm
`Get-PnpDevice -Class AudioEndpoint` lists "Ferryx Microphone".

### macOS: Developer ID and notarization

Uses the same Developer ID identity and `FerryxNotary` notarytool profile as the app (see
"One-time host configuration"); run it on this Mac, which has both. The build needs cmake and the
Xcode command line tools.

```bash
scripts/drivers/build-macos-mic.sh \
  --identity "Developer ID Application: Indo Yoon (5DUM8WPB4C)" \
  --notary-profile FerryxNotary
# or sign a bundle built on the Darwin build host (scripts/drivers/build-macos-mic.sh --build-only <dir>
# there); copy FerryxMic.driver and FerryxMic.driver.source-tree.txt back into one directory:
scripts/drivers/build-macos-mic.sh --bundle <copied FerryxMic.driver> \
  --identity "Developer ID Application: Indo Yoon (5DUM8WPB4C)" --notary-profile FerryxNotary

spctl -a -vv -t install src-tauri/resources/drivers/macos/signed/FerryxMic.driver   # Notarized Developer ID
git add src-tauri/resources/drivers/macos/signed
git commit -m "build(rd): FerryxMic notarized driver <version>"
```

The script re-signs the bundle with `--options runtime --timestamp`, checks it is arm64 only,
notarizes it, staples the ticket, requires Gatekeeper's "Notarized Developer ID" assessment and
only then replaces `signed/`. It refuses a `--bundle` whose source record is missing or names another
tree than `HEAD:drivers/macos`. It refuses to run on CI. In the app the driver sits at
`Contents/Resources/drivers/macos/FerryxMic.driver`; `finalizeMacosBundle` leaves its seal
untouched (it is not re-signed) and verifies it. Host settings install it from there with the
script compiled into the app (`src-tauri/src/ipc/remote_desktop_host_mic.sh`), which moves its own
root-owned copy to `/Library/Audio/Plug-Ins/HAL/` only after `codesign --verify --strict --deep`
accepts it as Ferryx's Developer ID driver. Check a finished app without installing anything:

```bash
DRIVER="$APP/Contents/Resources/drivers/macos/FerryxMic.driver"
codesign --verify --deep --strict --verbose=2 "$APP"
bash src-tauri/src/ipc/remote_desktop_host_mic.sh verify "$DRIVER"   # the installer's own check
xcrun stapler validate "$DRIVER"
spctl -a -vv -t install "$DRIVER"                                    # Notarized Developer ID
```

### Linux

No driver and no packaging step: the host creates a PipeWire source on demand. Packages need
only PipeWire on the host (already a runtime dependency of the Remote Desktop host).

### Voice-processing build dependencies and provenance

- The WebRTC AudioProcessing Rust bindings come from the Indosaram mirror
  (https://github.com/Indosaram/webrtc-audio-processing, tag `ferryx-pin-79d84c8` keeps the pinned
  rev reachable). Return to crates.io once a release contains tonarino/webrtc-audio-processing#102
  (the condition is recorded in `crates/ferryx-rd/ferryx-rd-render/Cargo.toml`).
- Notices for webrtc-audio-processing (BSD-3-Clause plus WebRTC's PATENTS grant), abseil-cpp
  (Apache-2.0) and the driver sources (MS-PL, libASPL MIT) are in `THIRD_PARTY_NOTICES.md`.
- The host needs meson >= 0.63, ninja, `cp` and, except on Windows, the `llvm-tools` rustup
  component of the pinned toolchain. Install them with
  `scripts/provision-linux-build-host.sh` on Linux, `brew install meson ninja` on macOS and
  `python -m pip install meson ninja` on Windows, plus
  `rustup component add --toolchain <rust-toolchain.toml channel> llvm-tools`.
- cargo fetches the mirror from github.com and its `webrtc-audio-processing` submodule from
  gitlab.freedesktop.org, unless the pinned revision is already checked out under
  `$CARGO_HOME/git/checkouts`.
- abseil-cpp 20240722.0 is fetched at build time by meson's wrap from github.com and
  wrapdb.mesonbuild.com (sha256-pinned). Release hosts building with `voice-processing` need
  access to both, or a pre-seeded meson package cache: set `MESON_PACKAGE_CACHE_DIR`, in the
  environment non-interactive SSH commands get, to a directory holding
  `abseil-cpp-20240722.0.tar.gz` and `abseil-cpp_20240722.0-3_patch.zip` (the names in the
  bundled `subprojects/abseil-cpp.wrap`).
- The release preflight checks all of the above. Its abseil URLs live in
  `scripts/lib/release-platforms.mjs` (`VOICE_ABSEIL`): change them with the wrap when the pinned
  revision moves.
- Windows builds of `voice-processing` need the MSVC environment and a short
  `CARGO_TARGET_DIR` (for example `C:\t`); `ferryx-rd-render/build.rs` fails early when the bundled
  abseil path would exceed MAX_PATH.

## Checks, cleanup, and recovery

### Completion checklist

- [ ] Pull-request checks are green; no hosted workflow builds/signs/publishes releases.
- [ ] Config is credential-free and unchanged; all roots are dedicated and meet configured budgets.
- [ ] Plan tag, app version, MSIX version, source SHA, Ghostty pin, channels, and updater key are reviewed.
- [ ] The tag passes `bun scripts/release-tag-policy.mjs "$TAG"`; no published tag was deleted or moved.
- [ ] All three receipts match the plan and list only the expected artifacts.
- [ ] Developer ID signing, notarization/stapling, updater signatures, package metadata, and hashes pass.
- [ ] The macOS post-build release check passes on `Ferryx.app` and `Contents/Helpers/Ferryx Daemon.app`.
- [ ] `assemble` and `verify` pass against the production updater public key.
- [ ] The section 4b session survival gate passed for `plan.json.commitSha` on mac, linux and windows with zero FAIL and `footprint.json` present, or any `--survival-waiver` reason is printed in `survival-report.md` and the release notes.
- [ ] `SHA256SUMS`, `SHA256SUMS.minisig`, both `*.cdx.json` SBOMs and `provenance.json` are in `$RUN/publish`, and `minisign -Vm SHA256SUMS -P <pubkey>` plus `shasum -a 256 -c SHA256SUMS` pass there.
- [ ] Draft bytes and inventory are reviewed before the separate publication approval.
- [ ] `verify-remote` passes after publication.
- [ ] `assemble` printed `Store submission pending: <msixVersion>`; the MSIX was submitted per step 6 with its own approval and Partner Center result, and `bun scripts/store-listing-status.mjs` was recorded.
- [ ] Mobile store builds, if any, were built and signed locally and versionCode/build number increased.

### Failure recovery

All stages fail closed. Preserve `$RUN`, its receipts, artifacts, and logs for diagnosis. Fix the
host prerequisite or implementation defect, then either rerun a stage that is explicitly
idempotent for that untouched run or prepare a new run directory. If source, config, plan,
Ghostty pin, tag, channel selection, or any receipt-listed byte changed, abandon that run and
prepare a new one.

Never recover with `git reset --hard`, `git clean`, `git checkout`/`git restore` on shared trees,
cache wipes, recursive deletion of a shared release root, reuse of a stale output directory,
`--clobber` against an existing release, app replacement, or daemon termination. Remove only a
run directory whose exact path and ownership have been reviewed, and only after evidence is no
longer needed. If publication fails after draft creation, leave the draft private, inspect it,
and resolve or delete it through a separately reviewed GitHub action; never pretend the partial
operation succeeded.

## Production relay build

The production relay (`relay.ferryx.dev`) runs the standalone `ferryx-relay` binary. Build it with
the release profile from the repository root:

```bash
cargo build --manifest-path crates/ferryx-relay/Cargo.toml --release --bin ferryx-relay
# output: $CARGO_TARGET_DIR/release/ferryx-relay (default target/release/ferryx-relay)
```

`crates/ferryx-relay` is a standalone crate with no desktop GUI or remote desktop dependencies
(WebKitGTK, FFmpeg, PipeWire).

This replaces the earlier dev-profile build with optimization overrides
(`CARGO_PROFILE_DEV_OPT_LEVEL=3` and related settings) used for the 2026-10-22 deploy. Build on the
Linux x86_64 relay host or an equivalent builder, never in hosted CI.

Redeploying is an owner action. On the relay host, back up the running binary, install the new one,
and restart the unit; keep the existing `FERRYX_DEPLOYMENT_MODE` drop-in, without which the relay
refuses to start:

```bash
cp ~/bin/ferryx-relay ~/bin/ferryx-relay.bak-$(date +%Y%m%d-%H%M%S)
install -m 0755 "$CARGO_TARGET_DIR/release/ferryx-relay" ~/bin/ferryx-relay
sudo systemctl restart ferryx-relay
```

Verify against `relay.ferryx.dev` only: the health endpoint returns 200, and the entitlement
endpoint returns 401 without credentials. Paired daemons reconnect within their 30 s retry after
the restart.

## Relay end-to-end encryption rollout (todo 7)

Order matters. Ship the daemons and clients first, and deploy the relay last. Updated clients ask
the relay for an encrypted session (`?e2e=1`), so the relay has to be the final piece to change.

- Deploying the production relay is an owner action. Do not do it from a release run.
- The relay refuses plaintext. Old clients get 426 `E2E_REQUIRED` and must update; machines saved
  without an attach key must be added again with the account.
- Rollback is redeploying the previous relay build.
