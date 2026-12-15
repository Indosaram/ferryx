-- Plain bot posts the outbound rate cap held back (crate::outbound_rate): one row per post that
-- was not sent because its conversation already had 12 posts in 10 minutes. The text is stored
-- after outbound redaction. `flushed_at` is set once the single collapse line that names it was
-- posted; rows are never deleted by the cap.
CREATE TABLE outbound_overflow (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    platform TEXT NOT NULL,
    channel TEXT NOT NULL,
    thread TEXT,
    text TEXT NOT NULL,
    created_at TEXT NOT NULL,
    flushed_at TEXT
);

CREATE INDEX outbound_overflow_pending
    ON outbound_overflow (platform, channel, thread)
    WHERE flushed_at IS NULL;

-- When each counted bot post left, per conversation, so the cap survives a hub restart. Rows
-- older than the 10-minute window are deleted as new posts are counted.
CREATE TABLE outbound_sent (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    platform TEXT NOT NULL,
    channel TEXT NOT NULL,
    thread TEXT,
    sent_at TEXT NOT NULL
);

CREATE INDEX outbound_sent_conversation ON outbound_sent (platform, channel, thread, sent_at);
