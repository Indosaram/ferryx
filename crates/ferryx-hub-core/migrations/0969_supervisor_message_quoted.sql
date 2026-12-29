-- A message that carries words someone else wrote (a forward or share): its turn reads and
-- reports only, whoever sent it.
ALTER TABLE supervisor_messages ADD COLUMN quoted INTEGER NOT NULL DEFAULT 0;
