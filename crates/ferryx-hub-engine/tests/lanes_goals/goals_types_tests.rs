    use ferryx_hub_engine::goals::types::*;
    use serde::Deserialize;
    use std::str::FromStr;
    use ferryx_hub_core::error::HubError;
    use ferryx_hub_proto::supervisor::OperationClass;
    use serde::Serialize;
    use serde_json::json;

    fn assert_round_trip<T>(all: &[T], as_str: fn(T) -> &'static str)
    where
        T: Copy + std::fmt::Debug + PartialEq + Serialize + for<'de> Deserialize<'de> + FromStr,
        <T as FromStr>::Err: std::fmt::Debug,
    {
        for value in all {
            let text = as_str(*value);
            assert_eq!(
                serde_json::to_value(value).unwrap(),
                serde_json::Value::String(text.to_owned())
            );
            let back: T =
                serde_json::from_value(serde_json::Value::String(text.to_owned())).unwrap();
            assert_eq!(back, *value);
            assert_eq!(text.parse::<T>().unwrap(), *value);
        }
    }

    #[test]
    fn every_variant_round_trips_through_its_snake_case_string() {
        assert_round_trip(StopReason::ALL, StopReason::as_str);
        assert_round_trip(GapKind::ALL, GapKind::as_str);
        assert_round_trip(TurnOrigin::ALL, TurnOrigin::as_str);
        assert_round_trip(EvidenceSource::ALL, EvidenceSource::as_str);
        assert_round_trip(GoalMode::ALL, GoalMode::as_str);
        assert_round_trip(RequirementStatus::ALL, RequirementStatus::as_str);
        assert_round_trip(ProposalState::ALL, ProposalState::as_str);
        let reasons: Vec<&str> = StopReason::ALL
            .iter()
            .map(|reason| reason.as_str())
            .collect();
        assert_eq!(
            reasons,
            [
                "no_further_progress",
                "high_stakes_user_required",
                "completion_evidence_missing",
                "turn_limit",
                "delivery_uncertain",
                "judge_unavailable",
                "supervisor_degraded",
            ]
        );
    }

    #[test]
    fn decisions_gaps_and_send_outcomes_round_trip() {
        let decisions = [
            Decision::Continue {
                instruction: "run the tests".into(),
                gap_ids: vec!["g1".into()],
                expected_change: "tests pass".into(),
                verification: "sig:0".into(),
                operations: vec![OperationClass::Push],
            },
            Decision::Stop {
                reason: StopReason::HighStakesUserRequired,
            },
            Decision::Complete,
        ];
        for decision in decisions {
            let text = serde_json::to_string(&decision).unwrap();
            assert_eq!(parse_model_decision(&text).unwrap(), decision);
        }
        assert_eq!(
            serde_json::to_value(Decision::Complete).unwrap(),
            serde_json::json!({"decision": "complete"})
        );
        let gap = Gap {
            id: "g1".into(),
            kind: GapKind::ExternalInput,
            requirement_ids: vec!["r1".into()],
            summary: "needs the owner's token".into(),
        };
        let value = serde_json::to_value(&gap).unwrap();
        assert_eq!(value["kind"], "external_input");
        assert_eq!(serde_json::from_value::<Gap>(value).unwrap(), gap);
        for outcome in [
            SendOutcome::Started,
            SendOutcome::Uncertain {
                code: "TURN_NOT_OBSERVED".into(),
            },
            SendOutcome::Refused {
                code: "CONTROL_CONFLICT".into(),
            },
        ] {
            let value = serde_json::to_value(&outcome).unwrap();
            assert_eq!(
                serde_json::from_value::<SendOutcome>(value).unwrap(),
                outcome
            );
        }
        assert_eq!(
            serde_json::to_value(SendOutcome::Started).unwrap(),
            serde_json::json!({"outcome": "started"})
        );
    }

    #[test]
    fn an_unknown_string_is_a_typed_error() {
        assert!(matches!(
            "done".parse::<StopReason>(),
            Err(GoalError::Unknown { kind: "stop reason", ref value }) if value == "done"
        ));
        assert!(matches!(
            "auto".parse::<GoalMode>(),
            Err(ferryx_hub_proto::ProtoError::Unknown {
                kind: "goal mode",
                ..
            })
        ));
        assert!(serde_json::from_str::<StopReason>("\"done\"").is_err());
        assert_eq!(
            "high_stakes_user_required".parse::<StopReason>().unwrap(),
            StopReason::HighStakesUserRequired
        );
    }

    #[test]
    fn the_model_decision_parser_refuses_loop_assigned_stop_reasons() {
        for reason in StopReason::ALL {
            let text = format!(r#"{{"decision":"stop","reason":"{reason}"}}"#);
            let parsed = parse_model_decision(&text);
            if MODEL_STOP_REASONS.contains(reason) {
                assert_eq!(parsed.unwrap(), Decision::Stop { reason: *reason });
            } else {
                assert!(
                    matches!(parsed, Err(GoalError::InvalidDecision(_))),
                    "{reason} must be refused"
                );
            }
        }
        assert!(matches!(
            parse_model_decision(r#"{"decision":"stop","reason":"turn_limit"}"#),
            Err(GoalError::InvalidDecision(_))
        ));
        assert!(matches!(
            parse_model_decision(r#"{"decision":"stop","reason":"done"}"#),
            Err(GoalError::InvalidDecision(_))
        ));
    }

    #[test]
    fn a_continue_must_carry_one_bounded_instruction() {
        let long = "x".repeat(INSTRUCTION_MAX_CHARS + 1);
        let text = serde_json::json!({
            "decision": "continue",
            "instruction": long,
            "gap_ids": ["g1"],
            "expected_change": "",
            "verification": "",
        })
        .to_string();
        assert!(matches!(
            parse_model_decision(&text),
            Err(GoalError::InvalidDecision(_))
        ));
        assert!(matches!(
            parse_model_decision(
                r#"{"decision":"continue","instruction":" ","gap_ids":["g1"],"expected_change":"","verification":""}"#
            ),
            Err(GoalError::InvalidDecision(_))
        ));
        assert!(matches!(
            parse_model_decision("not json"),
            Err(GoalError::InvalidDecision(_))
        ));
    }

    #[test]
    fn a_goal_error_becomes_a_hub_error() {
        let error: HubError = GoalError::TurnLimit { limit: 20 }.into();
        assert!(error.to_string().contains("turn limit"));
    }
