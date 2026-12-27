# Prepares a batch gate's fresh worktree on the host so src-tauri can build there, the way the
# provisioning scripts prepare a canonical clone. POSIX sh: inlined by scripts/build-remote.sh
# and, for fx_submodule_checkout, by scripts/test-fleet/fleet.mjs.
#   13  batch-gate: worktree setup failed (no command ran)
#
# fx_submodule_checkout <canonical clone> <path>: checks out one submodule of the worktree the
# shell is in.
fx_submodule_checkout() {
  # --reference borrows the canonical clone's objects and fetches only what it lacks. git
  # refuses a shallow reference, which is what a freshly provisioned clone has.
  reference=""
  if [ -e "$1/$2/.git" ] && [ "$(git -C "$1/$2" rev-parse --is-shallow-repository)" = false ]; then
    reference="--reference=$1/$2"
  fi
  # A canonical clone may name a local path as the submodule URL, which git refuses for
  # submodules by default; allowed for this command only.
  git -c protocol.file.allow=always submodule update --init --recursive --depth 1 --quiet ${reference:+"$reference"} "$2" && return 0
  # That clone lacks the pinned commit: start over from the URL the revision names.
  url=$(git config -f .gitmodules "submodule.$2.url")
  gitdir=$(git rev-parse --absolute-git-dir) && [ -n "$gitdir" ] || return 1
  rm -rf "$gitdir/modules/$2" "$2" && mkdir -p "$2" || return 1
  git -c protocol.file.allow=always -c "submodule.$2.url=$url" \
    submodule update --init --recursive --depth 1 --quiet "$2"
}

# fx_batch_setup <canonical clone> <worktree>
fx_batch_setup() {
  [ -f "$2/src-tauri/Cargo.toml" ] && [ "${FERRYX_BATCH_SETUP:-1}" != "0" ] || return 0
  (
    # Every step is checked: set -e is ignored in a list on the left of ||.
    PATH="$PATH:$HOME/.bun/bin"
    cd "$2" || exit 1
    [ ! -f scripts/sccache/ci-profile.sh ] || sh scripts/sccache/ci-profile.sh || exit 1
    if [ -f .gitmodules ] && grep -q 'src-tauri/vendor/ghostty' .gitmodules; then
      fx_submodule_checkout "$1" src-tauri/vendor/ghostty || exit 1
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
      if [ "${FERRYX_BATCH_SKIP_UI:-0}" != "1" ]; then
        bun install --frozen-lockfile || exit 1
        bun install --cwd ui --frozen-lockfile || exit 1
        bun run --cwd ui build || exit 1
      elif [ "${FERRYX_BATCH_ROOT_BUN:-0}" = "1" ]; then
        bun install --frozen-lockfile || exit 1
      fi
    fi
  ) >&2 || {
    echo "batch-gate: worktree setup failed (exit 13); the command did not run" >&2
    return 13
  }
}
