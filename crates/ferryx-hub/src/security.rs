//! Auto-answer policy. Classifiers only decide whether an already-allowed reading
//! may be answered without the owner. They never widen the source rule.
use serde::Deserialize;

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

/// A suggested answer that runs a destructive command is not auto-answered.
pub fn classifier_allows(text: &str) -> bool {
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
            auto_answer_decided(
                &question,
                &prompt("Use tabs?", None),
                None,
                &answer,
                OBSERVE
            ),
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
            auto_answer_decided(
                &reading("provider", None, true),
                &permission,
                None,
                &answer,
                TYPED
            ),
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
