    use ferryx_hub_engine::supervisor::panel_contract::{default_rules, PendingPrompt, PromptOrigin, SessionRef};
    use ferryx_hub_engine::supervisor::health::*;
    use ferryx_hub_engine::supervisor::panel_contract::FleetSession;
    use ferryx_hub_engine::supervisor::panel_contract::HealthKind;
    use ferryx_hub_engine::supervisor::panel_contract::RuleKind;
    use ferryx_hub_engine::supervisor::panel_contract::TypedReading;
    use ferryx_hub_engine::supervisor::panel_contract::Unsupervised;
    use serde_json::json;
    use ferryx_hub_engine::supervisor::panel_contract::HealthClassifier as _;

    /// 2023-11-14 22:13:20 UTC.
    const NOW: i64 = 1_700_000_000_000;

    fn session(state: &str, source: &str, typed: bool) -> FleetSession {
        FleetSession {
            session_ref: SessionRef::new("mac", "s1"),
            host_id: "mac".into(),
            host_label: "This Mac".into(),
            title: "t".into(),
            cwd: "/work".into(),
            agent: "claude".into(),
            state: state.into(),
            state_source: source.into(),
            screen_readable: true,
            event_sequence: typed.then_some(7),
            fault_id: None,
            fault_at_ms: None,
            agent_reported_at_ms: None,
            output_at_ms: None,
            screen_working: None,
            state_since_ms: None,
            screen_changed_at_ms: Some(NOW - 3_600_000),
            pending_prompt: None,
            last_assistant_line: Some("API Error: 429 rate limit exceeded".into()),
            updated_at_ms: NOW,
            stale: false,
            health: None,
            attention: None,
            reason: Some("502 Bad Gateway".into()),
            branch: None,
            episode_id: None,
            completed_at_ms: None,
            turn_duration_ms: None,
            last_seen_at_ms: None,
            lease_expires_at_ms: None,
            outcome: None,
            workspace_id: None,
            settled_at_ms: None,
            snooze_until_ms: None,
            triage_revision: None,
            last_action: None,
            summary_text: None,
            summary_updated_at_ms: None,
            summary_stale: None,
            account_id: None,
            account_label: None,
            host_resource_ref: None,
            delivery_state: None,
            draft_held: None,
            unsupervised: None,
        }
    }

    fn quiet(ago_secs: i64) -> TypedReading {
        TypedReading {
            fresh_fault: false,
            quiet_since_ms: Some(NOW - ago_secs * 1000),
        }
    }

    fn classify(session: &FleetSession, typed: TypedReading) -> HealthKind {
        SessionHealthClassifier.classify(session, &typed, &default_rules(), NOW)
    }

    #[test]
    fn stall_needs_typed_provider_working_and_the_threshold() {
        let cases = [
            ("working", "provider", true, 300, true),
            ("working", "provider", true, 301, true),
            ("working", "provider", true, 240, false),
            ("working", "screen", true, 3600, false),
            ("working", "provider", false, 3600, false),
            ("idle", "provider", true, 3600, false),
            ("blocked", "provider", true, 3600, false),
        ];
        for (state, source, typed, ago, stalled) in cases {
            let got = classify(&session(state, source, typed), quiet(ago));
            let want = if stalled {
                HealthKind::Stalled {
                    since_ms: NOW - ago * 1000,
                }
            } else {
                HealthKind::Healthy
            };
            assert_eq!(got, want, "{state}/{source}/{typed}/{ago}s");
        }
        assert_eq!(
            classify(
                &session("working", "provider", true),
                TypedReading::default()
            ),
            HealthKind::Healthy,
            "no typed clock yet"
        );
    }

    #[test]
    fn stall_threshold_comes_from_the_rule() {
        let mut rules = default_rules();
        let rule = rules
            .iter_mut()
            .find(|rule| rule.kind == RuleKind::StallRestart)
            .unwrap();
        rule.params = serde_json::json!({ "thresholdSecs": 60, "maxRestarts": 1 });
        let working = session("working", "provider", true);
        assert_eq!(
            SessionHealthClassifier.classify(&working, &quiet(90), &rules, NOW),
            HealthKind::Stalled {
                since_ms: NOW - 90_000
            }
        );
        assert_eq!(
            SessionHealthClassifier.classify(&working, &quiet(90), &[], NOW),
            HealthKind::Healthy
        );
    }

    #[test]
    fn only_a_fresh_typed_fault_is_a_fault() {
        let fresh = TypedReading {
            fresh_fault: true,
            quiet_since_ms: Some(NOW),
        };
        for fault in [
            HealthKind::Quota {
                reset_at_ms: Some(NOW + 180_000),
            },
            HealthKind::Quota { reset_at_ms: None },
            HealthKind::UpstreamError { status: Some(502) },
            HealthKind::UpstreamError { status: None },
        ] {
            let mut typed = session("idle", "provider", true);
            typed.health = Some(fault.clone());
            assert_eq!(classify(&typed, fresh), fault, "{fault:?}");
            // An already-consumed fault is not news.
            assert_eq!(
                classify(&typed, TypedReading::default()),
                HealthKind::Healthy
            );
            // The same report without typed provenance is observe-only.
            let mut blind = typed.clone();
            blind.event_sequence = None;
            assert_eq!(classify(&blind, fresh), HealthKind::Healthy, "{fault:?}");
            let mut screen = typed.clone();
            screen.state_source = "screen".into();
            assert_eq!(classify(&screen, fresh), HealthKind::Healthy, "{fault:?}");
        }
    }

    #[test]
    fn screen_text_alone_is_never_a_fault() {
        // The session's screen-derived lines name a 429 and a 502; nothing typed reported one.
        let typed = session("idle", "provider", true);
        let fresh = TypedReading {
            fresh_fault: true,
            quiet_since_ms: Some(NOW),
        };
        assert_eq!(classify(&typed, fresh), HealthKind::Healthy);
        assert_eq!(
            classify(&session("idle", "screen", false), fresh),
            HealthKind::Healthy
        );
    }

    #[test]
    fn failed_comes_from_daemon_telemetry() {
        let mut failed = session("unknown", "provider", true);
        failed.health = Some(HealthKind::Failed {
            reason: "the agent exited".into(),
        });
        assert_eq!(
            classify(&failed, TypedReading::default()),
            HealthKind::Failed {
                reason: "the agent exited".into()
            }
        );
    }

    #[test]
    fn reset_at_from_text_reads_the_newest_reset_line() {
        assert_eq!(
            reset_at_from_text("Quota hit. Try again in 3 minutes\n", NOW),
            Some(NOW + 180_000)
        );
        assert_eq!(
            reset_at_from_text("retry-after: 120\nTry again in 1 hour", NOW),
            Some(NOW + 3_600_000)
        );
        assert_eq!(
            reset_at_from_text("quota exceeded\nno time given", NOW),
            None
        );
        assert_eq!(reset_at_from_text("", NOW), None);
        // A wall-clock reset is the next such time in UTC.
        assert_eq!(
            reset_at_from_text("Usage limit reached, resets at 11pm", NOW),
            Some(1_699_920_000_000 + 23 * 3_600_000)
        );
    }

    #[test]
    fn every_session_the_supervisor_cannot_act_on_has_a_reason() {
        for agent in ["claude", "codex", "mhc", "omp"] {
            let mut known = session("working", "provider", true);
            known.agent = agent.to_owned();
            assert_eq!(unsupervised(&known), None, "{agent}");
            known.state_source = "screen".to_owned();
            assert_eq!(unsupervised(&known), Some(Unsupervised::NoAgentEvents));
            known.pending_prompt = Some(PendingPrompt {
                prompt_id: "p1".into(),
                kind: "approval".into(),
                question: "Run it?".into(),
                command: None,
                options: vec!["Yes".into(), "No".into()],
                screen_revision: Some("r1".into()),
                origin: PromptOrigin::Screen,
                replace_key: None,
                blocking: false,
                secret_meta: None,
            });
            assert_eq!(unsupervised(&known), Some(Unsupervised::NoAgentEvents));
            // The agent does report; only this prompt was read off its screen.
            known.agent_reported_at_ms = Some(NOW - 1_000);
            assert_eq!(unsupervised(&known), Some(Unsupervised::PromptNotReported));
            known.stale = true;
            assert_eq!(unsupervised(&known), Some(Unsupervised::HostUnreachable));
        }
        let mut other = session("working", "provider", true);
        other.agent = "aider".to_owned();
        assert_eq!(unsupervised(&other), Some(Unsupervised::UnknownAgent));
    }
