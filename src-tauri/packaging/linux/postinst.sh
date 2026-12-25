#!/bin/sh
# Post-install script of the Ferryx .deb and .rpm packages.
#
# Creates the `ferryx` group that 50-ferryx-sleep-inhibit.rules grants sleep inhibition to, and
# adds the user who ran the install through sudo, so their headless daemon can keep the
# machine awake without root at runtime. Other users join with `sudo usermod -aG ferryx <user>`.
# The membership applies to processes started after the user's next login (or after
# `systemctl --user daemon-reexec` for a lingering user manager).
# Never fails the install: a missing groupadd or usermod only leaves the rule unused.
set -u

# Debian passes the maintainer phase in $1 (configure/abort-upgrade/...); RPM passes install count (1/2/...).
phase="${1:-configure}"
case "$phase" in
  configure|[1-9]*) ;;
  *) exit 0 ;;
esac

if command -v groupadd >/dev/null 2>&1; then
  groupadd -f -r ferryx || true
fi

# Resolve installing desktop user across sudo, pkexec, and GUI package managers (GNOME Software / Discover).
user="${SUDO_USER:-}"
if [ -z "$user" ] && [ -n "${PKEXEC_UID:-}" ]; then
  user="$(id -nu "$PKEXEC_UID" 2>/dev/null || true)"
fi
if [ -z "$user" ] && command -v loginctl >/dev/null 2>&1; then
  user="$(loginctl list-sessions --no-legend 2>/dev/null | awk '$3 != "root" && $3 != "" { print $3; exit }' || true)"
fi

if [ -n "$user" ] && [ "$user" != root ] && id "$user" >/dev/null 2>&1; then
  if command -v usermod >/dev/null 2>&1; then
    usermod -a -G ferryx "$user" || true
  fi
fi

# Reload udev rules so /dev/uinput picks up the `ferryx` group without requiring a reboot.
if command -v udevadm >/dev/null 2>&1; then
  udevadm control --reload-rules >/dev/null 2>&1 || true
  udevadm trigger --name-match=uinput >/dev/null 2>&1 || true
fi

exit 0
