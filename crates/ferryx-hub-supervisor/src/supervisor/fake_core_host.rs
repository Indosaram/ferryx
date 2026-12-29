//! A scripted harness host, so channel tests run owner turns on the real supervisor core.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde_json::Value;
use tokio::sync::{mpsc, Notify};

use super::core_agent::{save_settings, AgentCore, CoreChoice, CoreSettings};
use super::fap_host::CoreHost;
use super::orchestration::{AgentHost, HarnessInfo, RunEnd, RunEvent, RunRequest};
use super::SupervisorRuntime;
use crate::error::{HubError, Result};
use crate::goals::SqlitePool;

const HARNESS: &str = "fake";

/// A run as the core asked for it, with the harness arguments.
pub struct Asked {
    pub request: RunRequest,
    pub args: Vec<String>,
}

/// Answers `answer: <owner message>`, or `NO_REPLY` to a message holding `SAY_NOTHING`.
#[derive(Default)]
pub struct FakeCoreHost {
    messages: Mutex<Vec<String>>,
    /// Scripted answers, by a marker the message holds.
    replies: Mutex<Vec<(String, String)>>,
    failing: AtomicBool,
    /// A message holding this marker starts a run that never ends.
    hold: Mutex<Option<String>>,
    held: Mutex<Vec<mpsc::Sender<RunEvent>>>,
    runs: Mutex<Vec<Asked>>,
    stopped: Mutex<Vec<String>>,
    asked: Notify,
}

impl FakeCoreHost {
    /// The owner messages the core was asked to answer, oldest first.
    pub fn messages(&self) -> Vec<String> {
        self.messages.lock().expect("lock").clone()
    }

    /// Answers every later message holding `marker` with `text`, replacing an earlier script.
    pub fn reply(&self, marker: &str, text: &str) {
        let mut replies = self.replies.lock().expect("lock");
        replies.retain(|(known, _)| known != marker);
        replies.push((marker.to_owned(), text.to_owned()));
    }

    /// Leaves every later run of a message holding `marker` unfinished.
    pub fn hold(&self, marker: &str) {
        *self.hold.lock().expect("lock") = Some(marker.to_owned());
    }

    /// Every run started so far, oldest first.
    pub fn runs(&self) -> std::sync::MutexGuard<'_, Vec<Asked>> {
        self.runs.lock().expect("lock")
    }

    fn record(&self, request: &RunRequest, args: &[String]) {
        self.runs().push(Asked {
            request: request.clone(),
            args: args.to_vec(),
        });
    }

    /// Waits until the core has asked for a run not yet waited for.
    pub async fn asked(&self) {
        self.asked.notified().await;
    }

    /// The runs held so far report their thread, `held`.
    pub fn start_held(&self) {
        for events in self.held.lock().expect("lock").iter() {
            events
                .try_send(RunEvent::Started {
                    thread: "held".to_owned(),
                })
                .expect("the channel holds the start");
        }
    }

    /// The runs held so far start a tool call.
    pub fn work_held(&self) {
        for events in self.held.lock().expect("lock").iter() {
            events
                .try_send(RunEvent::Tool {
                    id: "1".to_owned(),
                    name: "bash".to_owned(),
                    done: false,
                    failed: false,
                })
                .expect("the channel holds the tool call");
        }
    }

    /// The threads the core stopped, oldest first.
    pub fn stopped(&self) -> Vec<String> {
        self.stopped.lock().expect("lock").clone()
    }

    /// Every later run fails to start.
    pub fn fail_runs(&self) {
        self.failing.store(true, Ordering::SeqCst);
    }

    /// The runs held so far break off without a result, and every later one fails to start.
    pub fn fail_held(&self) {
        self.fail_runs();
        self.held.lock().expect("lock").clear();
    }

    /// The runs held so far end with the answer `text`, and no later one is held.
    pub fn finish_held(&self, text: &str) {
        *self.hold.lock().expect("lock") = None;
        for events in self.held.lock().expect("lock").drain(..) {
            let started = RunEvent::Started {
                thread: "held".to_owned(),
            };
            let ended = RunEvent::Ended(RunEnd::Succeeded {
                response: text.to_owned(),
            });
            for event in [started, ended] {
                events
                    .try_send(event)
                    .expect("the channel holds the whole run");
            }
        }
    }
}

#[async_trait]
impl AgentHost for FakeCoreHost {
    async fn harnesses(&self) -> Result<Vec<HarnessInfo>> {
        Ok(vec![HarnessInfo {
            id: HARNESS.to_owned(),
            available: true,
            resume: true,
            permissions: vec!["read-only".to_owned()],
            ..HarnessInfo::default()
        }])
    }

    async fn run(&self, request: RunRequest) -> Result<mpsc::Receiver<RunEvent>> {
        self.record(&request, &[]);
        self.script(request)
    }

    async fn steer(&self, _: &str, _: &str) -> Result<()> {
        Ok(())
    }

    async fn answer(&self, _: &str, _: &str, _: Value) -> Result<()> {
        Ok(())
    }

    async fn stop(&self, thread: &str) -> Result<()> {
        self.stopped.lock().expect("lock").push(thread.to_owned());
        Ok(())
    }

    async fn close(&self, _: &str) -> Result<()> {
        Ok(())
    }
}

impl FakeCoreHost {
    /// A message holding `DECLINE_ME` has its `bash` call declined before the answer, and one
    /// holding `OVER_QUOTA` ends on a used-up quota instead of the answer.
    fn script(&self, request: RunRequest) -> Result<mpsc::Receiver<RunEvent>> {
        // As the real host: a permission mode the harness does not list is refused.
        if let Some(mode) = &request.permission {
            if request.harness_id != HARNESS || mode != "read-only" {
                return Err(HubError::Agent {
                    code: super::fap_host::PERMISSION_UNSUPPORTED,
                    message: format!(
                        "harness {} does not offer the permission mode {mode}",
                        request.harness_id
                    ),
                });
            }
        }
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
        let declined = message.contains("DECLINE_ME");
        let over_quota = message.contains("OVER_QUOTA");
        self.messages.lock().expect("lock").push(message);
        self.asked.notify_one();
        let (events, receiver) = mpsc::channel(4);
        if held {
            self.held.lock().expect("lock").push(events);
            return Ok(receiver);
        }
        let tool = |done| RunEvent::Tool {
            id: "1".to_owned(),
            name: "bash".to_owned(),
            done,
            failed: done,
        };
        let mut script = vec![RunEvent::Started {
            thread: request.thread.unwrap_or(request.run_id),
        }];
        if declined {
            script.extend([tool(false), tool(true)]);
        }
        script.push(RunEvent::Ended(if over_quota {
            RunEnd::Failed {
                code: "PROVIDER".to_owned(),
                message: "429 quota exceeded".to_owned(),
            }
        } else {
            RunEnd::Succeeded { response }
        }));
        for event in script {
            events
                .try_send(event)
                .expect("the channel holds the whole run");
        }
        Ok(receiver)
    }
}

#[async_trait]
impl CoreHost for FakeCoreHost {
    async fn run_with_args(
        &self,
        request: RunRequest,
        extra_args: &[String],
    ) -> Result<mpsc::Receiver<RunEvent>> {
        self.record(&request, extra_args);
        self.script(request)
    }
}

/// The core's data folder, removed when the test drops it.
pub struct DataDir(PathBuf);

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
pub async fn core(pool: &SqlitePool) -> (Arc<AgentCore>, Arc<FakeCoreHost>, DataDir) {
    core_on(pool, HARNESS).await
}

/// [`core`] whose setting names `harness`.
pub async fn core_on(
    pool: &SqlitePool,
    harness: &str,
) -> (Arc<AgentCore>, Arc<FakeCoreHost>, DataDir) {
    let settings = CoreSettings {
        core: CoreChoice {
            harness: harness.to_owned(),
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
