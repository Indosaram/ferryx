# Prepares a batch gate's fresh worktree on the host so src-tauri can build there, the way the
# provisioning scripts prepare a canonical clone. POSIX sh: inlined by scripts/build-remote.sh.
#   13  batch-gate: worktree setup failed (no command ran)
#
# fx_batch_setup <canonical clone> <worktree>
fx_batch_setup() {
  [ -f "$2/src-tauri/Cargo.toml" ] && [ "${FERRYX_BATCH_SETUP:-1}" != "0" ] || return 0
  (
    # Every step is checked: set -e is ignored in a list on the left of ||.
    PATH="$PATH:$HOME/.bun/bin"
    cd "$2" || exit 1
    if [ -f .gitmodules ] && grep -q 'src-tauri/vendor/ghostty' .gitmodules; then
      path=src-tauri/vendor/ghostty
      # --reference borrows the canonical clone's objects and fetches only what it lacks.
      reference=""
      [ ! -e "$1/$path/.git" ] || reference="--reference=$1/$path"
      # A canonical clone may name a local path as the submodule URL, which git refuses for
      # submodules by default; allowed for this command only.
      if ! git -c protocol.file.allow=always submodule update --init --quiet ${reference:+"$reference"} "$path"; then
        # That clone lacks the pinned commit: start over from the URL the revision names.
        url=$(git config -f .gitmodules "submodule.$path.url")
        gitdir=$(git rev-parse --absolute-git-dir) && [ -n "$gitdir" ] || exit 1
        rm -rf "$gitdir/modules/$path" "$path" && mkdir -p "$path" || exit 1
        git -c protocol.file.allow=always -c "submodule.$path.url=$url" \
          submodule update --init --quiet "$path" || exit 1
      fi
    fi
    if [ -f scripts/fetch-ffmpeg.mjs ]; then
      sdk=src-tauri/resources/ffmpeg/sdk
      # A copy of the canonical SDK when both pin the same one; the fetch script then verifies it.
      if [ -d "$1/$sdk" ] && cmp -s "$1/src-tauri/resources/ffmpeg/pin.json" src-tauri/resources/ffmpeg/pin.json; then
        mkdir -p "$sdk" && cp -R "$1/$sdk/." "$sdk/" || exit 1
      fi
      bun scripts/fetch-ffmpeg.mjs || exit 1
    fi
    # src-tauri embeds ui/dist; it is built from this revision, never borrowed.
    if [ -f ui/package.json ]; then
      bun install --frozen-lockfile || exit 1
      bun install --cwd ui --frozen-lockfile || exit 1
      bun run --cwd ui build || exit 1
    fi
  ) >&2 || {
    echo "batch-gate: worktree setup failed (exit 13); the command did not run" >&2
    return 13
  }
}
