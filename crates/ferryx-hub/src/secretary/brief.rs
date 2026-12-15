//! The morning brief and the away digest: assembled deterministically from the hub's own tables
//! and the connected calendars. At most one model call may rephrase the result
//! ([`BriefPhraser`]); without one, or when it fails, the assembled text is what is sent.
use async_trait::async_trait;
use chrono::{DateTime, NaiveTime, TimeDelta, TimeZone, Utc};
use chrono_tz::Tz;
use sqlx::SqlitePool;

use super::watch::Probe;
use crate::error::Result;

/// Which digest is being assembled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BriefKind {
    /// The morning brief: today's whole calendar.
    Morning,
    /// The owner came back after `away` of silence: the rest of today, and what moved since.
    Away { since: DateTime<Utc> },
}

/// Everything a brief says, gathered before any wording.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BriefFacts {
    pub events: Vec<String>,
    /// Calendars that could not be read, or `None` when no calendar is connected at all.
    pub calendar_problems: Option<Vec<String>>,
    pub goals: Vec<String>,
    pub questions: Vec<String>,
    pub cron: Vec<String>,
    pub mail: Vec<String>,
    pub prs: Vec<String>,
}

/// Rephrases an assembled brief with one model call. `None` keeps the assembled text.
#[async_trait]
pub trait BriefPhraser: Send + Sync {
    async fn phrase(&self, assembled: &str) -> Option<String>;
}

/// A [`BriefPhraser`] over the hub's model: one call, the assembled text on any failure.
pub struct ModelPhraser(pub std::sync::Arc<dyn crate::lanes::kibitzer::ModelTurn>);

#[async_trait]
impl BriefPhraser for ModelPhraser {
    async fn phrase(&self, assembled: &str) -> Option<String> {
        let prompt = format!(
            "Rewrite this brief for the owner to read on a phone. Keep every fact, add none, keep \
             its language and its line-per-item layout. Reply with the brief only.\n\n{assembled}"
        );
        match self.0.complete(&prompt).await {
            Ok(text) if !text.trim().is_empty() && text.len() <= assembled.len() * 2 => {
                Some(text.trim().to_owned())
            }
            Ok(_) => None,
            Err(error) => {
                tracing::warn!(%error, "brief phrasing failed; the assembled brief is sent");
                None
            }
        }
    }
}

const MAX_LINES: usize = 8;

fn state_word(state: &str) -> String {
    crate::locale::text(
        match state {
            "ready" | "dispatching" => "시작 대기",
            "running" | "waiting_children" | "waiting_event" | "verifying" => "진행 중",
            "awaiting_owner" => "답변 필요",
            "paused" => "일시정지",
            "degraded" => "실패",
            "delivery_uncertain" => "전달 불확실",
            other => other,
        },
        &state.replace('_', " "),
    )
}

/// The calendar window of `kind` at `now` in `tz`: the whole local day for the morning, the
/// rest of it when the owner comes back.
pub fn calendar_window(kind: BriefKind, now: DateTime<Utc>, tz: Tz) -> ferryx_calendar::TimeWindow {
    let local = now.with_timezone(&tz).date_naive();
    let midnight = |date: chrono::NaiveDate| {
        tz.from_local_datetime(&date.and_time(NaiveTime::MIN))
            .earliest()
            .map(|at| at.with_timezone(&Utc))
            .unwrap_or(now)
    };
    let start = midnight(local);
    let end = local
        .succ_opt()
        .map(midnight)
        .unwrap_or(now + TimeDelta::days(1));
    match kind {
        BriefKind::Morning => ferryx_calendar::TimeWindow { start, end },
        BriefKind::Away { .. } => ferryx_calendar::TimeWindow { start: now, end },
    }
}

/// Gathers the facts of a brief of `kind` at `now`.
pub async fn gather(
    pool: &SqlitePool,
    kind: BriefKind,
    now: DateTime<Utc>,
    tz: Tz,
    calendar: Option<&ferryx_calendar::Registry>,
    probe: &dyn Probe,
) -> Result<BriefFacts> {
    let mut facts = BriefFacts::default();
    if let Some(calendar) = calendar {
        let window = calendar_window(kind, now, tz);
        // An unreadable registry counts as connected, so its failure reaches the brief.
        let connected = calendar
            .connections()
            .map_or(true, |connections| !connections.is_empty());
        if connected {
            let read = calendar.events_in(&window).await;
            facts.events = read
                .events
                .iter()
                .map(|event| {
                    if event.all_day {
                        format!("{} {}", crate::locale::text("종일", "all day"), event.title)
                    } else {
                        format!(
                            "{}–{} {}",
                            event.start.with_timezone(&tz).format("%H:%M"),
                            event.end.with_timezone(&tz).format("%H:%M"),
                            event.title
                        )
                    }
                })
                .collect();
            facts.calendar_problems = Some(
                read.failures
                    .iter()
                    .map(|(connection_id, error)| format!("{connection_id}: {error}"))
                    .collect(),
            );
        }
    }
    // Open goals; for the away digest only those that moved while the owner was away, plus
    // every goal that waits on him.
    let goals: Vec<(String, String, Option<String>, String, String)> = sqlx::query_as(
        "SELECT COALESCE(l.title, g.goal_id), g.run_state, g.state_detail, g.updated_at, g.goal_id
           FROM supervisor_goals g LEFT JOIN lanes l ON l.key = g.lane_key
          WHERE g.run_state NOT IN ('completed','cancelled')
          ORDER BY g.updated_at DESC LIMIT 30",
    )
    .fetch_all(pool)
    .await?;
    for (title, state, detail, updated_at, goal_id) in goals {
        if let BriefKind::Away { since } = kind {
            let moved = super::tools::unstamp(&updated_at).is_some_and(|at| at > since);
            if !moved && state != "awaiting_owner" {
                continue;
            }
        }
        // A launch hold is waiting on setup or failed, with its reason; never running.
        let hold = match detail.as_deref().filter(|_| state == "degraded") {
            Some(held) => crate::supervisor::current_launch_hold(pool, &goal_id, held)
                .await
                .map_err(|error| crate::error::HubError::message(error.to_string()))?,
            None => None,
        };
        let line = if let Some(hold) = hold {
            format!("{title}: {}", truncate(&hold.owner_line(), 140))
        } else {
            let detail = detail
                .map(|detail| detail.lines().next().unwrap_or("").trim().to_owned())
                .filter(|detail| !detail.is_empty())
                .map(|detail| format!(" — {}", truncate(&detail, 120)))
                .unwrap_or_default();
            format!("{title}: {}{detail}", state_word(&state))
        };
        if state == "awaiting_owner" {
            facts.questions.push(line);
        } else {
            facts.goals.push(line);
        }
    }
    let questions: Vec<(String, String)> = sqlx::query_as(
        "SELECT missing, draft_json FROM supervisor_questions WHERE status = 'open'
          ORDER BY created_at DESC LIMIT 10",
    )
    .fetch_all(pool)
    .await?;
    for (missing, draft) in questions {
        let title = serde_json::from_str::<serde_json::Value>(&draft)
            .ok()
            .and_then(|draft| {
                draft
                    .get("title")
                    .and_then(|title| title.as_str().map(str::to_owned))
            })
            .unwrap_or_default();
        facts.questions.push(crate::locale::text(
            &format!(
                "{title}: 어느 {} 에서 할지 골라 주세요",
                if missing == "host" {
                    "호스트"
                } else {
                    "프로젝트"
                }
            ),
            &format!("{title}: pick the {missing}"),
        ));
    }
    let cron: Vec<(String, String, i64, i64)> = sqlx::query_as(
        "SELECT id, payload_json, enabled, consecutive_failures FROM scheduled_jobs
          WHERE enabled = 0 OR consecutive_failures > 0 ORDER BY updated_at DESC LIMIT 10",
    )
    .fetch_all(pool)
    .await?;
    for (id, payload, enabled, failures) in cron {
        let name = serde_json::from_str::<serde_json::Value>(&payload)
            .ok()
            .and_then(|payload| {
                payload
                    .get("name")
                    .and_then(|name| name.as_str().map(str::to_owned))
            })
            .unwrap_or(id);
        facts.cron.push(if enabled == 0 {
            crate::locale::text(&format!("{name}: 꺼짐"), &format!("{name}: paused"))
        } else {
            crate::locale::text(
                &format!("{name}: {failures}회 연속 실패"),
                &format!("{name}: failed {failures} times in a row"),
            )
        });
    }
    let failed_jobs: Vec<String> = sqlx::query_scalar(
        "SELECT title FROM secretary_jobs WHERE state = 'failed' AND updated_at >= ?
          ORDER BY updated_at DESC LIMIT 5",
    )
    .bind(super::tools::stamp(now - TimeDelta::days(1)))
    .fetch_all(pool)
    .await?;
    for title in failed_jobs {
        facts.cron.push(crate::locale::text(
            &format!("{title}: 감시 실패"),
            &format!("{title}: watch failed"),
        ));
    }
    let since = match kind {
        BriefKind::Away { since } => since,
        BriefKind::Morning => now - TimeDelta::days(1),
    };
    let mail: Vec<(Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT i.author, i.title FROM inbox_items i JOIN inbox_decisions d ON d.item_id = i.id
          WHERE i.source = 'mail' AND d.class = 'owner' AND d.status IN ('open','proposed')
            AND i.collected_at >= ?
          ORDER BY i.received_at DESC LIMIT 10",
    )
    .bind(since.to_rfc3339())
    .fetch_all(pool)
    .await?;
    facts.mail = mail
        .into_iter()
        .map(|(author, title)| {
            format!(
                "{} — {}",
                author.unwrap_or_default().trim(),
                title.unwrap_or_default().trim()
            )
        })
        .collect();
    let prs: Vec<(String, i64, String)> = sqlx::query_as(
        "SELECT repo, pr_number, title FROM lane_pull_requests WHERE state = 'open'
          ORDER BY observed_at DESC LIMIT 10",
    )
    .fetch_all(pool)
    .await?;
    facts.prs = prs
        .into_iter()
        .map(|(repo, number, title)| format!("{title} ({repo}#{number})"))
        .collect();
    match probe.review_requests().await {
        Ok(reviews) => {
            for review in reviews {
                if !facts.prs.contains(&review) {
                    facts.prs.push(review);
                }
            }
        }
        Err(error) => tracing::debug!(%error, "review requests were not read for the brief"),
    }
    Ok(facts)
}

fn truncate(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let mut cut: String = text.chars().take(max.saturating_sub(1)).collect();
    cut.push('…');
    cut
}

fn section(out: &mut Vec<String>, heading: &str, lines: &[String]) {
    if lines.is_empty() {
        return;
    }
    out.push(format!("{heading} ({})", lines.len()));
    for line in lines.iter().take(MAX_LINES) {
        out.push(format!("- {line}"));
    }
    if lines.len() > MAX_LINES {
        out.push(crate::locale::text(
            &format!("- 외 {}건", lines.len() - MAX_LINES),
            &format!("- and {} more", lines.len() - MAX_LINES),
        ));
    }
}

fn away_span(since: DateTime<Utc>, now: DateTime<Utc>) -> String {
    let minutes = (now - since).num_minutes().max(0);
    let (hours, minutes) = (minutes / 60, minutes % 60);
    crate::locale::text(
        &format!("{hours}시간 {minutes}분"),
        &format!("{hours}h {minutes}m"),
    )
}

/// The brief text. Deterministic: the same facts always read the same.
pub fn render(kind: BriefKind, facts: &BriefFacts, now: DateTime<Utc>, tz: Tz) -> String {
    let local = now.with_timezone(&tz);
    let mut out = Vec::new();
    out.push(match kind {
        BriefKind::Morning => crate::locale::text(
            &format!("아침 브리핑 — {}", local.format("%m/%d (%a)")),
            &format!("Morning brief — {}", local.format("%a %b %-d")),
        ),
        BriefKind::Away { since } => crate::locale::text(
            &format!("자리 비운 동안 ({}) 정리", away_span(since, now)),
            &format!("While you were away ({})", away_span(since, now)),
        ),
    });
    let today = crate::locale::text("오늘 일정", "Today");
    match &facts.calendar_problems {
        None => out.push(crate::locale::text(
            "오늘 일정: 연결된 캘린더 없음 (ferryx-cli calendar connect)",
            "Today: no calendar connected (ferryx-cli calendar connect)",
        )),
        Some(problems) => {
            if facts.events.is_empty() {
                out.push(crate::locale::text(
                    &format!("{today}: 일정 없음"),
                    &format!("{today}: nothing scheduled"),
                ));
            } else {
                section(&mut out, &today, &facts.events);
            }
            for problem in problems {
                out.push(crate::locale::text(
                    &format!("- (읽지 못한 캘린더: {problem})"),
                    &format!("- (calendar not read: {problem})"),
                ));
            }
        }
    }
    section(
        &mut out,
        &crate::locale::text("기다리는 답변", "Waiting on you"),
        &facts.questions,
    );
    section(
        &mut out,
        &crate::locale::text("진행 중인 목표", "Open goals"),
        &facts.goals,
    );
    section(
        &mut out,
        &crate::locale::text("크론 문제", "Cron problems"),
        &facts.cron,
    );
    section(
        &mut out,
        &crate::locale::text("중요 메일", "Important mail"),
        &facts.mail,
    );
    section(
        &mut out,
        &crate::locale::text("확인할 PR", "PRs for you"),
        &facts.prs,
    );
    out.join("\n")
}

/// Whether a brief has anything beyond its headline and calendar line worth an away digest.
pub fn has_news(facts: &BriefFacts) -> bool {
    !(facts.events.is_empty()
        && facts.goals.is_empty()
        && facts.questions.is_empty()
        && facts.cron.is_empty()
        && facts.mail.is_empty()
        && facts.prs.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secretary::watch::tests::FakeProbe;

    fn now() -> DateTime<Utc> {
        crate::secretary::tools::unstamp("2026-12-09T23:30:00Z").unwrap()
    }

    #[test]
    fn the_morning_window_is_the_owner_local_day() {
        let window = calendar_window(BriefKind::Morning, now(), chrono_tz::Asia::Seoul);
        // 08:30 KST on 12/10: the day runs 12/09 15:00Z to 12/10 15:00Z.
        assert_eq!(
            window.start,
            crate::secretary::tools::unstamp("2026-12-09T15:00:00Z").unwrap()
        );
        assert_eq!(
            window.end,
            crate::secretary::tools::unstamp("2026-12-10T15:00:00Z").unwrap()
        );
        let away = calendar_window(
            BriefKind::Away { since: now() },
            now(),
            chrono_tz::Asia::Seoul,
        );
        assert_eq!(away.start, now());
    }

    #[test]
    fn the_rendering_is_deterministic_and_skips_empty_sections() {
        let facts = BriefFacts {
            events: vec!["09:00–09:30 Standup".into()],
            calendar_problems: Some(vec![]),
            goals: vec!["Fix release: 진행 중".into()],
            questions: vec![],
            cron: vec![],
            mail: vec!["Boss — Numbers".into()],
            prs: vec![],
        };
        let text = render(BriefKind::Morning, &facts, now(), chrono_tz::Asia::Seoul);
        assert_eq!(
            text,
            render(BriefKind::Morning, &facts, now(), chrono_tz::Asia::Seoul)
        );
        assert!(text.starts_with("아침 브리핑 — 12/10"), "{text}");
        assert!(
            text.contains("오늘 일정 (1)\n- 09:00–09:30 Standup"),
            "{text}"
        );
        assert!(text.contains("진행 중인 목표 (1)"), "{text}");
        assert!(text.contains("중요 메일 (1)"), "{text}");
        assert!(!text.contains("크론 문제"), "{text}");
        assert!(!text.contains("확인할 PR"), "{text}");
        let none = render(
            BriefKind::Morning,
            &BriefFacts::default(),
            now(),
            chrono_tz::Asia::Seoul,
        );
        assert!(none.contains("연결된 캘린더 없음"), "{none}");
        let english = crate::locale::with(crate::locale::OwnerLocale::english_utc(), || {
            render(
                BriefKind::Away {
                    since: now() - TimeDelta::minutes(200),
                },
                &facts,
                now(),
                chrono_tz::Asia::Seoul,
            )
        });
        assert!(
            english.starts_with("While you were away (3h 20m)"),
            "{english}"
        );
    }

    #[tokio::test]
    async fn gathering_reads_goals_questions_cron_mail_and_prs() {
        let pool = crate::storage::memory().await.unwrap();
        let probe = FakeProbe::default();
        probe
            .reviews
            .lock()
            .unwrap()
            .push("Bump deps (acme/app#9)".into());
        sqlx::query(
            "INSERT INTO scheduled_jobs(id, expression, payload_json, enabled, consecutive_failures)
             VALUES('backup', '0 3 * * *', '{\"name\":\"nightly backup\"}', 1, 3),
                   ('ok', '0 3 * * *', '{}', 1, 0)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO inbox_items(id, source, source_ref, author, title, snippet, received_at,
                    raw_hash, collected_at)
             VALUES('m1', 'mail', 'm1', 'Boss', 'Numbers', 's', '2026-12-09T22:00:00+00:00', 'h',
                    '2026-12-09T22:00:00+00:00')",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO inbox_decisions(item_id, class, reason, status, decided_at)
             VALUES('m1', 'owner', 'asks for numbers', 'open', '2026-12-09T22:00:00+00:00')",
        )
        .execute(&pool)
        .await
        .unwrap();
        let facts = gather(
            &pool,
            BriefKind::Morning,
            now(),
            chrono_tz::Asia::Seoul,
            None,
            &probe,
        )
        .await
        .unwrap();
        assert_eq!(facts.calendar_problems, None);
        assert_eq!(facts.cron.len(), 1);
        assert!(facts.cron[0].contains("nightly backup"), "{:?}", facts.cron);
        assert_eq!(facts.mail, vec!["Boss — Numbers".to_owned()]);
        assert_eq!(facts.prs, vec!["Bump deps (acme/app#9)".to_owned()]);
        assert!(has_news(&facts));
        assert!(!has_news(&BriefFacts::default()));
    }

    #[tokio::test]
    async fn the_model_phraser_falls_back_to_the_assembled_text() {
        struct Model(std::result::Result<String, String>);
        #[async_trait]
        impl crate::lanes::kibitzer::ModelTurn for Model {
            async fn complete(&self, _prompt: &str) -> Result<String> {
                self.0.clone().map_err(crate::error::HubError::message)
            }
        }
        let phrase = |answer: std::result::Result<String, String>| async move {
            ModelPhraser(std::sync::Arc::new(Model(answer)))
                .phrase("Today: nothing")
                .await
        };
        assert_eq!(
            phrase(Ok(" A quiet day. ".into())).await.as_deref(),
            Some("A quiet day.")
        );
        assert_eq!(phrase(Ok("  ".into())).await, None);
        assert_eq!(phrase(Err("model down".into())).await, None);
        assert_eq!(phrase(Ok("x".repeat(100))).await, None);
    }

    #[tokio::test]
    async fn the_brief_lists_todays_calendar_events() {
        let pool = crate::storage::memory().await.unwrap();
        let probe = FakeProbe::default();
        let registry = crate::secretary::tests_support::ics_registry(
            "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:standup\r\nSUMMARY:Standup\r\nDTSTART:20261210T000000Z\r\nDTEND:20261210T003000Z\r\nEND:VEVENT\r\nBEGIN:VEVENT\r\nUID:tomorrow\r\nSUMMARY:Tomorrow\r\nDTSTART:20261211T000000Z\r\nDTEND:20261211T003000Z\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n",
        );
        let facts = gather(
            &pool,
            BriefKind::Morning,
            now(),
            chrono_tz::Asia::Seoul,
            Some(&registry.0),
            &probe,
        )
        .await
        .unwrap();
        assert_eq!(facts.events, vec!["09:00–09:30 Standup".to_owned()]);
        assert_eq!(facts.calendar_problems, Some(vec![]));
    }
}
