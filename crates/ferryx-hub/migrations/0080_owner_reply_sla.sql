-- Owner reply SLA on every surface (T5).
-- owner_answer_obligations keeps what the holding and progress lines need to read like a person
-- wrote them (the owner's language, the first 500 characters of the request), how often an
-- unanswered request already made the lead continue its turn (Cataly: at most 3), and when the
-- last 15-minute progress line went out.
ALTER TABLE owner_answer_obligations ADD COLUMN language TEXT NOT NULL DEFAULT 'ko';
ALTER TABLE owner_answer_obligations ADD COLUMN request_text TEXT NOT NULL DEFAULT '';
ALTER TABLE owner_answer_obligations ADD COLUMN continuations INTEGER NOT NULL DEFAULT 0;
ALTER TABLE owner_answer_obligations ADD COLUMN last_progress_at TEXT;
CREATE INDEX owner_answer_obligations_thread
    ON owner_answer_obligations(adapter, channel_id, thread_id, last_progress_at);
-- The model, not the hub, recommends an option of an owner question: the index it chose
-- (recommended_index, 1-based, already present) and its one-line reason.
ALTER TABLE supervisor_questions ADD COLUMN recommendation_reason TEXT;
