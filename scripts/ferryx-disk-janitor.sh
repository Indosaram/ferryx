#!/usr/bin/env bash
# ferryx-disk-janitor: periodic, conservative cleanup of a Ferryx Linux build host.
#
# Decides busy per target (never host-wide) so an active build in one target does not
# block cleanup of idle targets or stale non-slot .target* directories.
#   a) non-slot <worktree-root>/.target* dirs idle for 3 days with no process using them
#      (environ, cmdline, cwd, root, exe, open fds, lsof; unknown/foreign /proc kept),
#      re-checked immediately before removal
#   b) persistent targets (.target, .target-slot-*, target, src-tauri/target): hold .cargo-lock
#      of each profile while pruning stale incremental (24h), excess incremental variants
#      (any age), deps (3d), and build units (>2 newest, 3d),
#      still requiring the process check because cargo drops .cargo-lock during test runs
#   c) /tmp scratch older than 3 days (never daemon socket or picker lock dirs)
#   d) idle worktrees under <worktree-root> (7 days, clean, contained in remote branch)
# DRY_RUN=1 prints what would go without deleting.
set -uo pipefail

CANONICAL="${FERRYX_CANONICAL_ROOT:-$HOME/code/ferryx}"
WORKTREE_ROOT="${FERRYX_WORKTREE_ROOT:-$HOME/code/ferryx-wt}"
PROC_DIR="${FERRYX_JANITOR_PROC_DIR:-/proc}"
MY_UID="${FERRYX_JANITOR_UID:-$(id -u)}"
USE_LSOF="${FERRYX_JANITOR_LSOF:-auto}"
if [ "$USE_LSOF" = "auto" ]; then
  if [ "$PROC_DIR" = "/proc" ] && command -v lsof >/dev/null 2>&1; then
    USE_LSOF=1
  else
    USE_LSOF=0
  fi
fi

LOG="${XDG_STATE_HOME:-$HOME/.local/state}/ferryx-janitor.log"
DRY_RUN="${DRY_RUN:-0}"
CANONICAL=$( (cd "$CANONICAL" 2>/dev/null && pwd -P) || printf '%s' "$CANONICAL")
WORKTREE_ROOT=$( (cd "$WORKTREE_ROOT" 2>/dev/null && pwd -P) || printf '%s' "$WORKTREE_ROOT")
INCREMENTAL_MIN="${FERRYX_JANITOR_INCREMENTAL_MIN:-$((24 * 60))}"
BUILD_MIN="${FERRYX_JANITOR_BUILD_MIN:-$((3 * 24 * 60))}"
TMP_MIN="${FERRYX_JANITOR_TMP_MIN:-$((3 * 24 * 60))}"
WORKTREE_MIN="${FERRYX_JANITOR_WORKTREE_MIN:-$((7 * 24 * 60))}"
TARGET_MAX_KB="${FERRYX_JANITOR_TARGET_MAX_KB:-$(( ${FERRYX_JANITOR_TARGET_MAX_GB:-40} * 1024 * 1024 ))}"
LOW_DISK_KB="${FERRYX_JANITOR_LOW_DISK_KB:-$(( ${FERRYX_JANITOR_LOW_DISK_GB:-30} * 1024 * 1024 ))}"
TARGET_FREE_KB="${FERRYX_JANITOR_TARGET_FREE_KB:-$(( ${FERRYX_JANITOR_TARGET_FREE_GB:-45} * 1024 * 1024 ))}"

TMP_DIR="${FERRYX_JANITOR_TMP_DIR:-/tmp}"
if [ -n "${FERRYX_JANITOR_FX_TMP_DIR+x}" ]; then
  FX_TMP_DIR="$FERRYX_JANITOR_FX_TMP_DIR"
elif [ "$PROC_DIR" = "/proc" ] && [ -d "$HOME/.cache/fx-tmp" ]; then
  FX_TMP_DIR="$HOME/.cache/fx-tmp"
else
  FX_TMP_DIR=""
fi
mkdir -p "$(dirname "$LOG")"
log() { printf '%s %s\n' "$(date -Is 2>/dev/null || date +%Y-%m-%dT%H:%M:%S)" "$*" >>"$LOG"; if [ -t 1 ] || [ "$DRY_RUN" = "1" ]; then printf '%s\n' "$*"; fi; return 0; }

if command -v flock >/dev/null 2>&1; then
  exec 9>"${XDG_RUNTIME_DIR:-/tmp}/ferryx-disk-janitor.lock"
  flock -n 9 || { log "skip: another janitor run holds the lock"; exit 0; }
fi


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

avail_kb() {
  local p="/"
  [ -d "$WORKTREE_ROOT" ] && p="$WORKTREE_ROOT"
  df -Pk "$p" 2>/dev/null | awk 'NR==2 {print $4}'
}
before=$(avail_kb)

stat_uid() {
  stat -c %u "$1" 2>/dev/null || stat -f %u "$1" 2>/dev/null || true
}

stat_mtime() {
  stat -c %Y "$1" 2>/dev/null || stat -f %m "$1" 2>/dev/null || echo 0
}

stat_mode() {
  stat -c %a "$1" 2>/dev/null || stat -f %Lp "$1" 2>/dev/null || true
}

path_is_other_accessible() {
  local target="$1" mode last
  [ -e "$target" ] || return 1
  mode=$(stat_mode "$target")
  [ -n "$mode" ] || return 0
  last="${mode: -1}"
  case "$last" in
    1|3|4|5|6|7) return 0 ;;
    *) return 1 ;;
  esac
}

# The physical path of $1: /proc reports resolved paths, so both sides must be resolved.
canon_dir() {
  (cd "$1" 2>/dev/null && pwd -P) || printf '%s\n' "$1"
}

# Resolves a target path a process was given (maybe relative to its cwd, maybe symlinked).
# $1: /proc/<pid>  $2: NUL-separated environ or cmdline text, one entry per line
process_uses_target() {
  local proc="$1" target="$3" value prev="" line
  while IFS= read -r line; do
    value=""
    case "$line" in
      CARGO_TARGET_DIR=*|CARGO_BUILD_TARGET_DIR=*|FERRYX_SHARED_TARGET=*|--target-dir=*) value="${line#*=}" ;;
      *) [ "$prev" = "--target-dir" ] && value="$line" ;;
    esac
    prev="$line"
    [ -n "$value" ] || continue
    value=$(cd "$proc/cwd" 2>/dev/null; cd "$value" 2>/dev/null && pwd -P) || continue
    path_matches_target "$value" "$target" && return 0
  done <<EOF
$2
EOF
  return 1
}

path_matches_target() {
  local val="${1% (deleted)}" target="$2"
  [ -n "$val" ] || return 1
  [ "$val" = "$target" ] && return 0
  case "$val" in
    "$target"/*) return 0 ;;
  esac
  return 1
}

text_mentions_target() {
  local text="$1" target="$2"
  case "$text" in
    *"$target"*) ;;
    *) return 1 ;;
  esac
  printf '%s\n' "$text" | awk -v t="$target" '
    {
      s = $0
      tl = length(t)
      while ((idx = index(s, t)) > 0) {
        before = (idx == 1) ? "" : substr(s, idx - 1, 1)
        after = substr(s, idx + tl, 1)
        if ((before == "" || before ~ /[[:space:]=:'\''"\/]/) && (after == "" || after ~ /[[:space:]\/:'\''"]/)) {
          found = 1
          exit 0
        }
        s = substr(s, idx + 1)
      }
    }
    END { exit (found ? 0 : 1) }
  '
}

LSOF_SNAP=$(mktemp)
trap 'rm -f "$LSOF_SNAP"' EXIT
refresh_lsof() {
  : >"$LSOF_SNAP"
  if [ "$USE_LSOF" = "1" ]; then
    # This shell holds the .cargo-lock of the profile it is pruning, and its children inherit
    # the descriptor: without the pid filter the janitor sees its own target as busy.
    lsof -nP -FpRn 2>/dev/null | awk -v self="$$" '
      /^p/ { own = (substr($0, 2) == self) }
      /^R/ { if (substr($0, 2) == self) own = 1 }
      /^n/ && !own { sub(/ \(deleted\)$/, ""); print substr($0, 2) }
    ' | sort -u >"$LSOF_SNAP" || true
  fi
}
refresh_lsof

lsof_holds() {
  [ -s "$LSOF_SNAP" ] || return 1
  awk -v p="$1" 'BEGIN{n=length(p)} $0==p || substr($0,1,n+1)==p"/" {found=1; exit} END{exit !found}' "$LSOF_SNAP"
}

could_foreign_use() {
  local cmdline="$1" comm="$2" target="$3"
  if [ -n "$target" ] && [ -n "$cmdline" ] && text_mentions_target "$cmdline" "$target"; then
    return 0
  fi
  case " $comm $cmdline " in
    *[[:space:]/]cargo[[:space:]]*|*[[:space:]/]cargo-*|*[[:space:]/]rustc[[:space:]]*|*[[:space:]/]rustdoc[[:space:]]*|*[[:space:]/]clippy-driver[[:space:]]*|*[[:space:]/]zig[[:space:]]*|*[[:space:]/]nextest[[:space:]]*|*[[:space:]/]cc[[:space:]]*|*[[:space:]/]gcc[[:space:]]*|*[[:space:]/]clang[[:space:]]*|*[[:space:]/]ld[[:space:]]*|*[[:space:]/]ld.lld[[:space:]]*|*[[:space:]/]lld[[:space:]]*|*[[:space:]/]rust-lld[[:space:]]*|*[[:space:]/]mold[[:space:]]*)
      return 0 ;;
  esac
  return 1
}

# Echoes status on stdout and returns:
#   0  idle (safe to clean)
#   1  busy:<reason> (known active process using target)
#   2  unknown:<reason> (unreadable /proc or foreign process that could be using target)
target_usage_status() {
  local target
  target=$(canon_dir "$1")
  local self_pid="$$"

  [ -d "$PROC_DIR" ] || {
    if lsof_holds "$target"; then
      echo "busy:lsof"
      return 1
    fi
    echo "idle"
    return 0
  }

  local p pid ppid state proc_uid cmdline comm link_name link_target env_text fd_e fd_t exe_target="" exe_base="" is_sccache=0
  local cmd_unreadable=0 _sline _k _u
  for p in "$PROC_DIR"/[0-9]*; do
    [ -d "$p" ] || continue
    pid="${p##*/}"
    [ "$pid" = "$self_pid" ] && continue
    [ "$pid" = "${BASHPID:-}" ] && continue

    ppid="" state=""
    if [ -r "$p/stat" ]; then
      { stat_line=$(<"$p/stat"); } 2>/dev/null || stat_line=""
      if [ -n "$stat_line" ]; then
        stat_tail="${stat_line##*) }"
        read -r state ppid _ <<< "$stat_tail"
        [ "$ppid" = "$self_pid" ] && continue
        [ "$state" = "Z" ] && continue
      fi
    fi

    proc_uid=""
    if [ -r "$p/status" ]; then
      { while IFS= read -r _sline; do
        case "$_sline" in
          Uid:*)
            read -r _k proc_uid _u <<< "$_sline"
            break
            ;;
        esac
      done < "$p/status"; } 2>/dev/null || true
    fi
    if [ -z "$proc_uid" ]; then
      proc_uid=$(stat_uid "$p")
    fi
    [ -d "$p" ] || continue
    if [ -z "$proc_uid" ]; then
      echo "unknown:uid-unreadable(pid=$pid)"
      return 2
    fi

    comm=""
    if [ -r "$p/comm" ]; then
      { comm=$(<"$p/comm"); } 2>/dev/null || comm=""
      comm="${comm%$'\n'}"
    fi

    cmdline=""
    cmd_unreadable=0
    if [ -e "$p/cmdline" ]; then
      if [ ! -r "$p/cmdline" ]; then
        cmd_unreadable=1
      else
        cmdline=$({ tr '\0' ' ' < "$p/cmdline"; } 2>/dev/null || { cmd_unreadable=1; true; })
      fi
    else
      cmd_unreadable=1
    fi

    if { [ "$pid" = "2" ] || [ "$ppid" = "2" ]; } && [ -z "$cmdline" ] && [ "$cmd_unreadable" -eq 0 ]; then
      continue
    fi

    if [ "$cmd_unreadable" -eq 1 ]; then
      if [ -z "$comm" ] || could_foreign_use "" "$comm" "$target"; then
        echo "unknown:cmdline-unreadable(pid=$pid${comm:+,comm=$comm})"
        return 2
      fi
      continue
    fi

    if [ -n "$cmdline" ] && text_mentions_target "$cmdline" "$target"; then
      echo "busy:cmdline(pid=$pid${comm:+,comm=$comm})"
      return 1
    fi

    if process_uses_target "$p" "$({ tr '\0' '\n' < "$p/cmdline"; } 2>/dev/null)" "$target"; then
      echo "busy:target-dir(pid=$pid${comm:+,comm=$comm})"
      return 1
    fi

    exe_target=""
    is_sccache=0
    if [ -L "$p/exe" ]; then
      exe_target=$(readlink "$p/exe" 2>/dev/null || true)
    fi
    exe_base="${exe_target##*/}"
    exe_base="${exe_base% (deleted)}"
    if [ "$exe_base" = "sccache" ] || [ "$exe_base" = "sccache.exe" ] || [ "$comm" = "sccache" ]; then
      is_sccache=1
    fi

    for link_name in cwd root exe; do
      if [ -L "$p/$link_name" ]; then
        link_target=$(readlink "$p/$link_name" 2>/dev/null) || {
          [ -L "$p/$link_name" ] || continue
          if could_foreign_use "$cmdline" "$comm" "$target"; then
            echo "unknown:${link_name}-unreadable(pid=$pid${comm:+,comm=$comm})"
            return 2
          fi
          continue
        }
        if path_matches_target "$link_target" "$target"; then
          echo "busy:${link_name}(pid=$pid${comm:+,comm=$comm})"
          return 1
        fi
      elif [ -e "$p/$link_name" ] && [ ! -r "$p/$link_name" ]; then
        if could_foreign_use "$cmdline" "$comm" "$target"; then
          echo "unknown:${link_name}-unreadable(pid=$pid${comm:+,comm=$comm})"
          return 2
        fi
      fi
    done

    if [ "$is_sccache" -eq 0 ] && [ -e "$p/environ" ]; then
      if [ ! -r "$p/environ" ]; then
        if could_foreign_use "$cmdline" "$comm" "$target"; then
          echo "unknown:environ-unreadable(pid=$pid${comm:+,comm=$comm})"
          return 2
        fi
      else
        env_text=$({ tr '\0' '\n' < "$p/environ"; } 2>/dev/null) || {
          if could_foreign_use "$cmdline" "$comm" "$target"; then
            echo "unknown:environ-unreadable(pid=$pid${comm:+,comm=$comm})"
            return 2
          fi
          env_text=""
        }
        if [ -n "$env_text" ] && { text_mentions_target "$env_text" "$target" || process_uses_target "$p" "$env_text" "$target"; }; then
          echo "busy:environ(pid=$pid${comm:+,comm=$comm})"
          return 1
        fi
      fi
    fi

    if [ -d "$p/fd" ]; then
      if [ ! -r "$p/fd" ] || [ ! -x "$p/fd" ]; then
        if could_foreign_use "$cmdline" "$comm" "$target"; then
          echo "unknown:fd-unreadable(pid=$pid${comm:+,comm=$comm})"
          return 2
        fi
      else
        for fd_e in "$p/fd"/*; do
          [ -e "$fd_e" ] || [ -L "$fd_e" ] || continue
          if [ -L "$fd_e" ]; then
            fd_t=$(readlink "$fd_e" 2>/dev/null) || {
              [ -L "$fd_e" ] || continue
              if could_foreign_use "$cmdline" "$comm" "$target"; then
                echo "unknown:fd-entry-unreadable(pid=$pid${comm:+,comm=$comm})"
                return 2
              fi
              continue
            }
            if path_matches_target "$fd_t" "$target"; then
              echo "busy:fd(pid=$pid${comm:+,comm=$comm})"
              return 1
            fi
          elif [ ! -r "$fd_e" ]; then
            if could_foreign_use "$cmdline" "$comm" "$target"; then
              echo "unknown:fd-entry-unreadable(pid=$pid${comm:+,comm=$comm})"
              return 2
            fi
          fi
        done
      fi
    elif [ -e "$p/fd" ]; then
      if could_foreign_use "$cmdline" "$comm" "$target"; then
        echo "unknown:fd-unreadable(pid=$pid${comm:+,comm=$comm})"
        return 2
      fi
    fi
  done

  if lsof_holds "$target"; then
    echo "busy:lsof"
    return 1
  fi

  echo "idle"
  return 0
}

recent() {
  local d="$1"; shift
  [ -n "$(find "$d" "$@" -print -quit 2>/dev/null)" ]
}

removed=0; kept_busy=0
remove_if_idle() {
  local path="$1" reason="$2" scope="${3:-$1}" st=""
  refresh_lsof
  st=$(target_usage_status "$scope")
  if [ "$?" -ne 0 ]; then
    kept_busy=$((kept_busy + 1))
    log "keep ($st): $path"
    return 1
  fi
  if [ "$DRY_RUN" = 1 ]; then
    log "would remove [$reason]: $path"
  else
    local err=""
    if err=$(rm -rf -- "$path" 2>&1); then log "removed [$reason]: $path"; else log "rm failed [$reason]: $path: $err"; fi
  fi
  removed=$((removed + 1))
}

declare -a PERSISTENT_TARGETS=()
declare -a NON_SLOT_TARGETS=()
seen_targets=":"

add_persistent_target() {
  local t="$1"
  [ -d "$t" ] || return 0
  t=$(canon_dir "$t")
  case "$seen_targets" in
    *":$t:"*) return 0 ;;
  esac
  seen_targets="${seen_targets}$t:"
  PERSISTENT_TARGETS+=("$t")
}

[ -n "${FERRYX_TARGET_DIR:-}" ] && add_persistent_target "$FERRYX_TARGET_DIR"
add_persistent_target "$WORKTREE_ROOT/.target"
add_persistent_target "$CANONICAL/target"
add_persistent_target "$CANONICAL/src-tauri/target"

if [ -d "$WORKTREE_ROOT" ]; then
  for wt_t in "$WORKTREE_ROOT"/.target*; do
    [ -d "$wt_t" ] || continue
    base_t="${wt_t##*/}"
    case "$seen_targets" in
      *":$wt_t:"*) continue ;;
    esac
    case "$base_t" in
      .target|.target-slot-*)
        add_persistent_target "$wt_t"
        ;;
      *)
        seen_targets="${seen_targets}$wt_t:"
        NON_SLOT_TARGETS+=("$wt_t")
        ;;
    esac
  done
fi

for t in ${NON_SLOT_TARGETS[@]+"${NON_SLOT_TARGETS[@]}"}; do
  st=$(target_usage_status "$t")
  if [ "$?" -ne 0 ]; then
    kept_busy=$((kept_busy + 1))
    log "keep ($st): $t"
    continue
  fi
  if recent "$t" -mmin "-$BUILD_MIN"; then
    [ "$DRY_RUN" = "1" ] && log "keep (recent): $t"
    continue
  fi
  lock_held=0
  if command -v flock >/dev/null 2>&1; then
    for lf in "$t"/*/.cargo-lock "$t/.cargo-lock"; do
      [ -f "$lf" ] || continue
      if ! flock -n "$lf" true 2>/dev/null; then
        lock_held=1
        break
      fi
    done
  fi
  if [ "$lock_held" -eq 1 ]; then
    kept_busy=$((kept_busy + 1))
    log "keep (busy:cargo-lock): $t"
    continue
  fi
  remove_if_idle "$t" "non-slot-target" "$t" || true
done

prune_profile() {
  local t="$1" dbg="$2"

  local st=""
  st=$(target_usage_status "$t")
  if [ "$?" -ne 0 ]; then
    kept_busy=$((kept_busy + 1))
    log "keep ($st): $dbg"
    return 0
  fi

  local -a cands=()
  local -a fp_cands=()
  local inc_cnt=0 deps_cnt=0 build_cnt=0

  if [ -d "$dbg/incremental" ]; then
    local excess
    excess=$'\n'"$(fx_stale_variants "$dbg/incremental")"$'\n'
    for d in "$dbg"/incremental/*/; do
      d="${d%/}"; [ -d "$d" ] || continue
      if recent "$d" -mmin "-$INCREMENTAL_MIN" && [[ "$excess" != *$'\n'"$d"$'\n'* ]]; then
        continue
      fi
      cands+=("$d")
      inc_cnt=$((inc_cnt + 1))
    done
  fi

  if [ -d "$dbg/deps" ]; then
    while IFS= read -r f; do
      [ -n "$f" ] || continue
      cands+=("$f")
      deps_cnt=$((deps_cnt + 1))
    done < <(find "$dbg/deps" -mindepth 1 -maxdepth 1 -type f -mmin "+$BUILD_MIN" -print 2>/dev/null)
  fi

  if [ -d "$dbg/build" ]; then
    while IFS= read -r unit; do
      [ -n "$unit" ] || continue
      recent "$unit" -mmin "-$BUILD_MIN" && continue
      cands+=("$unit")
      build_cnt=$((build_cnt + 1))
      [ -e "$dbg/.fingerprint/${unit##*/}" ] && fp_cands+=("$dbg/.fingerprint/${unit##*/}")
    done < <(
      for d in "$dbg"/build/*/; do
        d="${d%/}"; [ -d "$d" ] || continue
        base="${d##*/}"
        if [[ "$base" =~ ^(.+)-[0-9a-f]{16}$ ]]; then
          printf '%s %s %s\n' "$(stat_mtime "$d")" "${BASH_REMATCH[1]}" "$d"
        else
          for h in "$d"/*/; do
            h="${h%/}"; [ -d "$h" ] || continue
            printf '%s %s %s\n' "$(stat_mtime "$h")" "$base" "$h"
          done
        fi
      done | sort -k1,1rn | awk '++seen[$2] > 2 { print $3 }')
  fi

  local total_cnt=${#cands[@]}
  local dry_reclaimed_kb=0
  if [ "$total_cnt" -eq 0 ]; then
    log "clean: $dbg (0 stale entries)"
  else
    refresh_lsof
    st=$(target_usage_status "$t")
    if [ "$?" -ne 0 ]; then
      kept_busy=$((kept_busy + 1))
      log "keep ($st): $dbg ($total_cnt candidates skipped)"
      return 0
    fi

    local cand_bytes=0
    cand_bytes=$(printf '%s\0' "${cands[@]}" ${fp_cands[@]+"${fp_cands[@]}"} | xargs -0 du -sk 2>/dev/null | awk '{s+=$1} END{printf "%d", s*1024}' || echo 0)

    if [ "$DRY_RUN" = 1 ]; then
      log "would prune [$dbg]: count=$total_cnt bytes=$cand_bytes (incremental=$inc_cnt deps=$deps_cnt build=$build_cnt)"
      dry_reclaimed_kb=$((cand_bytes / 1024))
    else
      # Fingerprints first: a unit without one is rebuilt, a fingerprint without its unit is not.
      local err=""
      if [ "${#fp_cands[@]}" -gt 0 ] && ! err=$(printf '%s\0' "${fp_cands[@]}" | xargs -0 rm -rf -- 2>&1); then
        log "rm failed, nothing else pruned [$dbg]: $err"
        return 0
      fi
      err=$(printf '%s\0' "${cands[@]}" | xargs -0 rm -rf -- 2>&1) || log "rm failed [$dbg]: $err"
      log "pruned [$dbg]: count=$total_cnt bytes=$cand_bytes (incremental=$inc_cnt deps=$deps_cnt build=$build_cnt)"
    fi
    removed=$((removed + total_cnt))
  fi

  local skip_set=""
  if [ "$DRY_RUN" = 1 ] && [ "$total_cnt" -gt 0 ]; then
    skip_set=$'\n'$(printf '%s\n' "${cands[@]}")$'\n'
  fi
  prune_profile_lru "$t" "$dbg" "$dry_reclaimed_kb" "$skip_set"
}

# Budget / low-disk LRU eviction for Cargo's build-dir layout (<pkg>/<16-hex>) and deps/.
# Runs while the caller holds .cargo-lock and re-checks target_usage_status right before delete.
# Never touches legacy build/<pkg>-<16-hex> (which relies on external .fingerprint entries) or
# incremental/ (already bounded by fx_stale_variants).
prune_profile_lru() {
  local t="$1" dbg="$2" dry_adj_kb="${3:-0}" skip_set="${4:-}"
  local free_kb target_kb need_target=0 need_disk=0 need_kb=0 goal_kb

  free_kb=$(df -Pk "$dbg" 2>/dev/null | awk 'NR==2 {print $4}')
  [ -n "$free_kb" ] || free_kb=0
  free_kb=$((free_kb + dry_adj_kb))

  target_kb=$(du -sk "$t" 2>/dev/null | awk '{print $1}')
  [ -n "$target_kb" ] || target_kb=0
  if [ "$target_kb" -gt "$dry_adj_kb" ]; then
    target_kb=$((target_kb - dry_adj_kb))
  else
    target_kb=0
  fi

  if [ "$TARGET_MAX_KB" -gt 0 ] && [ "$target_kb" -gt "$TARGET_MAX_KB" ]; then
    need_target=$((target_kb - TARGET_MAX_KB))
  fi
  if [ "$LOW_DISK_KB" -gt 0 ] && [ "$free_kb" -lt "$LOW_DISK_KB" ]; then
    goal_kb="$TARGET_FREE_KB"
    [ "$goal_kb" -ge "$LOW_DISK_KB" ] || goal_kb="$LOW_DISK_KB"
    need_disk=$((goal_kb - free_kb))
  fi
  need_kb=$need_target
  [ "$need_disk" -gt "$need_kb" ] && need_kb=$need_disk
  [ "$need_kb" -gt 0 ] || return 0

  local -a ordered=()
  local line path
  while IFS= read -r line; do
    [ -n "$line" ] || continue
    path="${line#* }"
    [ -e "$path" ] || continue
    if [ -n "$skip_set" ] && [[ "$skip_set" == *$'\n'"$path"$'\n'* ]]; then
      continue
    fi
    ordered+=("$path")
  done < <(
    {
      if [ -d "$dbg/build" ]; then
        if find "$dbg/build" -maxdepth 0 -printf '' >/dev/null 2>&1; then
          find "$dbg/build" -mindepth 2 -maxdepth 2 -type d \
            -name '[0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f]' \
            -printf '%T@ %p\n' 2>/dev/null
        else
          while IFS= read -r h; do
            [ -n "$h" ] && printf '%s %s\n' "$(stat_mtime "$h")" "$h"
          done < <(find "$dbg/build" -mindepth 2 -maxdepth 2 -type d \
            -name '[0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f]' \
            -print 2>/dev/null)
        fi
      fi
      if [ -d "$dbg/deps" ]; then
        if find "$dbg/deps" -maxdepth 0 -printf '' >/dev/null 2>&1; then
          find "$dbg/deps" -mindepth 1 -maxdepth 1 -type f -printf '%T@ %p\n' 2>/dev/null
        else
          while IFS= read -r f; do
            [ -n "$f" ] && printf '%s %s\n' "$(stat_mtime "$f")" "$f"
          done < <(find "$dbg/deps" -mindepth 1 -maxdepth 1 -type f -print 2>/dev/null)
        fi
      fi
    } | sort -k1,1n
  )

  [ "${#ordered[@]}" -gt 0 ] || return 0

  local -a lru_cands=()
  local reclaimed_kb=0 idx=0 total_ord=${#ordered[@]} chunk_end kb du_path
  while [ "$idx" -lt "$total_ord" ] && [ "$reclaimed_kb" -lt "$need_kb" ]; do
    chunk_end=$((idx + 64))
    local -a chunk=("${ordered[@]:$idx:64}")
    idx=$chunk_end
    while IFS=$'\t' read -r kb du_path; do
      [ -n "$du_path" ] || continue
      case "$kb" in ''|*[!0-9]*) continue ;; esac
      lru_cands+=("$du_path")
      reclaimed_kb=$((reclaimed_kb + kb))
      [ "$reclaimed_kb" -ge "$need_kb" ] && break
    done < <(du -sk -- "${chunk[@]}" 2>/dev/null)
  done

  [ "${#lru_cands[@]}" -gt 0 ] || return 0

  refresh_lsof
  local st=""
  st=$(target_usage_status "$t")
  if [ "$?" -ne 0 ]; then
    kept_busy=$((kept_busy + 1))
    log "keep ($st): $dbg (${#lru_cands[@]} lru candidates skipped)"
    return 0
  fi

  local lru_bytes=$((reclaimed_kb * 1024))
  if [ "$DRY_RUN" = 1 ]; then
    log "would prune-lru [$dbg]: count=${#lru_cands[@]} bytes=$lru_bytes (need_kb=$need_kb target_kb=$target_kb free_kb=$free_kb)"
  else
    local err=""
    err=$(printf '%s\0' "${lru_cands[@]}" | xargs -0 rm -rf -- 2>&1) || log "rm failed [lru:$dbg]: $err"
    log "pruned-lru [$dbg]: count=${#lru_cands[@]} bytes=$lru_bytes (need_kb=$need_kb target_kb=$target_kb free_kb=$free_kb)"
  fi
  removed=$((removed + ${#lru_cands[@]}))
}

for t in ${PERSISTENT_TARGETS[@]+"${PERSISTENT_TARGETS[@]}"}; do
  profiles=()
  for dbg in "$t"/debug "$t"/release "$t"/*/debug "$t"/*/release; do
    [ -d "$dbg" ] && profiles+=("$dbg")
  done
  if [ "${#profiles[@]}" -eq 0 ]; then
    [ "$DRY_RUN" = "1" ] && log "clean: $t (no profile dir)"
    continue
  fi
  st=$(target_usage_status "$t")
  if [ "$?" -ne 0 ]; then
    kept_busy=$((kept_busy + 1))
    log "keep ($st): $t"
    continue
  fi

  for dbg in "${profiles[@]}"; do
    lock_file="$dbg/.cargo-lock"
    if [ -f "$lock_file" ] && command -v flock >/dev/null 2>&1; then
      if exec 8>"$lock_file" 2>/dev/null && flock -n 8; then
        prune_profile "$t" "$dbg"
        flock -u 8 2>/dev/null || true
        exec 8>&-
      else
        exec 8>&- 2>/dev/null || true
        kept_busy=$((kept_busy + 1))
        log "keep (busy:cargo-lock): $dbg"
      fi
    else
      prune_profile "$t" "$dbg"
    fi
  done
done

# c) scratch under /tmp. ferryx-<uid> holds the daemon socket, ferryx-build-host-locks the
#    picker claims, and ferryx-build-runs the remote run heartbeats: never candidates even when idle.
#    Take one /proc + lsof snapshot across all /tmp candidates, re-check once before batch delete,
#    and log one summary line instead of per-entry output.
snapshot_tmp_used_paths() {
  local out_file="$1"
  local scan_dir="${2:-$TMP_DIR}"
  local self_pid="$$"
  : > "$out_file"

  if [ -s "$LSOF_SNAP" ]; then
    awk -v td="$scan_dir" 'index($0, td "/") == 1 {print $0}' "$LSOF_SNAP" >> "$out_file"
  fi
  [ -d "$PROC_DIR" ] || return 0

  local p pid ppid state proc_uid cmdline comm link_name link_target env_text fd_e fd_t exe_target exe_base is_sccache
  local cmd_unreadable _sline _k _u
  for p in "$PROC_DIR"/[0-9]*; do
    [ -d "$p" ] || continue
    pid="${p##*/}"
    [ "$pid" = "$self_pid" ] && continue
    [ "$pid" = "${BASHPID:-}" ] && continue

    ppid="" state=""
    if [ -r "$p/stat" ]; then
      { stat_line=$(<"$p/stat"); } 2>/dev/null || stat_line=""
      if [ -n "$stat_line" ]; then
        stat_tail="${stat_line##*) }"
        read -r state ppid _ <<< "$stat_tail"
        [ "$ppid" = "$self_pid" ] && continue
        [ "$state" = "Z" ] && continue
      fi
    fi

    proc_uid=""
    if [ -r "$p/status" ]; then
      { while IFS= read -r _sline; do
        case "$_sline" in
          Uid:*) read -r _k proc_uid _u <<< "$_sline"; break ;;
        esac
      done < "$p/status"; } 2>/dev/null || true
    fi
    [ -n "$proc_uid" ] || proc_uid=$(stat_uid "$p")
    [ -d "$p" ] || continue
    if [ -z "$proc_uid" ]; then
      echo "unknown:uid-unreadable(pid=$pid)"
      return 2
    fi

    comm=""
    if [ -r "$p/comm" ]; then
      { comm=$(<"$p/comm"); } 2>/dev/null || comm=""
      comm="${comm%$'\n'}"
    fi

    cmdline=""
    cmd_unreadable=0
    if [ -e "$p/cmdline" ]; then
      if [ ! -r "$p/cmdline" ]; then
        cmd_unreadable=1
      else
        cmdline=$({ tr '\0' ' ' < "$p/cmdline"; } 2>/dev/null || { cmd_unreadable=1; true; })
      fi
    else
      cmd_unreadable=1
    fi
    if { [ "$pid" = "2" ] || [ "$ppid" = "2" ]; } && [ -z "$cmdline" ] && [ "$cmd_unreadable" -eq 0 ]; then
      continue
    fi
    if [ "$cmd_unreadable" -eq 1 ]; then
      if [ -z "$comm" ] || could_foreign_use "" "$comm" ""; then
        echo "unknown:cmdline-unreadable(pid=$pid${comm:+,comm=$comm})"
        return 2
      fi
      continue
    fi
    case "$cmdline" in
      *"$scan_dir/"*) printf '%s\n' "$cmdline" >> "$out_file" ;;
    esac

    exe_target=""
    is_sccache=0
    [ -L "$p/exe" ] && exe_target=$(readlink "$p/exe" 2>/dev/null || true)
    exe_base="${exe_target##*/}"
    exe_base="${exe_base% (deleted)}"
    if [ "$exe_base" = "sccache" ] || [ "$exe_base" = "sccache.exe" ] || [ "$comm" = "sccache" ]; then
      is_sccache=1
    fi

    for link_name in cwd root exe; do
      if [ -L "$p/$link_name" ]; then
        link_target=$(readlink "$p/$link_name" 2>/dev/null) || {
          [ -L "$p/$link_name" ] || continue
          if could_foreign_use "$cmdline" "$comm" ""; then
            echo "unknown:${link_name}-unreadable(pid=$pid${comm:+,comm=$comm})"
            return 2
          fi
          continue
        }
        case "$link_target" in
          "$scan_dir"/*) printf '%s\n' "${link_target% (deleted)}" >> "$out_file" ;;
        esac
      elif [ -e "$p/$link_name" ] && [ ! -r "$p/$link_name" ]; then
        if could_foreign_use "$cmdline" "$comm" ""; then
          echo "unknown:${link_name}-unreadable(pid=$pid${comm:+,comm=$comm})"
          return 2
        fi
      fi
    done

    if [ "$is_sccache" -eq 0 ] && [ -e "$p/environ" ]; then
      if [ ! -r "$p/environ" ]; then
        if could_foreign_use "$cmdline" "$comm" ""; then
          echo "unknown:environ-unreadable(pid=$pid${comm:+,comm=$comm})"
          return 2
        fi
      else
        env_text=$({ tr '\0' '\n' < "$p/environ"; } 2>/dev/null) || {
          if could_foreign_use "$cmdline" "$comm" ""; then
            echo "unknown:environ-unreadable(pid=$pid${comm:+,comm=$comm})"
            return 2
          fi
          env_text=""
        }
        case "$env_text" in
          *"$scan_dir/"*) printf '%s\n' "$env_text" | awk -v td="$scan_dir" 'index($0, td "/") > 0 {print $0}' >> "$out_file" ;;
        esac
      fi
    fi

    if [ -d "$p/fd" ]; then
      if [ ! -r "$p/fd" ] || [ ! -x "$p/fd" ]; then
        if could_foreign_use "$cmdline" "$comm" ""; then
          echo "unknown:fd-unreadable(pid=$pid${comm:+,comm=$comm})"
          return 2
        fi
      else
        for fd_e in "$p/fd"/*; do
          [ -e "$fd_e" ] || [ -L "$fd_e" ] || continue
          if [ -L "$fd_e" ]; then
            fd_t=$(readlink "$fd_e" 2>/dev/null) || {
              [ -L "$fd_e" ] || continue
              if could_foreign_use "$cmdline" "$comm" ""; then
                echo "unknown:fd-entry-unreadable(pid=$pid${comm:+,comm=$comm})"
                return 2
              fi
              continue
            }
            case "$fd_t" in
              "$scan_dir"/*) printf '%s\n' "${fd_t% (deleted)}" >> "$out_file" ;;
            esac
          elif [ ! -r "$fd_e" ]; then
            if could_foreign_use "$cmdline" "$comm" ""; then
              echo "unknown:fd-entry-unreadable(pid=$pid${comm:+,comm=$comm})"
              return 2
            fi
          fi
        done
      fi
    elif [ -e "$p/fd" ]; then
      if could_foreign_use "$cmdline" "$comm" ""; then
        echo "unknown:fd-unreadable(pid=$pid${comm:+,comm=$comm})"
        return 2
      fi
    fi
  done
  return 0
}

filter_tmp_candidates_against_snapshot() {
  local cands_file="$1" snap_file="$2" idle_out="$3"
  : > "$idle_out"
  awk -v sf="$snap_file" -v io="$idle_out" '
    BEGIN {
      n = 0
      while ((getline l < sf) > 0) {
        if (l != "") lines[++n] = l
      }
      close(sf)
      busy = 0
    }
    {
      t = $0
      if (t == "") next
      tl = length(t)
      in_use = 0
      for (i = 1; i <= n; i++) {
        s = lines[i]
        idx = index(s, t)
        while (idx > 0) {
          before = (idx == 1) ? "" : substr(s, idx - 1, 1)
          after = substr(s, idx + tl, 1)
          if ((before == "" || before ~ /[[:space:]=:\047"]/) && (after == "" || after ~ /[[:space:]\/:\047"]/)) {
            in_use = 1
            break
          }
          s = substr(s, idx + 1)
          idx = index(s, t)
        }
        if (in_use) break
      }
      if (in_use) {
        busy++
      } else {
        print t > io
      }
    }
    END { print busy }
  ' "$cands_file"
}

tmp_cands_file=$(mktemp)
tmp_snap_file=$(mktemp)
tmp_idle_file=$(mktemp)
tmp_final_file=$(mktemp)
trap 'rm -f "$LSOF_SNAP" "$tmp_cands_file" "$tmp_snap_file" "$tmp_idle_file" "$tmp_final_file"' EXIT

while read -r p; do
  [ -n "$p" ] || continue
  [ -d "$p" ] && recent "$p" -mmin "-$TMP_MIN" && continue
  printf '%s\n' "$p" >> "$tmp_cands_file"
done < <(find "$TMP_DIR" -mindepth 1 -maxdepth 1 -user "$(id -un)" \
  \( -name 'kfx-*' -o -name 'ferryx-*' -o -name '*-gate-*.log' -o -name 'a08-wire-*' \) \
  ! -name "ferryx-$(id -u)" ! -name "ferryx-$(id -u)-dev" ! -name "rorca-$(id -u)*" ! -name 'ferryx-build-host-locks' ! -name 'ferryx-disk-janitor.lock' ! -name 'ferryx-build-runs' \
  -mmin "+$TMP_MIN" -print 2>/dev/null)

if [ -s "$tmp_cands_file" ]; then
  if tmp_st=$(snapshot_tmp_used_paths "$tmp_snap_file"); then
    tmp_busy_1=$(filter_tmp_candidates_against_snapshot "$tmp_cands_file" "$tmp_snap_file" "$tmp_idle_file")
    kept_busy=$((kept_busy + ${tmp_busy_1:-0}))
    if [ -s "$tmp_idle_file" ]; then
      refresh_lsof
      if tmp_st2=$(snapshot_tmp_used_paths "$tmp_snap_file"); then
        tmp_busy_2=$(filter_tmp_candidates_against_snapshot "$tmp_idle_file" "$tmp_snap_file" "$tmp_final_file")
        kept_busy=$((kept_busy + ${tmp_busy_2:-0}))
        if [ -s "$tmp_final_file" ]; then
          declare -a tmp_final_arr=()
          while IFS= read -r _tf_line; do
            [ -n "$_tf_line" ] && tmp_final_arr+=("$_tf_line")
          done < "$tmp_final_file"
          tmp_count=${#tmp_final_arr[@]}
          tmp_bytes=$(printf '%s\0' "${tmp_final_arr[@]}" | xargs -0 du -sk 2>/dev/null | awk '{s+=$1} END{printf "%d", s*1024}')
          tmp_bytes=${tmp_bytes:-0}
          if [ "$DRY_RUN" = 1 ]; then
            log "would remove [tmp]: count=$tmp_count bytes=$tmp_bytes kept_busy=$((${tmp_busy_1:-0} + ${tmp_busy_2:-0}))"
          else
            tmp_err=$(printf '%s\0' "${tmp_final_arr[@]}" | xargs -0 rm -rf -- 2>&1) || log "rm failed [tmp]: $tmp_err"
            removed=$((removed + tmp_count))
            log "removed [tmp]: count=$tmp_count bytes=$tmp_bytes kept_busy=$((${tmp_busy_1:-0} + ${tmp_busy_2:-0}))"
          fi
        else
          log "keep [tmp]: count=0 bytes=0 kept_busy=$((${tmp_busy_1:-0} + ${tmp_busy_2:-0}))"
        fi
      else
        tmp_total=$(wc -l < "$tmp_idle_file" | tr -d ' ')
        kept_busy=$((kept_busy + tmp_total))
        log "keep ($tmp_st2) [tmp]: count=$tmp_total"
      fi
    else
      log "keep [tmp]: count=0 bytes=0 kept_busy=${tmp_busy_1:-0}"
    fi
  else
    tmp_total=$(wc -l < "$tmp_cands_file" | tr -d ' ')
    kept_busy=$((kept_busy + tmp_total))
    log "keep ($tmp_st) [tmp]: count=$tmp_total"
  fi
fi

# c2) stale per-run TMPDIR scratch under ~/.cache/fx-tmp (excluding sccache sockets/state).
if [ -n "$FX_TMP_DIR" ] && [ -d "$FX_TMP_DIR" ]; then
  : > "$tmp_cands_file"
  while read -r p; do
    [ -n "$p" ] || continue
    [ -d "$p" ] && recent "$p" -mmin "-$TMP_MIN" && continue
    printf '%s\n' "$p" >> "$tmp_cands_file"
  done < <(find "$FX_TMP_DIR" -mindepth 1 -maxdepth 1 ! -name 'fx-sccache-*' -mmin "+$TMP_MIN" -print 2>/dev/null)

  if [ -s "$tmp_cands_file" ]; then
    if tmp_st=$(snapshot_tmp_used_paths "$tmp_snap_file" "$FX_TMP_DIR"); then
      tmp_busy_1=$(filter_tmp_candidates_against_snapshot "$tmp_cands_file" "$tmp_snap_file" "$tmp_idle_file")
      kept_busy=$((kept_busy + ${tmp_busy_1:-0}))
      if [ -s "$tmp_idle_file" ]; then
        refresh_lsof
        if tmp_st2=$(snapshot_tmp_used_paths "$tmp_snap_file" "$FX_TMP_DIR"); then
          tmp_busy_2=$(filter_tmp_candidates_against_snapshot "$tmp_idle_file" "$tmp_snap_file" "$tmp_final_file")
          kept_busy=$((kept_busy + ${tmp_busy_2:-0}))
          if [ -s "$tmp_final_file" ]; then
            declare -a fx_tmp_arr=()
            while IFS= read -r _tf_line; do
              [ -n "$_tf_line" ] && fx_tmp_arr+=("$_tf_line")
            done < "$tmp_final_file"
            tmp_count=${#fx_tmp_arr[@]}
            tmp_bytes=$(printf '%s\0' "${fx_tmp_arr[@]}" | xargs -0 du -sk 2>/dev/null | awk '{s+=$1} END{printf "%d", s*1024}')
            tmp_bytes=${tmp_bytes:-0}
            if [ "$DRY_RUN" = 1 ]; then
              log "would remove [fx-tmp]: count=$tmp_count bytes=$tmp_bytes kept_busy=$((${tmp_busy_1:-0} + ${tmp_busy_2:-0}))"
            else
              tmp_err=$(printf '%s\0' "${fx_tmp_arr[@]}" | xargs -0 rm -rf -- 2>&1) || log "rm failed [fx-tmp]: $tmp_err"
              removed=$((removed + tmp_count))
              log "removed [fx-tmp]: count=$tmp_count bytes=$tmp_bytes kept_busy=$((${tmp_busy_1:-0} + ${tmp_busy_2:-0}))"
            fi
          fi
        else
          tmp_total=$(wc -l < "$tmp_idle_file" | tr -d ' ')
          kept_busy=$((kept_busy + tmp_total))
          log "keep ($tmp_st2) [fx-tmp]: count=$tmp_total"
        fi
      fi
    else
      tmp_total=$(wc -l < "$tmp_cands_file" | tr -d ' ')
      kept_busy=$((kept_busy + tmp_total))
      log "keep ($tmp_st) [fx-tmp]: count=$tmp_total"
    fi
  fi
fi

if [ -d "$CANONICAL/.git" ]; then
  while read -r wt; do
    [ -n "$wt" ] || continue
    case "$wt" in "$WORKTREE_ROOT"/*) ;; *) continue ;; esac
    [ -d "$wt" ] || continue
    if [ -n "$(find "$wt" \( -name target -o -name node_modules -o -name .git \) -prune -o \
        -mmin "-$WORKTREE_MIN" -print -quit 2>/dev/null)" ]; then
      continue
    fi
    # --force below is what git asks for once a submodule is checked out, and it would also discard
    # changed and untracked files, so neither the worktree nor its submodules may have any.
    if ! wt_changes=$(git -C "$wt" status --porcelain --untracked-files=normal --ignore-submodules=none 2>/dev/null) ||
      [ -n "$wt_changes" ]; then
      log "keep (uncommitted or untracked files): $wt"; continue
    fi
    if [ -z "$(git -C "$wt" branch -r --contains HEAD 2>/dev/null)" ]; then
      log "keep (HEAD not on a remote branch): $wt"; continue
    fi
    st=$(target_usage_status "$wt")
    if [ "$?" -ne 0 ]; then
      kept_busy=$((kept_busy + 1)); log "keep ($st): $wt"; continue
    fi
    if [ "$DRY_RUN" = 1 ]; then
      log "would remove [worktree]: $wt"
    elif out=$(git -C "$CANONICAL" worktree remove --force "$wt" 2>&1); then
      log "removed [worktree]: $wt"
    else
      log "keep (worktree remove refused: ${out//$'\n'/ }): $wt"
    fi
  done < <(git -C "$CANONICAL" worktree list --porcelain 2>/dev/null | awk '/^worktree /{print substr($0, 10)}')
  [ "$DRY_RUN" = 1 ] || git -C "$CANONICAL" worktree prune
fi

after=$(avail_kb)
log "run done: freed $(( (after - before) / 1024 )) MiB (avail $(( before / 1024 )) -> $(( after / 1024 )) MiB), $removed target/tmp entries, $kept_busy kept in use, dry_run=$DRY_RUN"
