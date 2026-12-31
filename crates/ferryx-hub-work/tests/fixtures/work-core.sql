-- Proposed single cut-over migration, executed here against a copy of the live hub schema (0979).
-- The executor turns this into the next free migration number; see the plan for the rules.

CREATE TABLE work_blocks (
    block_id INTEGER PRIMARY KEY AUTOINCREMENT,
    goal_id TEXT NOT NULL REFERENCES supervisor_goals(goal_id) ON DELETE CASCADE,
    kind TEXT NOT NULL CHECK(kind IN (
        'owner_pause','ceiling_pause',
        'unknown_send',
        'owner_decision','worker_question','limit_reached','grant_missing',
        'run_failed','setup_missing',
        'host_unreachable',
        'child_goal','external_event',
        'capacity','checker_unavailable','objection_window')),
    releaser TEXT NOT NULL CHECK(releaser IN ('owner','dependency','host','clock','capacity')),
    ref TEXT,
    detail TEXT NOT NULL DEFAULT '',
    goal_revision INTEGER NOT NULL,
    opened_at_ms INTEGER NOT NULL,
    escalate_at_ms INTEGER,
    notice_key TEXT,
    closed_at_ms INTEGER,
    close_reason TEXT,
    CHECK(closed_at_ms IS NOT NULL OR notice_key IS NOT NULL OR escalate_at_ms IS NOT NULL),
    CHECK(releaser <> 'owner' OR notice_key IS NOT NULL OR closed_at_ms IS NOT NULL)
);
CREATE UNIQUE INDEX uq_work_blocks_open ON work_blocks(goal_id, kind, ifnull(ref,'')) WHERE closed_at_ms IS NULL;
CREATE INDEX idx_work_blocks_escalate ON work_blocks(escalate_at_ms) WHERE closed_at_ms IS NULL AND escalate_at_ms IS NOT NULL;

CREATE TABLE work_outbox (
    notice_key TEXT PRIMARY KEY,
    goal_id TEXT NOT NULL REFERENCES supervisor_goals(goal_id) ON DELETE CASCADE,
    goal_revision INTEGER NOT NULL,
    kind TEXT NOT NULL,
    payload TEXT NOT NULL CHECK(json_valid(payload)),
    created_at_ms INTEGER NOT NULL,
    next_attempt_at_ms INTEGER NOT NULL,
    attempts INTEGER NOT NULL DEFAULT 0,
    accepted_at_ms INTEGER,
    last_error TEXT
);
CREATE INDEX idx_work_outbox_due ON work_outbox(next_attempt_at_ms) WHERE accepted_at_ms IS NULL;

ALTER TABLE supervisor_goals ADD COLUMN phase TEXT NOT NULL DEFAULT 'queued'
    CHECK(phase IN ('queued','sending','running','checking','done','cancelled'));
ALTER TABLE supervisor_goals ADD COLUMN hold_class TEXT
    CHECK(hold_class IS NULL OR hold_class IN ('paused','delivery_uncertain','awaiting_owner','degraded','waiting_children','waiting_event'));
ALTER TABLE supervisor_goals ADD COLUMN phase_deadline_ms INTEGER;
-- request_revision: the goal revision of the latest request text. attempt_revision: the one the
-- last sent attempt carried. The goal's own revision also moves on holds, so it cannot tell them apart.
ALTER TABLE supervisor_goals ADD COLUMN request_revision INTEGER NOT NULL DEFAULT 1;
ALTER TABLE supervisor_goals ADD COLUMN attempt_revision INTEGER;
-- An agent session the owner handed over: the hub watches it and never types into it.
ALTER TABLE supervisor_goals ADD COLUMN observed INTEGER NOT NULL DEFAULT 0 CHECK(observed IN (0,1));
UPDATE supervisor_goals SET observed = 1
 WHERE EXISTS(SELECT 1 FROM supervisor_requests r WHERE r.goal_id = supervisor_goals.goal_id AND r.source_message_id LIKE 'handover:%')
   AND NOT EXISTS(SELECT 1 FROM supervisor_dispatches d WHERE d.goal_id = supervisor_goals.goal_id
                  AND d.state IN ('claimed','accepted','started','settled','uncertain'));

-- A lost lease is not a stop: the claim was never typed, so the goal is queued again.
UPDATE supervisor_goals SET run_state = 'ready', state_detail = NULL, held_from = NULL, held_detail = NULL
 WHERE run_state = 'paused' AND (ifnull(held_detail,'') LIKE 'STALE_SUPERVISOR_FENCE%' OR ifnull(state_detail,'') LIKE 'STALE_SUPERVISOR_FENCE%')
   AND NOT EXISTS(SELECT 1 FROM supervisor_dispatches d WHERE d.goal_id = supervisor_goals.goal_id
                  AND (d.state IN ('claimed','accepted','started') OR (d.state = 'uncertain' AND d.owner_resolved_at IS NULL)));

-- Phase under a hold: what the goal would do if every hold were lifted.
UPDATE supervisor_goals SET phase = CASE
    WHEN run_state = 'completed' THEN 'done'
    WHEN run_state = 'cancelled' THEN 'cancelled'
    WHEN observed = 1 AND run_state = 'ready' THEN 'queued'
    WHEN observed = 1 AND ifnull(CASE run_state WHEN 'paused' THEN held_from ELSE run_state END,'') = 'running'
         AND (SELECT status FROM lanes WHERE key = lane_key) IS NOT 'done_claimed' THEN 'running'
    -- Its session ended. A correction the owner queued meanwhile was never sent to anyone.
    WHEN observed = 1 AND (SELECT count(*) FROM supervisor_dispatches d WHERE d.goal_id = supervisor_goals.goal_id) > 1 THEN 'queued'
    WHEN observed = 1 THEN 'checking'
    WHEN run_state = 'ready' THEN 'queued'
    WHEN run_state = 'dispatching' THEN 'sending'
    WHEN run_state = 'running' THEN 'running'
    WHEN run_state = 'verifying' AND (SELECT d.state FROM supervisor_dispatches d WHERE d.goal_id = supervisor_goals.goal_id
                ORDER BY d.id DESC LIMIT 1) IN ('ready','superseded','released') THEN 'queued'
    WHEN run_state = 'verifying' THEN 'checking'
    WHEN run_state = 'delivery_uncertain' THEN 'sending'
    WHEN EXISTS(SELECT 1 FROM supervisor_dispatches d WHERE d.goal_id = supervisor_goals.goal_id
                AND d.state = 'uncertain' AND d.owner_resolved_at IS NULL AND d.generation = ifnull((SELECT b.generation FROM supervisor_execution_bindings b WHERE b.goal_id = d.goal_id), d.generation)) THEN 'sending'
    WHEN EXISTS(SELECT 1 FROM supervisor_dispatches d WHERE d.goal_id = supervisor_goals.goal_id
                AND d.state IN ('claimed','accepted') AND d.generation = ifnull((SELECT b.generation FROM supervisor_execution_bindings b WHERE b.goal_id = d.goal_id), d.generation)) THEN 'sending'
    WHEN EXISTS(SELECT 1 FROM supervisor_dispatches d WHERE d.goal_id = supervisor_goals.goal_id
                AND d.state = 'started' AND d.generation = ifnull((SELECT b.generation FROM supervisor_execution_bindings b WHERE b.goal_id = d.goal_id), d.generation)) THEN 'running'
    WHEN EXISTS(SELECT 1 FROM supervisor_dispatches d WHERE d.goal_id = supervisor_goals.goal_id
                AND d.state = 'ready') THEN 'queued'
    WHEN (SELECT d.state FROM supervisor_dispatches d WHERE d.goal_id = supervisor_goals.goal_id
          ORDER BY d.id DESC LIMIT 1) IN ('superseded','released') THEN 'queued'
    WHEN run_state IN ('waiting_children','waiting_event') OR EXISTS(SELECT 1 FROM supervisor_waits w
          WHERE w.goal_id = supervisor_goals.goal_id AND w.state = 'pending') THEN 'checking'
    WHEN run_state = 'degraded' THEN 'queued'
    WHEN (SELECT d.state FROM supervisor_dispatches d WHERE d.goal_id = supervisor_goals.goal_id
          ORDER BY d.id DESC LIMIT 1) = 'settled' THEN 'checking'
    ELSE 'queued' END;

-- What is left of a handed-over goal goes to a worker of the hub's own, never into the owner's session.
UPDATE supervisor_execution_bindings SET provider_session_id = NULL, run_id = NULL, generation = generation + 1
 WHERE goal_id IN (SELECT goal_id FROM supervisor_goals WHERE observed = 1 AND phase = 'queued');
UPDATE supervisor_dispatches SET generation = (SELECT b.generation FROM supervisor_execution_bindings b WHERE b.goal_id = supervisor_dispatches.goal_id)
 WHERE state = 'ready' AND goal_id IN (SELECT goal_id FROM supervisor_goals WHERE observed = 1 AND phase = 'queued')
   AND goal_id IN (SELECT goal_id FROM supervisor_execution_bindings);
UPDATE supervisor_goals SET observed = 0 WHERE observed = 1 AND phase = 'queued';

-- The latest instruction was never sent (a hold superseded it, or its claim was released): queue it again.
INSERT INTO supervisor_dispatches(goal_id, goal_revision, ordinal, request_id, generation, instruction, state, created_at, updated_at)
SELECT d.goal_id, d.goal_revision,
       (SELECT max(o.ordinal) + 1 FROM supervisor_dispatches o WHERE o.goal_id = d.goal_id AND o.goal_revision = d.goal_revision),
       'sv-' || d.goal_id || '-r' || d.goal_revision || '-d' ||
       (SELECT max(o.ordinal) + 1 FROM supervisor_dispatches o WHERE o.goal_id = d.goal_id AND o.goal_revision = d.goal_revision), ifnull(b.generation, d.generation), d.instruction, 'ready',
       strftime('%Y-%m-%dT%H:%M:%fZ','now'), strftime('%Y-%m-%dT%H:%M:%fZ','now')
  FROM supervisor_dispatches d JOIN supervisor_goals g USING(goal_id)
  LEFT JOIN supervisor_execution_bindings b USING(goal_id)
 WHERE g.phase IN ('queued','running') AND d.state IN ('superseded','released')
   AND (g.observed = 0 OR (SELECT count(*) FROM supervisor_dispatches o WHERE o.goal_id = d.goal_id) > 1)
   AND d.id = (SELECT max(id) FROM supervisor_dispatches l WHERE l.goal_id = d.goal_id);

UPDATE supervisor_goals SET
    request_revision = ifnull((SELECT max(goal_revision) FROM supervisor_dispatches d WHERE d.goal_id = supervisor_goals.goal_id), revision),
    attempt_revision = (SELECT d.goal_revision FROM supervisor_dispatches d WHERE d.goal_id = supervisor_goals.goal_id
                          AND d.state IN ('claimed','accepted','started','uncertain','settled') ORDER BY d.id DESC LIMIT 1);
UPDATE supervisor_goals SET attempt_revision = (SELECT min(goal_revision) FROM supervisor_dispatches d WHERE d.goal_id = supervisor_goals.goal_id)
 WHERE observed = 1;
UPDATE supervisor_goals SET attempt_revision = request_revision
 WHERE attempt_revision IS NULL AND phase IN ('sending','running','checking','done');

CREATE TEMP TABLE clock AS SELECT CAST(unixepoch('subsec') * 1000 AS INTEGER) AS now;
UPDATE supervisor_goals SET phase_deadline_ms = (SELECT now FROM temp.clock) + CASE phase WHEN 'sending' THEN 120000 ELSE 3600000 END
 WHERE phase IN ('sending','checking');
-- A pause moves the reason it interrupted to held_detail.
CREATE TEMP TABLE why AS SELECT goal_id, ifnull(CASE WHEN run_state = 'paused' THEN held_detail ELSE state_detail END,'') AS reason,
       ifnull(CASE WHEN run_state = 'paused' THEN held_from ELSE run_state END,'') AS under FROM supervisor_goals;

-- A run the old hub lost sight of may still be going: nobody can call it failed, so the owner is asked.
UPDATE supervisor_dispatches SET state = 'uncertain', uncertain_at = strftime('%Y-%m-%dT%H:%M:%fZ','now'),
       uncertain_code = 'RUN_UNOBSERVED'
 WHERE state IN ('claimed','accepted','started') AND goal_id IN (
    SELECT w.goal_id FROM temp.why w JOIN supervisor_goals g USING(goal_id)
     WHERE w.under = 'degraded' AND g.phase IN ('sending','running') AND w.reason NOT LIKE 'PAIRED_HOST_UNREACHABLE%');

-- A child that ended before the upgrade sends no further word: settle its parent's wait here. A
-- failure the old hub recorded but did not act on yet is an unconsumed wake.
CREATE TEMP TABLE lost_child AS
SELECT goal_id FROM supervisor_goals g WHERE g.phase NOT IN ('done','cancelled') AND (
    EXISTS(SELECT 1 FROM supervisor_waits w JOIN supervisor_goals c ON c.goal_id = w.child_goal_id
            WHERE w.goal_id = g.goal_id AND w.state = 'pending' AND c.phase = 'cancelled')
    OR EXISTS(SELECT 1 FROM supervisor_pending_wakes k WHERE k.goal_id = g.goal_id AND k.cause = 'dependency_failed' AND k.consumed_at IS NULL));
UPDATE supervisor_waits SET resolved_at = strftime('%Y-%m-%dT%H:%M:%fZ','now'),
       state = (SELECT CASE c.phase WHEN 'done' THEN 'satisfied' ELSE 'failed' END FROM supervisor_goals c WHERE c.goal_id = supervisor_waits.child_goal_id)
 WHERE state = 'pending' AND child_goal_id IN (SELECT goal_id FROM supervisor_goals WHERE phase IN ('done','cancelled'));
-- The phase and the blocks now say what is next; only 'report' wakes keep their own reader.
UPDATE supervisor_pending_wakes SET consumed_at = strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE consumed_at IS NULL AND cause <> 'report';

-- One notice per goal that is stopped on the owner now, so nothing stays unreported across the
-- upgrade. The relay joins several of one goal into one message.
INSERT INTO work_outbox(notice_key, goal_id, goal_revision, kind, payload, created_at_ms, next_attempt_at_ms)
SELECT 'upgrade:' || goal_id, goal_id, revision, 'stopped_at_upgrade',
       json_object('was', run_state, 'detail', ifnull(state_detail,'')), clock.now, clock.now
  FROM supervisor_goals, clock
 WHERE run_state IN ('paused','awaiting_owner','degraded','delivery_uncertain')
    OR (run_state = 'running' AND state_detail LIKE 'RUN_NEEDS_ANSWER%')
    OR EXISTS(SELECT 1 FROM lane_pauses p WHERE p.lane_key = supervisor_goals.lane_key AND p.resumed_at IS NULL)
   AND run_state NOT IN ('completed','cancelled')
    OR (phase = 'queued' AND NOT EXISTS(SELECT 1 FROM supervisor_dispatches d WHERE d.goal_id = supervisor_goals.goal_id AND d.state = 'ready'))
    OR goal_id IN (SELECT goal_id FROM temp.lost_child);

INSERT INTO work_blocks(goal_id, kind, releaser, ref, detail, goal_revision, opened_at_ms, notice_key)
SELECT goal_id, 'owner_decision', 'owner', 'DEPENDENCY_FAILED', 'DEPENDENCY_FAILED', revision, clock.now, 'upgrade:' || goal_id
  FROM supervisor_goals JOIN temp.lost_child USING(goal_id), clock;

-- Queued with no instruction at all: only the owner can say what to do.
INSERT INTO work_blocks(goal_id, kind, releaser, ref, detail, goal_revision, opened_at_ms, notice_key)
SELECT goal_id, 'owner_decision', 'owner', 'NOTHING_TO_SEND', 'NOTHING_TO_SEND', revision, clock.now, 'upgrade:' || goal_id
  FROM supervisor_goals, clock
 WHERE phase = 'queued' AND NOT EXISTS(SELECT 1 FROM supervisor_dispatches d WHERE d.goal_id = supervisor_goals.goal_id AND d.state = 'ready');

INSERT INTO work_blocks(goal_id, kind, releaser, detail, goal_revision, opened_at_ms, notice_key)
SELECT goal_id, CASE WHEN EXISTS(SELECT 1 FROM lane_pauses p WHERE p.lane_key = supervisor_goals.lane_key
                                AND p.resumed_at IS NULL AND p.paused_by = 'oversight:ceiling') THEN 'ceiling_pause' ELSE 'owner_pause' END,
       'owner', ifnull(state_detail,''), revision, clock.now, 'upgrade:' || goal_id
  FROM supervisor_goals, clock
 WHERE (run_state = 'paused' AND ifnull(held_detail,'') <> 'REMOTE_HOST_UNMAPPED')
    OR (run_state NOT IN ('completed','cancelled') AND EXISTS(
        SELECT 1 FROM lane_pauses p WHERE p.lane_key = supervisor_goals.lane_key AND p.resumed_at IS NULL));

INSERT INTO work_blocks(goal_id, kind, releaser, ref, detail, goal_revision, opened_at_ms, notice_key)
SELECT d.goal_id, 'unknown_send', 'owner', d.request_id, ifnull(d.uncertain_code,''), g.revision, clock.now, 'upgrade:' || d.goal_id
  FROM supervisor_dispatches d JOIN supervisor_goals g USING(goal_id), clock
 WHERE d.state = 'uncertain' AND d.owner_resolved_at IS NULL AND d.generation = ifnull((SELECT b.generation FROM supervisor_execution_bindings b WHERE b.goal_id = d.goal_id), d.generation) AND g.run_state NOT IN ('completed','cancelled')
   AND EXISTS(SELECT 1 FROM work_outbox o WHERE o.notice_key = 'upgrade:' || d.goal_id);

-- A live question names its request (ref); only an answer to it or the run's end closes it.
INSERT INTO work_blocks(goal_id, kind, releaser, ref, detail, goal_revision, opened_at_ms, notice_key)
SELECT goal_id, CASE
         WHEN reason LIKE 'RUN_NEEDS_ANSWER%' OR reason LIKE 'WORKER_BLOCKED%' THEN 'worker_question'
         WHEN reason LIKE 'TURN_LIMIT%' THEN 'limit_reached'
         WHEN reason LIKE 'GRANT_%' THEN 'grant_missing'
         WHEN reason LIKE 'RUN_FAILED%' THEN 'run_failed'
         ELSE 'owner_decision' END,
       'owner',
       CASE WHEN observed = 1 AND under = 'degraded' THEN 'OBSERVED_ENDED'
            WHEN reason LIKE 'RUN_NEEDS_ANSWER: %:%' THEN substr(reason, 19, instr(substr(reason, 19), ':') - 1)
            WHEN reason = 'REMOTE_HOST_UNMAPPED' THEN reason END,
       reason, revision, clock.now, 'upgrade:' || goal_id
  FROM supervisor_goals JOIN why USING(goal_id), clock
 WHERE (run_state NOT IN ('completed','cancelled') AND (under = 'awaiting_owner' OR (observed = 1 AND under = 'degraded'))) OR (run_state = 'paused' AND reason = 'REMOTE_HOST_UNMAPPED')
    OR (run_state = 'running' AND reason LIKE 'RUN_NEEDS_ANSWER%');

INSERT INTO work_blocks(goal_id, kind, releaser, detail, goal_revision, opened_at_ms, escalate_at_ms, notice_key)
SELECT goal_id,
       CASE WHEN reason LIKE 'PAIRED_HOST_UNREACHABLE%' THEN 'host_unreachable'
            WHEN reason LIKE 'LAUNCH_FAILED_CONFIG%' OR reason LIKE 'LAUNCH_FAILED: FERRYX_HUB_WORKSPACE is required%' THEN 'setup_missing' ELSE 'run_failed' END,
       CASE WHEN reason LIKE 'PAIRED_HOST_UNREACHABLE%' THEN 'host' ELSE 'owner' END,
       reason, revision, clock.now, clock.now + 3600000, 'upgrade:' || goal_id
  FROM supervisor_goals JOIN why USING(goal_id), clock
 WHERE under = 'degraded' AND run_state NOT IN ('completed','cancelled') AND reason <> 'REMOTE_HOST_UNMAPPED'
   AND observed = 0 AND (phase NOT IN ('sending','running') OR reason LIKE 'PAIRED_HOST_UNREACHABLE%');

INSERT INTO work_blocks(goal_id, kind, releaser, ref, detail, goal_revision, opened_at_ms, escalate_at_ms)
SELECT DISTINCT w.goal_id, w.kind, 'dependency', ifnull(w.child_goal_id, w.event_key), '', g.revision, clock.now, clock.now + 86400000
  FROM supervisor_waits w JOIN supervisor_goals g USING(goal_id) JOIN temp.why y USING(goal_id), clock
 WHERE w.state = 'pending' AND (g.phase = 'checking' OR (g.phase = 'queued' AND y.under IN ('waiting_children','waiting_event'))
        -- A plan's parent or dependent part that is held before its first send still waits for the others.
        OR (g.phase = 'queued' AND g.run_state <> 'ready' AND EXISTS(SELECT 1 FROM supervisor_goal_parts p
             WHERE g.goal_id IN (p.child_goal_id, p.parent_goal_id))));

-- A check that passed and is inside its objection window goes on from there.
INSERT INTO work_blocks(goal_id, kind, releaser, detail, goal_revision, opened_at_ms, escalate_at_ms)
SELECT g.goal_id, 'objection_window', 'clock', '', g.revision, clock.now, CAST(unixepoch(l.claim_objection_until) AS INTEGER) * 1000
  FROM supervisor_goals g JOIN lanes l ON l.key = g.lane_key, clock
 WHERE g.phase = 'checking' AND l.status = 'done_claimed' AND unixepoch(l.claim_objection_until) IS NOT NULL;

DROP TRIGGER trg_supervisor_goal_lifecycle_insert;
DROP TRIGGER trg_supervisor_goal_lifecycle_update;
DROP TRIGGER trg_supervisor_goal_state_event;
DROP TRIGGER trg_supervisor_goal_verify_judge_reset;
DROP INDEX idx_supervisor_goals_ready;
DROP INDEX idx_supervisor_goals_state;

DROP TABLE temp.why;
DROP TABLE temp.lost_child;
DROP TABLE temp.clock;

ALTER TABLE supervisor_goals DROP COLUMN run_state;
ALTER TABLE supervisor_goals DROP COLUMN held_from;
ALTER TABLE supervisor_goals DROP COLUMN held_detail;
ALTER TABLE supervisor_goals ADD COLUMN run_state TEXT GENERATED ALWAYS AS (
    CASE phase WHEN 'done' THEN 'completed' WHEN 'cancelled' THEN 'cancelled' ELSE ifnull(hold_class,
        CASE phase WHEN 'queued' THEN 'ready' WHEN 'sending' THEN 'dispatching'
                   WHEN 'running' THEN 'running' ELSE 'verifying' END) END) VIRTUAL;

-- hold_class is a function of the open blocks, so no code path can set it wrongly.
CREATE VIEW work_hold AS
SELECT goal_id, CASE min(CASE kind
        WHEN 'owner_pause' THEN 1 WHEN 'ceiling_pause' THEN 1
        WHEN 'unknown_send' THEN 2
        WHEN 'owner_decision' THEN 3 WHEN 'worker_question' THEN 3 WHEN 'limit_reached' THEN 3 WHEN 'grant_missing' THEN 3
        WHEN 'run_failed' THEN 3 WHEN 'setup_missing' THEN 4 WHEN 'host_unreachable' THEN 4
        WHEN 'child_goal' THEN 5 WHEN 'external_event' THEN 6 ELSE 9 END)
    WHEN 1 THEN 'paused' WHEN 2 THEN 'delivery_uncertain' WHEN 3 THEN 'awaiting_owner'
    WHEN 4 THEN 'degraded' WHEN 5 THEN 'waiting_children' WHEN 6 THEN 'waiting_event' END AS hold_class
  FROM work_blocks WHERE closed_at_ms IS NULL GROUP BY goal_id;
CREATE TRIGGER trg_work_block_opened AFTER INSERT ON work_blocks BEGIN
    UPDATE supervisor_goals SET hold_class = (SELECT hold_class FROM work_hold WHERE goal_id = NEW.goal_id) WHERE goal_id = NEW.goal_id;
END;
CREATE TRIGGER trg_work_block_closed AFTER UPDATE OF closed_at_ms ON work_blocks BEGIN
    UPDATE supervisor_goals SET hold_class = (SELECT hold_class FROM work_hold WHERE goal_id = NEW.goal_id) WHERE goal_id = NEW.goal_id;
END;
UPDATE supervisor_goals SET hold_class = (SELECT hold_class FROM work_hold h WHERE h.goal_id = supervisor_goals.goal_id);

CREATE TRIGGER trg_work_terminal_is_final BEFORE UPDATE OF phase ON supervisor_goals
WHEN OLD.phase IN ('done','cancelled') AND NEW.phase IS NOT OLD.phase
BEGIN SELECT RAISE(ABORT, 'WORK_TERMINAL_IS_FINAL'); END;
CREATE TRIGGER trg_work_terminal_has_no_block BEFORE UPDATE OF phase ON supervisor_goals
WHEN NEW.phase IN ('done','cancelled') AND EXISTS(SELECT 1 FROM work_blocks WHERE goal_id = NEW.goal_id AND closed_at_ms IS NULL)
BEGIN SELECT RAISE(ABORT, 'WORK_TERMINAL_HAS_OPEN_BLOCK'); END;

CREATE TRIGGER trg_supervisor_goal_state_event
AFTER UPDATE OF phase, hold_class, revision ON supervisor_goals
WHEN OLD.run_state IS NOT NEW.run_state OR OLD.revision IS NOT NEW.revision
BEGIN
    INSERT INTO supervisor_state_events(goal_id, source, from_state, to_state, from_revision, to_revision, recorded_at)
    VALUES(NEW.goal_id, 'goal', OLD.run_state, NEW.run_state, OLD.revision, NEW.revision, strftime('%Y-%m-%dT%H:%M:%fZ','now'));
END;
CREATE TRIGGER trg_supervisor_goal_verify_judge_reset
AFTER UPDATE OF phase, hold_class, revision ON supervisor_goals
WHEN (NEW.revision <> OLD.revision OR (OLD.run_state = 'verifying' AND NEW.run_state <> 'verifying'))
 AND (NEW.verify_judge_failures <> 0 OR NEW.verify_judge_retry_at_ms IS NOT NULL
      OR NEW.verify_judge_first_failed_at_ms IS NOT NULL OR NEW.verify_judge_alerted_at_ms IS NOT NULL)
BEGIN
    UPDATE supervisor_goals SET verify_judge_failures = 0, verify_judge_retry_at_ms = NULL,
           verify_judge_first_failed_at_ms = NULL, verify_judge_alerted_at_ms = NULL
     WHERE goal_id = NEW.goal_id;
END;
CREATE INDEX idx_supervisor_goals_runnable ON supervisor_goals(phase, updated_at) WHERE hold_class IS NULL;
CREATE INDEX idx_supervisor_goals_state ON supervisor_goals(run_state, updated_at);
