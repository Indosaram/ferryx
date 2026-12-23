#!/usr/bin/env bash
# Copies the primary relay's machine_keys.json to the warm standby via atomic rename.
#
# Both ends are checked: this host must not carry `standby.readonly`, and the receiver must.
# An old primary that boots again after a promotion therefore cannot overwrite the key registry
# of the host that replaced it. The byte count refuses a copy cut short by a dropped connection.
#
# Usage: ferryx-machine-keys-sync.sh <relay-data-dir> <account-data-dir> <standby-ssh> <standby-account-data-dir> <standby-relay-data-dir> <standby-user>
set -euo pipefail

if [[ $# -ne 6 ]]; then
  echo "usage: ferryx-machine-keys-sync.sh <relay-data-dir> <account-data-dir> <standby-ssh> <standby-account-data-dir> <standby-relay-data-dir> <standby-user>" >&2
  exit 2
fi
SRC="$1/machine_keys.json"
ACCOUNT_DATA_DIR="$2"
STANDBY_SSH="$3"
STANDBY_ACCOUNT_DIR="$4"
STANDBY_RELAY_DIR="$5"
STANDBY_USER="$6"

if [[ -f "$ACCOUNT_DATA_DIR/standby.readonly" ]]; then
  echo "ferryx-machine-keys-sync: standby.readonly present; skipping sync" >&2
  exit 0
fi
if [[ ! -f "$SRC" ]]; then
  echo "ferryx-machine-keys-sync: MACHINE_KEYS_MISSING: $SRC does not exist (wrong relay data directory, or no machine has enrolled yet)" >&2
  exit 1
fi

# Runs on the standby inside single quotes, so it must not contain any.
remote_script='
set -euo pipefail
account_dir="$1"; relay_dir="$2"; user="$3"; bytes="$4"
if [ ! -f "$account_dir/standby.readonly" ]; then
  echo "ferryx-machine-keys-sync: receiver is not a standby (no standby.readonly); refusing" >&2
  exit 1
fi
tmp="$(mktemp "$relay_dir/.machine_keys.json.XXXXXXXX")"
trap "rm -f \"$tmp\"" EXIT
cat > "$tmp"
if [ "$(wc -c < "$tmp")" -ne "$bytes" ]; then
  echo "ferryx-machine-keys-sync: incomplete copy; keeping the current file" >&2
  exit 1
fi
chmod 0600 "$tmp"
chown "$user:$user" "$tmp"
mv -f "$tmp" "$relay_dir/machine_keys.json"
'

bytes="$(wc -c < "$SRC" | tr -d ' ')"
ssh "$STANDBY_SSH" \
  "sudo bash -c '$remote_script' -- '$STANDBY_ACCOUNT_DIR' '$STANDBY_RELAY_DIR' '$STANDBY_USER' '$bytes'" < "$SRC"
echo "ferryx-machine-keys-sync: synced $STANDBY_SSH:$STANDBY_RELAY_DIR/machine_keys.json"
