//! Slack lane thread refs. The lane stores `slack:<channel>:<root_ts>`; an owner line about a
//! lane opens with its status emoji ([`ThreadStatus::prefix`]).
use sqlx::SqlitePool;

use crate::error::Result;
use crate::storage::now_rfc3339;

pub const REF_PREFIX: &str = "slack:";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThreadStatus {
    Working,
    Waiting,
    /// The lane claimed done and the claim is not verified yet.
    Verifying,
    Done,
    Failed,
}

impl ThreadStatus {
    pub fn prefix(self) -> &'static str {
        match self {
            Self::Working => "🔄 ",
            Self::Waiting => "⏸ ",
            Self::Verifying => "🔎 ",
            Self::Done => "✅ ",
            Self::Failed => "⛔ ",
        }
    }
}

pub fn thread_ref(channel: &str, thread_ts: &str) -> String {
    format!("{REF_PREFIX}{channel}:{thread_ts}")
}

pub fn parse_ref(thread: &str) -> Option<(&str, &str)> {
    let (channel, ts) = thread.strip_prefix(REF_PREFIX)?.split_once(':')?;
    (is_channel_id(channel)
        && !ts.is_empty()
        && ts.bytes().all(|byte| byte.is_ascii_digit() || byte == b'.'))
    .then_some((channel, ts))
}

fn is_channel_id(id: &str) -> bool {
    id.len() >= 2
        && matches!(id.as_bytes()[0], b'C' | b'G' | b'D')
        && id
            .bytes()
            .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit())
}

pub async fn bind_lane_thread(pool: &SqlitePool, lane_key: &str, bot_id: &str) -> Result<()> {
    sqlx::query(
        "INSERT INTO lane_thread_bindings(lane_key, bot_id, bound_at) VALUES(?,?,?)
         ON CONFLICT(lane_key) DO UPDATE SET bot_id = excluded.bot_id, bound_at = excluded.bound_at",
    )
    .bind(lane_key)
    .bind(bot_id)
    .bind(now_rfc3339())
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn remember_thread_ref(pool: &SqlitePool, lane_key: &str, thread: &str) -> Result<()> {
    sqlx::query("UPDATE lanes SET thread_channel_id = ? WHERE key = ?")
        .bind(thread)
        .bind(lane_key)
        .execute(pool)
        .await?;
    Ok(())
}
