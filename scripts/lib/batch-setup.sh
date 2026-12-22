# Prepares a batch gate's fresh worktree on the host so src-tauri can build there, the way the
# provisioning scripts prepare a canonical clone. POSIX sh: inlined by scripts/build-remote.sh.
#   13  batch-gate: worktree setup failed (no command ran)
#
# fx_batch_setup <canonical clone> <worktree>
fx_batch_setup() {
  [ -f "$2/src-tauri/Cargo.toml" ] && [ "${FERRYX_BATCH_SETUP:-1}" != "0" ] || return 0
  (
    set -e
    PATH="$PATH:$HOME/.bun/bin"
    cd "$2"
    if [ -f .gitmodules ] && grep -q 'src-tauri/vendor/ghostty' .gitmodules; then
      # --reference borrows the canonical clone's objects and fetches only what it lacks.
      if [ -e "$1/src-tauri/vendor/ghostty/.git" ]; then
        git submodule update --init --quiet --reference "$1/src-tauri/vendor/ghostty" src-tauri/vendor/ghostty
      else
        git submodule update --init --quiet src-tauri/vendor/ghostty
      fi
    fi
    if [ -f scripts/fetch-ffmpeg.mjs ]; then
      sdk=src-tauri/resources/ffmpeg/sdk
      # A copy of the canonical SDK when both pin the same one; the fetch script then verifies it.
      if [ -d "$1/$sdk" ] && cmp -s "$1/src-tauri/resources/ffmpeg/pin.json" src-tauri/resources/ffmpeg/pin.json; then
        mkdir -p "$sdk"
        cp -R "$1/$sdk/." "$sdk/"
      fi
      bun scripts/fetch-ffmpeg.mjs
    fi
    # src-tauri embeds ui/dist; it is built from this revision, never borrowed.
    if [ -f ui/package.json ]; then
      bun install --frozen-lockfile
      bun install --cwd ui --frozen-lockfile
      bun run --cwd ui build
    fi
  ) >&2 || {
    echo "batch-gate: worktree setup failed (exit 13); the command did not run" >&2
    return 13
  }
}
