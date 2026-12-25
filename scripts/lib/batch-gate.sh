# Shared batch-gate helpers: merge refs onto a base in a throwaway worktree,
# optionally push a temporary ci/* ref, and clean up on every exit path.
# POSIX / Bash 3.2+ compatible.
#
# Exit codes:
#   12  batch-gate: merge conflict (names the conflicting ref and files)

FX_BATCH_REPO=""
FX_BATCH_WT=""
FX_BATCH_CI_REF=""
FX_BATCH_PUSHED=0
FX_BATCH_MERGED_SHA=""
FX_BATCH_BASE_SHA=""
FX_BATCH_RESOLVED_REFS=""

fx_batch_find_repo() {
  if [ -n "${FERRYX_BATCH_REPO:-}" ]; then
    printf '%s\n' "$FERRYX_BATCH_REPO"
    return 0
  fi
  git rev-parse --show-toplevel 2>/dev/null
}

fx_batch_wt_path() {
  local repo="$1" parent grandparent base_name wt_root=""
  if [ -n "${FERRYX_BATCH_WT_ROOT:-}" ]; then
    wt_root="$FERRYX_BATCH_WT_ROOT"
  else
    parent=$(dirname "$repo")
    base_name=$(basename "$parent")
    if [ "$base_name" = "ferryx-wt" ] && [ -d "$parent" ]; then
      wt_root="$parent"
    elif [ -d "$parent/ferryx-wt" ]; then
      wt_root="$parent/ferryx-wt"
    fi
  fi
  if [ -n "$wt_root" ]; then
    mkdir -p "$wt_root"
    printf '%s/batch-%s-%s-%s\n' "$wt_root" "$(date +%s)" "$$" "$RANDOM"
  else
    local tmp
    tmp=$(mktemp -d 2>/dev/null || mktemp -d -t fx-batch) || return 1
    rmdir "$tmp" 2>/dev/null || true
    printf '%s\n' "$tmp"
  fi
}

# FERRYX_BATCH_PINNED_REFS ("<ref>=<sha> ...", as FX_BATCH_RESOLVED_REFS records them) names the
# commits an attribution rerun must test: the ones the batch did, wherever the refs are by now.
fx_batch_resolve_ref() {
  local repo="$1" ref="$2" sha="" pin="" can_fetch=0
  for pin in ${FERRYX_BATCH_PINNED_REFS:-}; do
    if [ "${pin%=*}" = "$ref" ]; then
      printf '%s\n' "${pin##*=}"
      return 0
    fi
  done
  if [ "${FERRYX_BATCH_FETCH:-1}" != "0" ] && git -C "$repo" remote get-url origin >/dev/null 2>&1; then
    can_fetch=1
  fi
  # origin/X means the branch as it is on origin now, not as this clone last saw it.
  case "$can_fetch$ref" in
    1origin/*)
      git -C "$repo" fetch --quiet origin "+refs/heads/${ref#origin/}:refs/remotes/$ref" >/dev/null 2>&1 ||
        echo "batch-gate: cannot fetch $ref; using this clone's copy, which may be old" >&2 ;;
  esac
  sha=$(git -C "$repo" rev-parse --verify "${ref}^{commit}" 2>/dev/null) && {
    printf '%s\n' "$sha"
    return 0
  }
  if [ "$can_fetch" = 1 ] && [ "${ref#origin/}" = "$ref" ]; then
    git -C "$repo" fetch --quiet origin "$ref" >/dev/null 2>&1 || true
    sha=$(git -C "$repo" rev-parse --verify "${ref}^{commit}" 2>/dev/null) && {
      printf '%s\n' "$sha"
      return 0
    }
    sha=$(git -C "$repo" rev-parse --verify "origin/${ref}^{commit}" 2>/dev/null) && {
      printf '%s\n' "$sha"
      return 0
    }
  fi
  return 1
}

# fx_batch_attribution <ref> <sha> <exit> [not-run]: the attribution line for one rerun. 3 to 6,
# 13 and 75 (build lock) are build-remote.sh's codes for a command that never started, which says
# nothing about the ref; farm-test.sh knows that case itself and passes the fourth argument.
fx_batch_attribution() {
  case "$3${4:+ not-run}" in
    0) echo "  PASS  $1 ($2)" ;;
    12|"12 not-run") echo "  CONFLICT  $1 ($2) does not merge onto the base" ;;
    3|4|5|6|13|75|*" not-run") echo "  NOT RUN  $1 ($2, exit $3)" ;;
    *) echo "  FAIL  $1 ($2, exit $3)" ;;
  esac
}

fx_batch_cleanup() {
  if [ -n "${FX_BATCH_WT:-}" ] && [ -n "${FX_BATCH_REPO:-}" ]; then
    git -C "$FX_BATCH_REPO" worktree remove --force "$FX_BATCH_WT" >/dev/null 2>&1 || rm -rf -- "$FX_BATCH_WT" 2>/dev/null || true
    git -C "$FX_BATCH_REPO" worktree prune >/dev/null 2>&1 || true
    FX_BATCH_WT=""
  elif [ -n "${FX_BATCH_WT:-}" ]; then
    rm -rf -- "$FX_BATCH_WT" 2>/dev/null || true
    FX_BATCH_WT=""
  fi
  if [ "${FX_BATCH_PUSHED:-0}" = "1" ] && [ -n "${FX_BATCH_CI_REF:-}" ] && [ -n "${FX_BATCH_REPO:-}" ]; then
    git -C "$FX_BATCH_REPO" push origin ":refs/heads/$FX_BATCH_CI_REF" >/dev/null 2>&1 || true
    FX_BATCH_PUSHED=0
    FX_BATCH_CI_REF=""
  fi
}

fx_batch_prepare() {
  local repo="$1" base="$2" push_mode="$3"
  shift 3
  [ $# -ge 1 ] || { echo "batch-gate: at least one ref is required" >&2; return 2; }
  FX_BATCH_REPO="$repo"
  FX_BATCH_WT=""
  FX_BATCH_CI_REF=""
  FX_BATCH_PUSHED=0
  FX_BATCH_MERGED_SHA=""
  FX_BATCH_BASE_SHA=""
  FX_BATCH_RESOLVED_REFS=""

  FX_BATCH_BASE_SHA=$(fx_batch_resolve_ref "$repo" "$base") || {
    echo "batch-gate: cannot resolve base ref '$base'" >&2
    return 2
  }

  local -a ref_list=("$@")
  local -a sha_list=()
  local r r_sha
  for r in "${ref_list[@]}"; do
    r_sha=$(fx_batch_resolve_ref "$repo" "$r") || {
      echo "batch-gate: cannot resolve ref '$r'" >&2
      return 2
    }
    sha_list+=("$r_sha")
    FX_BATCH_RESOLVED_REFS="${FX_BATCH_RESOLVED_REFS:+$FX_BATCH_RESOLVED_REFS }$r=$r_sha"
  done

  FX_BATCH_WT=$(fx_batch_wt_path "$repo") || {
    echo "batch-gate: failed to allocate worktree path" >&2
    return 1
  }
  git -C "$repo" worktree add --quiet --detach "$FX_BATCH_WT" "$FX_BATCH_BASE_SHA" || {
    echo "batch-gate: failed to create throwaway worktree at $FX_BATCH_WT" >&2
    return 1
  }

  local i=0 conflicts="" f=""
  while [ "$i" -lt "${#ref_list[@]}" ]; do
    r="${ref_list[$i]}"
    r_sha="${sha_list[$i]}"
    if ! git -C "$FX_BATCH_WT" -c user.name=ferryx-batch -c user.email=ferryx-batch@localhost \
      merge --no-ff --no-edit -m "ci(batch): merge $r" "$r_sha" >/dev/null 2>&1; then
      conflicts=$(git -C "$FX_BATCH_WT" diff --name-only --diff-filter=U 2>/dev/null || true)
      if [ -z "$conflicts" ]; then
        conflicts=$(git -C "$FX_BATCH_WT" status --porcelain 2>/dev/null | awk '$1 ~ /^(UU|AA|DD|AU|UA|DU|UD)$/ {print $2}' || true)
      fi
      git -C "$FX_BATCH_WT" merge --abort >/dev/null 2>&1 || true
      echo "batch-gate: merge conflict on ref '$r' ($r_sha) onto base '$base' ($FX_BATCH_BASE_SHA)" >&2
      if [ -n "$conflicts" ]; then
        echo "batch-gate: conflicting files:" >&2
        while IFS= read -r f; do
          [ -n "$f" ] && echo "  $f" >&2
        done <<EOF
$conflicts
EOF
      fi
      return 12
    fi
    i=$((i + 1))
  done

  FX_BATCH_MERGED_SHA=$(git -C "$FX_BATCH_WT" rev-parse HEAD) || return 1

  local need_push=0
  case "$push_mode" in
    1|yes|true) need_push=1 ;;
    0|no|false) need_push=0 ;;
    auto)
      if [ "${FERRYX_BATCH_PUSH:-1}" != "0" ] && git -C "$repo" remote get-url origin >/dev/null 2>&1; then
        need_push=1
      fi ;;
  esac

  if [ "$need_push" -eq 1 ]; then
    FX_BATCH_CI_REF="ci/batch-$(date +%s)-$$-$RANDOM"
    # Set before the push: a signal during it must still delete the ref.
    FX_BATCH_PUSHED=1
    if ! git -C "$FX_BATCH_WT" push --quiet -f origin "HEAD:refs/heads/$FX_BATCH_CI_REF" >/dev/null 2>&1; then
      echo "batch-gate: failed to push temporary ref $FX_BATCH_CI_REF to origin" >&2
      FX_BATCH_CI_REF=""
      FX_BATCH_PUSHED=0
      return 1
    fi
    git -C "$repo" fetch --quiet origin "refs/heads/$FX_BATCH_CI_REF:refs/remotes/origin/$FX_BATCH_CI_REF" >/dev/null 2>&1 || true
  fi

  echo "batch-gate: merged ${#ref_list[@]} refs onto $base ($FX_BATCH_BASE_SHA) -> $FX_BATCH_MERGED_SHA (${FX_BATCH_CI_REF:-local-only})" >&2
  return 0
}

fx_batch_prepare_single() {
  local repo="$1" push_mode="$2" ref="$3"
  FX_BATCH_REPO="$repo"
  FX_BATCH_WT=""
  FX_BATCH_CI_REF=""
  FX_BATCH_PUSHED=0
  FX_BATCH_MERGED_SHA=""
  FX_BATCH_BASE_SHA=""
  FX_BATCH_RESOLVED_REFS=""

  local sha
  sha=$(fx_batch_resolve_ref "$repo" "$ref") || {
    echo "batch-gate: cannot resolve ref '$ref'" >&2
    return 2
  }
  FX_BATCH_MERGED_SHA="$sha"
  FX_BATCH_RESOLVED_REFS="$ref=$sha"

  FX_BATCH_WT=$(fx_batch_wt_path "$repo") || {
    echo "batch-gate: failed to allocate worktree path" >&2
    return 1
  }
  git -C "$repo" worktree add --quiet --detach "$FX_BATCH_WT" "$sha" || {
    echo "batch-gate: failed to create throwaway worktree at $FX_BATCH_WT" >&2
    return 1
  }

  local need_push=0
  case "$push_mode" in
    1|yes|true) need_push=1 ;;
    0|no|false) need_push=0 ;;
    auto)
      if [ "${FERRYX_BATCH_PUSH:-1}" != "0" ] && git -C "$repo" remote get-url origin >/dev/null 2>&1; then
        need_push=1
      fi ;;
  esac

  if [ "$need_push" -eq 1 ]; then
    FX_BATCH_CI_REF="ci/batch-$(date +%s)-$$-$RANDOM"
    # Set before the push: a signal during it must still delete the ref.
    FX_BATCH_PUSHED=1
    if ! git -C "$FX_BATCH_WT" push --quiet -f origin "HEAD:refs/heads/$FX_BATCH_CI_REF" >/dev/null 2>&1; then
      echo "batch-gate: failed to push temporary ref $FX_BATCH_CI_REF to origin" >&2
      FX_BATCH_CI_REF=""
      FX_BATCH_PUSHED=0
      return 1
    fi
    git -C "$repo" fetch --quiet origin "refs/heads/$FX_BATCH_CI_REF:refs/remotes/origin/$FX_BATCH_CI_REF" >/dev/null 2>&1 || true
  fi
  return 0
}
