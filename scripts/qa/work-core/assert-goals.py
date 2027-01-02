#!/usr/bin/env python3
"""Read-only assertions on the work-core hub database, agent request log, and Slack/notice logs."""
import argparse
import json
import os
import re
import sqlite3
import sys
from collections import Counter

FINAL_PHASES = ("done", "cancelled")
REQUEST_ID_RE = re.compile(r'"(?:requestId|request_id|dispatch_id)"\s*:\s*"([^"]+)"')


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

        goals = conn.execute(
            "SELECT goal_id, phase, hold_class FROM supervisor_goals ORDER BY goal_id"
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
            if not open_blocks:
                errors.append(
                    f"goal {gid} is in non-final phase '{phase}' with no open work_blocks row"
                )
                continue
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

        if table_exists(conn, "supervisor_app_transcript"):
            counts = conn.execute(
                """SELECT request_id, COUNT(*) AS cnt
                   FROM supervisor_app_transcript
                   WHERE request_id IS NOT NULL AND request_id != ''
                   GROUP BY request_id
                   HAVING cnt > 1"""
            ).fetchall()
            for row in counts:
                if row["request_id"] in outbox_keys:
                    errors.append(
                        f"notice_key '{row['request_id']}' posted {row['cnt']} times in supervisor_app_transcript"
                    )
    finally:
        conn.close()
    return errors, goal_lines


def check_agent_log(agent_log_path):
    errors = []
    if not agent_log_path or not os.path.exists(agent_log_path):
        return errors
    seen = Counter()
    with open(agent_log_path, "r", encoding="utf-8", errors="replace") as fh:
        for raw in fh:
            line = raw.strip()
            if not line:
                continue
            if line.startswith("{"):
                try:
                    obj = json.loads(line)
                except json.JSONDecodeError:
                    obj = None
                if isinstance(obj, dict):
                    rid = obj.get("request_id") or obj.get("requestId") or obj.get("dispatch_id")
                    if rid:
                        seen[str(rid)] += 1
                        continue
            for match in REQUEST_ID_RE.findall(line):
                seen[match] += 1
    for rid, count in sorted(seen.items()):
        if count > 1:
            errors.append(f"agent received request_id '{rid}' {count} times (expected 1)")
    return errors


def check_slack_log(slack_log_path):
    errors = []
    if not slack_log_path or not os.path.exists(slack_log_path):
        return errors
    notice_posts = Counter()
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
            metadata = body.get("metadata") or {}
            payload = metadata.get("event_payload") or {}
            nkey = payload.get("notice_key") or body.get("notice_key")
            if nkey:
                notice_posts[str(nkey)] += 1
    for nkey, count in sorted(notice_posts.items()):
        if count > 1:
            errors.append(f"slack posted notice_key '{nkey}' {count} times (expected 1)")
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
    parser.add_argument("--agent-log", default="", help="Path to agent request log")
    parser.add_argument("--slack-log", default="", help="Path to mock-slack jsonl log")
    parser.add_argument("--killed-log", default="", help="Path to file listing killed crash points")
    parser.add_argument("--killed", action="append", default=[], help="Killed crash point")
    args = parser.parse_args()

    errors, goal_lines = check_db(args.db)
    errors.extend(check_agent_log(args.agent_log))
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
