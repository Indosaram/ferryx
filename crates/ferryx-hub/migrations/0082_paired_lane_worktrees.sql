-- A lane worktree a paired host created for a supervisor lane: the host it lives on. NULL is
-- this machine, so every existing row keeps its meaning.
ALTER TABLE lane_owned_worktrees ADD COLUMN host_id TEXT;
