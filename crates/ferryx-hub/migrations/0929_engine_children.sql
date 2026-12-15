-- Every mhc engine process the hub spawns (engine_children.rs): the supervisor engine and each
-- per-turn RPC engine. generation names the hub process that spawned it; owner_pid/owner_started
-- identify that hub process, so a row whose owner is still running is never reaped. started is
-- the child's OS start-time token and command_sha256 the SHA-256 of its normalized command line:
-- a recorded pid is signalled only while both still match, never after the pid was reused.
-- program is the executable's base name, kept for log lines. A row is deleted when its child
-- exits or when a later hub generation has handled it.
CREATE TABLE IF NOT EXISTS engine_children (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    generation TEXT NOT NULL,
    owner_pid INTEGER NOT NULL,
    owner_started TEXT NOT NULL,
    pid INTEGER NOT NULL,
    pgid INTEGER NOT NULL,
    started TEXT NOT NULL,
    command_sha256 TEXT NOT NULL,
    program TEXT NOT NULL,
    recorded_at TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS engine_children_generation ON engine_children (generation);
