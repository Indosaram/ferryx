#!/bin/sh
set -eu

# Ferryx CLI One-Line Installer
# Usage:
#   curl -fsSL https://relay.ferryx.dev/install.sh | bash
#   curl -fsSL https://ferryx.dev/install.sh | bash
#   curl -fsSL https://relay.ferryx.dev/install.sh | sh -s -- --key <install key>
#
# Options:
#   --key K        install key; handed to ferryx-cli in FERRYX_INSTALL_KEY, never as an argument
#   --key-stdin    read the install key as exactly one line from stdin
#   --email E      account email hint for the approval request
#   --no-up        install the binary only; do not run "ferryx-cli up"
#   --headless     on Linux x86_64, install the thin static musl binary (no RD/hub/mail/calendar/cloud-host)
#   --json         progress goes to stderr; the last stdout line is ferryx-cli up's JSON summary
#
# Custom options via environment variables:
#   FERRYX_INSTALL_DIR : directory where binary is placed (default: ~/.local/bin or /usr/local/bin)
#   FERRYX_ORIGIN      : custom relay/download origin (default: https://relay.ferryx.dev, must be https or http on loopback)
#   FERRYX_VERSION     : numeric dotted version or 'latest' (default: latest)
#   FERRYX_INSTALL_KEY : install key (same as --key)
#   FERRYX_HEADLESS    : set to 1 to install the thin static musl binary on Linux x86_64 (same as --headless)
#
# Every downloaded binary is checked against SHA256SUMS from the same download origin;
# a source whose bytes do not match is skipped, and
# the install fails when no source matches.
#
# Exit codes: 0 installed, 1 install failure, 2 usage error or unsupported platform
# (an Intel Mac, or an architecture other than x86_64 and arm64), otherwise the exit code of "ferryx-cli up".

FERRYX_INSTALL_KEY="${FERRYX_INSTALL_KEY:-}"
# Where the Ferryx app, on a computer signed in to the account, shows a new install key.
INSTALL_KEY_PATH="Settings > Remote > Add machine > Install command"
INSTALL_EMAIL=""
INSTALL_NO_UP=0
INSTALL_JSON=0
INSTALL_KEY_STDIN=0
INSTALL_HEADLESS=0
case "${FERRYX_HEADLESS:-0}" in
  1|true|TRUE|yes|YES) INSTALL_HEADLESS=1 ;;
esac

while [ "$#" -gt 0 ]; do
  case "$1" in
    --key)
      if [ "$#" -lt 2 ] || [ -z "$2" ]; then
        echo "Error: --key needs a value. Create a key in the Ferryx app: ${INSTALL_KEY_PATH}." >&2
        exit 2
      fi
      FERRYX_INSTALL_KEY="$2"
      shift 2
      ;;
    --key=*)
      FERRYX_INSTALL_KEY="${1#--key=}"
      shift
      ;;
    --key-stdin)
      INSTALL_KEY_STDIN=1
      shift
      ;;
    --email)
      if [ "$#" -lt 2 ] || [ -z "$2" ]; then
        echo "Error: --email needs a value. Pass your Ferryx account email: --email you@example.com" >&2
        exit 2
      fi
      INSTALL_EMAIL="$2"
      shift 2
      ;;
    --email=*)
      INSTALL_EMAIL="${1#--email=}"
      shift
      ;;
    --no-up)
      INSTALL_NO_UP=1
      shift
      ;;
    --headless)
      INSTALL_HEADLESS=1
      shift
      ;;
    --json)
      INSTALL_JSON=1
      shift
      ;;
    *)
      echo "Error: unknown option '$1'. Supported: --key K, --key-stdin, --email E, --no-up, --headless, --json." >&2
      exit 2
      ;;
  esac
done

if [ "$INSTALL_KEY_STDIN" -eq 1 ]; then
  FERRYX_INSTALL_KEY=""
  # Exactly one line; a final line without a newline still counts.
  IFS= read -r FERRYX_INSTALL_KEY || true
  if [ -z "$FERRYX_INSTALL_KEY" ]; then
    echo "Error: --key-stdin found no install key on stdin." >&2
    echo "    Create a key in the Ferryx app (${INSTALL_KEY_PATH}) and pipe it in as one line." >&2
    exit 2
  fi
fi

# With --json the last stdout line belongs to "ferryx-cli up --json": every progress line of this
# script goes to stderr instead. fd 3 keeps the original stdout for that one call.
if [ "$INSTALL_JSON" -eq 1 ]; then
  exec 3>&1 1>&2
else
  exec 3>&1
fi

FERRYX_ORIGIN="${FERRYX_ORIGIN:-https://relay.ferryx.dev}"
FERRYX_VERSION="${FERRYX_VERSION:-latest}"

# Validate FERRYX_ORIGIN: must be https://... or http:// on loopback (127.0.0.1, localhost, [::1])
case "$FERRYX_ORIGIN" in
  https://*|https)
    if [ "$FERRYX_ORIGIN" = "https://" ] || [ "$FERRYX_ORIGIN" = "https" ]; then
      echo "Error: Invalid FERRYX_ORIGIN '$FERRYX_ORIGIN'. Must start with https:// or http:// on a loopback host." >&2
      exit 1
    fi
    ;;
  http://localhost|http://localhost/*|http://localhost:*|\
  http://127.0.0.1|http://127.0.0.1/*|http://127.0.0.1:*|\
  http://\[::1\]|http://\[::1\]/*|http://\[::1\]:*)
    ;;
  *)
    echo "Error: Invalid FERRYX_ORIGIN '$FERRYX_ORIGIN'. Must be https:// or http:// on a loopback host (localhost, 127.0.0.1, [::1])." >&2
    exit 1
    ;;
esac

# Match the relay's numeric dotted version grammar before constructing a URL.
case "$FERRYX_VERSION" in
  latest) ;;
  *[!0-9.]*|.*|*.|*..*)
    echo "Error: Invalid FERRYX_VERSION '$FERRYX_VERSION'. Use digits separated by dots." >&2
    exit 1
    ;;
esac

echo "==> Ferryx CLI Installer"

# 1. Detect OS
OS="$(uname -s)"
case "$OS" in
  Linux)
    PLATFORM_OS="linux"
    ;;
  Darwin)
    PLATFORM_OS="darwin"
    ;;
  *)
    echo "Error: Unsupported operating system '$OS'. Ferryx CLI supports Linux and macOS." >&2
    echo "    On Windows, run this in PowerShell instead: irm ${FERRYX_ORIGIN}/install.ps1 | iex" >&2
    exit 1
    ;;
esac

# 2. Detect Architecture
BUILD_FROM_SOURCE_URL="https://github.com/Indosaram/ferryx/blob/main/CONTRIBUTING.md#build-prerequisites"
ARCH="$(uname -m)"
case "$ARCH" in
  x86_64|amd64)
    PLATFORM_ARCH="amd64"
    ;;
  aarch64|arm64)
    PLATFORM_ARCH="arm64"
    ;;
  *)
    PLATFORM_ARCH=""
    ;;
esac
if [ -z "$PLATFORM_ARCH" ] || [ "$PLATFORM_OS:$PLATFORM_ARCH" = "darwin:amd64" ]; then
  echo "Error: ${OS} ${ARCH} has no prebuilt ferryx-cli; build from source: ${BUILD_FROM_SOURCE_URL}" >&2
  exit 2
fi

# 3. Determine download artifact name: ferryx-cli-{linux-amd64,linux-arm64,darwin-arm64}, or the thin
# static musl binary (ferryx-cli-linux-amd64-headless) on Linux amd64 when --headless /
# FERRYX_HEADLESS=1 is set or the host is musl-only (e.g. Alpine). Linux arm64 already ships as a
# static musl headless binary; Linux amd64 default and macOS arm64 keep remote desktop + FFmpeg.
HEADLESS_SELECTED=0
if [ "$PLATFORM_OS" = "linux" ] && [ "$PLATFORM_ARCH" = "amd64" ]; then
  if [ "$INSTALL_HEADLESS" -eq 1 ]; then
    ARTIFACT_NAME="ferryx-cli-linux-amd64-headless"
    HEADLESS_SELECTED=1
  elif [ -e /lib/ld-musl-x86_64.so.1 ] && [ ! -e /lib64/ld-linux-x86-64.so.2 ]; then
    echo "--> Detected musl-only Linux x86_64 host; selecting static headless binary (${PLATFORM_OS}/${PLATFORM_ARCH})"
    ARTIFACT_NAME="ferryx-cli-linux-amd64-headless"
    HEADLESS_SELECTED=1
  else
    ARTIFACT_NAME="ferryx-cli-${PLATFORM_OS}-${PLATFORM_ARCH}"
  fi
else
  ARTIFACT_NAME="ferryx-cli-${PLATFORM_OS}-${PLATFORM_ARCH}"
fi

# 4. Resolve download URLs
if [ "$HEADLESS_SELECTED" -eq 1 ]; then
  BUNDLE_ARTIFACT_NAME=""
else
  BUNDLE_ARTIFACT_NAME="${ARTIFACT_NAME}.tar.gz"
fi
VERSION_QUERY=""
if [ "$FERRYX_VERSION" != "latest" ]; then VERSION_QUERY="?version=${FERRYX_VERSION}"; fi
PRIMARY_URL="${FERRYX_ORIGIN}/download/${ARTIFACT_NAME}${VERSION_QUERY}"
SECONDARY_URL="${FERRYX_ORIGIN}/download/ferryx-cli${VERSION_QUERY}"
if [ "$FERRYX_VERSION" = "latest" ]; then
  RELEASE_BASE_URL="https://github.com/Indosaram/ferryx/releases/latest/download"
else
  RELEASE_BASE_URL="https://github.com/Indosaram/ferryx/releases/download/v${FERRYX_VERSION}"
fi

# GitHub's "latest" release is whatever was marked latest last, which a non-product release
# (a dev build, an SDK) can take over; it then carries no CLI or SHA256SUMS. When the latest
# release has no checksums, the GitHub fallback below switches to the newest stable `v*` release.
newest_stable_tag() {
  api="https://api.github.com/repos/Indosaram/ferryx/releases?per_page=30"
  if command -v curl >/dev/null 2>&1; then
    body="$(curl -fsSL "$api" 2>/dev/null)" || return 1
  elif command -v wget >/dev/null 2>&1; then
    body="$(wget -qO- "$api" 2>/dev/null)" || return 1
  else
    return 1
  fi
  # One release object per "tag_name"; keep the first one that is neither a draft nor a
  # prerelease and whose tag is a product version tag.
  printf '%s\n' "$body" | tr ',' '\n' | awk '
    /"tag_name"[[:space:]]*:/ { gsub(/.*"tag_name"[[:space:]]*:[[:space:]]*"|".*/, ""); tag = $0; draft = ""; pre = "" }
    /"draft"[[:space:]]*:/ { draft = ($0 ~ /true/) ? "true" : "false" }
    /"prerelease"[[:space:]]*:/ {
      pre = ($0 ~ /true/) ? "true" : "false"
      if (tag ~ /^v[0-9][0-9.]*$/ && draft == "false" && pre == "false") { print tag; exit }
    }'
}
# Moves the GitHub URLs from "latest" to the newest stable release. Only ever called after the
# latest release failed to provide checksums, so a healthy install makes no extra request.
use_newest_stable_release() {
  [ "$FERRYX_VERSION" = "latest" ] || return 1
  stable_tag="$(newest_stable_tag || true)"
  [ -n "$stable_tag" ] || return 1
  echo "--> GitHub's latest release has no SHA256SUMS; using the newest stable release ${stable_tag}"
  RELEASE_BASE_URL="https://github.com/Indosaram/ferryx/releases/download/${stable_tag}"
  GITHUB_URL="${RELEASE_BASE_URL}/${ARTIFACT_NAME}"
  if [ -n "$BUNDLE_ARTIFACT_NAME" ]; then
    GITHUB_BUNDLE_URL="${RELEASE_BASE_URL}/${BUNDLE_ARTIFACT_NAME}"
  else
    GITHUB_BUNDLE_URL=""
  fi
}
GITHUB_URL="${RELEASE_BASE_URL}/${ARTIFACT_NAME}"
if [ -n "$BUNDLE_ARTIFACT_NAME" ]; then
  PRIMARY_BUNDLE_URL="${FERRYX_ORIGIN}/download/${BUNDLE_ARTIFACT_NAME}${VERSION_QUERY}"
  GITHUB_BUNDLE_URL="${RELEASE_BASE_URL}/${BUNDLE_ARTIFACT_NAME}"
else
  PRIMARY_BUNDLE_URL=""
  GITHUB_BUNDLE_URL=""
fi

# 5. Temporary download location
make_tmp_dir() {
  d="$(mktemp -d 2>/dev/null || mktemp -d -t 'ferryx-install' 2>/dev/null)" || d=""
  need_fallback=0
  if [ -z "$d" ]; then
    need_fallback=1
  elif [ -z "${TMPDIR:-}" ] && command -v df >/dev/null 2>&1; then
    avail_kb="$(df -Pk "$d" 2>/dev/null | awk 'NR==2 {print $4}')" || avail_kb=""
    case "$avail_kb" in
      ''|*[!0-9]*) ;;
      *)
        # Require at least 64 MiB free in the default temp mount for the CLI archive;
        # otherwise fall back to a private temp dir under $HOME/.ferryx.
        if [ "$avail_kb" -lt 65536 ]; then
          need_fallback=1
        fi
        ;;
    esac
  fi
  if [ "$need_fallback" -eq 1 ] && [ -n "${HOME:-}" ]; then
    mkdir -p "${HOME}/.ferryx" 2>/dev/null || true
    alt="$(mktemp -d "${HOME}/.ferryx/install.XXXXXX" 2>/dev/null || TMPDIR="${HOME}/.ferryx" mktemp -d 2>/dev/null)" || alt=""
    if [ -n "$alt" ]; then
      if [ -n "$d" ]; then
        rm -rf "$d"
      fi
      printf '%s\n' "$alt"
      return 0
    fi
  fi
  [ -n "$d" ] || return 1
  printf '%s\n' "$d"
}
TMP_DIR="$(make_tmp_dir)"
TMP_BIN="${TMP_DIR}/ferryx-cli"
TMP_BUNDLE="${TMP_DIR}/ferryx-cli-bundle.tar.gz"
TMP_BUNDLE_DIR="${TMP_DIR}/bundle"
TMP_FFMPEG_DIR=""
TMP_DAEMON_APP_DIR=""
TMP_SUMS="${TMP_DIR}/SHA256SUMS"
cleanup() {
  rm -rf "$TMP_DIR"
}
trap cleanup EXIT INT TERM

# 6. Helper download function
download() (
  url="$1"
  dest="$2"
  if command -v curl >/dev/null 2>&1; then
    rc=0
    curl -fsSL "$url" -o "$dest" || rc=$?
    if [ "$rc" -eq 23 ]; then
      # Snap-confined curl can fail with exit 23 when opening -o paths directly;
      # retrying via shell stdout redirection lets the shell own the destination fd.
      rm -f "$dest"
      curl -fsSL "$url" > "$dest"
    else
      return "$rc"
    fi
  elif command -v wget >/dev/null 2>&1; then
    wget -qO "$dest" "$url"
  else
    echo "Error: Neither curl nor wget was found on your system. Install one of them, then run this installer again." >&2
    exit 1
  fi
)

# Returns 0 when the artifact is a structurally valid executable for this platform.
# Four magic bytes are not enough: a shell script with a Mach-O magic prefix, or a
# truncated file, must not be installable. 20 bytes covers e_type and e_machine.
header_hex() {
  od -An -tx1 -N20 "$1" 2>/dev/null | tr -d ' \n'
}

artifact_matches_platform() {
  candidate="$1"
  hex="$(header_hex "$candidate")"
  [ -n "$hex" ] || return 1

  field() {
    printf '%s' "$hex" | cut -c "$1-$2"
  }

  case "$PLATFORM_OS" in
    linux)
      [ "$(field 1 8)" = "7f454c46" ] || return 1
      [ "$(field 9 10)" = "02" ] || return 1
      [ "$(field 11 12)" = "01" ] || return 1
      case "$(field 33 36)" in
        0200|0300) ;;
        *) return 1 ;;
      esac
      case "$PLATFORM_ARCH:$(field 37 40)" in
        amd64:3e00|arm64:b700) ;;
        *) return 1 ;;
      esac
      ;;
    darwin)
      case "$(field 1 8)" in
        cffaedfe)
          case "$PLATFORM_ARCH:$(field 9 16)" in
            arm64:0c000001) ;;
            *) return 1 ;;
          esac
          [ "$(field 25 32)" = "02000000" ] || return 1
          ;;
        cafebabe)
          count="$(printf '%d' "0x$(field 9 16)" 2>/dev/null || echo 0)"
          [ "$count" -ge 1 ] 2>/dev/null && [ "$count" -le 8 ] 2>/dev/null || return 1
          ;;
        bebafeca)
          be="$(field 15 16)$(field 13 14)$(field 11 12)$(field 9 10)"
          count="$(printf '%d' "0x$be" 2>/dev/null || echo 0)"
          [ "$count" -ge 1 ] 2>/dev/null && [ "$count" -le 8 ] 2>/dev/null || return 1
          ;;
        *)
          return 1
          ;;
      esac
      ;;
    *)
      return 1
      ;;
  esac
}

sha256_of() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$1" | cut -d ' ' -f 1
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "$1" | cut -d ' ' -f 1
  else
    return 1
  fi
}

# Resolve checksums from the same endpoint family as each binary candidate.
fetch_checksums() {
  sums_base="$1"
  sums_query="$2"
  for sums_name in SHA256SUMS SHA256SUMS.txt; do
    if download "${sums_base}/${sums_name}${sums_query}" "$TMP_SUMS" 2>/dev/null && [ -s "$TMP_SUMS" ]; then
      if [ -n "$BUNDLE_ARTIFACT_NAME" ]; then
        EXPECTED_BUNDLE_SHA256="$(awk -v name="$BUNDLE_ARTIFACT_NAME" '$2 == name || $2 == "*" name { print tolower($1); exit }' "$TMP_SUMS")"
      else
        EXPECTED_BUNDLE_SHA256=""
      fi
      EXPECTED_SHA256="$(awk -v name="$ARTIFACT_NAME" '$2 == name || $2 == "*" name { print tolower($1); exit }' "$TMP_SUMS")"
      return 0
    fi
  done
  return 1
}
checksums_for_url() {
  case "$1" in
    https://github.com/*)
      fetch_checksums "$RELEASE_BASE_URL" "" && return 0
      use_newest_stable_release && fetch_checksums "$RELEASE_BASE_URL" ""
      ;;
    *) fetch_checksums "${FERRYX_ORIGIN}/download" "$VERSION_QUERY" ;;
  esac
}
echo "--> Downloading SHA256SUMS ..."
if ! checksums_for_url "$PRIMARY_URL" && ! checksums_for_url "$GITHUB_URL"; then
  echo "Error: could not download SHA256SUMS; refusing to install an unverified binary." >&2
  echo "    Check that this machine can reach ${FERRYX_ORIGIN} or https://github.com, then run this installer again." >&2
  exit 1
fi
INSTALL_MODE="binary"
case "$EXPECTED_BUNDLE_SHA256" in
  ????????????????????????????????????????????????????????????????)
    if command -v tar >/dev/null 2>&1; then
      INSTALL_MODE="bundle"
    fi
    ;;
esac
if [ "$INSTALL_MODE" = "binary" ]; then
  case "$EXPECTED_SHA256" in
    ????????????????????????????????????????????????????????????????) ;;
    *)
      echo "Error: SHA256SUMS from ${RELEASE_BASE_URL} has no valid entry for ${ARTIFACT_NAME}." >&2
      echo "    Set FERRYX_VERSION=<version> to one listed at https://github.com/Indosaram/ferryx/releases and retry." >&2
      exit 1
      ;;
  esac
fi
if ! sha256_of "$TMP_SUMS" >/dev/null; then
  echo "Error: neither sha256sum nor shasum was found; cannot verify the download." >&2
  echo "    Install coreutils (sha256sum) or perl (shasum), then run this installer again." >&2
  exit 1
fi

echo "--> Downloading ferryx-cli for ${PLATFORM_OS}/${PLATFORM_ARCH}..."
DOWNLOAD_SUCCESS=0
CHECKSUM_MISMATCH=0
if [ "$INSTALL_MODE" = "bundle" ]; then
  for url in "$PRIMARY_BUNDLE_URL" "$GITHUB_BUNDLE_URL"; do
    echo "    Trying $url ..."
    checksums_for_url "$url" || continue
    if download "$url" "$TMP_BUNDLE" 2>/dev/null && [ -s "$TMP_BUNDLE" ]; then
      actual_sha256="$(sha256_of "$TMP_BUNDLE" | tr 'A-F' 'a-f')"
      if [ "$actual_sha256" != "$EXPECTED_BUNDLE_SHA256" ]; then
        echo "    Skipping: SHA256 mismatch (expected ${EXPECTED_BUNDLE_SHA256}, got ${actual_sha256})"
        CHECKSUM_MISMATCH=1
        continue
      fi
      rm -rf "$TMP_BUNDLE_DIR"
      mkdir -p "$TMP_BUNDLE_DIR"
      TMP_FFMPEG_DIR=""
      TMP_DAEMON_APP_DIR=""
      if ! tar -xzf "$TMP_BUNDLE" -C "$TMP_BUNDLE_DIR" 2>/dev/null || [ ! -s "${TMP_BUNDLE_DIR}/ferryx-cli" ]; then
        echo "    Skipping: bundle archive is corrupt or missing ferryx-cli"
        continue
      fi
      if ! artifact_matches_platform "${TMP_BUNDLE_DIR}/ferryx-cli"; then
        echo "    Skipping: bundled binary is not a ${PLATFORM_OS}/${PLATFORM_ARCH} executable"
        continue
      fi
      if [ -d "${TMP_BUNDLE_DIR}/Ferryx Daemon.app" ]; then
        if [ ! -f "${TMP_BUNDLE_DIR}/Ferryx Daemon.app/Contents/MacOS/ferryx" ] || [ ! -f "${TMP_BUNDLE_DIR}/Ferryx Daemon.app/Contents/Info.plist" ]; then
          echo "    Skipping: bundle archive contains an incomplete Ferryx Daemon.app"
          continue
        fi
        TMP_DAEMON_APP_DIR="${TMP_BUNDLE_DIR}/Ferryx Daemon.app"
      fi
      echo "    SHA256 verified: ${actual_sha256}"
      TMP_BIN="${TMP_BUNDLE_DIR}/ferryx-cli"
      if [ -d "${TMP_BUNDLE_DIR}/ffmpeg" ]; then
        TMP_FFMPEG_DIR="${TMP_BUNDLE_DIR}/ffmpeg"
      fi
      DOWNLOAD_SUCCESS=1
      break
    fi
  done
  if [ "$DOWNLOAD_SUCCESS" -ne 1 ]; then
    INSTALL_MODE="binary"
  fi
fi

if [ "$INSTALL_MODE" = "binary" ] && [ "$DOWNLOAD_SUCCESS" -ne 1 ]; then
  if [ "$HEADLESS_SELECTED" -eq 1 ]; then
    set -- "$PRIMARY_URL" "$GITHUB_URL"
  else
    set -- "$PRIMARY_URL" "$SECONDARY_URL" "$GITHUB_URL"
  fi
  for url in "$@"; do
    echo "    Trying $url ..."
    checksums_for_url "$url" || continue
    if download "$url" "$TMP_BIN" 2>/dev/null && [ -s "$TMP_BIN" ]; then
      if ! artifact_matches_platform "$TMP_BIN"; then
        echo "    Skipping: artifact is not a ${PLATFORM_OS}/${PLATFORM_ARCH} executable"
        continue
      fi
      actual_sha256="$(sha256_of "$TMP_BIN" | tr 'A-F' 'a-f')"
      if [ "$actual_sha256" != "$EXPECTED_SHA256" ]; then
        echo "    Skipping: SHA256 mismatch (expected ${EXPECTED_SHA256}, got ${actual_sha256})"
        CHECKSUM_MISMATCH=1
        continue
      fi
      echo "    SHA256 verified: ${actual_sha256}"
      DOWNLOAD_SUCCESS=1
      break
    fi
  done
fi

if [ "$DOWNLOAD_SUCCESS" -ne 1 ]; then
  if [ "$CHECKSUM_MISMATCH" -eq 1 ]; then
    echo "Error: no downloaded ferryx-cli matched the SHA256SUMS of the release (${ARTIFACT_NAME})." >&2
    echo "    Run this installer again. If it repeats, report it at https://github.com/Indosaram/ferryx/issues and do not install the file by hand." >&2
    exit 1
  fi
  if [ "$HEADLESS_SELECTED" -eq 1 ]; then
    echo "Error: Failed to download ferryx-cli (${ARTIFACT_NAME}) from ${PRIMARY_URL} or ${GITHUB_URL}." >&2
  else
    echo "Error: Failed to download ferryx-cli (${ARTIFACT_NAME}) from ${PRIMARY_URL}, ${SECONDARY_URL} or ${GITHUB_URL}." >&2
  fi
  echo "       Set FERRYX_ORIGIN=<relay origin> or FERRYX_VERSION=<version> and retry." >&2
  exit 1
fi

# 7. Confirm the accepted artifact matches this platform (the loop above already filtered;
#    this is the authoritative gate and names the detected magic on failure).
if ! artifact_matches_platform "$TMP_BIN"; then
  echo "Error: no downloadable artifact matched ${PLATFORM_OS}/${PLATFORM_ARCH}." >&2
  echo "Detected header bytes: $(header_hex "$TMP_BIN")" >&2
  echo "    Set FERRYX_VERSION=<version> and retry, or build from source: ${BUILD_FROM_SOURCE_URL}" >&2
  exit 1
fi

# 8. Determine installation directory
if [ -n "${FERRYX_INSTALL_DIR:-}" ]; then
  TARGET_DIR="$FERRYX_INSTALL_DIR"
elif [ "$(id -u)" -eq 0 ]; then
  TARGET_DIR="/usr/local/bin"
else
  TARGET_DIR="${HOME}/.local/bin"
fi

if ! mkdir -p "$TARGET_DIR"; then
  echo "Error: cannot create ${TARGET_DIR}. Set FERRYX_INSTALL_DIR=<writable directory> and retry." >&2
  exit 1
fi
TARGET_BIN="${TARGET_DIR}/ferryx-cli"
STAGED_BIN="${TARGET_BIN}.new"

chmod +x "$TMP_BIN"

# 9. Verify the candidate can execute BEFORE it replaces anything. A payload that cannot
# run here must leave any existing installation byte-for-byte untouched.
set +e
"$TMP_BIN" --help >/dev/null 2>&1
verify_status=$?
set -e
case "$verify_status" in
  126|127)
    echo "Error: downloaded binary cannot execute on this platform (exit ${verify_status})." >&2
    echo "    Existing installation, if any, was left untouched." >&2
    if [ "$PLATFORM_OS:$PLATFORM_ARCH" = "linux:amd64" ] && [ "$HEADLESS_SELECTED" -eq 0 ]; then
      echo "    Run this installer again with --headless: that build needs no system libraries." >&2
    else
      echo "    Build from source instead: ${BUILD_FROM_SOURCE_URL}" >&2
    fi
    exit 1
    ;;
esac

# 10. Install atomically: stage runtime libraries, daemon bundle, and binary beside the target, then rename.
if [ -n "$TMP_FFMPEG_DIR" ] && [ -d "$TMP_FFMPEG_DIR" ]; then
  TARGET_FFMPEG="${TARGET_DIR}/ffmpeg"
  STAGED_FFMPEG="${TARGET_FFMPEG}.new"
  rm -rf "$STAGED_FFMPEG"
  mkdir -p "$STAGED_FFMPEG"
  cp -R "${TMP_FFMPEG_DIR}/." "$STAGED_FFMPEG/"
  rm -rf "$TARGET_FFMPEG"
  mv -f "$STAGED_FFMPEG" "$TARGET_FFMPEG"
fi
TARGET_DAEMON_APP="${TARGET_DIR}/Ferryx Daemon.app"
if [ -n "$TMP_DAEMON_APP_DIR" ] && [ -d "$TMP_DAEMON_APP_DIR" ]; then
  STAGED_DAEMON_APP="${TARGET_DAEMON_APP}.new"
  rm -rf "$STAGED_DAEMON_APP"
  if command -v ditto >/dev/null 2>&1; then
    ditto "$TMP_DAEMON_APP_DIR" "$STAGED_DAEMON_APP"
  else
    cp -Rp "$TMP_DAEMON_APP_DIR" "$STAGED_DAEMON_APP"
  fi
  rm -rf "$TARGET_DAEMON_APP"
  mv -f "$STAGED_DAEMON_APP" "$TARGET_DAEMON_APP"
else
  # Remove any stale daemon bundle left by an earlier archive install so a newer bare binary
  # cannot accidentally stage an older Ferryx Daemon.app.
  rm -rf "$TARGET_DAEMON_APP"
fi
rm -f "$STAGED_BIN"
if ! install -m 0755 "$TMP_BIN" "$STAGED_BIN"; then
  rm -f "$STAGED_BIN"
  echo "Error: cannot write to ${TARGET_DIR}. Set FERRYX_INSTALL_DIR=<writable directory> and retry." >&2
  exit 1
fi
mv -f "$STAGED_BIN" "$TARGET_BIN"

echo "==> Successfully installed ferryx-cli to ${TARGET_BIN}"
echo "    Verified: ${TARGET_BIN} executes (--help exit ${verify_status})."

# 11. Check PATH
case ":$PATH:" in
  *":$TARGET_DIR:"*) ;;
  *)
    echo ""
    echo "Notice: ${TARGET_DIR} is not in your PATH."
    echo "To run ferryx-cli directly, add it to your PATH:"
    echo "  export PATH=\"${TARGET_DIR}:\$PATH\""
    ;;
esac

print_next_step() {
  next_email="${INSTALL_EMAIL:-<your account email>}"
  cat <<EOF

Next step: link this machine to your Ferryx account and start its daemon. Use one of these,
all of which work over SSH without a display:

  1. Approve from an email link (any phone or computer, no Ferryx app needed):
       ${TARGET_BIN} account login --email ${next_email} --origin ${FERRYX_ORIGIN}
       ${TARGET_BIN} up --origin ${FERRYX_ORIGIN}
     The first command waits while you open the link in the email; the second starts the daemon.

  2. Approve in the Ferryx app, on a computer signed in to the same account:
       ${TARGET_BIN} up --origin ${FERRYX_ORIGIN}
     It prints a code. Within 15 minutes, enter it in
     Settings > Remote > Add machine > Approve a machine.

  3. Use an install key, with nobody to approve (scripts, cloud-init, CI):
       FERRYX_INSTALL_KEY=<key> ${TARGET_BIN} up --key-env --origin ${FERRYX_ORIGIN}
     Copy the key from the command shown in the Ferryx app under
     ${INSTALL_KEY_PATH}.

EOF
}

# 12. Link this machine and keep its daemon running.
if [ "$INSTALL_NO_UP" -eq 1 ]; then
  print_next_step
  exit 0
fi

if [ -z "$FERRYX_INSTALL_KEY" ] && [ -z "$INSTALL_EMAIL" ] && [ ! -t 2 ]; then
  # No key, no email hint and nobody watching stderr: the approval link would go unseen.
  # stdin is not checked because "curl ... | sh" always pipes the script into stdin.
  echo "ferryx-cli is installed, but this machine is not linked to an account yet: no install key was given and no terminal is attached to show an approval code, so 'ferryx-cli up' was skipped." >&2
  print_next_step
  exit 0
fi

set -- --origin "$FERRYX_ORIGIN"
if [ -n "$FERRYX_INSTALL_KEY" ]; then
  set -- --key-env "$@"
fi
if [ -n "$INSTALL_EMAIL" ]; then
  set -- "$@" --email "$INSTALL_EMAIL"
fi
if [ "$INSTALL_JSON" -eq 1 ]; then
  set -- "$@" --json
fi

echo "--> Running: ferryx-cli up $*"
INSTALL_USED_KEY=0
set +e
if [ -n "$FERRYX_INSTALL_KEY" ]; then
  INSTALL_USED_KEY=1
  # The key travels in the environment of this one call only, never in argv.
  export FERRYX_INSTALL_KEY
  # 3>&- keeps the saved stdout away from the detached daemon "up" may start; an inherited
  # copy would hold an SSH session's stdout open until the session times out.
  "$TARGET_BIN" up "$@" </dev/null 1>&3 3>&-
  up_status=$?
  unset FERRYX_INSTALL_KEY
else
  unset FERRYX_INSTALL_KEY
  "$TARGET_BIN" up "$@" </dev/null 1>&3 3>&-
  up_status=$?
fi
set -e

if [ "$up_status" -ne 0 ]; then
  up_rerun="${TARGET_BIN} up --origin ${FERRYX_ORIGIN}"
  if [ "$INSTALL_USED_KEY" -eq 1 ]; then
    up_rerun="FERRYX_INSTALL_KEY=<key> ${TARGET_BIN} up --key-env --origin ${FERRYX_ORIGIN}"
  elif [ -n "$INSTALL_EMAIL" ]; then
    up_rerun="${up_rerun} --email ${INSTALL_EMAIL}"
  fi
  case "$up_status" in
    2)
      up_reason="usage error"
      up_action="Check the options with '${TARGET_BIN} up --help'."
      ;;
    3)
      up_reason="the install key was already used, expired, or is invalid"
      up_action="Create a new key in the Ferryx app: ${INSTALL_KEY_PATH}."
      ;;
    4)
      up_reason="the account owner denied this machine"
      up_action="If that was a mistake, request a new code and have the owner approve it in the Ferryx app under Settings > Remote."
      ;;
    5)
      up_reason="the approval request expired"
      up_action="Request a new code and approve it within 15 minutes in the Ferryx app: Settings > Remote > Add machine > Approve a machine."
      ;;
    6)
      up_reason="the account's plan limit was reached or its remote access is suspended"
      up_action="At the machine limit, free a slot on a computer already in the account: open Settings > Remote in the Ferryx app and choose 'Remove from account' on a machine you no longer use, or run 'ferryx-cli account machines' and 'ferryx-cli account machines remove <id>'. For plans and suspended access, see https://ferryx.dev/docs/pricing/."
      ;;
    *)
      up_reason="see the error above"
      up_action="Fix the error above first."
      ;;
  esac
  echo "Error: ferryx-cli up failed (exit ${up_status}): ${up_reason}." >&2
  echo "    ${up_action}" >&2
  echo "    ferryx-cli stays installed. Then run: ${up_rerun}" >&2
  exit "$up_status"
fi
