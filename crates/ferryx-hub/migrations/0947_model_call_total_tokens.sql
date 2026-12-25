-- A harness reports one total per run, not the input/output split; NULL when it reported none.
ALTER TABLE supervisor_model_calls ADD COLUMN total_tokens INTEGER;
