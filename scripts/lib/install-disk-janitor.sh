#!/usr/bin/env sh
# Installs or updates ~/bin/ferryx-disk-janitor.sh and its systemd user timer.
# Usage: install-disk-janitor.sh <janitor_script_path> <canonical_root> <worktree_root> <target_dir>
set -u

janitor_src=${1:-}
canonical=${2:-$HOME/code/ferryx}
worktree_root=${3:-$HOME/code/ferryx-wt}
target_dir=${4:-$worktree_root/.target}

[ -n "$janitor_src" ] && [ -f "$janitor_src" ] || {
  echo "install-disk-janitor: missing source script: ${janitor_src:-<empty>}" >&2
  exit 1
}

bin_dir=$HOME/bin
unit_dir=${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user
mkdir -p "$bin_dir" "$unit_dir" || exit 1

dest_bin=$bin_dir/ferryx-disk-janitor.sh
svc_file=$unit_dir/ferryx-disk-janitor.service
tmr_file=$unit_dir/ferryx-disk-janitor.timer

tmp_dir=$(mktemp -d 2>/dev/null) || exit 1
trap 'rm -rf "$tmp_dir"' EXIT

cat > "$tmp_dir/service" <<UNIT
[Unit]
Description=Ferryx build host disk janitor

[Service]
Type=oneshot
Nice=19
IOSchedulingClass=idle
Environment=FERRYX_CANONICAL_ROOT=$canonical
Environment=FERRYX_WORKTREE_ROOT=$worktree_root
Environment=FERRYX_TARGET_DIR=$target_dir
ExecStart=%h/bin/ferryx-disk-janitor.sh
UNIT

cat > "$tmp_dir/timer" <<'UNIT'
[Unit]
Description=Run the Ferryx disk janitor every 2 hours

[Timer]
OnBootSec=15min
OnUnitActiveSec=2h
Persistent=true

[Install]
WantedBy=timers.target
UNIT

changed=0
if [ ! -x "$dest_bin" ] || ! cmp -s "$janitor_src" "$dest_bin"; then
  install -m 755 "$janitor_src" "$dest_bin" || exit 1
  changed=1
fi
if [ ! -f "$svc_file" ] || ! cmp -s "$tmp_dir/service" "$svc_file"; then
  cp "$tmp_dir/service" "$svc_file" || exit 1
  changed=1
fi
if [ ! -f "$tmr_file" ] || ! cmp -s "$tmp_dir/timer" "$tmr_file"; then
  cp "$tmp_dir/timer" "$tmr_file" || exit 1
  changed=1
fi

_runtime_root=${FERRYX_SYSTEMD_RUNTIME_ROOT:-/run/user}
if [ -z "${XDG_RUNTIME_DIR:-}" ]; then
  _uid=$(id -u 2>/dev/null || true)
  if [ -n "$_uid" ] && [ -d "$_runtime_root/$_uid" ]; then
    XDG_RUNTIME_DIR="$_runtime_root/$_uid"
    export XDG_RUNTIME_DIR
  fi
fi

shq() {
  printf "'%s'" "$(printf '%s' "$1" | sed "s/'/'\\\\''/g")"
}

# Fallback for systemd-less hosts (e.g. Docker containers): install and run a single
# flock-guarded detached loop that invokes ~/bin/ferryx-disk-janitor.sh every 2 hours.
install_fallback_loop() {
  loop_bin=$bin_dir/ferryx-disk-janitor-loop.sh
  state_dir=${XDG_STATE_HOME:-$HOME/.local/state}
  pid_file=${FERRYX_JANITOR_LOOP_PID:-$state_dir/ferryx-disk-janitor-loop.pid}
  lock_file=${FERRYX_JANITOR_LOOP_LOCK:-${XDG_RUNTIME_DIR:-/tmp}/ferryx-disk-janitor-loop.lock}
  interval=${FERRYX_JANITOR_INTERVAL_SECS:-7200}
  mkdir -p "$state_dir" "$(dirname "$lock_file")" || return 1

  cat > "$tmp_dir/loop.sh" <<LOOP
#!/usr/bin/env sh
set -u
lock_file=$(shq "$lock_file")
pid_file=$(shq "$pid_file")
interval=$(shq "$interval")
canon=$(shq "$canonical")
wt_root=$(shq "$worktree_root")
tgt_dir=$(shq "$target_dir")
janitor_bin=$(shq "$dest_bin")
mkdir -p "\$(dirname "\$pid_file")" "\$(dirname "\$lock_file")" 2>/dev/null || true
if command -v flock >/dev/null 2>&1; then
  exec 7>"\$lock_file" || exit 1
  flock -w 2 7 2>/dev/null || flock -n 7 || exit 0
fi
printf '%s\n' "\$\$" > "\$pid_file"
cleanup() { rm -f "\$pid_file"; }
trap 'cleanup; exit 0' EXIT INT TERM HUP
while :; do
  sleep "\$interval" &
  _sp=\$!
  trap 'kill "\$_sp" 2>/dev/null || true; cleanup; exit 0' INT TERM HUP
  wait "\$_sp" 2>/dev/null || true
  FERRYX_CANONICAL_ROOT="\$canon" FERRYX_WORKTREE_ROOT="\$wt_root" FERRYX_TARGET_DIR="\$tgt_dir" \\
    "\$janitor_bin" >/dev/null 2>&1 || true
done
LOOP

  loop_changed=0
  if [ ! -x "$loop_bin" ] || ! cmp -s "$tmp_dir/loop.sh" "$loop_bin"; then
    install -m 755 "$tmp_dir/loop.sh" "$loop_bin" || return 1
    loop_changed=1
  fi

  live_pid=""
  if [ -r "$pid_file" ]; then
    _cand=$(cat "$pid_file" 2>/dev/null || true)
    case "$_cand" in
      ''|*[!0-9]*) ;;
      *)
        if kill -0 "$_cand" 2>/dev/null; then
          _cmd=$(ps -p "$_cand" -o args= 2>/dev/null || true)
          case "$_cmd" in
            *ferryx-disk-janitor-loop.sh*) live_pid="$_cand" ;;
          esac
        fi ;;
    esac
  fi

  if [ -n "$live_pid" ] && [ "$changed" = 0 ] && [ "$loop_changed" = 0 ]; then
    echo "install-disk-janitor: systemd user bus unavailable; background janitor loop already running (pid $live_pid)" >&2
    return 0
  fi
  if [ -n "$live_pid" ]; then
    kill "$live_pid" 2>/dev/null || true
  fi

  # Scrub target env vars so the long-lived supervisor loop's /proc/<pid>/environ never
  # causes target_usage_status to treat any target directory as busy.
  started_pid=$(
    unset CARGO_TARGET_DIR CARGO_BUILD_TARGET_DIR FERRYX_SHARED_TARGET FERRYX_TARGET_DIR
    nohup sh "$loop_bin" </dev/null >/dev/null 2>&1 &
    printf '%s\n' "$!"
  )
  case "${started_pid:-}" in
    ''|*[!0-9]*)
      echo "install-disk-janitor: failed to start background janitor loop; the disk will fill without it" >&2
      return 1 ;;
  esac
  if ! kill -0 "$started_pid" 2>/dev/null; then
    echo "install-disk-janitor: background janitor loop exited immediately; the disk will fill without it" >&2
    return 1
  fi
  printf '%s\n' "$started_pid" > "$pid_file"
  echo "install-disk-janitor: systemd user bus unavailable; started background janitor loop (pid $started_pid)" >&2
  return 0
}

if command -v systemctl >/dev/null 2>&1 && systemctl --user show-environment >/dev/null 2>&1; then
  if command -v loginctl >/dev/null 2>&1; then
    _user=$(id -un 2>/dev/null || true)
    _linger=""
    if [ -n "$_user" ]; then
      _linger=$(loginctl show-user "$_user" -p Linger --value 2>/dev/null || true)
      if [ -z "$_linger" ]; then
        _linger=$(loginctl show-user "$_user" 2>/dev/null | awk -F= '$1=="Linger"{print $2; exit}' || true)
      fi
    fi
    if [ -n "$_linger" ] && [ "$_linger" != "yes" ]; then
      echo "install-disk-janitor: warning: Linger=$_linger for $_user; ferryx-disk-janitor.timer stops at logout" >&2
    fi
  fi
  timer_enabled=0
  systemctl --user is-enabled ferryx-disk-janitor.timer >/dev/null 2>&1 && timer_enabled=1
  if [ "$changed" = 1 ] || [ "$timer_enabled" = 0 ]; then
    if ! systemctl --user daemon-reload >/dev/null 2>&1 || ! systemctl --user enable --now ferryx-disk-janitor.timer >/dev/null 2>&1; then
      echo "install-disk-janitor: could not enable ferryx-disk-janitor.timer; the disk will fill without it" >&2
      exit 1
    fi
  fi
  if ! systemctl --user is-active ferryx-disk-janitor.timer >/dev/null 2>&1; then
    echo "install-disk-janitor: ferryx-disk-janitor.timer is not active; the disk will fill without it" >&2
    exit 1
  fi
else
  install_fallback_loop || exit 1
fi
