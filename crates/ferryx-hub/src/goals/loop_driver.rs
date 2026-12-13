//! How a supervisor instruction is framed for a worker pane, and the wire code of a send the
//! caller could not confirm. The legacy lane goal loop that used to live here (grading each
//! settled lane turn against its legacy contract, proposing and sending the next instruction)
//! was removed with the legacy intake (hardening plan B2); unified completion
//! ([`crate::supervisor::completion`]) is the one grader.

/// Refusal code of a send the caller could not confirm (no in-process observer, e.g. the
/// standalone `ferryx-cli mcp`). Nothing was typed.
pub const OBSERVER_UNAVAILABLE: &str = "OBSERVER_UNAVAILABLE";

const OWNERSHIP_PREAMBLE: &str = "<ferryx-review-ownership>Ferryx's supervisor checks this turn against the lane goal. Do not declare goal requirements met; report what you changed and how to verify it.</ferryx-review-ownership>";

/// The text the pane receives: the ownership preamble, then the instruction.
pub fn wrap_instruction(instruction: &str) -> String {
    format!("{OWNERSHIP_PREAMBLE}\n\n{instruction}")
}

/// The corrective instruction after the blind convergence check refused `complete`.
pub fn verification_instruction(unmet_ids: &[String]) -> String {
    format!(
        "The lane goal is not verified yet. Requirements still unproven: {}. For each one, run the check its verifier names, fix what fails, and report the exact commands you ran and their results.",
        unmet_ids.join(", ")
    )
}
