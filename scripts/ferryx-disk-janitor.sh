#!/usr/bin/env bash
# ferryx-disk-janitor: periodic, conservative cleanup of a Ferryx Linux build host.
#
# Runs only while no cargo/rustc process is alive, and never deletes a path that a running
# process holds open or uses as its cwd. Each run appends one summary to
# ~/.local/state/ferryx-janitor.log. Removes:
#   a) <target>/debug/incremental/<crate>-<hash> with nothing modified in 24h
#   b) <target>/debug/build/<crate>-<hash> older than 3 days, keeping the newest 2 per crate
#      (the matching .fingerprint dir goes with it so cargo rebuilds instead of trusting it)
#   c) ubuntu-owned /tmp entries older than 3 days named kfx-*, ferryx-*, *-gate-*.log, a08-wire-*
#   d) worktrees under the worktree root idle for 7 days, with no tracked changes and HEAD
#      contained in a remote branch (git worktree remove, without --force, then prune)
# Never touches the canonical clone's working tree (only its gitignored cargo target).
# DRY_RUN=1 prints what would go without deleting.
set -uo pipefail

CANONICAL="${FERRYX_CANONICAL_ROOT:-$HOME/code/ferryx}"
WORKTREE_ROOT="${FERRYX_WORKTREE_ROOT:-$HOME/code/ferryx-wt}"
TARGETS=("${FERRYX_TARGET_DIR:-$WORKTREE_ROOT/.target}" "$CANONICAL/src-tauri/target")
for slot_t in "$WORKTREE_ROOT"/.target-slot-*; do
  [ -d "$slot_t" ] && TARGETS+=("$slot_t")
done
LOG="${XDG_STATE_HOME:-$HOME/.local/state}/ferryx-janitor.log"
DRY_RUN="${DRY_RUN:-0}"
INCREMENTAL_MIN=$((24 * 60))
BUILD_MIN=$((3 * 24 * 60))
TMP_MIN=$((3 * 24 * 60))
WORKTREE_MIN=$((7 * 24 * 60))

mkdir -p "$(dirname "$LOG")"
log() { printf '%s %s\n' "$(date -Is)" "$*" >>"$LOG"; [ -t 1 ] && printf '%s\n' "$*"; return 0; }

exec 9>"${XDG_RUNTIME_DIR:-/tmp}/ferryx-disk-janitor.lock"
flock -n 9 || { log "skip: another janitor run holds the lock"; exit 0; }

busy() { pgrep -u "$(id -u)" -x cargo >/dev/null 2>&1 || pgrep -x rustc >/dev/null 2>&1 || pgrep -x cargo >/dev/null 2>&1; }
if busy; then
  log "skip: cargo/rustc running"
  exit 0
fi

avail_kb() { df -Pk / | awk 'NR==2 {print $4}'; }
before=$(avail_kb)

# Every path any process has open, plus every process cwd/root/exe. A candidate is kept when
# one of these lies inside it.
HELD=$(mktemp)
trap 'rm -f "$HELD"' EXIT
{
  lsof -nP -Fn 2>/dev/null | sed -n 's/^n//p'
  for p in /proc/[0-9]*; do
    readlink "$p/cwd" "$p/root" "$p/exe" 2>/dev/null
  done
} | sed 's/ (deleted)$//' | sort -u >"$HELD"

held() { # held <path>: true when a running process uses <path> or anything below it
  awk -v p="$1" 'BEGIN{n=length(p)} $0==p || substr($0,1,n+1)==p"/" {found=1; exit} END{exit !found}' "$HELD"
}

removed=0; kept_held=0
remove() { # remove <path> <reason>
  if held "$1"; then
    kept_held=$((kept_held + 1)); log "keep (in use): $1"; return 1
  fi
  if [ "$DRY_RUN" = 1 ]; then
    log "would remove [$2]: $1"
  else
    rm -rf -- "$1" && log "removed [$2]: $1"
  fi
  removed=$((removed + 1))
}

recent() { # recent <dir> <find -mmin/-mtime args...>: true when anything inside is newer
  local d="$1"; shift
  [ -n "$(find "$d" "$@" -print -quit 2>/dev/null)" ]
}

for t in "${TARGETS[@]}"; do
  [ -d "$t/debug" ] || continue

  # a) incremental caches
  if [ -d "$t/debug/incremental" ]; then
    for d in "$t"/debug/incremental/*/; do
      d="${d%/}"; [ -d "$d" ] || continue
      recent "$d" -mmin "-$INCREMENTAL_MIN" && continue
      remove "$d" incremental
    done
  fi

  # a2) stale compiled deps/test binaries older than BUILD_MIN (3 days)
  if [ -d "$t/debug/deps" ]; then
    while read -r f; do
      [ -n "$f" ] || continue
      remove "$f" deps
    done < <(find "$t/debug/deps" -mindepth 1 -maxdepth 1 -type f -mmin "+$BUILD_MIN" -print 2>/dev/null)
  fi

  # b) build units, newest 2 per crate kept. Two cargo layouts exist: the classic
  #    build/<crate>-<hash> (fingerprint in .fingerprint/<crate>-<hash>) and the newer build-dir
  #    layout build/<crate>/<hash>/{fingerprint,out}. Removing a unit with its fingerprint only
  #    makes cargo rebuild it.
  if [ -d "$t/debug/build" ]; then
    while read -r unit; do
      recent "$unit" -mmin "-$BUILD_MIN" && continue
      remove "$unit" build && [ "$DRY_RUN" != 1 ] && rm -rf -- "$t/debug/.fingerprint/${unit##*/}"
    done < <(
      for d in "$t"/debug/build/*/; do
        d="${d%/}"; base="${d##*/}"
        if [[ "$base" =~ ^(.+)-[0-9a-f]{16}$ ]]; then
          printf '%s %s %s\n' "$(stat -c %Y "$d")" "${BASH_REMATCH[1]}" "$d"
        else
          find "$d" -mindepth 1 -maxdepth 1 -type d -printf "%T@ $base %p\n" 2>/dev/null
        fi
      done | sort -k1,1rn | awk '++seen[$2] > 2 { print $3 }')
  fi
done

# c) scratch under /tmp. ferryx-<uid> holds the daemon socket and ferryx-build-host-locks the
#    picker claims: never candidates even when idle.
while read -r p; do
  [ -d "$p" ] && recent "$p" -mmin "-$TMP_MIN" && continue
  remove "$p" tmp
done < <(find /tmp -mindepth 1 -maxdepth 1 -user "$(id -un)" \
  \( -name 'kfx-*' -o -name 'ferryx-*' -o -name '*-gate-*.log' -o -name 'a08-wire-*' \) \
  ! -name "ferryx-$(id -u)" ! -name 'ferryx-build-host-locks' ! -name 'ferryx-disk-janitor.lock' \
  -mmin "+$TMP_MIN" -print 2>/dev/null)

# d) stale worktrees of the canonical clone under the worktree root
if [ -d "$CANONICAL/.git" ]; then
  git -C "$CANONICAL" worktree list --porcelain 2>/dev/null |
    awk '/^worktree /{print substr($0, 10)}' |
    while read -r wt; do
      case "$wt" in "$WORKTREE_ROOT"/*) ;; *) continue ;; esac
      [ -d "$wt" ] || continue
      # Idle = no file modified in the window, ignoring build output and dependencies.
      if [ -n "$(find "$wt" \( -name target -o -name node_modules -o -name .git \) -prune -o \
          -mmin "-$WORKTREE_MIN" -print -quit 2>/dev/null)" ]; then
        continue
      fi
      if [ -n "$(git -C "$wt" status --porcelain --untracked-files=no 2>/dev/null)" ]; then
        log "keep (tracked changes): $wt"; continue
      fi
      if [ -z "$(git -C "$wt" branch -r --contains HEAD 2>/dev/null)" ]; then
        log "keep (HEAD not on a remote branch): $wt"; continue
      fi
      if held "$wt"; then
        kept_held=$((kept_held + 1)); log "keep (in use): $wt"; continue
      fi
      if [ "$DRY_RUN" = 1 ]; then
        log "would remove [worktree]: $wt"
      elif out=$(git -C "$CANONICAL" worktree remove "$wt" 2>&1); then
        log "removed [worktree]: $wt"
      else
        log "keep (worktree remove refused: ${out//$'\n'/ }): $wt"
      fi
    done
  [ "$DRY_RUN" = 1 ] || git -C "$CANONICAL" worktree prune
fi

after=$(avail_kb)
log "run done: freed $(( (after - before) / 1024 )) MiB (avail $(( before / 1024 )) -> $(( after / 1024 )) MiB), $removed target/tmp entries, $kept_held kept in use, dry_run=$DRY_RUN"
