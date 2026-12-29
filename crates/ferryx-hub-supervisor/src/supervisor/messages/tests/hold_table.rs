//! The holds of a supervisor message that live in the hub, crossed with a missed or repeated event,
//! through the real step ([`Messages::tick`]) and a fake daemon. The daemon-side holds (busy,
//! booting, prompt, draft, unrecognised screen, exited, suspended) are the table in
//! `ferryx-agent-control` `send_queue_table_tests`.
//!
//! Expected for every row: the message reaches the pane once and is typed, or its row names why
//! it waits, within a stated number of steps after its last event.

use std::collections::HashSet;

use super::*;

#[derive(Debug, Clone, Copy)]
enum HubHold {
    /// The daemon queued the message (`AGENT_BUSY`) and every later ask repeats it; then its queue
    /// types it without telling the hub.
    DaemonQueuedTypeUnannounced,
    /// The daemon queued it with a reason and never types it.
    DaemonQueuedForGood,
    /// Starting the session's pane fails twice (no answer from the daemon), then works.
    PaneStartFailsThenWorks,
}

/// Steps the hub takes after the row's last event before its end state is judged.
const STEPS: usize = 3;

async fn hub_row(hold: HubHold) -> Option<String> {
    let rig = rig(true).await;
    let route = route_of(&rig);
    let mut problems = Vec::new();
    let want_typed = match hold {
        HubHold::DaemonQueuedTypeUnannounced => {
            rig.host.state().answers.push_back(Handover::Queued {
                reason: "AGENT_BUSY".to_owned(),
            });
            route.submit(owner_says("m1", "hello")).await.unwrap();
            route.tick().await.unwrap();
            let held = route.message("m1").await.unwrap().unwrap();
            if held.state != MessageState::Handed || held.detail.as_deref() != Some("AGENT_BUSY") {
                problems.push(format!(
                    "a queued message must read handed AGENT_BUSY, got {:?} {:?}",
                    held.state, held.detail
                ));
            }
            route.tick().await.unwrap();
            rig.host.type_queued("m1");
            true
        }
        HubHold::DaemonQueuedForGood => {
            rig.host.state().answers.push_back(Handover::Queued {
                reason: "SCREEN_UNRECOGNIZED".to_owned(),
            });
            route.submit(owner_says("m1", "hello")).await.unwrap();
            false
        }
        HubHold::PaneStartFailsThenWorks => {
            rig.host.state().failing_launches = 2;
            route.submit(owner_says("m1", "hello")).await.unwrap();
            for _ in 0..2 {
                let _ = route.tick().await;
            }
            true
        }
    };
    for _ in 0..STEPS {
        let _ = route.tick().await;
    }
    let row = route.message("m1").await.unwrap().unwrap();
    let typed_texts: HashSet<String> = {
        let state = rig.host.state();
        state
            .handed
            .iter()
            .filter(|(_, request_id, _)| request_id == "m1")
            .map(|(_, _, text)| text.clone())
            .collect()
    };
    if typed_texts.len() > 1 {
        problems.push(format!("handed with {} different texts", typed_texts.len()));
    }
    if want_typed {
        if row.state != MessageState::Typed {
            problems.push(format!("not typed: {:?} {:?}", row.state, row.detail));
        }
    } else if !(row.state == MessageState::Handed
        && row.detail.as_deref() == Some("SCREEN_UNRECOGNIZED"))
    {
        problems.push(format!(
            "a held message must name its reason: {:?} {:?}",
            row.state, row.detail
        ));
    }
    (!problems.is_empty()).then(|| format!("{hold:?}: {}", problems.join("; ")))
}

#[tokio::test]
async fn every_hub_hold_ends_typed_once_or_names_its_reason() {
    let mut failures = Vec::new();
    for hold in [
        HubHold::DaemonQueuedTypeUnannounced,
        HubHold::DaemonQueuedForGood,
        HubHold::PaneStartFailsThenWorks,
    ] {
        if let Some(failure) = hub_row(hold).await {
            failures.push(failure);
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
