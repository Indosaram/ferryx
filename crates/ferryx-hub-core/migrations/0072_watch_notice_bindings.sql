-- Binds a session-watch notice to the Slack message that carried it, so an owner reply in
-- that message's thread reaches the pane the notice came from instead of starting a turn in
-- the owner's DM. The row is written in the notice's own transaction; outbox_id names the
-- message until posted_from_outbox learns its Slack ts, then slack_ts names it.
CREATE TABLE IF NOT EXISTS watch_notice_bindings (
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
    slack_channel TEXT,
    slack_ts TEXT
);
CREATE INDEX IF NOT EXISTS idx_watch_notice_bindings_outbox ON watch_notice_bindings(outbox_id);
CREATE INDEX IF NOT EXISTS idx_watch_notice_bindings_thread ON watch_notice_bindings(slack_channel, slack_ts);
