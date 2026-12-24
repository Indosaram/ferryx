#!/bin/bash
# Todo-4 acceptance on a disposable macOS runner: the hidden-UID checkpoint first, then the
# full build/install/loopback/reinstall/uninstall check. Exits non-zero if either fails.
set -u
here=$(cd "$(dirname "$0")" && pwd)
echo "=== CHECKPOINT"
bash "$here/checkpoint/run.sh"; cp_rc=$?
echo "CHECKPOINT_RC=$cp_rc"
echo "=== HOST TEST"
bash "$here/host-test.sh"; ht_rc=$?
echo "HOSTTEST_RC=$ht_rc"
[ "$cp_rc" = 0 ] && [ "$ht_rc" = 0 ]
