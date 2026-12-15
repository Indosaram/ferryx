use super::*;

/// Rejection code of a submit whose requirement has no check, or a check admission refuses. The
/// message names the requirement and the accepted forms, so the model fixes it in the same turn.
pub const SUPERVISOR_CHECK_INVALID: &str = "SUPERVISOR_CHECK_INVALID";

/// Requirement `r<index+1>` with `text`, graded by `check` (stored as its typed JSON). The app's
/// `submit`, the chat adapters and the panel's handover all build contracts this way, so a
/// handed-over goal is graded exactly like an app-requested one.
pub fn requirement_spec(index: usize, text: &str, check: &DoneSignal) -> RequirementSpec {
    RequirementSpec {
        id: format!("r{}", index + 1),
        text: text.trim().to_owned(),
        verifier: crate::lanes::checks::canonical(check),
    }
}

/// The explicit last resort for a requirement nothing can run: the owner is asked whether it is
/// done. Never a prose verifier the hub pretends to check.
pub fn owner_confirmation(text: &str) -> DoneSignal {
    DoneSignal::OwnerConfirms {
        question: format!(
            "Is this done: {}?",
            text.trim().trim_end_matches(['.', '?'])
        ),
    }
}

/// What a requirement without a check becomes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MissingCheck {
    /// The call is refused: the model states a check and submits again.
    Refuse,
    /// The owner confirms it ([`owner_confirmation`]): a handover, where the owner's own
    /// instruction names work the hub cannot run a check for.
    AskOwner,
}

/// Builds the contract of a `submit` call: each requirement string, with its check from
/// `checks` (an object with a `kind`, or a spec string; an optional 1-based `requirement` names
/// the requirement, otherwise checks pair with requirements in order) or stated inline
/// (`<text> | check: <spec>`). Every check is parsed and admitted here
/// ([`crate::lanes::checks::admit_check`]): an invalid one, or (with [`MissingCheck::Refuse`])
/// a requirement with none, refuses the call with the requirement and the accepted forms.
pub fn requirements_from_call(
    requirements: &[String],
    checks: &[Value],
    missing: MissingCheck,
) -> Result<Vec<RequirementSpec>, WorkToolRejection> {
    use crate::lanes::checks::{admitted_check, quoted_requirement, split_inline, CHECK_SYNTAX};
    let refuse = |message: String| {
        WorkToolRejection::new(
            SUPERVISOR_CHECK_INVALID,
            &format!("{message}. {CHECK_SYNTAX}"),
        )
    };
    let mut assigned: Vec<Option<DoneSignal>> = vec![None; requirements.len()];
    let positional = checks
        .iter()
        .all(|check| check.get("requirement").is_none());
    for (position, check) in checks.iter().enumerate() {
        let index = match check.get("requirement") {
            Some(named) => named
                .as_u64()
                .and_then(|number| usize::try_from(number).ok())
                .filter(|number| *number >= 1)
                .map(|number| number - 1)
                .ok_or_else(|| {
                    refuse(format!(
                        "check {} names requirement {named}, which is not a 1-based number",
                        position + 1
                    ))
                })?,
            None if positional => position,
            None => {
                return Err(refuse(format!(
                "check {} names no requirement while others do; give every check a `requirement`",
                position + 1
            )))
            }
        };
        if index >= requirements.len() {
            return Err(refuse(format!(
                "check {} is for requirement {}, but only {} were given",
                position + 1,
                index + 1,
                requirements.len()
            )));
        }
        let spec = match check {
            Value::String(spec) => spec.clone(),
            Value::Object(fields) => {
                let mut fields = fields.clone();
                fields.remove("requirement");
                Value::Object(fields).to_string()
            }
            other => {
                return Err(refuse(format!(
                    "check {} is not an object or a spec string: {other}",
                    position + 1
                )))
            }
        };
        let signal = admitted_check(&spec)
            .map_err(|reason| refuse(format!("requirement r{}: {reason}", index + 1)))?;
        if assigned[index].replace(signal).is_some() {
            return Err(refuse(format!(
                "requirement r{} has two checks; split it into two requirements",
                index + 1
            )));
        }
    }
    let mut specs = Vec::with_capacity(requirements.len());
    for (index, requirement) in requirements.iter().enumerate() {
        let (text, inline) = split_inline(requirement);
        let check = match (assigned[index].take(), inline) {
            (Some(_), Some(_)) => {
                return Err(refuse(format!(
                    "requirement r{} has a check in `checks` and another inline; keep one",
                    index + 1
                )))
            }
            (Some(check), None) => check,
            (None, Some(spec)) => admitted_check(spec)
                .map_err(|reason| refuse(format!("requirement r{} ({}): {reason}", index + 1, quoted_requirement(text))))?,
            (None, None) => match missing {
                MissingCheck::AskOwner => owner_confirmation(text),
                MissingCheck::Refuse => {
                    return Err(refuse(format!(
                        "requirement r{} ({}) has no check Ferryx can run, so it could never be verified",
                        index + 1,
                        quoted_requirement(text)
                    )))
                }
            },
        };
        specs.push(requirement_spec(index, text, &check));
    }
    Ok(specs)
}

/// The one requirement of a handed-over pane: the owner's instruction, graded by the check it
/// states inline (`<text> | check: <spec>`), or else confirmed by the owner. Never a prose
/// verifier.
pub fn handover_requirement(instruction: &str) -> Result<RequirementSpec, WorkToolRejection> {
    requirements_from_call(&[instruction.to_owned()], &[], MissingCheck::AskOwner)
        .map(|mut specs| specs.remove(0))
}

/// The model's `submit` call as an untrusted [`SubmitWork`] proposal. It declares only the
/// baseline operations a natural-language execution request carries; anything wider needs the
/// owner's explicit choice. A reply in a thread the owner started keeps that root as the request
/// and the reply as its follow-up. Its checks are admitted here ([`requirements_from_call`]): a
/// handover or a pause/resume in the owner's own words asks the owner for a requirement with no
/// check, every other submit is refused until each requirement has one.
pub fn submit_from_call(
    title: &str,
    requirements: &[String],
    checks: &[Value],
    worker: WorkerPreference,
    actor: &ActorContext,
) -> Result<SubmitWork, WorkToolRejection> {
    let missing = if asks_for_handover(&actor.source_body)
        || OwnershipCommand::of(&actor.source_body).is_some()
    {
        MissingCheck::AskOwner
    } else {
        MissingCheck::Refuse
    };
    let requirements = requirements_from_call(requirements, checks, missing)?;
    let source = actor.source_body.trim();
    let instruction = match actor.original_body.as_deref().map(str::trim) {
        Some(original) if original != source => {
            format!(
                "{}\n\n{original}\n\nOwner follow-up:\n{source}",
                title.trim()
            )
        }
        _ => format!("{}\n\n{source}", title.trim()),
    };
    Ok(SubmitWork {
        project_id: None,
        host_id: None,
        kind: match worker {
            WorkerPreference::Mhc => Some(ExecutionKind::Mhc),
            WorkerPreference::Pty => Some(ExecutionKind::Pty),
            WorkerPreference::Any => None,
        },
        title: title.trim().to_owned(),
        instruction,
        requirements,
        cwd: None,
        operations: OperationClass::BASELINE.to_vec(),
        turn_limit: None,
    })
}
