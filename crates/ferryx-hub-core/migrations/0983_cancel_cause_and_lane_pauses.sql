-- Who cancelled a goal was told apart by the words in state_detail; it is a column now.
ALTER TABLE supervisor_goals ADD COLUMN cancel_cause TEXT
    CHECK (cancel_cause IN ('owner','cron_recovered','goal_replaced'));

UPDATE supervisor_goals SET cancel_cause = CASE
        WHEN substr(state_detail, 1, length('CRON_RECOVERED')) = 'CRON_RECOVERED' THEN 'cron_recovered'
        WHEN state_detail = 'BACKLOG_FAILED_GOAL_REPLACED' THEN 'goal_replaced'
        ELSE 'owner' END
 WHERE phase = 'cancelled';

-- The owner is not told of the hub's own cancels, so a notice one left unsent is settled.
UPDATE work_outbox SET accepted_at_ms = CAST(unixepoch('subsec') * 1000 AS INTEGER),
       payload = json_set(payload, '$.accepted', 'settled')
 WHERE kind = 'cancelled' AND accepted_at_ms IS NULL AND goal_id IN
       (SELECT goal_id FROM supervisor_goals WHERE cancel_cause <> 'owner');

-- Nothing has read or written lane pauses since 0980.
DROP TABLE lane_pauses;

-- "Pause this session" used to write a key of its own; the pause is the goal's block now.
INSERT OR IGNORE INTO work_outbox(notice_key, goal_id, goal_revision, kind, payload, created_at_ms, next_attempt_at_ms)
SELECT 'upgrade:' || goal_id, goal_id, revision, 'stopped_at_upgrade',
       json_object('was', run_state, 'detail', ifnull(state_detail,'')),
       CAST(unixepoch('subsec') * 1000 AS INTEGER), CAST(unixepoch('subsec') * 1000 AS INTEGER)
  FROM supervisor_goals
 WHERE phase NOT IN ('done','cancelled')
   AND EXISTS(SELECT 1 FROM hub_meta WHERE key = 'supervisor_owned_pause:' || goal_id);

INSERT INTO work_blocks(goal_id, kind, releaser, detail, goal_revision, opened_at_ms, notice_key)
SELECT goal_id, 'owner_pause', 'owner', ifnull(state_detail,''), revision,
       CAST(unixepoch('subsec') * 1000 AS INTEGER), 'upgrade:' || goal_id
  FROM supervisor_goals
 WHERE phase NOT IN ('done','cancelled')
   AND EXISTS(SELECT 1 FROM hub_meta WHERE key = 'supervisor_owned_pause:' || goal_id)
   AND NOT EXISTS(SELECT 1 FROM work_blocks b WHERE b.goal_id = supervisor_goals.goal_id
                     AND b.kind = 'owner_pause' AND b.closed_at_ms IS NULL);

DELETE FROM hub_meta WHERE substr(key, 1, length('supervisor_owned_pause:')) = 'supervisor_owned_pause:';

-- When a run's clocks stand still was kept as a negative deadline.
ALTER TABLE lane_oversight ADD COLUMN clocks_stopped_at_ms INTEGER;
UPDATE lane_oversight SET clocks_stopped_at_ms = -deadline_at_ms, deadline_at_ms = NULL WHERE deadline_at_ms < 0;
