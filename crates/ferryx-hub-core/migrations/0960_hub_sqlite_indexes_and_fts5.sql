-- 10WH SQLite indexing & FTS5 recall overhaul for hub.sqlite:
-- 1. Composite & expression indexes on inbox_decisions and inbox_items to eliminate O(N^2)
--    correlated subquery scans in reconcile_owner_threads, digest_owner_rows, earlier_in_thread,
--    supersede_in_thread, classify_pending, and settle_digest_items while preserving mixed
--    timezone-offset ordering via julianday(received_at).
-- 2. Partial covering index + external-content FTS5 virtual table and sync triggers on
--    supervisor_memory to eliminate full-table scans in owner_memory::relevant().

CREATE INDEX IF NOT EXISTS idx_inbox_decisions_status_class
    ON inbox_decisions(status, class, item_id);

CREATE INDEX IF NOT EXISTS idx_inbox_items_source_thread_received_jd
    ON inbox_items(
        source,
        thread_ref,
        CASE WHEN lower(trim(received_at)) = 'now' THEN NULL ELSE julianday(received_at) END,
        id
    );

CREATE INDEX IF NOT EXISTS idx_inbox_items_received_jd
    ON inbox_items(
        CASE WHEN lower(trim(received_at)) = 'now' THEN NULL ELSE julianday(received_at) END,
        id
    );

CREATE INDEX IF NOT EXISTS idx_supervisor_memory_owner_kind
    ON supervisor_memory(kind)
    WHERE kind NOT IN ('lesson', 'note');

CREATE VIRTUAL TABLE IF NOT EXISTS supervisor_memory_fts USING fts5(
    text,
    keywords,
    content='supervisor_memory',
    content_rowid='rowid',
    tokenize='unicode61 remove_diacritics 0'
);

CREATE TRIGGER IF NOT EXISTS supervisor_memory_fts_ai
    AFTER INSERT ON supervisor_memory
BEGIN
    INSERT INTO supervisor_memory_fts(rowid, text, keywords)
    VALUES (new.rowid, new.text, new.keywords);
END;

CREATE TRIGGER IF NOT EXISTS supervisor_memory_fts_ad
    AFTER DELETE ON supervisor_memory
BEGIN
    INSERT INTO supervisor_memory_fts(supervisor_memory_fts, rowid, text, keywords)
    VALUES ('delete', old.rowid, old.text, old.keywords);
END;

CREATE TRIGGER IF NOT EXISTS supervisor_memory_fts_au
    AFTER UPDATE OF text, keywords ON supervisor_memory
BEGIN
    INSERT INTO supervisor_memory_fts(supervisor_memory_fts, rowid, text, keywords)
    VALUES ('delete', old.rowid, old.text, old.keywords);
    INSERT INTO supervisor_memory_fts(rowid, text, keywords)
    VALUES (new.rowid, new.text, new.keywords);
END;

INSERT INTO supervisor_memory_fts(supervisor_memory_fts) VALUES('rebuild');
