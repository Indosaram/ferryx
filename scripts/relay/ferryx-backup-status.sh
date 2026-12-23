#!/usr/bin/env bash
# Reports the newest Litestream replica time and fails when it is missing or too old.
#
# `litestream generations` prints a header and exits 0 for an empty replica, so the rows are
# what counts. Its `end` column is the time of the newest snapshot or WAL segment.
#
# Usage: ferryx-backup-status.sh <account-db-path> [max-age-secs]
set -euo pipefail

DB="${1:?usage: ferryx-backup-status.sh <account-db-path> [max-age-secs]}"
MAX_AGE="${2:-120}"

if ! output="$(litestream generations -config /etc/litestream.yml "$DB" 2>&1)"; then
  echo "BACKUP_CHECK_FAILED: $output" >&2
  exit 1
fi

# RFC 3339 UTC times in one format sort as text; the day count is the standard civil-date sum.
printf '%s\n' "$output" | awk -v now="$(date -u +%s)" -v max="$MAX_AGE" '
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
    age = now - (days * 86400 + t[4] * 3600 + t[5] * 60 + t[6])
    printf "newest_replica_at=%s age_seconds=%d max_age_seconds=%d\n", newest, age, max
    if (age > max) { print "BACKUP_STALE: the replica is older than " max " s" > "/dev/stderr"; exit 1 }
  }
'
