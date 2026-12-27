#!/usr/bin/env bash
# Builds ferryx-relay and ferryx-cli of the revision relay_mixed_versions runs this build against, in a
# worktree of their own at DIR, and prints the directory that holds them as the last line.
#
# Usage: scripts/relay-base-programs.sh DIR
#
# The caller removes the worktree; a build that fails removes it here.
set -euo pipefail
# The relay and daemons started here must not see this machine's own Ferryx settings.
fx_lib=$(cd "$(dirname "$0")/lib" && pwd)
. "$fx_lib/test-env.sh"
eval "$(fx_scrub_script "$fx_lib/test-inputs.txt")"

BASE_REVISION=b0ef0fb3aab55ca621ca56196a0b3c40141e5061

[ $# -eq 1 ] || { echo "usage: $0 DIR" >&2; exit 2; }
root=$(cd "$(dirname "$0")/.." && pwd)
base=$1
git -C "$root" cat-file -e "$BASE_REVISION^{commit}" 2>/dev/null \
  || git -C "$root" fetch --depth 1 origin "$BASE_REVISION" >&2
git -C "$root" worktree add --detach "$base" "$BASE_REVISION" >&2
trap 'git -C "$root" worktree remove --force "$base" >&2 || true' EXIT
base=$(cd "$base" && pwd)
git -C "$base" submodule update --init --recursive --depth 1 >&2
export CARGO_TARGET_DIR=$base/target
# Debug information would take several GB.
export CARGO_PROFILE_DEV_DEBUG=0
if [ -f "$base/crates/ferryx-relay/Cargo.toml" ]; then
  (cd "$base" && cargo build --manifest-path src-tauri/Cargo.toml --no-default-features --bin ferryx-cli) >&2
  (cd "$base" && cargo build --manifest-path crates/ferryx-relay/Cargo.toml --bin ferryx-relay) >&2
else
  (cd "$base" && cargo build --manifest-path src-tauri/Cargo.toml --no-default-features \
    --features server --bin ferryx-relay --bin ferryx-cli) >&2
fi
trap - EXIT
echo "$base/target/${CARGO_BUILD_TARGET:+$CARGO_BUILD_TARGET/}debug"
