-- App chat is answered by the supervisor, whatever harness it runs on: its profile always exists,
-- and a chat the app opened on "the first available harness" continues with the supervisor. A
-- thread a webhook feeds, a delegated child thread and one on an owner's own command keep theirs.
INSERT INTO supervisor_harnesses (id, name, kind, command, created_at, updated_at)
SELECT CASE WHEN EXISTS (SELECT 1 FROM supervisor_harnesses WHERE id = 'mhc')
            THEN 'supervisor-core' ELSE 'mhc' END,
       'Supervisor', 'mhc', 'mhc',
       strftime('%Y-%m-%dT%H:%M:%SZ', 'now'), strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
 WHERE NOT EXISTS (SELECT 1 FROM supervisor_harnesses WHERE kind = 'mhc');

UPDATE supervisor_harnesses SET enabled = 1 WHERE kind = 'mhc';

UPDATE supervisor_chat_threads
   SET harness_id = (SELECT id FROM supervisor_harnesses WHERE kind = 'mhc'
                      ORDER BY created_at, id LIMIT 1),
       model_override = NULL
 WHERE parent_thread_id IS NULL
   AND harness_id IN (SELECT id FROM supervisor_harnesses WHERE kind NOT IN ('mhc', 'custom'))
   AND thread_id NOT IN (SELECT target_id FROM inbound_webhooks
                          WHERE target_kind = 'supervisor_thread');
