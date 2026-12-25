# Prepended by scripts/build-remote.sh to every remote command, after ensure-host.sh has set the
# host up (POSIX sh: the relay path runs /bin/sh). It exports what `sccache-wrap --fx-env` names,
# so the command compiles through sccache even when a shell or config elsewhere sets
# RUSTC_WRAPPER/CARGO_BUILD_RUSTC_WRAPPER, and refuses to run (exit 6) when the wrapper is gone.
# build-remote.sh appends `fx_scc_report "$?"` after the command: it prints what this run asked
# of the cache server and exits with the command's own status.
# This run's own copy of the wrapper (ensure-host.sh), which no other checkout on the host
# replaces; build-remote.sh sets fx_scc_sum.
fx_scc_wrap=$HOME/.local/share/sccache/0.21.0/wrap-${fx_scc_sum:-none}/sccache-wrap
[ -f "$fx_scc_wrap" ] || fx_scc_wrap=$HOME/.local/bin/sccache-wrap
if ! fx_scc_env=$(sh "$fx_scc_wrap" --fx-env 2>&1); then
  printf '%s\n' "$fx_scc_env" >&2
  echo "build-remote: sccache is not set up on this host ($fx_scc_wrap); refusing to build uncached" >&2
  exit 6
fi
eval "$fx_scc_env"
unset CARGO_BUILD_RUSTC_WRAPPER fx_scc_env
fx_scc_counts() {
  sh "$fx_scc_wrap" --show-stats 2>/dev/null | awk '
    /^Compile requests[ \t]+[0-9]+$/ { r = $NF }
    /^Cache hits[ \t]+[0-9]+$/ { h = $NF }
    /^Cache misses[ \t]+[0-9]+$/ { m = $NF }
    /^Cache location/ { sub(/^Cache location[ \t]+/, ""); l = $0 }
    END { printf "%d %d %d %s\n", r, h, m, l }'
}
fx_scc_before=$(fx_scc_counts)
fx_scc_report() {
  fx_scc_rc=$1
  set -- $fx_scc_before
  fx_scc_r0=${1:-0} fx_scc_h0=${2:-0} fx_scc_m0=${3:-0}
  set -- $(fx_scc_counts)
  fx_scc_r1=${1:-0} fx_scc_h1=${2:-0} fx_scc_m1=${3:-0}
  shift 3 2>/dev/null
  echo "build-remote: sccache: $((fx_scc_r1 - fx_scc_r0)) compile requests, $((fx_scc_h1 - fx_scc_h0)) hits, $((fx_scc_m1 - fx_scc_m0)) misses during this run (server totals $fx_scc_r1/$fx_scc_h1/$fx_scc_m1)" >&2
  echo "build-remote: sccache: Cache location ${*:-unknown}" >&2
  case "$*" in
    s3,*|*S3*) ;;
    *) [ ! -f "$HOME/.config/sccache/s3.env" ] \
      || echo "build-remote: WARNING: this host is configured for the shared S3 cache but compiled against the local disk cache (S3 endpoint unreachable); other hosts cannot reuse these results" >&2 ;;
  esac
  exit "$fx_scc_rc"
}
