    use std::sync::Mutex;

    use ferryx_hub_core::error::Result;
    use ferryx_hub_engine::supervisor::core_agent::{CoreStatus, TurnReply, TurnRequest};
    use ferryx_hub_engine::supervisor::scope::ConversationScope;
    use ferryx_hub_engine::supervisor::core_model::*;
    use std::sync::Arc;
    use std::time::Duration;
    use ferryx_hub_core::error::HubError;
    use ferryx_hub_engine::supervisor::core_agent::SupervisorCore;
    use ferryx_hub_engine::supervisor::core_agent::TURN_TIMED_OUT;
    use ferryx_hub_engine::supervisor::fault::TurnContext;
    use ferryx_hub_engine::supervisor::fault::TurnFault;
    use ferryx_hub_engine::supervisor::core_agent;
    use async_trait::async_trait;
    use ferryx_hub_engine::lanes::kibitzer::ModelTurn as _;

    /// Fails every judgment with `code` and keeps the deadline it was given.
    struct Failing {
        code: &'static str,
        deadlines: Mutex<Vec<Duration>>,
    }

    #[async_trait]
    impl SupervisorCore for Failing {
        async fn turn(&self, _: &ConversationScope, _: u64, _: TurnRequest) -> Result<TurnReply> {
            Err(HubError::message("this core only judges"))
        }

        async fn decide(&self, _: &str, deadline: Duration) -> Result<String> {
            self.deadlines.lock().unwrap().push(deadline);
            Err(HubError::Agent {
                code: self.code,
                message: "no judgment".to_owned(),
            })
        }

        async fn stop(&self, _: &ConversationScope) -> Result<()> {
            Ok(())
        }

        async fn models(&self) -> Result<Vec<String>> {
            Ok(Vec::new())
        }

        async fn readiness(&self) -> Result<CoreStatus> {
            Ok(CoreStatus::default())
        }
    }

    #[tokio::test]
    async fn a_failed_judgment_reaches_the_caller_with_its_kind() {
        let limit = Duration::from_secs(7);
        for (code, timed_out) in [(TURN_TIMED_OUT, true), (core_agent::CORE_STOPPED, false)] {
            let core = Arc::new(Failing {
                code,
                deadlines: Mutex::default(),
            });
            let model = CoreModel::new(core.clone(), limit);
            let fault = model
                .complete_typed("judge", TurnContext::Fresh, None)
                .await
                .unwrap_err();
            assert_eq!(matches!(fault, TurnFault::TimedOut), timed_out);
            assert!(model.complete("judge").await.is_err());
            assert_eq!(*core.deadlines.lock().unwrap(), [limit, limit]);
        }
    }
