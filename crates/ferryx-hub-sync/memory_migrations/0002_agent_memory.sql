-- Memory of the agent harnesses on this machine (mhc first), exchanged only inside one bot group.
-- See `sync::agent_memory`. A row is one version of the memory (group_id, harness, identity_key,
-- kind, row_key). A version is identified by its content hash and whether it is the tombstone of
-- that content; exactly one version of a memory is its head, and versions written concurrently
-- with the head stay beside it (conflict = 1) until a later version names them as its ancestors.
CREATE TABLE IF NOT EXISTS agent_memory (
    group_id TEXT NOT NULL,
    harness TEXT NOT NULL,
    identity_key TEXT NOT NULL,
    kind TEXT NOT NULL,
    row_key TEXT NOT NULL,
    content_sha256 TEXT NOT NULL,
    deleted INTEGER NOT NULL DEFAULT 0,
    content TEXT NOT NULL,
    parent_sha256 TEXT,
    -- JSON array of the versions this one replaces ({contentSha256, deleted, hlc}), across every
    -- machine it passed.
    supersedes TEXT NOT NULL DEFAULT '[]',
    origin_machine TEXT NOT NULL,
    hlc TEXT NOT NULL,
    conflict INTEGER NOT NULL DEFAULT 0,
    -- Whether the local harness was handed this version: 'pending' (not yet), 'offered' (it was,
    -- or it wrote it), 'refused' or 'declined' (refused until the harness is set up differently). What it holds is in agent_memory_local.
    local_state TEXT NOT NULL CHECK(local_state IN ('pending', 'offered', 'refused', 'declined')),
    revision INTEGER NOT NULL,
    received_from TEXT,
    PRIMARY KEY (group_id, harness, identity_key, kind, row_key, content_sha256, deleted)
);

CREATE UNIQUE INDEX IF NOT EXISTS idx_agent_memory_head
    ON agent_memory(group_id, harness, identity_key, kind, row_key) WHERE conflict = 0;

CREATE UNIQUE INDEX IF NOT EXISTS idx_agent_memory_revision
    ON agent_memory(revision ASC);

-- What the local harness has of a memory: the hash of its content (NULL: none) and, as a JSON array
-- like supersedes, the versions that content contains. Only those are ancestors of its next export.
CREATE TABLE IF NOT EXISTS agent_memory_local (
    group_id TEXT NOT NULL,
    harness TEXT NOT NULL,
    identity_key TEXT NOT NULL,
    kind TEXT NOT NULL,
    row_key TEXT NOT NULL,
    holds_sha256 TEXT,
    contained TEXT NOT NULL,
    PRIMARY KEY (group_id, harness, identity_key, kind, row_key)
);

-- Versions a stored version replaced, so an older copy that arrives late is recognized. `hlc` is
-- that of the latest replaced version with this content.
CREATE TABLE IF NOT EXISTS agent_memory_lineage (
    group_id TEXT NOT NULL,
    harness TEXT NOT NULL,
    identity_key TEXT NOT NULL,
    kind TEXT NOT NULL,
    row_key TEXT NOT NULL,
    content_sha256 TEXT NOT NULL,
    deleted INTEGER NOT NULL,
    hlc TEXT NOT NULL,
    PRIMARY KEY (group_id, harness, identity_key, kind, row_key, content_sha256, deleted)
);

-- Local memories that were on this machine under another group: never exchanged in this one.
CREATE TABLE IF NOT EXISTS agent_memory_withheld (
    group_id TEXT NOT NULL,
    harness TEXT NOT NULL,
    identity_key TEXT NOT NULL,
    kind TEXT NOT NULL,
    row_key TEXT NOT NULL,
    PRIMARY KEY (group_id, harness, identity_key, kind, row_key)
);

-- Where the next export of an identity resumes. `epoch` orders the groups of this machine by who
-- exported the identity last.
CREATE TABLE IF NOT EXISTS agent_memory_exports (
    group_id TEXT NOT NULL,
    harness TEXT NOT NULL,
    identity_key TEXT NOT NULL,
    cursor TEXT NOT NULL,
    epoch INTEGER NOT NULL,
    PRIMARY KEY (group_id, harness, identity_key)
);

-- Exchange cursors per peer and harness. `supported` is what the peer's last answer listed.
CREATE TABLE IF NOT EXISTS agent_memory_peers (
    group_id TEXT NOT NULL,
    peer_machine_id TEXT NOT NULL,
    harness TEXT NOT NULL,
    pulled_through INTEGER NOT NULL DEFAULT 0,
    pushed_through INTEGER NOT NULL DEFAULT 0,
    supported INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (group_id, peer_machine_id, harness)
);
