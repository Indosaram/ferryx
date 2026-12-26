//! Certificate and HTTP/proxy login challenges of Chromium engine tabs. The engine holds the
//! request until Ferryx answers it; here it goes through the same challenge registry and
//! challenge bar as a system-webview tab (`BrowserManager::wait_for_challenge_answer`,
//! `cmd_browser_answer_challenge`).

use super::{answer_challenge, Event};
use crate::browser::load_error::{
    challenge_id, BrowserChallengeClosed, BROWSER_CHALLENGE_CLOSED_EVENT,
};
use crate::browser::model::{BrowserChallenge, BrowserChallengeKind, BROWSER_CHALLENGE_EVENT};
use crate::browser::BrowserManager;
use ferryx_browser_engine_protocol::ChallengeKind;
use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::{Arc, LazyLock};

/// Emits one app event with its JSON payload.
pub type Emit = Arc<dyn Fn(&str, serde_json::Value) + Send + Sync>;

/// The tab and host challenge id of each engine challenge still waiting, by (profile,
/// request). An entry leaves when the challenge is answered or the engine dropped it; only an
/// answer whose own entry is still here is sent to the engine. Request ids start again at 1 in
/// a restarted engine, so a key can come back with a new id.
static OPEN: LazyLock<Mutex<HashMap<(String, u64), (String, String)>>> =
    LazyLock::new(Default::default);

/// Removes and returns the ids of `profile`'s open challenges on the tabs `on_tab` picks.
fn take_open(profile: &str, on_tab: impl Fn(&str) -> bool) -> Vec<String> {
    let mut open = OPEN.lock();
    let keys: Vec<(String, u64)> = open
        .iter()
        .filter(|((owner, _), (tab, _))| owner == profile && on_tab(tab.as_str()))
        .map(|(key, _)| key.clone())
        .collect();
    keys.iter()
        .filter_map(|key| open.remove(key))
        .map(|(_, id)| id)
        .collect()
}

/// Handles the challenge events of `profile`'s engine and returns every other event for the
/// caller. A crash ends the engine's held challenges and is still returned.
pub fn handle_event(
    manager: &BrowserManager,
    profile: &str,
    event: Event,
    emit: &Emit,
) -> Option<Event> {
    match event {
        Event::Challenge {
            tab,
            request,
            kind,
            host,
            realm,
            detail,
        } => {
            let kind = match kind {
                ChallengeKind::Certificate => BrowserChallengeKind::Certificate,
                ChallengeKind::Credentials | ChallengeKind::Proxy => {
                    BrowserChallengeKind::Credentials
                }
            };
            let ask = BrowserChallenge {
                browser_id: tab,
                challenge_id: String::new(),
                kind,
                host,
                realm,
                detail,
            };
            ask_user(manager, profile, request, ask, emit);
            None
        }
        Event::ChallengeClosed { request, .. } => {
            let id = OPEN.lock().remove(&(profile.to_string(), request));
            if let Some((_, id)) = id {
                manager.cancel_challenge(&id);
            }
            None
        }
        // Only the tabs the event names: a final crash report after a restart lists the tabs
        // that failed to reopen, and the new engine still holds the others' challenges.
        Event::Crashed { ref tabs } => {
            for id in take_open(profile, |tab| tabs.iter().any(|crashed| crashed.tab == tab)) {
                manager.cancel_challenge(&id);
            }
            Some(event)
        }
        Event::Closed { ref tab, .. } => {
            for id in take_open(profile, |open_tab| open_tab == tab.as_str()) {
                manager.cancel_challenge(&id);
            }
            Some(event)
        }
        other => Some(other),
    }
}

/// Asks the pane. The answer, a navigation start, or a cancel after the challenge timeout
/// goes back to the engine, unless the engine dropped the request first.
fn ask_user(
    manager: &BrowserManager,
    profile: &str,
    request: u64,
    mut ask: BrowserChallenge,
    emit: &Emit,
) {
    let id = challenge_id(&ask.browser_id);
    ask.challenge_id = id.clone();
    let key = (profile.to_string(), request);
    // A key still open belongs to an engine that is gone (ids restart with the engine): its
    // prompt goes, and its waiter finds the key taken and sends nothing.
    let replaced = OPEN
        .lock()
        .insert(key.clone(), (ask.browser_id.clone(), id.clone()));
    if let Some((_, stale)) = replaced {
        manager.cancel_challenge(&stale);
    }
    let closed = BrowserChallengeClosed {
        browser_id: ask.browser_id.clone(),
        challenge_id: id.clone(),
    };
    manager.mark_load_answered(&ask.browser_id);
    let answer_emit = Arc::clone(emit);
    let waiter_id = id.clone();
    manager.wait_for_challenge_answer(&ask, move |answer| {
        let still_held = {
            let mut open = OPEN.lock();
            let own = open.get(&key).is_some_and(|(_, held)| *held == waiter_id);
            if own {
                open.remove(&key);
            }
            own
        };
        if still_held && !answer_challenge(&key.0, key.1, &answer) {
            tracing::warn!(profile = %key.0, request = key.1, "CEF engine gone before a challenge answer");
        }
        match serde_json::to_value(&closed) {
            Ok(payload) => answer_emit(BROWSER_CHALLENGE_CLOSED_EVENT, payload),
            Err(error) => tracing::warn!(%error, "could not encode a CEF challenge close"),
        }
    });
    match serde_json::to_value(&ask) {
        Ok(payload) => emit(BROWSER_CHALLENGE_EVENT, payload),
        Err(error) => tracing::warn!(%error, "could not encode a CEF challenge"),
    }
}

#[cfg(test)]
mod tests {
    use super::super::fake;
    use super::*;
    use crate::browser::model::BrowserChallengeAnswer;
    use ferryx_browser_engine_protocol::{ClosedReason, CrashedTab};
    use std::sync::mpsc::{self, Receiver};
    use std::time::Duration;

    const WAIT: Duration = Duration::from_secs(5);

    /// A stand-in engine for `profile` serving `tabs`, and the command lines it receives.
    fn engine(profile: &str, tabs: &[&str]) -> Receiver<String> {
        let (sender, lines) = mpsc::channel();
        let sender = std::sync::Mutex::new(sender);
        fake::install(
            profile,
            tabs,
            Arc::new(move |line: &str| {
                let _ = sender.lock().unwrap().send(line.to_string());
                Some(Vec::new())
            }),
        );
        lines
    }

    fn recorder() -> (Emit, Receiver<(String, serde_json::Value)>) {
        let (sender, events) = mpsc::channel();
        let sender = std::sync::Mutex::new(sender);
        let emit: Emit = Arc::new(move |name: &str, payload| {
            let _ = sender.lock().unwrap().send((name.to_string(), payload));
        });
        (emit, events)
    }

    fn challenge(tab: &str, request: u64, kind: ChallengeKind) -> Event {
        Event::Challenge {
            tab: tab.into(),
            request,
            kind,
            host: "self-signed.test".into(),
            realm: Some("Staging".into()),
            detail: Some("ERR_CERT_AUTHORITY_INVALID; self-signed.test".into()),
        }
    }

    /// Raises a challenge and returns its host id, read from the emitted payload.
    fn raise(
        manager: &BrowserManager,
        profile: &str,
        event: Event,
        emit: &Emit,
        events: &Receiver<(String, serde_json::Value)>,
    ) -> String {
        assert_eq!(handle_event(manager, profile, event, emit), None);
        let (name, payload) = events.recv_timeout(WAIT).expect("challenge emitted");
        assert_eq!(name, BROWSER_CHALLENGE_EVENT);
        payload["challengeId"]
            .as_str()
            .expect("challenge id")
            .to_string()
    }

    fn expect_closed(events: &Receiver<(String, serde_json::Value)>, tab: &str, id: &str) {
        let (name, payload) = events.recv_timeout(WAIT).expect("challenge closed");
        assert_eq!(name, BROWSER_CHALLENGE_CLOSED_EVENT);
        assert_eq!(
            payload,
            serde_json::json!({ "browserId": tab, "challengeId": id })
        );
    }

    #[test]
    fn a_certificate_challenge_is_asked_and_proceeds_in_the_engine() {
        let profile = "challenge-cert-profile";
        let lines = engine(profile, &["cert-tab"]);
        let manager = BrowserManager::new();
        let (emit, events) = recorder();
        assert_eq!(
            handle_event(
                &manager,
                profile,
                challenge("cert-tab", 7, ChallengeKind::Certificate),
                &emit
            ),
            None
        );
        let (name, payload) = events.recv_timeout(WAIT).expect("challenge emitted");
        assert_eq!(name, BROWSER_CHALLENGE_EVENT);
        let id = payload["challengeId"]
            .as_str()
            .expect("challenge id")
            .to_string();
        assert!(crate::browser::load_error::challenge_belongs_to(
            &id, "cert-tab"
        ));
        assert_eq!(
            payload,
            serde_json::json!({
                "browserId": "cert-tab",
                "challengeId": id,
                "kind": "certificate",
                "host": "self-signed.test",
                "realm": "Staging",
                "detail": "ERR_CERT_AUTHORITY_INVALID; self-signed.test",
            })
        );
        // What `cmd_browser_answer_challenge` does with the pane's answer.
        manager
            .take_challenge(&id)
            .expect("registered")
            .send(BrowserChallengeAnswer::Proceed)
            .unwrap();
        assert_eq!(lines.recv_timeout(WAIT).unwrap(), "challenge 7 proceed");
        expect_closed(&events, "cert-tab", &id);
        fake::remove(profile);
    }

    #[test]
    fn login_and_proxy_challenges_answer_with_encoded_credentials() {
        let profile = "challenge-creds-profile";
        let lines = engine(profile, &["creds-tab"]);
        let manager = BrowserManager::new();
        let (emit, events) = recorder();
        for (request, kind) in [(9, ChallengeKind::Credentials), (10, ChallengeKind::Proxy)] {
            assert_eq!(
                handle_event(
                    &manager,
                    profile,
                    challenge("creds-tab", request, kind),
                    &emit
                ),
                None
            );
            let (_, payload) = events.recv_timeout(WAIT).expect("challenge emitted");
            assert_eq!(payload["kind"], "credentials");
            let id = payload["challengeId"].as_str().unwrap().to_string();
            let answer = BrowserChallengeAnswer::Credentials {
                username: "DOMAIN\\me you".into(),
                password: "100% sure".into(),
            };
            manager
                .take_challenge(&id)
                .expect("registered")
                .send(answer)
                .unwrap();
            assert_eq!(
                lines.recv_timeout(WAIT).unwrap(),
                format!("challenge {request} creds DOMAIN\\me%20you 100%25%20sure")
            );
            expect_closed(&events, "creds-tab", &id);
        }
        fake::remove(profile);
    }

    #[test]
    fn a_challenge_the_engine_closed_is_cancelled_without_answering_it() {
        let profile = "challenge-closed-profile";
        let lines = engine(profile, &["closed-tab"]);
        let manager = BrowserManager::new();
        let (emit, events) = recorder();
        let id = raise(
            &manager,
            profile,
            challenge("closed-tab", 3, ChallengeKind::Credentials),
            &emit,
            &events,
        );
        let closed = Event::ChallengeClosed {
            tab: "closed-tab".into(),
            request: 3,
        };
        assert_eq!(handle_event(&manager, profile, closed, &emit), None);
        expect_closed(&events, "closed-tab", &id);
        assert!(manager.take_challenge(&id).is_none());
        // The waiter sends before it emits, so nothing more can arrive.
        assert_eq!(lines.try_recv(), Err(mpsc::TryRecvError::Empty));
        fake::remove(profile);
    }

    #[test]
    fn a_crash_cancels_every_challenge_of_its_engine() {
        let profile = "challenge-crash-profile";
        let other_profile = "challenge-crash-other-profile";
        let lines = engine(profile, &["crash-tab"]);
        let other_lines = engine(other_profile, &["crash-other-tab"]);
        let manager = BrowserManager::new();
        let (emit, events) = recorder();
        let first = raise(
            &manager,
            profile,
            challenge("crash-tab", 1, ChallengeKind::Certificate),
            &emit,
            &events,
        );
        let second = raise(
            &manager,
            profile,
            challenge("crash-tab", 2, ChallengeKind::Credentials),
            &emit,
            &events,
        );
        let other = raise(
            &manager,
            other_profile,
            challenge("crash-other-tab", 1, ChallengeKind::Certificate),
            &emit,
            &events,
        );
        let crashed = Event::Crashed {
            tabs: vec![CrashedTab {
                tab: "crash-tab".into(),
                url: "https://a.test/".into(),
            }],
        };
        assert_eq!(
            handle_event(&manager, profile, crashed.clone(), &emit),
            Some(crashed)
        );
        let mut closed: Vec<String> = (0..2)
            .map(|_| {
                let (name, payload) = events.recv_timeout(WAIT).expect("challenge closed");
                assert_eq!(name, BROWSER_CHALLENGE_CLOSED_EVENT);
                assert_eq!(payload["browserId"], "crash-tab");
                payload["challengeId"].as_str().unwrap().to_string()
            })
            .collect();
        closed.sort();
        let mut expected = vec![first, second];
        expected.sort();
        assert_eq!(closed, expected);
        assert_eq!(
            lines.try_recv(),
            Err(mpsc::TryRecvError::Empty),
            "a dead engine gets no answers"
        );
        // Another profile's engine keeps its challenge.
        manager
            .take_challenge(&other)
            .expect("still waiting")
            .send(BrowserChallengeAnswer::Cancel)
            .unwrap();
        assert_eq!(
            other_lines.recv_timeout(WAIT).unwrap(),
            "challenge 1 cancel"
        );
        expect_closed(&events, "crash-other-tab", &other);
        fake::remove(profile);
        fake::remove(other_profile);
    }

    /// A restarted engine numbers its requests from 1 again. The old engine's waiter must not
    /// take the new entry or send the new engine a cancel when it is answered.
    #[test]
    fn a_request_id_reused_after_a_restart_keeps_the_new_challenge() {
        let profile = "challenge-reuse-profile";
        let lines = engine(profile, &["reuse-tab"]);
        let manager = BrowserManager::new();
        let (emit, events) = recorder();
        let old = raise(
            &manager,
            profile,
            challenge("reuse-tab", 1, ChallengeKind::Certificate),
            &emit,
            &events,
        );
        // The old engine exited without closing request 1; the new one asks again as request 1.
        assert_eq!(
            handle_event(
                &manager,
                profile,
                challenge("reuse-tab", 1, ChallengeKind::Credentials),
                &emit
            ),
            None
        );
        // The new prompt and the old prompt's close; the old waiter thread emits in its own time.
        let mut new = None;
        let mut old_closed = false;
        for _ in 0..2 {
            let (name, payload) = events.recv_timeout(WAIT).expect("two events");
            if name == BROWSER_CHALLENGE_EVENT {
                new = payload["challengeId"].as_str().map(str::to_string);
            } else {
                assert_eq!(name, BROWSER_CHALLENGE_CLOSED_EVENT);
                assert_eq!(
                    payload,
                    serde_json::json!({ "browserId": "reuse-tab", "challengeId": old })
                );
                old_closed = true;
            }
        }
        let new = new.expect("new challenge emitted");
        assert!(old_closed);
        assert_ne!(old, new);
        // The old waiter told the new engine nothing.
        assert!(manager.take_challenge(&old).is_none());
        assert_eq!(lines.try_recv(), Err(mpsc::TryRecvError::Empty));
        // The new challenge is still open and its answer reaches the engine.
        manager
            .take_challenge(&new)
            .expect("still waiting")
            .send(BrowserChallengeAnswer::Proceed)
            .unwrap();
        assert_eq!(lines.recv_timeout(WAIT).unwrap(), "challenge 1 proceed");
        expect_closed(&events, "reuse-tab", &new);
        fake::remove(profile);
    }

    /// The final crash report after a restart names only the tabs that failed to reopen.
    #[test]
    fn a_crash_cancels_only_the_tabs_it_lists() {
        let profile = "challenge-crash-listed-profile";
        let lines = engine(profile, &["failed-tab", "reopened-tab"]);
        let manager = BrowserManager::new();
        let (emit, events) = recorder();
        let failed = raise(
            &manager,
            profile,
            challenge("failed-tab", 4, ChallengeKind::Certificate),
            &emit,
            &events,
        );
        let kept = raise(
            &manager,
            profile,
            challenge("reopened-tab", 5, ChallengeKind::Certificate),
            &emit,
            &events,
        );
        let crashed = Event::Crashed {
            tabs: vec![CrashedTab {
                tab: "failed-tab".into(),
                url: "https://a.test/".into(),
            }],
        };
        assert_eq!(
            handle_event(&manager, profile, crashed.clone(), &emit),
            Some(crashed)
        );
        expect_closed(&events, "failed-tab", &failed);
        assert_eq!(
            lines.try_recv(),
            Err(mpsc::TryRecvError::Empty),
            "a dead engine gets no answers"
        );
        manager
            .take_challenge(&kept)
            .expect("still waiting")
            .send(BrowserChallengeAnswer::Cancel)
            .unwrap();
        assert_eq!(lines.recv_timeout(WAIT).unwrap(), "challenge 5 cancel");
        expect_closed(&events, "reopened-tab", &kept);
        fake::remove(profile);
    }

    #[test]
    fn a_closed_tab_cancels_its_challenges_without_answering_them() {
        let profile = "challenge-tab-closed-profile";
        let lines = engine(profile, &["gone-tab", "open-tab"]);
        let manager = BrowserManager::new();
        let (emit, events) = recorder();
        let gone = raise(
            &manager,
            profile,
            challenge("gone-tab", 6, ChallengeKind::Certificate),
            &emit,
            &events,
        );
        let open = raise(
            &manager,
            profile,
            challenge("open-tab", 7, ChallengeKind::Certificate),
            &emit,
            &events,
        );
        let closed = Event::Closed {
            tab: "gone-tab".into(),
            reason: ClosedReason::Page,
        };
        assert_eq!(
            handle_event(&manager, profile, closed.clone(), &emit),
            Some(closed)
        );
        expect_closed(&events, "gone-tab", &gone);
        assert_eq!(lines.try_recv(), Err(mpsc::TryRecvError::Empty));
        manager
            .take_challenge(&open)
            .expect("still waiting")
            .send(BrowserChallengeAnswer::Proceed)
            .unwrap();
        assert_eq!(lines.recv_timeout(WAIT).unwrap(), "challenge 7 proceed");
        expect_closed(&events, "open-tab", &open);
        fake::remove(profile);
    }

    /// A navigation start (`update_url`, `begin_reload`, a history move) cancels the tab's
    /// challenges through `cancel_tab_challenges`; the engine hears that cancel.
    #[test]
    fn leaving_the_load_cancels_the_challenge_in_the_engine() {
        let profile = "challenge-nav-profile";
        let lines = engine(profile, &["nav-tab"]);
        let manager = BrowserManager::new();
        let (emit, events) = recorder();
        let id = raise(
            &manager,
            profile,
            challenge("nav-tab", 5, ChallengeKind::Certificate),
            &emit,
            &events,
        );
        manager.cancel_tab_challenges("nav-tab");
        assert_eq!(lines.recv_timeout(WAIT).unwrap(), "challenge 5 cancel");
        expect_closed(&events, "nav-tab", &id);
        fake::remove(profile);
    }
}
