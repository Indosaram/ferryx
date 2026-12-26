# Preflight checks (rustfmt + target-scoped cargo check) before expensive cargo test/clippy/nextest runs.
# Intended to be sourced by scripts/farm-test/ferryx-test.sh and inlined by scripts/build-remote.sh.
# POSIX / Bash 3.2+ compatible (runs on Linux, macOS, and Windows Git Bash).
#
# Exit codes:
#   10  preflight: rustfmt failed (no check or test build runs)
#   11  preflight: cargo check failed (no test/clippy/nextest build runs), or the features
#       src-tauri enables for a split crate are unknown (no split crate runs without them)
#
# Env controls:
#   FERRYX_NO_PREFLIGHT=1             skip all preflight checks (--no-preflight)
#   FERRYX_PREFLIGHT_CHECK=auto|always|never
#                                     auto (default): runs target-scoped cargo check before
#                                     test/clippy/nextest; never skips cargo check (fmt still runs)
#   FERRYX_PREFLIGHT_SKIP_FMT=1       skip fmt inside cargo shim (e.g. after early fmt already ran)
#   FERRYX_PREFLIGHT_BASE=<ref>       base ref that selects extra changed manifests to fmt (default: origin/main)

_fx_preflight_dir=""
if [ -n "${BASH_SOURCE[0]:-}" ]; then
  _fx_preflight_dir=$(cd "$(dirname "${BASH_SOURCE[0]}")" 2>/dev/null && pwd || true)
fi
if [ -n "$_fx_preflight_dir" ] && [ -f "$_fx_preflight_dir/split-crates.sh" ]; then
  # shellcheck source=split-crates.sh
  . "$_fx_preflight_dir/split-crates.sh"
fi

fx_preflight_real_cargo() {
  local shim_dir="${1:-${FERRYX_PREFLIGHT_SHIM_DIR:-}}"
  local old_ifs="$IFS" d new_path=""
  IFS=':'
  for d in $PATH; do
    [ -n "$d" ] || continue
    [ "$d" = "$shim_dir" ] && continue
    # A nested install leaves an older wrapper on PATH; picking it would loop forever.
    [ -e "$d/.fx-cargo-shim" ] && continue
    if [ -z "$new_path" ]; then new_path="$d"; else new_path="$new_path:$d"; fi
  done
  IFS="$old_ifs"
  PATH="$new_path" type -P cargo 2>/dev/null || true
}

fx_preflight_find_manifest() {
  local dir="$1"
  while [ -n "$dir" ] && [ "$dir" != "/" ]; do
    if [ -f "$dir/Cargo.toml" ]; then
      printf '%s\n' "$dir/Cargo.toml"
      return 0
    fi
    dir=$(dirname "$dir")
  done
  if [ -f "/Cargo.toml" ]; then
    printf '/Cargo.toml\n'
    return 0
  fi
  return 1
}

# $2 as an absolute path in the shell's own spelling, relative to directory $1. Git Bash also gets
# drive-letter paths, which do not start with a slash.
fx_preflight_abs_path() {
  case "$2" in
    /*) printf '%s\n' "$2" ;;
    [A-Za-z]:[\\/]*) cygpath -u "$2" ;;
    *) printf '%s\n' "$1/$2" ;;
  esac
}

# The checkout's root, spelled like the `pwd -P` paths it is compared with: Git for Windows prints
# C:/..., while Git Bash's own paths are /c/....
fx_preflight_repo_root() {
  local top
  top=$(git -C "$1" rev-parse --show-toplevel 2>/dev/null) && [ -n "$top" ] || return 1
  (cd "$top" 2>/dev/null && pwd -P)
}

fx_preflight_changed_rs() {
  local repo_root="$1" base="${2:-origin/main}" mb=""
  git -C "$repo_root" rev-parse --verify "$base" >/dev/null 2>&1 || return 1
  mb=$(git -C "$repo_root" merge-base HEAD "$base" 2>/dev/null) || mb="$base"
  {
    git -C "$repo_root" -c core.quotePath=false diff --name-only --diff-filter=ACMRTUXB "$mb" -- '*.rs' 2>/dev/null || true
    git -C "$repo_root" -c core.quotePath=false diff --name-only --diff-filter=ACMRTUXB -- '*.rs' 2>/dev/null || true
    git -C "$repo_root" -c core.quotePath=false diff --cached --name-only --diff-filter=ACMRTUXB -- '*.rs' 2>/dev/null || true
    git -C "$repo_root" -c core.quotePath=false ls-files --others --exclude-standard -- '*.rs' 2>/dev/null || true
  } | awk 'NF && !seen[$0]++'
}

fx_preflight_changed_manifests() {
  local repo_root="$1" primary="$2" base="${3:-origin/main}"
  local primary_dir changed f dir m seen_list=""
  primary_dir=$(cd "$(dirname "$primary")" 2>/dev/null && pwd -P) || primary_dir=""
  changed=$(fx_preflight_changed_rs "$repo_root" "$base" 2>/dev/null) || return 0
  [ -n "$changed" ] || return 0
  while IFS= read -r f; do
    [ -n "$f" ] || continue
    [ -f "$repo_root/$f" ] || continue
    dir=$(cd "$(dirname "$repo_root/$f")" 2>/dev/null && pwd -P) || continue
    m=$(fx_preflight_find_manifest "$dir") || continue
    [ "$m" = "$primary" ] && continue
    case "$m" in
      "$primary_dir"/*) continue ;;
    esac
    case ":$seen_list:" in
      *":$m:"*) ;;
      *) seen_list="${seen_list:+$seen_list:}$m"; printf '%s\n' "$m" ;;
    esac
  done <<EOF
$changed
EOF
}

# Prints each manifest listed in $2 followed by the feature flags src-tauri's build enables for it, so
# a crate compiled on its own keeps the tests behind them. Fails rather than leaving any flag out.
fx_preflight_split_features() {
  local repo_root="$1" list="$2" rel features out
  [ -n "$list" ] || return 0
  if grep -q -- '--batch' "$repo_root/scripts/lib/crate-features.mjs" 2>/dev/null; then
    out=$(cd "$repo_root" && PATH="$PATH:$HOME/.bun/bin" bun scripts/lib/crate-features.mjs --batch <<EOF
$list
EOF
    ) || {
      echo "preflight: scripts/lib/crate-features.mjs could not tell which features src-tauri enables for split crates" >&2
      return 1
    }
    printf '%s\n' "$out"
    return 0
  fi
  while IFS= read -r rel; do
    [ -n "$rel" ] || continue
    features=$(cd "$repo_root" && PATH="$PATH:$HOME/.bun/bin" bun scripts/lib/crate-features.mjs "$rel" </dev/null) || {
      echo "preflight: scripts/lib/crate-features.mjs could not tell which features src-tauri enables for $rel" >&2
      return 1
    }
    printf '%s %s\n' "$rel" "$features"
  done <<EOF
$list
EOF
}

# Any violation fails. main is kept rustfmt-clean, and guessing which violations are
# "pre-existing" let real ones through (config changes, odd file names, internal errors).
fx_preflight_check_one_fmt() {
  local real_cargo="$1" manifest="$2" toolchain="${3:-}" fmt_out rc=0
  if [ -n "$toolchain" ]; then
    fmt_out=$("$real_cargo" "$toolchain" fmt --manifest-path "$manifest" --all -- --check 2>&1) || rc=$?
  else
    fmt_out=$("$real_cargo" fmt --manifest-path "$manifest" --all -- --check 2>&1) || rc=$?
  fi
  [ "$rc" -eq 0 ] && return 0
  echo "preflight: rustfmt failed (exit 10) for $manifest" >&2
  printf '%s\n' "$fmt_out" | head -n 30 >&2
  # The excerpt can stop before the last file; name them all so one fix covers them.
  printf '%s\n' "$fmt_out" | sed -n 's/^Diff in \(.*\):[0-9][0-9]*:*$/preflight: needs rustfmt: \1/p' | sort -u >&2
  return 10
}

fx_preflight_run_fmt() {
  local real_cargo="$1" manifest="$2" toolchain="${3:-}" base="${FERRYX_PREFLIGHT_BASE:-origin/main}"
  local m_dir repo_root extra_m split_list="" rel abs seen_list=":$manifest:"
  local -a manifests=("$manifest")
  m_dir=$(cd "$(dirname "$manifest")" 2>/dev/null && pwd -P) || m_dir="$PWD"
  repo_root=$(fx_preflight_repo_root "$m_dir" || true)
  if [ -n "$repo_root" ]; then
    if command -v fx_split_crates_list >/dev/null 2>&1; then
      split_list=$(fx_split_crates_list "$repo_root") || return 10
      while IFS= read -r rel; do
        [ -n "$rel" ] || continue
        abs="$repo_root/$rel"
        case "$seen_list" in
          *":$abs:"*) continue ;;
        esac
        seen_list="${seen_list}$abs:"
        manifests+=("$abs")
      done <<EOF
$split_list
EOF
    fi
    while IFS= read -r extra_m; do
      [ -n "$extra_m" ] || continue
      case "$seen_list" in
        *":$extra_m:"*) continue ;;
      esac
      seen_list="${seen_list}$extra_m:"
      manifests+=("$extra_m")
    done <<EOF
$(fx_preflight_changed_manifests "$repo_root" "$manifest" "$base")
EOF
  fi
  FX_PREFLIGHT_LAST_FMT_MANIFESTS="$seen_list"

  if [ "${#manifests[@]}" -le 1 ]; then
    fx_preflight_check_one_fmt "$real_cargo" "$manifest" "$toolchain" || return 10
    return 0
  fi

  local jobs="${FERRYX_FMT_JOBS:-8}"
  case "$jobs" in
    ''|*[!0-9]*) jobs=8 ;;
  esac
  [ "$jobs" -ge 1 ] || jobs=1
  [ "$jobs" -le 16 ] || jobs=16

  local tmp_dir idx=0 total=${#manifests[@]} failed=0
  tmp_dir=$(mktemp -d 2>/dev/null || mktemp -d -t fx-fmt) || return 10
  while [ "$idx" -lt "$total" ]; do
    local -a pids=()
    local batch_start="$idx" batch_end=$((idx + jobs))
    [ "$batch_end" -le "$total" ] || batch_end="$total"
    local i="$batch_start"
    while [ "$i" -lt "$batch_end" ]; do
      (
        if fx_preflight_check_one_fmt "$real_cargo" "${manifests[$i]}" "$toolchain" 2>"$tmp_dir/$i.err"; then
          printf '0\n' >"$tmp_dir/$i.rc"
        else
          printf '10\n' >"$tmp_dir/$i.rc"
        fi
      ) &
      pids+=("$!")
      i=$((i + 1))
    done
    local p
    for p in ${pids[@]+"${pids[@]}"}; do
      wait "$p" || true
    done
    i="$batch_start"
    while [ "$i" -lt "$batch_end" ]; do
      if [ "$(cat "$tmp_dir/$i.rc" 2>/dev/null || echo 10)" != "0" ]; then
        [ -s "$tmp_dir/$i.err" ] && cat "$tmp_dir/$i.err" >&2
        failed=1
      fi
      i=$((i + 1))
    done
    if [ "$failed" -ne 0 ]; then
      rm -rf "$tmp_dir"
      return 10
    fi
    idx="$batch_end"
  done
  rm -rf "$tmp_dir"
  return 0
}

# Cargo decides freshness by mtime. In a shared target, two checkouts that give a crate the same
# metadata hash (a path crate inside its workspace root) would otherwise link each other's build.
# The target records which checkout last built each workspace; when that differs, the in-root
# sources are touched so cargo recompiles them. On such a change the record is removed first and
# written after any run cargo finished itself, failed ones included: once the touch succeeded every
# artifact of another checkout is older than the sources, so it is rebuilt before it is used. A run
# ended by a signal records nothing. Known limit: what another cargo writes into the target while
# our run is going is not noticed (one claim per build slot).
fx_checkout_workspace_root() {
  local d="$1" top="$1"
  while [ -n "$d" ] && [ "$d" != "/" ]; do
    if [ -f "$d/Cargo.toml" ] && grep -q '^\[workspace' "$d/Cargo.toml"; then
      top="$d"
      break
    fi
    d=$(dirname "$d")
  done
  printf '%s\n' "$top"
}

# Package names of every manifest inside a workspace root, the root package included.
fx_checkout_packages() {
  find "$1" \( -name target -o -name node_modules -o -name .git -o -name src -o -name tests -o -name benches -o -name examples \) -prune -o -name Cargo.toml -print |
    while IFS= read -r m; do
      sed -n '/^\[package\]/,/^\[[^p]/s/^name *= *"\([^"]*\)".*/\1/p' "$m" | head -n 1
    done
}

# Files under target $1 that belong to the fingerprints of the packages in root $2 (debug, release
# and --target profiles, both build-dir layouts), narrowed by the remaining find arguments.
fx_checkout_fingerprints() {
  local tdir="$1" root="$2" name d
  shift 2
  local -a dirs=() match=()
  for d in "$tdir"/*/.fingerprint "$tdir"/*/*/.fingerprint "$tdir"/*/build "$tdir"/*/*/build; do
    [ -d "$d" ] && dirs+=("$d")
  done
  for name in $(fx_checkout_packages "$root"); do
    [ ${#match[@]} -eq 0 ] || match+=(-o)
    match+=(-path "*/.fingerprint/$name-????????????????/*" -o -path "*/build/$name/????????????????/*")
  done
  [ ${#dirs[@]} -gt 0 ] && [ ${#match[@]} -gt 0 ] || return 0
  find "${dirs[@]}" -type f \( "${match[@]}" \) "$@" 2>/dev/null
}

# True when marker $2 (in target $1) names root $3 and nothing has written those packages since:
# a build that bypassed this wrapper leaves fingerprints newer than the record.
fx_checkout_trusted() {
  [ "$(cat "$2" 2>/dev/null)" = "$3" ] && [ -z "$(fx_checkout_fingerprints "$1" "$3" -newer "$2" -print | head -n 1)" ]
}

# True when config file $1 sets target-dir: dotted, under [build], or in an inline table.
fx_checkout_names_target_dir() {
  grep -Eq '^[^#]*target-dir[[:space:]]*=' "$1"
}

# Whether a cargo config that applies from directory $1 names a target directory.
fx_checkout_config_sets_target() {
  local d="$1" f
  while :; do
    for f in "$d/.cargo/config.toml" "$d/.cargo/config"; do
      [ -f "$f" ] && fx_checkout_names_target_dir "$f" && return 0
    done
    [ -n "$d" ] && [ "$d" != "/" ] || break
    d=$(dirname "$d")
  done
  for f in "${CARGO_HOME:-$HOME/.cargo}/config.toml" "${CARGO_HOME:-$HOME/.cargo}/config"; do
    [ -f "$f" ] && fx_checkout_names_target_dir "$f" && return 0
  done
  return 1
}

fx_checkout_touch() {
  local root="$1" rel="$2" tdir="$3" m
  # A build script's binary and output are shared by checkouts too, whatever it asks cargo to
  # watch, so drop its fingerprints: it is compiled and run again from this checkout.
  fx_checkout_fingerprints "$tdir" "$root" \( -name 'build-script-*' -o -name 'run-build-script-*' \) \
    -exec rm -f {} + || return 1
  # src-tauri's own package depends on crates outside its root, so its hash already differs per
  # checkout and keeps its incremental state; only the crates vendored inside the root collide.
  if [ "$rel" = "src-tauri" ] && grep -Eq '^[^#]*path *= *"\.\./' "$root/Cargo.toml"; then
    find "$root" -mindepth 2 \( -name target -o -name node_modules -o -name .git -o -path "$tdir" \) -prune \
      -o -name Cargo.toml -print | while IFS= read -r m; do
      find "${m%/Cargo.toml}" \( -name target -o -name .git \) -prune -o -type f -exec touch -c {} + || exit 1
    done
  else
    find "$root" \( -name target -o -name node_modules -o -name .git -o -path "$tdir" \) -prune \
      -o -type f -exec touch -c {} +
  fi
}

# A command can export RUSTC_WRAPPER after build-env.sh set it, and a bare sccache (or an empty
# value) then skips the shared cache and its base dirs. Only sccache-wrap may stand in for those.
# On Windows --fx-env names sccache.exe on purpose. `cargo --config build.rustc-wrapper` is not seen.
fx_rustc_wrapper() {
  local wrap="$HOME/.local/bin/sccache-wrap" name value
  [ "${FERRYX_SCCACHE_DISABLE:-0}" != "1" ] && [ -x "$wrap" ] || return 0
  case "$(uname -s)" in Linux|Darwin) ;; *) return 0 ;; esac
  if [ -n "${RUSTC_WRAPPER+set}" ]; then
    name=RUSTC_WRAPPER value=$RUSTC_WRAPPER
  elif [ -n "${CARGO_BUILD_RUSTC_WRAPPER+set}" ]; then
    name=CARGO_BUILD_RUSTC_WRAPPER value=$CARGO_BUILD_RUSTC_WRAPPER
  else
    return 0
  fi
  case "$value" in ""|sccache|*/sccache) ;; *) return 0 ;; esac
  echo "preflight: replaced $name='$value' with $wrap" >&2
  export RUSTC_WRAPPER="$wrap"
  unset CARGO_BUILD_RUSTC_WRAPPER
}

fx_fresh_cargo() {
  local real="$1" a prev="" sub="" manifest="" tdir="" wd="$PWD" config_target=0
  local -a config_args=()
  shift
  fx_rustc_wrapper
  for a in "$@"; do
    case "$prev" in
      --manifest-path) manifest="$a"; prev=""; continue ;;
      --target-dir) tdir="$a"; prev=""; continue ;;
      -C) wd=$(cd "$wd" && cd "$a" && pwd); prev=""; continue ;;
      --config) config_args+=(--config "$a"); prev=""; continue ;;
      --path) [ "$sub" != "install" ] || manifest="$a/Cargo.toml"; prev=""; continue ;;
      ?*) prev=""; continue ;;
    esac
    case "$a" in
      --) break ;;
      --manifest-path|--target-dir|-C|--config|--color|-Z|--path) prev="$a" ;;
      --config=*) config_args+=(--config "${a#*=}") ;;
      --path=*) [ "$sub" != "install" ] || manifest="${a#*=}/Cargo.toml" ;;
      --manifest-path=*) manifest="${a#*=}" ;;
      --target-dir=*) tdir="${a#*=}" ;;
      +*|-*) ;;
      *) [ -n "$sub" ] || sub="$a" ;;
    esac
  done
  # Only subcommands known not to build are passed through; anything else may (tauri, llvm-cov,
  # install, fix, an alias).
  case "$sub" in
    ""|add|clean|config|fetch|fmt|generate-lockfile|help|info|init|locate-project|login|logout|metadata|new|owner|pkgid|read-manifest|remove|report|search|tree|update|vendor|verify-project|version|yank)
      "$real" "$@"; return ;;
  esac
  for a in ${config_args[@]+"${config_args[@]}"}; do
    case "$a" in
      *target-dir*=*) config_target=1 ;;
      --config) ;;
      *) a=$(fx_preflight_abs_path "$wd" "$a") || return 1
         [ -f "$a" ] && fx_checkout_names_target_dir "$a" && config_target=1 ;;
    esac
  done

  if [ -z "$manifest" ]; then
    # `cargo tauri` also runs from the repository root.
    [ "$sub" != "tauri" ] || [ ! -f "$wd/src-tauri/Cargo.toml" ] || manifest="$wd/src-tauri/Cargo.toml"
  fi
  if [ -z "$manifest" ]; then
    manifest=$(fx_preflight_find_manifest "$wd") || { "$real" "$@"; return; }
  else
    manifest=$(fx_preflight_abs_path "$wd" "$manifest") || return 1
  fi
  [ -f "$manifest" ] || { "$real" "$@"; return; }

  local root repo rel marker rc=0
  root=$(cd "$(dirname "$manifest")" && pwd -P) || return 1
  root=$(fx_checkout_workspace_root "$root")
  repo=$(fx_preflight_repo_root "$root") || repo=$(dirname "$root")
  rel=${root#"$repo"/}
  [ "$rel" != "$root" ] || rel="."
  # --target-dir, then --config, then the environment, then config files: cargo's own order.
  [ -n "$tdir" ] || [ "$config_target" -eq 1 ] || tdir=${CARGO_TARGET_DIR:-${CARGO_BUILD_TARGET_DIR:-}}
  if [ -z "$tdir" ] && { [ "$config_target" -eq 1 ] || fx_checkout_config_sets_target "$wd"; }; then
    tdir=$(cd "$wd" && "$real" metadata --no-deps --format-version 1 --manifest-path "$manifest" \
      ${config_args[@]+"${config_args[@]}"} 2>/dev/null | sed -n 's/.*"target_directory":"\([^"]*\)".*/\1/p' | sed 's/\\\\/\\/g')
    if [ -z "$tdir" ]; then
      echo "preflight: a cargo config sets target-dir and cargo metadata could not resolve it; pass --target-dir" >&2
      return 1
    fi
  fi
  tdir=${tdir:-$root/target}
  tdir=$(fx_preflight_abs_path "$wd" "$tdir") || return 1
  marker="$tdir/.fx-checkout.$(printf '%s' "$rel" | tr '/' '_')"

  # A cargo started by the build or its tests must not touch sources mid-build.
  case ":${FERRYX_CHECKOUT_HELD:-}:" in
    *":$marker=$root:"*) "$real" "$@"; return ;;
  esac
  if ! fx_checkout_trusted "$tdir" "$marker" "$root"; then
    rm -f "$marker"
    fx_checkout_touch "$root" "$rel" "$tdir" || {
      echo "preflight: could not touch sources under $root; refusing to build a possibly stale target" >&2
      return 1
    }
  fi
  # This run also builds packages recorded by this checkout's other workspaces (path dependencies);
  # records that are trustworthy now stay so after it. Pre-filter in one find pass against the
  # oldest candidate marker so 48 split crates do not trigger 48 separate fingerprint scans.
  local m other oldest_m=""
  local -a cand_siblings=() cand_roots=() siblings=()
  for m in "$tdir"/.fx-checkout.*; do
    [ -f "$m" ] && [ "$m" != "$marker" ] || continue
    other=$(cat "$m")
    case "$other" in
      "$repo"|"$repo"/*)
        cand_siblings+=("$m")
        cand_roots+=("$other")
        if [ -z "$oldest_m" ] || [ "$m" -ot "$oldest_m" ]; then
          oldest_m="$m"
        fi
        ;;
    esac
  done
  if [ ${#cand_siblings[@]} -gt 0 ]; then
    local -a fp_dirs=()
    local fp_d
    for fp_d in "$tdir"/*/.fingerprint "$tdir"/*/*/.fingerprint "$tdir"/*/build "$tdir"/*/*/build; do
      [ -d "$fp_d" ] && fp_dirs+=("$fp_d")
    done
    if [ ${#fp_dirs[@]} -eq 0 ] || [ -z "$(find "${fp_dirs[@]}" -type f -newer "$oldest_m" -print 2>/dev/null | head -n 1)" ]; then
      siblings=("${cand_siblings[@]}")
    else
      local si=0
      while [ "$si" -lt "${#cand_siblings[@]}" ]; do
        if fx_checkout_trusted "$tdir" "${cand_siblings[$si]}" "${cand_roots[$si]}"; then
          siblings+=("${cand_siblings[$si]}")
        fi
        si=$((si + 1))
      done
    fi
  fi
  FERRYX_CHECKOUT_HELD="${FERRYX_CHECKOUT_HELD:-}:$marker=$root" "$real" "$@" || rc=$?
  if [ "$rc" -lt 128 ]; then
    mkdir -p "$tdir" && printf '%s\n' "$root" >"$marker"
  else
    # Kept only if it named this checkout: what the ended run wrote is this checkout's too.
    touch -c "$marker"
  fi
  [ ${#siblings[@]} -eq 0 ] || touch -c "${siblings[@]}"
  return "$rc"
}

fx_preflight_cargo_wrapper() {
  local real_cargo
  real_cargo=$(fx_preflight_real_cargo "${FERRYX_PREFLIGHT_SHIM_DIR:-}")
  if [ -z "$real_cargo" ]; then
    echo "preflight: real cargo not found on PATH" >&2
    return 127
  fi

  if [ "$#" -eq 0 ]; then
    exec "$real_cargo"
  fi
  if [ "${FERRYX_NO_PREFLIGHT:-0}" = "1" ] || [ "${FERRYX_PREFLIGHT:-1}" = "0" ] || [ "${_FERRYX_IN_PREFLIGHT:-0}" = "1" ]; then
    fx_fresh_cargo "$real_cargo" "$@"
    exit
  fi

  local toolchain="" subcmd="" sub_subcmd="" workdir="$PWD"
  local manifest="" seen_sep=0 has_help=0 has_filter=0
  local has_lib=0 has_tests=0 has_bins=0 has_all_targets=0 has_profile=0
  local has_explicit_target=0 has_named_target=0 has_all_features=0
  local -a check_pkg_args=()
  local -a check_target_args=()
  local -a split_common_args=()
  local -a split_test_args=()
  local -a pre_filter_args=()
  local -a test_bin_args=()

  local args=("$@")
  local i=0 n=${#args[@]} tok
  while [ "$i" -lt "$n" ]; do
    tok="${args[$i]}"
    if [ "$seen_sep" -eq 1 ]; then
      test_bin_args+=("$tok")
      case "$tok" in
        --nocapture|--exact|--ignored|--include-ignored|--list|--quiet|-q|--show-output|--test-threads=*|--format=*|-Z*) ;;
        -*) ;;
        *) has_filter=1 ;;
      esac
      i=$((i + 1))
      continue
    fi
    if [ "$tok" = "--" ]; then
      seen_sep=1
      i=$((i + 1))
      continue
    fi
    if [ -z "$subcmd" ]; then
      case "$tok" in
        +*) toolchain="$tok"; i=$((i + 1)); continue ;;
        -h|--help|-V|--version) has_help=1; break ;;
        --manifest-path=*)
          manifest="${tok#--manifest-path=}"
          check_pkg_args+=("$tok")
          i=$((i + 1)); continue ;;
        --manifest-path)
          [ $((i + 1)) -lt "$n" ] && manifest="${args[$((i + 1))]}"
          check_pkg_args+=("$tok" "${args[$((i + 1))]:-}")
          i=$((i + 2)); continue ;;
        -C)
          if [ $((i + 1)) -lt "$n" ]; then
            workdir=$(fx_preflight_abs_path "$workdir" "${args[$((i + 1))]}") || exit 1
          fi
          i=$((i + 2)); continue ;;
        -q|--quiet|-v|--verbose|--offline|--locked|--frozen)
          check_pkg_args+=("$tok")
          split_common_args+=("$tok")
          i=$((i + 1)); continue ;;
        --color|--config|-Z)
          i=$((i + 2)); continue ;;
        --color=*|--config=*)
          i=$((i + 1)); continue ;;
        -*)
          i=$((i + 1)); continue ;;
        *)
          subcmd="$tok"
          i=$((i + 1)); continue ;;
      esac
    fi

    if [ "$subcmd" = "nextest" ] && [ -z "$sub_subcmd" ]; then
      case "$tok" in
        -h|--help|-V|--version) has_help=1; break ;;
        -*) i=$((i + 1)); continue ;;
        *) sub_subcmd="$tok"; i=$((i + 1)); continue ;;
      esac
    fi

    case "$tok" in
      -h|--help|-V|--version) has_help=1; break ;;
      --manifest-path=*)
        manifest="${tok#--manifest-path=}"
        check_pkg_args+=("$tok")
        i=$((i + 1)) ;;
      --manifest-path)
        [ $((i + 1)) -lt "$n" ] && manifest="${args[$((i + 1))]}"
        check_pkg_args+=("$tok" "${args[$((i + 1))]:-}")
        i=$((i + 2)) ;;
      -p|--package|-F|--features)
        check_pkg_args+=("$tok" "${args[$((i + 1))]:-}")
        i=$((i + 2)) ;;
      --target|--target-dir)
        check_pkg_args+=("$tok" "${args[$((i + 1))]:-}")
        split_common_args+=("$tok" "${args[$((i + 1))]:-}")
        i=$((i + 2)) ;;
      -j|--jobs)
        split_common_args+=("$tok" "${args[$((i + 1))]:-}")
        i=$((i + 2)) ;;
      --jobs=*)
        split_common_args+=("$tok")
        i=$((i + 1)) ;;
      # nextest's own --profile (-P) is not a cargo profile; its --cargo-profile is.
      --profile|--cargo-profile|-P)
        if [ "$subcmd" != "nextest" ] || [ "$tok" = "--cargo-profile" ]; then
          has_profile=1
          check_pkg_args+=(--profile "${args[$((i + 1))]:-}")
        fi
        split_test_args+=("$tok" "${args[$((i + 1))]:-}")
        i=$((i + 2)) ;;
      --profile=*|--cargo-profile=*)
        if [ "$subcmd" != "nextest" ] || [ "${tok%%=*}" = "--cargo-profile" ]; then
          has_profile=1
          check_pkg_args+=("--profile=${tok#*=}")
        fi
        split_test_args+=("$tok")
        i=$((i + 1)) ;;
      --message-format|--artifact-dir|--exclude|--color|--config|-Z)
        i=$((i + 2)) ;;
      --message-format=*|--artifact-dir=*|--exclude=*|--color=*|--config=*|-j*)
        i=$((i + 1)) ;;
      --package=*|--features=*)
        check_pkg_args+=("$tok")
        i=$((i + 1)) ;;
      --target=*|--target-dir=*)
        check_pkg_args+=("$tok")
        split_common_args+=("$tok")
        i=$((i + 1)) ;;
      --all-features)
        has_all_features=1
        check_pkg_args+=("$tok")
        split_common_args+=("$tok")
        i=$((i + 1)) ;;
      -E|--filterset|--filter-expr|--partition|--retries|--test-threads)
        split_test_args+=("$tok" "${args[$((i + 1))]:-}")
        i=$((i + 2)) ;;
      --workspace|--all|--no-default-features)
        check_pkg_args+=("$tok")
        i=$((i + 1)) ;;
      --offline|--locked|--frozen)
        check_pkg_args+=("$tok")
        split_common_args+=("$tok")
        i=$((i + 1)) ;;
      --release)
        has_profile=1
        check_pkg_args+=("$tok")
        split_test_args+=("$tok")
        i=$((i + 1)) ;;
      --no-run|--no-fail-fast)
        split_test_args+=("$tok")
        i=$((i + 1)) ;;
      --lib)
        has_lib=1; has_explicit_target=1
        check_target_args+=("$tok")
        split_test_args+=("$tok")
        i=$((i + 1)) ;;
      --tests)
        has_tests=1; has_explicit_target=1
        check_target_args+=("$tok")
        split_test_args+=("$tok")
        i=$((i + 1)) ;;
      --bins)
        has_bins=1; has_explicit_target=1
        check_target_args+=("$tok")
        split_test_args+=("$tok")
        i=$((i + 1)) ;;
      --all-targets)
        has_all_targets=1; has_explicit_target=1
        check_target_args+=("$tok")
        split_test_args+=("$tok")
        i=$((i + 1)) ;;
      --test|--bin|--example|--bench)
        has_explicit_target=1; has_named_target=1
        check_target_args+=("$tok" "${args[$((i + 1))]:-}")
        i=$((i + 2)) ;;
      --test=*|--bin=*|--example=*|--bench=*)
        has_explicit_target=1; has_named_target=1
        check_target_args+=("$tok")
        i=$((i + 1)) ;;
      --examples|--benches)
        has_explicit_target=1
        check_target_args+=("$tok")
        i=$((i + 1)) ;;
      *)
        if { [ "$subcmd" = "test" ] || [ "$subcmd" = "nextest" ]; } && [ "${tok#-}" = "$tok" ]; then
          has_filter=1
          pre_filter_args+=("$tok")
        fi
        i=$((i + 1)) ;;
    esac
  done

  if [ "$has_help" -eq 1 ]; then
    exec "$real_cargo" "$@"
  fi
  # Every non-preflight path below still goes through the checkout record.

  case "$subcmd" in
    test|clippy) ;;
    nextest) [ "$sub_subcmd" = "run" ] || { fx_fresh_cargo "$real_cargo" "$@"; exit; } ;;
    *) fx_fresh_cargo "$real_cargo" "$@"; exit ;;
  esac

  if [ -z "$manifest" ]; then
    manifest=$(fx_preflight_find_manifest "$workdir") || { fx_fresh_cargo "$real_cargo" "$@"; exit; }
  else
    manifest=$(fx_preflight_abs_path "$workdir" "$manifest") || exit 1
  fi
  [ -f "$manifest" ] || { fx_fresh_cargo "$real_cargo" "$@"; exit; }
  manifest="$(cd "$(dirname "$manifest")" 2>/dev/null && pwd -P)/$(basename "$manifest")"

  export _FERRYX_IN_PREFLIGHT=1

  if [ "${FERRYX_PREFLIGHT_SKIP_FMT:-0}" != "1" ]; then
    local fmt_sig="" fmt_cached=0 fmt_cache_file=""
    fmt_sig=$(fx_preflight_tree_sig "$(dirname "$manifest")")
    if [ -n "$fmt_sig" ] && [ "${FERRYX_PREFLIGHT_SKIP_FMT_SIG:-}" = "$fmt_sig" ]; then
      if [ "${FERRYX_PREFLIGHT_SKIP_FMT_MANIFEST:-}" = "$manifest" ]; then
        fmt_cached=1
      else
        case "${FERRYX_PREFLIGHT_SKIP_FMT_MANIFESTS:-}" in
          *":$manifest:"*) fmt_cached=1 ;;
        esac
      fi
    fi
    if [ "$fmt_cached" -eq 0 ] && [ -n "${FERRYX_PREFLIGHT_SHIM_DIR:-}" ] && [ -f "$FERRYX_PREFLIGHT_SHIM_DIR/.fx-fmt-ok" ]; then
      fmt_cache_file="$FERRYX_PREFLIGHT_SHIM_DIR/.fx-fmt-ok"
      local cached_sig="" cached_manifests=""
      cached_sig=$(sed -n '1p' "$fmt_cache_file" 2>/dev/null || true)
      cached_manifests=$(sed -n '2p' "$fmt_cache_file" 2>/dev/null || true)
      if [ -n "$fmt_sig" ] && [ "$cached_sig" = "$fmt_sig|${FERRYX_PREFLIGHT_BASE:-origin/main}" ]; then
        case "$cached_manifests" in
          *":$manifest:"*) fmt_cached=1 ;;
        esac
      fi
    fi
    if [ "$fmt_cached" -eq 0 ]; then
      local t0_fmt t1_fmt
      FX_PREFLIGHT_LAST_FMT_MANIFESTS=":$manifest:"
      t0_fmt=$(date +%s)
      if ! fx_preflight_run_fmt "$real_cargo" "$manifest" "$toolchain"; then
        exit 10
      fi
      t1_fmt=$(date +%s)
      echo "preflight: rustfmt ok ($((t1_fmt - t0_fmt))s)" >&2
      if [ -n "${FERRYX_PREFLIGHT_SHIM_DIR:-}" ] && [ -n "$fmt_sig" ]; then
        printf '%s\n%s\n' "$fmt_sig|${FERRYX_PREFLIGHT_BASE:-origin/main}" "$FX_PREFLIGHT_LAST_FMT_MANIFESTS" >"$FERRYX_PREFLIGHT_SHIM_DIR/.fx-fmt-ok" 2>/dev/null || true
      fi
    fi
  fi

  local repo_root="" split_list="" split_runs="" rel="" abs="" features=""
  repo_root=$(fx_preflight_repo_root "$(dirname "$manifest")" || true)
  if [ -n "$repo_root" ] && command -v fx_split_crates_list >/dev/null 2>&1; then
    split_list=$(fx_split_crates_list "$repo_root") || exit 11
  fi
  # The list with each crate's feature flags; read once src-tauri itself passed, when first needed.
  [ "$has_all_features" -eq 0 ] || split_runs="$split_list"

  local check_mode="${FERRYX_PREFLIGHT_CHECK:-auto}"
  local run_check=1
  case "$check_mode" in
    never|0|off|false) run_check=0 ;;
    always|1|on|true) run_check=1 ;;
    auto|*) run_check=1 ;;
  esac

  if [ "$run_check" -eq 1 ]; then
    local -a final_check_args=()
    [ -n "$toolchain" ] && final_check_args+=("$toolchain")
    final_check_args+=(check)
    if [ ${#check_pkg_args[@]} -gt 0 ]; then
      final_check_args+=(${check_pkg_args[@]+"${check_pkg_args[@]}"})
    else
      final_check_args+=(--manifest-path "$manifest")
    fi
    if [ "$has_explicit_target" -eq 0 ]; then
      final_check_args+=(--tests)
    else
      if [ "$has_lib" -eq 1 ] && [ "$has_tests" -eq 0 ] && [ "$has_all_targets" -eq 0 ] && [ "$has_profile" -eq 0 ]; then
        final_check_args+=(--profile test)
      elif [ "$has_bins" -eq 1 ] && [ "$has_tests" -eq 0 ] && [ "$has_all_targets" -eq 0 ] && [ "$has_profile" -eq 0 ]; then
        final_check_args+=(--profile test)
      fi
      final_check_args+=(${check_target_args[@]+"${check_target_args[@]}"})
    fi

    local t0_chk t1_chk chk_rc=0
    t0_chk=$(date +%s)
    fx_fresh_cargo "$real_cargo" "${final_check_args[@]}" || chk_rc=$?
    t1_chk=$(date +%s)
    if [ "$chk_rc" -ne 0 ]; then
      echo "preflight: cargo check failed (exit 11; cargo exited $chk_rc) in $((t1_chk - t0_chk))s" >&2
      exit 11
    fi
    echo "preflight: cargo check ok ($((t1_chk - t0_chk))s)" >&2

    if [ "$has_named_target" -eq 0 ] && [ -n "$repo_root" ] && [ -n "$split_list" ] && [ "$manifest" = "$repo_root/src-tauri/Cargo.toml" ]; then
      [ -n "$split_runs" ] || split_runs=$(fx_preflight_split_features "$repo_root" "$split_list") || exit 11
      while read -r rel features; do
        [ -n "$rel" ] || continue
        abs="$repo_root/$rel"
        [ "$abs" = "$manifest" ] && continue
        local -a split_args=()
        [ -n "$toolchain" ] && split_args+=("$toolchain")
        # shellcheck disable=SC2206 # the flags are separate words
        split_args+=(check --manifest-path "$abs" $features --tests)
        [ ${#split_common_args[@]} -gt 0 ] && split_args+=(${split_common_args[@]+"${split_common_args[@]}"})
        chk_rc=0
        t0_chk=$(date +%s)
        fx_fresh_cargo "$real_cargo" "${split_args[@]}" || chk_rc=$?
        t1_chk=$(date +%s)
        if [ "$chk_rc" -ne 0 ]; then
          echo "preflight: cargo check failed (exit 11; split manifest $rel exited $chk_rc) in $((t1_chk - t0_chk))s" >&2
          exit 11
        fi
        echo "preflight: cargo check ok ($rel, $((t1_chk - t0_chk))s)" >&2
      done <<EOF
$split_runs
EOF
    fi
  fi

  unset _FERRYX_IN_PREFLIGHT
  if { [ "$subcmd" = "test" ] || [ "$subcmd" = "nextest" ]; } && [ "$has_named_target" -eq 0 ] && [ -n "$repo_root" ] && [ -n "$split_list" ] && [ "$manifest" = "$repo_root/src-tauri/Cargo.toml" ]; then
    local test_rc=0 split_rc=0
    fx_fresh_cargo "$real_cargo" "$@" || test_rc=$?
    if [ "$test_rc" -ne 0 ]; then
      exit "$test_rc"
    fi
    [ -n "$split_runs" ] || split_runs=$(fx_preflight_split_features "$repo_root" "$split_list") || exit 11
    while read -r rel features; do
      [ -n "$rel" ] || continue
      abs="$repo_root/$rel"
      [ "$abs" = "$manifest" ] && continue
      local -a split_run_args=()
      [ -n "$toolchain" ] && split_run_args+=("$toolchain")
      # A filter that matches nothing in a split crate passes, as it does with cargo test.
      if [ "$subcmd" = "nextest" ]; then
        split_run_args+=(nextest run --no-tests=pass --manifest-path "$abs")
      else
        split_run_args+=(test --manifest-path "$abs")
      fi
      # shellcheck disable=SC2206 # the flags are separate words
      split_run_args+=($features)
      [ ${#split_common_args[@]} -gt 0 ] && split_run_args+=(${split_common_args[@]+"${split_common_args[@]}"})
      local sel
      for sel in ${split_test_args[@]+"${split_test_args[@]}"}; do
        # --lib on a bin-only crate is an error in cargo; its unit tests are in the binaries.
        if [ "$sel" = "--lib" ] && [ ! -f "${abs%/Cargo.toml}/src/lib.rs" ] && ! grep -q '^\[lib\]' "$abs"; then
          sel="--bins"
        fi
        split_run_args+=("$sel")
      done
      [ ${#pre_filter_args[@]} -gt 0 ] && split_run_args+=(${pre_filter_args[@]+"${pre_filter_args[@]}"})
      [ ${#test_bin_args[@]} -gt 0 ] && split_run_args+=(-- ${test_bin_args[@]+"${test_bin_args[@]}"})
      split_rc=0
      fx_fresh_cargo "$real_cargo" "${split_run_args[@]}" || split_rc=$?
      if [ "$split_rc" -ne 0 ]; then
        exit "$split_rc"
      fi
    done <<EOF
$split_runs
EOF
    exit 0
  fi
  fx_fresh_cargo "$real_cargo" "$@"
  exit
}

# Identifies the checkout's content, so an early fmt result is not reused after it changed.
fx_preflight_tree_sig() {
  local root
  root=$(git -C "$1" rev-parse --show-toplevel 2>/dev/null) || return 0
  {
    git -C "$root" rev-parse HEAD
    git -C "$root" diff HEAD
    (cd "$root" && git ls-files -z --others --exclude-standard | xargs -0 cksum)
  } 2>/dev/null | cksum
}

fx_preflight_early_fmt() {
  local cmd="$1"
  [ "${FERRYX_NO_PREFLIGHT:-0}" = "1" ] && return 0
  [ "${FERRYX_PREFLIGHT:-1}" = "0" ] && return 0
  printf '%s' "$cmd" | grep -Eq '(^|[^[:alnum:]_-])cargo([[:space:]]+\+[^[:space:]]+)?[[:space:]]+(test|clippy|nextest)\b' || return 0
  local real_cargo manifest=""
  real_cargo=$(fx_preflight_real_cargo "${FERRYX_PREFLIGHT_SHIM_DIR:-}")
  [ -n "$real_cargo" ] || return 0

  manifest=$(printf '%s\n' "$cmd" | sed -n -E 's/.*--manifest-path[=[:space:]]+([^[:space:]"'\'']+).*/\1/p' | head -n 1)
  if [ -z "$manifest" ]; then
    if [ -f "src-tauri/Cargo.toml" ]; then
      manifest="$PWD/src-tauri/Cargo.toml"
    else
      manifest=$(fx_preflight_find_manifest "$PWD" 2>/dev/null || true)
    fi
  else
    manifest=$(fx_preflight_abs_path "$PWD" "$manifest") || return 0
  fi
  [ -n "$manifest" ] && [ -f "$manifest" ] || return 0
  manifest="$(cd "$(dirname "$manifest")" 2>/dev/null && pwd -P)/$(basename "$manifest")"
  local t0 t1
  t0=$(date +%s)
  FX_PREFLIGHT_LAST_FMT_MANIFESTS=":$manifest:"
  fx_preflight_run_fmt "$real_cargo" "$manifest" || return 10
  t1=$(date +%s)
  echo "preflight: early rustfmt ok ($((t1 - t0))s)" >&2
  export FERRYX_PREFLIGHT_SKIP_FMT_MANIFEST="$manifest"
  export FERRYX_PREFLIGHT_SKIP_FMT_MANIFESTS="$FX_PREFLIGHT_LAST_FMT_MANIFESTS"
  FERRYX_PREFLIGHT_SKIP_FMT_SIG=$(fx_preflight_tree_sig "$(dirname "$manifest")")
  export FERRYX_PREFLIGHT_SKIP_FMT_SIG
  return 0
}

# Installed even without preflight: the wrapper also keeps shared targets fresh.
fx_preflight_install_shim() {
  local shim_dir lib_file
  shim_dir=$(mktemp -d 2>/dev/null || mktemp -d -t fx-preflight) || return 1
  lib_file="$shim_dir/gate-preflight.sh"
  local -a fns=(
    fx_preflight_real_cargo
    fx_preflight_find_manifest
    fx_preflight_abs_path
    fx_preflight_repo_root
    fx_preflight_changed_rs
    fx_preflight_changed_manifests
    fx_preflight_split_features
    fx_preflight_check_one_fmt
    fx_preflight_run_fmt
    fx_preflight_tree_sig
    fx_checkout_workspace_root
    fx_checkout_packages
    fx_checkout_fingerprints
    fx_checkout_trusted
    fx_checkout_names_target_dir
    fx_checkout_config_sets_target
    fx_checkout_touch
    fx_rustc_wrapper
    fx_fresh_cargo
    fx_preflight_cargo_wrapper
  )
  if command -v fx_split_crates_list >/dev/null 2>&1; then
    fns+=(fx_split_crates_list)
  fi
  declare -f "${fns[@]}" > "$lib_file"
  cat > "$shim_dir/cargo" <<SHIM
#!/usr/bin/env bash
set -uo pipefail
export FERRYX_PREFLIGHT_SHIM_DIR='$shim_dir'
. '$lib_file'
fx_preflight_cargo_wrapper "\$@"
SHIM
  : >"$shim_dir/.fx-cargo-shim"
  chmod +x "$shim_dir/cargo"
  export FERRYX_PREFLIGHT_SHIM_DIR="$shim_dir"
  export PATH="$shim_dir:$PATH"
  fx_preflight_export_cargo
}

# A login shell (bash -lc) rebuilds PATH from the profile; an exported function still wins there.
fx_preflight_export_cargo() {
  # Otherwise PATH order stands, so a cargo someone prepends later is still the one that runs.
  cargo() {
    if ! shopt -q login_shell; then
      case ":$PATH:" in *":$FERRYX_PREFLIGHT_SHIM_DIR:"*) command cargo "$@"; return ;; esac
    fi
    "$FERRYX_PREFLIGHT_SHIM_DIR/cargo" "$@"
  }
  export -f cargo
}

fx_preflight_cleanup_shim() {
  [ -n "${FERRYX_PREFLIGHT_SHIM_DIR:-}" ] || return 0
  unset -f cargo 2>/dev/null || true
  rm -rf -- "$FERRYX_PREFLIGHT_SHIM_DIR" 2>/dev/null || true
  unset FERRYX_PREFLIGHT_SHIM_DIR
}
