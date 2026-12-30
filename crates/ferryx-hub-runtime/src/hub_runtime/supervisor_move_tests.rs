use super::*;

use std::sync::Mutex as StdMutex;

fn stop_answering(
    calls: &Arc<StdMutex<Vec<&'static str>>>,
    unstopped: Vec<(String, String)>,
) -> TestStop {
    let calls = Arc::clone(calls);
    Arc::new(move || {
        calls.lock().expect("calls").push("stop");
        unstopped.clone()
    })
}

#[tokio::test]
async fn a_clean_move_stops_the_supervisor_panes_before_it_publishes_and_releases() {
    let calls = Arc::new(StdMutex::new(Vec::new()));
    set_test_stop(Some(stop_answering(&calls, Vec::new())));
    let running = tokio::sync::Mutex::new(None);
    let moved = super::super::checkpoint::release_generation_to(
        &running,
        || {
            calls.lock().expect("calls").push("publish");
            async { Ok("checkpoint-1".to_owned()) }
        },
        || {
            calls.lock().expect("calls").push("release");
            async { true }
        },
        || async { None },
    )
    .await;
    set_test_stop(None);
    assert_eq!(moved.expect("moved"), "checkpoint-1");
    assert_eq!(
        *calls.lock().expect("calls"),
        vec!["stop", "publish", "release"]
    );
}

#[tokio::test]
async fn a_supervisor_pane_that_does_not_stop_keeps_the_supervisor_here() {
    let calls = Arc::new(StdMutex::new(Vec::new()));
    set_test_stop(Some(stop_answering(
        &calls,
        vec![(
            "s-sup".to_owned(),
            "its process still runs after the close".to_owned(),
        )],
    )));
    let running = tokio::sync::Mutex::new(None);
    let moved = super::super::checkpoint::release_generation_to(
        &running,
        || {
            calls.lock().expect("calls").push("publish");
            async { Ok("checkpoint-2".to_owned()) }
        },
        || {
            calls.lock().expect("calls").push("release");
            async { true }
        },
        || async { None },
    )
    .await;
    set_test_stop(None);
    let refused = moved.err().expect("refused");
    assert_eq!(refused.code, ROLE_PANES_RUNNING);
    assert!(refused.message.contains("s-sup"));
    assert_eq!(*calls.lock().expect("calls"), vec!["stop"]);
}

#[tokio::test]
async fn a_lost_lease_stops_the_supervisor_panes_and_its_return_starts_the_hub_again() {
    let (stopped_tx, mut stopped) = tokio::sync::mpsc::unbounded_channel();
    set_test_stop(Some(Arc::new(move || {
        stopped_tx.send(()).expect("stop seen");
        Vec::new()
    })));
    let (wanted_tx, wanted) = tokio::sync::watch::channel(true);
    let (promoted_tx, mut promoted) = tokio::sync::mpsc::unbounded_channel();
    let running = Arc::new(tokio::sync::Mutex::new(None));
    let follow = tokio::spawn(super::super::lifecycle::follow_lease(
        wanted,
        Arc::clone(&running),
        move || {
            promoted_tx.send(()).expect("promotion seen");
            async { None }
        },
    ));
    let bounded = std::time::Duration::from_secs(10);
    wanted_tx.send(false).expect("lease lost");
    tokio::time::timeout(bounded, stopped.recv())
        .await
        .expect("the panes are stopped at the loss")
        .expect("stop");
    assert_eq!(
        *super::super::lifecycle::lease_followed().borrow(),
        None,
        "stand-down clears lease_followed so a later move waits for promotion"
    );
    let mut followed = super::super::lifecycle::lease_followed().subscribe();
    wanted_tx.send(true).expect("lease back");
    tokio::time::timeout(bounded, promoted.recv())
        .await
        .expect("the hub starts again when the lease returns")
        .expect("promotion");
    tokio::time::timeout(bounded, followed.wait_for(|done| done.is_some()))
        .await
        .expect("lease_followed updates after promotion")
        .expect("watch open");
    follow.abort();
    set_test_stop(None);
}

#[test]
fn a_refused_move_names_every_pane_that_kept_running() {
    let refused = panes_running(&[
        ("s-1".to_owned(), "close failed".to_owned()),
        ("s-2".to_owned(), "still runs".to_owned()),
    ]);
    assert_eq!(refused.code, ROLE_PANES_RUNNING);
    assert!(refused.message.contains("s-1 (close failed)"));
    assert!(refused.message.contains("s-2 (still runs)"));
}

#[test]
fn a_hub_start_never_resumes_a_session_the_owner_stopped() {
    use ferryx_hub::supervisor::pane_session::SessionState;
    assert!(!resumes_at_start(true, SessionState::Stopped));
    assert!(!resumes_at_start(true, SessionState::Retired));
    assert!(!resumes_at_start(true, SessionState::Refused));
    assert!(!resumes_at_start(false, SessionState::Live));
    assert!(resumes_at_start(true, SessionState::Live));
    assert!(resumes_at_start(true, SessionState::Failing));
}
