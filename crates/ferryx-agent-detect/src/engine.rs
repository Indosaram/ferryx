use std::collections::HashMap;
use std::sync::OnceLock;

use regex::{RegexSet, SetMatches};
use serde::{Deserialize, Serialize};

use super::manifest::{load_manifest_from_str, matcher_needs_lower, CompiledManifest, RuleState};
use super::matcher::CompiledMatcherNode;
use super::region::{Region, RegionView, ScreenInput};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AgentActivity {
    Working,
    Blocked,
    Idle,
}

impl AgentActivity {
    /// The name an agent-state frame carries for this activity.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Working => "working",
            Self::Blocked => "blocked",
            Self::Idle => "idle",
        }
    }

    /// The activity an agent-state frame names, if it names one of these three.
    pub fn from_wire(state: &str) -> Option<Self> {
        match state {
            "working" => Some(Self::Working),
            "blocked" => Some(Self::Blocked),
            "idle" => Some(Self::Idle),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Detection {
    pub state: AgentActivity,
    pub rule_id: String,
    pub manifest_id: String,
}

struct IndexedRule {
    manifest_idx: usize,
    rule_idx: usize,
    priority: i32,
    global_order: usize,
    region_idx: usize,
    needs_lower: bool,
    /// The rule's matcher with every pattern replaced by its index in the region's
    /// [`RegionPatterns`]; `None` when that region has no pattern sets.
    indexed: Option<IndexedNode>,
}

/// A [`CompiledMatcherNode`] whose patterns are indices into its region's [`RegionPatterns`].
struct IndexedNode {
    contains: Vec<usize>,
    regex: Vec<usize>,
    line_regex: Vec<usize>,
    any: Vec<IndexedNode>,
    all: Vec<IndexedNode>,
    not: Vec<IndexedNode>,
}

impl IndexedNode {
    /// [`CompiledMatcherNode::matches`] with every pattern answered from `facts`.
    fn matches(&self, facts: &RegionFacts) -> bool {
        self.contains.iter().all(|&i| facts.literals.matched(i))
            && self.regex.iter().all(|&i| facts.regexes.matched(i))
            && self.line_regex.iter().all(|&i| facts.line_regexes[i])
            && self.all.iter().all(|child| child.matches(facts))
            && (self.any.is_empty() || self.any.iter().any(|child| child.matches(facts)))
            && !self.not.iter().any(|child| child.matches(facts))
    }
}

/// Every distinct pattern the rules of one region use, compiled into one set per kind.
///
/// A classification runs on every screen change of every session. Rule by rule, a screen
/// that no rule matches (any pane without an agent) was scanned once per substring and once
/// per regex of every manifest; with the sets it is scanned once per kind, and the rules are
/// then evaluated from the recorded matches. A set answers "does pattern i match anywhere"
/// exactly as `Regex::is_match` does, so detection is unchanged.
#[derive(Default)]
struct RegionPatterns {
    /// Lowercased `contains` substrings, escaped; run on the lowercased region text.
    literals: Vec<String>,
    regexes: Vec<String>,
    line_regexes: Vec<String>,
}

impl RegionPatterns {
    fn intern(list: &mut Vec<String>, pattern: String) -> usize {
        match list.iter().position(|known| *known == pattern) {
            Some(index) => index,
            None => {
                list.push(pattern);
                list.len() - 1
            }
        }
    }

    fn index(&mut self, node: &CompiledMatcherNode) -> IndexedNode {
        IndexedNode {
            contains: node
                .contains_lower
                .iter()
                .map(|sub| Self::intern(&mut self.literals, regex::escape(sub)))
                .collect(),
            regex: node
                .regex
                .iter()
                .map(|re| Self::intern(&mut self.regexes, re.as_str().to_owned()))
                .collect(),
            line_regex: node
                .line_regex
                .iter()
                .map(|re| Self::intern(&mut self.line_regexes, re.as_str().to_owned()))
                .collect(),
            any: node.any.iter().map(|child| self.index(child)).collect(),
            all: node.all.iter().map(|child| self.index(child)).collect(),
            not: node.not.iter().map(|child| self.index(child)).collect(),
        }
    }

    fn compile(&self) -> Option<RegionSets> {
        Some(RegionSets {
            literals: RegexSet::new(&self.literals).ok()?,
            regexes: RegexSet::new(&self.regexes).ok()?,
            line_regexes: RegexSet::new(&self.line_regexes).ok()?,
        })
    }
}

struct RegionSets {
    literals: RegexSet,
    regexes: RegexSet,
    line_regexes: RegexSet,
}

impl RegionSets {
    fn facts(&self, view: &RegionView<'_>, text_lower: &str) -> RegionFacts {
        let mut line_regexes = vec![false; self.line_regexes.len()];
        if !line_regexes.is_empty() {
            for line in &view.lines {
                for index in self.line_regexes.matches(line).iter() {
                    line_regexes[index] = true;
                }
                if line_regexes.iter().all(|found| *found) {
                    break;
                }
            }
        }
        RegionFacts {
            literals: self.literals.matches(text_lower),
            regexes: self.regexes.matches(&view.text),
            line_regexes,
        }
    }
}

/// Which of a region's patterns match the current screen.
struct RegionFacts {
    literals: SetMatches,
    regexes: SetMatches,
    line_regexes: Vec<bool>,
}

struct CachedRegion<'a> {
    view: RegionView<'a>,
    text_lower: Option<String>,
    facts: Option<RegionFacts>,
}

pub struct DetectionEngine {
    manifests: Vec<CompiledManifest>,
    regions: Vec<Region>,
    /// Per region, its pattern sets; `None` if a set failed to compile (the region's rules
    /// then run their own matchers).
    region_sets: Vec<Option<RegionSets>>,
    /// Flattened rules pre-sorted by `(priority DESC, global_order ASC)` so `detect()`
    /// can return immediately on the first matching rule with identical semantics.
    sorted_rules: Vec<IndexedRule>,
}

impl DetectionEngine {
    pub fn new(manifests: Vec<CompiledManifest>) -> Self {
        let mut region_ids: HashMap<Region, usize> = HashMap::new();
        let mut regions: Vec<Region> = Vec::new();
        let mut patterns: Vec<RegionPatterns> = Vec::new();
        let mut sorted_rules: Vec<IndexedRule> = Vec::new();
        let mut global_order = 0usize;

        for (manifest_idx, manifest) in manifests.iter().enumerate() {
            for (rule_idx, rule) in manifest.rules.iter().enumerate() {
                let region_idx = *region_ids.entry(rule.region.clone()).or_insert_with(|| {
                    let idx = regions.len();
                    regions.push(rule.region.clone());
                    patterns.push(RegionPatterns::default());
                    idx
                });
                sorted_rules.push(IndexedRule {
                    manifest_idx,
                    rule_idx,
                    priority: rule.priority,
                    global_order,
                    region_idx,
                    needs_lower: matcher_needs_lower(&rule.matcher),
                    indexed: Some(patterns[region_idx].index(&rule.matcher)),
                });
                global_order += 1;
            }
        }

        sorted_rules.sort_by(|a, b| {
            b.priority
                .cmp(&a.priority)
                .then_with(|| a.global_order.cmp(&b.global_order))
        });

        let region_sets: Vec<Option<RegionSets>> =
            patterns.iter().map(RegionPatterns::compile).collect();
        for rule in &mut sorted_rules {
            if region_sets[rule.region_idx].is_none() {
                rule.indexed = None;
            }
        }

        Self {
            manifests,
            regions,
            region_sets,
            sorted_rules,
        }
    }

    /// Whether `agent`'s manifest (by id or alias) can recognise its ready input on screen: it has
    /// an idle rule. A quiet screen none of its rules matches is then no evidence that it is ready.
    pub fn knows_ready_input(&self, agent: &str) -> bool {
        self.manifests
            .iter()
            .filter(|manifest| {
                manifest.id == agent || manifest.aliases.iter().any(|alias| alias == agent)
            })
            .any(|manifest| {
                manifest
                    .rules
                    .iter()
                    .any(|rule| rule.state == crate::manifest::RuleState::Idle)
            })
    }

    pub fn detect(
        &self,
        input: &ScreenInput,
        previous: Option<AgentActivity>,
    ) -> Option<Detection> {
        let mut resolved: Vec<Option<CachedRegion<'_>>> = Vec::with_capacity(self.regions.len());
        resolved.resize_with(self.regions.len(), || None);

        for entry in &self.sorted_rules {
            let manifest = &self.manifests[entry.manifest_idx];
            let rule = &manifest.rules[entry.rule_idx];
            let cached = resolved[entry.region_idx].get_or_insert_with(|| CachedRegion {
                view: self.regions[entry.region_idx].resolve(input),
                text_lower: None,
                facts: None,
            });
            let matched = if let (Some(indexed), Some(sets)) =
                (&entry.indexed, &self.region_sets[entry.region_idx])
            {
                let CachedRegion {
                    view,
                    text_lower,
                    facts,
                } = cached;
                let facts = facts.get_or_insert_with(|| {
                    let lower = if !sets.literals.is_empty() {
                        text_lower
                            .get_or_insert_with(|| view.text.to_lowercase())
                            .as_str()
                    } else {
                        ""
                    };
                    sets.facts(view, lower)
                });
                indexed.matches(facts)
            } else if entry.needs_lower {
                let lower = cached
                    .text_lower
                    .get_or_insert_with(|| cached.view.text.to_lowercase());
                rule.matcher.matches(&cached.view, lower)
            } else {
                rule.matcher.matches(&cached.view, "")
            };
            if matched {
                if rule.skip_state_update || rule.state == RuleState::Unknown {
                    return previous.map(|prev| Detection {
                        state: prev,
                        rule_id: rule.id.clone(),
                        manifest_id: manifest.id.clone(),
                    });
                }

                let state = match rule.state {
                    RuleState::Working => AgentActivity::Working,
                    RuleState::Blocked => AgentActivity::Blocked,
                    RuleState::Idle => AgentActivity::Idle,
                    RuleState::Unknown => unreachable!(),
                };

                return Some(Detection {
                    state,
                    rule_id: rule.id.clone(),
                    manifest_id: manifest.id.clone(),
                });
            }
        }

        // No rule matched: HOLD previous state
        previous.map(|prev| Detection {
            state: prev,
            rule_id: String::new(),
            manifest_id: String::new(),
        })
    }
}

#[cfg(test)]
impl DetectionEngine {
    /// `(manifest id, rule id)` of the first rule, in `detect` order, whose own matcher
    /// accepts the screen: what `detect` answered before the pattern sets.
    pub(crate) fn detect_rule_by_rule(&self, input: &ScreenInput) -> Option<(String, String)> {
        self.sorted_rules.iter().find_map(|entry| {
            let manifest = &self.manifests[entry.manifest_idx];
            let rule = &manifest.rules[entry.rule_idx];
            rule.matches(input)
                .then(|| (manifest.id.clone(), rule.id.clone()))
        })
    }

    pub(crate) fn uses_pattern_sets(&self) -> bool {
        self.region_sets.iter().all(Option::is_some)
    }
}

pub static SHIPPED_MANIFESTS: &[&str] = &[
    include_str!("manifests/omo.toml"),
    include_str!("manifests/opencode.toml"),
    include_str!("manifests/codex.toml"),
    include_str!("manifests/claude.toml"),
    // Ported from herdr's embedded corpus 2026-08-28. All manifests are evaluated
    // globally (see agent_detect's lib.rs), so every rule here must identify a STATE
    // specifically enough to be safe outside its own agent's pane.
    include_str!("manifests/antigravity.toml"),
    include_str!("manifests/cline.toml"),
    include_str!("manifests/copilot.toml"),
    include_str!("manifests/cursor.toml"),
    include_str!("manifests/grok.toml"),
    include_str!("manifests/kimi.toml"),
    // Sourced from the GJC (gajae-code) TUI sources 2026-08-31. Same global
    // evaluation contract: every rule carries gjc-exclusive on-screen evidence.
    include_str!("manifests/gjc.toml"),
    // Measured 2026-10-22 (.omo-parity/facts/screens/<agent>/). Same global
    // evaluation contract; omp and pi share senpi chrome with omo, so their rules
    // anchor on agent-only footers and outrank the omo rules they shadow.
    include_str!("manifests/omp.toml"),
    include_str!("manifests/pi.toml"),
    include_str!("manifests/crush.toml"),
    include_str!("manifests/aider.toml"),
    include_str!("manifests/droid.toml"),
];

pub fn default_engine() -> &'static DetectionEngine {
    static ENGINE: OnceLock<DetectionEngine> = OnceLock::new();
    ENGINE.get_or_init(|| {
        let manifests = SHIPPED_MANIFESTS
            .iter()
            .map(|raw| load_manifest_from_str(raw).expect("shipped manifests must be valid"))
            .collect();
        DetectionEngine::new(manifests)
    })
}

#[cfg(test)]
mod ready_input_tests {
    #[test]
    fn only_a_manifest_with_an_idle_rule_knows_its_ready_input() {
        let engine = super::default_engine();
        assert!(engine.knows_ready_input("claude"));
        assert!(engine.knows_ready_input("oh-my-pi"), "by alias");
        assert!(!engine.knows_ready_input("droid"));
        assert!(!engine.knows_ready_input("maho"));
    }
}
