-- The owner message that answered a question ('<adapter>:<source message id>'), its text and the
-- option it took, recorded with the answer: a turn cut off before it admitted the goal runs again
-- and finishes the same answer. NULL for questions an older build answered.
ALTER TABLE supervisor_questions ADD COLUMN answered_by TEXT;
ALTER TABLE supervisor_questions ADD COLUMN answered_body TEXT;
ALTER TABLE supervisor_questions ADD COLUMN answered_option TEXT;

-- An older build recorded no source, so a turn this upgrade cut off between the answer and its
-- goal would be refused as stale. Its question is open again, for the turn to answer when it runs
-- again: a message of that chat, admitted before the answer, still has a turn to run and no goal,
-- and the owner's messages admitted nothing since the answer.
UPDATE supervisor_questions
   SET status = 'open', answered_at = NULL
 WHERE status = 'answered'
   AND EXISTS (
       SELECT 1 FROM owner_answer_obligations o
        WHERE (o.adapter = supervisor_questions.adapter
               OR (o.adapter IN ('desktop', 'phone')
                   AND supervisor_questions.adapter IN ('desktop', 'phone')))
          AND (o.channel_id IS NULL OR o.channel_id = supervisor_questions.channel_id)
          AND o.answered_at IS NULL AND o.resume_json IS NOT NULL AND o.retry_at IS NOT NULL
          AND o.turn_status IN ('failed', 'queued', 'running')
          AND julianday(o.admitted_at) <= julianday(supervisor_questions.answered_at)
          AND NOT EXISTS (
              SELECT 1 FROM supervisor_requests r
               WHERE r.source_adapter = o.adapter
                 AND r.source_message_id IN (
                     o.source_message_id, o.conversation_id || ':' || o.source_message_id)))
   AND NOT EXISTS (
       SELECT 1 FROM supervisor_requests r
        WHERE r.owner_principal = supervisor_questions.owner_principal
          AND julianday(r.created_at) >= julianday(supervisor_questions.answered_at));
