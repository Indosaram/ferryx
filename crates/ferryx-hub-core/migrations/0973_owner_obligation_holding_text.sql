-- The last holding line posted for an owner request: a line is posted again only when the reason
-- its message waits changes.
ALTER TABLE owner_answer_obligations ADD COLUMN holding_text TEXT;
