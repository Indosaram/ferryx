//! A dispatcher whose local terminal goals are typed into one existing pane, as when the owner
//! chose that pane. A local goal without a pane runs in the run queue (`run_queue_tests`); the
//! suites using this check what the dispatcher does with a typed pane: claims, receipts,
//! settles, holds and completion.
use std::sync::Arc;

use sqlx::SqlitePool;

use ferryx_hub::agent_control::AgentControl;
use ferryx_hub::supervisor::dispatcher::{DispatchResult, Dispatcher};
use ferryx_hub::supervisor::lane_admission::ResourceProbe;
use ferryx_hub::supervisor::run_queue::RunQueue;
use ferryx_hub::supervisor::{attach_session, SupervisorRuntime};

pub(super) struct PaneDispatcher {
    inner: Dispatcher,
    pool: SqlitePool,
    host: String,
    pane: String,
}

impl PaneDispatcher {
    /// The dispatcher of `host`, binding its unbound terminal goals to `pane` before each drain.
    pub(super) fn new(
        pool: &SqlitePool,
        control: Arc<dyn AgentControl>,
        host: &str,
        pane: &str,
    ) -> Self {
        let runtime = SupervisorRuntime::of_test_thread();
        Self {
            inner: Dispatcher::new(
                pool.clone(),
                Arc::clone(&runtime),
                control,
                RunQueue::new(pool.clone(), runtime),
                host,
            ),
            pool: pool.clone(),
            host: host.to_owned(),
            pane: pane.to_owned(),
        }
    }

    pub(super) fn with_resource_probe(mut self, probe: Arc<dyn ResourceProbe>) -> Self {
        self.inner = self.inner.with_resource_probe(probe);
        self
    }

    /// Binds the pane to every goal of this host with a ready dispatch and no pane yet, then
    /// drains.
    pub(super) async fn drain(&self) -> Vec<DispatchResult> {
        bind_ready(&self.pool, &self.host, &self.pane).await;
        self.inner.drain().await
    }
}

/// Binds `pane` to every terminal goal of `host` with a ready dispatch and no pane yet.
pub(super) async fn bind_ready(pool: &SqlitePool, host: &str, pane: &str) {
    let unbound: Vec<(String, i64)> = sqlx::query_as(
        "SELECT b.goal_id, b.generation FROM supervisor_execution_bindings b
          WHERE b.provider_session_id IS NULL AND b.kind = 'pty' AND b.host_id = ?
            AND EXISTS(SELECT 1 FROM supervisor_dispatches d
                        WHERE d.goal_id = b.goal_id AND d.state = 'ready')",
    )
    .bind(host)
    .fetch_all(pool)
    .await
    .unwrap();
    for (goal_id, generation) in unbound {
        attach_session(pool, &goal_id, generation, pane).await.unwrap();
    }
}

impl std::ops::Deref for PaneDispatcher {
    type Target = Dispatcher;

    fn deref(&self) -> &Dispatcher {
        &self.inner
    }
}
