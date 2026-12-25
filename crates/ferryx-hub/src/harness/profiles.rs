//! What a stored profile runs: a harness registered with the host, the supervisor core, or the
//! owner's own command. The mapping from stored kinds and permission modes is data
//! (`profiles.json`), so rows written by earlier builds still load.

use std::collections::HashMap;
use std::sync::LazyLock;

use serde::{Deserialize, Serialize};

use super::PermissionMode;
use crate::error::{HubError, Result};

/// The stored kind of a profile that runs the owner's own command.
const CUSTOM: &str = "custom";

#[derive(Deserialize)]
struct Table {
    kinds: HashMap<String, Kind>,
    /// The preset of each stored permission mode.
    presets: HashMap<String, String>,
    /// What is proven about each harness id for a turn nobody with the owner's rights sent.
    unattended: HashMap<String, Unattended>,
}

/// The limit a harness can be shown to hold on a guest's or a scheduled turn. A preset is
/// named only when the harness enforces it whatever the machine's own settings allow.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Unattended {
    /// Asks the host before every destructive or external tool call.
    asks: Option<String>,
    /// Can neither change anything nor reach outside the machine.
    read_only: Option<String>,
    /// Why neither is proven, as the person reads it.
    reason: Option<String>,
}

/// The permission preset a guest or scheduled turn runs with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnattendedPreset {
    /// Every destructive or external call comes to the host as a question.
    Asks(String),
    /// Nothing that changes anything can run; the person is told so.
    ReadOnly(String),
}

impl Table {
    fn unattended_preset(&self, harness: &str) -> std::result::Result<UnattendedPreset, String> {
        let facts = self.unattended.get(harness);
        if let Some(preset) = facts.and_then(|facts| facts.asks.clone()) {
            return Ok(UnattendedPreset::Asks(preset));
        }
        if let Some(preset) = facts.and_then(|facts| facts.read_only.clone()) {
            return Ok(UnattendedPreset::ReadOnly(preset));
        }
        let reason = facts
            .and_then(|facts| facts.reason.as_deref())
            .unwrap_or("nothing is known about its permission modes");
        Err(format!(
            "the harness {harness} cannot run a restricted turn: {reason}"
        ))
    }
}

/// The preset for a turn without the owner's rights on `harness`, or why it is refused.
pub fn unattended_preset(harness: &str) -> std::result::Result<UnattendedPreset, String> {
    TABLE.unattended_preset(harness)
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Kind {
    #[serde(default)]
    aliases: Vec<String>,
    /// The registered harness id the kind now names.
    harness: Option<String>,
    /// Runs on the configured supervisor core.
    #[serde(default)]
    core: bool,
    byok: Option<Byok>,
    /// Set for a kind no registered harness runs: each turn runs its command once.
    one_shot: Option<OneShot>,
    /// Presets that differ from the table's.
    #[serde(default)]
    presets: HashMap<String, String>,
}

/// The command line of a one-shot kind; a profile's own command and arguments come first.
#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
pub struct OneShot {
    pub command: String,
    pub args: Vec<String>,
    /// Set when the command can report its turn as a structured stream.
    pub output: Option<Output>,
}

/// The formats the one-shot runner reads; a kind without one replies in plain text.
#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Format {
    StreamJson,
}

impl Format {
    fn name(self) -> &'static str {
        match self {
            Self::StreamJson => "stream-json",
        }
    }
}

/// How a command line is asked for its structured format.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Output {
    pub format: Format,
    flag: String,
    /// The flag's plain value, which is switched to the format.
    replaces: String,
    /// A missing flag goes after the first of these arguments, else in front.
    after: Vec<String>,
}

impl Output {
    /// `args` asking for the format, unless they name another one.
    pub fn request(&self, args: &[String]) -> Vec<String> {
        let (flag, name) = (self.flag.as_str(), self.format.name());
        let mut out = Vec::with_capacity(args.len() + 2);
        let mut named = false;
        let mut iter = args.iter();
        while let Some(arg) = iter.next() {
            if arg == flag {
                named = true;
                out.push(arg.clone());
                if let Some(value) = iter.next() {
                    let value = if *value == self.replaces { name } else { value };
                    out.push(value.to_owned());
                }
            } else if let Some(value) = arg.strip_prefix(flag).and_then(|v| v.strip_prefix('=')) {
                named = true;
                if value == self.replaces {
                    out.extend([flag.to_owned(), name.to_owned()]);
                } else {
                    out.push(arg.clone());
                }
            } else {
                out.push(arg.clone());
            }
        }
        if !named {
            let at = out
                .iter()
                .position(|arg| self.after.contains(arg))
                .map_or(0, |at| at + 1);
            out.splice(at..at, [flag.to_owned(), name.to_owned()]);
        }
        out
    }

    /// Whether `args` ask for the format, so stdout has to be parsed.
    pub fn requested(&self, args: &[String]) -> bool {
        let (flag, name) = (self.flag.as_str(), self.format.name());
        args.windows(2).any(|pair| pair[0] == flag && pair[1] == name)
            || args.iter().any(|arg| {
                arg.strip_prefix(flag).and_then(|v| v.strip_prefix('=')) == Some(name)
            })
    }
}

/// The provider key a harness can be handed.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Byok {
    pub provider: String,
    pub env_var: String,
}

static TABLE: LazyLock<Table> = LazyLock::new(|| {
    serde_json::from_str(include_str!("profiles.json")).expect("the shipped profile table parses")
});

/// The entry of a stored kind or of the harness id it maps to.
fn entry(id: &str) -> Option<&'static Kind> {
    TABLE.kinds.get(id).or_else(|| {
        TABLE
            .kinds
            .values()
            .find(|kind| kind.harness.as_deref() == Some(id))
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub enum HarnessKind {
    /// A harness's registered id, or the kind that runs on the supervisor core.
    Registered(String),
    /// An arbitrary command of the owner, run once per turn.
    Custom,
}

impl HarnessKind {
    pub fn as_str(&self) -> &str {
        match self {
            Self::Registered(id) => id,
            Self::Custom => CUSTOM,
        }
    }

    /// Reads a stored or submitted kind; an earlier build's name becomes the harness id.
    pub fn parse(raw: &str) -> Result<Self> {
        let raw = raw.trim().to_ascii_lowercase();
        if raw.is_empty() {
            return Err(HubError::message("harness kind must not be empty"));
        }
        if raw == CUSTOM {
            return Ok(Self::Custom);
        }
        let known = TABLE.kinds.get(&raw).or_else(|| {
            TABLE
                .kinds
                .values()
                .find(|kind| kind.aliases.contains(&raw))
        });
        Ok(Self::Registered(
            known.and_then(|kind| kind.harness.clone()).unwrap_or(raw),
        ))
    }

    /// The kind that runs on the configured supervisor core.
    pub(super) fn core() -> Self {
        let kind = TABLE.kinds.iter().find(|(_, kind)| kind.core);
        Self::Registered(kind.expect("the profile table names the core kind").0.clone())
    }

    /// Whether a turn of this kind runs on the configured supervisor core.
    pub fn is_core(&self) -> bool {
        matches!(self, Self::Registered(id) if entry(id).is_some_and(|kind| kind.core))
    }

    /// The command line of a kind run once per turn; `None` for a kind the host or core runs.
    pub fn one_shot(&self) -> Option<&'static OneShot> {
        entry(self.as_str()).and_then(|kind| kind.one_shot.as_ref())
    }

    /// The preset a registered harness is asked for in `mode`.
    pub fn preset(&self, mode: PermissionMode) -> Option<String> {
        let mode = mode.as_str();
        entry(self.as_str())
            .and_then(|kind| kind.presets.get(mode))
            .or_else(|| TABLE.presets.get(mode))
            .cloned()
    }

    pub(super) fn byok(&self) -> Option<&'static Byok> {
        entry(self.as_str()).and_then(|kind| kind.byok.as_ref())
    }

    pub fn default_byok_env_var(&self) -> Option<&'static str> {
        self.byok().map(|byok| byok.env_var.as_str())
    }
}

impl TryFrom<String> for HarnessKind {
    type Error = HubError;

    fn try_from(raw: String) -> Result<Self> {
        Self::parse(&raw)
    }
}

impl From<HarnessKind> for String {
    fn from(kind: HarnessKind) -> Self {
        kind.as_str().to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_harness_without_a_proven_mode_is_refused() {
        assert!(unattended_preset("never-heard-of-it").is_err());
        for harness in TABLE.unattended.keys() {
            assert!(unattended_preset(harness).is_err(), "{harness}");
        }
    }

    #[test]
    fn a_proven_asking_mode_wins_over_a_read_only_one() {
        let table: Table = serde_json::from_str(
            r#"{"kinds":{},"presets":{},"unattended":{
                "both":{"asks":"a","readOnly":"r"},"reader":{"readOnly":"r"}}}"#,
        )
        .unwrap();
        assert_eq!(
            table.unattended_preset("both"),
            Ok(UnattendedPreset::Asks("a".into()))
        );
        assert_eq!(
            table.unattended_preset("reader"),
            Ok(UnattendedPreset::ReadOnly("r".into()))
        );
    }

    #[test]
    fn stored_kinds_and_modes_load_as_harness_ids_and_presets() {
        let old = HarnessKind::parse("claude-code").unwrap();
        assert_eq!(old, HarnessKind::parse("claude_code").unwrap());
        assert_eq!(old.as_str(), "claude");
        assert_eq!(HarnessKind::parse(old.as_str()).unwrap(), old);
        assert_eq!(
            old.preset(PermissionMode::Supervised).as_deref(),
            Some("read-only")
        );
        assert_eq!(old.default_byok_env_var(), Some("ANTHROPIC_API_KEY"));
        assert!(HarnessKind::parse("mhc").unwrap().is_core());
        assert_eq!(HarnessKind::parse("Custom").unwrap(), HarnessKind::Custom);
        let registered = HarnessKind::parse("my-agent").unwrap();
        assert_eq!(registered.as_str(), "my-agent");
        assert!(!registered.is_core());
    }
}
