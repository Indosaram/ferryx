//! What the owner reads about deliveries, in his language, and his answers to them. Reason codes
//! and state names are for the record; nothing here shows one to him.

use serde_json::{json, Value};
use sqlx::SqlitePool;

use super::delivery_driver;
use super::goal_delivery::{self, DeliveryRecord, Mode, State};
use super::goal_report::{plain_reason, report_line};
use super::memory_import::looks_like_secret;
use super::{SupervisorError, SupervisorRuntime};
use crate::locale::text;

/// How a mode delivers, as the owner reads it.
pub(crate) fn mode_words(mode: Mode) -> String {
    match mode {
        Mode::Local => text(
            "이 컴퓨터의 기본 브랜치에만 합치기",
            "merge into the main branch on this computer only",
        ),
        Mode::LocalPush => text(
            "기본 브랜치에 합친 뒤 origin에 push",
            "merge into the main branch and push to origin",
        ),
        Mode::Pr => text(
            "PR을 열고 CI가 통과하면 병합",
            "open a pull request and merge it once CI is green",
        ),
    }
}

fn short(commit: &str) -> &str {
    commit.get(..12).unwrap_or(commit)
}

fn target_words(target: Option<&str>) -> String {
    target.map_or_else(|| text("기본 브랜치", "the main branch"), str::to_owned)
}

/// What follows the first `separator` of a recorded reason; all of it without one.
fn after<'a>(reason: &'a str, separator: &str) -> &'a str {
    reason
        .split_once(separator)
        .map_or(reason, |(_, detail)| detail)
}

/// Free detail from git, GitHub or a check, without typed codes.
fn plain(detail: &str) -> String {
    if detail.trim().is_empty() {
        String::new()
    } else {
        plain_reason(detail)
    }
}

/// The lines under the first one of a repair instruction: the failed checks or defects.
fn listed(reason: &str) -> String {
    plain(&reason.lines().skip(1).collect::<Vec<_>>().join("; "))
}

/// `words`, followed by `detail` when there is one.
fn with(words: String, detail: &str) -> String {
    if detail.is_empty() {
        words
    } else {
        format!("{words}: {detail}")
    }
}

/// The wording of a reason `code` of the delivery driver, naming the file, check or branch from
/// the recorded `reason`. `None` for an unknown code.
fn words_of(code: &str, reason: &str, target: Option<&str>, pr: Option<&str>) -> Option<String> {
    let target = target_words(target);
    let url = pr.unwrap_or("PR");
    let say = |korean: &str, english: &str| text(korean, english);
    Some(match code {
        "awaiting_open_approval" => say(
            "브랜치를 올리고 PR을 열어도 되는지 답을 기다립니다",
            "waiting for your yes to push the branch and open a pull request",
        ),
        "awaiting_merge_approval" => say(
            "병합해도 되는지 답을 기다립니다",
            "waiting for your yes to merge",
        ),
        "landed_not_pushed" | "landed_not_pushed_kept" => say(
            &format!("로컬 {target}에는 이미 변경이 있지만 push하지 않았습니다"),
            &format!("local {target} already has the change; it was not pushed"),
        ),
        "owner_declined" => say("전달을 거절하셨습니다", "you declined the delivery"),
        "permission_denied" => with(
            say(
                "자율 규칙에서 금지되어 있습니다",
                "your autonomy rules deny it",
            ),
            reason.split_once("; ").map_or("", |(_, place)| place),
        ),
        "no_worktree" => say(
            "작업의 워크트리가 없습니다",
            "the goal's worktree is missing",
        ),
        "no_start_commit" => say(
            "작업을 시작한 커밋이 기록되지 않아, 이 작업의 커밋만 있는지 확인할 수 없습니다",
            "the starting commit was not recorded, so the branch cannot be shown to hold only this work",
        ),
        "no_origin" => say(
            "저장소에 origin 원격이 없습니다",
            "the repository has no origin remote",
        ),
        "no_target" => say(
            "합칠 대상 브랜치를 찾지 못했습니다",
            "no target branch was found",
        ),
        "no_branch" => say(
            "워크트리가 작업 브랜치에 있지 않습니다",
            "the worktree is not on the goal's branch",
        ),
        "offline" => say(
            "origin에 연결할 수 없습니다",
            "origin cannot be reached",
        ),
        "push_offline" => {
            let words = text(
                &format!("로컬 {target}은 옮겼지만 origin에 연결하지 못해 push하지 못했습니다"),
                &format!("local {target} has the change, but origin cannot be reached to push it"),
            );
            let detail = reason
                .split_once("was not pushed: ")
                .map_or("", |(_, detail)| detail);
            with(words, &plain(detail))
        }
        "push_moved" => text(
            &format!("로컬 {target}은 옮겼지만 origin/{target}이 그사이 바뀌어 push하지 못했습니다"),
            &format!("local {target} has the change, but origin/{target} moved before the push"),
        ),
        "push_rejected" => with(
            text(
                &format!("로컬 {target}은 옮겼지만 origin이 push를 거절했습니다"),
                &format!("local {target} has the change, but origin refused the push"),
            ),
            &plain(after(reason, "was not pushed: ")),
        ),
        "branch_rejected" => with(
            say(
                "origin이 작업 브랜치의 push를 거절했습니다",
                "origin refused the push of the work branch",
            ),
            &plain(reason),
        ),
        "conflict" => {
            let files = reason
                .split_once(" in ")
                .and_then(|(_, rest)| rest.split_once(" and commit"))
                .map_or("", |(files, _)| files);
            with(
                text(
                    &format!("{target}과 충돌합니다"),
                    &format!("the change conflicts with {target}"),
                ),
                files,
            )
        }
        "foreign_base" => with(
            say(
                "브랜치에 이 작업이 만들지 않은 커밋이 있습니다",
                "the branch carries commits this goal did not make",
            ),
            after(reason, ": "),
        ),
        "uncommitted_changes" => with(
            say(
                "워크트리에 커밋하지 않은 수정이 있습니다",
                "the worktree has uncommitted changes",
            ),
            after(reason, "this worktree: "),
        ),
        "unverifiable_check" => with(
            say(
                "Ferryx가 직접 실행할 수 없는 확인 항목이 있습니다",
                "a check cannot be run by Ferryx itself",
            ),
            &plain(reason),
        ),
        "check_failed" => with(say("확인이 실패했습니다", "a check failed"), &listed(reason)),
        "review_unavailable" => with(
            say(
                "독립 리뷰를 할 수 없습니다",
                "no independent review could be done",
            ),
            &plain(reason),
        ),
        "review_defects" => with(
            say("리뷰에서 문제가 나왔습니다", "the review found defects"),
            &listed(reason),
        ),
        "overlap" => with(
            text(
                &format!("{target}에 저장하지 않은 작업이 있는 파일과 겹칩니다"),
                &format!("uncommitted files in the {target} checkout would be overwritten"),
            ),
            after(reason, "overlap: "),
        ),
        "moved_limit" => text(
            &format!("{target} 또는 작업 브랜치나 PR이 계속 바뀌고 있습니다"),
            &format!("{target}, the work branch or the pull request keeps changing"),
        ),
        "busy" => say(
            "다른 git 작업이 저장소를 잠그고 있습니다",
            "another git process is holding the repository lock",
        ),
        "ci_timeout" => with(
            say(
                "CI가 24시간 안에 끝나지 않았습니다",
                "CI did not finish within 24 hours",
            ),
            url,
        ),
        "merge_queued" => with(
            say(
                "병합을 요청했고 GitHub의 처리를 기다립니다",
                "the merge is requested and GitHub has it queued",
            ),
            url,
        ),
        "pr_unreadable" => with(
            say(
                "PR 상태를 읽을 수 없습니다",
                "the pull request state cannot be read",
            ),
            &plain(reason),
        ),
        "ci_failed" => with(say("CI가 실패했습니다", "CI failed"), &listed(reason)),
        "merged_other_head" => with(
            say(
                "GitHub에서 리뷰하지 않은 커밋으로 병합되었습니다",
                "GitHub merged a commit that was not reviewed",
            ),
            url,
        ),
        "head_changed" => with(
            say(
                "PR에 리뷰하지 않은 커밋이 올라왔습니다",
                "the pull request has a commit that was not reviewed",
            ),
            url,
        ),
        "pr_blocked" => with(
            say("GitHub가 병합을 막고 있습니다", "GitHub blocks the merge"),
            url,
        ),
        "pr_draft" => with(
            say("PR이 초안 상태입니다", "the pull request is a draft"),
            url,
        ),
        "review_required" => with(
            say("GitHub가 리뷰 승인을 요구합니다", "GitHub requires a review"),
            url,
        ),
        "changes_requested" => with(
            say("리뷰어가 수정을 요청했습니다", "a reviewer requested changes"),
            url,
        ),
        "pr_closed" => with(
            say("PR이 닫혔습니다", "the pull request was closed"),
            url,
        ),
        "no_checks" => with(
            say(
                "PR에 CI 검사가 없어 자동으로 병합하지 않습니다",
                "the pull request has no CI check, so it is not merged automatically",
            ),
            url,
        ),
        "repair_refused" => with(
            say(
                "수정 작업을 시작할 수 없습니다",
                "the repair task could not be started",
            ),
            &plain(reason),
        ),
        "repair_cancelled" => say("수정 작업이 취소되었습니다", "the repair task was cancelled"),
        "repair_failed" => with(
            say("수정 작업이 실패했습니다", "the repair task failed"),
            &plain(after(reason, ": ")),
        ),
        "worktree_kept" => with(
            say(
                "저장하지 않은 파일이 있어 워크트리를 남겼습니다",
                "the worktree was kept because it holds files that are not committed",
            ),
            after(reason, "for these files: "),
        ),
        "cleanup_failed" => with(
            say(
                "워크트리를 지우지 못했습니다",
                "the worktree could not be removed",
            ),
            &plain(reason),
        ),
        "error" => with(
            say("전달 중 오류가 났습니다", "an error interrupted the delivery"),
            &plain(reason),
        ),
        _ => return None,
    })
}

/// Why the delivery waits or stopped, in the owner's words; `None` when nothing is recorded.
pub(crate) fn reason_words(row: &DeliveryRecord) -> Option<String> {
    let code = row.reason_code.as_deref()?;
    if later_update_left(row) {
        let target = target_words(row.target.as_deref());
        return Some(text(
            &format!(
                "로컬 {target}에는 이전 버전이 있습니다. 이후 수정은 병합하지 않았고 \
                 아무것도 push하지 않았습니다"
            ),
            &format!(
                "local {target} holds the earlier version; the later update was not merged; \
                 nothing was pushed"
            ),
        ));
    }
    Some(
        words_of(
            code,
            row.reason.as_deref().unwrap_or_default(),
            row.target.as_deref(),
            row.pr_url.as_deref(),
        )
        .unwrap_or_else(|| {
            text(
                "전달이 멈췄고 자세한 이유는 기록되지 않았습니다",
                "the delivery stopped and no further reason was recorded",
            )
        }),
    )
}

/// What the owner can do about a delivery that needs him, before he asks for a retry.
fn remedy(code: &str) -> String {
    let (korean, english) = match code {
        "overlap" => (
            "그 파일을 커밋하거나 옮겨 주세요.",
            "Commit or move those files.",
        ),
        "no_start_commit" => (
            "브랜치를 직접 확인해 합쳐 주세요.",
            "Check the branch and merge it yourself.",
        ),
        "foreign_base" => (
            "그 커밋을 대상 브랜치에 먼저 반영하거나 직접 합쳐 주세요.",
            "Put those commits on the target branch first, or merge it yourself.",
        ),
        "no_origin" => ("origin 원격을 추가해 주세요.", "Add an origin remote."),
        "push_rejected" | "branch_rejected" => (
            "원격의 보호 규칙과 권한을 확인해 주세요.",
            "Check the remote's protection rules and your access.",
        ),
        "no_checks" => (
            "저장소에 CI를 추가하거나 PR을 직접 병합해 주세요.",
            "Add CI to the repository, or merge the pull request yourself.",
        ),
        "review_required" | "changes_requested" | "pr_blocked" | "pr_draft" | "pr_closed"
        | "merged_other_head" | "head_changed" => (
            "GitHub에서 PR을 확인해 주세요.",
            "Check the pull request on GitHub.",
        ),
        _ => ("원인을 해결해 주세요.", "Fix the cause."),
    };
    text(korean, english)
}

/// The question a delivery asks, with the exact answer to give.
pub(crate) fn question(title: &str, code: &str, pr: Option<&str>, goal_id: &str) -> String {
    let (korean, english) = match (code, pr) {
        ("awaiting_open_approval", _) => (
            "브랜치를 올리고 PR을 열까요?".to_owned(),
            "push the branch and open a pull request?".to_owned(),
        ),
        (_, Some(url)) => (
            format!("PR {url}을 병합할까요?"),
            format!("merge the pull request {url}?"),
        ),
        (_, None) => (
            "검토한 변경을 병합할까요?".to_owned(),
            "merge the reviewed change?".to_owned(),
        ),
    };
    text(
        &format!(
            "{title}: {korean} `전달 승인 {goal_id}` 또는 `전달 거절 {goal_id}`라고 답해 주세요."
        ),
        &format!("{title}: {english} Reply `deliver yes {goal_id}` or `deliver no {goal_id}`."),
    )
}

/// Whether the target holds only an earlier version of the change than the delivery's head.
fn later_update_left(row: &DeliveryRecord) -> bool {
    row.reason_code.as_deref() == Some("landed_not_pushed") && row.merged_commit != row.head
}

/// Where a delivery stands, in one line. Only a recorded `delivered` says the change is merged.
pub(crate) fn status_line(row: &DeliveryRecord) -> String {
    let id = &row.goal_id;
    let target = target_words(row.target.as_deref());
    let pr = row
        .pr_url
        .as_deref()
        .map_or_else(String::new, |url| format!(" PR: {url}"));
    let reason = reason_words(row);
    match row.state {
        State::Delivered => {
            let commit = row
                .merged_commit
                .as_deref()
                .or(row.head.as_deref())
                .map_or("?", short);
            match row.reason_code.as_deref() {
                Some("landed_not_pushed") if later_update_left(row) => {
                    return reason.map_or_else(String::new, |why| format!("{why}."));
                }
                Some("landed_not_pushed") => {
                    return text(
                        &format!("로컬 {target}에는 이미 변경이 있지만 push하지 않았습니다."),
                        &format!("local {target} already has the change; it was not pushed."),
                    );
                }
                Some("landed_not_pushed_kept") => {
                    let files = after(row.reason.as_deref().unwrap_or_default(), "files: ");
                    return text(
                        &format!(
                            "로컬 {target}에는 이미 변경이 있지만 push하지 않았습니다. \
                             커밋되지 않은 파일이 있어 워크트리를 남겼습니다: {files}"
                        ),
                        &format!(
                            "local {target} already has the change; it was not pushed. The \
                             worktree was kept for these files: {files}"
                        ),
                    );
                }
                _ => {}
            }
            let merged = match (row.mode, row.pr_url.as_deref()) {
                (Mode::Local, _) => text(
                    &format!("{target}에 커밋 {commit}로 합쳤습니다. push하지 않았습니다."),
                    &format!("merged into {target} at {commit}. It was not pushed."),
                ),
                (Mode::LocalPush, _) => text(
                    &format!("{target}에 커밋 {commit}로 합치고 origin에 push했습니다."),
                    &format!("merged into {target} at {commit} and pushed to origin."),
                ),
                (Mode::Pr, Some(url)) => text(
                    &format!("PR {url}이 {target}에 커밋 {commit}로 병합되었습니다."),
                    &format!("the pull request {url} was merged into {target} at {commit}."),
                ),
                (Mode::Pr, None) => text(
                    &format!("커밋 {commit}은 이미 origin/{target}에 합쳐져 있습니다."),
                    &format!("{commit} is already merged into origin/{target}."),
                ),
            };
            match reason {
                Some(note) => format!("{merged} {note}."),
                None => merged,
            }
        }
        State::Declined => {
            let why = reason.unwrap_or_else(|| text("거절됨", "declined"));
            text(
                &format!("전달하지 않고 끝냈습니다: {why}. 브랜치와 워크트리는 남아 있습니다.{pr}"),
                &format!("closed without delivering: {why}. The branch and worktree are kept.{pr}"),
            )
        }
        State::NeedsOwner => {
            let why = reason.unwrap_or_else(|| text("확인이 필요합니다", "it needs you"));
            let remedy = remedy(row.reason_code.as_deref().unwrap_or_default());
            // What the local target holds of a change that was not pushed. A push refusal's
            // reason already says the change itself is there.
            let push_code = row
                .reason_code
                .as_deref()
                .is_some_and(|code| code.starts_with("push_"));
            let held = match row.merged_commit.as_ref() {
                Some(merged)
                    if row.mode == Mode::LocalPush && row.head.as_ref() != Some(merged) =>
                {
                    Some(text(
                        &format!("로컬 {target}에는 이전 버전이 이미 있고 푸시되지 않았습니다."),
                        &format!(
                            "Local {target} already holds an earlier version; it was not pushed."
                        ),
                    ))
                }
                Some(_) if row.mode == Mode::LocalPush && !push_code => Some(text(
                    &format!("로컬 {target}에는 이 변경이 이미 있습니다."),
                    &format!("Local {target} already has this change."),
                )),
                _ => None,
            };
            let pr = held.map_or_else(|| pr.clone(), |held| format!("{pr} {held}"));
            text(
                &format!("전달하지 못했습니다: {why}.{pr} {remedy} 그런 다음 `전달 재시도 {id}`라고 답해 주세요."),
                &format!("not delivered: {why}.{pr} {remedy} Then reply `retry delivery {id}`."),
            )
        }
        State::Asking => {
            let why = reason.unwrap_or_else(|| text("답을 기다립니다", "waiting for your answer"));
            text(
                &format!("{why}.{pr} `전달 승인 {id}` 또는 `전달 거절 {id}`라고 답해 주세요."),
                &format!("{why}.{pr} Reply `deliver yes {id}` or `deliver no {id}`."),
            )
        }
        _ => {
            let how = mode_words(row.mode);
            let note = reason.map_or_else(String::new, |why| format!(" {why}."));
            text(
                &format!("아직 끝나지 않았습니다 ({how}). 끝나면 알려 드립니다.{note}{pr}"),
                &format!("not finished yet ({how}); you will be told when it ends.{note}{pr}"),
            )
        }
    }
}

/// The delivery fields of the orchestration view.
pub(crate) fn view_fields(row: &DeliveryRecord) -> Value {
    json!({
        "mode": row.mode,
        "state": row.state,
        "reasonCode": row.reason_code,
        "reason": reason_words(row),
        "target": row.target,
        "mergedCommit": row.merged_commit.as_ref().filter(|_| row.state == State::Delivered),
        "prUrl": row.pr_url,
        "canAnswer": row.state == State::Asking,
        "canRetry": row.state == State::NeedsOwner,
    })
}

async fn title_of(pool: &SqlitePool, goal_id: &str) -> Result<Option<String>, SupervisorError> {
    Ok(sqlx::query_scalar(
        "SELECT l.title FROM supervisor_goals g JOIN lanes l ON l.key = g.lane_key
          WHERE g.goal_id = ?",
    )
    .bind(goal_id)
    .fetch_optional(pool)
    .await?)
}

/// Why an answer or retry for `goal_id` changes nothing.
async fn refusal(pool: &SqlitePool, goal_id: &str) -> Result<String, SupervisorError> {
    let Some(title) = title_of(pool, goal_id).await? else {
        return Ok(text(
            &format!("그런 작업이 없어 아무것도 바꾸지 않았습니다: {goal_id}"),
            &format!("There is no goal {goal_id}, so nothing was changed."),
        ));
    };
    let state = goal_delivery::get_delivery(pool, goal_id)
        .await
        .map_err(|error| SupervisorError::Storage(error.to_string()))?
        .map(|row| row.state);
    let (korean, english) = match state {
        None => ("전달할 것이 없는 작업입니다", "has nothing to deliver"),
        Some(State::Delivered) => ("이미 전달이 끝났습니다", "is already delivered"),
        Some(State::Declined) => (
            "이미 전달하지 않고 끝냈습니다",
            "was already closed without delivering",
        ),
        Some(State::Asking) => (
            "재시도가 아니라 승인 또는 거절을 기다립니다",
            "is waiting for your yes or no, not for a retry",
        ),
        Some(State::NeedsOwner) => (
            "승인할 질문이 없습니다. 재시도를 요청해 주세요",
            "has no yes-or-no question; ask for a retry instead",
        ),
        Some(_) => (
            "전달을 진행 중이라 지금은 받을 답이 없습니다",
            "is being delivered and is not waiting for you",
        ),
    };
    Ok(text(
        &format!("\"{title}\": {korean}. 아무것도 바꾸지 않았습니다."),
        &format!("\"{title}\" {english}. Nothing was changed."),
    ))
}

/// The owner's yes or no. `Ok` is the reply to a taken answer, `Err` the refusal.
pub(crate) async fn answer(
    pool: &SqlitePool,
    rt: &SupervisorRuntime,
    goal_id: &str,
    approve: bool,
) -> Result<Result<String, String>, SupervisorError> {
    let changed = if approve {
        delivery_driver::approve(pool, rt, goal_id).await?
    } else {
        delivery_driver::decline(pool, rt, goal_id).await?
    };
    if !changed {
        return Ok(Err(refusal(pool, goal_id).await?));
    }
    let title = title_of(pool, goal_id).await?.unwrap_or_default();
    Ok(Ok(if approve {
        text(
            &format!("\"{title}\": 승인했습니다. 전달을 이어서 합니다."),
            &format!("\"{title}\": approved. The delivery continues."),
        )
    } else {
        text(
            &format!("\"{title}\": 거절했습니다. 브랜치와 워크트리는 남겨 둡니다."),
            &format!("\"{title}\": declined. The branch and worktree are kept."),
        )
    }))
}

/// The owner's retry of a delivery that needs him.
pub(crate) async fn retry(
    pool: &SqlitePool,
    rt: &SupervisorRuntime,
    goal_id: &str,
) -> Result<Result<String, String>, SupervisorError> {
    if !delivery_driver::retry(pool, rt, goal_id).await? {
        return Ok(Err(refusal(pool, goal_id).await?));
    }
    let title = title_of(pool, goal_id).await?.unwrap_or_default();
    Ok(Ok(text(
        &format!("\"{title}\": 처음부터 다시 확인하고 전달합니다."),
        &format!("\"{title}\": checking and delivering it again from the start."),
    )))
}

/// Tells the owner about each delivery that ended or needs him, once per end: the row records
/// what was told, and the message's key makes a repeat after a crash write nothing.
pub(crate) async fn post_ends(pool: &SqlitePool) -> Result<(), SupervisorError> {
    let due: Vec<String> = sqlx::query_scalar(
        "SELECT goal_id FROM supervisor_deliveries
          WHERE state IN ('needs_owner', 'delivered', 'declined')
            AND reported IS NOT state || ':' || review_round
          ORDER BY created_at, goal_id",
    )
    .fetch_all(pool)
    .await?;
    for goal_id in due {
        let Some(row) = goal_delivery::get_delivery(pool, &goal_id)
            .await
            .map_err(|error| SupervisorError::Storage(error.to_string()))?
        else {
            continue;
        };
        let title = title_of(pool, &goal_id).await?.unwrap_or_default();
        let body = format!("{title}: {}", status_line(&row))
            .lines()
            .filter(|line| !looks_like_secret(line))
            .collect::<Vec<_>>()
            .join("\n");
        let end = format!("{}:{}", row.state.as_str(), row.review_round);
        if let Err(error) = report_line(
            pool,
            &goal_id,
            &format!("delivery-end:{goal_id}:{end}"),
            &body,
        )
        .await
        {
            tracing::warn!(%error, goal = %goal_id, "the delivery result was not posted");
            continue;
        }
        sqlx::query("UPDATE supervisor_deliveries SET reported = ? WHERE goal_id = ?")
            .bind(end)
            .bind(&goal_id)
            .execute(pool)
            .await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every code the driver writes is a lone string literal there: all the snake_case ones and
    /// these single words.
    #[test]
    fn every_reason_code_of_the_driver_has_words() {
        const ONE_WORD: [&str; 5] = ["offline", "conflict", "overlap", "busy", "error"];
        let source = include_str!("delivery_driver.rs");
        let literals: Vec<&str> = source
            .lines()
            .flat_map(|line| line.split('"').skip(1).step_by(2))
            .collect();
        let snake = |word: &&str| {
            word.contains('_') && word.chars().all(|c| c.is_ascii_lowercase() || c == '_')
        };
        let mut codes: Vec<&str> = literals.iter().copied().filter(snake).collect();
        assert!(codes.len() > 30, "the scan found the codes: {codes:?}");
        for word in ONE_WORD {
            assert!(literals.contains(&word), "{word} left the driver");
            codes.push(word);
        }
        for code in codes {
            let words = words_of(code, "", Some("main"), None)
                .unwrap_or_else(|| panic!("no words for {code}"));
            assert!(!words.contains('_'), "{code}: {words}");
        }
    }

    #[test]
    fn a_reason_names_what_stopped_it_in_the_owner_language() {
        let repair = "Commit, delete or ignore these files in this worktree: new.rs";
        let named = words_of("uncommitted_changes", repair, None, None).unwrap();
        assert!(named.ends_with(": new.rs"), "{named}");
        let reason = "uncommitted files in the main checkout overlap: a.txt, b.txt";
        let korean = words_of("overlap", reason, Some("main"), None).unwrap();
        assert!(
            korean.contains("main") && korean.ends_with("a.txt, b.txt"),
            "{korean}"
        );
        crate::locale::with(crate::locale::OwnerLocale::english_utc(), || {
            let english = words_of("overlap", reason, Some("main"), None).unwrap();
            assert_eq!(
                english,
                "uncommitted files in the main checkout would be overwritten: a.txt, b.txt"
            );
        });
    }
}
