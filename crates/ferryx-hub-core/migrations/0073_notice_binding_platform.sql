-- A notice binding and a delivered alert name a message on whichever chat platform the owner
-- uses. A Discord message id is not a Slack ts, and a reply lookup must not match another
-- platform's channel that happens to share the id, so the platform joins the unique key and
-- the Slack-specific column names go. Both tables are rebuilt rather than renamed in place so
-- `platform` can be part of UNIQUE(platform, channel, message_id, alert_ref) and of the thread
-- index; every earlier row keeps its id and takes 'slack', which is what it was.

-- Both tables are rebuilt by copy, and SQLite rewrites a rebuilt table's sqlite_sequence entry
-- from the rows copied: an empty table gains an entry at seq 0 that it never had, and a table
-- whose highest id sits below its old counter loses that counter. Saving the two entries and
-- putting them back afterwards leaves the sequence exactly as it was.
CREATE TABLE _notice_binding_sequence (name TEXT PRIMARY KEY, seq INTEGER);
INSERT INTO _notice_binding_sequence
SELECT name, seq FROM sqlite_sequence
 WHERE name IN ('watch_notice_bindings', 'delivered_alerts');

CREATE TABLE watch_notice_bindings_next (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    alert_ref TEXT NOT NULL UNIQUE,
    outbox_id INTEGER,
    target TEXT NOT NULL,
    machine TEXT,
    session_id TEXT,
    kind TEXT NOT NULL,
    dedupe_key TEXT,
    prompt_id TEXT,
    screen_revision TEXT,
    options_json TEXT,
    question TEXT,
    body TEXT,
    created_at TEXT NOT NULL,
    platform TEXT NOT NULL DEFAULT 'slack',
    channel TEXT,
    message_id TEXT
);
INSERT INTO watch_notice_bindings_next
    (id, alert_ref, outbox_id, target, machine, session_id, kind, dedupe_key, prompt_id,
     screen_revision, options_json, question, body, created_at, channel, message_id)
SELECT id, alert_ref, outbox_id, target, machine, session_id, kind, dedupe_key, prompt_id,
     screen_revision, options_json, question, body, created_at, slack_channel, slack_ts
FROM watch_notice_bindings;
DROP TABLE watch_notice_bindings;
ALTER TABLE watch_notice_bindings_next RENAME TO watch_notice_bindings;
CREATE INDEX IF NOT EXISTS idx_watch_notice_bindings_outbox ON watch_notice_bindings(outbox_id);
CREATE INDEX IF NOT EXISTS idx_watch_notice_bindings_thread
    ON watch_notice_bindings(platform, channel, message_id);

CREATE TABLE delivered_alerts_next (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    platform TEXT NOT NULL DEFAULT 'slack',
    channel TEXT NOT NULL,
    message_id TEXT NOT NULL,
    source TEXT NOT NULL,
    sender TEXT,
    subject TEXT,
    topic_key TEXT,
    alert_ref TEXT NOT NULL,
    created_at TEXT NOT NULL,
    UNIQUE(platform, channel, message_id, alert_ref)
);
INSERT INTO delivered_alerts_next
    (id, channel, message_id, source, sender, subject, topic_key, alert_ref, created_at)
SELECT id, slack_channel, slack_ts, source, sender, subject, topic_key, alert_ref, created_at
FROM delivered_alerts;
DROP TABLE delivered_alerts;
ALTER TABLE delivered_alerts_next RENAME TO delivered_alerts;
CREATE INDEX IF NOT EXISTS idx_delivered_alerts_created ON delivered_alerts(created_at);

DELETE FROM sqlite_sequence
 WHERE name IN ('watch_notice_bindings', 'delivered_alerts');
INSERT INTO sqlite_sequence (name, seq)
SELECT name, seq FROM _notice_binding_sequence;
DROP TABLE _notice_binding_sequence;
