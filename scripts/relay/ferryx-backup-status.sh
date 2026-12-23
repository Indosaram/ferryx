#!/usr/bin/env bash
# Reports the newest Litestream replica time and fails when the replica is behind the database.
#
# "Behind" means that a write has been missing from the replica for longer than the limit. An idle
# database is not behind, however old its newest replica time is. The last write is the newest file
# time of the database and its WAL, which only suggests a write (a checkpoint moves it too), so the
# contents are compared before the replica is called stale. A write that is not replicated yet is
# watched until it arrives or passes the limit.
#
# On a standby (`standby.readonly`) the database is a copy of the replica, so there is nothing to
# be behind: only the replica's age is reported.
#
# `litestream generations` prints a header and exits 0 for an empty replica, so the rows are
# what counts. Its `end` column is the time of the newest snapshot or WAL segment.
#
# Usage: ferryx-backup-status.sh <account-db-path> [max-lag-secs]
set -euo pipefail

DB="${1:?usage: ferryx-backup-status.sh <account-db-path> [max-lag-secs]}"
MAX_LAG="${2:-120}"

# Prints "<epoch> <RFC 3339 time>" of the newest replica row.
newest_replica() {
  local output
  if ! output="$(litestream generations -config /etc/litestream.yml "$DB" 2>&1)"; then
    echo "BACKUP_CHECK_FAILED: $output" >&2
    return 1
  fi
  # RFC 3339 UTC times in one format sort as text; the day count is the standard civil-date sum.
  printf '%s\n' "$output" | awk '
    $2 ~ /^[0-9a-f]+$/ && length($2) == 16 && $5 > newest { newest = $5 }
    END {
      if (newest == "") { print "BACKUP_MISSING: the replica has no generation" > "/dev/stderr"; exit 1 }
      if (newest !~ /^[0-9]+-[0-9]+-[0-9]+T[0-9]+:[0-9]+:[0-9]+Z$/) {
        print "BACKUP_CHECK_FAILED: unexpected replica time " newest > "/dev/stderr"; exit 1
      }
      split(newest, t, /[-T:Z]/)
      y = t[1]; m = t[2]
      if (m <= 2) { y--; m += 12 }
      days = 365 * y + int(y / 4) - int(y / 100) + int(y / 400) + int((153 * (m - 3) + 2) / 5) + t[3] - 719469
      printf "%d %s\n", days * 86400 + t[4] * 3600 + t[5] * 60 + t[6], newest
    }
  '
}

# report <seconds that a write has been missing>
report() {
  echo "newest_replica_at=$replica_at age_seconds=$((now - replica_epoch)) unreplicated_seconds=$1 max_lag_seconds=$MAX_LAG"
}

if [[ -f "$(dirname "$DB")/standby.readonly" ]]; then
  newest="$(newest_replica)"
  read -r replica_epoch replica_at <<<"$newest"
  now="$(date +%s)"
  echo "newest_replica_at=$replica_at age_seconds=$((now - replica_epoch))"
  exit 0
fi

[[ -s "$DB" ]] || { echo "BACKUP_CHECK_FAILED: $DB is missing or empty" >&2; exit 1; }
last_write="$(date -r "$DB" +%s)"
if [[ -s "$DB-wal" ]]; then
  wal_write="$(date -r "$DB-wal" +%s)"
  ((wal_write <= last_write)) || last_write="$wal_write"
fi

while :; do
  newest="$(newest_replica)"
  read -r replica_epoch replica_at <<<"$newest"
  now="$(date +%s)"
  # Both times are whole seconds, so equal times do not say which came first.
  if ((replica_epoch > last_write || now - replica_epoch <= MAX_LAG)); then
    report $((replica_epoch >= last_write ? 0 : now - last_write))
    exit 0
  fi
  ((now - last_write <= MAX_LAG)) || break
  sleep 2
done

compared=0
bash "$(dirname "$0")/ferryx-replica-compare.sh" "$DB" >&2 || compared=$?
if [[ $compared -eq 0 ]]; then
  report 0
  exit 0
fi
report $((now - last_write))
if [[ $compared -ne 1 ]]; then
  echo "BACKUP_CHECK_FAILED: the newest write may be missing from the replica, and they could not be compared" >&2
  exit 1
fi
echo "BACKUP_STALE: the replica has been behind the database for more than $MAX_LAG s" >&2
exit 1
