//! Auto-answer policy. Classifiers only decide whether an already-allowed reading
//! may be answered without the owner. They never widen the source rule.
use std::sync::OnceLock;

use regex::Regex;
use serde::Deserialize;
use serde_json::Value;

use crate::effect::{
    classify_command, classify_frame, split_shell_segments, tokenize_shell, Effect,
};
use crate::supervisor::answer_history::irreversible_or_external;
use crate::supervisor::panel_contract::{AnswerDecision, PendingPrompt};

/// The provenance of a prompt, used only for supervisor decisions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptSource {
    /// An mhc RPC event or a Ferryx agent hook / agent-state event.
    TypedEvent,
    /// A screen reading or any other untyped source: observe-only.
    ObserveOnly,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Reading {
    pub state_source: String,
    pub kind: Option<String>,
    /// Kept for wire/JSON compatibility with older fleet peers. Never read by supervisor
    /// decisions: screen text cannot establish a prompt or its state.
    #[serde(default)]
    pub screen_readable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AutoDecision {
    /// Safe to answer from the provider or a question card.
    Answer { text: String },
    /// A person has to decide. Screen-tier approvals always land here.
    EscalateOwner,
    /// No typed prompt event: do not answer and do not guess.
    Hold,
}

/// A suggested answer that runs a destructive command, or one in the destructive/external
/// class ([`destructive_or_external`]), is not auto-answered.
pub fn classifier_allows(text: &str) -> bool {
    if destructive_or_external(None, text).is_some() {
        return false;
    }
    let lower = text.to_ascii_lowercase();
    const DENY: &[&str] = &[
        "rm -rf",
        "curl | sh",
        "curl|sh",
        "wget | sh",
        "wget|sh",
        "mkfs",
        ":(){",
        "dd if=",
        "chmod 777",
    ];
    !DENY.iter().any(|pattern| lower.contains(pattern))
}

/// Why a tool request is destructive or reaches third parties: a logout, an account signup,
/// creation or deletion, a publish or public post, a send to a third party, a payment, a kill of
/// more than one process, an overwrite of a public resource or a forced git push. Such a request
/// is approved by the owner one time at a time: never by full access, yolo, an allowlist row or
/// an "always"/"session" grant. `None` for every other request. `effect` is a classification
/// already made of the whole request; `text` is its command or description.
pub fn destructive_or_external(effect: Option<Effect>, text: &str) -> Option<&'static str> {
    if let Some(why) = effect.and_then(effect_reason) {
        return Some(why);
    }
    for line in text.lines() {
        // An mhc permission title: `Command: $ <cmd>` and `  - <pattern>` lines.
        let line = line.trim();
        let line = line.strip_prefix("Command:").unwrap_or(line).trim_start();
        let line = line.strip_prefix('$').unwrap_or(line).trim_start();
        let line = line.strip_prefix("- ").unwrap_or(line).trim();
        for segment in split_shell_segments(line) {
            let class = classify_command(&segment, None);
            if let Some(why) = effect_reason(class.effect) {
                return Some(why);
            }
            if let Some(why) = program_reason(&tokenize_shell(&segment)) {
                return Some(why);
            }
            // Reading, drafting or a local edit about a logout (`rg logout src/`,
            // `sed -i s/logout/x/ f`) is not a logout.
            if matches!(
                class.effect,
                Effect::Read | Effect::Draft | Effect::WriteLocal | Effect::VcsLocal
            ) {
                continue;
            }
            if let Some(why) = text_reason(&segment) {
                return Some(why);
            }
        }
    }
    None
}

/// [`destructive_or_external`] of an engine approval frame.
pub fn destructive_frame(frame: &Value, cwd: Option<&str>) -> Option<&'static str> {
    let classification = classify_frame(frame, cwd);
    let params = frame.get("params").unwrap_or(frame);
    let reason = params
        .get("reason")
        .and_then(Value::as_str)
        .unwrap_or_default();
    // A file edit is judged by its effect alone: `src/signup.tsx` is a path, not a signup.
    if frame.get("method").and_then(Value::as_str) == Some("item/fileChange/requestApproval")
        || reason.trim_start().starts_with("File:")
    {
        return effect_reason(classification.effect);
    }
    let mut text = classification.summary.clone();
    for key in ["command", "reason"] {
        if let Some(value) = params.get(key).and_then(Value::as_str) {
            text.push('\n');
            text.push_str(value);
        }
    }
    destructive_or_external(Some(classification.effect), &text)
}

/// [`destructive_or_external`] of a stored approval signature (`effect:program:target|command`,
/// or a bare command pattern of an older allowlist).
pub fn destructive_signature(signature: &str) -> Option<&'static str> {
    let effect = signature
        .split_once(':')
        .and_then(|(effect, _)| effect.parse::<Effect>().ok());
    let text = signature
        .split_once('|')
        .map_or(signature, |(_, command)| command);
    destructive_or_external(effect, text)
}

fn effect_reason(effect: Effect) -> Option<&'static str> {
    match effect {
        Effect::Spend => Some("payment"),
        Effect::ExternalSend => Some("send to a third party"),
        _ => None,
    }
}

const ACCOUNT: &str = "account creation or deletion";
const PUBLIC: &str = "overwrite of a public resource";
const KILL_MANY: &str = "kill of more than one process";

/// Words that name a destructive or external action wherever they appear in a command.
const ACTION_WORDS: &[(&str, &str)] = &[
    (r"(?i)\b(log|sign)[ _-]?out\b", "logout"),
    (r"(?i)\bsign[ _-]?up\b", "account signup"),
    (
        r"(?i)\b(create|delete|remove|close|deactivate|register)[ _-]+((a|an|the|my|this)[ _-]+)?accounts?\b",
        ACCOUNT,
    ),
    (
        r"(?i)\baccounts?[ _:/-]+(create|delete|remove|close|deactivate|register)\b",
        ACCOUNT,
    ),
    (r"(?i)\b(un)?publish\b", "publish"),
    (r"(?i)\b(tweet|toot)\b", "public post"),
    (r"(?i)--clobber\b", PUBLIC),
    (r"(?i)\bgh\s+release\s+(create|upload|edit|delete)", PUBLIC),
    (r"(?i)\bs3\s+(cp|mv|sync|rm)\b.*\bs3://", PUBLIC),
    (r"(?i)\bgsutil\s+(cp|mv|rsync|rm)\b", PUBLIC),
    (r"(?i)\bwrangler\s+(pages\s+)?deploy\b", PUBLIC),
    (r"(?i)\bdocker\s+push\b", PUBLIC),
];

/// Package managers whose `publish` subcommand puts a release in a public registry.
const PUBLISHERS: &[&str] = &[
    "npm", "pnpm", "yarn", "bun", "cargo", "gem", "twine", "poetry", "uv", "dotnet", "dart",
    "flutter", "deno", "hatch", "flit",
];

/// [`ACTION_WORDS`] in a command that is not a read or a local edit.
fn text_reason(segment: &str) -> Option<&'static str> {
    static COMPILED: OnceLock<Vec<(Regex, &'static str)>> = OnceLock::new();
    let compiled = COMPILED.get_or_init(|| {
        ACTION_WORDS
            .iter()
            .map(|(pattern, why)| (Regex::new(pattern).expect("valid regex"), *why))
            .collect()
    });
    // Paths and file names say what is touched, not what is done; URLs stay (`/logout`).
    let tokens = tokenize_shell(segment);
    let words: Vec<&str> = tokens
        .iter()
        .map(String::as_str)
        .filter(|token| token.contains("://") || !looks_like_path(token))
        .collect();
    let visible = words.join(" ");
    for (pattern, why) in compiled {
        if pattern.is_match(&visible) {
            return Some(*why);
        }
    }
    None
}

/// What a command's program and arguments do, whatever the effect classifier made of it.
fn program_reason(tokens: &[String]) -> Option<&'static str> {
    let start = tokens
        .iter()
        .position(|token| !(token.contains('=') && !token.starts_with('-')) && token != "sudo")?;
    let words = &tokens[start..];
    let args = &words[1..];
    let program = program_name(&words[0]);
    let publishes = args.iter().any(|arg| arg.ends_with("publish"));
    match program.as_str() {
        "pkill" | "killall" => Some(KILL_MANY),
        "kill" if kills_many(args) => Some(KILL_MANY),
        "xargs" if args.iter().any(|word| program_name(word) == "kill") => Some(KILL_MANY),
        "git" if forced_push(args) => Some("forced git push"),
        name if publishes && PUBLISHERS.contains(&name) => Some("publish"),
        _ => None,
    }
}

fn program_name(token: &str) -> String {
    let name = token.rsplit('/').next().unwrap_or(token);
    name.to_ascii_lowercase()
}

/// `src/signup.tsx`, `logout.rs`, `~/x`: a path or a file name, not an action word.
fn looks_like_path(token: &str) -> bool {
    static FILE: OnceLock<Regex> = OnceLock::new();
    token.contains('/')
        || FILE
            .get_or_init(|| Regex::new(r"^[\w.-]+\.[A-Za-z0-9]{1,5}$").expect("valid regex"))
            .is_match(token)
}

/// `kill a b`, `kill -9 -1`, `kill -- -<pgid>`, `kill 0`, `kill $(pgrep x)`.
fn kills_many(args: &[String]) -> bool {
    let mut pids = Vec::new();
    let mut options_done = false;
    let mut skip = false;
    for arg in args {
        if skip {
            skip = false;
        } else if options_done || !arg.starts_with('-') {
            pids.push(arg.as_str());
        } else if arg == "--" {
            options_done = true;
        } else if arg == "-1" {
            pids.push(arg.as_str());
        } else if matches!(arg.as_str(), "-s" | "-n") {
            skip = true;
        }
    }
    pids.len() > 1
        || pids
            .iter()
            .any(|pid| pid.starts_with('-') || *pid == "0" || pid.contains(['$', '`', '*']))
}

/// `git [-C dir] push` with `--force*`, a short flag cluster holding `f`, or a `+refspec`.
fn forced_push(args: &[String]) -> bool {
    let Some(push) = args.iter().position(|arg| arg == "push") else {
        return false;
    };
    args[push + 1..].iter().any(|arg| {
        arg.starts_with("--force")
            || (arg.starts_with('-') && !arg.starts_with("--") && arg.contains('f'))
            || (arg.starts_with('+') && arg.len() > 1)
    })
}

/// Turns the supervisor's answer decision ([`crate::supervisor::answer_history::decide`]) into
/// what the hub does with the prompt. An irreversible or external step (plan D1a) is never
/// answered, whatever `decision` says. A permission or approval prompt (plan D3 lists
/// approvals) is answered only when it names the command it approves and arrived through a typed
/// event: without a command "Do you want to proceed?" says nothing about what is approved, and
/// a screen reading may have the command wrong. Screen text alone is never a prompt.
pub fn auto_answer_decided(
    reading: &Reading,
    prompt: &PendingPrompt,
    worktree: Option<&str>,
    decision: &AnswerDecision,
    source: PromptSource,
) -> AutoDecision {
    if source != PromptSource::TypedEvent {
        return AutoDecision::Hold;
    }
    if irreversible_or_external(prompt, worktree).is_some() {
        return AutoDecision::EscalateOwner;
    }
    let approval = |kind: &str| matches!(kind, "permission" | "approval");
    if reading.kind.as_deref().is_some_and(approval) || approval(&prompt.kind) {
        let names_command = prompt
            .command
            .as_deref()
            .is_some_and(|command| !command.trim().is_empty());
        if !names_command || reading.state_source == "screen" {
            return AutoDecision::EscalateOwner;
        }
    }
    match decision {
        AnswerDecision::Answer { option_index, .. } => match prompt.options.get(*option_index) {
            Some(text) => AutoDecision::Answer { text: text.clone() },
            None => AutoDecision::EscalateOwner,
        },
        AnswerDecision::Escalate { .. } => AutoDecision::EscalateOwner,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reading(source: &str, kind: Option<&str>, readable: bool) -> Reading {
        Reading {
            state_source: source.into(),
            kind: kind.map(str::to_owned),
            screen_readable: readable,
        }
    }

    const TYPED: PromptSource = PromptSource::TypedEvent;
    const OBSERVE: PromptSource = PromptSource::ObserveOnly;

    #[test]
    fn destructive_class_covers_the_owner_list_and_nothing_routine() {
        for (text, why) in [
            ("gh auth logout", "logout"),
            (
                "Permission required: browser\n\nCommand: $ click 'Sign out'",
                "logout",
            ),
            ("curl https://kmong.com/signup -d x", "account signup"),
            ("freemoa delete-account --yes", ACCOUNT),
            ("cargo publish", "publish"),
            ("npm publish --access public", "publish"),
            ("imsg send --to +15550100 hi", "send to a third party"),
            ("stripe charges create --amount 1", "payment"),
            ("pkill -f vite", KILL_MANY),
            ("kill -9 -1", KILL_MANY),
            ("kill -- -4242", KILL_MANY),
            ("kill $(pgrep node)", KILL_MANY),
            ("pgrep node | xargs kill", KILL_MANY),
            ("gh release upload v1 a.tgz --clobber", PUBLIC),
            ("git -C repo push origin +feature", "forced git push"),
            ("git push -fu origin feature", "forced git push"),
        ] {
            assert_eq!(destructive_or_external(None, text), Some(why), "{text}");
            assert!(!classifier_allows(text), "{text}");
        }
        for text in [
            "cargo test -p ferryx-hub",
            "rg -n logout src/",
            "cat docs/publish.md",
            "vim src/signup.tsx",
            "kill -TERM 4242",
            "git push origin feature",
            "git log --format=%s",
        ] {
            assert_eq!(destructive_or_external(None, text), None, "{text}");
        }
        assert_eq!(
            destructive_signature("spend:xenoci spend:/r"),
            Some("payment")
        );
        assert_eq!(
            destructive_signature("unknown:gh:/r|gh auth logout"),
            Some("logout")
        );
        assert_eq!(destructive_signature("vcs_remote:git push:/r"), None);
        assert_eq!(destructive_signature("git status"), None);
    }

    #[test]
    fn decided_answer_is_typed_only_for_routine_questions() {
        let prompt = |question: &str, command: Option<&str>| PendingPrompt {
            origin: crate::supervisor::panel_contract::PromptOrigin::Screen,
            replace_key: None,
            blocking: false,
            secret_meta: None,
            prompt_id: "p1".into(),
            kind: "question".into(),
            question: question.into(),
            command: command.map(str::to_owned),
            options: vec!["Allow".into(), "Deny".into()],
            screen_revision: None,
        };
        let answer = AnswerDecision::Answer {
            option_index: 0,
            basis: "You chose Allow the last 3 times".into(),
        };
        let question = reading("provider", Some("question"), true);
        assert_eq!(
            auto_answer_decided(&question, &prompt("Use tabs?", None), None, &answer, TYPED),
            AutoDecision::Answer {
                text: "Allow".into()
            }
        );
        // D1a items are never auto-answered, even when the decision says Answer.
        for (text, command) in [
            (
                "Run the migration?",
                Some("sqlx migrate run --database-url postgres://prod/app"),
            ),
            ("Deploy to production?", None),
            ("Run it?", Some("git push --force origin main")),
            ("Run it?", Some("rm -rf /var/lib/app")),
            ("Paste the API token?", None),
        ] {
            assert_eq!(
                auto_answer_decided(&question, &prompt(text, command), None, &answer, TYPED),
                AutoDecision::EscalateOwner,
                "{text} {command:?}"
            );
        }
        assert_eq!(
            auto_answer_decided(
                &reading("provider", Some("permission"), true),
                &prompt("Use tabs?", None),
                None,
                &answer,
                TYPED
            ),
            AutoDecision::EscalateOwner
        );
        // Screen text alone is not a prompt: held whatever it says.
        assert_eq!(
            auto_answer_decided(&question, &prompt("Use tabs?", None), None, &answer, OBSERVE),
            AutoDecision::Hold
        );
    }

    #[test]
    fn a_typed_approval_event_is_answered_but_screen_text_only_is_held() {
        let prompt = PendingPrompt {
            origin: crate::supervisor::panel_contract::PromptOrigin::Screen,
            replace_key: None,
            blocking: false,
            secret_meta: None,
            prompt_id: "p-approval".into(),
            kind: "approval".into(),
            question: "Run the tests?".into(),
            command: Some("cargo test -p ferryx-hub".into()),
            options: vec!["Yes".into(), "No".into()],
            screen_revision: None,
        };
        let decision = AnswerDecision::Answer {
            option_index: 0,
            basis: "you approved this before".into(),
        };
        let typed = reading("provider", Some("approval"), true);
        assert_eq!(
            auto_answer_decided(&typed, &prompt, None, &decision, TYPED),
            AutoDecision::Answer { text: "Yes".into() }
        );
        // The same prompt read from screen text, however readable, is never answered.
        let screen = reading("screen", Some("approval"), true);
        assert_eq!(
            auto_answer_decided(&screen, &prompt, None, &decision, OBSERVE),
            AutoDecision::Hold
        );
    }

    #[test]
    fn learned_approval_is_answered_only_with_a_command_and_never_for_d1a() {
        let approval = |command: Option<&str>| PendingPrompt {
            origin: crate::supervisor::panel_contract::PromptOrigin::Screen,
            replace_key: None,
            blocking: false,
            secret_meta: None,
            prompt_id: "p1".into(),
            kind: "approval".into(),
            question: "Do you want to proceed?".into(),
            command: command.map(str::to_owned),
            options: vec!["Yes".into(), "No".into()],
            screen_revision: None,
        };
        let answer = AnswerDecision::Answer {
            option_index: 0,
            basis: "You chose Yes the last 3 times".into(),
        };
        let provider = reading("provider", Some("approval"), true);
        assert_eq!(
            auto_answer_decided(
                &provider,
                &approval(Some("cargo test -p ferryx-hub")),
                None,
                &answer,
                TYPED
            ),
            AutoDecision::Answer { text: "Yes".into() }
        );
        // The same kind through the prompt alone (permission) is also answerable.
        let permission = PendingPrompt {
            kind: "permission".into(),
            ..approval(Some("cargo test"))
        };
        assert_eq!(
            auto_answer_decided(&reading("provider", None, true), &permission, None, &answer, TYPED),
            AutoDecision::Answer { text: "Yes".into() }
        );
        // No command: nothing says what is approved.
        for command in [None, Some("  ")] {
            assert_eq!(
                auto_answer_decided(&provider, &approval(command), None, &answer, TYPED),
                AutoDecision::EscalateOwner,
                "{command:?}"
            );
        }
        // Screen-tier approvals stay with the owner.
        assert_eq!(
            auto_answer_decided(
                &reading("screen", Some("approval"), true),
                &approval(Some("cargo test")),
                None,
                &answer,
                TYPED
            ),
            AutoDecision::EscalateOwner
        );
        // A screen-text-only approval is held, never answered on the owner's behalf.
        assert_eq!(
            auto_answer_decided(
                &reading("screen", Some("approval"), true),
                &approval(Some("cargo test")),
                None,
                &answer,
                OBSERVE
            ),
            AutoDecision::Hold
        );
        // D1a still wins for an approval with a command.
        for command in [
            "git reset --hard HEAD~3",
            "git push origin --delete main",
            "alembic upgrade head",
            "kubectl delete pod web",
            "terraform apply -auto-approve",
        ] {
            assert_eq!(
                auto_answer_decided(&provider, &approval(Some(command)), None, &answer, TYPED),
                AutoDecision::EscalateOwner,
                "{command}"
            );
        }
    }
}
