-- The owner's last "stop everything" or "resume" this database knows; supervisor_stop has a row
-- exactly while it is a stop. seq rises above the highest one seen with each decision, said_at_ms
-- breaks a tie. counted = 0: a build without this table recorded it, or (said_at_ms = 0) this hub
-- never heard one.
CREATE TABLE supervisor_stop_decision (
    id INTEGER PRIMARY KEY CHECK(id = 1),
    seq INTEGER NOT NULL,
    said_at_ms INTEGER NOT NULL,
    stopped INTEGER NOT NULL CHECK(stopped IN (0, 1)),
    counted INTEGER NOT NULL CHECK(counted IN (0, 1))
);
INSERT INTO supervisor_stop_decision(id, seq, said_at_ms, stopped, counted)
SELECT 1, 0,
       COALESCE((SELECT CAST(ROUND((julianday(stopped_at) - 2440587.5) * 86400000) AS INTEGER)
                   FROM supervisor_stop), 0),
       EXISTS(SELECT 1 FROM supervisor_stop), 0;
