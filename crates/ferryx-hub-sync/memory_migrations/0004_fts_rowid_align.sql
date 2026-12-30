-- 10WH Wave 3: Align synced_memories_fts rowid with synced_memories.rowid so FTS5 deletes
-- and updates use O(log N) integer rowid seeks (VIRTUAL TABLE INDEX 0:=) instead of O(N)
-- linear scans over the UNINDEXED memory_id column.
DELETE FROM synced_memories_fts;

INSERT INTO synced_memories_fts (rowid, memory_id, content)
SELECT rowid, memory_id, content
  FROM synced_memories
 WHERE deleted = 0
   AND trim(content) <> '';
