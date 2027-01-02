#!/usr/bin/env python3
"""Read-only assertions on the work-core hub database, agent session logs, and the Slack log."""
import argparse
import json
import os
import sqlite3
import sys
import time
from collections import Counter

FINAL_PHASES = ("done", "cancelled")
# The daemon's record of every message it accepted, keyed by request id.
TURN_STORE = "turn-results.v1.json"


def table_exists(conn, name):
    row = conn.execute(
        "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?", (name,)
    ).fetchone()
    return row is not None


def check_db(db_path):
    errors = []
    goal_lines = []
    if not os.path.exists(db_path):
        return [f"hub database not found: {db_path}"], goal_lines

    conn = sqlite3.connect(f"file:{db_path}?mode=ro", uri=True, timeout=30)
    conn.row_factory = sqlite3.Row
    try:
        for required in ("supervisor_goals", "work_blocks", "work_outbox"):
            if not table_exists(conn, required):
                return [f"missing table {required} in {db_path}"], goal_lines

        outbox_rows = conn.execute(
            "SELECT notice_key, goal_id, kind, accepted_at_ms FROM work_outbox"
        ).fetchall()
        outbox_keys = {row["notice_key"] for row in outbox_rows}

        blocks_by_goal = {}
        for row in conn.execute(
            """SELECT goal_id, kind, releaser, ref, notice_key, closed_at_ms
               FROM work_blocks WHERE closed_at_ms IS NULL"""
        ).fetchall():
            blocks_by_goal.setdefault(row["goal_id"], []).append(row)

        ready = {
            row["goal_id"]
            for row in conn.execute("SELECT goal_id FROM supervisor_dispatches WHERE state = 'ready'")
        }
        goals = conn.execute(
            """SELECT goal_id, phase, hold_class, phase_deadline_ms
               FROM supervisor_goals ORDER BY goal_id"""
        ).fetchall()
        now_ms = time.time() * 1000
        if not goals:
            errors.append("no goals found in supervisor_goals")

        for goal in goals:
            gid = goal["goal_id"]
            phase = goal["phase"]
            hold = goal["hold_class"] or "-"
            open_blocks = blocks_by_goal.get(gid, [])
            kinds = ",".join(b["kind"] for b in open_blocks) or "-"
            goal_notices = [r for r in outbox_rows if r["goal_id"] == gid]
            goal_lines.append(
                f"goal {gid} phase={phase} hold={hold} open_blocks={kinds} notices={len(goal_notices)}"
            )

            if phase in FINAL_PHASES:
                continue
            # Queued work moves when its dispatch is claimed; every later phase has a deadline.
            deadline = goal["phase_deadline_ms"]
            moving = (
                gid in ready if phase == "queued" else deadline is not None and deadline > now_ms
            )
            if not open_blocks and not moving:
                errors.append(f"goal {gid} is in phase '{phase}' with nothing that moves it on")
            asked = any(b["ref"] == "NOTHING_TO_SEND" for b in open_blocks)
            if phase == "queued" and (gid in ready) == asked:
                errors.append(
                    f"goal {gid} is queued with neither one instruction nor a question for one"
                )
            for blk in open_blocks:
                if blk["releaser"] == "owner":
                    nkey = blk["notice_key"]
                    if not nkey:
                        errors.append(
                            f"goal {gid} open owner block '{blk['kind']}' has no notice_key"
                        )
                    elif nkey not in outbox_keys:
                        errors.append(
                            f"goal {gid} open owner block '{blk['kind']}' notice_key '{nkey}' missing from work_outbox"
                        )
    finally:
        conn.close()
    return errors, goal_lines


def pending_notices(db_path):
    """Notices that are due, or failed before, and that nobody accepted."""
    conn = sqlite3.connect(f"file:{db_path}?mode=ro", uri=True, timeout=30)
    try:
        if not table_exists(conn, "work_outbox"):
            return []
        return [
            row[0]
            for row in conn.execute(
                """SELECT notice_key FROM work_outbox WHERE accepted_at_ms IS NULL
                   AND (next_attempt_at_ms <= ? OR attempts > 0)""",
                (int(time.time() * 1000),),
            )
        ]
    finally:
        conn.close()


def check_notices(db_path, settle):
    """Every due notice is accepted, and a told one became exactly one message."""
    if not os.path.exists(db_path):
        return []
    # The relay runs after the commit, so give it until the deadline to empty the outbox.
    deadline = time.monotonic() + settle
    pending = pending_notices(db_path)
    while pending and time.monotonic() < deadline:
        time.sleep(0.2)
        pending = pending_notices(db_path)
    errors = [f"notice {key} was due and never accepted" for key in pending]

    conn = sqlite3.connect(f"file:{db_path}?mode=ro", uri=True, timeout=30)
    try:
        if not table_exists(conn, "work_outbox"):
            return errors
        rows = conn.execute(
            """SELECT notice_key, kind, json_extract(payload, '$.accepted'),
                      (SELECT COUNT(*) FROM supervisor_app_transcript t
                        WHERE t.request_id = o.notice_key)
                    + (SELECT COUNT(*) FROM report_suppressions r
                        WHERE r.topic_key = o.notice_key AND r.decision IN ('sent','digest'))
               FROM work_outbox o WHERE accepted_at_ms IS NOT NULL"""
        ).fetchall()
    finally:
        conn.close()
    upgrade_told = []
    for key, kind, how, messages in rows:
        if messages > 1:
            errors.append(f"notice {key} was told {messages} times")
        # The goals the upgrade stopped share one message, stored under the first key.
        if kind == "stopped_at_upgrade":
            if how == "told":
                upgrade_told.append(messages)
        elif how == "told" and messages == 0:
            errors.append(f"notice {key} was accepted as told but no message holds its key")
        elif how not in (None, "told") and messages:
            errors.append(f"notice {key} was accepted as {how} and still told")
    if upgrade_told and not any(upgrade_told):
        errors.append("the goals stopped at the upgrade were accepted without a message")
    return errors


def user_prompts(sessions_dir):
    """The text of every user message in the agent's session files, each message once."""
    prompts = {}
    for root, _, names in os.walk(sessions_dir):
        for name in names:
            if not name.endswith(".jsonl"):
                continue
            with open(os.path.join(root, name), "r", encoding="utf-8", errors="replace") as fh:
                for raw in fh:
                    try:
                        entry = json.loads(raw)
                    except json.JSONDecodeError:
                        continue
                    message = entry.get("message") or {}
                    if message.get("role") != "user":
                        continue
                    content = message.get("content")
                    if isinstance(content, list):
                        content = "".join(part.get("text", "") for part in content)
                    prompts[(entry.get("id"), entry.get("timestamp"))] = content or ""
    return list(prompts.values())


def turn_records(turn_root):
    records = []
    for root, _, names in os.walk(turn_root):
        if TURN_STORE in names:
            with open(os.path.join(root, TURN_STORE), "r", encoding="utf-8") as fh:
                records.extend(json.load(fh)["records"])
    return records


def check_requests(db_path, sessions_dir, turn_root):
    """Each dispatch request id reached the agent at most once."""
    if not turn_root or not os.path.exists(db_path):
        return []
    conn = sqlite3.connect(f"file:{db_path}?mode=ro", uri=True, timeout=30)
    try:
        if not table_exists(conn, "supervisor_dispatches"):
            return []
        dispatches = conn.execute(
            """SELECT d.request_id, d.state, g.observed, r.pane_request
               FROM supervisor_dispatches d JOIN supervisor_goals g USING(goal_id)
               LEFT JOIN supervisor_goal_runs r ON r.run_id = d.run_id"""
        ).fetchall()
    finally:
        conn.close()

    errors = []
    records = turn_records(turn_root)
    # What the daemon typed, by text: the ids of the records that typed it.
    typed = {}
    for request_id, state, observed, pane_request in dispatches:
        # The daemon keys a run's first instruction by the run's own request id.
        ids = {request_id, pane_request} - {None}
        held = [r for r in records if ids & {r["requestId"], r.get("alias")}]
        if len(held) > 1:
            errors.append(f"request {request_id} has {len(held)} turn records")
        if not held and state in ("started", "settled") and not observed:
            errors.append(f"request {request_id} is {state} but the daemon holds no record of it")
        for record in held:
            if record.get("typed"):
                typed.setdefault(" ".join(record["text"].split()), []).append(request_id)
    received = Counter(" ".join(text.split()) for text in user_prompts(sessions_dir))
    if typed and not any(received[text] for text in typed):
        errors.append(f"no typed instruction was found in the agent sessions under {sessions_dir}")
    for text, ids in typed.items():
        if received[text] > len(ids):
            errors.append(
                f"the instruction of request {', '.join(ids)} reached the agent "
                f"{received[text]} times"
            )
    return errors


def check_slack_log(slack_log_path):
    errors = []
    if not slack_log_path or not os.path.exists(slack_log_path):
        return errors
    posts = Counter()
    with open(slack_log_path, "r", encoding="utf-8", errors="replace") as fh:
        for raw in fh:
            raw = raw.strip()
            if not raw:
                continue
            try:
                entry = json.loads(raw)
            except json.JSONDecodeError:
                continue
            if entry.get("kind") != "chat.postMessage":
                continue
            body = entry.get("body") or {}
            text = body.get("text")
            if text:
                posts[(body.get("channel") or "", body.get("thread_ts") or "", text)] += 1
    for (channel, _, text), count in sorted(posts.items()):
        if count > 1:
            errors.append(f"slack posted {count} times in {channel}: {text[:200]!r}")
    return errors


def read_killed_points(killed_log_path, extra_points):
    points = list(extra_points or [])
    if killed_log_path and os.path.exists(killed_log_path):
        with open(killed_log_path, "r", encoding="utf-8", errors="replace") as fh:
            for line in fh:
                item = line.strip()
                if item:
                    points.append(item)
    return points


def main():
    parser = argparse.ArgumentParser(description="Assert work-core invariants on hub.sqlite")
    parser.add_argument("--db", required=True, help="Path to hub.sqlite")
    parser.add_argument("--agent-sessions", default="", help="The agent's session folder")
    parser.add_argument("--turn-root", default="", help="Folder holding the daemon's turn records")
    parser.add_argument(
        "--settle", type=float, default=0, help="Seconds the notice relay may still take"
    )
    parser.add_argument("--slack-log", default="", help="Path to mock-slack jsonl log")
    parser.add_argument("--killed-log", default="", help="Path to file listing killed crash points")
    parser.add_argument("--killed", action="append", default=[], help="Killed crash point")
    args = parser.parse_args()

    # First: it waits for the relay, and the goals are read as they are after that.
    notice_errors = check_notices(args.db, args.settle)
    errors, goal_lines = check_db(args.db)
    errors.extend(notice_errors)
    errors.extend(check_requests(args.db, args.agent_sessions, args.turn_root))
    errors.extend(check_slack_log(args.slack_log))
    killed = read_killed_points(args.killed_log, args.killed)

    for line in goal_lines:
        print(line)
    print("killed_points: " + (", ".join(killed) if killed else "none"))

    if errors:
        for err in errors:
            print(f"ASSERTION FAILED: {err}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
