-- Scheduled agent jobs run in panes (plan todo 21). Existing rows keep NULL: they ran headless.
--
-- `pane_session` is the daemon session the run's agent works in; the run id is the message request
-- id of its one turn. `pane_guard` is the pane's command guard, renewed by the next hub start.
-- `pane_state` is `open` while the run drives it, `kept` once a failed run left it for the owner
-- to read and dismiss, and `closed` once it is gone.
ALTER TABLE cron_runs ADD COLUMN pane_session TEXT;
ALTER TABLE cron_runs ADD COLUMN pane_guard TEXT;
ALTER TABLE cron_runs ADD COLUMN pane_cwd TEXT;
ALTER TABLE cron_runs ADD COLUMN pane_state TEXT
    CHECK (pane_state IS NULL OR pane_state IN ('open', 'kept', 'closed'));
CREATE INDEX idx_cron_runs_panes ON cron_runs(pane_state) WHERE pane_state IN ('open', 'kept');
