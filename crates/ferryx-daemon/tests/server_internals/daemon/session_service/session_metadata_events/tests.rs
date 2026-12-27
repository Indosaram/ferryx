use super::{refresh_on_wakes, CWD_REFRESH_DELAY};
use crate::terminal::output_hub::TerminalOutputHub;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::time::{timeout, Instant};

/// Runs the owner's wake loop over a bare hub session; each refresh reports its title.
fn watch(
    hub: &TerminalOutputHub,
    session_id: &'static str,
) -> mpsc::UnboundedReceiver<Option<String>> {
    hub.register_session(session_id);
    let (_history, receiver) = hub.subscribe(session_id).expect("session");
    let (seen, _) = hub.screen_title(session_id).expect("mirror");
    let (refreshes, refreshed) = mpsc::unbounded_channel();
    let titles = hub.clone();
    tokio::spawn(refresh_on_wakes(
        receiver,
        move || titles.screen_title(session_id),
        seen,
        None,
        move |title| {
            let _ = refreshes.send(title);
            std::future::ready(Ok(()))
        },
    ));
    refreshed
}

async fn next(refreshed: &mut mpsc::UnboundedReceiver<Option<String>>) -> Option<String> {
    timeout(Duration::from_secs(10), refreshed.recv())
        .await
        .expect("a refresh")
        .expect("the owner is running")
}

#[tokio::test(start_paused = true)]
async fn a_burst_of_output_wakes_refreshes_once_per_interval() {
    let hub = TerminalOutputHub::new(64 * 1024);
    let mut refreshed = watch(&hub, "burst");
    assert_eq!(
        next(&mut refreshed).await,
        None,
        "the owner refreshes on start"
    );

    // A hundred chunks over 500 ms, each one a wake of its own.
    for _ in 0..100 {
        hub.publish("burst", b"x".to_vec());
        tokio::time::advance(Duration::from_millis(5)).await;
    }
    tokio::time::sleep(2 * CWD_REFRESH_DELAY).await;
    let mut refreshes = 0;
    while let Ok(title) = refreshed.try_recv() {
        assert_eq!(title, None);
        refreshes += 1;
    }
    assert!(
        (1..=3).contains(&refreshes),
        "{refreshes} refreshes for 100 wakes in two refresh intervals"
    );
}

#[tokio::test(start_paused = true)]
async fn a_wake_followed_by_silence_still_refreshes_at_the_deadline() {
    let hub = TerminalOutputHub::new(64 * 1024);
    let mut refreshed = watch(&hub, "cd");
    assert_eq!(next(&mut refreshed).await, None);

    // `cd` prints a prompt and then nothing: no later wake carries the refresh.
    let woke = Instant::now();
    hub.publish("cd", b"$ cd /tmp\r\n$ ".to_vec());
    assert_eq!(next(&mut refreshed).await, None);
    assert!(woke.elapsed() >= CWD_REFRESH_DELAY);
}

#[tokio::test(start_paused = true)]
async fn a_title_change_refreshes_without_waiting_for_the_deadline() {
    let hub = TerminalOutputHub::new(64 * 1024);
    let mut refreshed = watch(&hub, "title");
    assert_eq!(next(&mut refreshed).await, None);

    hub.publish("title", b"output".to_vec());
    tokio::task::yield_now().await;
    let started = Instant::now();
    hub.publish("title", b"\x1b]2;hello\x07".to_vec());
    assert_eq!(next(&mut refreshed).await.as_deref(), Some("hello"));
    // The paused clock moves only when every task waits on a timer, so no delay of any length
    // sat between the title and its refresh.
    assert_eq!(started.elapsed(), Duration::ZERO);
}

#[tokio::test(start_paused = true)]
async fn a_pending_refresh_runs_before_the_owner_stops() {
    let hub = TerminalOutputHub::new(64 * 1024);
    let mut refreshed = watch(&hub, "closing");
    assert_eq!(next(&mut refreshed).await, None);

    hub.publish("closing", b"bye\r\n".to_vec());
    hub.remove_session("closing");
    assert_eq!(next(&mut refreshed).await, None, "the pending refresh ran");
    assert_eq!(
        timeout(Duration::from_secs(10), refreshed.recv()).await,
        Ok(None),
        "the owner stopped"
    );
}
