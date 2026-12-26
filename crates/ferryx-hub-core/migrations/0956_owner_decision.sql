-- The owner's last "stop everything" or "resume" this database knows; supervisor_stop has a row
-- exactly while it is a stop. decision_id names it; known_json lists the ids of the decisions known
-- where it was said, newest first (the first one is its parent). Without an id this hub never heard
-- one. A stop of a build without this table is named after its row, so that every copy of it has
-- the same id.
CREATE TABLE supervisor_stop_decision (
    id INTEGER PRIMARY KEY CHECK(id = 1),
    decision_id TEXT NOT NULL,
    known_json TEXT NOT NULL,
    stopped INTEGER NOT NULL CHECK(stopped IN (0, 1))
);
INSERT INTO supervisor_stop_decision(id, decision_id, known_json, stopped)
SELECT 1,
       COALESCE((SELECT 'stopped_at:' || stopped_at FROM supervisor_stop), ''),
       '[]',
       EXISTS(SELECT 1 FROM supervisor_stop);
