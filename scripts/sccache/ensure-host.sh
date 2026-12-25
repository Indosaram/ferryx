# Makes sure this build host compiles through the Ferryx sccache setup (POSIX sh; Linux, macOS,
# Windows Git Bash). scripts/build-remote.sh sends it to the host before every command, preceded
# by `fx_scc_payload=<base64 tar.gz>` holding install-host.sh, sccache-wrap and s3.toml from the
# Mac's checkout, plus the Mac's s3.env (the R2 bucket token) when it has one. It never prints it.
#
# install-host.sh runs only when something is missing or stale: the sccache binary, the wrapper,
# s3.toml or s3.env differing from the payload, or cargo's config.toml not naming the wrapper.
# A host keeps its own s3.env only when the payload carries none. A replaced s3.env stops the
# S3-mode cache server, which would otherwise keep serving the settings it started with.
# Then the cache server has to answer --show-stats. The last line is __FERRYX_SCCACHE_READY__
# on success; any failure prints __FERRYX_SCCACHE_FAILED__ and exits 6, so a host never builds
# uncached because its setup broke. (sccache-wrap's own fail-open on an S3 outage is unchanged.)
fx_scc_fail() {
  echo "sccache-setup: $*" >&2
  echo "__FERRYX_SCCACHE_FAILED__"
  exit 6
}
fx_scc_dir=$HOME/.local/share/sccache/0.21.0
fx_scc_wrap=$HOME/.local/bin/sccache-wrap
fx_scc_cfg=$HOME/.config/sccache
fx_scc_conf=${CARGO_HOME:-$HOME/.cargo}/config.toml
case "$(uname -s)" in
  MINGW*|MSYS*|CYGWIN*) fx_scc_bin=$fx_scc_dir/sccache.exe
    fx_scc_rw=$(cygpath -m "$fx_scc_bin") || fx_scc_fail "cygpath is missing" ;;
  *) fx_scc_bin=$fx_scc_dir/sccache; fx_scc_rw=$fx_scc_wrap ;;
esac
[ -n "${fx_scc_payload:-}" ] || fx_scc_fail "no payload"
fx_scc_stage=$(mktemp -d 2>/dev/null) || fx_scc_fail "mktemp failed"
trap 'rm -rf "$fx_scc_stage"' EXIT
printf '%s' "$fx_scc_payload" | base64 -d 2>/dev/null | tar -xzf - -C "$fx_scc_stage" \
  || fx_scc_fail "could not unpack the payload"
fx_scc_why=
[ -x "$fx_scc_bin" ] || fx_scc_why="$fx_scc_why binary"
cmp -s "$fx_scc_stage/sccache-wrap" "$fx_scc_wrap" || fx_scc_why="$fx_scc_why wrapper"
cmp -s "$fx_scc_stage/s3.toml" "$fx_scc_cfg/s3.toml" || fx_scc_why="$fx_scc_why s3.toml"
grep -q "^rustc-wrapper *= *\"$fx_scc_rw\"" "$fx_scc_conf" 2>/dev/null || fx_scc_why="$fx_scc_why cargo-config"
fx_scc_newenv=0
if [ -f "$fx_scc_stage/s3.env" ] && ! cmp -s "$fx_scc_stage/s3.env" "$fx_scc_cfg/s3.env"; then
  fx_scc_why="$fx_scc_why s3.env"; fx_scc_newenv=1
fi
if [ -n "$fx_scc_why" ]; then
  echo "sccache-setup: installing (missing or stale:$fx_scc_why)" >&2
  FERRYX_SCCACHE_PROBE=0 sh "$fx_scc_stage/install-host.sh" >"$fx_scc_stage/install.log" 2>&1 || {
    tail -20 "$fx_scc_stage/install.log" | grep -v -i -e secret -e key_id >&2
    fx_scc_fail "install-host.sh failed"
  }
  [ "$fx_scc_newenv" = 0 ] || FERRYX_SCCACHE_MODE=s3 sh "$fx_scc_wrap" --stop-server >/dev/null 2>&1 || true
fi
# Every checkout on this host shares $fx_scc_wrap and any of them may replace it while this run
# compiles (an older one puts back a /bin/sh wrapper, which drops CARGO_BIN_EXE_<name>). The run
# compiles through its own copy, named by its content.
fx_scc_pin=$fx_scc_dir/wrap-$(cksum <"$fx_scc_stage/sccache-wrap" | tr ' ' -)/sccache-wrap
if [ ! -x "$fx_scc_pin" ]; then
  mkdir -p "${fx_scc_pin%/*}" && cp "$fx_scc_stage/sccache-wrap" "$fx_scc_pin.$$" \
    && chmod +x "$fx_scc_pin.$$" && mv -f "$fx_scc_pin.$$" "$fx_scc_pin" \
    || fx_scc_fail "could not copy the wrapper for this run"
fi
# The wrapper decides S3 or local disk itself; ask it, then make sure that server answers.
fx_scc_env=$(sh "$fx_scc_wrap" --fx-env) || fx_scc_fail "sccache-wrap --fx-env failed"
eval "$fx_scc_env"
if command -v timeout >/dev/null 2>&1; then fx_scc_to="timeout 60"; else fx_scc_to=; fi
fx_scc_stats=$($fx_scc_to sh "$fx_scc_wrap" --show-stats 2>&1) \
  || { printf '%s\n' "$fx_scc_stats" | tail -5 >&2; fx_scc_fail "the sccache server did not answer"; }
printf '%s\n' "$fx_scc_stats" | grep -E '^Cache location' | sed 's/^/sccache-setup: /' >&2
[ -f "$fx_scc_cfg/s3.env" ] || echo "sccache-setup: no s3.env on this host; using the local disk cache only" >&2
if [ "$(uname -s)" = "Linux" ] && [ -f "$fx_scc_stage/ferryx-disk-janitor.sh" ] && [ -f "$fx_scc_stage/install-disk-janitor.sh" ]; then
  fx_j_canon=${FERRYX_CANONICAL_ROOT:-$HOME/code/ferryx}
  [ -d "$fx_j_canon" ] || [ ! -d "$HOME/code/project/ferryx" ] || fx_j_canon=$HOME/code/project/ferryx
  fx_j_wt=${FERRYX_WORKTREE_ROOT:-$(dirname "$fx_j_canon")/ferryx-wt}
  if ! sh "$fx_scc_stage/install-disk-janitor.sh" "$fx_scc_stage/ferryx-disk-janitor.sh" "$fx_j_canon" "$fx_j_wt" "$fx_j_wt/.target" >&2; then
    echo "sccache-setup: warning: disk janitor installer failed; continuing build" >&2
  fi
fi
# A host that has the build lock keeps it: a rustup self-update puts its own cargo link back.
if [ -e "$HOME/.local/bin/ferryx-build-lock" ] && [ -f "$fx_scc_stage/cargo-host-lock.pl" ]; then
  perl "$fx_scc_stage/cargo-host-lock.pl" install >&2 || fx_scc_fail "the build lock could not be refreshed"
fi
echo "__FERRYX_SCCACHE_READY__"
