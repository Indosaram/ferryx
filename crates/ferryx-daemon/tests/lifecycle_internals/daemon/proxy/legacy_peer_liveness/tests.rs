use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};

#[tokio::test]
async fn present_answer_is_reused_within_ttl_and_reprobed_after() {
    let cache = LivenessCache::default();
    let probes = &AtomicUsize::new(0);
    let base = Instant::now();
    let probe = move || async move {
        probes.fetch_add(1, Ordering::SeqCst);
        Liveness::Present
    };
    assert_eq!(cache.liveness(41, base, probe).await, Liveness::Present);
    assert_eq!(
        cache
            .liveness(41, base + Duration::from_secs(2), probe)
            .await,
        Liveness::Present
    );
    assert_eq!(
        probes.load(Ordering::SeqCst),
        1,
        "a fresh present answer is reused"
    );
    assert_eq!(
        cache.liveness(41, base + PRESENT_TTL, probe).await,
        Liveness::Present
    );
    assert_eq!(
        probes.load(Ordering::SeqCst),
        2,
        "an expired present answer is re-probed"
    );
}

#[tokio::test]
async fn absence_is_permanent_and_unknown_is_never_absence() {
    let cache = LivenessCache::default();
    let base = Instant::now();
    assert_eq!(
        cache
            .liveness(7, base, || async { Liveness::Unknown })
            .await,
        Liveness::Unknown
    );
    assert_eq!(
        cache
            .liveness(7, base + PRESENT_TTL, || async { Liveness::Absent })
            .await,
        Liveness::Absent
    );
    let probes = &AtomicUsize::new(0);
    let later = base + Duration::from_secs(3600);
    let probe = move || async move {
        probes.fetch_add(1, Ordering::SeqCst);
        Liveness::Present
    };
    assert_eq!(cache.liveness(7, later, probe).await, Liveness::Absent);
    assert_eq!(
        probes.load(Ordering::SeqCst),
        0,
        "absence is never re-probed"
    );
}

#[tokio::test]
async fn concurrent_callers_share_one_probe() {
    let cache = LivenessCache::default();
    let probes = &AtomicUsize::new(0);
    let (release, released) = tokio::sync::oneshot::channel::<()>();
    let now = Instant::now();
    let first = cache.liveness(9, now, move || async move {
        probes.fetch_add(1, Ordering::SeqCst);
        released.await.unwrap();
        Liveness::Present
    });
    let second = cache.liveness(9, now, move || async move {
        probes.fetch_add(1, Ordering::SeqCst);
        Liveness::Absent
    });
    // `join!` polls in order: the first caller holds the slot inside its probe, the second
    // queues on the slot, then the release lets the first finish.
    let (a, b, ()) = tokio::join!(first, second, async move {
        release.send(()).unwrap();
    });
    assert_eq!((a, b), (Liveness::Present, Liveness::Present));
    assert_eq!(probes.load(Ordering::SeqCst), 1);
}

#[test]
fn a_failing_listing_backs_off_and_warns_at_most_once_per_interval() {
    let mut health = ListingHealth::default();
    let base = Instant::now();
    assert!(health.due(base));
    assert_eq!(health.failed(base), Some(0), "the first failure is logged");
    assert!(
        !health.due(base),
        "a failed predecessor is not dialled again at once"
    );

    let second = base + LISTING_RETRY_FIRST;
    assert!(health.due(second));
    assert_eq!(
        health.failed(second),
        None,
        "a repeat inside the interval is counted, not logged"
    );
    assert!(
        !health.due(second + LISTING_RETRY_FIRST),
        "the pause doubles"
    );
    assert!(health.due(second + LISTING_RETRY_FIRST * 2));

    for _ in 0..20 {
        assert_eq!(health.failed(second), None);
    }
    assert!(!health.due(second + LISTING_RETRY_MAX - Duration::from_millis(1)));
    assert!(
        health.due(second + LISTING_RETRY_MAX),
        "the pause is capped"
    );

    let later = base + LISTING_WARN_INTERVAL;
    assert_eq!(
        health.failed(later),
        Some(21),
        "the next warning reports what was suppressed"
    );
    assert!(health.succeeded(), "a recovery after failures is reported");
    assert!(health.due(later));
    assert!(!health.succeeded());
}

#[cfg(unix)]
#[tokio::test]
async fn an_exited_predecessor_whose_socket_is_gone_is_confirmed_dead() {
    let dir = tempfile::tempdir().unwrap();
    // Above every platform's pid limit: `kill(pid, 0)` answers ESRCH.
    let gone = LegacyPeer::new(dir.path().join("legacy-99999999-1.sock"), Vec::new());
    assert!(
        gone.confirmed_dead().await,
        "a vanished socket of an absent process was not proof"
    );
    assert!(gone.is_dead());
    let alive = LegacyPeer::new(
        dir.path()
            .join(format!("legacy-{}-1.sock", std::process::id())),
        Vec::new(),
    );
    assert!(
        !alive.confirmed_dead().await,
        "a live process is never confirmed dead"
    );
    assert!(!alive.is_dead());
}

#[cfg(unix)]
#[test]
fn signal_zero_distinguishes_live_and_reaped_processes() {
    assert_eq!(signal_zero(std::process::id()), Liveness::Present);
    let mut child = std::process::Command::new("/usr/bin/true").spawn().unwrap();
    let pid = child.id();
    child.wait().unwrap();
    // A reaped pid may be reused by an unrelated process; it is never reported as unknown.
    assert_ne!(signal_zero(pid), Liveness::Unknown);
    assert_eq!(signal_zero(0), Liveness::Unknown);
    assert_eq!(signal_zero(u32::MAX), Liveness::Unknown);
}
