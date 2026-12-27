-- Which harness kinds exist is the profile table's business (ferryx-hub-proto profiles.json), and a
-- registered harness is stored by its id, such as 'claude' or 'omp': the CHECK list of kinds goes.
-- No table references this one.
ALTER TABLE supervisor_harnesses RENAME TO _supervisor_harnesses_listed;
CREATE TABLE supervisor_harnesses (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    kind TEXT NOT NULL CHECK(length(kind) >= 1),
    command TEXT NOT NULL,
    args_json TEXT NOT NULL DEFAULT '[]',
    default_model TEXT,
    byok_provider TEXT,
    byok_env_var TEXT,
    permission_mode TEXT NOT NULL DEFAULT 'supervised' CHECK(permission_mode IN ('supervised', 'auto', 'plan', 'full_access')),
    enabled INTEGER NOT NULL DEFAULT 1,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);
INSERT INTO supervisor_harnesses
    (id, name, kind, command, args_json, default_model, byok_provider, byok_env_var,
     permission_mode, enabled, created_at, updated_at)
SELECT id, name, kind, command, args_json, default_model, byok_provider, byok_env_var,
     permission_mode, enabled, created_at, updated_at
FROM _supervisor_harnesses_listed ORDER BY rowid;
DROP TABLE _supervisor_harnesses_listed;
