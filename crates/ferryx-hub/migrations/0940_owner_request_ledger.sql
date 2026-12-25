-- An owner request is answered by a delivery, not by an attempt to post. `answer_outbox_id`
-- names the chat_outbox row that carries its answer, and the triggers below settle the request
-- from what became of that row, whichever sender posts it (the turn itself, a retry minutes
-- later, another hub process).
ALTER TABLE owner_answer_obligations ADD COLUMN answer_outbox_id INTEGER;
-- What the adapter needs to run the request's turn again (JSON); NULL when it cannot.
ALTER TABLE owner_answer_obligations ADD COLUMN resume_json TEXT;
-- Turns started for the request, and when a failed one is tried again.
ALTER TABLE owner_answer_obligations ADD COLUMN attempts INTEGER NOT NULL DEFAULT 0;
ALTER TABLE owner_answer_obligations ADD COLUMN retry_at TEXT;
CREATE INDEX owner_answer_obligations_outbox
    ON owner_answer_obligations(answer_outbox_id) WHERE answer_outbox_id IS NOT NULL;

-- chat_outbox is the one delivery ledger. A row ends delivered, cancelled, uncertain or failed;
-- nothing is retried without end and nothing is dropped without a `failed_at`.
ALTER TABLE chat_outbox ADD COLUMN send_attempts INTEGER NOT NULL DEFAULT 0;
ALTER TABLE chat_outbox ADD COLUMN send_next_at TEXT;
ALTER TABLE chat_outbox ADD COLUMN failed_at TEXT;
ALTER TABLE chat_outbox ADD COLUMN failure TEXT;
-- The session a row was first addressed to, once it was sent to the owner's own chat instead.
ALTER TABLE chat_outbox ADD COLUMN rerouted_from TEXT;
-- 1: part of a conversation with the owner. The outbound rate cap never holds it and it is not
-- mirrored back into the conversation it came from.
ALTER TABLE chat_outbox ADD COLUMN direct INTEGER NOT NULL DEFAULT 0;

-- Rows the old senders had already given up on, dated when they were queued.
UPDATE chat_outbox SET failed_at = created_at, failure = 'EXPIRED'
 WHERE delivered_at IS NULL AND cancelled_at IS NULL AND send_uncertain_at IS NULL
   AND julianday(created_at) < julianday('now', '-1 day');

CREATE TRIGGER owner_request_answer_delivered
AFTER UPDATE OF delivered_at ON chat_outbox
WHEN NEW.delivered_at IS NOT NULL AND OLD.delivered_at IS NULL
BEGIN
    UPDATE owner_answer_obligations
       SET answered_at = NEW.delivered_at, turn_status = 'answered',
           delivery_state = 'delivered', last_error = NULL
     WHERE answer_outbox_id = NEW.id AND answered_at IS NULL;
END;

CREATE TRIGGER owner_request_answer_uncertain
AFTER UPDATE OF send_uncertain_at ON chat_outbox
WHEN NEW.send_uncertain_at IS NOT NULL AND OLD.send_uncertain_at IS NULL
BEGIN
    UPDATE owner_answer_obligations
       SET delivery_state = 'uncertain', last_error = NEW.send_uncertain_error
     WHERE answer_outbox_id = NEW.id AND answered_at IS NULL;
END;

CREATE TRIGGER owner_request_answer_failed
AFTER UPDATE OF failed_at ON chat_outbox
WHEN NEW.failed_at IS NOT NULL AND OLD.failed_at IS NULL
BEGIN
    UPDATE owner_answer_obligations
       SET delivery_state = 'failed', last_error = NEW.failure
     WHERE answer_outbox_id = NEW.id AND answered_at IS NULL;
END;
