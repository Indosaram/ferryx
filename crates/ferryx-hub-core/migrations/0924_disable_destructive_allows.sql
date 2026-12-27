-- Todo 24 (hub-slack-reliability-20261214): destructive and external actions (logout, account
-- signup/creation/deletion, publish or public post, sends to third parties, payments, killing
-- many processes, overwriting a public resource, forced git push) are approved by the owner one
-- time at a time. Allowlist rows stored for them before this rule are kept for the record but
-- disabled. The hub also ignores any such row at lookup time (ledger::is_allowed), which covers
-- the shapes this text match cannot see.
ALTER TABLE approval_allowlist ADD COLUMN disabled_at TEXT;

UPDATE approval_allowlist
SET disabled_at = CURRENT_TIMESTAMP
WHERE disabled_at IS NULL
  AND (
    pattern_key LIKE 'spend:%'
    OR pattern_key LIKE 'external_send:%'
    OR pattern_key LIKE '%logout%'
    OR pattern_key LIKE '%log_out%'
    OR pattern_key LIKE '%signout%'
    OR pattern_key LIKE '%sign_out%'
    OR pattern_key LIKE '%signup%'
    OR pattern_key LIKE '%sign_up%'
    OR pattern_key LIKE '%publish%'
    OR pattern_key LIKE '%tweet%'
    OR pattern_key LIKE '%pkill%'
    OR pattern_key LIKE '%killall%'
    OR pattern_key LIKE '%push --force%'
    OR pattern_key LIKE '%push -f%'
    OR pattern_key LIKE '%--clobber%'
    OR pattern_key LIKE '%docker push%'
    OR (
      pattern_key LIKE '%account%'
      AND (
        pattern_key LIKE '%create%'
        OR pattern_key LIKE '%delete%'
        OR pattern_key LIKE '%remove%'
        OR pattern_key LIKE '%close%'
        OR pattern_key LIKE '%deactivate%'
        OR pattern_key LIKE '%register%'
      )
    )
  );
