#!/usr/bin/env bash
set -u

HERE=$(cd "$(dirname "$0")" && pwd)
. "$HERE/lib/build-host-claims.sh" || { echo "build-remote: claim library missing: $HERE/lib/build-host-claims.sh" >&2; exit 2; }
prune_target=$(cat "$HERE/lib/prune-shared-target.sh") || { echo "build-remote: target pruning missing: $HERE/lib/prune-shared-target.sh" >&2; exit 2; }
scc_build_env=$(cat "$HERE/sccache/build-env.sh") || { echo "build-remote: sccache build env missing: $HERE/sccache/build-env.sh" >&2; exit 2; }
# Names the copy of this checkout's wrapper that ensure-host.sh keeps on the host.
scc_build_env="fx_scc_sum=$(cksum <"$HERE/sccache/sccache-wrap" | tr ' ' -)
$scc_build_env"
# The revision the local daemon's handshake must name: DAEMON_PROTOCOL_VERSION in
# crates/ferryx-daemon-client/src/daemon/protocol.rs. Change both together.
FX_DAEMON_PROTOCOL_VERSION=6
# The relay transport's markers: the first line an exec'd command prints, and the line a
# terminal-session run prints when it failed before the command could have been typed.
FX_EXEC_STARTED=__FERRYX_STARTED__
FX_NOT_STARTED=__FERRYX_NOT_STARTED__

usage() {
  cat >&2 <<'MSG'
usage: scripts/build-remote.sh [--os <linux|darwin|windows>] [--no-preflight] [--ref <r>...] [--refs <r1,r2,...>] [--base <ref>] [--attribute] <slug> -- <command...>
  --os            pick only a host of that OS (forwarded to the picker; same filter as
                  FERRYX_BUILD_OS, win32 is accepted for windows)
  --no-preflight  skip rustfmt and cargo check preflight (same as FERRYX_NO_PREFLIGHT=1)
  --ref / --refs  merge one or more refs onto --base in a throwaway worktree and run once
  --base          base ref for batch mode (default: origin/main)
  --attribute     on a red batch gate, rerun only the failing command per ref
  <slug>          short name for this run, used in the log path (lowercase, - only)
  command         executed on the picked host, via that host's transport
env (passed to scripts/pick-build-host.sh):
  FERRYX_BUILD_OS=linux|darwin|windows   pick only a host running that OS
  FERRYX_BUILD_NO_CLOUD=1                never fall back to a cloud sandbox
  FERRYX_NO_PREFLIGHT=1                  skip preflight checks
  FERRYX_PREFLIGHT_CHECK=auto|always|never
env (relay transport, terminal-session fallback only):
  FERRYX_BUILD_RELAY_TIMEOUT=<seconds>   stop waiting for the command after this long
                                         (default 14400); its host heartbeat keeps the
                                         host busy until it really ends
Every run compiles through sccache: before the command, scripts/sccache/ensure-host.sh installs
or refreshes the host's sccache setup (including the Mac's s3.env with the R2 bucket token), the command runs with RUSTC_WRAPPER from `sccache-wrap --fx-env`, and the run ends
with the cache location and this run's requests/hits.
exit: remote status; 2 usage, 3 no idle host, 4 no roster, 5 claim not ours,
      6 sccache could not be set up on the host (nothing was run),
      10 preflight rustfmt failed, 11 preflight cargo check failed,
      12 batch merge conflict, 13 batch command never started (worktree setup or
      the host failed), 75 the host's build lock stayed taken, 1 untrusted status
MSG
  exit 2
}

pick_os=""
no_preflight="${FERRYX_NO_PREFLIGHT:-0}"
declare -a batch_refs=()
batch_base="origin/main"
batch_base_set=0
batch_attribute=0
while [ $# -gt 0 ]; do
  case "$1" in
    --os)
      [ $# -ge 2 ] && [ -n "$2" ] || usage
      pick_os=$2; shift 2 ;;
    --no-preflight)
      no_preflight=1; shift ;;
    --ref)
      [ $# -ge 2 ] && [ -n "$2" ] || usage
      batch_refs+=("$2"); shift 2 ;;
    --refs)
      [ $# -ge 2 ] && [ -n "$2" ] || usage
      IFS=',' read -r -a _split_refs <<< "$2"
      for _r in "${_split_refs[@]}"; do
        [ -n "$_r" ] && batch_refs+=("$_r")
      done
      shift 2 ;;
    --base)
      [ $# -ge 2 ] && [ -n "$2" ] || usage
      batch_base=$2; batch_base_set=1; shift 2 ;;
    --attribute)
      batch_attribute=1; shift ;;
    -*)
      usage ;;
    *)
      break ;;
  esac
done
[ $# -ge 3 ] || usage
slug=$1; shift
[ "$1" = "--" ] || usage
shift
[ $# -ge 1 ] || usage
case "$slug" in ''|*[!a-z0-9-]*) echo "slug must be lowercase letters, digits and -" >&2; exit 2 ;; esac
if [ "${#batch_refs[@]}" -eq 0 ] && { [ "$batch_base_set" -eq 1 ] || [ "$batch_attribute" -eq 1 ]; }; then
  echo "build-remote: --base and --attribute require --ref or --refs" >&2
  exit 2
fi
declare -a cmd_argv=("$@")

batch_mode=0
# The status of a run whose command never started: 1, and in batch mode 13, so that attribution does
# not blame the ref for it.
not_started=1
if [ "${#batch_refs[@]}" -gt 0 ]; then
  batch_mode=1
  not_started=13
  . "$HERE/lib/batch-gate.sh" || { echo "build-remote: batch library missing: $HERE/lib/batch-gate.sh" >&2; exit 2; }
  batch_repo=$(fx_batch_find_repo) || { echo "build-remote: batch mode must run inside a git repository" >&2; exit 2; }
  trap 'fx_batch_cleanup' EXIT
  trap 'fx_batch_cleanup; exit 130' INT
  trap 'fx_batch_cleanup; exit 143' TERM
  trap 'fx_batch_cleanup; exit 129' HUP
  prep_rc=0
  if [ "${#batch_refs[@]}" -ge 2 ] || [ "$batch_base_set" -eq 1 ]; then
    fx_batch_prepare "$batch_repo" "$batch_base" auto "${batch_refs[@]}" || prep_rc=$?
  else
    fx_batch_prepare_single "$batch_repo" auto "${batch_refs[0]}" || prep_rc=$?
  fi
  if [ "$prep_rc" -ne 0 ]; then
    [ "$prep_rc" -ne 1 ] || prep_rc=$not_started
    fx_batch_cleanup
    exit "$prep_rc"
  fi
  # The exact base commit, which the pushed ref carries to the host; a host's origin/main may be old.
  batch_base_sha=${FX_BATCH_BASE_SHA:-$(git -C "$batch_repo" merge-base "$batch_base" "$FX_BATCH_MERGED_SHA" 2>/dev/null || echo "$batch_base")}
  if [ "${FX_BATCH_PUSHED:-0}" -eq 1 ] && [ -n "${FX_BATCH_CI_REF:-}" ]; then
    export FERRYX_BUILD_REV="$FX_BATCH_MERGED_SHA"
  fi
fi

PICK=$HERE/pick-build-host.sh
[ -x "$PICK" ] || { echo "picker not found or not executable: $PICK" >&2; exit 2; }

# The claim must name a process that outlives the picker, or it goes stale the
# moment the picker exits. The picker has always honoured this variable.
owner=$$
export FERRYX_BUILD_OWNER_PID=$owner
# FERRYX_BUILD_OS / FERRYX_BUILD_NO_CLOUD / FERRYX_BUILD_NO_METERED reach the picker through the inherited environment.
if [ -n "$pick_os" ]; then host=$("$PICK" --os "$pick_os"); else host=$("$PICK"); fi
rc=$?
case "$rc" in
  0) ;;
  3) echo "build-remote: no idle host; nothing was run" >&2; exit 3 ;;
  4) echo "build-remote: no build-host roster" >&2; exit 4 ;;
  *) echo "build-remote: picker failed with exit $rc" >&2; exit "$rc" ;;
esac
[ -n "$host" ] || { echo "build-remote: picker printed no host" >&2; exit 1; }
# On a multi-slot host the claim is one of <host>, <host>@2, ...: the one naming this
# pid. Every claim operation below works on that name, never on another slot's.
claim=$(fx_claim_find_owned "$host" "$owner") || {
  echo "build-remote: claim on $host is not ours any more; refusing to start" >&2
  exit 5
}

# From here on this process owns a claim, so every exit below has to release it -
# including the ones that only mean the roster is unusable. The traps go up before
# the first of them, not after the transport is known. The claim never outlives this
# process: a remote command that keeps running after it (a killed client, a dropped
# link) keeps its slot busy through its own heartbeat on the host, which every picker
# reads (fx_remote_run_script), so nothing here has to guess how long that takes.
settled=0

# The exit status of the release is reported, never discarded: a refusal means another
# run holds the host now and this one has to say so.
release_rc=0
release_claim() {
  [ "$settled" = 0 ] || return 0
  settled=1
  fx_claim_release "$claim" "$owner" || release_rc=$?
  case "$release_rc" in
    0) ;;
    5) echo "build-remote: claim on $claim is live and not ours; not released" >&2 ;;
    *) echo "build-remote: could not release the claim on $claim (exit $release_rc)" >&2 ;;
  esac
  return 0
}
# A cloud box is this run's own machine: deleting it ends the remote command, so the
# claim can be released instead of held as a lease.
cloud_box=""; cloud_lease=""; fx_cli=${FERRYX_CLI:-ferryx-cli}
cloud_cleanup() {
  [ -n "$cloud_box" ] || return 0
  local box=$cloud_box
  cloud_box=""
  if "$fx_cli" cloud release "$box" ${cloud_lease:+--lease "$cloud_lease"} --delete >/dev/null 2>&1 \
    || "$fx_cli" cloud delete "$box" >/dev/null 2>&1; then
    echo "build-remote: cloud box $box deleted" >&2
  else
    echo "build-remote: could not delete cloud box $box; run: "$fx_cli" cloud delete $box" >&2
  fi
}
# A codespace is one reused machine: started (or created) for a run and stopped after it, unless
# a sibling slot's run is still using it. GitHub stops it after its idle timeout either way.
cs_name=""
codespace_stop() {
  [ -n "$cs_name" ] || return 0
  local n name=$cs_name
  cs_name=""
  for n in $(fx_claim_names "$host"); do
    [ "$n" != "$claim" ] || continue
    if [ "$(fx_claim_state "$(fx_lockdir)/$n")" = live ]; then
      echo "build-remote: codespace $name left running for $n" >&2
      return 0
    fi
  done
  if gh codespace stop -c "$name" >/dev/null 2>&1; then
    echo "build-remote: codespace $name stopped" >&2
  else
    echo "build-remote: could not stop codespace $name; GitHub stops it after $cs_idle idle" >&2
  fi
}
on_signal() {
  local sig_rc="${1:-1}"
  # The fleet signals the whole process group until this process is gone (stopHost), so the cleanup
  # ignores further signals and runs its commands in process groups of their own.
  trap '' INT TERM HUP
  set -m
  cloud_cleanup
  codespace_stop
  release_claim
  if [ "$batch_mode" -eq 1 ]; then fx_batch_cleanup; fi
  exit "$sig_rc"
}
trap 'cloud_cleanup; codespace_stop; release_claim; if [ "$batch_mode" -eq 1 ]; then fx_batch_cleanup; fi' EXIT
trap 'on_signal 130' INT
trap 'on_signal 143' TERM
trap 'on_signal 129' HUP

roster=${FERRYX_BUILD_HOSTS_FILE:-$HOME/.config/ferryx/build-hosts}
read -r transport target extra < <(awk -v h="$host" '$1==h && $2 !~ /^#/ {$1=""; print; exit}' "$roster")
# A codespace line's machine type, idle timeout and retention (see build-host-claims.sh).
cs_machine=$(fx_line_field machine "$FX_CODESPACE_MACHINE" ${extra:-})
cs_idle=$(fx_line_field idle 30m ${extra:-})
cs_retention=$(fx_line_field retention 24h ${extra:-})
for tok in ${extra:-}; do
  case "$tok" in
    cli=?*) [ -n "${FERRYX_CLI:-}" ] || fx_cli=${tok#cli=} ;;
    # The image a cloud box boots from, read by the provider adapter at acquire time
    # (`E2B_TEMPLATE`, `DAYTONA_SNAPSHOT`); a line without it keeps the account default, which
    # is too small to build (e2b `base`: 2 vCPU / 512 MB; Daytona: 1 vCPU / 1 GB / 3 GB).
    template=?*)
      case "$target" in
        e2b) export E2B_TEMPLATE=${tok#template=} ;;
        daytona|daytona-alt) export DAYTONA_SNAPSHOT=${tok#template=} ;;
      esac ;;
  esac
done
[ -n "${transport:-}" ] || { echo "build-remote: host $host is not in the roster" >&2; exit 1; }
[ -n "${target:-}" ] || { echo "build-remote: host $host has no target in the roster" >&2; exit 1; }

# Never run on a host whose claim someone else replaced between the picker's
# write and this point. Another session may own it now; picking a different host
# silently would put two builds on one machine, so this fails closed instead.
# `settled` stops the EXIT trap from touching a claim this run does not own.
fx_claim_owned_by "$claim" "$owner" || {
  settled=1
  echo "build-remote: claim on $claim is not ours any more; refusing to start" >&2
  exit 5
}

case "$claim" in
  *@*) build_slot=${claim##*@} ;;
  *)   build_slot=1 ;;
esac

slot_env=$(printf 'export FERRYX_BUILD_HOST=%s FERRYX_BUILD_CLAIM=%s FERRYX_BUILD_SLOT=%s\n' \
  "$(fx_shquote "$host")" "$(fx_shquote "$claim")" "$(fx_shquote "$build_slot")")
slot_env="$slot_env
if [ -z \"\${CARGO_TARGET_DIR:-}\" ] && [ \"\${FERRYX_SLOT_TARGET:-1}\" != \"0\" ]; then
  if [ -d \"\$HOME/code/ferryx-wt\" ]; then
    export CARGO_TARGET_DIR=\"\$HOME/code/ferryx-wt/.target-slot-\$FERRYX_BUILD_SLOT\"
  elif [ -d \"\$HOME/code/project/ferryx-wt\" ]; then
    export CARGO_TARGET_DIR=\"\$HOME/code/project/ferryx-wt/.target-slot-\$FERRYX_BUILD_SLOT\"
  fi
fi
if [ -n \"\${CARGO_TARGET_DIR:-}\" ] && [ -z \"\${FERRYX_SHARED_TARGET:-}\" ]; then
  export FERRYX_SHARED_TARGET=\"\$CARGO_TARGET_DIR\"
fi"

# Linux hosts often keep /tmp in a few GB of RAM, so a run's temporary files go to the home disk,
# where nothing else ages them out. The sccache server outlives a run, so its files stay.
slot_env="$slot_env
if [ -z \"\${TMPDIR:-}\" ] && [ \"\$(uname -s)\" = Linux ]; then
  export TMPDIR=\"\$HOME/.cache/fx-tmp\"
  mkdir -p \"\$TMPDIR\" || exit $not_started
  find \"\$TMPDIR\" -mindepth 1 -maxdepth 1 -mtime +3 ! -name 'fx-sccache-*' -exec rm -rf {} + 2>/dev/null
fi
for _fx_nd in \"\$HOME/.build-farm\"/nextest-*; do
  [ -d \"\$_fx_nd\" ] && PATH=\"\$_fx_nd:\$PATH\"
done
export PATH
if [ \"\$(uname -s)\" = Linux ] && command -v clang >/dev/null 2>&1 && command -v mold >/dev/null 2>&1; then
  case \"\$(uname -m)\" in
    x86_64)
      [ -n \"\${CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER:-}\" ] || export CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER=clang
      [ -n \"\${CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS:-}\" ] || export CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS='-C link-arg=-fuse-ld=mold'
      ;;
    aarch64)
      [ -n \"\${CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER:-}\" ] || export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=clang
      [ -n \"\${CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUSTFLAGS:-}\" ] || export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUSTFLAGS='-C link-arg=-fuse-ld=mold'
      ;;
  esac
fi"

quoted=$(fx_quote_argv "$@")
_fx_is_release=0
case "$quoted" in
  *"--release"*|*"BUILD_PROFILE=release"*|*release-local*|*build-notarized*|*"tauri build"*) _fx_is_release=1 ;;
esac
if [ "$_fx_is_release" -eq 0 ] && [ "${FERRYX_REMOTE_CI_PROFILE:-1}" != "0" ]; then
  slot_env="$slot_env
export CARGO_INCREMENTAL=\"\${CARGO_INCREMENTAL:-0}\"
export CARGO_PROFILE_DEV_DEBUG=\"\${CARGO_PROFILE_DEV_DEBUG:-0}\"
export CARGO_PROFILE_TEST_DEBUG=\"\${CARGO_PROFILE_TEST_DEBUG:-0}\"
if [ -f scripts/sccache/ci-profile.sh ] && [ ! -f .cargo/ci-profile.toml ]; then
  sh scripts/sccache/ci-profile.sh
fi
if [ \"\$(uname -s)\" = Linux ] && [ -z \"\${OPENSSL_NO_VENDOR:-}\" ] && [ -z \"\${OPENSSL_DIR:-}\" ] && [ -f /usr/include/openssl/ssl.h ]; then
  for _fx_ossl in /usr/lib/x86_64-linux-gnu /usr/lib/aarch64-linux-gnu /usr/lib; do
    if [ -f \"\$_fx_ossl/libssl.so\" ] || [ -f \"\$_fx_ossl/libssl.a\" ]; then
      export OPENSSL_NO_VENDOR=1
      export OPENSSL_INCLUDE_DIR=/usr/include
      export OPENSSL_LIB_DIR=\"\$_fx_ossl\"
      break
    fi
  done
fi"
fi
echo "build-remote: $host ($transport, slot $build_slot) <- $quoted" >&2
batch_remote_enter=""
batch_remote_leave=""
batch_remote_setup=""
if [ "$batch_mode" -eq 1 ] && [ "${FERRYX_BATCH_REMOTE_CHECKOUT:-1}" != "0" ]; then
  case "$transport" in
    cloud) ;;
    *)
      if [ "${FX_BATCH_PUSHED:-0}" -ne 1 ] || [ -z "${FX_BATCH_CI_REF:-}" ] || [ -z "${FX_BATCH_MERGED_SHA:-}" ]; then
        echo "batch-gate: batch mode requires a pushed revision on $host" >&2
        release_claim
        fx_batch_cleanup
        exit "$not_started"
      fi
      batch_remote_enter=$(printf '%s\n' \
        "_fx_b_repo=\"\"" \
        "for _fx_cand in \"\$HOME/code/ferryx\" \"\$HOME/code/project/ferryx\" \"\$HOME/ferryx\"; do [ -d \"\$_fx_cand/.git\" ] && { _fx_b_repo=\"\$_fx_cand\"; break; }; done" \
        "_fx_b_wt=\"\"" \
        "_fx_b_sha=$(fx_shquote "$FX_BATCH_MERGED_SHA")" \
        "if [ -z \"\$_fx_b_repo\" ] || ! git -C \"\$_fx_b_repo\" remote get-url origin >/dev/null 2>&1; then" \
        "  echo \"batch-gate: no canonical clone with origin found on \$(hostname)\" >&2" \
        "  exit 13" \
        "fi" \
        "_fx_b_wt=\"\$(dirname \"\$_fx_b_repo\")/ferryx-wt/batch-\${FERRYX_BUILD_SLOT:-1}-\$\$\"" \
        "git -C \"\$_fx_b_repo\" fetch --quiet origin $(fx_shquote "refs/heads/$FX_BATCH_CI_REF") || { echo \"batch-gate: failed to fetch $FX_BATCH_CI_REF on \$(hostname)\" >&2; exit 13; }" \
        "git -C \"\$_fx_b_repo\" cat-file -e \"\${_fx_b_sha}^{commit}\" 2>/dev/null || { echo \"batch-gate: merged commit \$_fx_b_sha not found on \$(hostname)\" >&2; exit 13; }" \
        "git -C \"\$_fx_b_repo\" worktree add --quiet --detach \"\$_fx_b_wt\" \"\$_fx_b_sha\" || { echo \"batch-gate: failed to create worktree at \$_fx_b_sha on \$(hostname)\" >&2; exit 13; }" \
        "cd \"\$_fx_b_wt\" || exit 13" \
        "_fx_b_head=\$(git rev-parse HEAD 2>/dev/null || true)" \
        "[ \"\$_fx_b_head\" = \"\$_fx_b_sha\" ] || { echo \"batch-gate: expected HEAD \$_fx_b_sha, got \${_fx_b_head:-none}\" >&2; exit 13; }" \
        "echo \"batch-gate: remote testing \$_fx_b_head in \$_fx_b_wt\" >&2")
      # Runs after the cleanup trap is set, so a failed setup still removes the worktree.
      batch_skip_ui=""
      if [ -n "${FERRYX_BATCH_SKIP_UI+set}" ]; then
        batch_skip_ui="FERRYX_BATCH_SKIP_UI=$(fx_shquote "$FERRYX_BATCH_SKIP_UI") "
      else
        case "$quoted" in
          *test-fleet/shard.mjs*|*"--cwd ui"*|*gridFrameSeam*|*"src-tauri/Cargo.toml"*)
            case "$quoted" in
              *"cargo fmt"*)
                case "$quoted" in
                  *"cargo check"*|*"cargo test"*|*"cargo clippy"*|*"cargo build"*|*"cargo nextest"*) ;;
                  *) batch_skip_ui="FERRYX_BATCH_SKIP_UI=1 " ;;
                esac ;;
            esac ;;
          *"--manifest-path crates/"*)
            batch_skip_ui="FERRYX_BATCH_SKIP_UI=1 " ;;
          *crate-policy.mjs*|*release-workflow-policy.mjs*|*native-terminal-thread-policy.mjs*|*multi-window-policy.mjs*)
            batch_skip_ui="FERRYX_BATCH_SKIP_UI=1 FERRYX_BATCH_ROOT_BUN=1 " ;;
        esac
      fi
      batch_remote_setup="$(cat "$HERE/lib/batch-setup.sh")
${batch_skip_ui}fx_batch_setup \"\$_fx_b_repo\" \"\$_fx_b_wt\" || exit 13"
      if [ "$_fx_is_release" -eq 0 ] && [ "${FERRYX_REMOTE_CI_PROFILE:-1}" != "0" ]; then
        batch_remote_setup="$batch_remote_setup
[ ! -f \"\$_fx_b_wt/scripts/sccache/ci-profile.sh\" ] || sh \"\$_fx_b_wt/scripts/sccache/ci-profile.sh\""
      fi
      batch_remote_leave='if [ -n "${_fx_b_wt:-}" ] && [ -n "${_fx_b_repo:-}" ]; then cd "$HOME" || true; git -C "$_fx_b_repo" worktree remove --force "$_fx_b_wt" >/dev/null 2>&1 || rm -rf -- "$_fx_b_wt"; git -C "$_fx_b_repo" worktree prune >/dev/null 2>&1 || true; fi'
      ;;
  esac
fi

gate_preflight=""
if [ -f "$HERE/lib/gate-preflight.sh" ]; then
  if [ -f "$HERE/lib/split-crates.sh" ]; then
    gate_preflight=$(cat "$HERE/lib/split-crates.sh"; echo; cat "$HERE/lib/gate-preflight.sh")
  else
    gate_preflight=$(cat "$HERE/lib/gate-preflight.sh")
  fi
fi

# A build host runs Ferryx itself; the command it is sent must not inherit that daemon's settings.
env_scrub=$(. "$HERE/lib/test-env.sh"; fx_scrub_script "$HERE/lib/test-inputs.txt") || { echo "build-remote: cannot read $HERE/lib/test-inputs.txt" >&2; exit 2; }
preflight_env=""
if [ "$no_preflight" = "1" ]; then
  preflight_env="export FERRYX_NO_PREFLIGHT=1; "
fi
if [ -n "${FERRYX_PREFLIGHT_CHECK:-}" ]; then
  preflight_env="${preflight_env}export FERRYX_PREFLIGHT_CHECK=$(fx_shquote "$FERRYX_PREFLIGHT_CHECK"); "
fi
if [ -n "${FERRYX_PREFLIGHT_BASE:-}" ]; then
  preflight_env="${preflight_env}export FERRYX_PREFLIGHT_BASE=$(fx_shquote "$FERRYX_PREFLIGHT_BASE"); "
elif [ "$batch_mode" -eq 1 ]; then
  preflight_env="${preflight_env}export FERRYX_PREFLIGHT_BASE=$(fx_shquote "$batch_base_sha"); "
fi

# On a host with scripts/lib/cargo-host-lock.pl installed the whole command holds the build lock,
# so no build started another way gets in between two of its cargo calls.
host_lock='[ ! -x "$HOME/.local/bin/ferryx-build-lock" ] || "$HOME/.local/bin/ferryx-build-lock" hold "$$" || exit 75'
if [ -n "$gate_preflight" ]; then
  quoted="$env_scrub
$host_lock
$slot_env
$prune_target
$scc_build_env
$preflight_env
$batch_remote_enter
_fx_pf_dir=\$(mktemp -d) || exit 1
cat > \"\$_fx_pf_dir/lib.sh\" <<'__FX_PREFLIGHT_EOF_9F3A__'
$gate_preflight
__FX_PREFLIGHT_EOF_9F3A__
cat > \"\$_fx_pf_dir/cargo\" <<__FX_SHIM_EOF_9F3A__
#!/usr/bin/env bash
set -uo pipefail
export FERRYX_PREFLIGHT_SHIM_DIR="\$_fx_pf_dir"
. \"\$_fx_pf_dir/lib.sh\"
fx_preflight_cargo_wrapper \"\\\$@\"
__FX_SHIM_EOF_9F3A__
: >\"\$_fx_pf_dir/.fx-cargo-shim\"
chmod +x \"\$_fx_pf_dir/cargo\"
export PATH=\"\$_fx_pf_dir:\$PATH\"
export FERRYX_PREFLIGHT_SHIM_DIR=\"\$_fx_pf_dir\"
if [ -n \"\${BASH_VERSION:-}\" ]; then cargo() { if ! shopt -q login_shell; then case \":\$PATH:\" in *\":\$FERRYX_PREFLIGHT_SHIM_DIR:\"*) command cargo \"\$@\"; return ;; esac; fi; \"\$FERRYX_PREFLIGHT_SHIM_DIR/cargo\" \"\$@\"; }; export -f cargo; fi
trap 'rm -rf \"\$_fx_pf_dir\"; $batch_remote_leave' EXIT
$batch_remote_setup
$quoted
_fx_cmd_rc=\$?
rm -rf \"\$_fx_pf_dir\"
$batch_remote_leave
(exit \$_fx_cmd_rc)
fx_scc_report \"\$?\""
else
  quoted="$env_scrub
$host_lock
$slot_env
$prune_target
$scc_build_env
$preflight_env
$batch_remote_enter
trap '$batch_remote_leave' EXIT
$batch_remote_setup
$quoted
_fx_cmd_rc=\$?
$batch_remote_leave
(exit \$_fx_cmd_rc)
fx_scc_report \"\$?\""
fi
# What every shell transport runs on the host: the command under this claim's heartbeat.
run=$(fx_remote_run_script "$claim" "$quoted")

# The sccache setup script for this host: ensure-host.sh behind its payload (install-host.sh,
# sccache-wrap and s3.toml from this checkout, plus the Mac's s3.env with the R2 bucket token).
# The token travels on the transport's stdin, never in an argument a process list would show.
scc_stage=$(mktemp -d) || exit 1
for f in install-host.sh sccache-wrap s3.toml; do
  cat "$HERE/sccache/$f" >"$scc_stage/$f" || { rm -rf "$scc_stage"; echo "build-remote: missing $HERE/sccache/$f" >&2; exit 2; }
done
if [ "${FERRYX_INSTALL_JANITOR:-1}" = "1" ] && [ -f "$HERE/ferryx-disk-janitor.sh" ] && [ -f "$HERE/lib/install-disk-janitor.sh" ]; then
  cat "$HERE/ferryx-disk-janitor.sh" >"$scc_stage/ferryx-disk-janitor.sh"
  cat "$HERE/lib/install-disk-janitor.sh" >"$scc_stage/install-disk-janitor.sh"
fi
cat "$HERE/lib/cargo-host-lock.pl" >"$scc_stage/cargo-host-lock.pl"
[ ! -f "$HOME/.config/sccache/s3.env" ] || cat "$HOME/.config/sccache/s3.env" >"$scc_stage/s3.env"
scc_script="fx_scc_payload='$(COPYFILE_DISABLE=1 tar --no-xattrs -czf - -C "$scc_stage" . | base64 | tr -d '\n')'
$(cat "$HERE/sccache/ensure-host.sh")"
rm -rf "$scc_stage"

# Whether the relay host takes execV1 (otherwise the command is typed into a terminal session).
relay_exec=0
case "$transport" in
  relay|ferryx-relay)
    if command -v "$fx_cli" >/dev/null 2>&1 \
      && "$fx_cli" api list 2>/dev/null | grep -q '"exec"' \
      && "$fx_cli" "$target" capabilities 2>/dev/null | grep -q '"execV1"'; then
      relay_exec=1
    fi ;;
esac

# The ssh-style transports (ssh-unix, ssh-darwin, codespace) share one remote-shell command;
# a codespace sets it in codespace_ready. `rsh_shell` is the shell a command-less run asks for:
# ssh gives the login shell itself, `gh codespace ssh` needs it named.
# The keepalives end the session with a machine that died (5 minutes without an answer), so a
# run on it fails instead of waiting for ever.
fx_keepalive=(-o ServerAliveInterval=30 -o ServerAliveCountMax=10)
rsh=(ssh -o BatchMode=yes -o ClearAllForwardings=yes "${fx_keepalive[@]}" "$target")
rsh_shell=""

# codespace_ready: finds the line's codespace (display name = host name) or creates it, and on
# its first run provisions it like a cloud box (scripts/lib/linux-build-provision.sh, clone at
# ~/code/ferryx). `gh codespace ssh` starts a stopped codespace by itself.
codespace_ready() {
  local cs out rev repo_dir repo_url
  cs=$(fx_codespace_lookup "$target" "$host")
  if [ -n "$cs" ]; then
    cs_name=${cs%% *}
  else
    echo "build-remote: creating codespace $host on $target ($cs_machine, idle $cs_idle, retention $cs_retention)" >&2
    cs_name=$(gh codespace create -R "$target" -m "$cs_machine" -d "$host" \
      --idle-timeout "$cs_idle" --retention-period "$cs_retention" </dev/null | tail -1) || cs_name=""
    [ -n "$cs_name" ] || { echo "build-remote: could not create codespace $host on $target" >&2; return 1; }
  fi
  echo "build-remote: codespace $cs_name ($host)" >&2
  rsh=(gh codespace ssh -c "$cs_name" --)
  rsh_shell="bash -l"
  out=$("${rsh[@]}" 'test -f "$HOME/.ferryx-build-provisioned" && echo __FERRYX_PROVISIONED__' </dev/null 2>&1)
  case "$out" in *__FERRYX_PROVISIONED__*) return 0 ;; esac
  repo_dir=$(cd "$HERE/.." && pwd)
  repo_url=${FERRYX_BUILD_REPO_URL:-https://github.com/$target.git}
  rev=$(git -C "$repo_dir" rev-parse "${FERRYX_BUILD_REV:-origin/main}" 2>/dev/null) || { echo "build-remote: cannot resolve ${FERRYX_BUILD_REV:-origin/main} to provision $cs_name" >&2; return 1; }
  echo "build-remote: provisioning $cs_name at $rev (first run only)" >&2
  out=$(mktemp) || return 1
  # The script lands in a file first: the provisioning commands must not read it from stdin.
  "${rsh[@]}" -T "cat >\"\$HOME/.fx-provision.sh\" && rm -rf \"\$HOME/code/ferryx\" && mkdir -p \"\$HOME/code\" && bash \"\$HOME/.fx-provision.sh\" '$repo_url' '$rev' \"\$HOME/code/ferryx\" </dev/null && touch \"\$HOME/.ferryx-build-provisioned\" && echo __FERRYX_PROVISIONED__" \
    <"$HERE/lib/linux-build-provision.sh" 2>&1 | tee "$out" | grep -v '^__FERRYX_PROVISIONED__$' >&2
  if grep -qx '__FERRYX_PROVISIONED__' "$out"; then rm -f "$out"; return 0; fi
  rm -f "$out"
  echo "build-remote: provisioning $cs_name failed; the next run retries it" >&2
  return 1
}

# Runs the setup script on the host over the transport's stdin. Its own lines go to stderr; the
# marker decides, because Tailscale SSH reports no exit status. A cloud box sets itself up inside
# its job and a terminal-session relay run inside its run script, so both skip this step.
sccache_ensure() {
  local out rc=0
  out=$(mktemp) || return 1
  case "$transport" in
    ssh-unix|ssh-darwin|codespace)
      printf '%s\n' "$scc_script" | "${rsh[@]}" -T 'sh -s' >"$out" 2>&1 || rc=$? ;;
    ssh-win32)
      printf '%s\n' "$scc_script" | ssh -o BatchMode=yes -o ClearAllForwardings=yes -T "$target" '"C:/Program Files/Git/bin/bash.exe" -s' 2>&1 | tr -d '\r' >"$out" ;;
    instabox)
      printf '%s\n' "$scc_script" | instabox exec -stdin -timeout 600 "$target" -- 'sh -s' >"$out" 2>&1 || rc=$? ;;
    relay|ferryx-relay)
      [ "$relay_exec" = 1 ] || { rm -f "$out"; return 0; }
      printf '%s\n' "$scc_script" | "$fx_cli" exec --host "$target" -- /bin/sh -s >"$out" 2>&1 || rc=$? ;;
    *) rm -f "$out"; return 0 ;;
  esac
  grep -v '^__FERRYX_SCCACHE_' "$out" >&2
  if grep -qx '__FERRYX_SCCACHE_READY__' "$out"; then rm -f "$out"; return 0; fi
  rm -f "$out"
  echo "build-remote: sccache could not be set up on $host (transport exit $rc); refusing to build uncached" >&2
  return 1
}

# Sets `status` from a marker value; never exits, so the single tail at the end of
# this file decides the process status for every transport.
report_status() {
  case "${1:-}" in
    '') ;;
    not-started)
      # Nothing reached the host, so there is no run to wait for and the claim is
      # released like any other ending.
      echo "build-remote: the remote command never started on $host" >&2
      status=$not_started
      return 0
      ;;
    *) status=$1; return 0 ;;
  esac
  # Tailscale SSH never sends exit-status and the marker is the only evidence the
  # remote side finished. Absence of it is a failure. The command may still be running,
  # but its heartbeat keeps the slot busy for as long as it does, so the claim is
  # released as usual.
  echo "build-remote: remote command sent no exit marker; treating as failed" >&2
  status=1
}

status=0
if [ "$transport" = codespace ] && ! codespace_ready; then
  status=$not_started
elif ! sccache_ensure; then
  status=6
else
case "$transport" in
  ssh-unix|ssh-darwin|codespace)
    # Tailscale SSH never sends the channel exit-status request, so ssh itself
    # exits 0 on remote failure; the remote side reports its status on a marker
    # line. The run script travels as one quoted bash -c word on stdin to the login shell
    # (which sets up PATH), so no hop re-splits a word.
    out=$(mktemp) || exit 1
    {
      printf 'bash -c %s\n' "$(fx_shquote "$run")"
      printf 's=$?\n'
      printf 'echo "__FERRYX_EXIT__$s"\n'
    } | "${rsh[@]}" -T ${rsh_shell:+"$rsh_shell"} >"$out" 2>&1
    marker=$(fx_marker_status "$out")
    LC_ALL=C sed '/^__FERRYX_EXIT__[0-9][0-9]*$/d' "$out"
    rm -f "$out"
    report_status "$marker"
    ;;
  ssh-win32)
    # Same marker as the unix paths: this transport reports nothing better, so an
    # absent marker must not read as success. CRLF would hide it, hence tr -d '\r'.
    out=$(mktemp) || exit 1
    {
      printf 'bash -c %s\n' "$(fx_shquote "$run")"
      printf 's=$?\n'
      printf 'echo "__FERRYX_EXIT__$s"\n'
    } | ssh -o BatchMode=yes -o ClearAllForwardings=yes "${fx_keepalive[@]}" -T "$target" '"C:/Program Files/Git/bin/bash.exe" -s' 2>&1 | tr -d '\r' >"$out"
    marker=$(fx_marker_status "$out")
    LC_ALL=C sed '/^__FERRYX_EXIT__[0-9][0-9]*$/d' "$out"
    rm -f "$out"
    report_status "$marker"
    ;;
  instabox)
    instabox exec -timeout 600 "$target" -- "$quoted"
    status=$?
    ;;
  relay|ferryx-relay)
    # execV1 runs the command directly and reports its real status. The command prints
    # $FX_EXEC_STARTED before anything else, so a run that printed it has started and its
    # exit code is final. Pane typing below is only the fallback for a host this ferryx-cli
    # cannot exec on (no exec command, no execV1) or one that refused the exec before the
    # command started (exec.rs: 3 no such host, 4 refused): typing the command there as well
    # would run it twice.
    relay_pane=1
    if [ "$relay_exec" = 1 ]; then
      started=$(mktemp) || exit 1
      "$fx_cli" exec --host "$target" -n -- /bin/sh -c "echo $FX_EXEC_STARTED; [ -f /etc/profile.d/ferryx-toolchain.sh ] && . /etc/profile.d/ferryx-toolchain.sh; $run" </dev/null | {
        if IFS= read -r line; then
          if [ "$line" = "$FX_EXEC_STARTED" ]; then echo 1 >"$started"; else printf '%s\n' "$line"; fi
        else
          printf '%s' "$line"
        fi
        cat
      }
      exec_rc=${PIPESTATUS[0]}
      if [ -s "$started" ]; then
        relay_pane=0
        report_status "$exec_rc"
      else
        case "$exec_rc" in
          3|4) echo "build-remote: exec on $host was refused before the command started (exit $exec_rc); using a terminal session instead" >&2 ;;
          *)
            relay_pane=0
            echo "build-remote: exec on $host failed before the command started (exit $exec_rc)" >&2
            report_status not-started
            ;;
        esac
      fi
      rm -f "$started"
    fi
    if [ "$relay_pane" = 1 ]; then
    out=$(mktemp) || exit 1
    # No stdin here: the setup runs first inside the uploaded run script (removed afterwards).
    pane_run="( $scc_script ) >&2 || exit 6
$run"
    python3 - "$target" "$pane_run" "$FX_RUN_DIR/$claim" "$FX_RUN_FRESH" "${FERRYX_BUILD_RELAY_TIMEOUT:-14400}" \
      "$FX_DAEMON_PROTOCOL_VERSION" "$FX_NOT_STARTED" >"$out" 2>&1 <<'PY'
import base64, json, os, signal, socket, sys, time, uuid

# Whether the command may have been typed into the shell. Before that, a failure prints the
# not-started marker: nothing ran on the host, so build-remote.sh does not wait on it.
STATE = {"started": False, "marker": None}

def _handle_term(signum, _frame):
    raise SystemExit(128 + signum)

def fail(msg):
    sys.stderr.write(f"build-remote: {msg}\n")
    if not STATE["started"]:
        print(STATE["marker"], flush=True)
    sys.exit(1)

def main():
    signal.signal(signal.SIGTERM, _handle_term)
    signal.signal(signal.SIGHUP, _handle_term)
    target, cmd, beat_path = sys.argv[1], sys.argv[2], sys.argv[3]
    STATE["marker"] = sys.argv[7]
    fresh, timeout_secs, protocol = int(sys.argv[4]), int(sys.argv[5]), int(sys.argv[6])
    rdir = os.environ.get("FERRYX_RUNTIME_DIR") or f"/tmp/ferryx-{os.getuid()}"
    sock_path = os.path.join(rdir, "daemon.sock")

    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.settimeout(30)
    s.connect(sock_path)
    f = s.makefile("rw", encoding="utf-8")

    def rpc(req):
        f.write(json.dumps(req) + "\n")
        f.flush()
        line = f.readline()
        if not line:
            raise RuntimeError("daemon closed connection")
        return json.loads(line)

    if rpc({"type": "handshake", "version": protocol, "token": None}).get("type") != "handshakeOk":
        fail("relay daemon handshake failed")

    hosts = rpc({"type": "pairedHostList"}).get("hosts", [])
    host = next(
        (h for h in hosts if target in (h.get("hostId"), h.get("displayLabel"), h.get("machineId"))),
        None,
    )
    if not host or not host.get("online") or host.get("authStatus") != "paired":
        fail(f"relay host {target} is not online/paired")

    hid, gen = host["hostId"], host["generation"]

    def op(operation):
        return rpc({"type": "pairedHostOperation", "request": {"hostId": hid, "generation": gen, "operation": operation}})

    def is_ok(res):
        return res.get("type") == "pairedHostOperationOk"

    def not_found(res):
        err = res.get("error") or {}
        return err.get("code") == "NOT_FOUND" or (err.get("machineError") or {}).get("code") == "NOT_FOUND"

    def read_file(path, offset, length):
        return op({
            "kind": "fileRead",
            "request": {
                "requestId": str(uuid.uuid4()),
                "path": path,
                "offset": offset,
                "length": length,
                "copy": True,
            },
        })

    projs = op({"kind": "projects"})
    if not is_ok(projs):
        fail(f"failed to list projects on {target}: {projs}")

    proj_list = projs["response"]["result"]["data"].get("projects", [])
    tmp_proj = next((p for p in proj_list if p.get("repoRoot") == "/tmp"), None)
    run_id = uuid.uuid4().hex[:12]
    script_path = f"/tmp/fx-br-{run_id}.sh"
    out_path = f"/tmp/fx-br-{run_id}.out"
    done_path = f"/tmp/fx-br-{run_id}.done"
    registered_tmp = False
    ws_id = None
    sid = epoch = None

    # Everything from the /tmp registration on is undone in the finally below, whatever fails.
    try:
        if tmp_proj is None:
            reg = op({"kind": "registerProject", "request": {"requestId": str(uuid.uuid4()), "repoPath": "/tmp"}})
            if not is_ok(reg):
                fail(f"failed to register /tmp on {target}: {reg}")
            tmp_proj = reg["response"]["result"]["data"]
            ws_id = tmp_proj["remoteWorkspaceId"]
            registered_tmp = True
        else:
            ws_id = tmp_proj["remoteWorkspaceId"]

        # The session comes before the upload, so the shell that removes the run files exists
        # whenever there are files to remove.
        sess = op({
            "kind": "createSession",
            "request": {
                "requestId": str(uuid.uuid4()),
                "workspaceId": ws_id,
                "worktree": None,
                "cols": 120,
                "rows": 40,
                "inheritFromSessionId": None,
                "cwdRelative": None,
                "startup": {"kind": "shell"},
            },
        })
        if not is_ok(sess):
            fail(f"failed to create relay session: {sess}")
        sdata = sess["response"]["result"]["data"]
        sid = sdata["target"]["sessionId"]
        epoch = sdata["target"]["daemonEpoch"]

        wrapper = (
            "#!/usr/bin/env bash\n"
            "set +e\n"
            "[ -f /etc/profile.d/ferryx-toolchain.sh ] && . /etc/profile.d/ferryx-toolchain.sh\n"
            "(\n"
            f"{cmd}\n"
            f") >{out_path} 2>&1\n"
            "s=$?\n"
            f"printf '__FERRYX_EXIT__%d\\n' \"$s\" >>{out_path}\n"
            f"touch {done_path}\n"
        ).encode("utf-8")

        upload_id = str(uuid.uuid4())
        chunk_size = 16384
        total_bytes = len(wrapper)
        for wr_off in range(0, max(1, total_bytes), chunk_size):
            chunk = wrapper[wr_off : wr_off + chunk_size]
            wr = op({
                "kind": "fileWrite",
                "request": {
                    "requestId": str(uuid.uuid4()),
                    "path": script_path,
                    "uploadId": upload_id,
                    "offset": wr_off,
                    "totalBytes": total_bytes,
                    "data": base64.b64encode(chunk).decode("ascii"),
                },
            })
            if not is_ok(wr):
                fail(f"failed to upload runner script: {wr}")

        op({
            "kind": "agentControl",
            "op": {"op": "wait", "sessionId": sid, "until": "idle", "after": 0, "timeoutMs": 5000},
        })
        # From here on the line may have reached the shell even when the reply says otherwise.
        STATE["started"] = True
        send_res = op({
            "kind": "agentControl",
            "op": {
                "op": "send",
                "sessionId": sid,
                "text": f"nohup bash {script_path} >/dev/null 2>&1 &",
                "requestId": str(uuid.uuid4()),
            },
        })
        if not is_ok(send_res):
            fail(f"failed to start remote command: {send_res}")

        offset = 0
        def drain_out():
            nonlocal offset
            while True:
                rd = read_file(out_path, offset, 65536)
                if not is_ok(rd):
                    break
                rdata = rd["response"]["result"]["data"]
                raw = base64.b64decode(rdata.get("data", ""))
                if raw:
                    sys.stdout.buffer.write(raw)
                    sys.stdout.buffer.flush()
                    offset += len(raw)
                if rdata.get("eof", True):
                    break

        # The run script rewrites its heartbeat file with the host's epoch every few seconds
        # while the command runs and removes it when the command ends. A heartbeat that has
        # not changed for 'fresh' seconds (or never appeared) is a run that died or never
        # started; one that is still beating is waited for until the overall deadline.
        begun = time.monotonic()
        deadline = begun + timeout_secs
        beat_seen = None
        beat_changed = begun
        consecutive_errors = 0
        while True:
            done = read_file(done_path, 0, 1)
            drain_out()
            if is_ok(done):
                drain_out()
                break
            if not not_found(done):
                consecutive_errors += 1
                if consecutive_errors >= 10:
                    sys.stderr.write(f"build-remote: lost relay host {target}: {done}\n")
                    break
                time.sleep(1.5)
                continue
            consecutive_errors = 0
            now = time.monotonic()
            beat = read_file(beat_path, 0, 32)
            if is_ok(beat):
                value = base64.b64decode(beat["response"]["result"]["data"].get("data", ""))
                if value != beat_seen:
                    beat_seen = value
                    beat_changed = now
            if now - beat_changed > fresh:
                if beat_seen is None:
                    sys.stderr.write(f"build-remote: the command on {target} showed no heartbeat within {fresh}s\n")
                else:
                    sys.stderr.write(f"build-remote: the command on {target} stopped its heartbeat without finishing\n")
                break
            if now > deadline:
                sys.stderr.write(
                    f"build-remote: the command on {target} is still running after {timeout_secs}s "
                    "(FERRYX_BUILD_RELAY_TIMEOUT); its heartbeat keeps the host busy until it ends\n"
                )
                break
            time.sleep(1.5)
    finally:
        signal.signal(signal.SIGTERM, signal.SIG_IGN)
        signal.signal(signal.SIGINT, signal.SIG_IGN)
        signal.signal(signal.SIGHUP, signal.SIG_IGN)
        if sid is not None:
            try:
                op({
                    "kind": "agentControl",
                    "op": {
                        "op": "send",
                        "sessionId": sid,
                        "text": f"rm -f {script_path} {out_path} {done_path}",
                        "requestId": str(uuid.uuid4()),
                    },
                })
                time.sleep(0.3)
                close_res = op({
                    "kind": "closeSession",
                    "sessionId": sid,
                    "request": {"requestId": str(uuid.uuid4()), "daemonEpoch": epoch},
                })
                if not is_ok(close_res):
                    sys.stderr.write(f"build-remote: failed to close relay session {sid}: {close_res}\n")
            except Exception as exc:
                sys.stderr.write(f"build-remote: error closing relay session {sid}: {exc}\n")
        if registered_tmp:
            try:
                latest = op({"kind": "projects"})
                if is_ok(latest):
                    rev = latest["response"]["result"]["data"].get("revision", "1")
                    unreg = op({
                        "kind": "unregisterProject",
                        "workspaceId": ws_id,
                        "request": {"requestId": str(uuid.uuid4()), "expectedRevision": rev},
                    })
                    if not is_ok(unreg):
                        sys.stderr.write(f"build-remote: failed to unregister /tmp project: {unreg}\n")
            except Exception as exc:
                sys.stderr.write(f"build-remote: error unregistering /tmp project: {exc}\n")

try:
    main()
except Exception as exc:
    sys.stderr.write(f"build-remote: relay run failed: {exc}\n")
    if not STATE["started"]:
        print(STATE["marker"], flush=True)
    sys.exit(1)
PY
    marker=$(fx_marker_status "$out")
    if grep -qx "$FX_NOT_STARTED" "$out"; then marker=not-started; fi
    LC_ALL=C sed -e '/^__FERRYX_EXIT__[0-9][0-9]*$/d' -e "/^$FX_NOT_STARTED\$/d" -e '/^__FERRYX_SCCACHE_/d' "$out"
    rm -f "$out"
    report_status "$marker"
    fi
    ;;
  cloud)
    # The target is a `"$fx_cli" cloud` provider (daytona, e2b, blaxel, ... or auto). Each
    # run gets a fresh box: acquire, provision at a pushed revision, run, delete. `cloud
    # exec` is capped at 600 s per call, so the job runs detached on the box and this side
    # polls its log and exit file. The clone sits at ~/code/ferryx and the command starts
    # in ~, the same layout as the ssh-unix hosts.
    repo_dir=$(cd "$HERE/.." && pwd)
    [ "$batch_mode" -eq 1 ] && [ -n "${batch_repo:-}" ] && repo_dir="$batch_repo"
    repo_url=${FERRYX_BUILD_REPO_URL:-https://github.com/Indosaram/ferryx.git}
    if [ "$batch_mode" -eq 1 ]; then
      if [ "${FX_BATCH_PUSHED:-0}" -ne 1 ] || [ -z "${FX_BATCH_MERGED_SHA:-}" ]; then
        rev=""
      else
        rev="$FX_BATCH_MERGED_SHA"
      fi
    else
      rev=$(git -C "$repo_dir" rev-parse "${FERRYX_BUILD_REV:-HEAD}" 2>/dev/null) || rev=""
    fi
    stage=$(mktemp -d) || exit 1
    if [ -z "$rev" ] || [ -z "$(git -C "$repo_dir" branch -r --contains "$rev" 2>/dev/null | head -1)" ]; then
      echo "build-remote: ${rev:-${FERRYX_BUILD_REV:-HEAD}} is on no pushed branch; a cloud box clones $repo_url, so push it or set FERRYX_BUILD_REV to a pushed revision" >&2
      status=$not_started
    elif ! acq=$("$fx_cli" cloud acquire --provider "$target" --ttl "${FERRYX_BUILD_CLOUD_TTL:-1h}" --owner-pid "$owner" --json 2>"$stage/acquire.err"); then
      echo "build-remote: cloud acquire on $target failed:" >&2
      grep -v -e '^reconcile:' -e '^This API operation' "$stage/acquire.err" | tail -5 >&2
      status=$not_started
    else
      cloud_box=$(printf '%s' "$acq" | sed -n 's/.*"machine":"\([^"]*\)".*/\1/p')
      cloud_lease=$(printf '%s' "$acq" | sed -n 's/.*"leaseId":"\([^"]*\)".*/\1/p')
      echo "build-remote: cloud box $cloud_box on $target, revision $rev" >&2
      mkdir -p "$stage/job"
      cp "$HERE/lib/linux-build-provision.sh" "$stage/job/provision.sh"
      printf '%s\n' "$scc_script" >"$stage/job/sccache-ensure.sh"
      printf '%s\n' "$quoted" >"$stage/job/cmd.sh"
      cat >"$stage/job/job.sh" <<JOB
cd "\$HOME"
# A subshell, so that an exit below still reaches the rc file.
(
  echo '== provision $rev'
  bash "\$HOME/fxjob/provision.sh" '$repo_url' '$rev' "\$HOME/code/ferryx" || exit $not_started
  { _fx_c_head=\$(git -C "\$HOME/code/ferryx" rev-parse HEAD 2>/dev/null || true); [ "\$_fx_c_head" = '$rev' ] || { echo "batch-gate: cloud HEAD \$_fx_c_head != $rev" >&2; exit $not_started; }; echo "batch-gate: cloud testing \$_fx_c_head"; }
  echo '== sccache'; sh "\$HOME/fxjob/sccache-ensure.sh" >/dev/null || exit 6
  { echo '== command'; [ ! -f "\$HOME/.cargo/env" ] || . "\$HOME/.cargo/env"; export PATH="\$HOME/.bun/bin:\$PATH"
    # Boxes have 10-14 GB of disk: debuginfo and incremental state would fill it in one test build.
    export CARGO_PROFILE_DEV_DEBUG=\${CARGO_PROFILE_DEV_DEBUG:-0} CARGO_PROFILE_TEST_DEBUG=\${CARGO_PROFILE_TEST_DEBUG:-0} CARGO_INCREMENTAL=\${CARGO_INCREMENTAL:-0}
    cd "\$HOME"; bash "\$HOME/fxjob/cmd.sh"; }
) >"\$HOME/fxjob/log" 2>&1
rc=\$?
# A command that filled the disk would leave no room for the rc file, and the poll below would
# wait forever; the box is thrown away, so drop the cargo target and write it again.
if ! { echo \$rc >"\$HOME/fxjob/rc.tmp"; } 2>/dev/null; then
  rm -rf "\$HOME/code/ferryx/target" "\$HOME/fxjob/rc.tmp"
  echo \$rc >"\$HOME/fxjob/rc.tmp"
fi
mv "\$HOME/fxjob/rc.tmp" "\$HOME/fxjob/rc"
JOB
      # Uploaded in 60 KB pieces: one exec is one shell argument, and Linux caps a single
      # argument at 128 KB, which a command carrying an inline patch can exceed.
      { tar -czf - -C "$stage/job" . | base64 | tr -d '\n' | fold -w 61440; echo; } >"$stage/payload"
      cloud_ok=1
      "$fx_cli" cloud exec "$cloud_box" -- 'rm -rf "$HOME/fxjob" && mkdir -p "$HOME/fxjob"' >/dev/null 2>>"$stage/exec.err" || cloud_ok=0
      while [ "$cloud_ok" = 1 ] && IFS= read -r piece; do
        "$fx_cli" cloud exec "$cloud_box" -- "printf %s $piece >>\"\$HOME/fxjob/payload\"" >/dev/null 2>>"$stage/exec.err" || cloud_ok=0
      done <"$stage/payload"
      [ "$cloud_ok" = 1 ] && "$fx_cli" cloud exec "$cloud_box" -- 'cd "$HOME/fxjob" && base64 -d payload | tar -xzf - && { nohup setsid bash job.sh >/dev/null 2>&1 </dev/null & } && echo started' >/dev/null 2>>"$stage/exec.err" || cloud_ok=0
      if [ "$cloud_ok" = 0 ]; then
        echo "build-remote: could not start the job on $cloud_box:" >&2
        grep -v -e '^reconcile:' -e '^This API operation' -e 'plaintext file' "$stage/exec.err" | tail -5 >&2
        status=$not_started
      else
        # Each poll drains the log from the byte offset already shown, in base64 so the
        # count is exact whatever the bytes are, then reads the exit file. A box that stops
        # answering (E2B ends every box after one hour) fails the run after 5 misses.
        off=0; misses=0; status=""
        while [ -z "$status" ]; do
          if "$fx_cli" cloud exec "$cloud_box" -- "printf %s \"\$(cat \"\$HOME/fxjob/rc\" 2>/dev/null)\"; echo; tail -c +$((off + 1)) \"\$HOME/fxjob/log\" 2>/dev/null | head -c 1048576 | base64 | tr -d '\\n'" >"$stage/poll" 2>>"$stage/exec.err"; then
            misses=0
            rc_line=$(sed -n 1p "$stage/poll")
            sed -n 2p "$stage/poll" | base64 -d >"$stage/chunk" 2>/dev/null || : >"$stage/chunk"
            got=$(wc -c <"$stage/chunk" | tr -d ' ')
            cat "$stage/chunk"
            off=$((off + got))
            case "$rc_line" in
              ''|*[!0-9]*) [ "$got" -gt 0 ] || sleep 15 ;;
              *) [ "$got" -gt 0 ] || status=$rc_line ;;
            esac
          else
            misses=$((misses + 1))
            if [ "$misses" -ge 5 ]; then
              echo "build-remote: cloud box $cloud_box stopped answering; treating as failed" >&2
              grep -v -e '^reconcile:' -e '^This API operation' -e 'plaintext file' "$stage/exec.err" | tail -5 >&2
              status=1
            else
              sleep 15
            fi
          fi
        done
      fi
    fi
    cloud_cleanup
    rm -rf "$stage"
    ;;
  salad)
    echo "build-remote: $host is not an execution target" >&2
    status=1
    ;;
  *)
    echo "build-remote: unknown transport '$transport' for $host" >&2
    status=1
    ;;
esac
fi
codespace_stop
release_claim
if [ "$batch_mode" -eq 1 ]; then
  merged_sha="$FX_BATCH_MERGED_SHA"
  fx_batch_cleanup
fi
trap - EXIT INT TERM HUP
if [ "$batch_mode" -eq 1 ] && [ "${#batch_refs[@]}" -ge 2 ] && [ "$status" -ne 0 ]; then
  echo "batch-gate: FAILED (exit $status) testing merged revision $merged_sha (base=$batch_base $batch_base_sha, refs=${batch_refs[*]})" >&2
  echo "batch-gate: culprit not guessed" >&2
  if [ "$batch_attribute" -eq 1 ]; then
    export FERRYX_BATCH_PINNED_REFS="$FX_BATCH_RESOLVED_REFS"
    echo "batch-gate: attributing failure by rerunning failing command per ref" >&2
    declare -a attr_lines=()
    all_passed=1
    for r in "${batch_refs[@]}"; do
      r_sha=$(fx_batch_resolve_ref "$batch_repo" "$r" 2>/dev/null || echo "$r")
      r_rc=0
      declare -a rerun_args=()
      [ -n "$pick_os" ] && rerun_args+=(--os "$pick_os")
      [ "$no_preflight" = "1" ] && rerun_args+=(--no-preflight)
      rerun_args+=(--base "$batch_base_sha" --ref "$r" "$slug" -- "${cmd_argv[@]}")
      "$0" "${rerun_args[@]}" || r_rc=$?
      [ "$r_rc" -eq 0 ] || all_passed=0
      attr_lines+=("$(fx_batch_attribution "$r" "$r_sha" "$r_rc")")
    done
    echo "batch-gate: attribution results (merged=$merged_sha):" >&2
    printf '%s\n' "${attr_lines[@]}" >&2
    if [ "$all_passed" -eq 1 ]; then
      echo "batch-gate: all refs passed individually; failure is a merge interaction across: ${batch_refs[*]}" >&2
    fi
  fi
fi
# A claim this run could not release is not something to swallow: it means the host
# is still booked by a run that is over. Report that instead of a clean exit.
if [ "$release_rc" != 0 ]; then
  [ "$release_rc" = 5 ] && exit 5
  exit 1
fi
exit "$status"
