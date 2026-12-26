-- The owner's last "stop everything" and "resume" as far as this database knows them;
-- supervisor_stop has a row exactly while stops_json names one. known_json counts, for each
-- computer, how many of the decisions said to it are known here; stops_json names the stops among
-- them that no "resume" has lifted, by computer and count. A stop of a build without this table is
-- named after its row, so that every copy of it is the same one.
CREATE TABLE supervisor_stop_decision (
    id INTEGER PRIMARY KEY CHECK(id = 1),
    known_json TEXT NOT NULL,
    stops_json TEXT NOT NULL
);
INSERT INTO supervisor_stop_decision(id, known_json, stops_json)
SELECT 1, stops, stops FROM (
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
