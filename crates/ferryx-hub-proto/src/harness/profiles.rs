//! What a stored profile runs: a harness registered with the host, the supervisor core, or the
//! owner's own command. The mapping from stored kinds and permission modes is data
//! (`profiles.json`), so rows written by earlier builds still load.

use std::collections::HashMap;
use std::sync::LazyLock;

use serde::{Deserialize, Serialize};

use super::PermissionMode;
use crate::ProtoError;

/// The stored kind of a profile that runs the owner's own command.
const CUSTOM: &str = "custom";

#[derive(Deserialize)]
struct Table {
    kinds: HashMap<String, Kind>,
    /// The preset of each stored permission mode.
    presets: HashMap<String, String>,
    /// What is proven about each harness id for a turn nobody with the owner's rights sent.
    unattended: HashMap<String, Unattended>,
    /// Harness ids whose driver names a model of its own when none is asked for, but runs the one
    /// the user configured in the harness when it is given an empty name.
    #[serde(rename = "configuredModel")]
    configured_model: Vec<String>,
    /// How the model names of a harness that lists none begin.
    #[serde(rename = "unlistedModels")]
    unlisted_models: HashMap<String, Vec<String>>,
    /// The pane agent each harness id of the earlier agent host now runs as.
    #[serde(rename = "paneAgents")]
    pane_agents: HashMap<String, String>,
    /// The harness id the earlier agent host knows a pane agent by, where it differs.
    #[serde(rename = "hostHarnesses")]
    host_harnesses: HashMap<String, String>,
}

/// The presets under which a harness keeps its own asking policy and has everything it still
/// asks declined: what a turn without the owner's rights may run with.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Unattended {
    /// Local reads and writes run; destructive or external steps are declined.
    auto: Option<String>,
    /// Nothing that changes anything is approved.
    read_only: Option<String>,
    /// Why neither is proven, as the person reads it.
    reason: Option<String>,
    /// How a turn is limited to named tools; absent where no flag is verified to do it.
    tools: Option<ToolFlag>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ToolFlag {
    /// Takes the allowed names as one comma-separated argument.
    flag: String,
    names: Vec<String>,
}

/// Who a turn without the owner's rights runs for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unattendee {
    /// Somebody else's message: read-only.
    Guest,
    /// A job the owner wrote: `auto` where proven, else read-only.
    Job,
}

impl Table {
    fn unattended_preset(
        &self,
        harness: &str,
        who: Unattendee,
    ) -> std::result::Result<&str, String> {
        let facts = self.unattended.get(harness);
        let auto = match who {
            Unattendee::Job => facts.and_then(|facts| facts.auto.as_deref()),
            Unattendee::Guest => None,
        };
        auto.or_else(|| facts.and_then(|facts| facts.read_only.as_deref()))
            .ok_or_else(|| {
                let reason = facts
                    .and_then(|facts| facts.reason.as_deref())
                    .unwrap_or("nothing is known about its permission modes");
                format!("the harness {harness} cannot run a restricted turn: {reason}")
            })
    }
}

/// The preset for a turn without the owner's rights on `harness`, or why it is refused.
pub fn unattended_preset(
    harness: &str,
    who: Unattendee,
) -> std::result::Result<&'static str, String> {
    TABLE.unattended_preset(harness, who)
}

/// The pane agent id `harness` names. Requests, limits and saved choices written for the earlier
/// agent host hold its harness ids (`claude-acp`, `omo-compatible`); each is read as the agent
/// that runs in a pane now. An id that is already an agent's is returned as it is.
pub fn pane_agent(harness: &str) -> String {
    let harness = harness.trim();
    TABLE
        .pane_agents
        .get(harness)
        .cloned()
        .unwrap_or_else(|| harness.to_owned())
}

/// The harness id the earlier agent host knew the pane agent `agent` by, which the owner's saved
/// programs and scripted jobs still use: the inverse of [`pane_agent`] where they differ.
pub fn host_harness(agent: &str) -> String {
    let agent = agent.trim();
    TABLE
        .host_harnesses
        .get(agent)
        .cloned()
        .unwrap_or_else(|| agent.to_owned())
}

/// Whether `harness`, which lists the models `listed`, is known to take `model`.
pub fn takes_model(harness: &str, listed: &[String], model: &str) -> bool {
    if !listed.is_empty() {
        return listed.iter().any(|name| name == model);
    }
    TABLE
        .unlisted_models
        .get(harness)
        .is_some_and(|starts| starts.iter().any(|start| model.starts_with(start)))
}

/// Whether an empty model name makes `harness` run the model its own settings name.
pub fn runs_configured_model(harness: &str) -> bool {
    TABLE.configured_model.iter().any(|id| id == harness)
}

/// The harness arguments that limit a turn to `toolsets` (none for an empty list), or why the
/// limit cannot be applied: a turn never runs with more tools than it was given.
pub fn tool_args(harness: &str, toolsets: &[String]) -> std::result::Result<Vec<String>, String> {
    if toolsets.is_empty() {
        return Ok(Vec::new());
    }
    let tools = TABLE
        .unattended
        .get(harness)
        .and_then(|facts| facts.tools.as_ref())
        .ok_or_else(|| format!("the harness {harness} cannot be limited to a toolset"))?;
    let unknown: Vec<&str> = toolsets
        .iter()
        .filter(|name| !tools.names.contains(name))
        .map(String::as_str)
        .collect();
    if !unknown.is_empty() {
        return Err(format!(
            "the harness {harness} has no tool named {} (it has: {})",
            unknown.join(", "),
            tools.names.join(", ")
        ));
    }
    Ok(vec![tools.flag.clone(), toolsets.join(",")])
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
        args.windows(2)
            .any(|pair| pair[0] == flag && pair[1] == name)
            || args
                .iter()
                .any(|arg| arg.strip_prefix(flag).and_then(|v| v.strip_prefix('=')) == Some(name))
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
    pub fn parse(raw: &str) -> Result<Self, ProtoError> {
        let raw = raw.trim().to_ascii_lowercase();
        if raw.is_empty() {
            return Err(ProtoError::message("harness kind must not be empty"));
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
    pub fn core() -> Self {
        let kind = TABLE.kinds.iter().find(|(_, kind)| kind.core);
        Self::Registered(
            kind.expect("the profile table names the core kind")
                .0
                .clone(),
        )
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

    pub fn byok(&self) -> Option<&'static Byok> {
        entry(self.as_str()).and_then(|kind| kind.byok.as_ref())
    }

    pub fn default_byok_env_var(&self) -> Option<&'static str> {
        self.byok().map(|byok| byok.env_var.as_str())
    }
}

impl TryFrom<String> for HarnessKind {
    type Error = ProtoError;

    fn try_from(raw: String) -> Result<Self, ProtoError> {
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
    fn an_earlier_harness_id_reads_as_the_pane_agent_it_runs_as() {
        for (harness, agent) in [
            ("claude-acp", "claude"),
            ("omo-compatible", "maho"),
            ("codex-app", "codex"),
            ("agy-acp", "antigravity"),
            (" claude ", "claude"),
            ("maho", "maho"),
            ("opencode", "opencode"),
        ] {
            assert_eq!(pane_agent(harness), agent, "{harness}");
        }
        // A job saved on the earlier id runs under the same permission facts as before.
        for who in [Unattendee::Guest, Unattendee::Job] {
            assert_eq!(
                unattended_preset(&pane_agent("omo-compatible"), who),
                unattended_preset("omo-compatible", who)
            );
        }
        let read = ["read".to_owned()];
        assert_eq!(
            tool_args(&pane_agent("omo-compatible"), &read),
            tool_args("omo-compatible", &read)
        );
        // The earlier host is handed back the id it knows.
        for harness in ["omo-compatible", "agy", "claude", "codex", "omp"] {
            assert_eq!(host_harness(&pane_agent(harness)), harness, "{harness}");
        }
    }

    #[test]
    fn a_harness_without_a_proven_mode_is_refused() {
        for harness in ["never-heard-of-it", "codex"] {
            assert!(unattended_preset(harness, Unattendee::Guest).is_err());
            assert!(unattended_preset(harness, Unattendee::Job).is_err());
        }
    }

    #[test]
    fn a_model_goes_only_to_a_harness_known_to_take_it() {
        let listed = ["gemini-4-neon-high".to_owned()];
        assert!(takes_model("agy", &listed, "gemini-4-neon-high"));
        assert!(!takes_model("agy", &listed, "claude-opus-5-5"));
        assert!(takes_model("claude", &[], "claude-opus-5-5"));
        assert!(!takes_model("claude", &[], "gpt-6-astra"));
        assert!(!takes_model("cline", &[], "claude-opus-5-5"));
    }

    #[test]
    fn a_guest_is_read_only_where_a_job_may_write() {
        assert_eq!(
            unattended_preset("claude", Unattendee::Guest),
            Ok("read-only")
        );
        assert_eq!(unattended_preset("claude", Unattendee::Job), Ok("auto"));
    }

    #[test]
    fn a_toolset_is_passed_only_where_it_can_be_enforced() {
        let read = ["read".to_owned()];
        assert_eq!(
            tool_args("omo-compatible", &read),
            Ok(vec!["--tools".to_owned(), "read".to_owned()])
        );
        assert!(tool_args("claude", &read).is_err());
        assert!(tool_args("omo-compatible", &["terminal".to_owned()]).is_err());
        assert_eq!(tool_args("claude", &[]), Ok(Vec::new()));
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
