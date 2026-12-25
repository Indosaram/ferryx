//! A scripted harness host, so channel tests run owner turns on the real supervisor core.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde_json::Value;
use tokio::sync::{mpsc, Notify};

use super::core_agent::{save_settings, AgentCore, CoreChoice, CoreSettings};
use super::fap_host::{CoreHost, McpServer};
use super::orchestration::{AgentHost, HarnessInfo, RunEnd, RunEvent, RunRequest};
use super::SupervisorRuntime;
use crate::error::{HubError, Result};
use crate::goals::SqlitePool;

const HARNESS: &str = "fake";

/// Answers `answer: <owner message>`, or `NO_REPLY` to a message holding `SAY_NOTHING`.
#[derive(Default)]
pub(crate) struct FakeCoreHost {
    messages: Mutex<Vec<String>>,
    /// Scripted answers, by a marker the message holds.
    replies: Mutex<Vec<(String, String)>>,
    failing: AtomicBool,
    /// A message holding this marker starts a run that never ends.
    hold: Mutex<Option<String>>,
    held: Mutex<Vec<mpsc::Sender<RunEvent>>>,
    asked: Notify,
}

impl FakeCoreHost {
    /// The owner messages the core was asked to answer, oldest first.
    pub(crate) fn messages(&self) -> Vec<String> {
        self.messages.lock().expect("lock").clone()
    }

    /// Answers every later message holding `marker` with `text`, replacing an earlier script.
    pub(crate) fn reply(&self, marker: &str, text: &str) {
        let mut replies = self.replies.lock().expect("lock");
        replies.retain(|(known, _)| known != marker);
        replies.push((marker.to_owned(), text.to_owned()));
    }

    /// Leaves every later run of a message holding `marker` unfinished.
    pub(crate) fn hold(&self, marker: &str) {
        *self.hold.lock().expect("lock") = Some(marker.to_owned());
    }

    /// Waits until the core has asked for a run not yet waited for.
    pub(crate) async fn asked(&self) {
        self.asked.notified().await;
    }

    /// Every later run fails to start.
    pub(crate) fn fail_runs(&self) {
        self.failing.store(true, Ordering::SeqCst);
    }
}

#[async_trait]
impl AgentHost for FakeCoreHost {
    async fn harnesses(&self) -> Result<Vec<HarnessInfo>> {
        Ok(vec![HarnessInfo {
            id: HARNESS.to_owned(),
            available: true,
            resume: true,
            ..HarnessInfo::default()
        }])
    }

    async fn run(&self, request: RunRequest) -> Result<mpsc::Receiver<RunEvent>> {
        if self.failing.load(Ordering::SeqCst) {
            return Err(HubError::Message("the harness did not start".to_owned()));
        }
        let message = request
            .prompt
            .rsplit("## The owner's message\n")
            .next()
            .unwrap_or_default()
            .to_owned();
        let scripted = self
            .replies
            .lock()
            .expect("lock")
            .iter()
            .find(|(marker, _)| message.contains(marker.as_str()))
            .map(|(_, text)| text.clone());
        let response = match scripted {
            Some(text) => text,
            None if message.contains("SAY_NOTHING") => "NO_REPLY".to_owned(),
            None => format!("answer: {message}"),
        };
        let held = self
            .hold
            .lock()
            .expect("lock")
            .as_ref()
            .is_some_and(|marker| message.contains(marker.as_str()));
        self.messages.lock().expect("lock").push(message);
        self.asked.notify_one();
        let (events, receiver) = mpsc::channel(2);
        if held {
            self.held.lock().expect("lock").push(events);
            return Ok(receiver);
        }
        for event in [
            RunEvent::Started {
                thread: request.thread.unwrap_or(request.run_id),
            },
            RunEvent::Ended(RunEnd::Succeeded { response }),
        ] {
            events.try_send(event).expect("the channel holds the whole run");
        }
        Ok(receiver)
    }

    async fn steer(&self, _: &str, _: &str) -> Result<()> {
        Ok(())
    }

    async fn answer(&self, _: &str, _: &str, _: Value) -> Result<()> {
        Ok(())
    }

    async fn stop(&self, _: &str) -> Result<()> {
        Ok(())
    }

    async fn close(&self, _: &str) -> Result<()> {
        Ok(())
    }
}

#[async_trait]
impl CoreHost for FakeCoreHost {
    async fn run_with_mcp(
        &self,
        request: RunRequest,
        _: &[McpServer],
    ) -> Result<mpsc::Receiver<RunEvent>> {
        self.run(request).await
    }
}

/// The core's data folder, removed when the test drops it.
pub(crate) struct DataDir(PathBuf);

impl Drop for DataDir {
    fn drop(&mut self) {
        match std::fs::remove_dir_all(&self.0) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                tracing::warn!(%error, "the test data folder was not removed");
            }
            _ => {}
        }
    }
}

/// A core on a [`FakeCoreHost`] over `pool`.
pub(crate) async fn core(pool: &SqlitePool) -> (Arc<AgentCore>, Arc<FakeCoreHost>, DataDir) {
    let settings = CoreSettings {
        core: CoreChoice {
            harness: HARNESS.to_owned(),
            model: None,
        },
        fallback: None,
    };
    save_settings(pool, &settings).await.expect("core settings");
    let host = Arc::new(FakeCoreHost::default());
    let data = DataDir(std::env::temp_dir().join(uuid::Uuid::new_v4().to_string()));
    let core = AgentCore::new(
        pool.clone(),
        host.clone(),
        SupervisorRuntime::of_test_thread(),
        data.0.to_string_lossy().into_owned(),
    );
    (Arc::new(core), host, data)
}
