-- The owner's last "stop everything" or "resume" this database knows; supervisor_stop has a row
-- exactly while it is a stop. said_at_ms orders the decisions: each is later than the last one known
-- where it was said. counted = 0: a build without this table recorded it, or (said_at_ms = 0) this
-- hub never heard one.
CREATE TABLE supervisor_stop_decision (
    id INTEGER PRIMARY KEY CHECK(id = 1),
    said_at_ms INTEGER NOT NULL,
    stopped INTEGER NOT NULL CHECK(stopped IN (0, 1)),
    counted INTEGER NOT NULL CHECK(counted IN (0, 1))
);
-- The last one said on this computer until a holder has agreed to it: clock_ms is this computer's own
-- time, after_ms the said_at_ms it followed. Never part of a checkpoint.
CREATE TABLE supervisor_stop_unheard (
    id INTEGER PRIMARY KEY CHECK(id = 1),
    clock_ms INTEGER NOT NULL,
    stopped INTEGER NOT NULL CHECK(stopped IN (0, 1)),
    after_ms INTEGER NOT NULL
);
INSERT INTO supervisor_stop_decision(id, said_at_ms, stopped, counted)
SELECT 1,
       COALESCE((SELECT CAST(ROUND((julianday(stopped_at) - 2440587.5) * 86400000) AS INTEGER)
                   FROM supervisor_stop), 0),
       EXISTS(SELECT 1 FROM supervisor_stop), 0;
