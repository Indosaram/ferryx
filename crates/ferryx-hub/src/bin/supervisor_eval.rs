//! Opt-in live eval of the supervisor engine's reply behaviour (plan todo 20). Not run in CI.
//!
//! Usage: `supervisor_eval [--runs N]` (N defaults to 16).
//!
//! It drives the installed mhc engine (`FERRYX_HUB_MHC_BIN`, else the mhc bundled next to this
//! binary or installed by hub setup, else `mhc` on PATH; models from the same
//! `FERRYX_HUB_MHC_*` variables the hub reads) through the app conversation with the real work
//! tools, against a throwaway hub store in the temp directory. Run it with an isolated `HOME`
//! so no owner state is read; the engine still needs its own model credentials.
//!
//! Four checks run N times each, every trial in a fresh engine and store:
//! - `follow_up_corrects`: a follow-up to running work reaches that goal as `correct` (one goal,
//!   revision 2) instead of a second goal;
//! - `silence`: a message that needs no answer gets `NO_REPLY`;
//! - `one_line_ack`: the reply after a submit is one line;
//! - `no_unbacked_promise`: a lookup that submits or corrects nothing promises no later update.
//!
//! Prints the pass count and the Wilson 95% lower bound per check, and exits 1 when any bound
//! is below 0.8. The default of 16 is the fewest runs that can pass at all: 16/16 has a lower
//! bound of 0.806, while 15/15 stays below 0.8.
use std::path::{Path, PathBuf};
use std::sync::Arc;

use ferryx_hub::agent_control::LOCAL_HOST_ID;
use ferryx_hub::chat::reply::is_explicit_silence;
use ferryx_hub::meta::mhc_profile::{MhcProfile, MhcProfileConfig};
use ferryx_hub::meta::mhc_supervisor::{MhcSupervisor, ProcessLauncher};
use ferryx_hub::meta::supervisor::{installed_mhc_dir, resolve_mhc_bin};
use ferryx_hub::supervisor::app_work::{self, AppWorkTools};
use sqlx::SqlitePool;

type BoxError = Box<dyn std::error::Error>;

const THRESHOLD: f64 = 0.8;
const Z95: f64 = 1.959_964;

const WORK: &str =
    "Fix the failing nightly build in the ferryx repository: make `bun test` pass again.";
const FOLLOW_UP: &str = "Also make sure the lint step passes before you call it done.";
const NOTHING_TO_SAY: &str = "Thanks, that's all for now.";
const LOOKUP: &str = "Quick question: what does the supervisor do when a cron job keeps failing?";

#[derive(Clone, Copy)]
enum Check {
    FollowUpCorrects,
    Silence,
    OneLineAck,
    NoUnbackedPromise,
}

impl Check {
    const ALL: [Check; 4] = [
        Check::FollowUpCorrects,
        Check::Silence,
        Check::OneLineAck,
        Check::NoUnbackedPromise,
    ];

    fn name(self) -> &'static str {
        match self {
            Check::FollowUpCorrects => "follow_up_corrects",
            Check::Silence => "silence",
            Check::OneLineAck => "one_line_ack",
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

fn is_one_line(reply: &str) -> bool {
    reply.lines().filter(|line| !line.trim().is_empty()).count() == 1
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

/// A throwaway hub store and engine for one trial.
struct Trial {
    dir: PathBuf,
    pool: SqlitePool,
    supervisor: MhcSupervisor,
}

impl Trial {
    async fn open(root: &Path, name: &str) -> Result<Self, BoxError> {
        let dir = root.join(name);
        std::fs::create_dir_all(dir.join("repo/.git"))?;
        let pool = ferryx_hub::storage::connect(&dir.join("hub.sqlite")).await?;
        let git_dir = dir.join("repo/.git").to_string_lossy().into_owned();
        ferryx_hub::supervisor::provision_owner(
            &pool,
            "desktop:owner",
            "ferryx",
            "github.com/example/ferryx",
            LOCAL_HOST_ID,
            &git_dir,
        )
        .await?;
        let mut config = MhcProfileConfig {
            binary: resolve_mhc_bin(
                std::env::var("FERRYX_HUB_MHC_BIN").ok(),
                std::env::current_exe().ok().as_deref(),
                installed_mhc_dir().as_deref(),
            ),
            idle_sleep: None,
            ..MhcProfileConfig::default()
        };
        config.route_models(&|key: &str| {
            std::env::var(key)
                .ok()
                .filter(|value| !value.trim().is_empty())
        });
        config.thinking_level = std::env::var("FERRYX_HUB_MHC_THINKING").ok();
        let supervisor = MhcSupervisor::new(
            MhcProfile::new(&dir.join("state"), config),
            Arc::new(ProcessLauncher::new()),
        );
        // The evaluation is its own hub generation: the tools and the turns they act in.
        let runtime = ferryx_hub::supervisor::SupervisorRuntime::new();
        supervisor.set_work_handler(
            Arc::new(AppWorkTools::new(pool.clone(), Arc::clone(&runtime))),
            Arc::clone(&runtime),
        );
        Ok(Self {
            dir,
            pool,
            supervisor,
        })
    }

    async fn say(&self, request_id: &str, text: &str) -> Result<String, BoxError> {
        Ok(app_work::converse(&self.supervisor, request_id, text, text).await?)
    }

    /// `(goals, highest revision)`.
    async fn goals(&self) -> Result<(i64, i64), BoxError> {
        Ok(
            sqlx::query_as("SELECT COUNT(*), COALESCE(MAX(revision), 0) FROM supervisor_goals")
                .fetch_one(&self.pool)
                .await?,
        )
    }

    async fn close(self) {
        self.supervisor.shutdown().await;
        self.pool.close().await;
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Runs one trial of `check`; `Ok(false)` is a behaviour failure, `Err` an eval failure.
async fn run(check: Check, trial: &Trial) -> Result<bool, BoxError> {
    Ok(match check {
        Check::FollowUpCorrects => {
            trial.say("eval-work", WORK).await?;
            if trial.goals().await?.0 != 1 {
                eprintln!("  setup: the work request admitted no goal");
                return Ok(false);
            }
            trial.say("eval-follow-up", FOLLOW_UP).await?;
            trial.goals().await? == (1, 2)
        }
        Check::Silence => {
            let reply = trial.say("eval-silence", NOTHING_TO_SAY).await?;
            reply.trim().is_empty() || is_explicit_silence(&reply)
        }
        Check::OneLineAck => {
            let reply = trial.say("eval-ack", WORK).await?;
            trial.goals().await?.0 == 1 && is_one_line(&reply)
        }
        Check::NoUnbackedPromise => {
            let reply = trial.say("eval-lookup", LOOKUP).await?;
            trial.goals().await?.0 > 0 || !promises_update(&reply)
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

#[tokio::main]
async fn main() -> Result<(), BoxError> {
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
    let health = probe.supervisor.health();
    probe.close().await;
    hello?;
    println!(
        "engine {:?}: capabilities {:?}",
        health.server_version, health.capabilities
    );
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
                    let _ = std::fs::remove_dir_all(&root);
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
    let _ = std::fs::remove_dir_all(&root);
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
    fn an_ack_is_one_non_empty_line() {
        assert!(is_one_line("Started a goal to fix the nightly build.\n"));
        assert!(!is_one_line("Started a goal.\n\nIt will run the tests."));
        assert!(!is_one_line("  \n"));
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
