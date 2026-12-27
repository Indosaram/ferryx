    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;
    use sqlx::SqlitePool;

    use ferryx_hub_engine::goals::converge::*;
    use ferryx_hub_engine::goals::contract::Contract;
    use ferryx_hub_engine::goals::evidence::EvidenceBundle;
    use ferryx_hub_engine::goals::evidence::EvidenceItem;
    use ferryx_hub_engine::goals::types::EvidenceSource;
    use ferryx_hub_engine::goals::types::GoalError;
    use ferryx_hub_engine::judge::Judge;
    use serde_json::json;
    use ferryx_hub_engine::goals::contract::Requirement;
    use ferryx_hub_engine::goals::evidence::CLAIM_REF;
    use ferryx_hub_engine::goals::types::{GoalMode, RequirementStatus};
    use ferryx_hub_engine::lanes::kibitzer::ModelTurn;

    const CLAIM_TEXT: &str = "[CLAIM_DONE] lane-a | everything is finished";

    /// Answers each turn with the next scripted reply; `None` is a failed turn.
    struct ScriptedModel {
        replies: Mutex<VecDeque<Option<String>>>,
        prompts: Arc<Mutex<Vec<String>>>,
    }

    #[async_trait]
    impl ModelTurn for ScriptedModel {
        async fn complete(&self, prompt: &str) -> ferryx_hub_core::error::Result<String> {
            self.prompts.lock().unwrap().push(prompt.to_owned());
            self.replies
                .lock()
                .unwrap()
                .pop_front()
                .flatten()
                .ok_or_else(|| ferryx_hub_core::error::HubError::message("offline"))
        }
    }

    struct Harness {
        judge: Judge,
        pool: SqlitePool,
        prompts: Arc<Mutex<Vec<String>>>,
    }

    impl Harness {
        async fn new(replies: Vec<Option<String>>) -> Self {
            let pool = ferryx_hub_core::storage::memory().await.unwrap();
            let prompts = Arc::new(Mutex::new(Vec::new()));
            let model = ScriptedModel {
                replies: Mutex::new(replies.into()),
                prompts: prompts.clone(),
            };
            let judge = Judge::bare()
                .with_pool(pool.clone())
                .with_fallback(Arc::new(model));
            Self {
                judge,
                pool,
                prompts,
            }
        }

        async fn replying(text: &str) -> Self {
            Self::new(vec![Some(text.to_owned())]).await
        }

        fn prompts(&self) -> Vec<String> {
            self.prompts.lock().unwrap().clone()
        }

        async fn convergence_calls(&self) -> i64 {
            sqlx::query_scalar(
                "SELECT COUNT(*) FROM judge_calls WHERE purpose = 'convergence_check' AND kind = 'structured'",
            )
            .fetch_one(&self.pool)
            .await
            .unwrap()
        }
    }

    fn contract(ids: &[&str]) -> Contract {
        Contract {
            lane_key: "lane-a".into(),
            mode: GoalMode::Supervised,
            turn_limit: 20,
            turns_used: 0,
            revision: 1,
            stop_reason: None,
            stop_detail: None,
            proposal: None,
            requirements: ids
                .iter()
                .map(|id| Requirement {
                    id: (*id).into(),
                    text: format!("requirement {id}"),
                    verifier: format!("check {id}"),
                    status: RequirementStatus::Met,
                    evidence: vec!["sig:7".into()],
                    updated_at: "2026-10-24T00:00:00Z".into(),
                })
                .collect(),
            updated_at: "2026-10-24T00:00:00Z".into(),
        }
    }

    fn item(reference: &str, source: EvidenceSource, passed: Option<bool>) -> EvidenceItem {
        EvidenceItem {
            reference: reference.into(),
            source,
            passed,
            detail: format!("detail of {reference}"),
        }
    }

    fn evidence() -> EvidenceBundle {
        EvidenceBundle {
            lane_key: "lane-a".into(),
            items: vec![
                item("observer:state", EvidenceSource::FerryxObserver, None),
                item("sig:0", EvidenceSource::FerryxSignal, Some(true)),
                item("sig:1", EvidenceSource::FerryxSignal, Some(false)),
                item("git:clean", EvidenceSource::FerryxGit, Some(true)),
                item("git:dirty", EvidenceSource::FerryxGit, Some(false)),
                item("git:unknown", EvidenceSource::FerryxGit, None),
                item(
                    "observer:no-pane",
                    EvidenceSource::FerryxObserver,
                    Some(false),
                ),
                item("sig:invalid", EvidenceSource::FerryxSignal, None),
                EvidenceItem {
                    reference: CLAIM_REF.into(),
                    source: EvidenceSource::AgentClaim,
                    passed: None,
                    detail: CLAIM_TEXT.into(),
                },
            ],
        }
    }

    fn reply(verdicts: &[(&str, bool, &[&str])]) -> String {
        let requirements: Vec<serde_json::Value> = verdicts
            .iter()
            .map(|(id, met, refs)| {
                serde_json::json!({"req_id": id, "met": met, "evidence_refs": refs})
            })
            .collect();
        serde_json::json!({ "requirements": requirements }).to_string()
    }

    async fn run(verdicts: &[(&str, bool, &[&str])]) -> ConvergenceOutcome {
        let ids: Vec<&str> = verdicts.iter().map(|(id, _, _)| *id).collect();
        let harness = Harness::replying(&reply(verdicts)).await;
        converge(&harness.judge, &contract(&ids), &evidence())
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn all_met_with_signal_refs_converges() {
        let outcome = run(&[
            ("r1", true, &["sig:0"]),
            ("r2", true, &["git:clean", CLAIM_REF]),
        ])
        .await;
        let ConvergenceOutcome::Converged { verdicts } = outcome else {
            panic!("expected Converged, got {outcome:?}");
        };
        assert!(verdicts.iter().all(|verdict| verdict.met));
        assert_eq!(verdicts[1].evidence_refs, ["git:clean", CLAIM_REF]);
    }

    async fn assert_downgraded(refs: &[&str]) {
        let outcome = run(&[("r1", true, &["sig:0"]), ("r2", true, refs)]).await;
        let ConvergenceOutcome::Diverged {
            verdicts,
            unmet_ids,
        } = outcome
        else {
            panic!("refs {refs:?} must diverge, got {outcome:?}");
        };
        assert_eq!(unmet_ids, ["r2"], "refs {refs:?}");
        assert!(verdicts[0].met);
        assert!(!verdicts[1].met);
        assert_eq!(verdicts[1].evidence_refs, refs);
    }

    #[tokio::test]
    async fn a_met_citing_only_the_claim_is_downgraded() {
        assert_downgraded(&[CLAIM_REF]).await;
        assert_downgraded(&[]).await;
    }

    #[tokio::test]
    async fn a_fabricated_ref_is_downgraded() {
        assert_downgraded(&["sig:999"]).await;
        assert_downgraded(&["git:nonexistent"]).await;
        assert_downgraded(&["sig:0", "sig:999"]).await;
    }

    #[tokio::test]
    async fn failing_evidence_is_downgraded() {
        assert_downgraded(&["sig:1"]).await;
        assert_downgraded(&["git:dirty"]).await;
        assert_downgraded(&["sig:0", "git:dirty"]).await;
        assert_downgraded(&["git:unknown"]).await;
        assert_downgraded(&["observer:no-pane"]).await;
        assert_downgraded(&["sig:invalid"]).await;
    }

    #[tokio::test]
    async fn a_model_unmet_verdict_diverges() {
        let outcome = run(&[("r1", false, &["sig:0"]), ("r2", true, &["git:clean"])]).await;
        assert!(matches!(
            outcome,
            ConvergenceOutcome::Diverged { ref unmet_ids, .. } if unmet_ids == &["r1"]
        ));
    }

    #[tokio::test]
    async fn the_prompt_carries_no_assessment_verdicts_or_claim_text() {
        let harness = Harness::replying(&reply(&[("r1", true, &["sig:0"])])).await;
        converge(&harness.judge, &contract(&["r1"]), &evidence())
            .await
            .unwrap();
        let prompts = harness.prompts();
        assert_eq!(prompts.len(), 1);
        let prompt = &prompts[0];
        assert!(!prompt.contains("\"decision\""));
        assert!(!prompt.contains("\"gaps\""));
        assert!(!prompt.contains(CLAIM_TEXT));
        assert!(prompt.contains(CLAIM_REF));

        let input =
            serde_json::to_value(ConvergeInput::new(&contract(&["r1"]), &evidence())).unwrap();
        let mut keys: Vec<&str> = input
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(keys, ["evidence", "requirements"]);
        let mut requirement_keys: Vec<&str> = input["requirements"][0]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        requirement_keys.sort_unstable();
        assert_eq!(requirement_keys, ["req_id", "text", "verifier"]);
        let claim = input["evidence"]
            .as_array()
            .unwrap()
            .iter()
            .find(|value| value["ref"] == CLAIM_REF)
            .unwrap();
        assert_eq!(claim["attested"], false);
        assert!(claim["summary"].is_null());
        let signal = input["evidence"]
            .as_array()
            .unwrap()
            .iter()
            .find(|value| value["ref"] == "sig:0")
            .unwrap();
        assert_eq!(signal["attested"], true);
        assert_eq!(signal["passed"], true);
    }

    #[tokio::test]
    async fn twice_malformed_or_incomplete_replies_are_judge_unavailable() {
        let contract = contract(&["r1", "r2"]);
        let replies = [
            "not json".to_owned(),
            reply(&[("r1", true, &["sig:0"])]),
            reply(&[("r1", true, &["sig:0"]), ("r1", true, &["sig:0"]), ("r2", true, &["sig:0"])]),
            reply(&[("r1", true, &["sig:0"]), ("r2", true, &["sig:0"]), ("r9", true, &["sig:0"])]),
            r#"{"requirements":[{"req_id":"r1","met":true,"evidence_refs":[],"decision":"complete"}]}"#
                .to_owned(),
        ];
        for text in replies {
            let harness = Harness::new(vec![Some(text.clone()), Some(text.clone())]).await;
            assert!(
                matches!(
                    converge(&harness.judge, &contract, &evidence()).await,
                    Err(GoalError::JudgeUnavailable)
                ),
                "{text}"
            );
            assert_eq!(harness.prompts().len(), 2, "{text}");
            assert_eq!(harness.convergence_calls().await, 2, "{text}");
        }
    }

    #[tokio::test]
    async fn a_malformed_reply_succeeds_on_the_retry() {
        let harness = Harness::new(vec![
            Some("not json".to_owned()),
            Some(reply(&[("r1", true, &["sig:0"])])),
        ])
        .await;
        let outcome = converge(&harness.judge, &contract(&["r1"]), &evidence())
            .await
            .unwrap();
        assert!(matches!(outcome, ConvergenceOutcome::Converged { .. }));
        let prompts = harness.prompts();
        assert_eq!(prompts.len(), 2);
        assert!(prompts[1].starts_with(&prompts[0]));
        assert!(prompts[1].len() > prompts[0].len());
        assert_eq!(harness.convergence_calls().await, 2);
    }

    #[tokio::test]
    async fn a_model_failure_is_judge_unavailable() {
        let harness = Harness::new(vec![None]).await;
        assert!(matches!(
            converge(&harness.judge, &contract(&["r1"]), &evidence()).await,
            Err(GoalError::JudgeUnavailable)
        ));
        assert_eq!(harness.prompts().len(), 1, "a failed turn is not retried");
    }

    #[tokio::test]
    async fn no_fallback_model_is_judge_unavailable() {
        assert!(matches!(
            converge(&Judge::bare(), &contract(&["r1"]), &evidence()).await,
            Err(GoalError::JudgeUnavailable)
        ));
    }

    #[tokio::test]
    async fn a_fenced_reply_is_accepted_and_ordered_by_the_contract() {
        let text = format!(
            "```json\n{}\n```",
            reply(&[("r2", true, &["git:clean"]), ("r1", true, &["sig:0"])])
        );
        let harness = Harness::replying(&text).await;
        let outcome = converge(&harness.judge, &contract(&["r1", "r2"]), &evidence())
            .await
            .unwrap();
        let ConvergenceOutcome::Converged { verdicts } = outcome else {
            panic!("expected Converged");
        };
        let ids: Vec<&str> = verdicts
            .iter()
            .map(|verdict| verdict.req_id.as_str())
            .collect();
        assert_eq!(ids, ["r1", "r2"]);
    }

    #[test]
    fn the_instruction_prefix_is_the_same_across_differing_goals() {
        let one = build_prompt(&ConvergeInput::new(&contract(&["r1"]), &evidence()));
        let mut other_contract = contract(&["r1", "r2", "r3"]);
        other_contract.lane_key = "lane-b".into();
        other_contract.revision = 9;
        let other = build_prompt(&ConvergeInput::new(&other_contract, &evidence()));
        assert_ne!(one, other);
        let (prefix_one, delta_one) = ferryx_hub_engine::usage::split_prompt(&one).unwrap();
        let (prefix_other, delta_other) = ferryx_hub_engine::usage::split_prompt(&other).unwrap();
        assert_eq!(prefix_one, CONVERGE_PREFIX);
        assert_eq!(prefix_one, prefix_other);
        assert_ne!(delta_one, delta_other);
        assert!(!prefix_one.contains("lane-a") && !prefix_one.contains("r1"));
    }
