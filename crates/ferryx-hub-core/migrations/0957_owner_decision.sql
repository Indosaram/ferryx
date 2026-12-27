-- The owner's last "stop everything" and "resume" as far as this database knows them;
-- supervisor_stop has a row exactly while stops_json names one. known_json counts, for each
-- computer, how many of the decisions said to it are known here; stops_json names the stops among
-- them that no "resume" has lifted, by computer and count. A stop of a build without this table is
-- named after its row, so that every copy of it is the same one. fences_json counts, for each
-- computer, how many harness fences it raised as far as known here, lifted_json up to which of them
-- a "resume" lifted.
CREATE TABLE supervisor_stop_decision (
    id INTEGER PRIMARY KEY CHECK(id = 1),
    known_json TEXT NOT NULL,
    stops_json TEXT NOT NULL,
    fences_json TEXT NOT NULL DEFAULT '{}',
    lifted_json TEXT NOT NULL DEFAULT '{}'
);

-- Which computer raised a standing harness fence, and its count there. A fence from before this is
-- named after its row, as such a stop is.
ALTER TABLE spend_guard_sessions ADD COLUMN fenced_by TEXT;
ALTER TABLE spend_guard_sessions ADD COLUMN fence_number INTEGER NOT NULL DEFAULT 0;
UPDATE spend_guard_sessions
   SET fenced_by = 'before:' || session_key || ':' || updated_at_ms, fence_number = 1
 WHERE fenced = 1 AND session_key LIKE 'harness:%';

INSERT INTO supervisor_stop_decision(id, known_json, stops_json, fences_json)
SELECT 1, stops, stops, (
    SELECT json_group_object(fenced_by, fence_number) FROM spend_guard_sessions
     WHERE fenced_by IS NOT NULL
) FROM (
    SELECT COALESCE(
        (SELECT json_object('stopped_at:' || stopped_at, 1) FROM supervisor_stop), '{}'
    ) AS stops
);

-- The name this computer counts its own decisions under, made with the first one. It stays with
-- the computer: a checkpoint leaves it out and a take-over keeps the one of the replaced database.
CREATE TABLE supervisor_computer (
    id INTEGER PRIMARY KEY CHECK(id = 1),
    computer TEXT NOT NULL
);
