//! An owner chat's engine for tests that has the real work tools behind it.
use std::sync::Arc;

use async_trait::async_trait;
use sqlx::SqlitePool;

use super::owner_turn::Conversation;
use super::work_tools::ChatWorkTools;
use crate::supervisor::scope::ConversationScope;
use crate::supervisor::work_call::{
    WorkToolCall, WorkToolHandler, WorkToolRequest, WorkerPreference,
};
use crate::supervisor::SupervisorRuntime;

/// An owner chat's engine: every turn submits work that names no project, as the model does
/// whatever the owner wrote, or calls no work tool at all while `quiet` is set. The next
/// turn fails after its tool calls when `cut` is set, and tells `hold` and never ends when that
/// is set.
pub struct Submitting {
    tools: ChatWorkTools,
    pub cut: std::sync::atomic::AtomicBool,
    pub quiet: std::sync::atomic::AtomicBool,
    pub hold: std::sync::Mutex<Option<Arc<tokio::sync::Notify>>>,
    /// What the next stop waits for before the engine has ended its turn.
    pub ending: std::sync::Mutex<Option<Arc<tokio::sync::Notify>>>,
}

impl Submitting {
    pub fn new(pool: &SqlitePool) -> Arc<Self> {
        let runtime = crate::supervisor::SupervisorRuntime::of_test_thread();
        Arc::new(Self {
            tools: ChatWorkTools::new(pool.clone(), runtime),
            cut: Default::default(),
            quiet: Default::default(),
            hold: Default::default(),
            ending: Default::default(),
        })
    }
}

#[async_trait]
impl Conversation for Submitting {
    async fn converse(
        &self,
        scope: &ConversationScope,
        turn: u64,
        _message: &str,
    ) -> std::result::Result<String, String> {
        if !self.quiet.load(std::sync::atomic::Ordering::SeqCst) {
            let submit = WorkToolCall::Submit {
                title: "Write result.txt".into(),
                requirements: vec![
                    "result.txt contains READY | check: command [\"cargo\",\"test\"]".into(),
                ],
                worker: WorkerPreference::Any,
                project: None,
                cwd: None,
                checks: Vec::new(),
            };
            self.tools
                .handle(WorkToolRequest {
                    engine_corrects: false,
                    request_id: "submitting".into(),
                    scope: scope.clone(),
                    turn: Some(turn),
                    call: submit,
                })
                .await
                .map_err(|rejection| rejection.message)?;
        }
        let hold = self.hold.lock().unwrap().take();
        if let Some(held) = hold {
            held.notify_one();
            std::future::pending::<()>().await;
        }
        if self.cut.swap(false, std::sync::atomic::Ordering::SeqCst) {
            return Err("MHC_ENGINE_EXITED: gone".into());
        }
        self.tools.finish_turn(scope, turn).await;
        Ok("noted".into())
    }

    async fn stop(&self, _scope: &ConversationScope) {
        let ending = self.ending.lock().unwrap().take();
        if let Some(ending) = ending {
            ending.notified().await;
        }
    }

    fn runtime(&self) -> Arc<SupervisorRuntime> {
        SupervisorRuntime::of_test_thread()
    }
}
