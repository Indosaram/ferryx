# Prepended by build-remote.sh to every remote command (POSIX sh: the relay path runs /bin/sh).
#
# All worktrees on a build host share one cargo target, and cargo never deletes an artifact:
# every revision, worktree path and feature set adds a new hash directory beside the old ones.
# Before each run this drops the hash directories and incremental sessions nobody has written
# for FERRYX_TARGET_KEEP_HOURS (default 48).
#
# It prunes only while no cargo process is alive on the host, and only while holding the
# profile's .cargo-lock, the flock cargo takes while it compiles. The lock alone is not enough:
# cargo drops it once `cargo test` starts running test binaries, which may be old reused ones.
# Only the build-dir layout's build/<pkg>/<16 hex>/ directories are matched: in the older
# layout build/ holds build-script outputs that fingerprints still point at.
# Hosts without flock or pgrep (Windows Git Bash, macOS) are left alone.
fx_prune_target=${FERRYX_SHARED_TARGET:-$HOME/code/ferryx-wt/.target}
if [ -d "$fx_prune_target" ] && command -v flock >/dev/null 2>&1 && command -v pgrep >/dev/null 2>&1; then
  if pgrep -x cargo >/dev/null 2>&1; then
    echo "build-remote: cargo is running on this host; shared target not pruned" >&2
  else
    for fx_prune_lock in "$fx_prune_target"/*/.cargo-lock; do
      [ -f "$fx_prune_lock" ] || continue
      flock -n "$fx_prune_lock" sh -c '
        find "$1/build" -mindepth 2 -maxdepth 2 -type d \
          -name "[0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f]" \
          -mmin +"$2" -exec rm -rf {} + 2>/dev/null
        find "$1/incremental" -mindepth 1 -maxdepth 1 -type d -mmin +"$2" -exec rm -rf {} + 2>/dev/null
        find "$1/deps" -mindepth 1 -maxdepth 1 -type f -mmin +"$2" -exec rm -f {} + 2>/dev/null
        true' fx-prune "${fx_prune_lock%/.cargo-lock}" "$(( ${FERRYX_TARGET_KEEP_HOURS:-48} * 60 ))" \
        || echo "build-remote: ${fx_prune_lock%/.cargo-lock} is in use; not pruned" >&2
    done
  fi
fi
unset fx_prune_target fx_prune_lock
