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
