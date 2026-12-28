-- The harness and effort the owner picked for a chat; model_override holds the model.
ALTER TABLE supervisor_chat_threads ADD COLUMN core_harness TEXT;
ALTER TABLE supervisor_chat_threads ADD COLUMN effort_override TEXT;
