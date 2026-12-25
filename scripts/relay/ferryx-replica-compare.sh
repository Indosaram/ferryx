#!/usr/bin/env bash
# Proves that the Litestream replica holds exactly what the account database holds.
#
# Restores the replica into a private temporary directory and compares SQL dumps of both
# databases, without Litestream's own bookkeeping tables. The live database is opened read-only,
# so the check neither checkpoints nor changes it.
#
# Usage: ferryx-replica-compare.sh <account-db-path>
# Exit codes: 0 same content, 1 the content differs, 3 the comparison could not be made.
set -euo pipefail

DB="${1:?usage: ferryx-replica-compare.sh <account-db-path>}"

cannot() {
  echo "REPLICA_CHECK_FAILED: $*" >&2
  exit 3
}

command -v sqlite3 >/dev/null || cannot "sqlite3 is not installed"
[[ -s "$DB" ]] || cannot "$DB is missing or empty"
tmp="$(mktemp -d)" || cannot "no temporary directory"
trap 'rm -rf "$tmp"' EXIT
trap 'exit 143' TERM
trap 'exit 130' INT

litestream restore -config /etc/litestream.yml -o "$tmp/replica.sqlite3" "$DB" >&2 || cannot "the replica cannot be restored"

# A dump that met an error ends in ROLLBACK, not COMMIT.
dump() {
  sqlite3 -readonly -cmd ".timeout 5000" "$1" .dump > "$tmp/raw" && [[ "$(tail -n 1 "$tmp/raw")" == "COMMIT;" ]] || return 1
  LC_ALL=C grep -avE "^(CREATE TABLE( IF NOT EXISTS)?|INSERT INTO) ['\"]?_litestream_(seq|lock)" "$tmp/raw" > "$2"
}
dump "$DB" "$tmp/database.sql" || cannot "$DB cannot be read"
dump "$tmp/replica.sqlite3" "$tmp/replica.sql" || cannot "the restored replica cannot be read"
if ! cmp -s "$tmp/database.sql" "$tmp/replica.sql"; then
  echo "REPLICA_DIFFERS: the replica does not hold the last write of $DB" >&2
  exit 1
fi
echo "ferryx-replica-compare: the replica holds every write of $DB"
