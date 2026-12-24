#!/usr/bin/env bash
# Runs a command against a reachable PipeWire session.
#
# An SSH login to a Linux desktop often lacks XDG_RUNTIME_DIR even though the
# user's PipeWire is running, so that is tried first. With no session at all,
# a private pipewire + wireplumber pair is started in a scratch runtime dir and
# torn down when the command ends. Exits 2 when neither works.
set -u

uid=$(id -u)
if [ -z "${XDG_RUNTIME_DIR:-}" ] && [ -S "/run/user/$uid/pipewire-0" ]; then
  export XDG_RUNTIME_DIR="/run/user/$uid"
fi

reachable() { timeout 5 pw-cli info 0 >/dev/null 2>&1; }

private_pids=()
cleanup() {
  for pid in "${private_pids[@]}"; do kill "$pid" 2>/dev/null; done
  for pid in "${private_pids[@]}"; do wait "$pid" 2>/dev/null; done
  [ -z "${private_dir:-}" ] || rm -rf "$private_dir"
}
trap cleanup EXIT

if reachable; then
  echo "with-pipewire: using the session at $XDG_RUNTIME_DIR" >&2
else
  command -v pipewire >/dev/null && command -v wireplumber >/dev/null || {
    echo "with-pipewire: no PipeWire session and no pipewire/wireplumber to start one" >&2
    exit 2
  }
  mkdir -p "$HOME/.cache/vtmp"
  private_dir=$(mktemp -d "$HOME/.cache/vtmp/pipewire.XXXXXX")
  chmod 700 "$private_dir"
  export XDG_RUNTIME_DIR="$private_dir" PIPEWIRE_RUNTIME_DIR="$private_dir"
  unset PIPEWIRE_REMOTE
  # wireplumber exits without a session bus, which a headless machine does not have.
  if [ -z "${DBUS_SESSION_BUS_ADDRESS:-}" ] && command -v dbus-daemon >/dev/null; then
    # --fork prints both lines once the bus is listening.
    { read -r DBUS_SESSION_BUS_ADDRESS && read -r dbus_pid; } < <(dbus-daemon --session --fork --print-address=1 --print-pid=1)
    [ -n "${dbus_pid:-}" ] || { echo "with-pipewire: private dbus-daemon never came up" >&2; exit 2; }
    export DBUS_SESSION_BUS_ADDRESS
    private_pids+=("$dbus_pid")
  fi
  pipewire >"$private_dir/pipewire.log" 2>&1 & private_pids+=($!)
  # Wait for the socket by asking the daemon, bounded at 10 s.
  deadline=$((SECONDS + 10))
  until reachable; do
    [ "$SECONDS" -lt "$deadline" ] || { echo "with-pipewire: private pipewire never came up" >&2; cat "$private_dir/pipewire.log" >&2; exit 2; }
    sleep 0.1
  done
  wireplumber >"$private_dir/wireplumber.log" 2>&1 & private_pids+=($!)
  deadline=$((SECONDS + 10))
  until timeout 5 pw-dump 2>/dev/null | grep -q '"application.name": "WirePlumber"'; do
    [ "$SECONDS" -lt "$deadline" ] || { echo "with-pipewire: private wireplumber never registered" >&2; cat "$private_dir/wireplumber.log" >&2; exit 2; }
    sleep 0.1
  done
  echo "with-pipewire: started a private session at $private_dir" >&2
fi

"$@"
