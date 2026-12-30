-- What a message to a pane session points at, as its surface saw it: the question its client
-- named or the post it replies to. Its turn binds the question it answers from here.
CREATE TABLE supervisor_message_references (
    request_id TEXT PRIMARY KEY,
    question_id TEXT,
    message_id TEXT,
    CHECK ((question_id IS NULL) <> (message_id IS NULL))
);
