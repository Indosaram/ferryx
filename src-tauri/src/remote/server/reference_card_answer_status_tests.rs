use super::*;
use crate::agent_control::pending_input::PendingInputAttempt;

fn attempt(outcome: Option<&str>) -> PendingInputAttempt {
    PendingInputAttempt {
        request_id: "req-1".into(),
        claimed_at: 1,
        answer_digest: "digest".into(),
        answer: None,
        outcome: outcome.map(str::to_string),
    }
}

#[test]
fn only_an_unresolved_claim_reports_outcome_unknown() {
    // The phone shows live buttons off this card, so it must be able to refuse a second
    // answer: an unset outcome is the crash window, and `outcomeUnknown` is its name.
    assert_eq!(
        answer_status_from_attempt(Some(&attempt(None))).as_deref(),
        Some("outcomeUnknown")
    );
    assert_eq!(
        answer_status_from_attempt(Some(&attempt(Some("outcomeUnknown")))).as_deref(),
        Some("outcomeUnknown")
    );
    // A settled attempt and a card with no attempt at all offer the ordinary answer.
    assert_eq!(
        answer_status_from_attempt(Some(&attempt(Some("typed")))),
        None
    );
    assert_eq!(
        answer_status_from_attempt(Some(&attempt(Some("notTyped")))),
        None
    );
    assert_eq!(answer_status_from_attempt(None), None);
}
