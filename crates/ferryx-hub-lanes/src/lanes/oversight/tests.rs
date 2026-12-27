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

/// The stuck rule's fingerprint of a paired-host worktree is read with git on that host; an
/// unreachable host gives none, which is never stuck.
#[tokio::test]
async fn a_paired_host_worktree_fingerprint_is_read_on_its_host() {
    use crate::paired_lane::{fake::FakeHost, scoped};
    let host = Arc::new(FakeHost::default());
    host.answer("git rev-parse HEAD", 0, "abc\n");
    host.answer("git status --porcelain=v1 -z --untracked-files=all", 0, "");
    let first = scoped(
        host.clone(),
        super::tick::remote_fingerprint("far", "/srv/tree"),
    )
    .await;
    assert!(first.is_some());
    host.answer(
        "git status --porcelain=v1 -z --untracked-files=all",
        0,
        " M a.rs\0",
    );
    let changed = scoped(
        host.clone(),
        super::tick::remote_fingerprint("far", "/srv/tree"),
    )
    .await;
    assert!(changed.is_some() && changed != first);
    host.set_offline("far", Some("relay down"));
    assert_eq!(
        scoped(host, super::tick::remote_fingerprint("far", "/srv/tree")).await,
        None
    );
}
