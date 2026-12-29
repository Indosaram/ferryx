//! Messengers for the tests of the crates below the real adapters: they name the platforms and read
//! their settings, and send nothing. A test binary that links `ferryx-hub-engine` has the real ones
//! ([`super::adapter::register`]).
use async_trait::async_trait;
use serde_json::Value;

use super::adapter::{Abilities, ChannelAdapter, LengthUnit, PostedMessage, ScopeOwner, SlackSend};
use super::session::SessionKey;
use crate::config::HubConfig;
use crate::error::Result;
use crate::supervisor::scope::ConversationScope;
use crate::supervisor::ChannelProvider;

struct TestMessenger {
    id: &'static str,
    label: (&'static str, &'static str),
    owner_variable: &'static str,
    owner_key: &'static str,
    home_key: Option<&'static str>,
    abilities: Abilities,
    /// The daemon posts here through the outbox and attaches tables, as on Slack.
    primary: bool,
    /// The messenger's rule for a one-person conversation.
    private: fn(&str) -> bool,
}

pub(super) static MESSENGERS: &[&dyn ChannelAdapter] = &[
    &TestMessenger {
        id: "slack",
        label: ("슬랙", "Slack"),
        owner_variable: "FERRYX_HUB_SLACK_OWNER",
        owner_key: "ownerSlackId",
        home_key: Some("slackHomeChannel"),
        abilities: Abilities {
            buttons: true,
            max_text: 3900,
            unit: LengthUnit::Bytes,
        },
        primary: true,
        private: |chat| chat.starts_with('D'),
    },
    &TestMessenger {
        id: "discord",
        label: ("디스코드", "Discord"),
        owner_variable: "FERRYX_HUB_DISCORD_OWNER",
        owner_key: "ownerDiscordId",
        home_key: Some("discordHomeChannel"),
        abilities: Abilities {
            buttons: false,
            max_text: 2000,
            unit: LengthUnit::Chars,
        },
        primary: false,
        private: |_| false,
    },
    &TestMessenger {
        id: "telegram",
        label: ("텔레그램", "Telegram"),
        owner_variable: "FERRYX_HUB_TELEGRAM_OWNER",
        owner_key: "FERRYX_HUB_TELEGRAM_OWNER",
        home_key: None,
        abilities: Abilities {
            buttons: true,
            max_text: 4096,
            unit: LengthUnit::Utf16,
        },
        primary: false,
        private: |chat| !chat.is_empty() && !chat.starts_with('-'),
    },
];

#[async_trait]
impl ChannelAdapter for TestMessenger {
    fn provider(&self) -> ChannelProvider {
        ChannelProvider::messenger(self.id)
    }

    fn label(&self) -> (&'static str, &'static str) {
        self.label
    }

    fn owner_variable(&self) -> &'static str {
        self.owner_variable
    }

    fn configured_owner<'a>(&self, config: &'a HubConfig) -> Option<&'a str> {
        config.setting(self.owner_key)
    }

    fn has_home_channel(&self) -> bool {
        self.home_key.is_some()
    }

    fn home_channel(&self, config: &HubConfig) -> Option<String> {
        config.setting(self.home_key?).map(str::to_owned)
    }

    fn takes_payload_home(&self) -> bool {
        self.primary
    }

    fn delivers_through_outbox(&self) -> bool {
        self.primary
    }

    fn attaches_tables(&self) -> bool {
        self.primary
    }

    fn scope_owner(&self, scope: &ConversationScope) -> Option<ScopeOwner> {
        let platform = scope.channel_key.split_once(':')?.0;
        (platform == self.id).then_some(ScopeOwner::LiveTurn)
    }

    fn is_private(&self, chat: &str) -> bool {
        (self.private)(chat)
    }

    fn available(&self) -> bool {
        true
    }

    fn abilities(&self) -> Abilities {
        self.abilities
    }

    async fn send(&self, _: &SessionKey, _: &str) -> Result<Option<PostedMessage>> {
        Ok(None)
    }

    async fn send_part(&self, _: &SessionKey, _: &str, _: Option<Value>) -> SlackSend {
        SlackSend::NotSent
    }

    async fn reply(&self, _: &str, _: &str, _: &str) -> Result<()> {
        Ok(())
    }
}
