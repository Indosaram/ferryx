//! In-process model availability breaker.
//!
//! A provider error that says a model's account pool is exhausted (a retry delay above the
//! client maximum, `daily-exhausted`, or `no available accounts`) marks that model unavailable
//! until `now + min(N, 6 h)`, or 30 minutes when the error names no delay. Background roles
//! skip an unavailable model at once with a typed [`MODEL_UNAVAILABLE`] error instead of a
//! network call; an owner turn's fallback chain skips it.
//!
//! The marks live only in this process: a restart forgets them, and the next failing call marks
//! the model again. Each window is logged once, when it opens.
//!
//! Under `cfg(test)` the registry is off unless a test scopes one with [`TEST_REGISTRY`], so
//! tests that run fixtures failing on purpose never leak a mark into an unrelated test.

use regex::Regex;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

/// Stable code of the error a call gets when its model is marked unavailable.
pub const MODEL_UNAVAILABLE: &str = "MODEL_UNAVAILABLE";
/// The longest a model stays marked, whatever retry delay the provider asked for.
pub const MAX_WINDOW: Duration = Duration::from_secs(6 * 3600);
/// The window of an exhaustion error that names no retry delay.
pub const DEFAULT_WINDOW: Duration = Duration::from_secs(30 * 60);
/// A requested retry delay at or below this, when the error names no client maximum, is an
/// ordinary rate limit the provider client waits out, not an exhausted pool.
const DEFAULT_CLIENT_MAX_DELAY_SECS: u64 = 60;

/// Unix milliseconds now; injectable so tests can advance time.
pub type Clock = Arc<dyn Fn() -> i64 + Send + Sync>;

fn system_clock() -> Clock {
    Arc::new(|| chrono::Utc::now().timestamp_millis())
}

/// What a failed call's error says about its model's pool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Exhaustion {
    /// How long the model stays marked (already capped at [`MAX_WINDOW`]).
    pub window: Duration,
    /// Short reason for the log and the typed error.
    pub reason: String,
    /// The model the error names (`model 'gpt-6-luna'`), when it names one.
    pub model: Option<String>,
}

fn retry_delay_pattern() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| {
        Regex::new(r"(?i)requested\s+(\d+)\s*s\s+retry delay(?:\s*\(max:\s*(\d+)\s*s\))?")
            .expect("retry delay pattern compiles")
    })
}

fn model_name_pattern() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| {
        Regex::new(r#"(?i)\bmodel\s+['"`]([^'"`\s]+)['"`]"#).expect("model name pattern compiles")
    })
}

fn model_not_found_pattern() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| {
        Regex::new(r#"(?i)\bmodel\s+['"`]?[^\s'"`]+['"`]?\s+not\s+found\b"#)
            .expect("model not found pattern compiles")
    })
}

/// Reads an error for an exhausted or invalid model pool. `None` when it is any other failure,
/// including a retry delay the provider client itself waits out.
pub fn parse_exhaustion(error: &str) -> Option<Exhaustion> {
    let lower = error.to_ascii_lowercase();
    let delay = retry_delay_pattern().captures(error).and_then(|captures| {
        let requested: u64 = captures.get(1)?.as_str().parse().ok()?;
        let max = captures
            .get(2)
            .and_then(|max| max.as_str().parse::<u64>().ok())
            .unwrap_or(DEFAULT_CLIENT_MAX_DELAY_SECS);
        Some((requested, max))
    });
    let over_max = delay.filter(|(requested, max)| requested > max);
    let daily = lower.contains("daily-exhausted") || lower.contains("daily exhausted");
    let no_accounts = lower.contains("no available accounts");
    let not_found =
        lower.contains("invalid model selection") || model_not_found_pattern().is_match(error);
    let reason = if let Some((requested, max)) = over_max {
        format!("provider requested {requested}s retry delay (max {max}s)")
    } else if daily {
        "every account is daily-exhausted".to_owned()
    } else if no_accounts {
        "no available accounts for this model".to_owned()
    } else if not_found {
        "model not found or invalid model selection".to_owned()
    } else {
        return None;
    };
    let window = if let Some((requested, _)) = over_max {
        Duration::from_secs(requested).min(MAX_WINDOW)
    } else if not_found {
        MAX_WINDOW
    } else {
        DEFAULT_WINDOW
    };
    let model = model_name_pattern()
        .captures(error)
        .and_then(|captures| captures.get(1))
        .map(|name| name.as_str().to_owned());
    Some(Exhaustion {
        window,
        reason,
        model,
    })
}

/// A model that is marked unavailable, as the typed error reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unavailable {
    pub model: String,
    pub until_ms: i64,
    pub reason: String,
}

impl Unavailable {
    /// `MODEL_UNAVAILABLE: model '<id>' is unavailable until <time> (<reason>)`.
    pub fn message(&self) -> String {
        let until = chrono::DateTime::from_timestamp_millis(self.until_ms)
            .map(|time| time.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
            .unwrap_or_else(|| self.until_ms.to_string());
        format!(
            "{MODEL_UNAVAILABLE}: model '{}' is unavailable until {until} ({}); no request was sent",
            self.model, self.reason
        )
    }
}

impl std::fmt::Display for Unavailable {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message())
    }
}

#[derive(Debug, Clone)]
struct Mark {
    until_ms: i64,
    reason: String,
}

/// The availability marks, keyed by normalized model id.
pub struct Registry {
    clock: Clock,
    marks: Mutex<HashMap<String, Mark>>,
}

impl std::fmt::Debug for Registry {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("Registry").finish_non_exhaustive()
    }
}

/// Normalized key of a model id: trimmed and lowercased.
fn key(model: &str) -> String {
    model.trim().to_ascii_lowercase()
}

/// The bare model name of `provider/model` (the part after the last `/`).
fn bare(model: &str) -> &str {
    model.rsplit('/').next().unwrap_or(model)
}

impl Registry {
    pub fn new(clock: Clock) -> Self {
        Self {
            clock,
            marks: Mutex::new(HashMap::new()),
        }
    }

    fn now(&self) -> i64 {
        (self.clock)()
    }

    fn marks(&self) -> std::sync::MutexGuard<'_, HashMap<String, Mark>> {
        self.marks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Marks `model` unavailable for `window`. Returns `true` when this opened a new window
    /// (and logged it); a mark inside an open window only extends it, silently.
    pub fn mark(&self, model: &str, window: Duration, reason: &str) -> bool {
        let model_key = key(model);
        if model_key.is_empty() {
            return false;
        }
        let now = self.now();
        let window_ms = i64::try_from(window.min(MAX_WINDOW).as_millis()).unwrap_or(i64::MAX);
        let until_ms = now.saturating_add(window_ms);
        let mut marks = self.marks();
        let opened = match marks.get_mut(&model_key) {
            Some(mark) if mark.until_ms > now => {
                if until_ms > mark.until_ms {
                    mark.until_ms = until_ms;
                    mark.reason = reason.to_owned();
                }
                false
            }
            _ => {
                marks.insert(
                    model_key,
                    Mark {
                        until_ms,
                        reason: reason.to_owned(),
                    },
                );
                true
            }
        };
        drop(marks);
        if opened {
            tracing::warn!(
                model = %model.trim(),
                window_secs = window.min(MAX_WINDOW).as_secs(),
                %reason,
                "model marked unavailable; background calls skip it and fallback chains pass over it until the window ends"
            );
        }
        opened
    }

    /// Reads a failed call's error. When it reports an exhausted pool, the model the call ran
    /// on (`requested`), else the model the error names, is marked. Returns the mark.
    pub fn record_failure(&self, requested: Option<&str>, error: &str) -> Option<Unavailable> {
        let exhaustion = parse_exhaustion(error)?;
        let model = requested
            .map(str::trim)
            .filter(|model| !model.is_empty())
            .map(str::to_owned)
            .or(exhaustion.model)?;
        self.mark(&model, exhaustion.window, &exhaustion.reason);
        self.unavailable(&model)
    }

    /// The open mark of `model`, if any. A mark made from an error that named only the bare
    /// model (`gpt-6-luna`) covers that model under any provider prefix.
    pub fn unavailable(&self, model: &str) -> Option<Unavailable> {
        let model_key = key(model);
        if model_key.is_empty() {
            return None;
        }
        let now = self.now();
        let mut marks = self.marks();
        marks.retain(|_, mark| mark.until_ms > now);
        marks
            .get(&model_key)
            .or_else(|| marks.get(bare(&model_key)))
            .map(|mark| Unavailable {
                model: model.trim().to_owned(),
                until_ms: mark.until_ms,
                reason: mark.reason.clone(),
            })
    }

    pub fn is_available(&self, model: &str) -> bool {
        self.unavailable(model).is_none()
    }
}

#[cfg_attr(test, allow(dead_code))]
fn global() -> &'static Arc<Registry> {
    static GLOBAL: OnceLock<Arc<Registry>> = OnceLock::new();
    GLOBAL.get_or_init(|| Arc::new(Registry::new(system_clock())))
}

#[cfg(test)]
tokio::task_local! {
    /// The registry a test scopes. Without one the registry is off under `cfg(test)`.
    pub static TEST_REGISTRY: Arc<Registry>;
}

/// The registry this call uses: the process registry, or under `cfg(test)` only the one a test
/// scoped. Take it before spawning a task, which does not inherit a test scope.
pub fn handle() -> Option<Arc<Registry>> {
    #[cfg(test)]
    {
        TEST_REGISTRY.try_with(Arc::clone).ok()
    }
    #[cfg(not(test))]
    {
        Some(Arc::clone(global()))
    }
}

/// The open mark of `model` in the current registry.
pub fn unavailable(model: &str) -> Option<Unavailable> {
    handle()?.unavailable(model)
}

/// True unless `model` is marked unavailable in the current registry.
pub fn is_available(model: &str) -> bool {
    unavailable(model).is_none()
}

/// Records a failed call on `requested` in the current registry; see [`Registry::record_failure`].
pub fn record_failure(requested: Option<&str>, error: &str) -> Option<Unavailable> {
    handle()?.record_failure(requested, error)
}

#[cfg(test)]
pub(crate) mod testing {
    use super::*;
    use std::sync::atomic::{AtomicI64, Ordering};

    /// A registry on a hand-driven clock.
    pub(crate) struct ManualClock(pub Arc<AtomicI64>);

    impl ManualClock {
        pub(crate) fn registry(start_ms: i64) -> (Arc<Registry>, Self) {
            let now = Arc::new(AtomicI64::new(start_ms));
            let read = Arc::clone(&now);
            let registry = Arc::new(Registry::new(Arc::new(move || read.load(Ordering::SeqCst))));
            (registry, Self(now))
        }

        pub(crate) fn advance(&self, by: Duration) {
            self.0
                .fetch_add(i64::try_from(by.as_millis()).unwrap(), Ordering::SeqCst);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::testing::ManualClock;
    use super::*;

    const LIVE_RETRY_DELAY: &str = "mhc fallback eligible: Server requested 82121s retry delay (max: 60s). every account that can serve model 'gpt-6-luna' is temporarily rate-limited";
    const LIVE_DAILY: &str = "all pool accounts are daily-exhausted for model 'gpt-6-luna'";
    const LIVE_503: &str =
        r#"MHC_PROVIDER: 503: {"message":"no available accounts for this model","type":"error"}"#;

    #[test]
    fn a_retry_delay_above_the_client_max_is_capped_at_six_hours() {
        let parsed = parse_exhaustion(LIVE_RETRY_DELAY).unwrap();
        assert_eq!(parsed.window, MAX_WINDOW);
        assert_eq!(parsed.model.as_deref(), Some("gpt-6-luna"));
        assert!(parsed.reason.contains("82121s"), "{}", parsed.reason);

        let short = parse_exhaustion("Server requested 165s retry delay (max: 60s).").unwrap();
        assert_eq!(short.window, Duration::from_secs(165));
        assert_eq!(short.model, None);
    }

    #[test]
    fn a_retry_delay_the_client_waits_out_is_not_exhaustion() {
        assert_eq!(
            parse_exhaustion("Server requested 30s retry delay (max: 60s)."),
            None
        );
        assert_eq!(parse_exhaustion("Server requested 45s retry delay"), None);
        assert!(parse_exhaustion("Server requested 90s retry delay").is_some());
    }

    #[test]
    fn daily_exhaustion_and_no_accounts_mark_for_thirty_minutes() {
        let daily = parse_exhaustion(LIVE_DAILY).unwrap();
        assert_eq!(daily.window, DEFAULT_WINDOW);
        assert_eq!(daily.model.as_deref(), Some("gpt-6-luna"));
        let none = parse_exhaustion(LIVE_503).unwrap();
        assert_eq!(none.window, DEFAULT_WINDOW);
        assert_eq!(none.model, None);
    }

    #[test]
    fn other_failures_are_not_exhaustion() {
        for error in [
            "HTTP 503 overloaded",
            "429 too many requests",
            "mhc turn failed: boom",
            "",
        ] {
            assert_eq!(parse_exhaustion(error), None, "{error}");
        }
    }

    #[test]
    fn a_marked_model_is_skipped_until_its_window_ends() {
        let (registry, clock) = ManualClock::registry(1_000_000);
        assert!(registry.is_available("mahoquot/gpt-6-luna"));
        let mark = registry
            .record_failure(Some("mahoquot/gpt-6-luna"), LIVE_503)
            .unwrap();
        assert_eq!(mark.until_ms, 1_000_000 + 30 * 60 * 1000);
        assert!(mark
            .message()
            .starts_with("MODEL_UNAVAILABLE: model 'mahoquot/gpt-6-luna'"));
        assert!(!registry.is_available("mahoquot/gpt-6-luna"));
        assert!(!registry.is_available(" MAHOQUOT/gpt-6-luna "));
        assert!(registry.is_available("mahoquot/claude-opus-5-5"));
        clock.advance(Duration::from_secs(30 * 60 - 1));
        assert!(!registry.is_available("mahoquot/gpt-6-luna"));
        clock.advance(Duration::from_secs(1));
        assert!(registry.is_available("mahoquot/gpt-6-luna"));
    }

    #[test]
    fn a_window_is_opened_once_and_extended_silently() {
        let (registry, clock) = ManualClock::registry(0);
        assert!(registry.mark("p/m", Duration::from_secs(60), "a"));
        clock.advance(Duration::from_secs(10));
        assert!(!registry.mark("p/m", Duration::from_secs(600), "b"));
        assert_eq!(registry.unavailable("p/m").unwrap().until_ms, 610_000);
        // A shorter mark never shortens an open window.
        assert!(!registry.mark("p/m", Duration::from_secs(1), "c"));
        assert_eq!(registry.unavailable("p/m").unwrap().until_ms, 610_000);
        clock.advance(Duration::from_secs(600));
        assert!(registry.is_available("p/m"));
        assert!(registry.mark("p/m", Duration::from_secs(60), "d"));
    }

    #[test]
    fn a_bare_model_named_by_the_error_covers_every_provider_prefix() {
        let (registry, _clock) = ManualClock::registry(0);
        registry.record_failure(None, LIVE_DAILY).unwrap();
        assert!(!registry.is_available("gpt-6-luna"));
        assert!(!registry.is_available("mahoquot/gpt-6-luna"));
        assert!(registry.is_available("mahoquot/gpt-6-astra"));
        // No requested model and none named: nothing to mark.
        assert_eq!(registry.record_failure(None, LIVE_503), None);
    }

    #[test]
    fn model_not_found_and_invalid_selection_mark_for_max_window() {
        let err = "Error: Model \"kimi/k2.5-free\" not found. Use --list-models to see available models.\nInvalid model selection";
        let parsed = parse_exhaustion(err).unwrap();
        assert_eq!(parsed.window, MAX_WINDOW);
        assert_eq!(parsed.model.as_deref(), Some("kimi/k2.5-free"));

        let bare_invalid = parse_exhaustion("Invalid model selection").unwrap();
        assert_eq!(bare_invalid.window, MAX_WINDOW);
        assert_eq!(bare_invalid.model, None);

        // Regular file-not-found mentioning "model" in a path must not trip model_health.
        assert_eq!(
            parse_exhaustion("cat: /tmp/model.txt: No such file or directory"),
            None
        );

        let (registry, _clock) = ManualClock::registry(0);
        registry.record_failure(None, err).unwrap();
        assert!(!registry.is_available("kimi/k2.5-free"));
        assert!(registry.is_available("mahoquot/gemini-4-neon-xhigh"));
    }

    #[tokio::test]
    async fn without_a_scoped_registry_tests_never_mark() {
        assert_eq!(record_failure(Some("p/m"), LIVE_503), None);
        assert!(is_available("p/m"));
        let (registry, _clock) = ManualClock::registry(0);
        TEST_REGISTRY
            .scope(registry, async {
                assert!(record_failure(Some("p/m"), LIVE_503).is_some());
                assert!(!is_available("p/m"));
            })
            .await;
        assert!(is_available("p/m"));
    }
}
