-- The owner message that answered a question ('<adapter>:<source message id>'), its text and the
-- option it took, recorded with the answer: a turn cut off before it admitted the goal runs again
-- and finishes the same answer. NULL for questions an older build answered.
ALTER TABLE supervisor_questions ADD COLUMN answered_by TEXT;
ALTER TABLE supervisor_questions ADD COLUMN answered_body TEXT;
ALTER TABLE supervisor_questions ADD COLUMN answered_option TEXT;

-- An answer an older build recorded without its source is opened again by the hub that runs owner
-- requests (`questions::reopen_unsourced`), not here: any process that opens the database applies
-- this file, also while the older hub still runs its turns.
