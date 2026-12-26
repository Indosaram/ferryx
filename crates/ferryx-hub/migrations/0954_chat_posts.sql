-- Every message the supervisor put in a messenger, whoever wrote it, recorded by the function that
-- posted it. asks_json lists the questions the message shows: a reply to it answers one of them.
CREATE TABLE chat_posts (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    platform TEXT NOT NULL,
    channel_id TEXT NOT NULL,
    thread_id TEXT,
    -- NULL for a post the messenger returned no id for (a file).
    message_id TEXT,
    posted_at TEXT NOT NULL,
    asks_json TEXT NOT NULL DEFAULT '[]',
    UNIQUE(platform, channel_id, message_id)
);

-- The questions a queued message shows, decided when it is queued. NULL: those its text asks.
ALTER TABLE chat_outbox ADD COLUMN asks_json TEXT;

-- The question an owner message is for, noted before its turn runs: when the hub gives the message
-- up, the notice that asks to send it again shows that question.
ALTER TABLE owner_answer_obligations ADD COLUMN answers_question TEXT;
