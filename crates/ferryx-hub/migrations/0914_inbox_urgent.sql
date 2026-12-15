-- An owner item due before the end of the owner's day, or naming a deadline or a payment, is
-- alerted at once instead of waiting for the digest. Triage sets it; the owner alert sweep reads it.
ALTER TABLE inbox_decisions ADD COLUMN urgent INTEGER NOT NULL DEFAULT 0;
