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

if command -v groupadd >/dev/null 2>&1; then
  groupadd -f -r ferryx || true
fi

user="${SUDO_USER:-}"
if [ -n "$user" ] && [ "$user" != root ] && id "$user" >/dev/null 2>&1; then
  if command -v usermod >/dev/null 2>&1; then
    usermod -a -G ferryx "$user" || true
  fi
fi

exit 0
