//! The one closed delivery taxonomy every surface reports.
//!
//! Three producers describe what happened to a send in their own words: the ordered input
//! transaction ([`AsReferenceInputOutcome`]), the confirmed delivery ([`DeliveryReport`]) and the
//! hub's dispatch ([`Delivery`]). [`CanonicalDeliveryState`] folds them into four states a client
//! renders without knowing which producer answered. An unknown outcome - bytes may have reached
//! the pane - is always [`CanonicalDeliveryState::Unknown`] with `held: true`, never `Failed`: the
//! caller holds the record and never replays it automatically.

use ferryx_hub_proto::agent_control::{Delivery, OPERATION_OUTCOME_UNKNOWN, SEND_FAILED};
use serde::{Deserialize, Serialize};

use super::delivery::DeliveryReport;
use ferryx_foundation::scoped_contracts::{DeliveryReceipt, WireBool};

/// Borrowed view of an ordered input transaction outcome, decoupling [`CanonicalDeliveryState`]
/// from the gateway's concrete `ReferenceInputOutcome` enum.
pub enum ReferenceInputOutcomeRef<'a> {
    Accepted { receipt: &'a DeliveryReceipt },
    NotTyped { code: String, message: &'a str },
    OutcomeUnknown { code: &'a str, message: &'a str },
}

/// Implemented by ordered input outcome types that project into [`CanonicalDeliveryState`].
pub trait AsReferenceInputOutcome {
    fn as_reference_input_outcome(&self) -> ReferenceInputOutcomeRef<'_>;
}

/// What a delivered send can point at: its request, and when known the session and the run the
/// target attributes to it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SentReceipt {
    pub request_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
}

/// The canonical state of one send.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "state",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum CanonicalDeliveryState {
    /// The target took the send.
    Sent { receipt: SentReceipt },
    /// Nothing was sent yet; the send waits on `reason` (a capability hold, a schedule).
    Queued { reason: String },
    /// Nothing was typed. The same request id may be used again.
    Failed { code: String, message: String },
    /// Bytes may have reached the pane. The record is held until resolved; never auto-replay.
    Unknown {
        code: String,
        message: String,
        held: WireBool<true>,
    },
}

/// Whether a wire code means the outcome of a send cannot be determined.
pub fn is_outcome_unknown_code(code: &str) -> bool {
    code.contains(OPERATION_OUTCOME_UNKNOWN)
}

impl CanonicalDeliveryState {
    /// An undetermined outcome; always held.
    pub fn unknown(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::Unknown {
            code: code.into(),
            message: message.into(),
            held: WireBool,
        }
    }

    /// A failure, unless its code says the outcome is unknown: then it is held, never failed.
    pub fn failed(code: impl Into<String>, message: impl Into<String>) -> Self {
        let code = code.into();
        if is_outcome_unknown_code(&code) {
            Self::unknown(code, message)
        } else {
            Self::Failed {
                code,
                message: message.into(),
            }
        }
    }

    /// Whether the caller must hold the record instead of retrying or discarding it.
    pub fn is_held(&self) -> bool {
        matches!(self, Self::Unknown { .. })
    }

    /// The state of one ordered input transaction.
    pub fn from_reference_input<T: AsReferenceInputOutcome + ?Sized>(outcome: &T) -> Self {
        match outcome.as_reference_input_outcome() {
            ReferenceInputOutcomeRef::Accepted { receipt } => Self::Sent {
                receipt: SentReceipt {
                    request_id: receipt.request_id.clone(),
                    session_id: Some(receipt.target.backend_session_id.clone()),
                    run_id: None,
                },
            },
            ReferenceInputOutcomeRef::NotTyped { code, message } => Self::failed(code, message),
            ReferenceInputOutcomeRef::OutcomeUnknown { code, message } => {
                Self::unknown(code, message)
            }
        }
    }

    /// The state of one confirmed delivery. Typed bytes without an attributable start are
    /// unknown: the send may have started a turn nobody saw.
    pub fn from_delivery_report(report: &DeliveryReport) -> Self {
        match report {
            DeliveryReport::Started {
                request_id,
                session_id,
                run_id,
            } => Self::Sent {
                receipt: SentReceipt {
                    request_id: request_id.clone(),
                    session_id: Some(session_id.clone()),
                    run_id: Some(run_id.clone()),
                },
            },
            DeliveryReport::Accepted { code, .. } => Self::unknown(
                code.clone(),
                "the bytes were typed but no turn start was attributed to this request",
            ),
            DeliveryReport::NotReady { code, .. } => {
                Self::failed(code.clone(), "the pane was not ready, so nothing was typed")
            }
        }
    }

    /// The state of one hub dispatch.
    pub fn from_hub_delivery(delivery: &Delivery) -> Self {
        match delivery {
            Delivery::Started(receipt) => Self::Sent {
                receipt: SentReceipt {
                    request_id: receipt.request_id.clone(),
                    session_id: Some(receipt.session_id.clone()),
                    run_id: Some(receipt.run_id.clone()),
                },
            },
            Delivery::Unsupported { code } => Self::Queued {
                reason: code.clone(),
            },
            Delivery::Refused { code } => Self::failed(code.clone(), "the target refused the send"),
            Delivery::Uncertain { code, .. } => {
                Self::unknown(code.clone(), "no start can be attributed to this request")
            }
        }
    }

    /// The state of a failed transport call, from its wire code, with the hub's classification:
    /// only a code that proves nothing was typed is a failure.
    pub fn from_error_code(code: Option<&str>, message: impl Into<String>) -> Self {
        let message = message.into();
        match Delivery::from_error_code(code) {
            Delivery::Uncertain { code, .. } => Self::unknown(code, message),
            Delivery::Refused { code } => Self::failed(code, message),
            Delivery::Unsupported { code } => Self::Queued { reason: code },
            Delivery::Started(_) => Self::unknown(SEND_FAILED, message),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ferryx_foundation::scoped_contracts::{DeliveryReceipt, DeliveryStage, Epoch, TargetRef};
    use ferryx_hub_proto::agent_control::{
        StartReceipt, PAIRED_HOST_CAPABILITY_UNAVAILABLE, PANE_NOT_READY,
    };

    enum StubReferenceOutcome {
        Accepted { receipt: DeliveryReceipt },
        NotTyped { code: String, message: String },
        OutcomeUnknown { code: String, message: String },
    }

    impl AsReferenceInputOutcome for StubReferenceOutcome {
        fn as_reference_input_outcome(&self) -> ReferenceInputOutcomeRef<'_> {
            match self {
                Self::Accepted { receipt } => ReferenceInputOutcomeRef::Accepted { receipt },
                Self::NotTyped { code, message } => ReferenceInputOutcomeRef::NotTyped {
                    code: code.clone(),
                    message: message.as_str(),
                },
                Self::OutcomeUnknown { code, message } => {
                    ReferenceInputOutcomeRef::OutcomeUnknown {
                        code: code.as_str(),
                        message: message.as_str(),
                    }
                }
            }
        }
    }

    fn target() -> TargetRef {
        TargetRef {
            host_id: "local".into(),
            owner_id: "owner".into(),
            epoch: Epoch(1),
            backend_session_id: "pty-1".into(),
        }
    }

    #[test]
    fn every_reference_input_outcome_projection_maps_to_one_state() {
        let accepted = StubReferenceOutcome::Accepted {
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
        let not_typed = StubReferenceOutcome::NotTyped {
            code: "CONTROL_CONFLICT".into(),
            message: "refused".into(),
        };
        assert!(matches!(
            CanonicalDeliveryState::from_reference_input(&not_typed),
            CanonicalDeliveryState::Failed { code, .. } if code == "CONTROL_CONFLICT"
        ));
        let unknown = StubReferenceOutcome::OutcomeUnknown {
            code: OPERATION_OUTCOME_UNKNOWN.into(),
            message: "writer deadline".into(),
        };
        let state = CanonicalDeliveryState::from_reference_input(&unknown);
        assert!(state.is_held());
        assert_eq!(
            state,
            CanonicalDeliveryState::unknown(OPERATION_OUTCOME_UNKNOWN, "writer deadline")
        );
        let mislabelled = StubReferenceOutcome::NotTyped {
            code: OPERATION_OUTCOME_UNKNOWN.into(),
            message: "refused".into(),
        };
        assert!(CanonicalDeliveryState::from_reference_input(&mislabelled).is_held());
    }

    #[test]
    fn every_delivery_report_maps_to_one_state() {
        let started = DeliveryReport::Started {
            request_id: "r".into(),
            session_id: "s".into(),
            run_id: "run".into(),
        };
        assert!(matches!(
            CanonicalDeliveryState::from_delivery_report(&started),
            CanonicalDeliveryState::Sent { receipt } if receipt.run_id.as_deref() == Some("run")
        ));
        let accepted = DeliveryReport::Accepted {
            request_id: "r".into(),
            session_id: "s".into(),
            code: "TURN_NOT_OBSERVED".into(),
        };
        assert!(CanonicalDeliveryState::from_delivery_report(&accepted).is_held());
        let not_ready = DeliveryReport::NotReady {
            request_id: "r".into(),
            session_id: "s".into(),
            code: PANE_NOT_READY.into(),
            message: None,
        };
        assert!(matches!(
            CanonicalDeliveryState::from_delivery_report(&not_ready),
            CanonicalDeliveryState::Failed { code, .. } if code == PANE_NOT_READY
        ));
    }

    #[test]
    fn every_hub_delivery_maps_to_one_state_and_uncertain_is_held() {
        let started = Delivery::Started(StartReceipt {
            request_id: "r".into(),
            session_id: "s".into(),
            run_id: "run".into(),
        });
        assert!(matches!(
            CanonicalDeliveryState::from_hub_delivery(&started),
            CanonicalDeliveryState::Sent { .. }
        ));
        assert_eq!(
            CanonicalDeliveryState::from_hub_delivery(&Delivery::Unsupported {
                code: PAIRED_HOST_CAPABILITY_UNAVAILABLE.into()
            }),
            CanonicalDeliveryState::Queued {
                reason: PAIRED_HOST_CAPABILITY_UNAVAILABLE.into()
            }
        );
        assert!(matches!(
            CanonicalDeliveryState::from_hub_delivery(&Delivery::Refused {
                code: "NOT_FOUND".into()
            }),
            CanonicalDeliveryState::Failed { .. }
        ));
        for accepted in [false, true] {
            let state = CanonicalDeliveryState::from_hub_delivery(&Delivery::Uncertain {
                accepted,
                code: OPERATION_OUTCOME_UNKNOWN.into(),
            });
            assert!(state.is_held(), "{state:?}");
        }
    }

    #[test]
    fn operation_outcome_unknown_is_never_failed() {
        for code in [
            Some(OPERATION_OUTCOME_UNKNOWN),
            Some("REMOTE_OPERATION_OUTCOME_UNKNOWN"),
            None,
            Some("TIMEOUT"),
        ] {
            let state = CanonicalDeliveryState::from_error_code(code, "lost");
            assert!(state.is_held(), "{code:?} -> {state:?}");
        }
        assert!(CanonicalDeliveryState::failed(OPERATION_OUTCOME_UNKNOWN, "x").is_held());
        assert!(matches!(
            CanonicalDeliveryState::from_error_code(Some("NOT_FOUND"), "gone"),
            CanonicalDeliveryState::Failed { .. }
        ));
        assert!(matches!(
            CanonicalDeliveryState::from_error_code(
                Some(PAIRED_HOST_CAPABILITY_UNAVAILABLE),
                "hold"
            ),
            CanonicalDeliveryState::Queued { .. }
        ));
    }

    #[test]
    fn the_wire_shape_is_closed_and_held_is_literal_true() {
        let unknown = CanonicalDeliveryState::unknown(OPERATION_OUTCOME_UNKNOWN, "lost");
        let wire = serde_json::to_value(&unknown).unwrap();
        assert_eq!(
            wire,
            serde_json::json!({"state":"unknown","code":"OPERATION_OUTCOME_UNKNOWN","message":"lost","held":true})
        );
        assert_eq!(
            serde_json::from_value::<CanonicalDeliveryState>(wire).unwrap(),
            unknown
        );
        assert!(
            serde_json::from_value::<CanonicalDeliveryState>(serde_json::json!(
                {"state":"unknown","code":"OPERATION_OUTCOME_UNKNOWN","message":"lost","held":false}
            ))
            .is_err()
        );
        assert!(
            serde_json::from_value::<CanonicalDeliveryState>(serde_json::json!(
                {"state":"partial"}
            ))
            .is_err()
        );
        let sent = CanonicalDeliveryState::Sent {
            receipt: SentReceipt {
                request_id: "r".into(),
                session_id: None,
                run_id: None,
            },
        };
        assert_eq!(
            serde_json::to_value(&sent).unwrap(),
            serde_json::json!({"state":"sent","receipt":{"requestId":"r"}})
        );
        assert_eq!(
            serde_json::to_value(CanonicalDeliveryState::Queued {
                reason: "scheduled".into()
            })
            .unwrap(),
            serde_json::json!({"state":"queued","reason":"scheduled"})
        );
    }
}
