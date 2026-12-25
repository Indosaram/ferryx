#!/usr/bin/env bash
# Checks that TLC rejects every mutated NDJSON trace, for the reason it was mutated.
#   bash scripts/verify-rejected-traces.sh TRACE_DIR < rows
# A row is `SPEC TRACE_FILE EXPECTED`. EXPECTED names the invariant the trace breaks (TLC exit 12);
# "-" accepts any violated invariant. "~Name" is a temporal property instead (TLC exit 13): the spec
# cannot follow the trace to its end.
# No errexit: a rejection is a non-zero TLC exit, and every row is checked before the verdict.
set -u
traces=${1:?usage: verify-rejected-traces.sh TRACE_DIR < rows}
runner="$(cd "$(dirname "$0")" && pwd)/run-tlc.mjs"
fail=0
while read -r spec trace expected; do
  [ -n "$spec" ] || continue
  echo "Expecting rejection: $spec <- $trace ($expected)"
  case "$expected" in
    -) want=12 text="is violated" ;;
    "~"*) want=13 text="Temporal property ${expected#?} was violated" ;;
    *) want=12 text="Invariant $expected is violated" ;;
  esac
  out="$(bun "$runner" --trace "$spec" "$traces/$trace" 2>&1 </dev/null)"
  code=$?
  if [ "$code" -ne "$want" ]; then
    printf '%s\n' "$out" | tail -20
    echo "ERROR: expected TLC exit $want (violation), got $code: $spec <- $trace" >&2
    fail=1
  elif ! grep -qF -- "$text" <<< "$out"; then
    grep -i violated <<< "$out"
    echo "ERROR: $trace was not rejected by $expected" >&2
    fail=1
  fi
done
[ "$fail" -eq 0 ] || exit 1
echo "All negative traces rejected as expected."
