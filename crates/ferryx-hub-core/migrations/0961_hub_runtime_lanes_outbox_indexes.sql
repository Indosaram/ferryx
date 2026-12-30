-- 10WH Wave 3 SQLite indexes for hub runtime, policy, lanes, and chat hot paths.
-- Avoids any overlap with 0960_hub_sqlite_indexes_and_fts5.sql (inbox/memory tables).
-- All indexes are purely additive B-tree/partial indexes on raw columns (no bare julianday()).

-- Win #1: Eliminate O(P x N) delivery_obligations x chat_outbox scans in owner_alert::reconcile
-- and repair_orphaned_obligations, plus hot chat_outbox Slack receipt and dedupe lookups.
CREATE INDEX IF NOT EXISTS idx_delivery_obligations_pending
    ON delivery_obligations(id)
    WHERE state = 'pending';

CREATE INDEX IF NOT EXISTS idx_delivery_obligations_report_id
    ON delivery_obligations(report_id)
    WHERE report_id IS NOT NULL;

CREATE INDEX IF NOT EXISTS idx_report_delivery_parts_report
    ON report_delivery_parts(report_id, outbox_id);

CREATE INDEX IF NOT EXISTS idx_report_digest_pending_report
    ON report_digest_pending(report_id);

CREATE INDEX IF NOT EXISTS idx_chat_outbox_slack_posted
    ON chat_outbox(platform, posted_channel, posted_ts)
    WHERE posted_ts IS NOT NULL;

CREATE INDEX IF NOT EXISTS idx_chat_outbox_session_created
    ON chat_outbox(session_key, created_at DESC)
    WHERE cancelled_at IS NULL;

CREATE INDEX IF NOT EXISTS idx_chat_outbox_text_live
    ON chat_outbox(text)
    WHERE delivered_at IS NOT NULL OR cancelled_at IS NULL;

-- Win #2: Covering indexes for supervisor_model_calls role_health::role() / failed_since().
CREATE INDEX IF NOT EXISTS idx_supervisor_model_calls_role_created
    ON supervisor_model_calls(role, created_at DESC, id DESC, outcome);

CREATE INDEX IF NOT EXISTS idx_supervisor_model_calls_role_ok_created
    ON supervisor_model_calls(role, created_at DESC, id DESC)
    WHERE outcome = 'ok';

-- Win #3: Eliminate 5s lane_events guest-resume scans and zero-index lane_transcript scans.
CREATE INDEX IF NOT EXISTS idx_lane_events_guest_resume
    ON lane_events(kind, delivery_reason, release_at, id)
    WHERE kind = 'owner_reply_failed' AND delivery_reason = 'guest_resume_pending';

CREATE INDEX IF NOT EXISTS idx_lane_events_lane_kind
    ON lane_events(lane_key, kind);

CREATE INDEX IF NOT EXISTS idx_lane_transcript_lane_id
    ON lane_transcript(lane_key, id DESC);

CREATE INDEX IF NOT EXISTS idx_lane_transcript_lane_role
    ON lane_transcript(lane_key, role);

-- Win #5: Eliminate 30s action_proposals sweep, per-message outbound_sent prune, and Slack session scans.
CREATE INDEX IF NOT EXISTS idx_action_proposals_active
    ON action_proposals(state, id)
    WHERE state IN ('pending', 'approved', 'auto_allowed');

CREATE INDEX IF NOT EXISTS idx_outbound_sent_at
    ON outbound_sent(sent_at);

CREATE INDEX IF NOT EXISTS idx_sessions_platform_channel_thread
    ON sessions(platform, channel_id, thread_id);
