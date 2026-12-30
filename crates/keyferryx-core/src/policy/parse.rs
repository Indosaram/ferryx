//! Strict TOML schema, validation and duration parsing for policy rules.
use std::time::Duration;

use serde::Deserialize;

use super::matcher::{Glob, ItemMatcher, PurposeMatcher};
use super::{Policy, PolicyError, Rule, RuleAction, DEFAULT_TTL, MAX_TTL};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct PolicyDocument {
    #[serde(default)]
    pub(super) rule: Vec<RuleDocument>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RuleDocument {
    #[serde(rename = "match")]
    pub(super) match_: MatchDocument,
    pub(super) action: RuleAction,
    pub(super) ttl: Option<String>,
    pub(super) max_uses: Option<u32>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct MatchDocument {
    pub(super) principal: String,
    pub(super) machine: String,
    pub(super) item: String,
    pub(super) purpose: String,
}

pub(super) fn parse_policy(toml: &str) -> Result<Policy, PolicyError> {
    let document: PolicyDocument =
        toml::from_str(toml).map_err(|error| PolicyError::InvalidPolicy(error.to_string()))?;
    let rules = document
        .rule
        .into_iter()
        .map(parse_rule)
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Policy::new(rules))
}

fn parse_rule(document: RuleDocument) -> Result<Rule, PolicyError> {
    let ttl = match document.ttl {
        Some(ttl) => parse_duration(&ttl)?,
        None => DEFAULT_TTL,
    };
    if ttl.is_zero() || ttl > MAX_TTL {
        return Err(PolicyError::InvalidPolicy(format!(
            "ttl must be in 1s..=24h: {ttl:?}"
        )));
    }
    let max_uses = document.max_uses.unwrap_or(super::DEFAULT_MAX_USES);
    if max_uses == 0 {
        return Err(PolicyError::InvalidPolicy("max_uses must be >= 1".into()));
    }
    Ok(Rule {
        principal: Glob::parse(&document.match_.principal)?,
        machine: Glob::parse(&document.match_.machine)?,
        item: ItemMatcher::parse(&document.match_.item)?,
        purpose: PurposeMatcher::parse(&document.match_.purpose)?,
        action: document.action,
        ttl,
        max_uses,
    })
}

fn parse_duration(raw: &str) -> Result<Duration, PolicyError> {
    let invalid = || PolicyError::InvalidPolicy(format!("invalid duration: {raw}"));
    let mut number = String::new();
    for ch in raw.chars() {
        if ch.is_ascii_digit() {
            number.push(ch);
        } else {
            break;
        }
    }
    let suffix = raw.get(number.len()..).ok_or_else(invalid)?;
    let amount: u64 = number.parse().map_err(|_| invalid())?;
    let seconds = match suffix {
        "s" => amount,
        "m" => amount.checked_mul(60).ok_or_else(invalid)?,
        "h" => amount.checked_mul(3_600).ok_or_else(invalid)?,
        _ => return Err(invalid()),
    };
    Ok(Duration::from_secs(seconds))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duration_parser_accepts_supported_units_and_boundaries() {
        assert_eq!(
            parse_duration("90s").expect("seconds parse"),
            Duration::from_secs(90)
        );
        assert_eq!(
            parse_duration("2m").expect("minutes parse"),
            Duration::from_secs(120)
        );
        assert_eq!(parse_duration("24h").expect("hours parse"), MAX_TTL);
        assert!(parse_duration("1d").is_err());
    }
}
