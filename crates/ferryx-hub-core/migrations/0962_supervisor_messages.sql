-- Every message the supervisor's pane sessions are given, from every surface (plan todo 13). New
-- table only: no existing row changes.
--
-- One row per message request id, the key of the daemon queue row, the hub turn, the usage row and
-- any work the message ordered. States move only forward:
--   accepted -> handed -> typed -> finished | failed | uncertain | cancelled
-- with accepted -> failed | cancelled, and handed -> accepted when the daemon refused it before
-- typing anything. `uncertain` is shown to the person and never handed over again.
--
-- `joined` names the message whose turn this one shares: a steered message typed into a running
-- turn, or an internal message batched into another of its goal. It settles with that turn.
-- `post_state` follows the reply to the origin: 'none' (the surface reads the pane chat itself),
-- 'pending' (stored, not posted yet), 'posted', 'unknown' (a post whose outcome is unknown, never
-- repeated blindly), 'merged' (another message of the same turn posts to the same place).
CREATE TABLE supervisor_messages (
    request_id TEXT PRIMARY KEY,
    session TEXT NOT NULL,
    sender_kind TEXT NOT NULL CHECK (sender_kind IN ('owner', 'person', 'webhook', 'internal')),
    sender TEXT NOT NULL,
    origin_json TEXT NOT NULL,
    -- Where the reply goes, comparable across messages: one post per turn and place.
    origin_address TEXT NOT NULL,
    text TEXT NOT NULL,
    -- What was handed to the pane (the hub's block and the message): asked again by the same
    -- request id after a restart, never composed anew.
    handed_text TEXT,
    -- Whose rights an internal message runs with: the person or webhook that ordered its goal in a
    -- shared or other person's session. NULL runs it for the owner.
    run_as_kind TEXT CHECK (run_as_kind IN ('person', 'webhook')),
    run_as TEXT,
    -- Internal messages of one goal are handed over together.
    batch_key TEXT,
    state TEXT NOT NULL DEFAULT 'accepted' CHECK (state IN ('accepted', 'handed', 'typed',
        'finished', 'failed', 'uncertain', 'cancelled')),
    joined TEXT,
    -- The owner-held prompt of the pane whose wait was told to this message's origin, once.
    owner_wait TEXT,
    detail TEXT,
    result_json TEXT,
    post_state TEXT NOT NULL CHECK (post_state IN ('none', 'pending', 'posted', 'unknown',
        'merged')),
    outbox_id INTEGER,
    accepted_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now')),
    typed_at TEXT,
    settled_at TEXT,
    seq INTEGER NOT NULL
);
CREATE UNIQUE INDEX supervisor_messages_seq ON supervisor_messages (seq);
CREATE INDEX supervisor_messages_open
    ON supervisor_messages (session, state) WHERE state IN ('accepted', 'handed', 'typed');
CREATE INDEX supervisor_messages_unposted
    ON supervisor_messages (post_state) WHERE post_state = 'pending';
