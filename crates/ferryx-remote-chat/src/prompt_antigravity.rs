//! Antigravity CLI (agy 1.6.5) prompt family: approval and question screens.
//!
//! Measured live on agy 1.6.5 (`.evidence/chat-live-20261229/AGY-FACTS.md`):
//!
//! * Approvals: `Command`, `Create file`, `File access`, each with numbered rows `1.`, `2.` and
//!   hint `↑/↓ Navigate ...`, footer `esc to cancel ...`. Digit `1`/`2` acts at once (no Enter).
//! * Questions: `Question`, `Question k/m: ...`, single-choice (`1. Tea`) or multi-select
//!   (`1. [ ] Nuts`), with `N. Write-in...` as the last row. Single-choice answers by digit alone;
//!   multi-select toggles by digit and submits with Enter; write-in opens on its digit, then text,
//!   then Enter. Options past 9 have no measured key and are refused.
//! * The first-run folder trust menu has no numbers and no `esc to cancel` footer: the cursor is
//!   moved with the arrows and Enter confirms.

use regex::Regex;
use std::sync::OnceLock;

use super::prompts_core::{
    bare_screen_lines, screen_row_moves, ReferencePromptFamily, ScreenPromptCard,
};
use super::types::{ReferenceKeyStep, ReferencePrompt, ReferencePromptKind};

/// The registry id this family reads.
pub const REFERENCE_ANTIGRAVITY_AGENT: &str = "antigravity";

/// Does this family read a card on a pane this agent names?
pub fn antigravity_reads_agent(agent: &str) -> bool {
    agent == REFERENCE_ANTIGRAVITY_AGENT || agent == "agy"
}

fn option_row_re() -> &'static Regex {
    static CELL: OnceLock<Regex> = OnceLock::new();
    CELL.get_or_init(|| {
        Regex::new(r"^(>\s*)?(\d+)\.\s+(.+)$").expect("antigravity option row regex is valid")
    })
}

fn question_header_re() -> &'static Regex {
    static CELL: OnceLock<Regex> = OnceLock::new();
    CELL.get_or_init(|| {
        Regex::new(r"^Question\s+\d+/\d+:\s*(.+)$")
            .expect("antigravity question header regex is valid")
    })
}

/// The frozen detector shape.
pub fn detect_reference_antigravity_prompt(agent: &str, screen: &str) -> Option<ReferencePrompt> {
    antigravity_reads_agent(agent)
        .then(|| parse_antigravity_prompt(screen))
        .flatten()
        .map(|card| card.prompt)
}

/// Parse the menu agy draws before its first turn in a folder it has not been allowed to read.
fn parse_trust_prompt(lines: &[String]) -> Option<ScreenPromptCard> {
    const QUESTION: &str = "Do you trust the contents of this project?";
    // The last line is the model footer.
    let hint_idx = lines.len().checked_sub(2)?;
    if lines[hint_idx] != "↑/↓ Navigate · enter Confirm" {
        return None;
    }
    let rows = &lines[hint_idx.checked_sub(2)?..hint_idx];
    let selected = rows.iter().position(|row| row.starts_with("> "))?;
    let labels: Vec<String> = rows
        .iter()
        .map(|row| row.strip_prefix("> ").unwrap_or(row).trim().to_string())
        .collect();
    if labels != ["Yes, I trust this folder", "No, exit"] {
        return None;
    }
    let question_idx = lines[..hint_idx - 2].iter().rposition(|l| l == QUESTION)?;
    let folder_idx = lines[..question_idx]
        .iter()
        .rposition(|l| l == "Accessing workspace:")?;
    let option_keys = (0..labels.len())
        .map(|row| {
            let mut keys = screen_row_moves(selected, row);
            keys.push(ReferenceKeyStep::keys(["enter"]));
            Some(keys)
        })
        .collect();
    Some(ScreenPromptCard::new(
        ReferencePromptFamily::Antigravity,
        ReferencePromptKind::Approval,
        "Folder access".to_string(),
        QUESTION.to_string(),
        Some(format!(
            "{}\n{}",
            lines[folder_idx + 1..question_idx].concat(),
            lines[question_idx + 1..hint_idx - 2].join(" ")
        )),
        labels,
        option_keys,
        None,
        Some(selected),
    ))
}

/// Parse an active agy approval or question screen from the bottom up.
pub fn parse_antigravity_prompt(screen: &str) -> Option<ScreenPromptCard> {
    let lines = bare_screen_lines(screen);
    if let Some(card) = parse_trust_prompt(&lines) {
        return Some(card);
    }
    let footer_idx = lines.len().checked_sub(1)?;
    if !lines[footer_idx].starts_with("esc to cancel") {
        return None;
    }
    let hint_idx = footer_idx.checked_sub(1)?;
    if !lines[hint_idx].starts_with("↑/↓ Navigate") {
        return None;
    }

    // Collect numbered option rows above the hint line, joining wrapped continuation lines.
    // Find the first option row (`1. ...` or `> 1. ...`) above `hint_idx`.
    let mut first_opt_idx = None;
    for i in (0..hint_idx).rev() {
        if let Some(caps) = option_row_re().captures(&lines[i]) {
            if &caps[2] == "1" {
                first_opt_idx = Some(i);
                break;
            }
        }
    }
    let first_opt_idx = first_opt_idx?;

    let mut raw_labels: Vec<String> = Vec::new();
    let mut raw_nums: Vec<usize> = Vec::new();
    let mut selected_index: Option<usize> = None;

    for line in &lines[first_opt_idx..hint_idx] {
        if let Some(caps) = option_row_re().captures(line) {
            let num: usize = caps[2].parse().ok()?;
            if num != raw_nums.len() + 1 {
                return None;
            }
            if caps.get(1).is_some() {
                selected_index = Some(raw_nums.len());
            }
            raw_nums.push(num);
            raw_labels.push(caps[3].trim().to_string());
        } else {
            let last = raw_labels.last_mut()?;
            last.push(' ');
            last.push_str(line.trim());
        }
    }

    if raw_labels.is_empty() {
        return None;
    }

    // Parse the header/question/body block above `first_opt_idx`.
    let (kind, title, question, body) = parse_header_above_options(&lines[..first_opt_idx])?;

    // Check for Write-in... as the last row on Question screens.
    let mut custom_keys = None;
    if kind == ReferencePromptKind::Question
        && raw_labels.last().is_some_and(|l| l == "Write-in...")
    {
        let write_in_num = raw_nums.pop()?;
        raw_labels.pop()?;
        if write_in_num <= 9 {
            custom_keys = Some((
                vec![ReferenceKeyStep::typed(write_in_num.to_string())],
                vec![ReferenceKeyStep::keys(["enter"])],
            ));
        }
    }

    let mut labels = Vec::with_capacity(raw_labels.len());
    let mut checked = Vec::with_capacity(raw_labels.len());
    let mut is_multi_select = false;

    for label in raw_labels {
        if let Some(rest) = label.strip_prefix("[ ] ") {
            is_multi_select = true;
            checked.push(false);
            labels.push(rest.to_string());
        } else if let Some(rest) = label
            .strip_prefix("[x] ")
            .or_else(|| label.strip_prefix("[X] "))
            .or_else(|| label.strip_prefix("[✓] "))
        {
            is_multi_select = true;
            checked.push(true);
            labels.push(rest.to_string());
        } else {
            checked.push(false);
            labels.push(label);
        }
    }

    let option_keys = raw_nums
        .iter()
        .map(|&n| {
            if n <= 9 {
                Some(vec![ReferenceKeyStep::typed(n.to_string())])
            } else {
                None
            }
        })
        .collect();

    let mut card = ScreenPromptCard::new(
        ReferencePromptFamily::Antigravity,
        kind,
        title,
        question,
        body,
        labels,
        option_keys,
        custom_keys,
        selected_index,
    );
    if is_multi_select {
        card.prompt.multi_select = true;
        card.checked = checked;
    }
    Some(card)
}

fn parse_header_above_options(
    above: &[String],
) -> Option<(ReferencePromptKind, String, String, Option<String>)> {
    let q_end = above.len();
    if q_end == 0 {
        return None;
    }

    // 1. Approval screens: exact question line right above options.
    let last = above[q_end - 1].as_str();
    if last == "Run this command?" {
        let title_idx = above[..q_end - 1].iter().rposition(|l| l == "Command")?;
        let req_idx = above[title_idx + 1..q_end - 1]
            .iter()
            .position(|l| l == "Requesting permission for:")
            .map(|p| title_idx + 1 + p)?;
        let cmd = above[req_idx + 1..q_end - 1].join(" ");
        let body = (!cmd.is_empty()).then_some(cmd);
        return Some((
            ReferencePromptKind::Approval,
            "Command".to_string(),
            "Run this command?".to_string(),
            body,
        ));
    }

    if last == "Allow creation of this file?" {
        let title_idx = above[..q_end - 1]
            .iter()
            .rposition(|l| l == "Create file")?;
        let body_lines = &above[title_idx + 1..q_end - 1];
        let body = (!body_lines.is_empty()).then(|| body_lines.join("\n"));
        return Some((
            ReferencePromptKind::Approval,
            "Create file".to_string(),
            "Allow creation of this file?".to_string(),
            body,
        ));
    }

    if last == "Allow access to this file?" {
        let title_idx = above[..q_end - 1]
            .iter()
            .rposition(|l| l == "File access")?;
        let body_lines = &above[title_idx + 1..q_end - 1];
        let body = (!body_lines.is_empty()).then(|| body_lines.join("\n"));
        return Some((
            ReferencePromptKind::Approval,
            "File access".to_string(),
            "Allow access to this file?".to_string(),
            body,
        ));
    }

    // 2. Question screen: title "Question" followed by "Question k/m: ...".
    let title_idx = above.iter().rposition(|l| l == "Question")?;
    let q_lines = &above[title_idx + 1..q_end];
    if q_lines.is_empty() || !question_header_re().is_match(&q_lines[0]) {
        return None;
    }
    let question = q_lines.join(" ");
    Some((
        ReferencePromptKind::Question,
        "Question".to_string(),
        question,
        None,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::ReferencePromptAnswer;

    const APPROVAL: &str = include_str!("fixtures/antigravity/prompt/approval.screen");
    const APPROVAL_LONG: &str = include_str!("fixtures/antigravity/prompt/approval-long.screen");
    const APPROVAL_NARROW: &str =
        include_str!("fixtures/antigravity/prompt/approval-narrow.screen");
    const APPROVAL_EDIT: &str = include_str!("fixtures/antigravity/prompt/approval-edit.screen");
    const APPROVAL_READ: &str = include_str!("fixtures/antigravity/prompt/approval-read.screen");
    const QUESTION: &str = include_str!("fixtures/antigravity/prompt/question.screen");
    const QUESTION_MULTI_1: &str =
        include_str!("fixtures/antigravity/prompt/question-multi-1.screen");
    const QUESTION_MULTI_2: &str =
        include_str!("fixtures/antigravity/prompt/question-multi-2.screen");
    const QUESTION_NARROW: &str =
        include_str!("fixtures/antigravity/prompt/question-narrow.screen");

    fn pick(index: u32) -> ReferencePromptAnswer {
        ReferencePromptAnswer {
            option_index: Some(index),
            ..Default::default()
        }
    }

    #[test]
    fn antigravity_command_approval_parses_and_answers_by_digit() {
        let card = parse_antigravity_prompt(APPROVAL).expect("command approval");
        assert_eq!(card.prompt.agent, "antigravity");
        assert_eq!(card.prompt.kind, ReferencePromptKind::Approval);
        assert_eq!(card.prompt.title, "Command");
        assert_eq!(card.prompt.question, "Run this command?");
        assert_eq!(
            card.prompt.body.as_deref(),
            Some("rm -f probe.txt && curl -s https://example.com -o page3.html")
        );
        assert_eq!(
            card.answer_steps(&pick(0)).unwrap(),
            vec![ReferenceKeyStep::typed("1")]
        );
        assert_eq!(
            card.answer_steps(&pick(1)).unwrap(),
            vec![ReferenceKeyStep::typed("2")]
        );
    }

    #[test]
    fn antigravity_long_and_narrow_command_approvals_join_wrapped_lines() {
        let long_card = parse_antigravity_prompt(APPROVAL_LONG).expect("long command approval");
        assert_eq!(
            long_card.prompt.body.as_deref(),
            Some(
                "touch a-very-long-file-name-one a-very-long-file-name-two \
                 a-very-long-file-name-three a-very-long-file-name-four \
                 a-very-long-file-name-five && ls"
            )
        );

        let narrow_card =
            parse_antigravity_prompt(APPROVAL_NARROW).expect("narrow command approval");
        assert_eq!(
            narrow_card.prompt.body.as_deref(),
            Some("rm -f probe.txt && curl -s https://example.com -o page3.html")
        );
    }

    #[test]
    fn antigravity_create_file_and_file_access_approvals_parse() {
        let edit_card = parse_antigravity_prompt(APPROVAL_EDIT).expect("create file approval");
        assert_eq!(edit_card.prompt.title, "Create file");
        assert_eq!(edit_card.prompt.question, "Allow creation of this file?");
        assert!(edit_card
            .prompt
            .body
            .as_deref()
            .unwrap()
            .contains("notes.txt  +1"));
        assert_eq!(
            edit_card.answer_steps(&pick(1)).unwrap(),
            vec![ReferenceKeyStep::typed("2")]
        );

        let read_card = parse_antigravity_prompt(APPROVAL_READ).expect("file access approval");
        assert_eq!(read_card.prompt.title, "File access");
        assert_eq!(read_card.prompt.question, "Allow access to this file?");
        assert!(read_card
            .prompt
            .body
            .as_deref()
            .unwrap()
            .starts_with("Read: "));
        assert_eq!(
            read_card.answer_steps(&pick(0)).unwrap(),
            vec![ReferenceKeyStep::typed("1")]
        );
    }

    #[test]
    fn antigravity_single_choice_and_write_in_work() {
        let card = parse_antigravity_prompt(QUESTION).expect("single choice question");
        assert_eq!(card.prompt.kind, ReferencePromptKind::Question);
        assert_eq!(
            card.prompt.question,
            "Question 1/1: Which drink would you like?"
        );
        assert!(!card.prompt.multi_select);
        assert_eq!(card.prompt.options.len(), 3);
        assert_eq!(card.prompt.custom_option_index, Some(3));
        assert_eq!(
            card.answer_steps(&pick(1)).unwrap(),
            vec![ReferenceKeyStep::typed("2")]
        );

        let write_in = ReferencePromptAnswer {
            custom_text: Some("Matcha".to_string()),
            ..Default::default()
        };
        assert_eq!(
            card.answer_steps(&write_in).unwrap(),
            vec![
                ReferenceKeyStep::typed("4"),
                ReferenceKeyStep::typed("Matcha"),
                ReferenceKeyStep::keys(["enter"]),
            ]
        );
    }

    #[test]
    fn antigravity_multi_step_and_multi_select_toggle_and_submit() {
        let q1 = parse_antigravity_prompt(QUESTION_MULTI_1).expect("question 1/2");
        assert_eq!(
            q1.prompt.question,
            "Question 1/2: What size would you like?"
        );
        assert!(!q1.prompt.multi_select);

        let q2 = parse_antigravity_prompt(QUESTION_MULTI_2).expect("question 2/2");
        assert!(q2.prompt.multi_select);
        assert_eq!(q2.checked, vec![false, false, false]);
        let ans = ReferencePromptAnswer {
            option_indices: Some(vec![0, 2]),
            ..Default::default()
        };
        assert_eq!(
            q2.answer_steps(&ans).unwrap(),
            vec![
                ReferenceKeyStep::typed("1"),
                ReferenceKeyStep::typed("3"),
                ReferenceKeyStep::keys(["enter"]),
            ]
        );
    }

    #[test]
    fn antigravity_narrow_multi_select_joins_wrapped_question_and_labels() {
        let card = parse_antigravity_prompt(QUESTION_NARROW).expect("narrow multi-select");
        assert_eq!(
            card.prompt.question,
            "Question 1/1: Which of these deployment targets should be updated today?"
        );
        assert_eq!(card.prompt.options.len(), 2);
        assert_eq!(
            card.prompt.options[0].label,
            "Production cluster in the Seoul region"
        );
        assert_eq!(
            card.prompt.options[1].label,
            "Staging cluster in the Tokyo region"
        );
    }

    #[test]
    fn antigravity_folder_trust_menu_is_answered_with_arrows() {
        let screen = "Accessing workspace:\n\n/private/tmp/w-a\n\n\
            Do you trust the contents of this project?\n\n\
            Antigravity CLI requires permission to read, edit, and execute files here.\n\n\
            > Yes, I trust this folder\n  No, exit\n\n  ↑/↓ Navigate · enter Confirm\n\
            \x20                    auto · Gemini Neon · xhigh\n";
        let card = parse_antigravity_prompt(screen).expect("the trust menu is a card");
        assert_eq!(card.prompt.kind, ReferencePromptKind::Approval);
        assert_eq!(
            card.prompt.body.as_deref(),
            Some(
                "/private/tmp/w-a\nAntigravity CLI requires permission to read, edit, and \
                 execute files here."
            )
        );
        assert_eq!(
            card.answer_steps(&pick(0)).unwrap(),
            vec![ReferenceKeyStep::keys(["enter"])]
        );
        assert_eq!(
            card.answer_steps(&pick(1)).unwrap(),
            vec![
                ReferenceKeyStep::keys(["down"]),
                ReferenceKeyStep::keys(["enter"])
            ]
        );
        // Answered: the menu stays in scrollback above the composer.
        assert!(parse_antigravity_prompt(&format!("{screen}>\n? for shortcuts  x\n")).is_none());
    }

    #[test]
    fn antigravity_ignores_scrollback_only_and_ordinary_numbered_lists() {
        let scrollback = "\
Create file
  ⎿  User declined the tool call
────────────────────────────────────────────────────────────
>
────────────────────────────────────────────────────────────
? for shortcuts                                  Gemini Helium · low
";
        assert!(parse_antigravity_prompt(scrollback).is_none());

        let numbered_answer = "\
Here are the steps:
1. First step
2. Second step
esc to cancel                                  Gemini Helium · low
";
        assert!(parse_antigravity_prompt(numbered_answer).is_none());
    }
}
