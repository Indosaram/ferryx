-- Delegated workers run in panes (plan todo 20). Existing rows keep NULL in every new column: they
-- ran on a harness thread and have no pane.
--
-- `fap_thread` keeps naming the session a run works in; for a pane run it is the daemon session.
-- `pane_launch` is the daemon spawn request id of the run's launch: repeating it answers with the
-- pane it already made. `pane_request` is the message request id whose turn result is the run's
-- current one: the run id itself, or a correction steered into the run. `pane_conversation` is the
-- provider conversation the pane's agent was in, which a later attempt on the same agent resumes.
-- `pane_guard` is the pane's command guard, renewed by the next hub start. `pane_state` is `open`
-- while the run drives it, `kept` once a failed or uncertain run left it for the owner, and
-- `closed` once it is gone.
ALTER TABLE supervisor_goal_runs ADD COLUMN pane_launch TEXT;
ALTER TABLE supervisor_goal_runs ADD COLUMN pane_request TEXT;
ALTER TABLE supervisor_goal_runs ADD COLUMN pane_conversation TEXT;
ALTER TABLE supervisor_goal_runs ADD COLUMN pane_guard TEXT;
ALTER TABLE supervisor_goal_runs ADD COLUMN pane_cwd TEXT;
ALTER TABLE supervisor_goal_runs ADD COLUMN pane_state TEXT
    CHECK (pane_state IS NULL OR pane_state IN ('open', 'kept', 'closed'));
CREATE INDEX idx_supervisor_goal_runs_panes
    ON supervisor_goal_runs(pane_state) WHERE pane_state IN ('open', 'kept');
