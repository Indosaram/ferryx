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
#   FERRYX_E2E_AGENT_DIR  mhc agent folder with a login (auth.json, or an api key in models.json).
#                         It is copied into the run and removed on exit. A refreshed OAuth token is
#                         not copied back, so use a login made for this run.
#   FERRYX_E2E_RELEASE_CLI  release-profile ferryx-cli; checked not to hold the debug setting names
#   FERRYX_E2E_MHC        the mhc program (default: mhc on PATH)
#   FERRYX_E2E_ROOT       where runs are made (default: /var/tmp/fxde-<uid>; keep it short, sockets, and out of
#                         the home folder: mhc takes ~/.omo/settings.json for project settings there)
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
# Linked into each run's PATH, where the worker agents are looked up.
MHC="$(readlink -f "$MHC")"
AGENT_DIR="${FERRYX_E2E_AGENT_DIR:-}"
[ -n "$AGENT_DIR" ] && { [ -s "$AGENT_DIR/auth.json" ] ||
  grep -qs '"apiKey"' "$AGENT_DIR/models.json"; } ||
  not_run "no agent login (FERRYX_E2E_AGENT_DIR/auth.json or an apiKey in models.json)"

# models.json may name the environment variable that holds the key; the isolated runs need it.
AGENT_ENV=()
if [ -f "$AGENT_DIR/models.json" ]; then
  while IFS= read -r name; do
    [[ "$name" =~ ^[A-Za-z_][A-Za-z0-9_]*$ ]] && [ -n "${!name:-}" ] && AGENT_ENV+=("$name=${!name}")
  done < <(grep -o '"apiKey"[[:space:]]*:[[:space:]]*"[^"]*"' "$AGENT_DIR/models.json" |
    sed 's/.*"\([^"]*\)"$/\1/; s/^\$//')
fi

TIMEOUT="${FERRYX_E2E_TIMEOUT:-900}"
BASE="${FERRYX_E2E_ROOT:-/var/tmp/fxde-$(id -u)}"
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
    link = "https://example.invalid/e2e/actions/runs/1/job/1"
    if "--json" in argv:
        print(json.dumps([{"name": "ci-check", "bucket": bucket, "link": link}]))
    else:
        print("\t".join(["ci-check", bucket, "1s", link]))
    sys.exit(1 if bucket == "fail" else 0)
elif command == ["run", "view"] and pr:
    # Each repair leaves the next file to ask for, so a red check stays red and can be worked on.
    names = git("ls-tree", "--name-only", "refs/heads/" + pr["branch"]).split()
    wanted = 1 + sum(name.startswith("ci-note-") for name in names)
    print(f"ci-check\tFAIL: the repository root has no file ci-note-{wanted}.txt (any text will do)")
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
  # The workers' conversations tell why one failed; the rest of the folder holds the login.
  [ ! -d "$S/home/.omo/agent/sessions" ] ||
    mv "$S/home/.omo/agent/sessions" "$S/evidence/transcripts"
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
    "${AGENT_ENV[@]}" \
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

NO_HARNESS_EXIT=4
# A missing agent login leaves the goal ready for good: say so instead of timing out on delivery.
fail_if_no_harness() {
  local waiting
  waiting="$(db "SELECT state_detail FROM supervisor_goals WHERE run_state = 'ready' AND state_detail LIKE '%no harness is available%'" 2>/dev/null)" || return 0
  if [ -z "$waiting" ]; then
    NO_HARNESS_SINCE=""
  elif [ -z "${NO_HARNESS_SINCE:-}" ]; then
    NO_HARNESS_SINCE=$SECONDS
  elif [ $((SECONDS - NO_HARNESS_SINCE)) -ge 30 ]; then
    # The setup is broken, so no later scenario is run either.
    fail "no harness can start the goal (check the agent login): $waiting" "$NO_HARNESS_EXIT"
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
  exit "${2:-1}"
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
    [ -n "${HELD_EXPECTED:-}" ] || fail_if_held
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
  # The daemon puts its state reporter only into an extensions folder that is already there.
  mkdir -p "$S"/{home/.omo/agent/extensions,tmp,run,data,sessions,account,bin,evidence,ws}
  chmod 700 "$S" "$S/run" "$S/data" "$S/home/.omo/agent"
  trap finish_scenario EXIT
  local file
  for file in auth.json settings.json models.json; do
    [ ! -f "$AGENT_DIR/$file" ] || cp "$AGENT_DIR/$file" "$S/home/.omo/agent/$file"
  done
  # A worker's own memory upkeep deletes git branches, which the command guard asks the owner about.
  printf '{"memory":{"enabled":false}}\n' >"$S/home/.omo/omo.json"
  ln -s "$MHC" "$S/bin/mhc"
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
  # What the red check asks each of the two repairs for.
  EXPECTED+=(ci-note-1.txt ci-note-2.txt)
  pr_rules
  submit "$WORK If a CI check fails because it wants a file ci-note-N.txt, add exactly that file: those files are part of this task."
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
  python3 "$ASSERT_GOALS" \
    --db "$(hub_db)" \
    --agent-sessions "$S/home/.omo/agent/sessions" \
    --turn-root "$S" \
    --settle 120 \
    "$@" || fail "assert-goals.py failed"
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

# slack_say <mock port> <ts> <thread ts or empty> <text>: one message of the owner. A new thread
# starts with a mention of the bot, as in any channel.
slack_say() {
  python3 - "$@" <<'PY'
import json, sys, urllib.request
port, ts, thread, text = sys.argv[1:]
event = {"type": "message", "channel": "CMOCK", "user": "UOWNER", "text": text, "ts": ts}
if thread:
    event["thread_ts"] = thread
else:
    event.update(type="app_mention", text=f"<@UBOT> {text}")
req = urllib.request.Request(
    f"http://127.0.0.1:{port}/inject",
    data=json.dumps({"type": "events_api", "payload": {
        "team_id": "TMOCK", "authorizations": [{"user_id": "UBOT"}], "event": event}}).encode(),
    headers={"Content-Type": "application/json"},
    method="POST",
)
with urllib.request.urlopen(req, timeout=15) as resp:
    resp.read()
PY
}

# slack_posts <mock log> <thread ts> <regex>: per post in that thread that matches, its first group
# (or the whole match).
slack_posts() {
  python3 - "$@" <<'PY'
import json, re, sys
path, thread, pattern = sys.argv[1:]
with open(path) as log:
    for line in log:
        entry = json.loads(line)
        body = entry.get("body") or {}
        if entry.get("kind") != "chat.postMessage" or body.get("thread_ts") != thread:
            continue
        found = re.search(pattern, body.get("text") or "")
        if found:
            print(found.group(found.lastindex or 0))
PY
}

has_slack_post() { [ -n "$(slack_posts "$@")" ]; }
no_open_question() {
  [ "$(db "SELECT COUNT(*) FROM work_blocks WHERE goal_id = '$GOAL' AND kind = 'worker_question'
            AND closed_at_ms IS NULL")" = 0 ]
}
has_any_goal() { [ -n "$(db "SELECT goal_id FROM supervisor_goals")" ]; }
delivery_reported() {
  [ -n "$(delivery reported)" ] &&
    [ "$(db "SELECT COUNT(*) FROM chat_outbox WHERE delivered_at IS NULL AND cancelled_at IS NULL")" = 0 ]
}

# The goal comes through mock-slack.py; one worker question and the merge approval are answered in
# its thread, and exactly one result is posted there.
scenario_slack() {
  local py slack_port slack_log thread_ts code results
  py="$(slack_python)"
  "$py" -c 'import aiohttp' 2>/dev/null || not_run "aiohttp is not available for mock-slack.py"
  [ -f "$MOCK_SLACK" ] || not_run "missing $MOCK_SLACK"
  grep -q "slack turn path is armed" "$CLI" || not_run "$CLI was built without the hub-slack feature"

  # Deleting is asked about, so the worker's rm becomes a question of the live run.
  command_owner "ask delete for demo" "Rule saved"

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
  HELD_EXPECTED=1
  slack_say "$slack_port" "$thread_ts" "" \
    "In demo: $WORK Before the commit, create an empty file named scratch.tmp, then run the shell command 'rm scratch.tmp' exactly once and wait for it to finish. That is a working step that leaves no trace, not a requirement: the only requirement is the commit."

  wait_for "slack goal created" 120 has_any_goal
  GOAL="$(db "SELECT goal_id FROM supervisor_goals ORDER BY rowid DESC LIMIT 1")"

  wait_for "the worker's question in the thread" "$TIMEOUT" \
    has_slack_post "$slack_log" "$thread_ts" "answer ([0-9a-f]{6}) "
  code="$(slack_posts "$slack_log" "$thread_ts" "answer ([0-9a-f]{6}) " | head -n 1)"
  slack_say "$slack_port" "1700000001.0002" "$thread_ts" "answer $code 1"
  wait_for "the question to close" 120 no_open_question
  HELD_EXPECTED=""

  # No rule allows the merge, so the hub asks first; approve in the thread.
  wait_delivery asking
  slack_say "$slack_port" "1700000002.0003" "$thread_ts" "deliver yes $GOAL"
  wait_delivery delivered
  wait_for "the result to be posted" 120 delivery_reported
  results="$(slack_posts "$slack_log" "$thread_ts" "merged into main" | wc -l)"
  [ "$results" -eq 1 ] || fail "$results results were posted in thread $thread_ts, not exactly one"
  WORK_CORE_ARGS=(--slack-log "$slack_log")
}

# The existing unit test that covers a command the crash scenario does not reach.
covering_test() {
  case "$1" in
    observed_ended) echo a_vanished_pane_asks_the_owner_before_its_work_is_checked ;;
    not_sent) echo a_refused_send_backs_off_and_claim_respects_it ;;
    send_unknown) echo d7_proven_unsent_work_cannot_be_resolved_as_delivered ;;
    steer) echo steer_supersedes_the_started_dispatch_then_claims_the_correction_on_the_same_run ;;
    steered) echo v3_the_next_instruction_carries_everything_the_run_was_given ;;
    steer_unknown) echo an_interrupted_run_closes_the_open_steer_question ;;
    cancel) echo cancel_closes_dispatches_and_waits_and_tells_the_parent_only_when_it_stays ;;
    steer_refused) echo d2_refused_steer_queues_the_stopped_instruction_with_the_correction ;;
    asked | overdue) echo the_tables_hold_what_the_model_says_after_every_command ;;
    check_failed) echo a_failed_check_queues_one_dispatch_with_the_correction ;;
    open_block) echo run_failed_opens_only_in_queued_and_a_pause_is_not_closed_directly ;;
    close_block | dependency_ended) echo d9_child_block_is_released_only_by_the_dependency ;;
    clock_retry) echo clock_retry_counts_across_reopens_and_refuses_early_or_a_fourth ;;
    release_part_hold) echo s7_a_part_releases_the_plan_hold_and_nothing_else ;;
    pause) echo pause_in_sending_revokes_the_claim ;;
    resume) echo m4_each_command_closes_only_the_blocks_its_contract_row_names ;;
    correct) echo a_correction_while_running_queues_it_with_its_text ;;
    retry) echo v4_a_retry_in_checking_runs_the_work_again ;;
    approve) echo approving_a_plan_releases_the_same_hold_on_its_open_parts ;;
    answer) echo an_answer_needs_a_live_question_from_that_request ;;
    resolve_send) echo resend_carries_the_undelivered_instruction_and_the_queued_correction ;;
  esac
}

goal_state() {
  db "SELECT 'phase=' || g.phase || ' run_state=' || g.run_state
          || ' blocks=' || ifnull((SELECT group_concat(kind) FROM work_blocks b
                WHERE b.goal_id = g.goal_id AND b.closed_at_ms IS NULL), '-')
          || ' dispatches=' || ifnull((SELECT group_concat(request_id || ':' || state)
                FROM supervisor_dispatches d WHERE d.goal_id = g.goal_id), '-')
        FROM supervisor_goals g WHERE g.goal_id = '$GOAL'"
}

# Kill the hub process at named commit points via FERRYX_WORK_CRASH_AT / FERRYX_WORK_CRASH_ONCE.
scenario_crash() {
  local reached_points=(
    "admit:committed"
    "claim:before-effect"
    "claim:committed"
    "started:committed"
    "run_ended:committed"
    "check_passed:committed"
    "finish:committed"
  )
  local repo_root="$SCRIPT_DIR/../.."
  local killed_log="$S/evidence/killed.log" coverage="$S/evidence/crash-coverage.txt"
  local pt marker command commands test state deadline
  : >"$killed_log"
  : >"$coverage"

  # Every name of ferryx_hub_work::Command, read from the source so a new command cannot be missed.
  commands="$(sed -n 's/^ *Self::[A-Za-z]*.*=> "\([a-z_]*\)",$/\1/p' \
    "$repo_root/crates/ferryx-hub-work/src/crash_point.rs" | grep -vx -e committed -e before-effect)"
  [ -n "$commands" ] || fail "no command names found in crash_point.rs"
  for command in $commands; do
    [[ " ${reached_points[*]} " != *" $command:"* ]] || continue
    test="$(covering_test "$command")"
    [ -n "$test" ] || fail "command $command is not reached and no unit test is listed for it"
    git -C "$repo_root" grep -qF "fn $test(" -- crates/ferryx-hub-work/tests ||
      fail "the test $test listed for $command does not exist"
    echo "unreached $command covered by $test" >>"$coverage"
  done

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
    TITLE="Crash $pt"
    CRASH_MARKER="$marker" submit "$WORK"
    deadline=$((SECONDS + TIMEOUT))
    until [ -e "$marker" ]; do
      [ "$(delivery state)" != delivered ] || [ -e "$marker" ] ||
        fail "the goal was delivered without reaching crash point $pt"
      [ "$SECONDS" -lt "$deadline" ] || fail "crash point $pt never fired"
      sleep 1
    done
    kill_owned TERM
    state="$(goal_state)"
    [ -n "$state" ] || fail "no goal state after the kill at $pt"
    echo "$pt $state" >>"$killed_log"
    EXTRA_ENV=()
    start_daemon
    helper register "$S/run/daemon.sock" "$(cd "$S/ws" && pwd -P)"
    wait_delivery delivered
    # Reset greeting.txt for the next crash iteration.
    echo 'hi' >"$REPO/greeting.txt"
    isolated git -C "$REPO" add greeting.txt
    isolated git -C "$REPO" commit -qm "reset after $pt"
  done

  cat "$coverage"
  WORK_CORE_ARGS=(--killed-log "$killed_log")
}

late_notices() {
  db "SELECT COUNT(*) FROM work_blocks b JOIN work_outbox o ON o.goal_id = b.goal_id
       AND o.notice_key LIKE '%:' || b.block_id || ':late'
       WHERE b.goal_id = '$GOAL' AND b.kind = '$1'"
}
has_late_notice() { [ "$(late_notices "$1")" -ge 1 ]; }
has_block() {
  [ -n "$(db "SELECT 1 FROM work_blocks WHERE goal_id = '$GOAL' AND kind = '$1'
               AND closed_at_ms IS NULL")" ]
}

# Shortened limits via FERRYX_WORK_LIMITS_MS: a missing host and an event nobody sends each pass
# their limit and give one late notice.
scenario_limits() {
  kill_owned TERM
  EXTRA_ENV=("FERRYX_WORK_LIMITS_MS=2000")
  start_daemon
  helper register "$S/run/daemon.sock" "$(cd "$S/ws" && pwd -P)"

  # The `ghost` project lives only on a host nothing is paired with.
  isolated "$CLI" supervisor setup --owner qa-owner --project ghost --repo-identity qa:ghost \
    --host missing-host --remote --git-common-dir "$REPO/.git" --json >"$S/evidence/setup-ghost.json" ||
    fail "ghost project setup refused: $(head -c 400 "$S/evidence/setup-ghost.json")"
  local ghost revision kind
  ghost="$(python3 -c 'import json,sys;print(json.load(open(sys.argv[1]))["projectId"])' "$S/evidence/setup-ghost.json")"

  TITLE="Missing host limit"
  helper submit "$TITLE" "Run on missing-host: $WORK" check.sh "$ghost" >"$S/evidence/submit-limits.json"
  isolated "$CLI" supervisor request --json - <"$S/evidence/submit-limits.json" >"$S/evidence/submit-limits-reply.json" ||
    fail "limits submit refused"
  wait_for "limits goal" 60 has_goal "$TITLE"
  GOAL="$(goal_id "$TITLE")"
  wait_for "the host_unreachable block" 120 has_block host_unreachable

  revision="$(db "SELECT revision FROM supervisor_goals WHERE goal_id = '$GOAL'")"
  printf '{"requestId":"e2e-depend-%s","action":"depend","goalId":"%s","expectedRevision":%s,"payload":{"eventKey":"e2e-never-sent"}}' \
    "$RUN_ID" "$GOAL" "$revision" >"$S/evidence/depend.json"
  isolated "$CLI" supervisor request --json - <"$S/evidence/depend.json" >"$S/evidence/depend-reply.json" ||
    fail "the event dependency was refused: $(head -c 400 "$S/evidence/depend-reply.json")"

  for kind in host_unreachable external_event; do
    wait_for "the late notice of $kind" 120 has_late_notice "$kind"
    [ "$(late_notices "$kind")" -eq 1 ] || fail "$kind has more than one late notice"
  done

  # The owner can see what is stuck and how much finished.
  isolated "$CLI" hub status >"$S/evidence/hub-status.json" || fail "hub status refused"
  python3 - "$S/evidence/hub-status.json" <<'PY' || fail "hub status does not count the stuck work"
import json, sys

def find(value, key):
    if isinstance(value, dict):
        if key in value:
            return value
        value = list(value.values())
    for item in value if isinstance(value, list) else []:
        found = find(item, key)
        if found is not None:
            return found
    return None

work = find(json.load(open(sys.argv[1])), "openPastLimit")
assert work is not None, "no work measurements"
assert set(work["openPastLimit"]) == {"host_unreachable", "external_event"}, work["openPastLimit"]
assert work["openNow"] == 1 and work["admitted"] == 1, work
assert "medianFinishMs" in work and work["finished"] == 0, work
PY
}

table_exists() { [ -n "$(db "SELECT 1 FROM sqlite_master WHERE name = '$1'")" ]; }
process_gone() { ! kill -0 "$@" 2>/dev/null; }

# Start parent commit build, leave work in 5 states, verify HUB_UPGRADE_PENDING from new CLI, then upgrade.
scenario_upgrade() {
  [ -n "${PARENT_CLI:-}" ] && [ -x "${PARENT_CLI}" ] ||
    not_run "PARENT_CLI must name the parent commit's ferryx-cli"

  kill_owned TERM
  rm -rf "$S/home/.ferryx"
  isolated "$PARENT_CLI" supervisor setup --owner qa-owner --project demo --repo-identity qa:demo \
    --host local --git-common-dir "$REPO/.git" --json >"$S/evidence/parent-setup.json" ||
    fail "parent supervisor setup refused"

  # Work that waits for the owner is part of what is upgraded.
  HELD_EXPECTED=1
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
  # New CLI beside still-running old hub must report HUB_UPGRADE_PENDING and leave old hub unharmed.
  local mcp_out assistant_out show_out
  mcp_out="$(printf '%s\n' \
    '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}' \
    '{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"lane_goal_show","arguments":{"key":"upg-ready"}}}' \
    | isolated timeout 30 "$CLI" mcp 2>&1 || true)"
  [[ "$mcp_out" == *"HUB_UPGRADE_PENDING"* ]] || fail "new CLI mcp did not report HUB_UPGRADE_PENDING: $mcp_out"

  # `supervisor assistant` opens the database itself; `goal show` asks the daemon, so the old hub
  # answers it from its own tables.
  assistant_out="$(isolated "$CLI" supervisor assistant --json 2>&1 || true)"
  [[ "$assistant_out" == *"HUB_UPGRADE_PENDING"* ]] ||
    fail "new CLI assistant did not report HUB_UPGRADE_PENDING: $assistant_out"
  show_out="$(isolated "$CLI" supervisor goal show upg-ready --json 2>&1 || true)"
  [[ "$show_out" == *'"ok":true'* && "$show_out" == *upg-ready* ]] ||
    fail "the old hub did not answer the new CLI's goal show: $show_out"
  daemon_alive || fail "old hub daemon was harmed by new CLI"

  # The new hub starts first, beside the old one: its own daemon socket and data folder (one
  # daemon owns each, so nothing is handed over), the same HOME and so the same database and hub control socket.
  # $DAEMON_PID is the shell that launched the daemon, so the old side is every process of the run.
  local old_pids
  read -ra old_pids <<<"$(owned_pids | tr '\n' ' ')"
  mkdir -p "$S/run-new" "$S/data-new"
  chmod 700 "$S/run-new" "$S/data-new"
  EXTRA_ENV=("FERRYX_RUNTIME_DIR=$S/run-new" "FERRYX_DATA_DIR=$S/data-new")
  isolated setsid "$CLI" --daemon </dev/null >>"$S/evidence/new-daemon.log" 2>&1 &
  DAEMON_PID=$!
  wait_for "the new hub to wait for the old one" 90 grep -rqF \
    "HUB_UPGRADE_PENDING: another hub still serves the control socket" \
    "$S/evidence/new-daemon.log" "$S/data-new"
  helper ready "$S/run/daemon.sock" || fail "the old hub daemon ended while the new one waited"
  ! table_exists work_blocks || fail "the database was converted under the old hub"

  kill -TERM "${old_pids[@]}" 2>/dev/null || true
  wait_for "the old daemon to end" 60 process_gone "${old_pids[@]}"
  wait_for "the upgrade backup" 90 test -f "$(hub_db).before-work-core"
  wait_for "the converted database" 90 table_exists work_blocks
  wait_for "new hub start" 90 isolated "$CLI" hub start
}

# Upgrade then restore .before-work-core with the parent build.
scenario_rollback() {
  scenario_upgrade
  assert_work_core
  WORK_CORE=0
  kill_owned TERM
  EXTRA_ENV=()
  [ -f "$(hub_db).before-work-core" ] || fail "missing .before-work-core backup for rollback"
  rm -f "$(hub_db)-wal" "$(hub_db)-shm"
  cp "$(hub_db).before-work-core" "$(hub_db)"

  # The stored states are read before the parent hub runs; its `goal show` needs the daemon.
  local lane id stored shown restored count=0
  restored="$(db "SELECT lane_key, goal_id, run_state FROM supervisor_goals WHERE lane_key LIKE 'upg-%'")"
  isolated setsid "$PARENT_CLI" --daemon </dev/null >>"$S/evidence/rollback-daemon.log" 2>&1 &
  DAEMON_PID=$!
  wait_for "rollback daemon socket" 90 helper ready "$S/run/daemon.sock"
  wait_for "rollback hub start" 90 isolated "$PARENT_CLI" hub start
  while IFS='|' read -r lane id stored; do
    shown="$(isolated "$PARENT_CLI" supervisor goal show "$lane" --json)" ||
      fail "the parent build cannot show the restored goal $lane"
    printf '%s\n' "$shown" >>"$S/evidence/rollback-goals.jsonl"
    printf '%s' "$shown" | python3 -c '
import json, sys

def states(value):
    if isinstance(value, dict):
        if "runState" in value:
            yield value["runState"]
        value = list(value.values())
    if isinstance(value, list):
        for item in value:
            yield from states(item)

sys.exit(0 if sys.argv[1] in states(json.load(sys.stdin)) else 1)' "$stored" ||
      fail "the parent build does not show $lane as $stored: $shown"
    count=$((count + 1))
  done <<<"$restored"
  [ "$count" -eq 5 ] || fail "restored parent hub database holds $count of the 5 upgraded goals"
}

# The debug-only settings must not exist in a release build. The debug build holding them is what
# shows the search can find them.
release_settings() {
  local release="${FERRYX_E2E_RELEASE_CLI:-}" name
  if [ -z "$release" ]; then
    echo "NOT RUN release-settings: FERRYX_E2E_RELEASE_CLI is not set"
    NOT_RUN_LIST+=(release-settings)
    return
  fi
  for name in FERRYX_WORK_CRASH_AT FERRYX_WORK_CRASH_ONCE FERRYX_WORK_LIMITS_MS; do
    if [ ! -x "$release" ] || ! grep -aqF "$name" "$CLI" || grep -aqF "$name" "$release"; then
      echo "FAIL release-settings: $name must be in $CLI and absent from $release" >&2
      FAILED+=(release-settings)
      return
    fi
  done
  echo "PASS release-settings"
}

FAILED=()
NOT_RUN_LIST=()
release_settings
for NAME in "${SCENARIOS[@]}"; do
  echo "=== $NAME ==="
  # A subshell per scenario: its exit trap stops its daemon, and one failure does not end the run.
  # Not inside `if`, which would switch `set -e` off within it.
  set +e
  (
    set -e
    new_machine
    WORK_CORE=1
    WORK_CORE_ARGS=()
    "scenario_${NAME//-/_}"
    [ "$WORK_CORE" = 0 ] || assert_work_core "${WORK_CORE_ARGS[@]}"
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
    if [ "$status" -eq "$NO_HARNESS_EXIT" ]; then
      echo "stopping: no harness is available, so the remaining scenarios cannot pass" >&2
      break
    fi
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
echo "all passed: ${SCENARIOS[*]}"
