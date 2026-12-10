//! A worker's `BLOCKED:` question, found in the final reply block of its agent's screen.
//!
//! The pane read returns the whole rendered screen, and every agent TUI draws chrome under its
//! last reply: a turn summary (`✻ Baked for 14s`, `Worked for 29s • 4:09 PM`, `TPS …`), notices
//! (right-aligned hints such as `tmux detected · scroll with PgUp/PgDn`, `Update available`, the
//! senpi tmux warning), the composer (`❯`, `›`, omp's `π > ⬢ … ▶───6%───` bar) between rule or box
//! lines, and a footer (`? for shortcuts`, `… mode on · ← for agents`, the senpi path/model meter).
//! [`question_on_screen`] walks up from the bottom past that chrome to the last reply line, scopes
//! the search to the reply below the last submitted-prompt echo, and accepts a `BLOCKED:` line only
//! when nothing but its own soft-wrapped rows follows it. A placeholder answer (`BLOCKED: none`,
//! `n/a`, `-`, or nothing) is not a question.
//!
//! The chrome strings mirror `src-tauri/src/agent_detect/manifests/*.toml` (claude, codex, pi,
//! omo, omp) and the measured screens under `src-tauri/src/agent_detect/fixtures/screens/`; the hub
//! cannot depend on the desktop crate, so they are kept here as a small list. Screens of agents
//! that are not supervisor worker backends (cline, copilot, opencode, and others whose replies sit
//! inside their own frames) are not supported: no question is found there, so their runs are
//! graded as before, never held.

/// How a worker asks the owner: a reply line starting with this, then the question.
pub const BLOCKED_LINE: &str = "BLOCKED:";
/// Longest question carried, in characters.
const QUESTION_MAX: usize = 500;
/// At most this many non-blank status lines sit under a composer (rules and footers).
const COMPOSER_TAIL_MAX: usize = 4;
/// Columns an agent may leave free at the right edge when it word-wraps a reply.
const WRAP_SLACK: usize = 4;
/// A frame (rule or box line) at least this wide gives the screen width.
const FRAME_MIN: usize = 20;
/// A row indented at least this far that reaches the right edge is a right-aligned notice.
const RIGHT_ALIGNED_INDENT: usize = 16;
/// A phrase of the worker contract itself: an echo of the instruction, never a question.
const CONTRACT_ECHO: &str = "followed by the question, then stop";
/// Template answers a worker may fill in after `BLOCKED:` when it has no question.
const PLACEHOLDERS: &[&str] = &["none", "no", "n/a", "na", "nothing", "-", "empty"];

/// Footer text the agents draw under or beside the composer.
const FOOTER_MARKS: &[&str] = &[
    "? for shortcuts",
    "esc to interrupt",
    "for agents",
    "mode on",
    "ctrl+p commands",
    "f2 to view",
    "omo native",
];

/// Notices an agent draws between its reply and the composer, matched ignoring case. A blank-line
/// paragraph holding one of them (the senpi update block, the tmux warning) is chrome as a whole.
const NOTICE_MARKS: &[&str] = &[
    "auto-update failed",
    "update available",
    "warning: tmux",
    "senpi update",
    "set -g extended-keys",
    "context left until auto-compact",
];

/// Key hints of a `·`-separated notice row (`tmux detected · scroll with PgUp/PgDn · …`).
const HINT_MARKS: &[&str] = &["pgup", "scroll", "/mcp", "claude update", "auto-compact"];

/// Marks an agent puts before a reply line or a list item. A row starting with one of these is
/// a new item, never a soft-wrapped continuation.
const ITEM_MARKS: &[char] = &[
    '⏺', '●', '•', '◦', '▸', '▪', '✻', '✶', '✳', '✢', '✔', '✓', '✘', '⎿', '└', '├', '-', '*', '>',
    '❯', '›', '$', '#',
];

/// The question of a pane read (`session.screen.text`), if its worker ended with one.
pub fn blocked_question(read: &serde_json::Value) -> Option<String> {
    question_on_screen(read.pointer("/session/screen/text")?.as_str()?)
}

/// The question a screen ends with: see the module docs.
pub fn question_on_screen(screen: &str) -> Option<String> {
    let lines: Vec<&str> = screen.lines().map(str::trim_end).collect();
    let edge = lines.iter().map(|line| columns(line)).max()?;
    let bottom = composer_at(&lines).unwrap_or(lines.len());
    let reply_end = last_reply_line(&lines, bottom, edge)?;
    let reply_start = echo_end(&lines[..=reply_end]);
    let blocked = (reply_start..=reply_end)
        .rev()
        .find(|&index| blocked_rest(lines[index]).is_some())?;
    let mut question = blocked_rest(lines[blocked])?.trim().to_owned();
    if blocked < reply_end {
        let width = wrap_width(&lines, blocked)?;
        for index in blocked + 1..=reply_end {
            if !continues(lines[index - 1], lines[index], width) {
                return None;
            }
            question.push(' ');
            question.push_str(lines[index].trim());
        }
    }
    let question = question.trim().trim_end_matches(['*', '`']).trim();
    if question.contains(CONTRACT_ECHO) || is_placeholder(question) {
        return None;
    }
    Some(question.chars().take(QUESTION_MAX).collect())
}

fn columns(line: &str) -> usize {
    line.chars().count()
}

/// The last reply line above `bottom`: walks up past trailing chrome lines and notice paragraphs.
/// A `BLOCKED:` line is never chrome.
fn last_reply_line(lines: &[&str], bottom: usize, edge: usize) -> Option<usize> {
    let mut index = bottom;
    while index > 0 {
        index -= 1;
        let line = lines[index];
        if blocked_rest(line).is_some() {
            return Some(index);
        }
        if is_trailing_chrome(line, edge) {
            continue;
        }
        // A paragraph (blank-line bounded, below `bottom`) that holds a notice is chrome whole.
        let start = lines[..index]
            .iter()
            .rposition(|line| line.trim().is_empty())
            .map_or(0, |blank| blank + 1);
        let end = lines[index..bottom]
            .iter()
            .position(|line| line.trim().is_empty())
            .map_or(bottom, |blank| index + blank);
        let paragraph = &lines[start..end];
        if paragraph.iter().any(|line| is_notice(line))
            && !paragraph.iter().any(|line| blocked_rest(line).is_some())
        {
            index = start;
            continue;
        }
        return Some(index);
    }
    None
}

/// The width a reply is wrapped at: the widest frame (a rule or box line), else the widest line
/// other than the `BLOCKED:` row. Without a frame the width is a guess, so a wrap is accepted only
/// when the `BLOCKED:` row itself nearly fills it (at least 90%).
fn wrap_width(lines: &[&str], blocked: usize) -> Option<usize> {
    if let Some(frame) = lines
        .iter()
        .filter(|line| is_frame(line))
        .map(|line| columns(line))
        .max()
    {
        return Some(frame);
    }
    let widest = lines
        .iter()
        .enumerate()
        .filter(|(index, _)| *index != blocked)
        .map(|(_, line)| columns(line))
        .max()?;
    (columns(lines[blocked]) * 10 >= widest * 9).then_some(widest)
}

/// A full-width frame line: a rule, or a box edge from corner to corner.
fn is_frame(line: &str) -> bool {
    let trimmed = line.trim();
    if columns(trimmed) < FRAME_MIN {
        return false;
    }
    is_rule(trimmed)
        || (trimmed.starts_with(['╭', '╰', '├', '┌', '└', '│'])
            && trimmed.ends_with(['╮', '╯', '┤', '┐', '┘', '│']))
}

/// The rest of a line that starts (after spaces and an item mark) with [`BLOCKED_LINE`].
fn blocked_rest(line: &str) -> Option<&str> {
    let line = line.trim_start_matches(|ch: char| {
        ch.is_whitespace() || matches!(ch, '⏺' | '●' | '•' | '◦' | '▸' | '-' | '>' | '*' | '│' | '┃')
    });
    line.strip_prefix(BLOCKED_LINE)
}

/// A template answer (`none`, `N/A.`, `-`, nothing): not a question for the owner.
fn is_placeholder(question: &str) -> bool {
    let answer = question
        .trim_matches(|ch: char| {
            ch.is_whitespace() || matches!(ch, '.' | '!' | '?' | ',' | ';' | ':' | '(' | ')' | '"' | '\'' | '`' | '*' | '_')
        })
        .to_lowercase();
    answer.is_empty() || PLACEHOLDERS.contains(&answer.as_str())
}

/// `row` is a soft-wrapped continuation of `previous`: it is not blank, does not start a new
/// item, `previous` does not end a sentence, and the row's first word did not fit on `previous`.
fn continues(previous: &str, row: &str, width: usize) -> bool {
    let trimmed = row.trim_start();
    if trimmed.is_empty() || trimmed.starts_with(ITEM_MARKS) {
        return false;
    }
    if previous.trim_end().ends_with(['.', '?', '!']) {
        return false;
    }
    let first_word = trimmed.split_whitespace().next().map_or(0, columns);
    columns(previous) + 1 + first_word + WRAP_SLACK > width
}

/// The composer: the last prompt-marker line with only status lines (rules and footers, at most
/// [`COMPOSER_TAIL_MAX`]) below it. `None` when the screen has no composer at its bottom.
fn composer_at(lines: &[&str]) -> Option<usize> {
    let index = lines.iter().rposition(|line| is_prompt_marker(line))?;
    let tail: Vec<&str> = lines[index + 1..]
        .iter()
        .copied()
        .filter(|line| !line.trim().is_empty())
        .collect();
    (tail.len() <= COMPOSER_TAIL_MAX && tail.iter().all(|line| is_status_line(line)))
        .then_some(index)
}

/// A line starting with a prompt marker: a composer or a submitted-prompt echo, or omp's
/// `π > ⬢ …` composer bar.
fn is_prompt_marker(line: &str) -> bool {
    let trimmed = line.trim_start();
    trimmed.starts_with('❯')
        || trimmed.starts_with('›')
        || trimmed == ">"
        || (trimmed.starts_with("π >") && trimmed.contains('▶'))
}

/// The first line of the reply below the last submitted-prompt echo in `lines` (the echo and its
/// wrapped rows run to the first blank line), or 0 when no echo is on screen.
fn echo_end(lines: &[&str]) -> usize {
    let Some(echo) = lines.iter().rposition(|line| {
        let trimmed = line.trim_start();
        (trimmed.starts_with('❯') || trimmed.starts_with('›'))
            && trimmed.chars().nth(1).is_some_and(char::is_whitespace)
            && trimmed.chars().skip(1).any(|ch| !ch.is_whitespace())
    }) else {
        return 0;
    };
    lines[echo + 1..]
        .iter()
        .position(|line| line.trim().is_empty())
        .map_or(lines.len(), |blank| echo + 1 + blank)
}

/// A rule, box edge or bar: only box-drawing, block and space characters.
fn is_rule(line: &str) -> bool {
    let trimmed = line.trim();
    !trimmed.is_empty()
        && trimmed
            .chars()
            .all(|ch| ch.is_whitespace() || ('\u{2500}'..='\u{259F}').contains(&ch))
}

/// A footer line: a known footer mark, or a status bar of `·`/`•`-separated fields.
fn is_status_line(line: &str) -> bool {
    let trimmed = line.trim();
    is_rule(trimmed)
        || FOOTER_MARKS
            .iter()
            .any(|mark| trimmed.to_lowercase().contains(mark))
        || trimmed.contains(" · ")
        || trimmed.contains(" • ")
        || is_context_meter(trimmed)
}

/// A notice line ([`NOTICE_MARKS`]).
fn is_notice(line: &str) -> bool {
    let lower = line.to_lowercase();
    NOTICE_MARKS.iter().any(|mark| lower.contains(mark))
}

/// The senpi/omo context meter (`31K/400K (7.7%)`, `?/0 (0.0%) (auto)`).
fn is_context_meter(line: &str) -> bool {
    line.split_whitespace().zip(line.split_whitespace().skip(1)).any(|(amount, share)| {
        let fraction = amount.split_once('/').is_some_and(|(used, total)| {
            let number = |text: &str| {
                let text = text.trim_end_matches(['k', 'K', 'm', 'M']);
                text == "?" || text.parse::<f64>().is_ok()
            };
            number(used) && number(total)
        });
        fraction && share.starts_with('(') && share.ends_with("%)")
    })
}

/// Chrome between an agent's last reply and its composer: blank lines, rules, footers, the
/// turn summary (`✻ Baked for 14s · done`, `Worked for 29s • 4:09 PM`, a bare `4:08 PM`,
/// `TPS 226.3 tok/s…`), notices, `·` rows of key hints, and rows right-aligned to the screen's
/// right edge `edge` (Claude's notices, omp's session title).
fn is_trailing_chrome(line: &str, edge: usize) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty() || is_rule(trimmed) || is_notice(trimmed) || is_context_meter(trimmed) {
        return true;
    }
    let lower = trimmed.to_lowercase();
    // A footer mark counts only on a status-shaped line, so a reply that says "mode on" stays.
    let footer = FOOTER_MARKS.iter().any(|mark| lower.contains(mark))
        && (trimmed.contains('·')
            || trimmed.contains('•')
            || trimmed.contains("? for shortcuts")
            || trimmed.contains("esc to"));
    let hints = trimmed.contains(" · ") && HINT_MARKS.iter().any(|mark| lower.contains(mark));
    let indent = columns(line) - columns(line.trim_start());
    let right_aligned = indent >= RIGHT_ALIGNED_INDENT && columns(line) + 2 >= edge;
    if footer || hints || right_aligned {
        return true;
    }
    let words: Vec<&str> = trimmed.split_whitespace().collect();
    // Claude's turn summary: a spinner glyph, a verb, `for <duration>`.
    let summary = matches!(words.first(), Some(&("✻" | "✶" | "✳" | "✢" | "·" | "*")))
        && words.get(2) == Some(&"for")
        && words.get(3).is_some_and(|word| is_duration(word));
    // Codex's turn summary and its bare clock line.
    let worked = words.first() == Some(&"Worked")
        && words.get(1) == Some(&"for")
        && words.get(2).is_some_and(|word| is_duration(word));
    let clock = words.len() <= 2 && words.first().is_some_and(|word| is_clock(word));
    // senpi's per-turn throughput line.
    let throughput = words.first() == Some(&"TPS") && trimmed.contains("tok/s");
    summary || worked || clock || throughput
}

/// `14s`, `1m`, `2h`, `<1s`, `1m 2s`'s first part.
fn is_duration(word: &str) -> bool {
    let word = word.trim_start_matches('<');
    let digits = word.trim_end_matches(['s', 'm', 'h', ',', '·']);
    !digits.is_empty() && digits.len() < word.len() && digits.chars().all(|ch| ch.is_ascii_digit())
}

/// `4:08` (followed by `PM`/`AM` or nothing).
fn is_clock(word: &str) -> bool {
    word.split_once(':').is_some_and(|(hours, minutes)| {
        !hours.is_empty()
            && hours.len() <= 2
            && minutes.len() == 2
            && hours.chars().chain(minutes.chars()).all(|ch| ch.is_ascii_digit())
    })
}

/// The five labels of a worker's final report, in order: what the run achieved, what it changed,
/// the checks it actually ran with their results, the checks it did not run and why, and what
/// the next person needs to know.
pub const REPORT_LABELS: [&str; 5] = ["Result", "Changes", "Checks run", "Checks not run", "Handoff"];

/// The labels missing from the final report on a pane read (`session.screen.text`): each must
/// start a line of the reply below the last submitted-prompt echo, followed by a colon (list
/// marks and markdown emphasis before it are ignored). An unreadable screen misses all of them.
pub fn report_gaps(read: &serde_json::Value) -> Vec<&'static str> {
    match read.pointer("/session/screen/text").and_then(|text| text.as_str()) {
        Some(screen) => report_gaps_on_screen(screen),
        None => REPORT_LABELS.to_vec(),
    }
}

/// [`report_gaps`] of one screen's text.
pub fn report_gaps_on_screen(screen: &str) -> Vec<&'static str> {
    let lines: Vec<&str> = screen.lines().map(str::trim_end).collect();
    // The reply ends above the composer and its chrome, and starts below the last prompt echo
    // above it, as for a `BLOCKED:` question: a composer's placeholder is not an echo.
    let edge = lines.iter().map(|line| columns(line)).max().unwrap_or(0);
    let bottom = composer_at(&lines).unwrap_or(lines.len());
    let end = last_reply_line(&lines, bottom, edge).map_or(lines.len(), |last| last + 1);
    let start = echo_end(&lines[..end]).min(end);
    let labelled: Vec<String> = lines[start..end]
        .iter()
        .map(|line| {
            line.trim_start()
                .trim_start_matches(|ch: char| ITEM_MARKS.contains(&ch) || ch == '#' || ch.is_whitespace())
                .trim_start_matches(['*', '_', '`'])
                .to_lowercase()
        })
        .collect();
    REPORT_LABELS
        .into_iter()
        .filter(|label| {
            let label = label.to_lowercase();
            !labelled.iter().any(|line| {
                line.strip_prefix(label.as_str())
                    .map(|rest| rest.trim_start_matches(['*', '_', '`']))
                    .is_some_and(|rest| rest.starts_with(':'))
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_final_report_needs_all_five_labelled_parts_below_the_prompt() {
        let full = "❯ fix the build\n\n⏺ Result: the build passes\n- **Changes:** src/lib.rs\n  Checks run: cargo test (ok)\n  Checks not run: none\n  Handoff: nothing open\n";
        assert!(report_gaps_on_screen(full).is_empty(), "{:?}", report_gaps_on_screen(full));
        let partial = "❯ fix the build\n\nResult: done\nChecks run: cargo test\n";
        assert_eq!(report_gaps_on_screen(partial), vec!["Changes", "Checks not run", "Handoff"]);
        // Labels inside the echoed instruction are not the worker's report.
        let echoed = "❯ Result: x\n  Changes: y\n  Checks run: z\n  Checks not run: w\n  Handoff: v\n\nall done";
        assert_eq!(report_gaps_on_screen(echoed).len(), 5);
        assert_eq!(report_gaps(&serde_json::json!({})).len(), 5);
    }

    macro_rules! screen {
        ($name:literal) => {
            include_str!(concat!(
                "../../../../src-tauri/src/agent_detect/fixtures/screens/",
                $name,
                ".screen"
            ))
        };
    }

    const CLAUDE_DONE: &str = screen!("claude/done");
    const CODEX_DONE: &str = screen!("codex/done");

    /// The measured screens of the worker backends (claude, codex, pi, omp), each with the text
    /// its last reply line contains, and the prefixes of a new reply line and its wrapped rows.
    const REAL: [(&str, &str, &str, &str, &str); 7] = [
        ("claude/done", screen!("claude/done"), "It doesn't affect this ls command.", "⏺ ", "  "),
        ("claude/after-turn-idle", screen!("claude/after-turn-idle"), "plain ls.", "⏺ ", "  "),
        ("claude/resumed", screen!("claude/resumed"), "contains the current date", "⏺ ", "  "),
        ("codex/done", screen!("codex/done"), "Command completed successfully.", "• ", "  "),
        ("pi/done", screen!("pi/done"), "now exists as an empty file", " ", " "),
        ("pi/resumed", screen!("pi/resumed"), "now exists as an empty file", " ", " "),
        ("omp/idle-after-turn", screen!("omp/idle-after-turn"), "Done. The command ran.", " ", " "),
    ];

    const QUESTION: &str = "Which staging token should the verifier use?";

    /// `screen` with `rows` inserted right after the last line containing `anchor`.
    fn after(screen: &str, anchor: &str, rows: &[&str]) -> String {
        let mut lines: Vec<String> = screen.lines().map(str::to_owned).collect();
        let at = lines
            .iter()
            .rposition(|line| line.contains(anchor))
            .unwrap_or_else(|| panic!("no line contains {anchor:?}"))
            + 1;
        for (offset, row) in rows.iter().enumerate() {
            lines.insert(at + offset, (*row).to_owned());
        }
        lines.join("\n")
    }

    /// Every real screen with a blank line and `rows` added as the end of its last reply, in that
    /// agent's own reply indentation.
    fn with_reply(rows: &[&str]) -> Vec<(&'static str, String)> {
        REAL.iter()
            .map(|&(name, screen, anchor, prefix, rest)| {
                let mut block = vec![String::new()];
                for (index, row) in rows.iter().enumerate() {
                    let lead = if index == 0 { prefix } else { rest };
                    block.push(if row.is_empty() { String::new() } else { format!("{lead}{row}") });
                }
                let refs: Vec<&str> = block.iter().map(String::as_str).collect();
                (name, after(screen, anchor, &refs))
            })
            .collect()
    }

    #[test]
    fn the_unmodified_screens_ask_nothing() {
        for (name, screen, ..) in REAL {
            assert_eq!(question_on_screen(screen), None, "{name}");
        }
    }

    /// Above each agent's turn summary, notices (Claude's tmux hint, the senpi tmux warning and
    /// update block, omp's bar) and composer.
    #[test]
    fn a_blocked_line_above_each_agents_chrome_is_found() {
        let line = format!("BLOCKED: {QUESTION}");
        for (name, screen) in with_reply(&[line.as_str()]) {
            assert_eq!(question_on_screen(&screen).as_deref(), Some(QUESTION), "{name}:\n{screen}");
        }
    }

    /// Claude's summary and composer stay below a BLOCKED reply directly above the composer too.
    #[test]
    fn a_blocked_line_directly_above_the_composer_is_found() {
        let line = format!("⏺ BLOCKED: {QUESTION}");
        let screen = after(CLAUDE_DONE, "✻ Baked for 14s", &["", line.as_str()]);
        assert_eq!(question_on_screen(&screen).as_deref(), Some(QUESTION), "{screen}");
    }

    /// Notices Claude right-aligns or writes as key hints between the reply and the composer.
    #[test]
    fn claude_notices_under_the_reply_are_chrome() {
        let line = format!("⏺ BLOCKED: {QUESTION}");
        let edge = 120;
        for notice in [
            "Context left until auto-compact: 8%",
            "Update available! Run: claude update",
            "✘ Auto-update failed · Run claude doctor",
        ] {
            let right = format!("{}{notice}", " ".repeat(edge - notice.chars().count()));
            let screen = after(CLAUDE_DONE, "It doesn't affect this ls command.", &["", line.as_str()]);
            let screen = after(&screen, "✻ Baked for 14s", &[right.as_str()]);
            assert_eq!(question_on_screen(&screen).as_deref(), Some(QUESTION), "{notice}:\n{screen}");
        }
    }

    /// A question longer than the pane is word-wrapped by the agent at the screen width: its rows
    /// are joined back into one question.
    #[test]
    fn soft_wrapped_rows_are_joined_into_the_question() {
        let words = "The verifier needs a staging token and none is in the vault, the environment or the \
                     repository secrets; should I use the shared QA token from the team vault or wait for \
                     a new one from the platform team before I continue?";
        for (name, screen, anchor, prefix, rest) in REAL {
            let width = screen.lines().map(|line| line.chars().count()).max().unwrap();
            // Word-wrap "BLOCKED: <words>" at width - 2, as the agents leave a margin.
            let mut rows: Vec<String> = vec![format!("{prefix}BLOCKED:")];
            for word in words.split_whitespace() {
                let last = rows.last_mut().unwrap();
                if last.chars().count() + 1 + word.chars().count() > width - 2 {
                    rows.push(format!("{rest}{word}"));
                } else {
                    last.push(' ');
                    last.push_str(word);
                }
            }
            assert!(rows.len() >= 2, "{name}: the question must wrap");
            let mut block = vec![String::new()];
            block.extend(rows);
            let refs: Vec<&str> = block.iter().map(String::as_str).collect();
            let screen = after(screen, anchor, &refs);
            assert_eq!(question_on_screen(&screen).as_deref(), Some(words), "{name}:\n{screen}");
        }
    }

    #[test]
    fn a_mention_on_the_same_chrome_is_not_a_question() {
        for (name, screen) in with_reply(&["NOT BLOCKED: fine"]) {
            assert_eq!(question_on_screen(&screen), None, "{name}:\n{screen}");
        }
        // A later reply line after the BLOCKED line: the worker went on, so it is not a question.
        let line = format!("BLOCKED: {QUESTION}");
        for (name, screen) in with_reply(&[line.as_str(), "", "Found it in .env.example; continuing."]) {
            assert_eq!(question_on_screen(&screen), None, "{name}:\n{screen}");
        }
        // A row under a BLOCKED line that ends its sentence is a new line, not a soft wrap.
        for (name, screen) in with_reply(&[line.as_str(), "Continuing with the default token."]) {
            assert_eq!(question_on_screen(&screen), None, "{name}:\n{screen}");
        }
    }

    /// A template answer is not a question: the run is graded normally.
    #[test]
    fn a_placeholder_blocked_line_is_not_a_question() {
        for answer in ["none", "None.", "NONE!", "n/a", "N/A.", "na", "no", "nothing", "-", "empty", "(none)", "`none`", ""] {
            let line = format!("BLOCKED: {answer}");
            for (name, screen) in with_reply(&[line.trim_end()]) {
                assert_eq!(question_on_screen(&screen), None, "{answer:?} on {name}:\n{screen}");
            }
        }
        // A real question that starts like a placeholder still counts.
        let line = "BLOCKED: None of the tokens work; which one should I request?";
        for (name, screen) in with_reply(&[line]) {
            assert_eq!(
                question_on_screen(&screen).as_deref(),
                Some("None of the tokens work; which one should I request?"),
                "{name}"
            );
        }
    }

    /// Codex with its update banner scrolled off and no warnings footer has no frame: the widest
    /// line is the BLOCKED row itself, so the width is unknown. A finished sentence row under it
    /// is never joined, and a short BLOCKED row is never joined either.
    #[test]
    fn codex_without_its_banner_never_joins_a_new_sentence() {
        let bare: String = CODEX_DONE
            .lines()
            .skip_while(|line| !line.contains("OpenAI Codex"))
            .map(|line| line.split("⚠").next().unwrap_or("").trim_end())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!bare.lines().any(is_frame), "{bare}");
        for rows in [
            [
                "• BLOCKED: Should I overwrite created.txt or keep the old one from the previous run in place?",
                "  Found the answer in the README, so I kept it and finished.",
            ],
            [
                "• BLOCKED: should I overwrite created.txt or keep it",
                "  found the answer in the README so I kept it",
            ],
        ] {
            let screen = after(&bare, "Command completed successfully.", &["", rows[0], rows[1]]);
            assert_eq!(question_on_screen(&screen), None, "{screen}");
        }
        // The same BLOCKED row alone is a question.
        let screen = after(
            &bare,
            "Command completed successfully.",
            &["", "• BLOCKED: Should I overwrite created.txt or keep the old one?"],
        );
        assert_eq!(
            question_on_screen(&screen).as_deref(),
            Some("Should I overwrite created.txt or keep the old one?")
        );
        // On a bare shell screen too.
        assert_eq!(
            question_on_screen("BLOCKED: should I continue?\nanswered in the config, continuing"),
            None
        );
    }

    /// The echoed instruction contains "`BLOCKED:` followed by the question"; a wrap right before
    /// the marker gives a row that starts with it. The echo is above the reply, and a contract row
    /// left in the reply region is refused by its own wording.
    #[test]
    fn the_echoed_instruction_is_never_a_question() {
        let wrapped = [
            "❯ Create result.txt containing READY. When you finish, end with a summary of at most three sentences. If you need the",
            "  owner, write one line starting with `",
            "  BLOCKED:` followed by the question, then stop. After you finish, stay idle: do not poll or start other work.",
        ];
        let mut screen = after(CLAUDE_DONE, "run the shell command: ls -la", &wrapped);
        // Drop the original echo line so the wrapped instruction is the last prompt echo.
        screen = screen.replacen("❯ run the shell command: ls -la\n", "", 1);
        assert_eq!(question_on_screen(&screen), None, "{screen}");

        // Nothing replied yet: the instruction's last paragraph sits right above the chrome.
        let bare = [
            "",
            "BLOCKED:` followed by the question, then stop. After you finish, stay idle: do not poll or start other work.",
        ];
        let screen = after(CLAUDE_DONE, "It doesn't affect this ls command.", &bare);
        assert_eq!(question_on_screen(&screen), None, "{screen}");
    }

    #[test]
    fn a_bare_shell_screen_without_chrome_still_works() {
        let screen = format!("$ sh verify.sh\nverify.sh: needs a token\n\nBLOCKED: {QUESTION}\n\n");
        assert_eq!(question_on_screen(&screen).as_deref(), Some(QUESTION));
        assert_eq!(question_on_screen("all checks passed\nNOT BLOCKED: fine\n"), None);
    }
}
