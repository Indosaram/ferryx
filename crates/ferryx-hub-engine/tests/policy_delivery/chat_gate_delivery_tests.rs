use ferryx_hub_engine::archive::sha256_hex;
use ferryx_hub_engine::chat::adapter::{adapters, Secret};
use ferryx_hub_engine::chat_gate::*;
use ferryx_hub_engine::supervisor_home::SupervisorId;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::Duration;
use tokio::sync::watch;

struct TempHome(PathBuf);

impl TempHome {
    fn new() -> Self {
        let name = format!("ferryx-hub-gate-{}", uuid::Uuid::new_v4());
        let path = std::env::temp_dir().join(name);
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempHome {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn confirm(home: &Path, token: &str) {
    let claims = Claims {
        unchecked: false,
        tokens: vec![Claim::new(
            ferryx_hub_engine::chat::slack::PLATFORM,
            sha256_hex(token),
        )],
    };
    store_claims(home, &claims).unwrap();
}

#[test]
fn a_token_is_handed_out_only_when_confirmed_for_its_bot() {
    let gate = ChatGate::default();
    let work = SupervisorId::parse("work").unwrap();
    let (home, other) = (TempHome::new(), TempHome::new());
    confirm(home.path(), "xoxb-one");
    let admit = |dir: &Path, token: &str| {
        gate.admit(
            ferryx_hub_engine::chat::slack::PLATFORM,
            token.to_owned(),
            dir,
            &work,
            true,
        )
    };
    assert!(admit(home.path(), "xoxb-one").is_some());
    // Replaced while running, or read from another bot's home.
    assert_eq!(admit(home.path(), "xoxb-two"), None);
    assert_eq!(admit(other.path(), "xoxb-one"), None);
    // Each rejected token asks for a claim round once.
    assert_eq!(admit(other.path(), "xoxb-one"), None);
    assert_eq!(*gate.subscribe_wake().borrow(), 2);
    assert!(gate
        .admit(
            ferryx_hub_engine::chat::slack::PLATFORM,
            "xoxb-two".into(),
            home.path(),
            &work,
            false
        )
        .is_some());
}

#[test]
fn an_older_relay_opens_default_only() {
    let gate = ChatGate::default();
    let home = TempHome::new();
    let claims = Claims {
        unchecked: true,
        tokens: Vec::new(),
    };
    store_claims(home.path(), &claims).unwrap();
    let admit = |bot: &SupervisorId| {
        gate.admit(
            ferryx_hub_engine::chat::slack::PLATFORM,
            "xoxb".into(),
            home.path(),
            bot,
            true,
        )
    };
    assert!(admit(&SupervisorId::default()).is_some());
    assert!(admit(&SupervisorId::parse("work").unwrap()).is_none());
}

#[test]
fn only_a_refusal_of_a_token_still_configured_is_current() {
    let gate = ChatGate::default();
    let withheld = Withheld {
        code: CHAT_TOKEN_IN_USE,
        message: "the Slack token is used by another bot".into(),
        bot: SupervisorId::parse("work").unwrap(),
        tokens: vec![Claim::new(
            ferryx_hub_engine::chat::slack::PLATFORM,
            sha256_hex("xoxb-one"),
        )],
    };
    gate.publish(BTreeMap::from([(
        ferryx_hub_engine::chat::slack::PLATFORM,
        withheld,
    )]));
    let reading = |token: &'static str| {
        move |name: &str| (name == "SLACK_BOT_TOKEN").then(|| token.to_owned())
    };
    assert_eq!(gate.current(reading("xoxb-one")).len(), 1);
    assert!(gate.current(reading("xoxb-two")).is_empty());
}
