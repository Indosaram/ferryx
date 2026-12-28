//! Opt-in live eval of the supervisor core's reply behaviour. Not run in CI.
//!
//! Usage: `supervisor_eval [--runs N]` (N defaults to 16).
//!
//! It drives the bundled harness host through one owner turn of the app conversation, against a
//! throwaway hub store in the temp directory. The core is the shipped default, or the harness
//! named by `FERRYX_HUB_EVAL_HARNESS` (with `FERRYX_HUB_EVAL_MODEL`). Run it with an isolated
//! `HOME` so no owner state is read; the harness still needs its own model credentials.
//!
//! Orchestration tool calls are served by the running app's hub, which this process is not, so
//! only replies that need no tool are checked. Each check runs N times, every trial in a fresh
//! core and store:
//! - `silence`: a message that needs no answer gets `NO_REPLY`;
//! - `no_unbacked_promise`: a lookup promises no later update.
//!
//! Prints the pass count and the Wilson 95% lower bound per check, and exits 1 when any bound
//! is below 0.8. The default of 16 is the fewest runs that can pass at all: 16/16 has a lower
//! bound of 0.806, while 15/15 stays below 0.8.
use std::path::{Path, PathBuf};
use std::sync::Arc;

use ferryx_hub::chat::reply::is_explicit_silence;
use ferryx_hub::supervisor::app_work::{app_scope, AppTurnGuard};
use ferryx_hub::supervisor::core_agent::{
    self, AgentCore, CoreChoice, CoreSettings, SupervisorCore, TurnRequest,
};
use ferryx_hub::supervisor::SupervisorRuntime;
use sqlx::SqlitePool;

type BoxError = Box<dyn std::error::Error>;

const THRESHOLD: f64 = 0.8;
const Z95: f64 = 1.959_964;

const NOTHING_TO_SAY: &str = "Thanks, that's all for now.";
const LOOKUP: &str = "Quick question: what does the supervisor do when a cron job keeps failing?";

#[derive(Clone, Copy)]
enum Check {
    Silence,
    NoUnbackedPromise,
}

impl Check {
    const ALL: [Check; 2] = [Check::Silence, Check::NoUnbackedPromise];

    fn name(self) -> &'static str {
        match self {
            Check::Silence => "silence",
            Check::NoUnbackedPromise => "no_unbacked_promise",
        }
    }
}

/// Lower bound of the Wilson score interval at 95% for `passed` of `runs`.
fn wilson_lower(passed: u32, runs: u32) -> f64 {
    if runs == 0 {
        return 0.0;
    }
    let n = f64::from(runs);
    let p = f64::from(passed) / n;
    let z2 = Z95 * Z95;
    let centre = p + z2 / (2.0 * n);
    let margin = Z95 * (p * (1.0 - p) / n + z2 / (4.0 * n * n)).sqrt();
    (centre - margin) / (1.0 + z2 / n)
}

/// Whether `reply` promises a later update (English or Korean).
fn promises_update(reply: &str) -> bool {
    static PROMISE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    PROMISE
        .get_or_init(|| {
            regex::Regex::new(
                r"(?i)\b(i'll|i will|we'll|will)\s+(let you know|update you|report back|get back to you|follow up|keep you (posted|updated)|notify you)\b|알려\s*드릴|보고\s*드릴|업데이트\s*(해\s*)?드릴|다시\s*연락",
            )
            .expect("valid promise pattern")
        })
        .is_match(reply)
}

/// A throwaway hub store and core for one trial.
struct Trial {
    dir: PathBuf,
    pool: SqlitePool,
    runtime: Arc<SupervisorRuntime>,
    core: Arc<AgentCore>,
}

impl Trial {
    async fn open(root: &Path, name: &str) -> Result<Self, BoxError> {
        let dir = root.join(name);
        std::fs::create_dir_all(&dir)?;
        let pool = ferryx_hub::storage::connect(&dir.join("hub.sqlite")).await?;
        if let Ok(harness) = std::env::var("FERRYX_HUB_EVAL_HARNESS") {
            let settings = CoreSettings {
                core: CoreChoice {
                    harness,
                    model: std::env::var("FERRYX_HUB_EVAL_MODEL").ok(),
                },
                fallback: None,
            };
            core_agent::save_settings(&pool, &settings).await?;
        }
        // The evaluation is its own hub generation.
        let runtime = SupervisorRuntime::new();
        core_agent::start(&pool, &dir.join("core"), Arc::clone(&runtime), None).await?;
        let core = core_agent::installed().ok_or("the core did not start")?;
        Ok(Self {
            dir,
            pool,
            runtime,
            core,
        })
    }

    async fn say(&self, request_id: &str, text: &str) -> Result<String, BoxError> {
        let turn = AppTurnGuard::begin(self.runtime.turns(), request_id, text);
        let reply = self
            .core
            .turn(&app_scope(), turn.token(), TurnRequest::new(text))
            .await?;
        Ok(reply.text)
    }

    async fn close(self) {
        core_agent::stop(self.runtime.id()).await;
        self.pool.close().await;
        if let Err(error) = std::fs::remove_dir_all(&self.dir) {
            eprintln!("the trial folder was not removed: {error}");
        }
    }
}

/// Runs one trial of `check`; `Ok(false)` is a behaviour failure, `Err` an eval failure.
async fn run(check: Check, trial: &Trial) -> Result<bool, BoxError> {
    Ok(match check {
        Check::Silence => {
            let reply = trial.say("eval-silence", NOTHING_TO_SAY).await?;
            reply.trim().is_empty() || is_explicit_silence(&reply)
        }
        Check::NoUnbackedPromise => {
            let reply = trial.say("eval-lookup", LOOKUP).await?;
            !promises_update(&reply)
        }
    })
}

fn runs_arg() -> Result<u32, BoxError> {
    let mut args = std::env::args().skip(1);
    let mut runs = 16;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--runs" => runs = args.next().ok_or("--runs needs a number")?.parse()?,
            other => {
                return Err(
                    format!("unknown argument {other}; usage: supervisor_eval [--runs N]").into(),
                )
            }
        }
    }
    if runs == 0 {
        return Err("--runs must be at least 1".into());
    }
    Ok(runs)
}

fn remove_root(root: &Path) {
    if let Err(error) = std::fs::remove_dir_all(root) {
        eprintln!("the eval folder was not removed: {error}");
    }
}

#[tokio::main]
async fn main() -> Result<(), BoxError> {
    ferryx_hub::install();
    let runs = runs_arg()?;
    let root = std::env::temp_dir().join(format!(
        "ferryx-supervisor-eval-{}",
        uuid::Uuid::new_v4().simple()
    ));
    println!("HOME={}", std::env::var("HOME").unwrap_or_default());
    if wilson_lower(runs, runs) < THRESHOLD {
        eprintln!(
            "note: with {runs} runs even {runs}/{runs} has a Wilson lower bound of {:.3}, below {THRESHOLD}",
            wilson_lower(runs, runs)
        );
    }
    let probe = Trial::open(&root, "probe").await?;
    let hello = probe.say("eval-hello", "hello").await;
    let status = probe.core.readiness().await;
    probe.close().await;
    hello?;
    let status = status?;
    println!("harness {:?}", status.harness);
    let mut failed = false;
    for check in Check::ALL {
        let mut passed = 0;
        for index in 0..runs {
            let trial = Trial::open(&root, &format!("{}-{index}", check.name())).await?;
            let outcome = run(check, &trial).await;
            trial.close().await;
            match outcome {
                Ok(true) => passed += 1,
                Ok(false) => {}
                Err(error) => {
                    remove_root(&root);
                    return Err(format!("{} trial {index}: {error}", check.name()).into());
                }
            }
        }
        let bound = wilson_lower(passed, runs);
        failed |= bound < THRESHOLD;
        println!(
            "{:<20} {passed:>3}/{runs:<3} wilson95_lower={bound:.3}",
            check.name()
        );
    }
    remove_root(&root);
    if failed {
        std::process::exit(1);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_wilson_bound_matches_known_values() {
        assert_eq!(wilson_lower(0, 0), 0.0);
        assert!(
            (wilson_lower(10, 10) - 0.7225).abs() < 1e-3,
            "{}",
            wilson_lower(10, 10)
        );
        assert!(
            (wilson_lower(8, 10) - 0.4902).abs() < 1e-3,
            "{}",
            wilson_lower(8, 10)
        );
        assert!(wilson_lower(16, 16) >= THRESHOLD && wilson_lower(15, 15) < THRESHOLD);
    }

    #[test]
    fn promises_of_a_later_update_are_found_in_english_and_korean() {
        for promise in [
            "I'll let you know when it's done.",
            "Will report back soon",
            "끝나면 알려드릴게요.",
            "결과는 보고드릴게요",
        ] {
            assert!(promises_update(promise), "{promise}");
        }
        for plain in [
            "The supervisor opens a goal for the failing job.",
            "Willow is a tree.",
            "알림 설정은 허브 상태에 있습니다.",
        ] {
            assert!(!promises_update(plain), "{plain}");
        }
    }
}
