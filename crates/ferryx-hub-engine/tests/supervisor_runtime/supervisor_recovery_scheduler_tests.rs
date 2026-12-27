    use ferryx_hub_engine::supervisor::recovery::scheduler::*;

    #[test]
    fn next_account_requires_boolean_opt_in_and_owner_chain() {
        let mut rules = default_rules();
        let chain = vec!["secondary".to_owned()];
        assert!(!QuotaResumePlan::from_rules(&[]).next_account);
        assert_eq!(
            QuotaResumePlan::from_rules(&rules).authorize_next_account(
                "unit-test-provider",
                "secondary",
                &chain
            ),
            Err(ferryx_hub_engine::spend_guard::Refusal::AccountSwitch)
        );
        for value in [
            serde_json::json!(true),
            serde_json::json!(false),
            serde_json::json!("true"),
        ] {
            rules
                .iter_mut()
                .find(|r| r.kind == RuleKind::QuotaResume)
                .unwrap()
                .params["nextAccount"] = value.clone();
            let plan = QuotaResumePlan::from_rules(&rules);
            assert_eq!(plan.next_account, value.as_bool().unwrap_or(false));
            assert_eq!(
                plan.authorize_next_account("unit-test-provider", "secondary", &chain)
                    .is_ok(),
                value == serde_json::json!(true)
            );
            assert_eq!(
                plan.authorize_next_account("unit-test-provider", "other", &chain),
                Err(ferryx_hub_engine::spend_guard::Refusal::AccountSwitch)
            );
            assert_eq!(
                plan.authorize_next_account("unit-test-provider", "secondary", &[]),
                Err(ferryx_hub_engine::spend_guard::Refusal::AccountSwitch)
            );
        }
    }
