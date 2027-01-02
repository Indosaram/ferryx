#!/usr/bin/env python3
"""Read-only assertions on the work-core hub database, agent session logs, and the Slack log."""
import argparse
import json
import os
import re
import sqlite3
import sys
from collections import Counter

FINAL_PHASES = ("done", "cancelled")
# The hub swaps this part of an instruction for the worker's folder when it sends it.
SCOPE_RE = re.compile(r"(?:Scope: |Work folder: )[^\n]*?Allowed operations:")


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
            """SELECT goal_id, kind, releaser, notice_key, closed_at_ms
               FROM work_blocks WHERE closed_at_ms IS NULL"""
        ).fetchall():
            blocks_by_goal.setdefault(row["goal_id"], []).append(row)

        ready = {
            row["goal_id"]
            for row in conn.execute("SELECT goal_id FROM supervisor_dispatches WHERE state = 'ready'")
        }
        live = {
            row["goal_id"]
            for row in conn.execute(
                "SELECT goal_id FROM supervisor_dispatches WHERE state IN ('claimed','accepted','started')"
            )
        }
        goals = conn.execute(
            """SELECT goal_id, phase, hold_class, phase_deadline_ms, observed
               FROM supervisor_goals ORDER BY goal_id"""
        ).fetchall()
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
            moving = (
                (phase == "queued" and gid in ready)
                or (phase in ("sending", "checking") and goal["phase_deadline_ms"] is not None)
                or (phase == "running" and (goal["observed"] or gid in live))
            )
            if not open_blocks and not moving:
                errors.append(f"goal {gid} is in phase '{phase}' with nothing that moves it on")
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


def prompt_key(text):
    return SCOPE_RE.sub("Allowed operations:", text).strip()


def check_prompts(db_path, sessions_dir):
    """An instruction reaches the agent at most once for each dispatch that sent it."""
    if not sessions_dir or not os.path.exists(db_path):
        return []
    sent = {}
    delivered = False
    conn = sqlite3.connect(f"file:{db_path}?mode=ro", uri=True, timeout=30)
    try:
        if not table_exists(conn, "supervisor_dispatches"):
            return []
        for request_id, instruction, state in conn.execute(
            """SELECT request_id, instruction, state FROM supervisor_dispatches
               WHERE claimed_at IS NOT NULL AND state <> 'released'"""
        ):
            sent.setdefault(prompt_key(instruction), []).append(request_id)
            delivered = delivered or state in ("started", "settled")
    finally:
        conn.close()
    received = Counter(prompt_key(text) for text in user_prompts(sessions_dir))
    if delivered and not any(received[key] for key in sent):
        return [f"no sent instruction was found in the agent sessions under {sessions_dir}"]
    return [
        f"agent received the instruction of {', '.join(ids)} {received[key]} times"
        for key, ids in sent.items()
        if received[key] > len(ids)
    ]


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
    parser.add_argument("--slack-log", default="", help="Path to mock-slack jsonl log")
    parser.add_argument("--killed-log", default="", help="Path to file listing killed crash points")
    parser.add_argument("--killed", action="append", default=[], help="Killed crash point")
    args = parser.parse_args()

    errors, goal_lines = check_db(args.db)
    errors.extend(check_prompts(args.db, args.agent_sessions))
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
