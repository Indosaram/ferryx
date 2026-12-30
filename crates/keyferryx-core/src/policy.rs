//! Signed, fail-closed allow/ask/deny policy.
//!
//! Rules are loaded from a signed envelope in `meta.policy`; any malformed or
//! unverifiable blob degrades to an empty policy, so no rule can ever allow an
//! access after integrity damage. The interpreter invariant is enforced here:
//! `allow` never survives `is_interpreter_exec`.
use std::{fmt, time::Duration};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub use self::matcher::{Glob, ItemMatcher, PurposeMatcher};
pub use self::persistence::{apply_policy_toml, load_policy, load_policy_with_min_revision};
use crate::store::StoreError;

#[path = "policy/matcher.rs"]
mod matcher;
#[path = "policy/parse.rs"]
mod parse;
#[path = "policy/persistence.rs"]
mod persistence;

/// Default authorization window for one decision.
pub const DEFAULT_TTL: Duration = Duration::from_secs(3600);
/// Longest authorization window accepted from policy.
pub const MAX_TTL: Duration = Duration::from_secs(86_400);
/// Default number of uses for one decision.
pub const DEFAULT_MAX_USES: u32 = 10;

/// Purpose kinds a policy rule can match.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PolicyPurposeKind {
    /// Run a pinned program.
    Exec,
    /// Inject a secret into one HTTP header.
    Http,
    /// Fill one browser origin.
    Browser,
    /// Supply an SSH password.
    Ssh,
}

/// State needed to evaluate one authorization request.
#[derive(Debug)]
pub struct PolicyRequest {
    /// Broker-assigned principal, never agent-declared.
    pub principal: String,
    /// Machine identifier bound to the lease.
    pub machine: String,
    /// Item whose value the caller wants to use.
    pub item_id: Uuid,
    /// Encrypted item tags, available for `tag:` matchers.
    pub item_tags: Vec<String>,
    /// Operation the caller wants to perform.
    pub purpose_kind: PolicyPurposeKind,
    /// True when the target program is a shell or interpreter.
    pub is_interpreter_exec: bool,
}

/// Why an authorization request ended in `Ask`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AskReason {
    /// No rule matched the request; new items default to asking.
    NoMatchingRule,
    /// A matching `allow` was downgraded because an interpreter needs approval.
    InterpreterRequiresApproval,
    /// A matching `allow` was downgraded because the host could not verify the caller.
    UnverifiedCaller,
}

/// Outcome of one policy evaluation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PolicyDecision {
    /// The rule allows the operation for a bounded window and use count.
    Allow {
        /// Lifetime of the resulting approval.
        ttl: Duration,
        /// Maximum successful uses of the resulting approval.
        max_uses: u32,
    },
    /// The broker must ask the human owner before proceeding.
    Ask {
        /// Why approval is required.
        reason: AskReason,
        /// Suggested lifetime for the approval.
        ttl: Duration,
        /// Suggested use count for the approval.
        max_uses: u32,
    },
    /// The rule explicitly denies the operation.
    Deny {
        /// Machine-readable denial reason.
        reason: String,
    },
}

/// Inputs to one authorization request, grouped so evaluation stays small.
#[derive(Debug)]
pub struct EvaluationInput<'a> {
    /// Broker-assigned principal.
    pub principal: &'a str,
    /// Machine identifier.
    pub machine: &'a str,
    /// Item identifier.
    pub item_id: Uuid,
    /// Item tags.
    pub item_tags: &'a [String],
    /// Requested purpose.
    pub purpose_kind: PolicyPurposeKind,
    /// Whether exec targets an interpreter.
    pub is_interpreter_exec: bool,
}

/// Evaluates validated rules. The engine borrows its policy.
#[derive(Debug)]
pub struct PolicyEngine<'a> {
    policy: &'a Policy,
}
impl<'a> PolicyEngine<'a> {
    /// Creates an engine over an already-validated policy.
    #[must_use]
    pub const fn new(policy: &'a Policy) -> Self {
        Self { policy }
    }

    /// Evaluates a request with an already-borrowed request value.
    #[must_use]
    pub fn evaluate(&self, req: &PolicyRequest) -> PolicyDecision {
        self.evaluate_input(&EvaluationInput {
            principal: &req.principal,
            machine: &req.machine,
            item_id: req.item_id,
            item_tags: &req.item_tags,
            purpose_kind: req.purpose_kind,
            is_interpreter_exec: req.is_interpreter_exec,
        })
    }

    /// Evaluates borrowed inputs without requiring an owned request.
    #[must_use]
    pub fn evaluate_input(&self, input: &EvaluationInput<'_>) -> PolicyDecision {
        for rule in self.policy.rules() {
            if !rule.matches(input) {
                continue;
            }
            return rule.decision(input.is_interpreter_exec);
        }
        PolicyDecision::Ask {
            reason: AskReason::NoMatchingRule,
            ttl: DEFAULT_TTL,
            max_uses: DEFAULT_MAX_USES,
        }
    }
}

/// A validated, ordered set of policy rules.
#[derive(Clone, Debug)]
pub struct Policy {
    rules: Vec<Rule>,
}
impl Policy {
    pub(super) fn new(rules: Vec<Rule>) -> Self {
        Self { rules }
    }

    pub(super) fn empty() -> Self {
        Self { rules: Vec::new() }
    }

    /// Parses and validates TOML, rejecting unknown fields and invalid limits.
    ///
    /// # Errors
    /// Returns [`PolicyError::InvalidPolicy`] for any syntax, schema or limit violation.
    pub fn from_toml(toml: &str) -> Result<Self, PolicyError> {
        parse::parse_policy(toml)
    }

    /// Number of rules in evaluation order.
    #[must_use]
    pub fn rule_count(&self) -> usize {
        self.rules.len()
    }

    /// Borrows the ordered rules.
    #[must_use]
    pub fn rules(&self) -> &[Rule] {
        &self.rules
    }
}

/// One validated authorization rule.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Rule {
    /// Principal glob.
    pub principal: Glob,
    /// Machine glob.
    pub machine: Glob,
    /// Item matcher.
    pub item: ItemMatcher,
    /// Purpose matcher.
    pub purpose: PurposeMatcher,
    /// Rule action.
    pub action: RuleAction,
    /// Lifetime granted by this rule.
    pub ttl: Duration,
    /// Use count granted by this rule.
    pub max_uses: u32,
}
impl Rule {
    fn matches(&self, input: &EvaluationInput<'_>) -> bool {
        self.principal.matches(input.principal)
            && self.machine.matches(input.machine)
            && self.item.matches(input.item_id, input.item_tags)
            && self.purpose.matches(input.purpose_kind)
    }

    fn decision(&self, is_interpreter_exec: bool) -> PolicyDecision {
        match self.action {
            RuleAction::Allow if is_interpreter_exec => PolicyDecision::Ask {
                reason: AskReason::InterpreterRequiresApproval,
                ttl: DEFAULT_TTL,
                max_uses: DEFAULT_MAX_USES,
            },
            RuleAction::Allow => PolicyDecision::Allow {
                ttl: self.ttl,
                max_uses: self.max_uses,
            },
            RuleAction::Ask => PolicyDecision::Ask {
                reason: AskReason::NoMatchingRule,
                ttl: self.ttl,
                max_uses: self.max_uses,
            },
            RuleAction::Deny => PolicyDecision::Deny {
                reason: "matched rule denied".into(),
            },
        }
    }
}

/// Rule action, parsed from strict lowercase strings.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RuleAction {
    /// Allow the operation, subject to the interpreter guard.
    Allow,
    /// Ask the owner before proceeding.
    Ask,
    /// Deny the operation.
    Deny,
}

/// Failure to validate or apply a policy.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum PolicyError {
    /// Invalid TOML, unknown field, or rule constraint violation.
    #[error("invalid policy: {0}")]
    InvalidPolicy(String),
    /// Envelope serialization or signature generation failed.
    #[error("policy envelope error: {0}")]
    Envelope(String),
    /// The store could not be read or written.
    #[error(transparent)]
    Store(#[from] StoreError),
}

/// Reason a stored policy failed verification; never includes policy bytes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum PolicyIntegrityEvent {
    /// The stored bytes are not a valid envelope, or the floor row is damaged.
    MalformedEnvelope,
    /// The Ed25519 signature did not verify over the versioned preimage.
    BadSignature,
    /// The signed TOML failed schema or limit validation.
    InvalidPolicy,
    /// The envelope revision is below the anti-rollback floor.
    Rollback {
        /// Revision found in the stored envelope.
        found: u64,
        /// Lowest revision this broker was willing to accept.
        expected_min: u64,
    },
}

impl fmt::Display for PolicyIntegrityEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MalformedEnvelope => f.write_str("malformed_envelope"),
            Self::BadSignature => f.write_str("bad_signature"),
            Self::InvalidPolicy => f.write_str("invalid_policy"),
            Self::Rollback { .. } => f.write_str("rollback"),
        }
    }
}
