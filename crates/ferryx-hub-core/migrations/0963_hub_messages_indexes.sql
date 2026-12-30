-- Performance indexes for hot-path `messages` queries:
-- 1. O(log N) MAX(sequence) lookups during transcript and mirror inserts.
-- 2. Sargable created_at range scans ordered by sequence (e.g. thread_replies_context).
-- 3. Per-session recent message pagination ordered by created_at DESC, id DESC.
CREATE INDEX IF NOT EXISTS idx_messages_sequence ON messages(sequence);
CREATE INDEX IF NOT EXISTS idx_messages_created_at ON messages(created_at, sequence);
CREATE INDEX IF NOT EXISTS idx_messages_session_created ON messages(session_key, created_at DESC, id DESC);
