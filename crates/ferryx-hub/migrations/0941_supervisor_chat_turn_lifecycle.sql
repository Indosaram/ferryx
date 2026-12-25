ALTER TABLE supervisor_chat_turns
    ADD COLUMN harness_id TEXT;
ALTER TABLE supervisor_chat_turns
    ADD COLUMN failure_note INTEGER NOT NULL DEFAULT 0 CHECK (failure_note IN (0, 1));
ALTER TABLE supervisor_chat_turns
    ADD COLUMN timeout_secs INTEGER;
ALTER TABLE supervisor_chat_turns
    ADD COLUMN tool_calls_json TEXT;
CREATE INDEX IF NOT EXISTS idx_supervisor_chat_turns_running_harness
    ON supervisor_chat_turns (harness_id)
    WHERE status = 'running' AND harness_id IS NOT NULL;
