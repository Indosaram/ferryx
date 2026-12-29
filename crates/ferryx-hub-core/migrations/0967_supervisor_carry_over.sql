-- The carry-over into the supervisor's pane sessions (plan todo 22). New table only: no existing
-- row changes here.
--
-- The first hub start that runs pane sessions carries what the earlier supervisor left over into
-- `supervisor_messages` and the default session, in one transaction that ends by writing this row.
-- A start that finds the row carries nothing again; a start cut off before the commit left nothing
-- behind and carries everything anew. `backup` names the copy of the database taken before (the
-- one taken before the pane-session migrations, else one taken before the carry-over);
-- `report_json` lists what was carried and what was not, with the reason.
CREATE TABLE supervisor_carry_over (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    backup TEXT,
    report_json TEXT NOT NULL CHECK (json_valid(report_json)),
    finished_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now'))
);
