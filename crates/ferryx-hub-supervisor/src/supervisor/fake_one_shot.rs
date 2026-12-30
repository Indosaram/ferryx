//! A scripted one-shot runner, so tests run judgments on the real supervisor core.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;

use super::core_agent::{save_settings, AgentCore, CoreChoice, CoreSettings};
use super::one_shot::{Answer, Judgment, OneShot, RunFailure};
use super::SupervisorRuntime;
use crate::goals::SqlitePool;
use crate::usage::TokenUsage;

const HARNESS: &str = "fake";
/// A prompt holding this runs until its deadline.
pub const HANG: &str = "HANG";
/// A prompt holding this ends on a used-up quota.
pub const OVER_QUOTA: &str = "OVER_QUOTA";

/// A judgment as the core asked for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Asked {
    pub harness: String,
    pub model: Option<String>,
    pub prompt: String,
}

/// Answers every judgment with its prompt, its length as the usage.
#[derive(Default)]
pub struct FakeOneShot {
    asked: Mutex<Vec<Asked>>,
    failing: AtomicBool,
    refused: Mutex<Vec<String>>,
}

impl FakeOneShot {
    /// Every judgment asked so far, oldest first.
    pub fn asked(&self) -> Vec<Asked> {
        self.asked.lock().expect("lock").clone()
    }

    /// The prompts of every judgment asked so far, oldest first.
    pub fn prompts(&self) -> Vec<String> {
        self.asked().into_iter().map(|asked| asked.prompt).collect()
    }

    /// Every later run fails to start.
    pub fn fail_runs(&self) {
        self.failing.store(true, Ordering::SeqCst);
    }

    /// `harness` has no tools-off mode from now on.
    pub fn refuse(&self, harness: &str) {
        self.refused.lock().expect("lock").push(harness.to_owned());
    }
}

#[async_trait]
impl OneShot for FakeOneShot {
    async fn run(&self, judgment: Judgment<'_>) -> Result<Answer, RunFailure> {
        self.asked.lock().expect("lock").push(Asked {
            harness: judgment.harness.to_owned(),
            model: judgment.model.map(str::to_owned),
            prompt: judgment.prompt.to_owned(),
        });
        if self
            .refused
            .lock()
            .expect("lock")
            .iter()
            .any(|harness| harness == judgment.harness)
        {
            return Err(RunFailure::Unavailable(format!(
                "{} has no tools-off mode",
                judgment.harness
            )));
        }
        if judgment.prompt.contains(HANG) {
            tokio::time::sleep_until(judgment.deadline).await;
            return Err(RunFailure::TimedOut);
        }
        if self.failing.load(Ordering::SeqCst) {
            return Err(RunFailure::Failed {
                note: "the harness did not start".to_owned(),
                message: "the harness did not start".to_owned(),
                usage: TokenUsage::default(),
            });
        }
        if judgment.prompt.contains(OVER_QUOTA) {
            return Err(RunFailure::Failed {
                note: "the run failed".to_owned(),
                message: "429 quota exceeded".to_owned(),
                usage: TokenUsage::default(),
            });
        }
        Ok(Answer {
            text: judgment.prompt.to_owned(),
            usage: TokenUsage {
                total: u64::try_from(judgment.prompt.len()).ok(),
                ..TokenUsage::default()
            },
        })
    }
}

/// The core's data folder, removed when the test drops it.
pub struct DataDir(PathBuf);

impl DataDir {
    pub fn new() -> Self {
        let path = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        std::fs::create_dir_all(&path).expect("data folder");
        Self(path)
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Default for DataDir {
    fn default() -> Self {
        Self::new()
    }
}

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

/// A core on a [`FakeOneShot`] over `pool`.
pub async fn core(pool: &SqlitePool) -> (Arc<AgentCore>, Arc<FakeOneShot>, DataDir) {
    core_on(pool, HARNESS).await
}

/// [`core`] whose setting names `harness`.
pub async fn core_on(
    pool: &SqlitePool,
    harness: &str,
) -> (Arc<AgentCore>, Arc<FakeOneShot>, DataDir) {
    let settings = CoreSettings {
        core: CoreChoice {
            harness: harness.to_owned(),
            model: None,
        },
        fallback: None,
    };
    save_settings(pool, &settings).await.expect("core settings");
    let runner = Arc::new(FakeOneShot::default());
    let data = DataDir::new();
    let core = AgentCore::new(
        pool.clone(),
        runner.clone(),
        SupervisorRuntime::of_test_thread(),
        data.path().to_string_lossy().into_owned(),
    );
    (Arc::new(core), runner, data)
}
