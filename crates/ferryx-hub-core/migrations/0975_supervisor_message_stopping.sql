-- When Stop reached a message whose turn has not ended yet: its row reads "stopping" until the
-- turn is confirmed stopped (then the message is cancelled).
ALTER TABLE supervisor_messages ADD COLUMN stopping_at TEXT;
