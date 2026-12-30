-- Why a model call failed, as a short safe text (never raw stderr or secrets); NULL when it
-- succeeded or no such text is known.
ALTER TABLE supervisor_model_calls ADD COLUMN error TEXT;
