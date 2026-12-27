# Prepended by build-remote.sh to every remote command (POSIX sh: the relay path runs /bin/sh).
#
# Cargo never deletes an artifact: every revision, worktree path and feature set adds a new
# hash directory beside the old ones. Before each run this cleans the target the run is about
# to use (its slot's CARGO_TARGET_DIR): hash directories and incremental sessions nobody has
# written for FERRYX_TARGET_KEEP_HOURS (default 48), and excess incremental variants of any age.
#
# It prunes only a target no other live process of this user uses, checked again right before
# deleting, and only while holding the profile's .cargo-lock, the flock cargo takes while it
# compiles. The lock alone is not enough: cargo drops it once `cargo test` starts running test
# binaries, which may be old reused ones.
# Only the build-dir layout's build/<pkg>/<16 hex>/ directories are matched: in the older
# layout build/ holds build-script outputs that fingerprints still point at.
# Hosts without flock or /proc (Windows Git Bash, macOS) are left alone.
# fx-variants: identical in lib/prune-shared-target.sh and ferryx-disk-janitor.sh (a test compares them).
# Every worktree path gives in-repo crates a new hash, so each worktree adds a full set of
# incremental/<crate>-<hash> directories, all of them recent. Prints the ones of this
# incremental directory beyond the newest 2 per crate, or beyond the newest 1 when its
# filesystem has less than 30 GB free. Only incremental: cargo rebuilds a lost session, while
# same-named deps/ and build/ entries can be different live versions of one crate. Build scripts
# are skipped: every package's is named build_script_build.
fx_stale_variants() {
  [ -d "$1" ] || return 0
  fx_keep=2
  fx_free=$(df -Pk "$1" 2>/dev/null | awk 'NR==2 {print $4}')
  [ "${fx_free:-31457280}" -lt 31457280 ] && fx_keep=1
  ls -1t "$1" | awk -v keep="$fx_keep" -v dir="$1" \
    '{ crate = $0; if (sub(/-[0-9a-z]+$/, "", crate) && crate !~ /^build_script_/ && ++seen[crate] > keep) print dir "/" $0 }'
}
# fx-variants end

fx_ppid() {
  fx_stat=''
  { read -r fx_stat <"/proc/$1/stat"; } 2>/dev/null
  set -- ${fx_stat##*) }
  echo "${2:-0}"
}

# True when pid $1 is this script's shell, one of its ancestors, or one of its descendants.
# Descendants inherit the lock descriptor and the target variables, so they look like users.
fx_is_own() {
  case "$fx_ancestors" in *" $1 "*) return 0 ;; esac
  fx_q=$1
  while [ "$fx_q" -gt 1 ]; do
    [ "$fx_q" = "$$" ] && return 0
    fx_q=$(fx_ppid "$fx_q")
  done
  return 1
}

# Prints the pid of a process that names target $1 ($2: its physical path) in its environment
# or command line, or has its cwd, executable or an open file under it. The sccache server
# keeps the environment of whichever build started it, so it does not count.
fx_target_user() {
  for fx_p in /proc/[0-9]*; do
    [ -r "$fx_p/environ" ] || continue
    case "$(readlink "$fx_p/exe" 2>/dev/null)" in */sccache|*"/sccache (deleted)") continue ;; esac
    { cat "$fx_p/environ" "$fx_p/cmdline" | tr '\0' '\n'
      # A target given relative to the cwd or through a symlink, resolved.
      tr '\0' '\n' <"$fx_p/environ" | sed -n 's/^\(CARGO_TARGET_DIR\|CARGO_BUILD_TARGET_DIR\|FERRYX_SHARED_TARGET\)=//p' |
        while IFS= read -r fx_v; do (cd "$fx_p/cwd" && cd "$fx_v" && pwd -P); done
      readlink "$fx_p/cwd" "$fx_p/exe" "$fx_p"/fd/*; } 2>/dev/null |
      FX_A=$1 FX_B=$2 awk '
        function uses(t,    i, c, s) {
          s = $0
          while ((i = index(s, t)) > 0) {
            c = substr(s, i + length(t), 1)
            if (c == "" || c == "/" || c == ":" || c == " ") return 1
            s = substr(s, i + 1)
          }
          return 0
        }
        uses(ENVIRON["FX_A"]) || uses(ENVIRON["FX_B"]) { found = 1 }
        END { exit !found }' || continue
    fx_is_own "${fx_p#/proc/}" && continue
    echo "${fx_p#/proc/}"
    return 0
  done
  return 1
}

# Budget / low-disk LRU eviction for build/<pkg>/<16-hex> and deps/; caller holds .cargo-lock.
fx_prune_lru() {
  fx_max_kb=${FERRYX_TARGET_MAX_KB:-$(( ${FERRYX_TARGET_MAX_GB:-40} * 1024 * 1024 ))}
  fx_low_kb=${FERRYX_TARGET_LOW_DISK_KB:-$(( ${FERRYX_TARGET_LOW_DISK_GB:-30} * 1024 * 1024 ))}
  fx_goal_kb=${FERRYX_TARGET_FREE_KB:-$(( ${FERRYX_TARGET_FREE_GB:-45} * 1024 * 1024 ))}
  fx_free_kb=$(df -Pk "$1" 2>/dev/null | awk 'NR==2 {print $4}')
  fx_tgt_kb=$(du -sk "$fx_prune_target" 2>/dev/null | awk '{print $1}')
  fx_need_kb=0
  if [ "$fx_max_kb" -gt 0 ] && [ "${fx_tgt_kb:-0}" -gt "$fx_max_kb" ]; then
    fx_need_kb=$((fx_tgt_kb - fx_max_kb))
  fi
  if [ "$fx_low_kb" -gt 0 ] && [ "${fx_free_kb:-$fx_low_kb}" -lt "$fx_low_kb" ]; then
    [ "$fx_goal_kb" -ge "$fx_low_kb" ] || fx_goal_kb=$fx_low_kb
    fx_dneed=$((fx_goal_kb - fx_free_kb))
    [ "$fx_dneed" -gt "$fx_need_kb" ] && fx_need_kb=$fx_dneed
  fi
  [ "$fx_need_kb" -gt 0 ] || return 0
  fx_lru_list=$(
    {
      if [ -d "$1/build" ]; then
        find "$1/build" -mindepth 2 -maxdepth 2 -type d \
          -name "[0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f]" \
          -printf '%T@ %p\n' 2>/dev/null
      fi
      if [ -d "$1/deps" ]; then
        find "$1/deps" -mindepth 1 -maxdepth 1 -type f -printf '%T@ %p\n' 2>/dev/null
      fi
    } | sort -k1,1n | sed 's/^[^ ]* //'
  )
  [ -n "$fx_lru_list" ] || return 0
  fx_lru_pick=$(
    printf '%s\n' "$fx_lru_list" | tr '\n' '\0' | xargs -0 du -sk -- 2>/dev/null |
      awk -v need="$fx_need_kb" '
        {
          kb = $1 + 0
          sub(/^[0-9]+[ \t]+/, "")
          if (reclaimed < need && $0 != "") {
            print $0
            reclaimed += kb
          }
        }'
  )
  [ -n "$fx_lru_pick" ] || return 0
  if fx_user=$(fx_target_user "$fx_prune_target" "$fx_prune_real"); then
    echo "build-remote: $fx_prune_target is used by pid $fx_user; not pruned" >&2
    return 0
  fi
  printf '%s\n' "$fx_lru_pick" | tr '\n' '\0' | xargs -0 rm -rf --
}

# Cleans one profile directory; the caller holds its .cargo-lock.
fx_prune_profile() {
  fx_age=$(( ${FERRYX_TARGET_KEEP_HOURS:-48} * 60 ))
  fx_stale=$(
    find "$1/build" -mindepth 2 -maxdepth 2 -type d \
      -name "[0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f]" \
      -mmin +"$fx_age" 2>/dev/null
    find "$1/incremental" -mindepth 1 -maxdepth 1 -type d -mmin +"$fx_age" 2>/dev/null
    find "$1/deps" -mindepth 1 -maxdepth 1 -type f -mmin +"$fx_age" 2>/dev/null
    fx_stale_variants "$1/incremental")
  if [ -n "$fx_stale" ]; then
    if fx_user=$(fx_target_user "$fx_prune_target" "$fx_prune_real"); then
      echo "build-remote: $fx_prune_target is used by pid $fx_user; not pruned" >&2
      return 0
    fi
    printf '%s\n' "$fx_stale" | tr '\n' '\0' | xargs -0 rm -rf --
  fi
  fx_prune_lru "$1"
}

fx_prune_target=${FERRYX_SHARED_TARGET:-${CARGO_TARGET_DIR:-$HOME/code/ferryx-wt/.target}}
if [ -d "$fx_prune_target" ] && [ -d /proc/self ] && command -v flock >/dev/null 2>&1; then
  fx_prune_real=$(cd "$fx_prune_target" && pwd -P)
  fx_ancestors=" "
  fx_a=$$
  while [ "$fx_a" -gt 1 ]; do
    fx_ancestors="$fx_ancestors$fx_a "
    fx_a=$(fx_ppid "$fx_a")
  done
  if fx_user=$(fx_target_user "$fx_prune_target" "$fx_prune_real"); then
    echo "build-remote: $fx_prune_target is used by pid $fx_user; not pruned" >&2
  else
    for fx_prune_lock in "$fx_prune_target"/*/.cargo-lock "$fx_prune_target"/*/*/.cargo-lock; do
      [ -f "$fx_prune_lock" ] || continue
      (
        if flock -n 9; then
          fx_prune_profile "${fx_prune_lock%/.cargo-lock}"
        else
          echo "build-remote: ${fx_prune_lock%/.cargo-lock} is in use; not pruned" >&2
        fi
      ) 9<"$fx_prune_lock"
    done
  fi
fi
unset -f fx_stale_variants fx_ppid fx_is_own fx_target_user fx_prune_lru fx_prune_profile
unset fx_prune_target fx_prune_real fx_prune_lock fx_ancestors fx_a fx_user fx_max_kb fx_low_kb fx_goal_kb fx_free_kb fx_tgt_kb fx_need_kb fx_dneed fx_lru_list fx_lru_pick
