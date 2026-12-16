#!/usr/bin/env bash
set -u

HERE=$(cd "$(dirname "$0")" && pwd)
. "$HERE/lib/build-host-claims.sh" || { echo "build-remote: claim library missing: $HERE/lib/build-host-claims.sh" >&2; exit 2; }
prune_target=$(cat "$HERE/lib/prune-shared-target.sh") || { echo "build-remote: target pruning missing: $HERE/lib/prune-shared-target.sh" >&2; exit 2; }

usage() {
  cat >&2 <<'MSG'
usage: scripts/build-remote.sh [--os <linux|darwin|windows>] <slug> -- <command...>
  --os      pick only a host of that OS (forwarded to the picker; same filter as
            FERRYX_BUILD_OS, win32 is accepted for windows)
  <slug>    short name for this run, used in the log path (lowercase, - only)
  command   executed on the picked host, via that host's transport
env (passed to scripts/pick-build-host.sh):
  FERRYX_BUILD_OS=linux|darwin|windows   pick only a host running that OS
  FERRYX_BUILD_NO_CLOUD=1                never fall back to a cloud sandbox
exit: remote status; 2 usage, 3 no idle host, 4 no roster, 5 claim not ours, 1 untrusted status
MSG
  exit 2
}

pick_os=""
if [ "${1:-}" = "--os" ]; then
  # An explicit empty value is a usage error, never a silently disabled filter.
  [ $# -ge 2 ] && [ -n "$2" ] || usage
  pick_os=$2; shift 2
fi
[ $# -ge 3 ] || usage
slug=$1; shift
[ "$1" = "--" ] || usage
shift
[ $# -ge 1 ] || usage
case "$slug" in ''|*[!a-z0-9-]*) echo "slug must be lowercase letters, digits and -" >&2; exit 2 ;; esac

PICK=$HERE/pick-build-host.sh
[ -x "$PICK" ] || { echo "picker not found or not executable: $PICK" >&2; exit 2; }

# The claim must name a process that outlives the picker, or it goes stale the
# moment the picker exits. The picker has always honoured this variable.
owner=$$
export FERRYX_BUILD_OWNER_PID=$owner
# FERRYX_BUILD_OS / FERRYX_BUILD_NO_CLOUD reach the picker through the inherited environment.
if [ -n "$pick_os" ]; then host=$("$PICK" --os "$pick_os"); else host=$("$PICK"); fi
rc=$?
case "$rc" in
  0) ;;
  3) echo "build-remote: no idle host; nothing was run" >&2; exit 3 ;;
  4) echo "build-remote: no build-host roster" >&2; exit 4 ;;
  *) echo "build-remote: picker failed with exit $rc" >&2; exit "$rc" ;;
esac
[ -n "$host" ] || { echo "build-remote: picker printed no host" >&2; exit 1; }
# On a multi-slot host the claim is one of <host>, <host>@2, ...: the one naming this
# pid. Every claim operation below works on that name, never on another slot's.
claim=$(fx_claim_find_owned "$host" "$owner") || {
  echo "build-remote: claim on $host is not ours any more; refusing to start" >&2
  exit 5
}

# From here on this process owns a claim, so every exit below has to release it -
# including the ones that only mean the roster is unusable. The traps go up before
# the first of them, not after the transport is known. The claim never outlives this
# process: a remote command that keeps running after it (a killed client, a dropped
# link) keeps its slot busy through its own heartbeat on the host, which every picker
# reads (fx_remote_run_script), so nothing here has to guess how long that takes.
settled=0

# The exit status of the release is reported, never discarded: a refusal means another
# run holds the host now and this one has to say so.
release_rc=0
release_claim() {
  [ "$settled" = 0 ] || return 0
  settled=1
  fx_claim_release "$claim" "$owner" || release_rc=$?
  case "$release_rc" in
    0) ;;
    5) echo "build-remote: claim on $claim is live and not ours; not released" >&2 ;;
    *) echo "build-remote: could not release the claim on $claim (exit $release_rc)" >&2 ;;
  esac
  return 0
}
# A cloud box is this run's own machine: deleting it ends the remote command, so the
# claim can be released instead of held as a lease.
cloud_box=""; cloud_lease=""; fx_cli=${FERRYX_CLI:-ferryx-cli}
cloud_cleanup() {
  [ -n "$cloud_box" ] || return 0
  local box=$cloud_box
  cloud_box=""
  if "$fx_cli" cloud release "$box" ${cloud_lease:+--lease "$cloud_lease"} --delete >/dev/null 2>&1 \
    || "$fx_cli" cloud delete "$box" >/dev/null 2>&1; then
    echo "build-remote: cloud box $box deleted" >&2
  else
    echo "build-remote: could not delete cloud box $box; run: "$fx_cli" cloud delete $box" >&2
  fi
}
on_signal() {
  cloud_cleanup
  release_claim
  exit 1
}
trap 'cloud_cleanup; release_claim' EXIT
trap 'on_signal' INT TERM HUP

roster=${FERRYX_BUILD_HOSTS_FILE:-$HOME/.config/ferryx/build-hosts}
read -r transport target extra < <(awk -v h="$host" '$1==h && $2 !~ /^#/ {$1=""; print; exit}' "$roster")
for tok in ${extra:-}; do
  case "$tok" in
    cli=?*) [ -n "${FERRYX_CLI:-}" ] || fx_cli=${tok#cli=} ;;
    # The image a cloud box boots from, read by the provider adapter at acquire time
    # (`E2B_TEMPLATE`, `DAYTONA_SNAPSHOT`); a line without it keeps the account default, which
    # is too small to build (e2b `base`: 2 vCPU / 512 MB; Daytona: 1 vCPU / 1 GB / 3 GB).
    template=?*)
      case "$target" in
        e2b) export E2B_TEMPLATE=${tok#template=} ;;
        daytona|daytona-alt) export DAYTONA_SNAPSHOT=${tok#template=} ;;
      esac ;;
  esac
done
[ -n "${transport:-}" ] || { echo "build-remote: host $host is not in the roster" >&2; exit 1; }
[ -n "${target:-}" ] || { echo "build-remote: host $host has no target in the roster" >&2; exit 1; }

# Never run on a host whose claim someone else replaced between the picker's
# write and this point. Another session may own it now; picking a different host
# silently would put two builds on one machine, so this fails closed instead.
# `settled` stops the EXIT trap from touching a claim this run does not own.
fx_claim_owned_by "$claim" "$owner" || {
  settled=1
  echo "build-remote: claim on $claim is not ours any more; refusing to start" >&2
  exit 5
}

quoted=$(fx_quote_argv "$@")
echo "build-remote: $host ($transport) <- $quoted" >&2
quoted="$prune_target
$quoted"
# What every shell transport runs on the host: the command under this claim's heartbeat.
run=$(fx_remote_run_script "$claim" "$quoted")

# Sets `status` from a marker value; never exits, so the single tail at the end of
# this file decides the process status for every transport.
report_status() {
  case "${1:-}" in
    '') ;;
    *) status=$1; return 0 ;;
  esac
  # Tailscale SSH never sends exit-status and the marker is the only evidence the
  # remote side finished. Absence of it is a failure. The command may still be running,
  # but its heartbeat keeps the slot busy for as long as it does, so the claim is
  # released as usual.
  echo "build-remote: remote command sent no exit marker; treating as failed" >&2
  status=1
}

status=0
case "$transport" in
  ssh-unix|ssh-darwin)
    # Tailscale SSH never sends the channel exit-status request, so ssh itself
    # exits 0 on remote failure; the remote side reports its status on a marker
    # line. The run script travels as one quoted bash -c word on stdin to the login shell
    # (which sets up PATH), so no hop re-splits a word.
    out=$(mktemp) || exit 1
    {
      printf 'bash -c %s\n' "$(fx_shquote "$run")"
      printf 's=$?\n'
      printf 'echo "__FERRYX_EXIT__$s"\n'
    } | ssh -o BatchMode=yes -o ClearAllForwardings=yes -T "$target" >"$out" 2>&1
    marker=$(fx_marker_status "$out")
    LC_ALL=C sed '/^__FERRYX_EXIT__[0-9][0-9]*$/d' "$out"
    rm -f "$out"
    report_status "$marker"
    ;;
  ssh-win32)
    # Same marker as the unix paths: this transport reports nothing better, so an
    # absent marker must not read as success. CRLF would hide it, hence tr -d '\r'.
    out=$(mktemp) || exit 1
    {
      printf 'bash -c %s\n' "$(fx_shquote "$run")"
      printf 's=$?\n'
      printf 'echo "__FERRYX_EXIT__$s"\n'
    } | ssh -o BatchMode=yes -o ClearAllForwardings=yes -T "$target" '"C:/Program Files/Git/bin/bash.exe" -s' 2>&1 | tr -d '\r' >"$out"
    marker=$(fx_marker_status "$out")
    LC_ALL=C sed '/^__FERRYX_EXIT__[0-9][0-9]*$/d' "$out"
    rm -f "$out"
    report_status "$marker"
    ;;
  instabox)
    instabox exec -timeout 600 "$target" -- "$quoted"
    status=$?
    ;;
  relay|ferryx-relay)
    if command -v ferryx-cli >/dev/null 2>&1 \
      && ferryx-cli api list 2>/dev/null | grep -q '"exec"' \
      && ferryx-cli "$host" capabilities 2>/dev/null | grep -q '"execV1"' \
      && python3 -c '
import json, os, socket
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM); s.settimeout(3)
s.connect(os.path.join(os.environ.get("FERRYX_RUNTIME_DIR") or f"/tmp/ferryx-{os.getuid()}", "daemon.sock"))
f = s.makefile("rw", encoding="utf-8")
def rpc(req): f.write(json.dumps(req)+"\n"); f.flush(); return json.loads(f.readline())
assert rpc({"type":"handshake","version":6,"token":None}).get("type") == "handshakeOk"
' 2>/dev/null; then
      if ferryx-cli exec --host "$host" -n -- /bin/sh -c "[ -f /etc/profile.d/ferryx-toolchain.sh ] && . /etc/profile.d/ferryx-toolchain.sh; $run"; then
        status=0
      else
        status=$?
      fi
      # execV1 reports the remote status itself, so it is authoritative.
      report_status "$status"
    else
    out=$(mktemp) || exit 1
    python3 - "$target" "$run" >"$out" 2>&1 <<'PY'
import base64, json, os, signal, socket, sys, time, uuid

def _handle_term(signum, _frame):
    raise SystemExit(128 + signum)

def main():
    signal.signal(signal.SIGTERM, _handle_term)
    signal.signal(signal.SIGHUP, _handle_term)
    target, cmd = sys.argv[1], sys.argv[2]
    rdir = os.environ.get("FERRYX_RUNTIME_DIR") or f"/tmp/ferryx-{os.getuid()}"
    sock_path = os.path.join(rdir, "daemon.sock")

    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.settimeout(30)
    s.connect(sock_path)
    f = s.makefile("rw", encoding="utf-8")

    def rpc(req):
        f.write(json.dumps(req) + "\n")
        f.flush()
        line = f.readline()
        if not line:
            raise RuntimeError("daemon closed connection")
        return json.loads(line)

    if rpc({"type": "handshake", "version": 6, "token": None}).get("type") != "handshakeOk":
        sys.stderr.write("build-remote: relay daemon handshake failed\n")
        sys.exit(1)

    hosts = rpc({"type": "pairedHostList"}).get("hosts", [])
    host = next(
        (h for h in hosts if target in (h.get("hostId"), h.get("displayLabel"), h.get("machineId"))),
        None,
    )
    if not host or not host.get("online") or host.get("authStatus") != "paired":
        sys.stderr.write(f"build-remote: relay host {target} is not online/paired\n")
        sys.exit(1)

    hid, gen = host["hostId"], host["generation"]

    def op(operation):
        return rpc({"type": "pairedHostOperation", "request": {"hostId": hid, "generation": gen, "operation": operation}})

    projs = op({"kind": "projects"})
    if projs.get("type") != "pairedHostOperationOk":
        sys.stderr.write(f"build-remote: failed to list projects on {target}: {projs}\n")
        sys.exit(1)

    proj_list = projs["response"]["result"]["data"].get("projects", [])
    tmp_proj = next((p for p in proj_list if p.get("repoRoot") == "/tmp"), None)
    registered_tmp = False
    if tmp_proj is None:
        reg = op({"kind": "registerProject", "request": {"requestId": str(uuid.uuid4()), "repoPath": "/tmp"}})
        if reg.get("type") != "pairedHostOperationOk":
            sys.stderr.write(f"build-remote: failed to register /tmp on {target}: {reg}\n")
            sys.exit(1)
        tmp_proj = reg["response"]["result"]["data"]
        registered_tmp = True

    ws_id = tmp_proj["remoteWorkspaceId"]
    run_id = uuid.uuid4().hex[:12]
    script_path = f"/tmp/fx-br-{run_id}.sh"
    out_path = f"/tmp/fx-br-{run_id}.out"
    done_path = f"/tmp/fx-br-{run_id}.done"

    wrapper = (
        "#!/usr/bin/env bash\n"
        "set +e\n"
        "[ -f /etc/profile.d/ferryx-toolchain.sh ] && . /etc/profile.d/ferryx-toolchain.sh\n"
        "(\n"
        f"{cmd}\n"
        f") >{out_path} 2>&1\n"
        "s=$?\n"
        f"printf '__FERRYX_EXIT__%d\\n' \"$s\" >>{out_path}\n"
        f"touch {done_path}\n"
    ).encode("utf-8")

    upload_id = str(uuid.uuid4())
    chunk_size = 16384
    total_bytes = len(wrapper)
    for wr_off in range(0, max(1, total_bytes), chunk_size):
        chunk = wrapper[wr_off : wr_off + chunk_size]
        wr = op({
            "kind": "fileWrite",
            "request": {
                "requestId": str(uuid.uuid4()),
                "path": script_path,
                "uploadId": upload_id,
                "offset": wr_off,
                "totalBytes": total_bytes,
                "data": base64.b64encode(chunk).decode("ascii"),
            },
        })
        if wr.get("type") != "pairedHostOperationOk":
            sys.stderr.write(f"build-remote: failed to upload runner script: {wr}\n")
            sys.exit(1)

    sess = op({
        "kind": "createSession",
        "request": {
            "requestId": str(uuid.uuid4()),
            "workspaceId": ws_id,
            "worktree": None,
            "cols": 120,
            "rows": 40,
            "inheritFromSessionId": None,
            "cwdRelative": None,
            "startup": {"kind": "shell"},
        },
    })
    if sess.get("type") != "pairedHostOperationOk":
        sys.stderr.write(f"build-remote: failed to create relay session: {sess}\n")
        sys.exit(1)

    sdata = sess["response"]["result"]["data"]
    sid = sdata["target"]["sessionId"]
    epoch = sdata["target"]["daemonEpoch"]

    try:
        op({
            "kind": "agentControl",
            "op": {"op": "wait", "sessionId": sid, "until": "idle", "after": 0, "timeoutMs": 5000},
        })
        send_res = op({
            "kind": "agentControl",
            "op": {
                "op": "send",
                "sessionId": sid,
                "text": f"nohup bash {script_path} >/dev/null 2>&1 &",
                "requestId": str(uuid.uuid4()),
            },
        })
        if send_res.get("type") != "pairedHostOperationOk":
            sys.stderr.write(f"build-remote: failed to start remote command: {send_res}\n")
            sys.exit(1)

        offset = 0
        def drain_out():
            nonlocal offset
            while True:
                rd = op({
                    "kind": "fileRead",
                    "request": {
                        "requestId": str(uuid.uuid4()),
                        "path": out_path,
                        "offset": offset,
                        "length": 65536,
                        "copy": True,
                    },
                })
                if rd.get("type") != "pairedHostOperationOk":
                    break
                rdata = rd["response"]["result"]["data"]
                raw = base64.b64decode(rdata.get("data", ""))
                if raw:
                    sys.stdout.buffer.write(raw)
                    sys.stdout.buffer.flush()
                    offset += len(raw)
                if rdata.get("eof", True):
                    break

        consecutive_errors = 0
        while True:
            done = op({
                "kind": "fileRead",
                "request": {
                    "requestId": str(uuid.uuid4()),
                    "path": done_path,
                    "offset": 0,
                    "length": 1,
                    "copy": True,
                },
            })
            drain_out()
            if done.get("type") == "pairedHostOperationOk":
                drain_out()
                break
            err = done.get("error", {})
            mcode = (err.get("machineError") or {}).get("code")
            if err.get("code") == "NOT_FOUND" or mcode == "NOT_FOUND":
                consecutive_errors = 0
            else:
                consecutive_errors += 1
                if consecutive_errors >= 10:
                    sys.stderr.write(f"build-remote: lost relay host {target}: {done}\n")
                    break
            time.sleep(1.5)

        op({
            "kind": "agentControl",
            "op": {
                "op": "send",
                "sessionId": sid,
                "text": f"rm -f {script_path} {out_path} {done_path}",
                "requestId": str(uuid.uuid4()),
            },
        })
        time.sleep(0.3)
    finally:
        signal.signal(signal.SIGTERM, signal.SIG_IGN)
        signal.signal(signal.SIGINT, signal.SIG_IGN)
        signal.signal(signal.SIGHUP, signal.SIG_IGN)
        try:
            close_res = op({
                "kind": "closeSession",
                "sessionId": sid,
                "request": {"requestId": str(uuid.uuid4()), "daemonEpoch": epoch},
            })
            if close_res.get("type") != "pairedHostOperationOk":
                sys.stderr.write(f"build-remote: failed to close relay session {sid}: {close_res}\n")
        except Exception as exc:
            sys.stderr.write(f"build-remote: error closing relay session {sid}: {exc}\n")
        if registered_tmp:
            try:
                latest = op({"kind": "projects"})
                if latest.get("type") == "pairedHostOperationOk":
                    rev = latest["response"]["result"]["data"].get("revision", "1")
                    op({
                        "kind": "unregisterProject",
                        "workspaceId": ws_id,
                        "request": {"requestId": str(uuid.uuid4()), "expectedRevision": rev},
                    })
            except Exception as exc:
                sys.stderr.write(f"build-remote: error unregistering /tmp project: {exc}\n")

main()
PY
    marker=$(fx_marker_status "$out")
    LC_ALL=C sed '/^__FERRYX_EXIT__[0-9][0-9]*$/d' "$out"
    rm -f "$out"
    report_status "$marker"
    fi
    ;;
  cloud)
    # The target is a `"$fx_cli" cloud` provider (daytona, e2b, blaxel, ... or auto). Each
    # run gets a fresh box: acquire, provision at a pushed revision, run, delete. `cloud
    # exec` is capped at 600 s per call, so the job runs detached on the box and this side
    # polls its log and exit file. The clone sits at ~/code/ferryx and the command starts
    # in ~, the same layout as the ssh-unix hosts.
    repo_dir=$(cd "$HERE/.." && pwd)
    repo_url=${FERRYX_BUILD_REPO_URL:-https://github.com/Indosaram/ferryx.git}
    rev=$(git -C "$repo_dir" rev-parse "${FERRYX_BUILD_REV:-HEAD}" 2>/dev/null) || rev=""
    stage=$(mktemp -d) || exit 1
    if [ -z "$rev" ] || [ -z "$(git -C "$repo_dir" branch -r --contains "$rev" 2>/dev/null | head -1)" ]; then
      echo "build-remote: ${rev:-${FERRYX_BUILD_REV:-HEAD}} is on no pushed branch; a cloud box clones $repo_url, so push it or set FERRYX_BUILD_REV to a pushed revision" >&2
      status=1
    elif ! acq=$("$fx_cli" cloud acquire --provider "$target" --ttl "${FERRYX_BUILD_CLOUD_TTL:-1h}" --owner-pid "$owner" --json 2>"$stage/acquire.err"); then
      echo "build-remote: cloud acquire on $target failed:" >&2
      grep -v -e '^reconcile:' -e '^This API operation' "$stage/acquire.err" | tail -5 >&2
      status=1
    else
      cloud_box=$(printf '%s' "$acq" | sed -n 's/.*"machine":"\([^"]*\)".*/\1/p')
      cloud_lease=$(printf '%s' "$acq" | sed -n 's/.*"leaseId":"\([^"]*\)".*/\1/p')
      echo "build-remote: cloud box $cloud_box on $target, revision $rev" >&2
      mkdir -p "$stage/job"
      cp "$HERE/lib/linux-build-provision.sh" "$stage/job/provision.sh"
      printf '%s\n' "$quoted" >"$stage/job/cmd.sh"
      cat >"$stage/job/job.sh" <<JOB
cd "\$HOME"
{
  echo '== provision $rev'
  bash "\$HOME/fxjob/provision.sh" '$repo_url' '$rev' "\$HOME/code/ferryx" &&
  { echo '== command'; [ ! -f "\$HOME/.cargo/env" ] || . "\$HOME/.cargo/env"; export PATH="\$HOME/.bun/bin:\$PATH"
    # Boxes have 10-14 GB of disk: debuginfo and incremental state would fill it in one test build.
    export CARGO_PROFILE_DEV_DEBUG=\${CARGO_PROFILE_DEV_DEBUG:-0} CARGO_PROFILE_TEST_DEBUG=\${CARGO_PROFILE_TEST_DEBUG:-0} CARGO_INCREMENTAL=\${CARGO_INCREMENTAL:-0}
    cd "\$HOME"; bash "\$HOME/fxjob/cmd.sh"; }
} >"\$HOME/fxjob/log" 2>&1
rc=\$?
# A command that filled the disk would leave no room for the rc file, and the poll below would
# wait forever; the box is thrown away, so drop the cargo target and write it again.
if ! { echo \$rc >"\$HOME/fxjob/rc.tmp"; } 2>/dev/null; then
  rm -rf "\$HOME/code/ferryx/src-tauri/target" "\$HOME/fxjob/rc.tmp"
  echo \$rc >"\$HOME/fxjob/rc.tmp"
fi
mv "\$HOME/fxjob/rc.tmp" "\$HOME/fxjob/rc"
JOB
      # Uploaded in 60 KB pieces: one exec is one shell argument, and Linux caps a single
      # argument at 128 KB, which a command carrying an inline patch can exceed.
      { tar -czf - -C "$stage/job" . | base64 | tr -d '\n' | fold -w 61440; echo; } >"$stage/payload"
      cloud_ok=1
      "$fx_cli" cloud exec "$cloud_box" -- 'rm -rf "$HOME/fxjob" && mkdir -p "$HOME/fxjob"' >/dev/null 2>>"$stage/exec.err" || cloud_ok=0
      while [ "$cloud_ok" = 1 ] && IFS= read -r piece; do
        "$fx_cli" cloud exec "$cloud_box" -- "printf %s $piece >>\"\$HOME/fxjob/payload\"" >/dev/null 2>>"$stage/exec.err" || cloud_ok=0
      done <"$stage/payload"
      [ "$cloud_ok" = 1 ] && "$fx_cli" cloud exec "$cloud_box" -- 'cd "$HOME/fxjob" && base64 -d payload | tar -xzf - && { nohup setsid bash job.sh >/dev/null 2>&1 </dev/null & } && echo started' >/dev/null 2>>"$stage/exec.err" || cloud_ok=0
      if [ "$cloud_ok" = 0 ]; then
        echo "build-remote: could not start the job on $cloud_box:" >&2
        grep -v -e '^reconcile:' -e '^This API operation' -e 'plaintext file' "$stage/exec.err" | tail -5 >&2
        status=1
      else
        # Each poll drains the log from the byte offset already shown, in base64 so the
        # count is exact whatever the bytes are, then reads the exit file. A box that stops
        # answering (E2B ends every box after one hour) fails the run after 5 misses.
        off=0; misses=0; status=""
        while [ -z "$status" ]; do
          if "$fx_cli" cloud exec "$cloud_box" -- "printf %s \"\$(cat \"\$HOME/fxjob/rc\" 2>/dev/null)\"; echo; tail -c +$((off + 1)) \"\$HOME/fxjob/log\" 2>/dev/null | head -c 1048576 | base64 | tr -d '\\n'" >"$stage/poll" 2>>"$stage/exec.err"; then
            misses=0
            rc_line=$(sed -n 1p "$stage/poll")
            sed -n 2p "$stage/poll" | base64 -d >"$stage/chunk" 2>/dev/null || : >"$stage/chunk"
            got=$(wc -c <"$stage/chunk" | tr -d ' ')
            cat "$stage/chunk"
            off=$((off + got))
            case "$rc_line" in
              ''|*[!0-9]*) [ "$got" -gt 0 ] || sleep 15 ;;
              *) [ "$got" -gt 0 ] || status=$rc_line ;;
            esac
          else
            misses=$((misses + 1))
            if [ "$misses" -ge 5 ]; then
              echo "build-remote: cloud box $cloud_box stopped answering; treating as failed" >&2
              grep -v -e '^reconcile:' -e '^This API operation' -e 'plaintext file' "$stage/exec.err" | tail -5 >&2
              status=1
            else
              sleep 15
            fi
          fi
        done
      fi
    fi
    cloud_cleanup
    rm -rf "$stage"
    ;;
  salad)
    echo "build-remote: $host is not an execution target" >&2
    status=1
    ;;
  *)
    echo "build-remote: unknown transport '$transport' for $host" >&2
    status=1
    ;;
esac
release_claim
trap - EXIT INT TERM HUP
# A claim this run could not release is not something to swallow: it means the host
# is still booked by a run that is over. Report that instead of a clean exit.
if [ "$release_rc" != 0 ]; then
  [ "$release_rc" = 5 ] && exit 5
  exit 1
fi
exit "$status"
