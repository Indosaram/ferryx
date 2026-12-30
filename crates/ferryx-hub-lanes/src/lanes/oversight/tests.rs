//! The oversight pass's readings of a pane and its waits.
use std::sync::Arc;

use super::*;

const T0: i64 = 1_800_000_000_000;

#[test]
fn overdue_oversight_deadline_clamps_to_retry_floor_instead_of_minute_poll() {
    use std::time::Duration;
    assert_eq!(
        super::tick::next_oversight_wait(Some(T0 - 5_000), T0),
        Duration::from_millis(50),
        "overdue deadline (at < now_ms) must retry in 50ms rather than sleeping 60s"
    );
    assert_eq!(
        super::tick::next_oversight_wait(Some(T0), T0),
        Duration::from_millis(50)
    );
    assert_eq!(
        super::tick::next_oversight_wait(Some(T0 + 12_000), T0),
        Duration::from_secs(12)
    );
    assert_eq!(
        super::tick::next_oversight_wait(None, T0),
        Duration::from_secs(60)
    );
}

/// Only a paired host pane's typed provider state is acted on; its screen never is, and a pane
/// running no coding agent is not a paired lane backend.
#[test]
fn a_paired_host_pane_is_typed_only_from_provider_events() {
    let typed = serde_json::json!({"agent": "claude", "state": "idle", "stateSource": "provider", "eventSequence": 4});
    let reading = super::tick::reading_of(&typed, "far", "pane-9");
    assert_eq!(
        (reading.backend, reading.source),
        (Backend::PairedHost, StateSource::TypedEvent)
    );
    let screen = serde_json::json!({"agent": "claude", "state": "idle", "stateSource": "screen"});
    assert_eq!(
        super::tick::reading_of(&screen, "far", "pane-9").source,
        StateSource::Screen
    );
    let shell = serde_json::json!({"agent": "bash", "state": "idle", "stateSource": "provider", "eventSequence": 1});
    assert_eq!(
        super::tick::reading_of(&shell, "far", "pane-9").backend,
        Backend::Unknown
    );
}

/// A pane's own usage limit or outage is read from its fleet entry. It holds the pane whatever
/// state is listed, until the reset or for a bounded time when none is named.
#[test]
fn a_pane_reading_carries_its_provider_fault() {
    let read = |state: &str, health: serde_json::Value| {
        let pane = serde_json::json!({
            "agent": "codex", "state": state, "stateSource": "provider", "eventSequence": 4,
            "health": health, "faultAtMs": T0,
        });
        super::tick::reading_of(&pane, "local", "pane-9")
    };
    let limit = serde_json::json!({"type": "quota", "resetAtMs": T0});
    let unnamed = serde_json::json!({"type": "quota", "resetAtMs": null});
    let outage = serde_json::json!({"type": "upstreamError", "status": 529});
    let healthy = serde_json::json!({"type": "healthy"});
    let bound = T0 + 360 * MINUTE_MS;
    for state in ["idle", "working"] {
        assert!(read(state, limit.clone()).waits_for_provider(T0 - 1));
        assert!(!read(state, limit.clone()).waits_for_provider(T0));
        for fault in [&unnamed, &outage] {
            assert!(read(state, fault.clone()).waits_for_provider(bound - 1));
            assert!(!read(state, fault.clone()).waits_for_provider(bound));
        }
        assert!(!read(state, healthy.clone()).waits_for_provider(T0));
    }
}

/// The stuck rule's fingerprint of a paired-host worktree is read with a single git invocation on
/// that host; an unreachable host gives none, which is never stuck.
#[tokio::test]
async fn a_paired_host_worktree_fingerprint_is_read_on_its_host() {
    use crate::paired_lane::{fake::FakeHost, scoped};
    let host = Arc::new(FakeHost::default());
    let cmd = "git status --porcelain=v2 --branch -z --untracked-files=normal";
    host.answer(cmd, 0, "# branch.oid abc\0# branch.head main\0");
    let first = scoped(
        host.clone(),
        super::tick::remote_fingerprint("far", "/srv/tree"),
    )
    .await;
    assert!(first.is_some());
    host.answer(
        cmd,
        0,
        "# branch.oid abc\0# branch.head main\01 .M N... 100644 100644 100644 0 0 a.rs\0",
    );
    let changed = scoped(
        host.clone(),
        super::tick::remote_fingerprint("far", "/srv/tree"),
    )
    .await;
    assert!(changed.is_some() && changed != first);
    host.answer(cmd, 0, "# branch.oid def\0# branch.head main\0");
    let moved_head = scoped(
        host.clone(),
        super::tick::remote_fingerprint("far", "/srv/tree"),
    )
    .await;
    assert!(moved_head.is_some() && moved_head != first && moved_head != changed);
    host.set_offline("far", Some("relay down"));
    assert_eq!(
        scoped(host, super::tick::remote_fingerprint("far", "/srv/tree")).await,
        None
    );
}

#[tokio::test]
async fn probe_fingerprints_caps_concurrency_at_eight_and_handles_failures() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    struct CountingEffects {
        in_flight: AtomicUsize,
        max_in_flight: AtomicUsize,
    }

    #[async_trait::async_trait]
    impl OversightEffects for CountingEffects {
        async fn remind(&self, _lane: &LaneRef, _text: &str) -> bool {
            false
        }
        async fn interrupt(&self, _lane: &LaneRef) {}
        async fn fingerprint(&self, lane: &LaneRef) -> Option<String> {
            let cur = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_in_flight.fetch_max(cur, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(15)).await;
            self.in_flight.fetch_sub(1, Ordering::SeqCst);
            if lane.key.ends_with("-none") {
                None
            } else {
                Some(format!("fp:{}", lane.key))
            }
        }
    }

    let effects_impl = Arc::new(CountingEffects {
        in_flight: AtomicUsize::new(0),
        max_in_flight: AtomicUsize::new(0),
    });
    let effects: Arc<dyn OversightEffects> = effects_impl.clone();
    let lanes: Vec<(usize, LaneRef)> = (0..20)
        .map(|i| {
            let key = if i % 5 == 0 {
                format!("lane-{i}-none")
            } else {
                format!("lane-{i}")
            };
            (
                i,
                LaneRef {
                    key,
                    lead: "lead".into(),
                    pane: None,
                    host: None,
                    cwd: "/tmp".into(),
                },
            )
        })
        .collect();

    let results = super::tick::probe_fingerprints(&effects, lanes).await;
    assert_eq!(results.len(), 20);
    let peak = effects_impl.max_in_flight.load(Ordering::SeqCst);
    assert!(
        peak > 1 && peak <= super::tick::FINGERPRINT_CONCURRENCY,
        "expected bounded concurrency in 2..={}, got {peak}",
        super::tick::FINGERPRINT_CONCURRENCY
    );
    assert_eq!(results.get(&0), Some(&None));
    assert_eq!(results.get(&1), Some(&Some("fp:lane-1".to_owned())));
}

#[test]
fn worktree_fingerprint_returns_none_for_non_git_directory() {
    let dir = std::env::temp_dir().join(format!("ferryx-non-git-fp-test-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let fp = super::tick::worktree_fingerprint(&dir);
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(fp, None);
}

#[tokio::test]
#[ignore = "10WH benchmark"]
async fn bench_10wh_oversight_fingerprint_bounded_concurrency() {
    use std::time::Duration;

    struct SlowEffects;

    #[async_trait::async_trait]
    impl OversightEffects for SlowEffects {
        async fn remind(&self, _lane: &LaneRef, _text: &str) -> bool {
            false
        }
        async fn interrupt(&self, _lane: &LaneRef) {}
        async fn fingerprint(&self, lane: &LaneRef) -> Option<String> {
            tokio::time::sleep(Duration::from_millis(20)).await;
            Some(format!("fp:{}", lane.key))
        }
    }

    let effects: Arc<dyn OversightEffects> = Arc::new(SlowEffects);
    let count = 16usize;
    let lanes: Vec<(usize, LaneRef)> = (0..count)
        .map(|i| {
            (
                i,
                LaneRef {
                    key: format!("lane-{i}"),
                    lead: "lead".into(),
                    pane: None,
                    host: None,
                    cwd: "/tmp".into(),
                },
            )
        })
        .collect();

    let t0 = std::time::Instant::now();
    for (_, lane) in &lanes {
        let _ = effects.fingerprint(lane).await;
    }
    let serial_ms = t0.elapsed().as_secs_f64() * 1000.0;

    let t1 = std::time::Instant::now();
    let results = super::tick::probe_fingerprints(&effects, lanes).await;
    let parallel_ms = t1.elapsed().as_secs_f64() * 1000.0;

    assert_eq!(results.len(), count);
    println!(
        "10WH_BENCH oversight_fingerprint_probes lanes={count} serial_ms={serial_ms:.2} parallel_ms={parallel_ms:.2} speedup={:.1}x",
        serial_ms / parallel_ms.max(0.001)
    );
}
