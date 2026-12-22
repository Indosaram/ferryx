//! Which chat platforms this hub may not use because their tokens are not confirmed as this
//! bot's own (D4). The daemon checks the tokens with the relay and sets the gate; while a
//! platform is withheld, [`crate::config::secret_from_env`] hands out none of its tokens and
//! its connector does not run.

use std::collections::BTreeMap;
use std::future::Future;

use tokio::sync::watch;

/// Another bot of the account uses the token.
pub const CHAT_TOKEN_IN_USE: &str = "CHAT_TOKEN_IN_USE";
/// The relay could not confirm that no other bot uses the token.
pub const CHAT_TOKEN_UNCONFIRMED: &str = "CHAT_TOKEN_UNCONFIRMED";

pub const SLACK: &str = "slack";
pub const DISCORD: &str = "discord";
pub const TELEGRAM: &str = "telegram";

/// The platform whose chat token the secret `name` is, `None` for any other secret.
pub fn platform_of(name: &str) -> Option<&'static str> {
    match name {
        "SLACK_APP_TOKEN" | "SLACK_BOT_TOKEN" => Some(SLACK),
        "DISCORD_BOT_TOKEN" | "DISCORD_TOKEN" => Some(DISCORD),
        "FERRYX_HUB_TELEGRAM_TOKEN" => Some(TELEGRAM),
        _ => None,
    }
}

/// Why one platform is withheld. `message` starts with `code` and never quotes a token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Withheld {
    pub code: &'static str,
    pub message: String,
}

pub struct ChatGate {
    withheld: watch::Sender<BTreeMap<&'static str, Withheld>>,
}

impl Default for ChatGate {
    fn default() -> Self {
        Self {
            withheld: watch::channel(BTreeMap::new()).0,
        }
    }
}

impl ChatGate {
    /// Replaces the withheld platforms; platforms not named are open.
    pub fn set(&self, withheld: BTreeMap<&'static str, Withheld>) {
        self.withheld.send_replace(withheld);
    }

    pub fn withheld(&self, platform: &str) -> Option<Withheld> {
        self.withheld.borrow().get(platform).cloned()
    }

    pub fn all(&self) -> Vec<Withheld> {
        self.withheld.borrow().values().cloned().collect()
    }

    /// Waits until `platform` is open, then runs `connector` until it ends or the platform is
    /// withheld again.
    pub async fn run_while_open(&self, platform: &str, connector: impl Future<Output = ()>) {
        let mut changes = self.withheld.subscribe();
        if changes
            .wait_for(|withheld| !withheld.contains_key(platform))
            .await
            .is_err()
        {
            return;
        }
        tokio::select! {
            () = connector => {}
            _ = changes.wait_for(|withheld| withheld.contains_key(platform)) => {}
        }
    }
}

/// This process's gate. Everything is open until the daemon's hub says otherwise.
pub fn gate() -> &'static ChatGate {
    static GATE: std::sync::LazyLock<ChatGate> = std::sync::LazyLock::new(ChatGate::default);
    &GATE
}

#[cfg(test)]
mod tests {
    use super::*;

    fn in_use(platform: &'static str) -> BTreeMap<&'static str, Withheld> {
        BTreeMap::from([(
            platform,
            Withheld {
                code: CHAT_TOKEN_IN_USE,
                message: CHAT_TOKEN_IN_USE.into(),
            },
        )])
    }

    #[test]
    fn a_withheld_platform_hands_out_no_token_and_the_others_still_do() {
        let gate = ChatGate::default();
        gate.set(in_use(SLACK));
        let read = |name: &str| {
            crate::config::gated_secret(&gate, name, |_| Some("configured".to_owned()))
        };
        assert_eq!(read("SLACK_BOT_TOKEN"), None);
        assert_eq!(read("SLACK_APP_TOKEN"), None);
        assert_eq!(
            read("FERRYX_HUB_TELEGRAM_TOKEN").as_deref(),
            Some("configured")
        );
        assert_eq!(read("OPENAI_API_KEY").as_deref(), Some("configured"));
    }

    #[tokio::test]
    async fn a_connector_runs_only_while_its_platform_is_open() {
        let gate = std::sync::Arc::new(ChatGate::default());
        gate.set(in_use(SLACK));
        let (started, mut running) = tokio::sync::mpsc::channel::<()>(1);
        let task = tokio::spawn({
            let gate = gate.clone();
            async move {
                gate.run_while_open(SLACK, async move {
                    started.send(()).await.unwrap();
                    std::future::pending::<()>().await;
                })
                .await;
            }
        });
        tokio::task::yield_now().await;
        assert!(running.try_recv().is_err(), "ran while withheld");
        gate.set(BTreeMap::new());
        let bound = std::time::Duration::from_secs(5);
        tokio::time::timeout(bound, running.recv())
            .await
            .unwrap()
            .unwrap();
        gate.set(in_use(SLACK));
        tokio::time::timeout(bound, task).await.unwrap().unwrap();
    }
}
