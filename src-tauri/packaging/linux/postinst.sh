#!/bin/sh
# Post-install script of the Ferryx .deb and .rpm packages.
#
# Creates the `ferryx` group. 50-ferryx-sleep-inhibit.rules lets its members keep the machine
# awake without root, and 70-ferryx-uinput.rules lets them open /dev/uinput, which is enough to
# type and click in every session on this machine. So only the user who ran the install joins:
# the one behind sudo or pkexec, or, when neither names one, the only person logged in. With
# nobody or several people logged in no one joins, and the script prints how to do it:
# `sudo usermod -aG ferryx <user>`.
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

# The UID of the only person logged in. Greeters, services and system accounts are not people.
only_logged_in_uid() {
  loginctl list-sessions --no-legend 2>/dev/null | while read -r session _; do
    loginctl show-session "$session" -p User -p Class 2>/dev/null | awk -F= '
      $1 == "User" { uid = $2 + 0 }
      $1 == "Class" { class = $2 }
      END { if (class == "user" && uid >= 1000 && uid != 65534) print uid }'
  done | sort -u | awk '{ uid = $1 } END { if (NR == 1) print uid }'
}

# Resolve installing desktop user across sudo, pkexec, and GUI package managers (GNOME Software / Discover).
user="${SUDO_USER:-}"
if [ -z "$user" ] && [ -n "${PKEXEC_UID:-}" ]; then
  user="$(id -nu "$PKEXEC_UID" 2>/dev/null || true)"
fi
if [ -z "$user" ] && command -v loginctl >/dev/null 2>&1; then
  uid="$(only_logged_in_uid)"
  if [ -n "$uid" ]; then
    user="$(id -nu "$uid" 2>/dev/null || true)"
  fi
fi

if [ -n "$user" ] && [ "$user" != root ] && id "$user" >/dev/null 2>&1; then
  if command -v usermod >/dev/null 2>&1; then
    usermod -a -G ferryx "$user" || true
  fi
else
  echo "Ferryx: no user was added to the 'ferryx' group. To let a user's Ferryx control this"
  echo "machine's keyboard and mouse and keep it awake, run: sudo usermod -aG ferryx <user>"
fi

# Reload udev rules so /dev/uinput picks up the `ferryx` group without requiring a reboot.
if command -v udevadm >/dev/null 2>&1; then
  udevadm control --reload-rules >/dev/null 2>&1 || true
  udevadm trigger --name-match=uinput >/dev/null 2>&1 || true
fi

exit 0
