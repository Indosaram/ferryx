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
    pub model_flag: Option<String>,
    /// Flags per stored permission mode.
    pub permission_flags: HashMap<String, Vec<String>>,
}

impl OneShot {
    /// `args` (the table's when empty) with the model and permission flags they do not set.
    pub fn args(&self, args: &[String], model: Option<&str>, mode: PermissionMode) -> Vec<String> {
        let mut out = if args.is_empty() {
            self.args.clone()
        } else {
            args.to_vec()
        };
        let sets = |out: &[String], flag: &str| out.iter().any(|arg| arg.split('=').next() == Some(flag));
        if let (Some(flag), Some(model)) = (&self.model_flag, model) {
            if !sets(&out, flag) && !out.iter().any(|arg| arg.contains("{model}")) {
                out.extend([flag.clone(), model.to_owned()]);
            }
        }
        for flag in self.permission_flags.get(mode.as_str()).into_iter().flatten() {
            if !sets(&out, flag) {
                out.push(flag.clone());
            }
        }
        out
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
