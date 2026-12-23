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

if command -v systemctl >/dev/null 2>&1; then
  if ! systemctl --user show-environment >/dev/null 2>&1; then
    echo "install-disk-janitor: cannot connect to systemd user bus (XDG_RUNTIME_DIR=${XDG_RUNTIME_DIR:-<unset>}); ferryx-disk-janitor.timer is not active" >&2
    exit 1
  fi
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
fi
