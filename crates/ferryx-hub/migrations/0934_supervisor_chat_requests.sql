-- Idempotent supervisor chat turns: the caller's requestId (one user turn per id) and the
-- machine the send came from. A repeated requestId is answered from the stored turn.

ALTER TABLE supervisor_chat_turns ADD COLUMN request_id TEXT;
ALTER TABLE supervisor_chat_turns ADD COLUMN origin_machine_id TEXT;

CREATE UNIQUE INDEX IF NOT EXISTS idx_supervisor_chat_turns_request
    ON supervisor_chat_turns (request_id)
    WHERE request_id IS NOT NULL AND role = 'user';
