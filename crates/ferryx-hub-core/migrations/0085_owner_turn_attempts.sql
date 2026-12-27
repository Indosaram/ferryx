-- The hub's retry ladder for one unsupervised owner turn (chat/slack_turn.rs schedule_resume_for).
-- attempt: how many resumes the hub has queued for the turn (5 at most); next_at: when the last
-- one is released; failure: the error that queued it. state: 'pending' while a resume is owed,
-- 'answered' once a resume posted the answer, 'exhausted' when the fifth resume failed too, and
-- 'ambiguous' when an attempt ended with an unknown, possibly side-effecting outcome that is
-- never replayed unless the owner presses the retry card. A supervised turn never has a row:
-- the supervisor obligations loop answers it.
CREATE TABLE IF NOT EXISTS owner_turn_attempts (
    owner_turn TEXT NOT NULL,
    session_key TEXT NOT NULL,
    attempt INTEGER NOT NULL,
    failure TEXT,
    next_at TEXT,
    state TEXT NOT NULL CHECK (state IN ('pending', 'answered', 'exhausted', 'ambiguous')),
    PRIMARY KEY (session_key, owner_turn)
);
