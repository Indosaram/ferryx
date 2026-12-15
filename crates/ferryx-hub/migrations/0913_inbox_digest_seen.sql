-- Todo 13 (hub-slack-reliability): the daily digest remembers which owner items it listed so
-- an item listed twice without change is not listed a third time.
-- digest_pending_key: the item's digest key in the digest built but not yet delivered.
-- digest_listed_key / digest_listed: the key of the last delivered listing and how many
-- delivered digests in a row listed the item with that key.
ALTER TABLE inbox_decisions ADD COLUMN digest_seen_at TEXT;
ALTER TABLE inbox_decisions ADD COLUMN digest_listed INTEGER NOT NULL DEFAULT 0;
ALTER TABLE inbox_decisions ADD COLUMN digest_listed_key TEXT;
ALTER TABLE inbox_decisions ADD COLUMN digest_pending_key TEXT;
