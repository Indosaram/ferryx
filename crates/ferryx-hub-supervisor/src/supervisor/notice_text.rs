//! The words of one outbox notice: what stopped, why, and what the owner can do, in his locale.

use ferryx_hub_work::store::{self, DueNotice, Subject};
use ferryx_hub_work::{Block, BlockKind, BlockRef, Dependency, NoticeKind, OwnerAction, Releaser};
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;

use super::goal_report::{plain_reason, settled_body, uncertain_reason, uncertain_words};
use super::memory_import::looks_like_secret;
use super::{work_apply, RunState, SupervisorError};
use crate::locale::text;
use crate::report_gate::Salience;

/// A notice ready for the report gate or the app transcript.
pub(super) struct NoticeText {
    pub title: String,
    pub body: String,
    pub state: RunState,
    pub salience: Salience,
}

/// `hub_meta` key prefix of a goal's question waiting for the owner.
pub(super) const QUESTION_KEY: &str = "run_question:";

/// A command question a live run asks, as `hub_meta` stores it.
#[derive(Debug, Serialize, Deserialize)]
pub(super) struct OpenQuestion {
    pub(super) code: String,
    pub(super) request_id: String,
    /// `(option id, label)`, in the order shown.
    pub(super) options: Vec<(String, String)>,
    pub(super) question: String,
    /// No command waits for it any more.
    #[serde(default)]
    pub(super) closed: bool,
}

/// The text of `notice`, or `None` when there is nothing left to say: its block is closed, the
/// goal has no report, or it is an upgrade stop, which [`upgrade_line`] words.
pub(super) async fn build(
    pool: &SqlitePool,
    notice: &DueNotice,
) -> Result<Option<NoticeText>, SupervisorError> {
    if notice.subject == Subject::StoppedAtUpgrade {
        return Ok(None);
    }
    let view = crate::lanes::view_by_goal(pool, &notice.goal_id)
        .await
        .map_err(|error| SupervisorError::Storage(error.to_string()))?;
    let Some((title, goal)) = view.and_then(|view| Some((view.title, view.supervisor_goal?)))
    else {
        return Ok(None);
    };
    let title = safe_title(title, &notice.goal_id);
    let Subject::Work(kind) = &notice.subject else {
        return Ok(notice.payload["body"].as_str().map(|body| NoticeText {
            title,
            body: body.to_owned(),
            state: goal.run_state,
            salience: Salience::Result,
        }));
    };
    match kind {
        NoticeKind::Done => Ok(settled_body(pool, &notice.goal_id)
            .await?
            .map(|body| NoticeText {
                title,
                body,
                state: RunState::Completed,
                salience: Salience::Result,
            })),
        NoticeKind::Cancelled => Ok(Some(NoticeText {
            body: text(&format!("취소됨: {title}"), &format!("Cancelled: {title}")),
            title,
            state: goal.run_state,
            salience: Salience::Result,
        })),
        NoticeKind::Block(_) | NoticeKind::Late(_) | NoticeKind::Reminder(_) => {
            let Some((block, detail)) = open_block(pool, notice).await? else {
                return Ok(None);
            };
            let mut told = block_notice(
                title,
                goal.run_state,
                &block,
                &detail,
                &notice.goal_id,
                matches!(kind, NoticeKind::Late(_)),
            );
            if block.kind == BlockKind::WorkerQuestion && block.reference.is_some() {
                if let Some(asked) = live_question(pool, &notice.goal_id).await? {
                    told.body = without_secrets(&format!("{}\n{asked}", told.title));
                }
            }
            if block.kind == BlockKind::UnknownSend {
                let work = work_apply::load(pool, &notice.goal_id).await?;
                let (words, complete) = uncertain_reason(&notice.goal_id, &work);
                let headline = told.body.lines().next().unwrap_or_default();
                let reason = if complete || detail.trim().is_empty() {
                    String::new()
                } else {
                    format!("{}\n", plain_reason(&detail))
                };
                told.body = without_secrets(&format!("{headline}\n{reason}{words}"));
            }
            Ok(Some(told))
        }
    }
}

/// One line for the joined upgrade message: the goal's title and what it waits for.
pub(super) async fn upgrade_line(
    pool: &SqlitePool,
    notice: &DueNotice,
) -> Result<String, SupervisorError> {
    let view = crate::lanes::view_by_goal(pool, &notice.goal_id)
        .await
        .map_err(|error| SupervisorError::Storage(error.to_string()))?;
    let title = view.map_or_else(|| notice.goal_id.clone(), |view| view.title);
    let title = safe_title(title, &notice.goal_id);
    let mut conn = pool.acquire().await?;
    let blocks = store::open_blocks(&mut conn, &notice.goal_id)
        .await
        .map_err(work_apply::store_error)?;
    let waits = match blocks.first() {
        Some(block) => words(block.kind, block.reference.as_ref(), None, &notice.goal_id).0,
        None => text("업데이트 중에 멈췄어요", "stopped by the update"),
    };
    Ok(format!("- {title}: {waits}"))
}

/// The open block the notice key `<goal>:<revision>:<block id>[:late|:reminder]` names, with
/// the detail stored on it.
async fn open_block(
    pool: &SqlitePool,
    notice: &DueNotice,
) -> Result<Option<(Block, String)>, SupervisorError> {
    let key = notice.key.as_str();
    let key = key
        .strip_suffix(":late")
        .or_else(|| key.strip_suffix(":reminder"))
        .unwrap_or(key);
    let Some(id) = key.rsplit(':').next().and_then(|id| id.parse::<u64>().ok()) else {
        return Ok(None);
    };
    let mut conn = pool.acquire().await?;
    let blocks = store::open_blocks(&mut conn, &notice.goal_id)
        .await
        .map_err(work_apply::store_error)?;
    let Some(block) = blocks.into_iter().find(|block| block.id == id) else {
        return Ok(None);
    };
    let detail = sqlx::query_scalar("SELECT detail FROM work_blocks WHERE block_id = ?")
        .bind(i64::try_from(id).unwrap_or(i64::MAX))
        .fetch_one(&mut *conn)
        .await?;
    Ok(Some((block, detail)))
}

/// The questions the live run of `goal_id` waits on, each with its numbered choices.
async fn live_question(
    pool: &SqlitePool,
    goal_id: &str,
) -> Result<Option<String>, SupervisorError> {
    let rows: Vec<String> = sqlx::query_scalar(
        "SELECT value FROM hub_meta WHERE key = ?1 OR instr(key, ?1 || '#') = 1 ORDER BY key",
    )
    .bind(format!("{QUESTION_KEY}{goal_id}"))
    .fetch_all(pool)
    .await?;
    let mut asked = Vec::new();
    for row in rows {
        let open: OpenQuestion = serde_json::from_str(&row).map_err(|error| {
            SupervisorError::Storage(format!("unreadable question of {goal_id}: {error}"))
        })?;
        if open.closed {
            continue;
        }
        asked.push(question_words(&open));
    }
    Ok((!asked.is_empty()).then(|| asked.join("\n")))
}

/// What one waiting question asks, with its numbered choices and how to answer it.
pub(super) fn question_words(open: &OpenQuestion) -> String {
    let choices: String = open
        .options
        .iter()
        .enumerate()
        .map(|(index, (_, label))| format!("\n{}. {label}", index + 1))
        .collect();
    let OpenQuestion { code, question, .. } = open;
    text(
        &format!(
            "작업이 답을 기다립니다:\n{question}{choices}\n\
             'answer {code} <번호 또는 답>'으로 답해 주세요."
        ),
        &format!(
            "A task waits for your answer:\n{question}{choices}\n\
             Reply 'answer {code} <number or text>'."
        ),
    )
}

/// The notice of one open block. `late` says its limit passed.
fn block_notice(
    title: String,
    state: RunState,
    block: &Block,
    detail: &str,
    goal_id: &str,
    late: bool,
) -> NoticeText {
    let reference = block.reference.as_ref();
    let (headline, next, _) = words(block.kind, reference, Some(detail), goal_id);
    let headline = if late {
        text(
            &format!("아직 기다리고 있어요 - {headline}"),
            &format!("Still waiting - {headline}"),
        )
    } else {
        headline
    };
    NoticeText {
        body: without_secrets(&format!("{headline}: {title}\n{next}")),
        title,
        state,
        salience: if block.kind.releaser() == Releaser::Owner {
            Salience::Action
        } else {
            Salience::Result
        },
    }
}

/// What stopped, then why and what the owner can do, with the ids of the actions that text offers.
fn words(
    kind: BlockKind,
    reference: Option<&BlockRef>,
    detail: Option<&str>,
    goal_id: &str,
) -> (String, String, &'static [OwnerAction]) {
    use OwnerAction::{Answer, Approve, Cancel, Correct, MapHost, Resend, Resume, Retry};
    let waited_for = match reference {
        Some(BlockRef::Dependency(Dependency::Child(id) | Dependency::Event(id))) => {
            format!(" ({id})")
        }
        Some(BlockRef::ImpossibleWait { goal, .. }) => format!(" ({goal})"),
        _ => String::new(),
    };
    let (headline, next, offered): (String, String, &'static [OwnerAction]) = match kind {
        BlockKind::OwnerPause => (
            text("일시 중지했어요", "Paused"),
            text(
                "이어서 하려면 재개해 주세요. 그만두려면 취소해 주세요.",
                "Resume it when you are ready, or cancel it.",
            ),
            &[Resume, Cancel],
        ),
        BlockKind::CeilingPause => (
            text("한도에 닿아 멈췄어요", "Paused at a safety limit"),
            text(
                "계속하려면 재개해 주세요. 그만두려면 취소해 주세요.",
                "Resume it to continue, or cancel it.",
            ),
            &[Resume, Cancel],
        ),
        BlockKind::UnknownSend => (
            text("전달을 확인해 주세요", "Delivery uncertain"),
            uncertain_words(goal_id),
            &[Resend, Cancel],
        ),
        BlockKind::OwnerDecision => match reference {
            Some(BlockRef::RemoteHostUnmapped) => (
                text(
                    "원격 컴퓨터를 연결해야 해요",
                    "Its remote computer is not mapped",
                ),
                text(
                    "원격 컴퓨터를 지정해 주시면 이어서 해요. 아니면 취소해 주세요.",
                    "Map the remote host so it can continue, or cancel it.",
                ),
                &[MapHost, Cancel],
            ),
            Some(BlockRef::NothingToSend) => (
                text("다음 지시가 필요해요", "Nothing to send"),
                text(
                    "무엇을 할지 고쳐서 알려 주세요. 아니면 취소해 주세요.",
                    "Send a correction saying what to do next, or cancel it.",
                ),
                &[Correct, Cancel],
            ),
            Some(BlockRef::InstructionTooLong) => (
                text("지시가 너무 길어요", "The instruction is too long"),
                text(
                    "더 짧게 고쳐서 보내 주세요. 아니면 취소해 주세요.",
                    "Send a shorter correction, or cancel it.",
                ),
                &[Correct, Cancel],
            ),
            Some(BlockRef::DependencyFailed(_)) => (
                text(
                    "기다리던 작업이 실패했어요",
                    "Something it waited for failed",
                ),
                text(
                    "그대로 진행하려면 승인해 주세요. 고칠 점이 있으면 알려 준 뒤 승인해 주세요. 아니면 취소해 주세요.",
                    "Approve to go on without it (to change something, send a correction first, then approve), or cancel it.",
                ),
                &[Approve, Correct, Cancel],
            ),
            Some(BlockRef::ImpossibleWait { .. }) => (
                text("기다릴 수 없는 작업이에요", "It cannot wait for that goal"),
                text(
                    "그대로 진행하려면 승인해 주세요. 고칠 점이 있으면 알려 준 뒤 승인해 주세요. 아니면 취소해 주세요.",
                    "Approve to go on without it (to change something, send a correction first, then approve), or cancel it.",
                ),
                &[Approve, Correct, Cancel],
            ),
            Some(BlockRef::ObservedEnded) => (
                text("지켜보던 세션이 끝났어요", "The watched session ended"),
                text(
                    "지금 결과를 확인하려면 승인해 주세요. 고칠 점이 있으면 알려 준 뒤 승인해 주세요. 아니면 취소해 주세요.",
                    "Approve to check what is there (to change something, send a correction first, then approve), or cancel it.",
                ),
                &[Approve, Correct, Cancel],
            ),
            Some(BlockRef::PublishApproval) => (
                text("게시 승인이 필요해요", "Publishing needs your approval"),
                text(
                    "준비된 수정으로 다시 실행하려면 승인해 주세요. 아니면 취소해 주세요.",
                    "Approve the rerun with the staged fix, or cancel it.",
                ),
                &[Approve, Cancel],
            ),
            Some(BlockRef::Code(_) | BlockRef::Request(_) | BlockRef::Dependency(_)) | None => (
                text("승인이 필요해요", "It needs your decision"),
                text(
                    "진행하려면 승인해 주세요. 고칠 점이 있으면 알려 준 뒤 승인해 주세요. 아니면 취소해 주세요.",
                    "Approve it to continue (to change something, send a correction first, then approve), or cancel it.",
                ),
                &[Approve, Correct, Cancel],
            ),
        },
        BlockKind::WorkerQuestion => (
            text("작업자가 물어봐요", "The worker has a question"),
            if reference.is_some() {
                text(
                    "질문에 답해 주세요. 그만두려면 취소해 주세요.",
                    "Answer the question, or cancel it.",
                )
            } else {
                text(
                    "답을 고칠 점으로 보내 주세요. 그만두려면 취소해 주세요.",
                    "Send your answer as a correction, or cancel it.",
                )
            },
            if reference.is_some() {
                &[Answer, Cancel]
            } else {
                &[Correct, Cancel]
            },
        ),
        BlockKind::LimitReached => (
            text("시도 한도에 닿았어요", "The turn limit is used up"),
            text(
                "더 시도하려면 재시도해 주세요. 고칠 점이 있으면 알려 준 뒤 재시도해 주세요. 아니면 취소해 주세요.",
                "Retry to give it more turns (to change something, send a correction first, then retry), or cancel it.",
            ),
            &[Retry, Correct, Cancel],
        ),
        BlockKind::GrantMissing => (
            text("권한이 필요해요", "A permission is missing"),
            text(
                "권한을 준 뒤 승인하거나 재시도해 주세요. 아니면 취소해 주세요.",
                "Grant it, then approve or retry, or cancel it.",
            ),
            &[Approve, Retry, Cancel],
        ),
        BlockKind::RunFailed => (
            text("실행에 실패했어요", "The run failed"),
            text(
                "재시도해 주세요. 고칠 점이 있으면 알려 준 뒤 재시도해 주세요. 아니면 취소해 주세요.",
                "Retry it (to change something, send a correction first, then retry), or cancel it.",
            ),
            &[Retry, Correct, Cancel],
        ),
        BlockKind::SetupMissing => (
            text("설정이 필요해요", "Setup is missing"),
            text(
                "설정을 갖춘 뒤 재시도해 주세요. 고칠 점이 있으면 알려 준 뒤 재시도해 주세요. 아니면 취소해 주세요.",
                "Fix the setup and retry (to change something, send a correction first, then retry), or cancel it.",
            ),
            &[Retry, Correct, Cancel],
        ),
        BlockKind::HostUnreachable => (
            text(
                "컴퓨터에 연결할 수 없어요",
                "Its computer cannot be reached",
            ),
            text(
                "연결되면 이어서 해요. 고칠 점을 알려 주거나 취소할 수도 있어요.",
                "It continues once the computer is back; you can correct or cancel it.",
            ),
            &[Correct, Cancel],
        ),
        BlockKind::ChildGoal => (
            text("하위 작업을 기다려요", "Waiting for a part of the work"),
            text(
                "끝나면 이어서 해요. 고칠 점을 알려 주거나 취소할 수도 있어요.",
                "It continues when that finishes; you can correct or cancel it.",
            ),
            &[Correct, Cancel],
        ),
        BlockKind::ExternalEvent => (
            text("외부 이벤트를 기다려요", "Waiting for an outside event"),
            text(
                "이벤트가 오면 이어서 해요. 고칠 점을 알려 주거나 취소할 수도 있어요.",
                "It continues when the event arrives; you can correct or cancel it.",
            ),
            &[Correct, Cancel],
        ),
        BlockKind::Capacity => (
            text("실행할 자리를 기다려요", "Waiting for room to run"),
            text(
                "자리가 나면 이어서 해요. 고칠 점을 알려 주거나 취소할 수도 있어요.",
                "It continues when there is room; you can correct or cancel it.",
            ),
            &[Correct, Cancel],
        ),
        BlockKind::CheckerUnavailable => (
            text(
                "결과를 아직 확인하지 못했어요",
                "The result is not checked yet",
            ),
            text(
                "확인은 계속 다시 시도해요. 재시도, 수정, 취소할 수 있어요.",
                "The check keeps retrying; you can retry it now, correct or cancel it.",
            ),
            &[Retry, Correct, Cancel],
        ),
        BlockKind::ObjectionWindow => (
            text("곧 완료로 처리해요", "About to finish"),
            text(
                "고칠 점이 있으면 지금 알려 주세요. 그만두려면 취소해 주세요.",
                "Send a correction now if something is wrong, or cancel it.",
            ),
            &[Correct, Cancel],
        ),
    };
    let next = match detail.map(str::trim).filter(|detail| !detail.is_empty()) {
        Some(detail) => format!("{}\n{next}", plain_reason(detail)),
        None => next,
    };
    (format!("{headline}{waited_for}"), next, offered)
}

fn safe_title(title: String, goal_id: &str) -> String {
    if looks_like_secret(&title) {
        goal_id.to_owned()
    } else {
        title
    }
}

/// `body` without any line that looks like a credential.
pub(super) fn without_secrets(body: &str) -> String {
    body.lines()
        .filter(|line| !looks_like_secret(line))
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::locale::OwnerLocale;
    use ferryx_hub_work::{owner_actions, ImpossibleWait, RequestId};

    #[test]
    fn a_block_a_correction_cannot_release_says_what_releases_it_after_one() {
        let blocks = [
            (BlockKind::RunFailed, None, "then retry"),
            (BlockKind::LimitReached, None, "then retry"),
            (BlockKind::SetupMissing, None, "then retry"),
            (
                BlockKind::OwnerDecision,
                Some(BlockRef::DependencyFailed(None)),
                "then approve",
            ),
        ];
        crate::locale::with(OwnerLocale::english_utc(), || {
            for (kind, reference, then) in blocks {
                let block = Block {
                    id: 1,
                    kind,
                    reference,
                    opened_at_ms: 0,
                    escalate_at_ms: None,
                    told_at_ms: None,
                    reminded: false,
                    notice_key: None,
                };
                let title = "title".to_owned();
                let state = RunState::AwaitingOwner;
                let told = block_notice(title, state, &block, "", "goal", false);
                assert!(told.body.contains(then), "{kind:?}: {}", told.body);
            }
        });
    }

    #[test]
    fn every_block_has_words_in_both_languages() {
        use BlockKind::*;
        let kinds = [
            OwnerPause,
            CeilingPause,
            UnknownSend,
            OwnerDecision,
            WorkerQuestion,
            LimitReached,
            GrantMissing,
            RunFailed,
            SetupMissing,
            HostUnreachable,
            ChildGoal,
            ExternalEvent,
            Capacity,
            CheckerUnavailable,
            ObjectionWindow,
        ];
        for locale in [OwnerLocale::korean(), OwnerLocale::english_utc()] {
            crate::locale::with(locale, || {
                for kind in kinds {
                    let block = Block {
                        id: 1,
                        kind,
                        reference: None,
                        opened_at_ms: 0,
                        escalate_at_ms: None,
                        told_at_ms: None,
                        reminded: false,
                        notice_key: None,
                    };
                    let told = block_notice(
                        "title".to_owned(),
                        RunState::AwaitingOwner,
                        &block,
                        "",
                        "goal",
                        false,
                    );
                    assert!(told.body.lines().count() >= 2, "{kind:?}");
                    if kind.releaser() == Releaser::Owner {
                        assert_eq!(told.salience, Salience::Action, "{kind:?}");
                    }
                }
            });
        }
    }

    /// A worker that started is never told as one that may not have started.
    #[tokio::test]
    async fn an_unknown_end_is_not_told_as_an_unconfirmed_start() {
        use ferryx_hub_work::{testkit, Phase};
        let pool = crate::storage::memory().await.unwrap();
        for (name, phase, started) in [
            ("send", Phase::Sending, false),
            ("run", Phase::Running, true),
        ] {
            let goal = testkit::admit(&pool, name).await.unwrap().goal_id;
            let work = testkit::put(&pool, &goal, phase, &[(BlockKind::UnknownSend, None)])
                .await
                .unwrap();
            let (told, _) = crate::locale::with(OwnerLocale::english_utc(), || {
                uncertain_reason(&goal, &work)
            });
            assert_eq!(told.starts_with("The worker started"), started, "{told}");
        }
    }

    #[test]
    fn each_text_offers_the_actions_its_block_takes() {
        use BlockKind::*;
        use OwnerAction::{Answer, Approve, Cancel, Correct, MapHost, Resend, Resume, Retry};
        let request = BlockRef::Request(RequestId {
            revision: 1,
            ordinal: 1,
        });
        let child = Dependency::Child("child".to_owned());
        let impossible = BlockRef::ImpossibleWait {
            why: ImpossibleWait::SelfWait,
            goal: "goal".to_owned(),
        };
        let approve: &[OwnerAction] = &[Approve, Correct, Cancel];
        let correct: &[OwnerAction] = &[Correct, Cancel];
        let retry: &[OwnerAction] = &[Retry, Correct, Cancel];
        let cases: Vec<(BlockKind, Option<BlockRef>, &[OwnerAction])> = vec![
            (OwnerPause, None, &[Resume, Cancel]),
            (CeilingPause, None, &[Resume, Cancel]),
            // The text does not offer "delivered".
            (UnknownSend, None, &[Resend, Cancel]),
            (OwnerDecision, None, approve),
            (
                OwnerDecision,
                Some(BlockRef::Code("CODE".to_owned())),
                approve,
            ),
            (
                OwnerDecision,
                Some(BlockRef::RemoteHostUnmapped),
                &[MapHost, Cancel],
            ),
            (OwnerDecision, Some(BlockRef::NothingToSend), correct),
            (OwnerDecision, Some(BlockRef::InstructionTooLong), correct),
            (
                OwnerDecision,
                Some(BlockRef::DependencyFailed(None)),
                approve,
            ),
            (OwnerDecision, Some(impossible), approve),
            (OwnerDecision, Some(BlockRef::ObservedEnded), approve),
            // Approving runs the staged fix; the text offers no correction.
            (
                OwnerDecision,
                Some(BlockRef::PublishApproval),
                &[Approve, Cancel],
            ),
            (WorkerQuestion, Some(request), &[Answer, Cancel]),
            (WorkerQuestion, None, correct),
            (LimitReached, None, retry),
            (GrantMissing, None, &[Approve, Retry, Cancel]),
            (RunFailed, None, retry),
            (SetupMissing, None, retry),
            (HostUnreachable, None, correct),
            (ChildGoal, Some(BlockRef::Dependency(child)), correct),
            (ExternalEvent, None, correct),
            (Capacity, None, correct),
            (CheckerUnavailable, None, retry),
            (ObjectionWindow, None, correct),
        ];
        for (kind, reference, expected) in cases {
            let (_, _, offered) = words(kind, reference.as_ref(), None, "goal");
            assert_eq!(offered, expected, "{kind:?} {reference:?}");
            let taken = owner_actions(kind, reference.as_ref());
            assert!(
                offered.iter().all(|action| taken.contains(action)),
                "{kind:?} {reference:?}: {offered:?} of {taken:?}"
            );
        }
    }
}
