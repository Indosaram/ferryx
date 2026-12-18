use super::*;

fn next(rx: &mut broadcast::Receiver<RouteEvent>) -> RouteEvent {
    rx.try_recv().expect("route event must already be emitted")
}

#[test]
fn retry_schedule_is_per_host_capped_and_resets_on_success() {
    let routes = DirectRoutes::new();
    let mut now = Instant::now();
    for (index, seconds) in [30, 60, 120, 240, 480, 960, 1800, 1800]
        .into_iter()
        .enumerate()
    {
        let epoch = routes.begin_attempt("blocked", now).unwrap();
        routes.fail("blocked", epoch, now);
        let delay = Duration::from_secs(seconds);
        assert_eq!(backoff(index as u32 + 1), delay);
        assert_eq!(
            super::super::direct_connect::worker_backoff(index as u32 + 1),
            delay
        );
        assert!(routes
            .begin_attempt("blocked", now + delay - Duration::from_nanos(1))
            .is_none());
        now += delay;
    }
    assert!(
        routes.begin_attempt("other", now).is_some(),
        "cooldown is per host"
    );
    let epoch = routes.begin_attempt("blocked", now).unwrap();
    assert!(routes.publish(
        "blocked",
        epoch,
        "http://127.0.0.1:3".into(),
        DirectGuard::default()
    ));
    // A route that held long enough resets the run: its loss is retried after the base.
    let lost = now + DIRECT_STABLE_HOLD;
    routes.mark_disconnected("blocked", epoch, lost);
    assert!(routes
        .begin_attempt("blocked", lost + Duration::from_secs(29))
        .is_none());
    assert!(routes
        .begin_attempt("blocked", lost + Duration::from_secs(30))
        .is_some());
    assert_eq!(backoff(u32::MAX), Duration::from_secs(1800));
}

/// A path that dies shortly after every punch (measured: up 40 s, then silent) used to be
/// re-punched every `RETRY_BASE` forever, moving every open terminal each time. Its losses now
/// escalate like failed attempts until one route holds for `DIRECT_STABLE_HOLD`.
#[test]
fn a_route_that_keeps_dying_young_backs_off_until_one_holds() {
    let routes = DirectRoutes::new();
    let mut now = Instant::now();
    for seconds in [30, 60, 120, 240, 480, 960, 1800, 1800] {
        let epoch = routes.begin_attempt("flapping", now).unwrap();
        assert!(routes.publish(
            "flapping",
            epoch,
            "http://127.0.0.1:6".into(),
            DirectGuard::default()
        ));
        let lost = now + Duration::from_secs(40);
        routes.mark_disconnected("flapping", epoch, lost);
        let delay = Duration::from_secs(seconds);
        assert!(
            routes
                .begin_attempt("flapping", lost + delay - Duration::from_nanos(1))
                .is_none(),
            "re-punched before {seconds}s"
        );
        now = lost + delay;
    }
    let epoch = routes.begin_attempt("flapping", now).unwrap();
    assert!(routes.publish(
        "flapping",
        epoch,
        "http://127.0.0.1:6".into(),
        DirectGuard::default()
    ));
    let lost = now + DIRECT_STABLE_HOLD;
    routes.mark_disconnected("flapping", epoch, lost);
    assert!(routes
        .begin_attempt("flapping", lost + RETRY_BASE - Duration::from_nanos(1))
        .is_none());
    assert!(
        routes
            .begin_attempt("flapping", lost + RETRY_BASE)
            .is_some(),
        "a route that held starts the next run from the base"
    );
}

#[test]
fn a_network_change_clears_backoff_but_keeps_live_direct_routes() {
    let routes = DirectRoutes::new();
    let now = Instant::now();
    for _ in 0..4 {
        let epoch = routes.begin_attempt("flaky", now).unwrap_or_else(|| {
            routes.clear_backoff_all();
            routes.begin_attempt("flaky", now).unwrap()
        });
        routes.fail("flaky", epoch, now);
    }
    assert!(
        routes.begin_attempt("flaky", now).is_none(),
        "backed off before the change"
    );
    let live = routes.begin_attempt("live", now).unwrap();
    assert!(routes.publish(
        "live",
        live,
        "http://127.0.0.1:4".into(),
        DirectGuard::default()
    ));

    routes.clear_backoff_all();
    assert!(
        routes.begin_attempt("flaky", now).is_some(),
        "a network change lets the host retry at once"
    );
    assert!(
        routes.begin_attempt("live", now).is_none(),
        "a host already on a direct route is left alone"
    );
}

#[test]
fn unknown_host_uses_relay() {
    let routes = DirectRoutes::new();
    assert_eq!(routes.state("h"), RouteState::Relay);
    assert_eq!(routes.origin_for("h"), None);
}

#[test]
fn failed_attempt_stays_on_relay_and_backs_off() {
    let routes = DirectRoutes::new();
    let mut rx = routes.subscribe();
    let now = Instant::now();
    let epoch = routes.begin_attempt("h", now).unwrap();
    assert_eq!(next(&mut rx).state, RouteState::Attempting);
    assert_eq!(routes.origin_for("h"), None, "attempt never blocks relay");
    assert_eq!(
        routes.begin_attempt("h", now),
        None,
        "one attempt at a time"
    );
    routes.fail("h", epoch, now);
    assert_eq!(next(&mut rx).state, RouteState::Relay);
    assert_eq!(routes.begin_attempt("h", now), None, "inside backoff");
    assert!(
        routes.begin_attempt("h", now + RETRY_BASE).is_some(),
        "retry after backoff"
    );
}

#[test]
fn in_backoff_is_true_only_while_a_retry_is_pending() {
    let routes = DirectRoutes::new();
    let now = Instant::now();
    // A host nothing ever attempted is not in backoff: its cold first attempt must still wait.
    assert!(!routes.in_backoff("h", now));
    let epoch = routes.begin_attempt("h", now).unwrap();
    assert!(
        !routes.in_backoff("h", now),
        "an attempt in flight is not backoff"
    );
    routes.fail("h", epoch, now);
    assert!(
        routes.in_backoff("h", now),
        "a failed attempt parks the host"
    );
    assert!(
        !routes.in_backoff("h", now + RETRY_BASE),
        "the window closes at retry_at"
    );
    // A published direct route is not backoff either, even with a stale retry_at.
    let epoch = routes.begin_attempt("h", now + RETRY_BASE).unwrap();
    routes.publish(
        "h",
        epoch,
        "http://127.0.0.1:7".into(),
        DirectGuard::default(),
    );
    assert!(!routes.in_backoff("h", now));
}

#[test]
fn publish_then_loss_returns_to_relay_and_retries() {
    let routes = DirectRoutes::new();
    let mut rx = routes.subscribe();
    let now = Instant::now();
    let epoch = routes.begin_attempt("h", now).unwrap();
    next(&mut rx);
    assert!(routes.publish(
        "h",
        epoch,
        "http://127.0.0.1:5000".into(),
        DirectGuard::default()
    ));
    assert_eq!(
        next(&mut rx).state,
        RouteState::Direct {
            origin: "http://127.0.0.1:5000".into()
        }
    );
    assert_eq!(
        routes.origin_for("h").as_deref(),
        Some("http://127.0.0.1:5000")
    );
    routes.mark_disconnected("h", epoch, now);
    assert_eq!(next(&mut rx).state, RouteState::Disconnected);
    assert_eq!(
        routes.origin_for("h"),
        None,
        "lost direct falls back synchronously"
    );
    let retry = routes
        .begin_attempt("h", now + RETRY_BASE)
        .expect("background retry");
    assert!(retry > epoch);
}

#[test]
fn stale_epoch_cannot_publish_or_disconnect() {
    let routes = DirectRoutes::new();
    let now = Instant::now();
    let old = routes.begin_attempt("h", now).unwrap();
    routes.fail("h", old, now);
    let new = routes.begin_attempt("h", now + RETRY_BASE).unwrap();
    assert!(!routes.publish(
        "h",
        old,
        "http://127.0.0.1:1".into(),
        DirectGuard::default()
    ));
    assert!(routes.publish(
        "h",
        new,
        "http://127.0.0.1:2".into(),
        DirectGuard::default()
    ));
    routes.mark_disconnected("h", old, now);
    assert_eq!(
        routes.origin_for("h").as_deref(),
        Some("http://127.0.0.1:2")
    );
}

#[test]
fn reset_drops_direct_route() {
    let routes = DirectRoutes::new();
    let now = Instant::now();
    let epoch = routes.begin_attempt("h", now).unwrap();
    routes.publish(
        "h",
        epoch,
        "http://127.0.0.1:3".into(),
        DirectGuard::default(),
    );
    routes.reset("h");
    assert_eq!(routes.origin_for("h"), None);
    assert!(
        routes.begin_attempt("h", now).is_some(),
        "reset clears backoff"
    );
}

#[test]
fn attempt_from_before_reset_cannot_publish_into_new_attempt() {
    let routes = DirectRoutes::new();
    let now = Instant::now();
    let old = routes.begin_attempt("h", now).unwrap();
    routes.reset("h");
    let new = routes.begin_attempt("h", now).unwrap();
    assert_ne!(old, new, "epochs are never reused across reset");
    assert!(!routes.publish(
        "h",
        old,
        "http://127.0.0.1:9".into(),
        DirectGuard::default()
    ));
    assert_eq!(routes.state("h"), RouteState::Attempting);
}

#[tokio::test]
async fn guard_drop_aborts_tracked_tasks() {
    let (_tx, rx) = tokio::sync::oneshot::channel::<()>();
    let task = tokio::spawn(async move {
        let _ = rx.await;
    });
    let mut guard = DirectGuard::default();
    guard.track(task.abort_handle());
    drop(guard);
    assert!(task.await.unwrap_err().is_cancelled());
}

/// `notify_waiters` leaves no permit, so a change that lands while a worker is negotiating
/// (not yet waiting) must still end that worker's next wait at once.
#[tokio::test]
async fn a_network_change_during_negotiation_is_not_lost() {
    let routes = DirectRoutes::new();
    let mut seen = network_epoch();
    routes.clear_backoff_all();
    let woke = tokio::time::timeout(
        Duration::from_secs(5),
        sleep_unless_network_changed(RETRY_MAX, &mut seen),
    )
    .await
    .expect("a change the worker missed ends its wait");
    assert!(woke);
}

#[test]
fn clearing_one_hosts_backoff_leaves_the_others() {
    let routes = DirectRoutes::new();
    let now = Instant::now();
    for host in ["missed", "other"] {
        let epoch = routes.begin_attempt(host, now).unwrap();
        routes.fail(host, epoch, now);
    }
    routes.clear_backoff("missed");
    assert!(routes.begin_attempt("missed", now).is_some());
    assert!(routes.begin_attempt("other", now).is_none());
}
