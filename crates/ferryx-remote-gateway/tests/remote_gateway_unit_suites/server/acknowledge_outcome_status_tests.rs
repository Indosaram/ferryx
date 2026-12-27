use super::*;
use crate::remote::backend::OutcomeAckError;

#[test]
fn acknowledgement_failures_map_to_accurate_statuses() {
    for (error, status, code) in [
        (
            OutcomeAckError::UnknownSession,
            StatusCode::NOT_FOUND,
            "NOT_FOUND",
        ),
        (
            OutcomeAckError::from_daemon_code(
                Some("SESSION_NOT_FOUND"),
                "Session 's' not found".into(),
            ),
            StatusCode::NOT_FOUND,
            "NOT_FOUND",
        ),
        (
            OutcomeAckError::paired("PAIRED_NOT_SENT".into()),
            StatusCode::BAD_GATEWAY,
            "HOST_UNAVAILABLE",
        ),
        (
            OutcomeAckError::paired("PAIRED_PROXY_UNAVAILABLE".into()),
            StatusCode::BAD_GATEWAY,
            "HOST_UNAVAILABLE",
        ),
        (
            OutcomeAckError::paired("HOST_UNAVAILABLE".into()),
            StatusCode::BAD_GATEWAY,
            "HOST_UNAVAILABLE",
        ),
        (
            OutcomeAckError::paired("PAIRED_UNCERTAIN_SEND".into()),
            StatusCode::GATEWAY_TIMEOUT,
            "TIMEOUT",
        ),
        (
            OutcomeAckError::paired("TIMEOUT".into()),
            StatusCode::GATEWAY_TIMEOUT,
            "TIMEOUT",
        ),
        (
            OutcomeAckError::Unsupported,
            StatusCode::UNPROCESSABLE_ENTITY,
            "UNSUPPORTED",
        ),
        (
            OutcomeAckError::NoMirror,
            StatusCode::UNPROCESSABLE_ENTITY,
            "UNSUPPORTED",
        ),
        // Classification follows the structured kind, never the message text.
        (
            OutcomeAckError::Unreachable("SSH workspace path not found".into()),
            StatusCode::BAD_GATEWAY,
            "HOST_UNAVAILABLE",
        ),
        (
            OutcomeAckError::from_daemon_code(None, "Session 's' not found".into()),
            StatusCode::BAD_GATEWAY,
            "HOST_UNAVAILABLE",
        ),
        (
            OutcomeAckError::from_daemon_code(Some("OUTCOME_ACK_NO_MIRROR"), "x".into()),
            StatusCode::UNPROCESSABLE_ENTITY,
            "UNSUPPORTED",
        ),
        (
            OutcomeAckError::from_daemon_code(Some("OUTCOME_ACK_UNCERTAIN"), "TIMEOUT".into()),
            StatusCode::GATEWAY_TIMEOUT,
            "TIMEOUT",
        ),
    ] {
        assert_eq!(
            acknowledge_outcome_failure_status(&error),
            (status, code),
            "{error:?}"
        );
    }
}

#[test]
fn daemon_codes_round_trip_every_failure_kind() {
    for error in [
        OutcomeAckError::UnknownSession,
        OutcomeAckError::NoMirror,
        OutcomeAckError::Unsupported,
        OutcomeAckError::Unreachable("HOST_UNAVAILABLE".into()),
        OutcomeAckError::Uncertain("TIMEOUT".into()),
    ] {
        let message = match &error {
            OutcomeAckError::Unreachable(detail) | OutcomeAckError::Uncertain(detail) => {
                detail.clone()
            }
            _ => error.to_string(),
        };
        assert_eq!(
            OutcomeAckError::from_daemon_code(Some(error.code()), message),
            error
        );
    }
}

#[tokio::test]
async fn a_vanished_or_unmirrored_session_is_classified_by_the_hub() {
    let service = crate::terminal::TerminalService::default();
    let hub = service.output_hub();
    hub.register_session("plain");
    let unmirrored = RemoteSessionBackend::acknowledge_agent_outcome(&service, "plain").await;
    assert_eq!(unmirrored, Err(OutcomeAckError::NoMirror));
    let vanished = RemoteSessionBackend::acknowledge_agent_outcome(&service, "gone").await;
    assert_eq!(vanished, Err(OutcomeAckError::UnknownSession));
    assert_eq!(
        acknowledge_outcome_failure_status(&vanished.unwrap_err()).0,
        StatusCode::NOT_FOUND
    );
}
