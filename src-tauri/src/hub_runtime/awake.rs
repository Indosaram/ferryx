//! Keeps the computer awake while hub runs are live.

use std::time::Duration;

use ferryx_hub::goals::SqlitePool;

use crate::power::sleep_inhibit::SystemAwakeGuard;

const INTERVAL: Duration = Duration::from_secs(15);

/// Takes or drops the hold so that it exists exactly while there is live work.
fn follow<G>(held: Option<G>, live: bool, acquire: impl FnOnce() -> G) -> Option<G> {
    match (held, live) {
        (held, true) => held.or_else(|| Some(acquire())),
        (_, false) => None,
    }
}

/// Runs for the hub generation; dropping the task releases the hold.
pub(super) async fn keep_awake_while_running(pool: SqlitePool) {
    let mut held = None;
    let mut interval = tokio::time::interval(INTERVAL);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        interval.tick().await;
        let live = match ferryx_hub::supervisor::owner_commands::live_runs(&pool).await {
            Ok(count) => count > 0,
            Err(error) => {
                tracing::warn!(%error, "live runs were not read; the sleep hold is unchanged");
                continue;
            }
        };
        // Taking and releasing the OS assertion can block.
        let step = ferryx_hub::running_bot::spawn_blocking(move || {
            follow(held, live, || SystemAwakeGuard::acquire("supervisor runs"))
        });
        held = match step.await {
            Ok(next) => next,
            Err(error) => {
                tracing::warn!(%error, "the sleep hold was not updated");
                None
            }
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_hold_lives_exactly_as_long_as_there_is_work() {
        let held = follow(None, false, || 1);
        assert_eq!(held, None);
        let held = follow(held, true, || 2);
        assert_eq!(held, Some(2));
        let held = follow(held, true, || 3);
        assert_eq!(held, Some(2));
        assert_eq!(follow(held, false, || 4), None);
    }
}
