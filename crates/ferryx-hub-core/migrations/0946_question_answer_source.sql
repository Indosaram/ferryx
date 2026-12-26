-- The owner message that answered a question ('<adapter>:<source message id>'), its text and the
-- option it took, recorded with the answer: a turn cut off before it admitted the goal runs again
-- and finishes the same answer. NULL for questions answered before this migration.
ALTER TABLE supervisor_questions ADD COLUMN answered_by TEXT;
ALTER TABLE supervisor_questions ADD COLUMN answered_body TEXT;
ALTER TABLE supervisor_questions ADD COLUMN answered_option TEXT;
