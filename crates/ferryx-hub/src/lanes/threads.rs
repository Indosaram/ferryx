//! Slack lane thread refs. The lane stores `slack:<channel>:<root_ts>` and a
//! status post carries the working, waiting, verifying, done, or failed emoji. A claimed done is
//! only verifying; done is shown once the claim is verified.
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
    pub const ALL: [ThreadStatus; 5] = [
        Self::Working,
        Self::Waiting,
        Self::Verifying,
        Self::Done,
        Self::Failed,
    ];

    pub fn prefix(self) -> &'static str {
        match self {
            Self::Working => "🔄 ",
            Self::Waiting => "⏸ ",
            Self::Verifying => "🔎 ",
            Self::Done => "✅ ",
            Self::Failed => "⛔ ",
        }
    }

    pub fn reaction(self) -> &'static str {
        match self {
            Self::Working => "arrows_counterclockwise",
            Self::Waiting => "double_vertical_bar",
            Self::Verifying => "mag",
            Self::Done => "white_check_mark",
            Self::Failed => "x",
        }
    }

    /// What the status means, in the owner's language.
    pub fn owner_text(self) -> String {
        let (korean, english) = match self {
            Self::Working => ("진행 중", "working"),
            Self::Waiting => ("대기 중", "waiting"),
            Self::Verifying => ("완료 보고됨, 확인 중", "reported done, verifying"),
            Self::Done => ("완료", "done"),
            Self::Failed => ("실패", "failed"),
        };
        crate::locale::text(korean, english)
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

pub const DISCORD_THREAD_NAME_MAX_CHARS: usize = 100;

pub fn strip_status_prefix(title: &str) -> &str {
    let trimmed = title.trim();
    for status in ThreadStatus::ALL {
        if let Some(rest) = trimmed.strip_prefix(status.prefix().trim_end()) {
            return rest.strip_prefix(' ').unwrap_or(rest).trim();
        }
    }
    trimmed
}

/// Discord thread titles carry the same status emoji and stop at 100 characters.
pub fn discord_thread_name(status: ThreadStatus, title: &str) -> String {
    let clean = strip_status_prefix(title);
    let base = if clean.is_empty() { "lane" } else { clean };
    let full = format!("{}{base}", status.prefix());
    full.chars().take(DISCORD_THREAD_NAME_MAX_CHARS).collect()
}

pub fn thread_status_for_lane(status: crate::lanes::state::LaneStatus) -> ThreadStatus {
    use crate::lanes::state::LaneStatus;
    match status {
        LaneStatus::Working => ThreadStatus::Working,
        LaneStatus::Queued | LaneStatus::Blocked | LaneStatus::NotDone => ThreadStatus::Waiting,
        LaneStatus::DoneClaimed => ThreadStatus::Verifying,
        LaneStatus::VerifiedDone | LaneStatus::Closed => ThreadStatus::Done,
        LaneStatus::Failed => ThreadStatus::Failed,
    }
}

pub fn starter_text(status: ThreadStatus, key: &str, title: &str) -> String {
    let title = escape(title.trim());
    let key = escape(key.trim());
    if key.is_empty() {
        format!("{}lane: {title}", status.prefix())
    } else {
        format!("{}lane {key}: {title}", status.prefix())
    }
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace("<!", "&lt;!")
        .replace("<@", "&lt;@")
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_slack_ref_parses_and_a_status_post_names_the_lane() {
        let thread = thread_ref("C0123", "1700.0001");
        assert_eq!(parse_ref(&thread), Some(("C0123", "1700.0001")));
        assert!(parse_ref("slack:nope:1").is_none());
        assert_eq!(
            starter_text(ThreadStatus::Working, "gate", "Ship <it>"),
            "🔄 lane gate: Ship &lt;it&gt;"
        );
        assert_eq!(ThreadStatus::Done.reaction(), "white_check_mark");
        assert_eq!(ThreadStatus::Waiting.reaction(), "double_vertical_bar");
        assert_eq!(
            discord_thread_name(ThreadStatus::Done, "🔄 Ship it"),
            "✅ Ship it"
        );
        let long = discord_thread_name(ThreadStatus::Working, &"x".repeat(200));
        assert_eq!(long.chars().count(), DISCORD_THREAD_NAME_MAX_CHARS);
        assert!(long.starts_with("🔄 "));
        assert_eq!(
            thread_status_for_lane(crate::lanes::state::LaneStatus::Blocked),
            ThreadStatus::Waiting
        );
    }

    #[test]
    fn a_claimed_done_is_verifying_and_only_a_verified_lane_is_done() {
        use crate::lanes::state::LaneStatus;
        let shown: Vec<_> = LaneStatus::ALL
            .into_iter()
            .map(|status| (status, thread_status_for_lane(status)))
            .collect();
        assert_eq!(
            shown,
            vec![
                (LaneStatus::Queued, ThreadStatus::Waiting),
                (LaneStatus::Working, ThreadStatus::Working),
                (LaneStatus::Blocked, ThreadStatus::Waiting),
                (LaneStatus::DoneClaimed, ThreadStatus::Verifying),
                (LaneStatus::NotDone, ThreadStatus::Waiting),
                (LaneStatus::VerifiedDone, ThreadStatus::Done),
                (LaneStatus::Closed, ThreadStatus::Done),
                (LaneStatus::Failed, ThreadStatus::Failed),
            ]
        );
        assert_eq!(ThreadStatus::Verifying.prefix(), "🔎 ");
        assert_eq!(ThreadStatus::Verifying.reaction(), "mag");
        assert_eq!(ThreadStatus::Verifying.owner_text(), "완료 보고됨, 확인 중");
        assert_eq!(ThreadStatus::Failed.prefix(), "⛔ ");
        assert_eq!(ThreadStatus::Failed.reaction(), "x");
        assert_eq!(
            crate::locale::with(crate::locale::OwnerLocale::english_utc(), || {
                ThreadStatus::Verifying.owner_text()
            }),
            "reported done, verifying"
        );
        // A Discord title moves between every pair of statuses without stacking emoji.
        for from in ThreadStatus::ALL {
            for to in ThreadStatus::ALL {
                let renamed = discord_thread_name(to, &discord_thread_name(from, "Ship it"));
                assert_eq!(
                    renamed,
                    format!("{}Ship it", to.prefix()),
                    "{from:?} -> {to:?}"
                );
            }
        }
        assert_eq!(
            discord_thread_name(ThreadStatus::Verifying, "✅ Ship it"),
            "🔎 Ship it"
        );
    }

    #[tokio::test]
    async fn a_binding_and_a_thread_ref_are_stored() {
        let pool = crate::storage::memory().await.unwrap();
        sqlx::query(
            "INSERT INTO lanes(key, title, lead_session_key, cwd, session_key, status, done_signals, last_activity_at) VALUES('gate','Gate','meta','/tmp','meta','queued','[]','2026-10-21T00:00:00Z')",
        )
        .execute(&pool)
        .await
        .unwrap();
        let thread = thread_ref("C0123", "1700.0001");
        remember_thread_ref(&pool, "gate", &thread).await.unwrap();
        bind_lane_thread(&pool, "gate", "B1").await.unwrap();
        let stored: String =
            sqlx::query_scalar("SELECT thread_channel_id FROM lanes WHERE key = 'gate'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(stored, thread);
        let bot: String =
            sqlx::query_scalar("SELECT bot_id FROM lane_thread_bindings WHERE lane_key = 'gate'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(bot, "B1");
    }
}
