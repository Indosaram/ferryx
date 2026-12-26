//! Gateway projection impl connecting [`crate::remote::reference_chat::input::ReferenceInputOutcome`]
//! to [`ferryx_agent_control::outcome::CanonicalDeliveryState`].

pub use ferryx_agent_control::outcome::*;

impl AsReferenceInputOutcome for crate::remote::reference_chat::input::ReferenceInputOutcome {
    fn as_reference_input_outcome(&self) -> ReferenceInputOutcomeRef<'_> {
        match self {
            Self::Accepted { receipt } => ReferenceInputOutcomeRef::Accepted { receipt },
            Self::NotTyped { .. } => ReferenceInputOutcomeRef::NotTyped {
                code: self.wire_code().unwrap_or_default(),
                message: self.wire_message().unwrap_or_default(),
            },
            Self::OutcomeUnknown { code, message } => ReferenceInputOutcomeRef::OutcomeUnknown {
                code: code.as_str(),
                message: message.as_str(),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::reference_chat::input::ReferenceInputOutcome;
    use crate::scoped_contracts::{
        DeliveryReceipt, DeliveryStage, Epoch, ScopeError, ScopeErrorCode, TargetRef,
    };
    use ferryx_hub_proto::agent_control::OPERATION_OUTCOME_UNKNOWN;

    fn target() -> TargetRef {
        TargetRef {
            host_id: "local".into(),
            owner_id: "owner".into(),
            epoch: Epoch(1),
            backend_session_id: "pty-1".into(),
        }
    }

    fn scope_error(code: ScopeErrorCode) -> ScopeError {
        ScopeError {
            code,
            message: "refused".into(),
            retryable: false,
            details: serde_json::Value::Null,
        }
    }

    #[test]
    fn every_reference_input_outcome_maps_to_one_state() {
        let accepted = ReferenceInputOutcome::Accepted {
            receipt: DeliveryReceipt {
                request_id: "r-1".into(),
                target: target(),
                stage: DeliveryStage::Accepted,
            },
        };
        assert_eq!(
            CanonicalDeliveryState::from_reference_input(&accepted),
            CanonicalDeliveryState::Sent {
                receipt: SentReceipt {
                    request_id: "r-1".into(),
                    session_id: Some("pty-1".into()),
                    run_id: None,
                },
            }
        );
        let not_typed = ReferenceInputOutcome::NotTyped {
            error: scope_error(ScopeErrorCode::ControlConflict),
        };
        assert!(matches!(
            CanonicalDeliveryState::from_reference_input(&not_typed),
            CanonicalDeliveryState::Failed { code, .. } if code == "CONTROL_CONFLICT"
        ));
        let unknown = ReferenceInputOutcome::OutcomeUnknown {
            code: OPERATION_OUTCOME_UNKNOWN.into(),
            message: "writer deadline".into(),
        };
        let state = CanonicalDeliveryState::from_reference_input(&unknown);
        assert!(state.is_held());
        assert_eq!(
            state,
            CanonicalDeliveryState::unknown(OPERATION_OUTCOME_UNKNOWN, "writer deadline")
        );
        // Even a refusal whose code says the outcome is unknown is held, never failed.
        let mislabelled = ReferenceInputOutcome::NotTyped {
            error: scope_error(ScopeErrorCode::OperationOutcomeUnknown),
        };
        assert!(CanonicalDeliveryState::from_reference_input(&mislabelled).is_held());
    }
}
