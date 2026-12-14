# shellcheck shell=bash
# Host-wide lock on a shared cargo target directory. Sourced by scripts/release-macos-prebuilt.sh
# and inlined into the generated Linux and macOS release build scripts (release-platforms.mjs).
#
# Cargo's build-directory lock serializes cargo invocations only. A release also writes into the
# target between them and copies its outputs out afterwards, so two releases on one host must not
# share the target from their first compile to their last copy-out. The lock is a directory
# (mkdir is atomic on every POSIX filesystem, and macOS has no flock(1)) holding the owner's pid.
# The caller releases it from its EXIT trap; a lock whose owner is gone is reclaimed.

ferryx_cargo_target_lock=""

# Succeeds when <lock> exists and its owner is gone: a recorded pid that no longer runs, or no pid
# a minute after the mkdir (an owner killed between its mkdir and its pid write).
ferryx_cargo_target_lock_stale() {
  local owner
  [ -d "$1" ] || return 1
  owner=$(cat "$1/pid" 2>/dev/null || true)
  if [ -n "$owner" ]; then
    # `ps -p`, not `kill -0`: kill answers EPERM for another account's live process.
    if ps -p "$owner" >/dev/null 2>&1; then return 1; fi
    return 0
  fi
  if [ -n "$(find "$1" -maxdepth 0 -mmin +1 2>/dev/null)" ]; then return 0; fi
  return 1
}

# Removes a stale <lock> under the <lock>.reclaim guard, so two releases reclaiming the same dead
# owner cannot remove a lock one of them has just taken. Fails when another release holds the guard.
ferryx_reclaim_cargo_target_lock() {
  mkdir "$1.reclaim" 2>/dev/null || return 1
  if ferryx_cargo_target_lock_stale "$1"; then rm -rf "$1"; fi
  rmdir "$1.reclaim"
}

# ferryx_lock_cargo_target <lock-dir> <wait-seconds>: takes the lock, waiting at most
# <wait-seconds> for another release to release it (logging every 5 minutes), then fails; `0` fails
# at once when the lock is held. Never shares: unlike the foreign-build wait, it does not give up
# and compile anyway.
ferryx_lock_cargo_target() {
  local lock=$1 cap=$2 start waited logged=-1
  mkdir -p "$(dirname "$lock")"
  start=$(date +%s)
  while ! mkdir "$lock" 2>/dev/null; do
    if ferryx_cargo_target_lock_stale "$lock" && ferryx_reclaim_cargo_target_lock "$lock"; then
      echo "release-build: reclaimed $lock from an owner that is gone" >&2
      continue
    fi
    waited=$(( $(date +%s) - start ))
    if [ "$waited" -ge "$cap" ]; then
      echo "release-build: another release (pid $(cat "$lock/pid" 2>/dev/null || echo unknown)) still holds $lock after $waited s (cap $cap s); refusing to share its cargo target" >&2
      return 1
    fi
    if [ $(( waited / 300 )) -ne "$logged" ]; then
      logged=$(( waited / 300 ))
      echo "release-build: waiting for another release's lock $lock ($waited s of $cap s)" >&2
    fi
    sleep 15
  done
  echo "$$" > "$lock/pid"
  ferryx_cargo_target_lock=$lock
}

# Releases the lock this shell took; a no-op when it holds none or the lock is no longer its own.
ferryx_unlock_cargo_target() {
  if [ -n "$ferryx_cargo_target_lock" ] && [ "$(cat "$ferryx_cargo_target_lock/pid" 2>/dev/null || true)" = "$$" ]; then
    rm -rf "$ferryx_cargo_target_lock"
  fi
  ferryx_cargo_target_lock=""
}
