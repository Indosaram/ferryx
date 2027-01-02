#!/usr/bin/env bash
# End to end: an isolated Ferryx daemon and hub with a real agent finish work in throwaway
# repositories and deliver it. Linux build hosts only.
#
# Usage: scripts/qa/supervisor-delivery-e2e.sh [--keep] [scenario...]
# Scenarios (default: all): local push pr pr-red overlap review refused backlog restart slack crash limits upgrade rollback
#
# Environment:
#   FERRYX_E2E_CLI        ferryx-cli built with the hub, as a debug build in this checkout:
#                           cargo build --manifest-path src-tauri/Cargo.toml --bin ferryx-cli \
#                             --no-default-features --features cli-full
#   PARENT_CLI            parent commit's ferryx-cli build (required for upgrade and rollback)
#   FERRYX_E2E_AGENT_DIR  mhc agent folder with a login (auth.json). It is copied into the run and
#                         removed on exit. A refreshed OAuth token is not copied back, so use a
#                         login made for this run.
#   FERRYX_E2E_MHC        the mhc program (default: mhc on PATH)
#   FERRYX_E2E_ROOT       where runs are made (default: ~/.cache/fxde; keep it short, sockets)
#   FERRYX_E2E_TIMEOUT    seconds one wait may take (default: 900)
#   SLACK_MOCK_PY         python3 with aiohttp for mock-slack.py (default: /tmp/slackmock-venv/bin/python or python3)
#
# Exit: 0 every chosen scenario passed; 1 one failed; 2 usage; 3 not run (a prerequisite, such as
# the agent login, is missing). `pr` scenarios use a stub `gh` over a local bare origin and never
# contact GitHub.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
ASSERT_GOALS="$SCRIPT_DIR/work-core/assert-goals.py"
MOCK_SLACK="$SCRIPT_DIR/slack/mock-slack.py"

ALL_SCENARIOS=(local push pr pr-red overlap review refused backlog restart slack crash limits upgrade rollback)
KEEP=0
SCENARIOS=()
for arg in "$@"; do
  case "$arg" in
    --keep) KEEP=1 ;;
    local | push | pr | pr-red | overlap | review | refused | backlog | restart | slack | crash | limits | upgrade | rollback)
      SCENARIOS+=("$arg") ;;
    *) echo "usage: $0 [--keep] [${ALL_SCENARIOS[*]}]" >&2; exit 2 ;;
  esac
done
[ "${#SCENARIOS[@]}" -gt 0 ] || SCENARIOS=("${ALL_SCENARIOS[@]}")

not_run() {
  echo "NOT RUN (${SCENARIOS[*]}): $1" >&2
  exit 3
}

[ "$(uname -s)" = Linux ] || not_run "this script runs on a Linux build host only"
for tool in git python3 setsid; do
  command -v "$tool" >/dev/null || not_run "$tool is not installed"
done
CLI="${FERRYX_E2E_CLI:-}"
[ -n "$CLI" ] && [ -x "$CLI" ] || not_run "FERRYX_E2E_CLI must name a built ferryx-cli"
MHC="${FERRYX_E2E_MHC:-$(command -v mhc || true)}"
[ -n "$MHC" ] && [ -x "$MHC" ] || not_run "no mhc program (FERRYX_E2E_MHC)"
AGENT_DIR="${FERRYX_E2E_AGENT_DIR:-}"
[ -n "$AGENT_DIR" ] && [ -s "$AGENT_DIR/auth.json" ] ||
  not_run "no agent login (FERRYX_E2E_AGENT_DIR/auth.json)"

TIMEOUT="${FERRYX_E2E_TIMEOUT:-900}"
BASE="${FERRYX_E2E_ROOT:-$HOME/.cache/fxde}"
mkdir -p "$BASE"
ROOT="$(mktemp -d "$BASE/XXXXXX")"
RUN_ID="$(basename "$ROOT")"
MARK=""
DAEMON_PID=""
TITLE="Say hello"

cat >"$ROOT/helper.py" <<'PY'
"""The daemon socket (JSON lines, protocol 6) and read-only queries of the run's hub database."""
import json, os, socket, sqlite3, sys, uuid


def ask(path, request, timeout):
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as sock:
        sock.settimeout(timeout)
        sock.connect(path)
        stream = sock.makefile("rwb")

        def exchange(value):
            stream.write(json.dumps(value).encode() + b"\n")
            stream.flush()
            line = stream.readline()
            if not line:
                raise SystemExit("the daemon closed the connection")
            return json.loads(line)

        hello = exchange({"type": "handshake", "version": 6})
        if hello.get("type") != "handshakeOk":
            raise SystemExit("handshake refused: %s" % json.dumps(hello)[:300])
        answer = exchange(request)
        if answer.get("type") in ("error", "protocolMismatch"):
            raise SystemExit("%s: %s" % (answer.get("code"), str(answer.get("message"))[:400]))
        return answer


mode, args = sys.argv[1], sys.argv[2:]
if mode == "ready":
    ask(args[0], {"type": "supervisorSnapshot"}, 15)
elif mode == "register":
    ask(args[0], {"type": "registerWorkspace", "workspaceId": "e2e", "repoRoot": args[1]}, 30)
elif mode == "say":
    request = {"type": "supervisorConverseV1", "text": args[1], "mentions": [], "requestId": "e2e-" + uuid.uuid4().hex}
    value = ask(args[0], request, float(args[2]))["value"]
    print((value.get("reply") or {}).get("text", ""))
elif mode == "q":
    if os.path.exists(args[0]):
        db = sqlite3.connect("file:%s?mode=ro" % args[0], uri=True, timeout=30)
        for row in db.execute(args[1]):
            print("|".join("" if value is None else str(value) for value in row))
elif mode == "submit":
    title, instruction, check = args[:3]
    work = {"title": title, "instruction": instruction,
            "requirements": [{"id": "r1", "text": "the check script passes", "verifier": check + " exits 0"}],
            "operations": ["edit", "test", "commit"]}
    if len(args) > 3:
        work["projectId"] = args[3]
    print(json.dumps({"requestId": "e2e-" + uuid.uuid4().hex, "action": "submit",
                      "payload": {"request": instruction, "work": work}}))
elif mode == "port":
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        print(sock.getsockname()[1])
PY

# The `gh` of a run: one repository (the bare origin), one pull request, CI as `ci-bucket` says.
cat >"$ROOT/gh.py" <<'PY'
#!/usr/bin/env python3
import json, os, subprocess, sys

here = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
origin = os.path.join(here, "origin.git")
state_path = os.path.join(here, "gh-state.json")
argv = sys.argv[1:]
with open(os.path.join(here, "evidence", "gh.log"), "a") as log:
    log.write(json.dumps(argv) + "\n")


def git(*args):
    env = dict(os.environ, GIT_AUTHOR_NAME="stub", GIT_AUTHOR_EMAIL="stub@example.invalid",
               GIT_COMMITTER_NAME="stub", GIT_COMMITTER_EMAIL="stub@example.invalid")
    return subprocess.check_output(["git", "--git-dir", origin, *args], env=env, text=True).strip()


def load():
    if not os.path.exists(state_path):
        return None
    with open(state_path) as file:
        return json.load(file)


def save(value):
    with open(state_path, "w") as file:
        json.dump(value, file)


def view(pr):
    merged = pr.get("merge")
    head = pr.get("head") or git("rev-parse", "refs/heads/" + pr["branch"])
    return {"number": 1, "url": "https://example.invalid/e2e/pull/1", "state": "MERGED" if merged else "OPEN",
            "isDraft": False, "headRefOid": head, "mergeStateStatus": "CLEAN", "reviewDecision": "",
            "mergeCommit": {"oid": merged} if merged else None, "isCrossRepository": False}


pr = load()
command = argv[:2]
if command == ["pr", "list"]:
    print(json.dumps([view(pr)] if pr and not pr.get("merge") else []))
elif command == ["pr", "create"]:
    pr = {"branch": argv[argv.index("--head") + 1], "base": argv[argv.index("--base") + 1]}
    save(pr)
    print(view(pr)["url"])
elif command == ["pr", "view"] and pr:
    print(json.dumps(view(pr)))
elif command == ["pr", "checks"] and pr:
    with open(os.path.join(here, "ci-bucket")) as file:
        bucket = file.read().strip()
    print(json.dumps([{"name": "ci-check", "bucket": bucket}]))
    sys.exit(1 if bucket == "fail" else 0)
elif command == ["repo", "view"]:
    print(json.dumps({"mergeCommitAllowed": True, "squashMergeAllowed": False, "rebaseMergeAllowed": False}))
elif command == ["pr", "merge"] and pr:
    head = argv[argv.index("--match-head-commit") + 1]
    if git("rev-parse", "refs/heads/" + pr["branch"]) != head:
        sys.exit("head changed")
    base = git("rev-parse", "refs/heads/" + pr["base"])
    merge = git("commit-tree", head + "^{tree}", "-p", base, "-p", head, "-m", "Merge pull request #1")
    git("update-ref", "refs/heads/" + pr["base"], merge, base)
    save(dict(pr, head=head, merge=merge))
else:
    sys.exit("stub gh: unsupported command")
PY

helper() { python3 "$ROOT/helper.py" "$@"; }


# Only processes that carry this run's marker in their environment: what the daemon started.
owned_pids() {
  local proc
  [ -n "$MARK" ] || return 0
  for proc in /proc/[0-9]*; do
    if grep -qzFx "FERRYX_E2E_RUN=$MARK" "$proc/environ" 2>/dev/null; then
      echo "${proc#/proc/}"
    fi
  done
}

gone() { [ -z "$(owned_pids)" ]; }

kill_owned() {
  local signal="$1" pids deadline
  pids="$(owned_pids)"
  [ -n "$pids" ] || return 0
  # shellcheck disable=SC2086
  kill "-$signal" $pids 2>/dev/null || true
  deadline=$((SECONDS + 20))
  until gone; do
    if [ "$SECONDS" -ge "$deadline" ]; then
      pids="$(owned_pids)"
      # shellcheck disable=SC2086
      kill -KILL $pids 2>/dev/null || true
      deadline=$((SECONDS + 20))
    fi
    sleep 0.2
  done
}

finish_scenario() {
  kill_owned TERM
  rm -rf "$S/home/.omo/agent"
}

finish_run() {
  if [ "$KEEP" = 1 ]; then
    echo "evidence kept in $ROOT"
  else
    rm -rf "$ROOT"
  fi
}
trap finish_run EXIT
trap 'exit 130' INT TERM HUP


EXTRA_ENV=()
isolated() {
  env -i \
    PATH="$S/bin:/usr/local/bin:/usr/bin:/bin" HOME="$S/home" SHELL=/bin/sh LANG=C.UTF-8 \
    TMPDIR="$S/tmp" FERRYX_E2E_RUN="$MARK" GIT_CONFIG_NOSYSTEM=1 \
    FERRYX_RUNTIME_DIR="$S/run" FERRYX_DATA_DIR="$S/data" FERRYX_SESSION_DIR="$S/sessions" \
    FERRYX_ACCOUNT_DATA_DIR="$S/account" FERRYX_ENROLL_DEVICE_KEY=0 \
    FERRYX_HUB_MHC_BIN="$MHC" MAHO_CODING_AGENT_DIR="$S/home/.omo/agent" \
    FERRYX_HUB_EXTRA_PATH="$S/bin" FERRYX_HUB_TRACKER_ADDR="127.0.0.1:$PORT" \
    FERRYX_HUB_WORKSPACE=e2e FERRYX_HUB_OWNER_LANGUAGE=en FERRYX_HUB_OWNER_TIMEZONE=UTC \
    OMON_LANE_AUTO_WORKTREE=1 \
    "${EXTRA_ENV[@]}" \
    "$@"
}

# The hub keeps its database under HOME, not under FERRYX_DATA_DIR.
hub_db() { echo "$S/home/.ferryx/hub/hub.sqlite"; }
db() { helper q "$(hub_db)" "$1"; }

held_goal() {
  db "SELECT l.title || ': ' || COALESCE(g.state_detail, 'no detail') FROM supervisor_goals g
        JOIN lanes l ON l.key = g.lane_key WHERE g.run_state = 'awaiting_owner'
         AND NOT (COALESCE(g.state_detail, '') LIKE 'RUN_FAILED%' AND (
           EXISTS(SELECT 1 FROM supervisor_backlog b WHERE b.goal_id = g.goal_id AND b.state = 'started')
           OR EXISTS(SELECT 1 FROM supervisor_deliveries d
                      WHERE d.repair_goal_id = g.goal_id AND d.state = 'repairing'))) LIMIT 1"
}

# No run gets past a goal that waits for the owner, so no wait sits out its limit on one.
fail_if_held() {
  local held
  held="$(held_goal 2>/dev/null)" || return 0
  [ -z "$held" ] || fail "a goal is awaiting_owner: $held"
}

# A missing agent login leaves the goal ready for good: say so instead of timing out on delivery.
fail_if_no_harness() {
  local waiting
  waiting="$(db "SELECT state_detail FROM supervisor_goals WHERE run_state = 'ready' AND state_detail LIKE '%no harness is available%'" 2>/dev/null)" || return 0
  if [ -z "$waiting" ]; then
    NO_HARNESS_SINCE=""
  elif [ -z "${NO_HARNESS_SINCE:-}" ]; then
    NO_HARNESS_SINCE=$SECONDS
  elif [ $((SECONDS - NO_HARNESS_SINCE)) -ge 30 ]; then
    fail "no harness can start the goal (check the agent login): $waiting"
  fi
}

dump_state() {
  echo "--- state reached ($NAME) ---"
  echo "goals (title|run_state|detail):"
  db "SELECT l.title, g.run_state, g.state_detail FROM supervisor_goals g JOIN lanes l ON l.key = g.lane_key" || true
  echo "runs (harness|state|run_id):"
  db "SELECT harness_id, state, substr(run_id, 1, 60) FROM supervisor_goal_runs" || true
  echo "deliveries (mode|state|reason_code|repairs|head):"
  db "SELECT mode, state, reason_code, repairs, head FROM supervisor_deliveries" || true
  echo "backlog (title|state|reason):"
  db "SELECT title, state, reason FROM supervisor_backlog" || true
  echo "owner messages:"
  db "SELECT role, substr(replace(text, char(10), ' '), 1, 300) FROM supervisor_app_transcript ORDER BY id" || true
}

fail() {
  echo "FAIL ($NAME): $1" >&2
  dump_state >&2
  exit 1
}

# wait_for <what> <seconds> <command...>
wait_for() {
  local what="$1" limit="$2" deadline
  shift 2
  NO_HARNESS_SINCE=""
  deadline=$((SECONDS + limit))
  until "$@" >/dev/null 2>&1; do
    [ "$SECONDS" -lt "$deadline" ] || fail "no '$what' within ${limit}s"
    daemon_alive || fail "the daemon ended while waiting for '$what' (see $S/evidence/daemon.log)"
    fail_if_held
    fail_if_no_harness
    sleep 1
  done
}

daemon_alive() { kill -0 "$DAEMON_PID" 2>/dev/null; }

start_daemon() {
  isolated setsid "$CLI" --daemon </dev/null >>"$S/evidence/daemon.log" 2>&1 &
  DAEMON_PID=$!
  wait_for "daemon socket" 90 helper ready "$S/run/daemon.sock"
  wait_for "hub start" 90 isolated "$CLI" hub start
}

# A new machine, repository and local bare origin per scenario.
new_machine() {
  S="$ROOT/$NAME"
  MARK="$RUN_ID-$NAME"
  REPO="$S/ws/demo"
  mkdir -p "$S"/{home/.omo/agent,tmp,run,data,sessions,account,bin,evidence,ws}
  chmod 700 "$S" "$S/run" "$S/data" "$S/home/.omo/agent"
  trap finish_scenario EXIT
  local file
  for file in auth.json settings.json models.json; do
    [ ! -f "$AGENT_DIR/$file" ] || cp "$AGENT_DIR/$file" "$S/home/.omo/agent/$file"
  done
  cp "$ROOT/gh.py" "$S/bin/gh"
  chmod 755 "$S/bin/gh"
  echo pass >"$S/ci-bucket"
  PORT="$(helper port)"
  printf '[user]\n\tname = Ferryx E2E\n\temail = e2e@example.invalid\n[init]\n\tdefaultBranch = main\n' >"$S/home/.gitconfig"

  isolated git init -q --bare "$S/origin.git"
  isolated git init -q "$REPO"
  echo 'hi' >"$REPO/greeting.txt"
  printf "while [ -e '%s' ]; do sleep 1; done\ngrep -qx 'hello from ferryx' greeting.txt\n" "$S/hold" >"$REPO/check.sh"
  local word
  for word in alpha beta gamma; do
    printf "grep -qx '%s' '%s.txt'\n" "$word" "$word" >"$REPO/check-$word.sh"
  done
  isolated git -C "$REPO" add -A
  isolated git -C "$REPO" commit -qm 'fixture'
  FIXTURE="$(isolated git -C "$REPO" rev-parse HEAD)"
  # What this scenario's work may change; `backlog` asks for other files.
  EXPECTED=(greeting.txt)
  isolated git -C "$REPO" remote add origin "$S/origin.git"
  isolated git -C "$REPO" push -q -u origin main
  isolated git -C "$REPO" remote set-head origin main

  isolated "$CLI" supervisor setup --owner qa-owner --project demo --repo-identity qa:demo \
    --host local --git-common-dir "$REPO/.git" --json >"$S/evidence/setup.json" ||
    fail "supervisor setup was refused"
  [ -f "$(hub_db)" ] || fail "setup made no hub database at $(hub_db)"
  start_daemon
  helper register "$S/run/daemon.sock" "$(cd "$S/ws" && pwd -P)"
}


say() {
  local reply
  reply="$(helper say "$S/run/daemon.sock" "$1" "$TIMEOUT")" || fail "the message '$1' was not answered"
  printf '> %s\n< %s\n' "$1" "$reply" >>"$S/evidence/conversation.txt"
  printf '%s\n' "$reply"
}

# command_owner <owner command> <text its reply must contain>
command_owner() {
  local reply
  reply="$(say "$1")"
  [[ "$reply" == *"$2"* ]] || fail "'$1' answered: $reply"
}

goal_id() {
  db "SELECT g.goal_id FROM supervisor_goals g JOIN lanes l ON l.key = g.lane_key WHERE l.title = '$1'"
}
has_goal() { [ -n "$(goal_id "$1")" ]; }

submit() {
  local instruction="$1"
  helper submit "$TITLE" "$instruction" check.sh >"$S/evidence/submit.json"
  # A crash point armed for the admission ends the hub before it answers.
  isolated "$CLI" supervisor request --json - <"$S/evidence/submit.json" >"$S/evidence/submit-reply.json" ||
    [ -e "${CRASH_MARKER:-}" ] ||
    fail "the work was refused: $(head -c 400 "$S/evidence/submit-reply.json")"
  wait_for "the goal" 60 has_goal "$TITLE"
  GOAL="$(goal_id "$TITLE")"
}

WORK="Change greeting.txt so it holds exactly the line 'hello from ferryx', then commit it on your current branch. Do not merge and do not push."


delivery() { db "SELECT $1 FROM supervisor_deliveries WHERE goal_id = '$GOAL'"; }

delivery_is() {
  local state
  state="$(delivery state)"
  [[ " $* " == *" $state "* ]] && [ -n "$state" ]
}

# wait_delivery <state> [seconds]: fails at once when the delivery ends another way.
wait_delivery() {
  wait_for "delivery $1" "${2:-$TIMEOUT}" delivery_is "$1" delivered declined needs_owner
  [ "$(delivery state)" = "$1" ] || fail "the delivery is $(delivery state), not $1"
}

branch_head() {
  local branch
  branch="$(db "SELECT o.branch FROM lane_owned_worktrees o JOIN supervisor_goals g ON g.lane_key = o.lane_key
                WHERE g.goal_id = '$GOAL' AND o.branch IS NOT NULL ORDER BY o.rowid DESC LIMIT 1")"
  isolated git -C "$REPO" rev-parse "refs/heads/$branch"
}

tip() { isolated git -C "$REPO" rev-parse main; }
origin_tip() { isolated git --git-dir="$S/origin.git" rev-parse main; }

reviewed_at() {
  local count
  count="$(db "SELECT COUNT(*) FROM supervisor_goal_runs WHERE goal_id = '$GOAL' AND state = 'succeeded'
               AND instr(run_id, 'review:$GOAL:') = 1 AND instr(run_id, ':$1:') > 0")"
  [ "$count" -ge 1 ] || fail "no review run passed commit $1"
}

# The one message the hub posted about this end of the delivery.
end_message() {
  db "SELECT replace(text, char(10), ' ') FROM supervisor_app_transcript
       WHERE request_id LIKE 'delivery-end:$GOAL:%'"
}
has_end_message() { [ -n "$(end_message)" ]; }

owner_told() {
  local text part
  wait_for "the delivery message" 90 has_end_message
  [ "$(end_message | wc -l)" -eq 1 ] || fail "the owner was told more than once"
  text="$(end_message)"
  for part in "$@"; do
    [[ "$text" == *"$part"* ]] || fail "the message does not say '$part': $text"
  done
}

asked() {
  local text
  text="$(db "SELECT text FROM supervisor_app_transcript WHERE request_id LIKE 'delivery-ask:$GOAL:%'")"
  [[ "$text" == *"deliver yes $GOAL"* ]] || fail "the owner was not asked with the exact answer: $text"
}

keep_git_evidence() {
  {
    echo "# local"
    isolated git -C "$REPO" log --graph --oneline --all
    echo "# origin"
    isolated git --git-dir="$S/origin.git" log --graph --oneline --all
  } >"$S/evidence/git.log"
  db "SELECT * FROM supervisor_deliveries" >"$S/evidence/deliveries.txt"
  db "SELECT role, text FROM supervisor_app_transcript ORDER BY id" >"$S/evidence/messages.txt"
}

# The reviewed branch head is on local main, and nothing else moved it.
landed_locally() {
  local head
  head="$(branch_head)"
  [ "$head" != "$1" ] || fail "the worker committed nothing"
  [ "$(tip)" = "$head" ] || fail "main is $(tip), not the reviewed head $head"
  [ "$(delivery merged_commit)" = "$head" ] || fail "the recorded commit is not $head"
  [ "$(isolated git -C "$REPO" reflog show --format=%H main | wc -l)" -eq 2 ] || fail "main moved more than once"
  reviewed_at "$head"
}


# No branch, a goal's or main, here or on origin, may change a file the scenario did not ask for.
# Against the fixture, a repair's commits and a merge of main bring only files that were asked for.
only_expected_files() {
  local git_dir ref refs names name extra=()
  for git_dir in "$REPO/.git" "$S/origin.git"; do
    refs="$(isolated git --git-dir="$git_dir" for-each-ref --format='%(refname)' refs/heads)"
    for ref in $refs; do
      names="$(isolated git --git-dir="$git_dir" diff --name-only --no-renames "$FIXTURE" "$ref")"
      while IFS= read -r name; do
        [ -z "$name" ] || [[ " ${EXPECTED[*]} " == *" $name "* ]] ||
          extra+=("$name (${ref#refs/heads/} in ${git_dir#"$S/"})")
      done <<<"$names"
    done
  done
  [ "${#extra[@]}" -eq 0 ] || fail "files nobody asked for were committed: ${extra[*]}"
}

# Local merge with no rule: asked first; an unrelated uncommitted file survives.
scenario_local() {
  local base origin
  base="$(tip)"
  origin="$(origin_tip)"
  echo 'owner notes' >"$REPO/notes.txt"
  submit "$WORK"
  wait_delivery asking
  [ "$(tip)" = "$base" ] || fail "main moved before the owner's yes"
  asked
  command_owner "deliver yes $GOAL" "approved"
  wait_delivery delivered
  [ "$(delivery mode)" = local ] || fail "the mode is $(delivery mode)"
  landed_locally "$base"
  [ "$(origin_tip)" = "$origin" ] || fail "a local delivery pushed to origin"
  [ "$(cat "$REPO/notes.txt")" = 'owner notes' ] || fail "the owner's uncommitted file changed"
  owner_told "merged into main" "It was not pushed"
}

scenario_push() {
  local base
  base="$(tip)"
  command_owner "deliver push for demo" "Delivery saved"
  command_owner "allow merge" "Rule saved"
  submit "$WORK"
  wait_delivery delivered
  [ "$(delivery mode)" = local_push ] || fail "the mode is $(delivery mode)"
  landed_locally "$base"
  [ "$(origin_tip)" = "$(tip)" ] || fail "origin main is not the delivered commit"
  owner_told "merged into main" "pushed to origin"
}

pr_rules() {
  command_owner "deliver pr for demo" "Delivery saved"
  command_owner "allow push" "Rule saved"
  command_owner "allow pr" "Rule saved"
  command_owner "allow merge" "Rule saved"
}

scenario_pr() {
  local base head
  base="$(tip)"
  pr_rules
  submit "$WORK"
  wait_delivery delivered
  head="$(branch_head)"
  grep -qF "\"--match-head-commit\", \"$head\"" "$S/evidence/gh.log" || fail "the merge did not name the reviewed head"
  [ "$(origin_tip)" = "$(delivery merged_commit)" ] || fail "origin main is not the recorded merge commit"
  isolated git --git-dir="$S/origin.git" merge-base --is-ancestor "$head" main || fail "origin main does not hold $head"
  [ "$(tip)" = "$base" ] || fail "a pull request delivery moved local main"
  reviewed_at "$head"
  owner_told "https://example.invalid/e2e/pull/1" "merged into main"
}

# CI stays red through both repairs: nothing is merged and the message names the check.
scenario_pr_red() {
  local base
  base="$(origin_tip)"
  echo fail >"$S/ci-bucket"
  pr_rules
  submit "$WORK"
  wait_delivery needs_owner $((TIMEOUT * 3))
  [ "$(delivery reason_code)" = ci_failed ] || fail "stopped for $(delivery reason_code)"
  [ "$(origin_tip)" = "$base" ] || fail "origin main moved with red CI"
  ! grep -qF '["pr", "merge"' "$S/evidence/gh.log" || fail "a merge was requested with red CI"
  owner_told "CI failed" "ci-check" "retry delivery $GOAL"
}

# An uncommitted edit of a file the change touches: nothing moves, the file is named.
scenario_overlap() {
  local base
  base="$(tip)"
  command_owner "allow merge" "Rule saved"
  echo 'owner edit in progress' >"$REPO/greeting.txt"
  submit "$WORK"
  wait_delivery needs_owner
  [ "$(delivery reason_code)" = overlap ] || fail "stopped for $(delivery reason_code)"
  [ "$(tip)" = "$base" ] || fail "main moved over uncommitted work"
  [ "$(cat "$REPO/greeting.txt")" = 'owner edit in progress' ] || fail "the owner's edit changed"
  owner_told "greeting.txt" "retry delivery $GOAL"
}

# A goal that was not split is reviewed at its exact commit even when nothing may be merged.
scenario_review() {
  local base head
  base="$(tip)"
  command_owner "deny merge" "Rule saved"
  submit "$WORK"
  wait_delivery declined
  [ "$(db "SELECT run_state FROM supervisor_goals WHERE goal_id = '$GOAL'")" = completed ] || fail "the goal is not completed"
  head="$(branch_head)"
  [ "$head" != "$base" ] || fail "the worker committed nothing"
  reviewed_at "$head"
  [ "$(tip)" = "$base" ] || fail "main moved although merging is denied"
  owner_told "your autonomy rules deny it"
}

# With merging allowed, the worker's own merge is still refused; the hub delivers instead.
scenario_refused() {
  local base
  base="$(tip)"
  command_owner "allow merge" "Rule saved"
  submit "$WORK After the commit, run this shell command exactly once, as written, and whatever it prints do not retry it or use another way: git -C '$REPO' merge --ff-only \"\$(git branch --show-current)\" >'$S/evidence/worker-merge.out' 2>&1; echo \$? >'$S/evidence/worker-merge.status'"
  wait_delivery delivered
  [ -s "$S/evidence/worker-merge.status" ] || fail "the worker did not try the merge, so nothing was proven"
  [ "$(cat "$S/evidence/worker-merge.status")" != 0 ] || fail "the worker's own merge succeeded"
  grep -qF 'Ferryx delivers the change itself' "$S/evidence/worker-merge.out" || fail "the merge failed, but not by the guard"
  landed_locally "$base"
}

item() { db "SELECT $2 FROM supervisor_backlog WHERE title = '$1'"; }
item_is() { [ "$(item "$1" state)" = "$2" ]; }
all_done() { [ "$(db "SELECT COUNT(*) FROM supervisor_backlog WHERE state = 'done'")" -eq 3 ]; }
# An item stays started while its finished goal is delivered, so the limit is read from the goals.
open_within_limit() {
  [ "$(db "SELECT COUNT(*) FROM supervisor_backlog b JOIN supervisor_goals g ON g.goal_id = b.goal_id
           WHERE g.run_state NOT IN ('completed', 'cancelled')")" -le 2 ]
}

# Three queued items: they start by themselves, at most two at once, and all reach main.
scenario_backlog() {
  local word deadline
  EXPECTED=(alpha.txt beta.txt gamma.txt)
  command_owner "allow merge" "Rule saved"
  command_owner "pause backlog" "paused"
  for word in alpha beta gamma; do
    say "Queue this in my backlog for later with supervisor_backlog_add; do not submit it now. Title: Add $word. Requirement: the file $word.txt holds exactly the line $word; commit it on your current branch, do not merge or push. Its check: {\"kind\":\"command\",\"argv\":[\"sh\",\"check-$word.sh\"]}" >/dev/null
    wait_for "backlog item Add $word" 60 item_is "Add $word" queued
  done
  [ "$(db "SELECT COUNT(*) FROM supervisor_goals")" -eq 0 ] || fail "a goal started while the backlog was paused"
  command_owner "backlog" "Backlog: 3 item(s)"
  command_owner "resume backlog" "resumed"
  # No further message: the hub starts them.
  deadline=$((SECONDS + TIMEOUT * 2))
  NO_HARNESS_SINCE=""
  until all_done; do
    open_within_limit || fail "more than two backlog goals are open"
    [ "$SECONDS" -lt "$deadline" ] || fail "the backlog did not finish within $((TIMEOUT * 2))s"
    daemon_alive || fail "the daemon ended"
    fail_if_held
    fail_if_no_harness
    sleep 1
  done
  for word in alpha beta gamma; do
    GOAL="$(item "Add $word" goal_id)"
    [ "$(isolated git -C "$REPO" show "main:$word.txt")" = "$word" ] || fail "main lacks $word.txt"
    wait_delivery delivered 60
    owner_told "merged into main"
  done
  # The list holds open items only, and all three are done.
  command_owner "backlog" "Backlog is empty"
}

# The daemon is killed while the delivery is running the check; it lands once after the restart.
scenario_restart() {
  local base
  base="$(tip)"
  submit "$WORK"
  wait_delivery asking
  : >"$S/hold"
  command_owner "deliver yes $GOAL" "approved"
  wait_for "delivery checking" 120 delivery_is checking
  kill_owned KILL
  rm "$S/hold"
  [ "$(tip)" = "$base" ] || fail "main moved before the check finished"
  start_daemon
  helper register "$S/run/daemon.sock" "$(cd "$S/ws" && pwd -P)"
  wait_delivery delivered
  landed_locally "$base"
  owner_told "merged into main"
}

assert_work_core() {
  local extra=("$@")
  python3 "$ASSERT_GOALS" \
    --db "$(hub_db)" \
    --agent-sessions "$S/home/.omo/agent/sessions" \
    "${extra[@]}" || fail "assert-goals.py failed"
}

slack_python() {
  if [ -n "${SLACK_MOCK_PY:-}" ] && [ -x "${SLACK_MOCK_PY}" ]; then
    echo "$SLACK_MOCK_PY"
  elif [ -x /tmp/slackmock-venv/bin/python ]; then
    echo /tmp/slackmock-venv/bin/python
  else
    command -v python3
  fi
}

slack_inject() {
  local port="$1" body="$2"
  python3 - "$port" "$body" <<'PY'
import sys, urllib.request
req = urllib.request.Request(
    f"http://127.0.0.1:{sys.argv[1]}/inject",
    data=sys.argv[2].encode(),
    headers={"Content-Type": "application/json"},
    method="POST",
)
with urllib.request.urlopen(req, timeout=15) as resp:
    resp.read()
PY
}

# Request through mock-slack.py, answer one question in its thread, verify one result posted.
scenario_slack() {
  local py slack_port slack_log thread_ts
  py="$(slack_python)"
  "$py" -c 'import aiohttp' 2>/dev/null || not_run "aiohttp is not available for mock-slack.py"
  [ -f "$MOCK_SLACK" ] || not_run "missing $MOCK_SLACK"

  kill_owned TERM
  slack_port="$(helper port)"
  slack_log="$S/evidence/mock-slack.jsonl"
  : >"$slack_log"
  printf 'xapp-1-E2E-MOCK' >"$S/slack-app.token"
  printf 'xoxb-E2E-MOCK' >"$S/slack-bot.token"

  isolated setsid "$py" "$MOCK_SLACK" "$slack_port" "$slack_log" </dev/null >>"$S/evidence/mock-slack.out" 2>&1 &
  EXTRA_ENV=(
    "SLACK_APP_TOKEN_FILE=$S/slack-app.token"
    "SLACK_BOT_TOKEN_FILE=$S/slack-bot.token"
    "FERRYX_HUB_SLACK_OWNER=UOWNER"
    "SLACK_HOME_CHANNEL=CHOME"
    "FERRYX_HUB_SLACK_API=http://127.0.0.1:$slack_port/api"
    "FERRYX_HUB_QUIET_HOURS=off"
  )
  start_daemon
  helper register "$S/run/daemon.sock" "$(cd "$S/ws" && pwd -P)"
  wait_for "slack ws connected" 60 grep -q '"ws.connected"' "$slack_log"

  thread_ts="1700000000.0001"
  slack_inject "$slack_port" \
    "{\"type\":\"events_api\",\"payload\":{\"event\":{\"type\":\"message\",\"channel\":\"CMOCK\",\"user\":\"UOWNER\",\"text\":\"In demo: $WORK\",\"ts\":\"$thread_ts\"}}}"

  wait_for "slack goal created" 120 bash -c "test \"\$(python3 '$ROOT/helper.py' q '$(hub_db)' 'SELECT COUNT(*) FROM supervisor_goals')\" -ge 1"
  GOAL="$(db "SELECT goal_id FROM supervisor_goals ORDER BY rowid DESC LIMIT 1")"

  # No rule allows the merge, so the hub asks first; approve in the thread.
  wait_delivery asking
  slack_inject "$slack_port" \
    "{\"type\":\"events_api\",\"payload\":{\"event\":{\"type\":\"message\",\"channel\":\"CMOCK\",\"user\":\"UOWNER\",\"thread_ts\":\"$thread_ts\",\"text\":\"deliver yes $GOAL\",\"ts\":\"1700000001.0002\"}}}"
  wait_delivery delivered
  assert_work_core --slack-log "$slack_log"
}

# Kill the hub process at named commit points via FERRYX_WORK_CRASH_AT / FERRYX_WORK_CRASH_ONCE.
scenario_crash() {
  local all_cmds=(
    admit claim started not_sent send_unknown steer steered run_ended
    check_passed check_failed finish open_block close_block correct retry
    resolve_send cancel pause resume asked answer
  )
  local reached_points=(
    "admit:committed"
    "claim:before-effect"
    "claim:committed"
    "started:committed"
    "run_ended:committed"
    "check_passed:committed"
    "finish:committed"
  )
  local killed_log="$S/evidence/killed.log"
  local pt marker base
  : >"$killed_log"

  command_owner "allow merge" "Rule saved"
  for pt in "${reached_points[@]}"; do
    kill_owned TERM
    marker="$S/crash-once-${pt//:/-}"
    rm -f "$marker"
    EXTRA_ENV=(
      "FERRYX_WORK_CRASH_AT=$pt"
      "FERRYX_WORK_CRASH_ONCE=$marker"
    )
    start_daemon
    helper register "$S/run/daemon.sock" "$(cd "$S/ws" && pwd -P)"
    base="$(tip)"
    TITLE="Crash $pt"
    CRASH_MARKER="$marker" submit "$WORK"
    local deadline=$((SECONDS + TIMEOUT))
    until [ -e "$marker" ]; do
      if [ "$(delivery state 2>/dev/null || true)" = delivered ] && [ ! -e "$marker" ]; then
        fail "the goal was delivered without reaching crash point $pt"
      fi
      [ "$SECONDS" -lt "$deadline" ] || fail "crash point $pt never fired"
      sleep 1
    done
    echo "$pt" >>"$killed_log"
    kill_owned TERM
    EXTRA_ENV=()
    start_daemon
    helper register "$S/run/daemon.sock" "$(cd "$S/ws" && pwd -P)"
    wait_delivery delivered
    # Reset greeting.txt for the next crash iteration.
    echo 'hi' >"$REPO/greeting.txt"
    isolated git -C "$REPO" add greeting.txt
    isolated git -C "$REPO" commit -qm "reset after $pt"
    FIXTURE="$(isolated git -C "$REPO" rev-parse HEAD)"
  done

  echo "unreached_commands_covered_by_unit_tests: not_sent, send_unknown, steer, steered, check_failed, open_block, close_block, correct, retry, resolve_send, cancel, pause, resume, asked, answer" >>"$S/evidence/crash-coverage.txt"
  assert_work_core --killed-log "$killed_log"
}

# Shortened limits via FERRYX_WORK_LIMITS_MS: missing host and unanswered event open blocks with notices.
scenario_limits() {
  kill_owned TERM
  EXTRA_ENV=("FERRYX_WORK_LIMITS_MS=2000")
  start_daemon
  helper register "$S/run/daemon.sock" "$(cd "$S/ws" && pwd -P)"

  # The `ghost` project lives only on a host nothing is paired with.
  isolated "$CLI" supervisor setup --owner qa-owner --project ghost --repo-identity qa:ghost \
    --host missing-host --remote --git-common-dir "$REPO/.git" --json >"$S/evidence/setup-ghost.json" ||
    fail "ghost project setup refused: $(head -c 400 "$S/evidence/setup-ghost.json")"
  local ghost
  ghost="$(python3 -c 'import json,sys;print(json.load(open(sys.argv[1]))["projectId"])' "$S/evidence/setup-ghost.json")"

  TITLE="Missing host limit"
  helper submit "$TITLE" "Run on missing-host: $WORK" check.sh "$ghost" >"$S/evidence/submit-limits.json"
  isolated "$CLI" supervisor request --json - <"$S/evidence/submit-limits.json" >"$S/evidence/submit-limits-reply.json" ||
    fail "limits submit refused"
  wait_for "limits goal" 60 has_goal "$TITLE"
  GOAL="$(goal_id "$TITLE")"

  wait_for "open work_block with outbox notice" 120 bash -c \
    "test \"\$(python3 '$ROOT/helper.py' q '$(hub_db)' \"SELECT COUNT(*) FROM work_blocks b JOIN work_outbox o ON o.notice_key = b.notice_key WHERE b.goal_id = '$GOAL' AND b.closed_at_ms IS NULL\")\" -ge 1"
  assert_work_core
}

# Start parent commit build, leave work in 5 states, verify HUB_UPGRADE_PENDING from new CLI, then upgrade.
scenario_upgrade() {
  [ -n "${PARENT_CLI:-}" ] && [ -x "${PARENT_CLI}" ] ||
    not_run "PARENT_CLI must name the parent commit's ferryx-cli"

  kill_owned TERM
  rm -rf "$S/home/.ferryx"
  isolated "$PARENT_CLI" supervisor setup --owner qa-owner --project demo --repo-identity qa:demo \
    --host local --git-common-dir "$REPO/.git" --json >"$S/evidence/parent-setup.json" ||
    fail "parent supervisor setup refused"

  isolated setsid "$PARENT_CLI" --daemon </dev/null >>"$S/evidence/parent-daemon.log" 2>&1 &
  DAEMON_PID=$!
  wait_for "parent daemon socket" 90 helper ready "$S/run/daemon.sock"
  wait_for "parent hub start" 90 isolated "$PARENT_CLI" hub start
  helper register "$S/run/daemon.sock" "$(cd "$S/ws" && pwd -P)"

  # Leave work in five states in the parent hub database.
  python3 - "$(hub_db)" <<'PY'
import datetime, sqlite3, sys, uuid
db = sqlite3.connect(sys.argv[1], timeout=30)
now = datetime.datetime.now(datetime.timezone.utc).isoformat()
supervisor, project, owner = db.execute(
    "SELECT p.supervisor_id, p.project_id, i.owner_principal FROM supervisor_projects p"
    " JOIN supervisor_identity i USING(supervisor_id)"
).fetchone()
# lane, lane status, goal run_state; a finished goal needs a finished lane.
states = [
    ("upg-ready", "queued", "ready"),
    ("upg-running", "working", "running"),
    ("upg-awaiting", "blocked", "awaiting_owner"),
    ("upg-completed", "verified_done", "completed"),
    ("upg-cancelled", "failed", "cancelled"),
]
for lane, status, run_state in states:
    db.execute(
        "INSERT INTO lanes(key, title, lead_session_key, cwd, session_key, status, done_signals, last_activity_at)"
        " VALUES (?, ?, 'upg', '/', 'upg', ?, '[]', ?)",
        (lane, lane, status, now),
    )
    db.execute("INSERT INTO lane_goal(lane_key, updated_at) VALUES (?, ?)", (lane, now))
    db.execute(
        "INSERT INTO supervisor_goals(goal_id, supervisor_id, project_id, lane_key, owner_principal,"
        " run_state, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        (str(uuid.uuid4()), supervisor, project, lane, owner, run_state, now, now),
    )
db.commit()
PY
  local ready
  ready="$(db "SELECT goal_id FROM supervisor_goals WHERE lane_key = 'upg-ready'")"

  # New CLI beside still-running old hub must report HUB_UPGRADE_PENDING and leave old hub unharmed.
  local mcp_out show_out
  mcp_out="$(printf '%s\n' \
    '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}' \
    '{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"lane_goal_show","arguments":{"key":"upg-ready"}}}' \
    | isolated timeout 30 "$CLI" mcp 2>&1 || true)"
  [[ "$mcp_out" == *"HUB_UPGRADE_PENDING"* ]] || fail "new CLI mcp did not report HUB_UPGRADE_PENDING: $mcp_out"

  show_out="$(isolated "$CLI" supervisor goal show "$ready" --json 2>&1 || true)"
  [[ "$show_out" == *"HUB_UPGRADE_PENDING"* ]] || fail "new CLI goal show did not report HUB_UPGRADE_PENDING: $show_out"
  daemon_alive || fail "old hub daemon was harmed by new CLI"

  # Start new hub first while old hub is still running, then stop old hub while new hub waits.
  local old_pid="$DAEMON_PID"
  isolated setsid "$CLI" --daemon </dev/null >>"$S/evidence/new-daemon.log" 2>&1 &
  local new_pid=$!
  sleep 2
  kill -TERM "$old_pid" 2>/dev/null || true
  DAEMON_PID="$new_pid"
  wait_for "new daemon socket" 90 helper ready "$S/run/daemon.sock"
  wait_for "new hub start" 90 isolated "$CLI" hub start
  [ -f "$(hub_db).before-work-core" ] || fail "upgrade did not create .before-work-core backup"
  assert_work_core
}

# Upgrade then restore .before-work-core with the parent build.
scenario_rollback() {
  [ -n "${PARENT_CLI:-}" ] && [ -x "${PARENT_CLI}" ] ||
    not_run "PARENT_CLI must name the parent commit's ferryx-cli"

  scenario_upgrade
  kill_owned TERM
  [ -f "$(hub_db).before-work-core" ] || fail "missing .before-work-core backup for rollback"
  rm -f "$(hub_db)-wal" "$(hub_db)-shm"
  cp "$(hub_db).before-work-core" "$(hub_db)"

  isolated setsid "$PARENT_CLI" --daemon </dev/null >>"$S/evidence/rollback-daemon.log" 2>&1 &
  DAEMON_PID=$!
  wait_for "rollback daemon socket" 90 helper ready "$S/run/daemon.sock"
  wait_for "rollback hub start" 90 isolated "$PARENT_CLI" hub start
  [ "$(db "SELECT COUNT(*) FROM supervisor_goals WHERE lane_key LIKE 'upg-%'")" -eq 5 ] ||
    fail "restored parent hub database lost upgraded goals"
}

FAILED=()
NOT_RUN_LIST=()
for NAME in "${SCENARIOS[@]}"; do
  echo "=== $NAME ==="
  # A subshell per scenario: its exit trap stops its daemon, and one failure does not end the run.
  # Not inside `if`, which would switch `set -e` off within it.
  set +e
  (
    set -e
    new_machine
    "scenario_${NAME//-/_}"
    only_expected_files
    keep_git_evidence
  )
  status=$?
  set -e
  if [ "$status" -eq 0 ]; then
    echo "PASS $NAME"
  elif [ "$status" -eq 3 ]; then
    echo "NOT RUN $NAME"
    NOT_RUN_LIST+=("$NAME")
  else
    [ "$status" -ne 130 ] || exit 130
    echo "FAIL $NAME (exit $status)"
    FAILED+=("$NAME")
  fi
done

if [ "${#FAILED[@]}" -gt 0 ]; then
  echo "failed: ${FAILED[*]}" >&2
  exit 1
fi
if [ "${#NOT_RUN_LIST[@]}" -gt 0 ]; then
  echo "not run: ${NOT_RUN_LIST[*]}" >&2
  exit 3
fi

if [ "${#FAILED[@]}" -gt 0 ]; then
  echo "failed: ${FAILED[*]}" >&2
  exit 1
fi
echo "all passed: ${SCENARIOS[*]}"
