//! Linear-time matchers for the fields of a policy rule.
//!
//! Wildcards use a two-pointer scan instead of a regex, so untrusted policy
//! strings cannot trigger catastrophic backtracking.
use uuid::Uuid;

use super::{PolicyError, PolicyPurposeKind};

/// Linear-time wildcard matcher for `*` and `?`, with no regex engine.
///
/// The pattern is stored as `char`s so matching never re-decodes UTF-8, and the
/// scan keeps a single backtrack point (`star_pi`, `star_vi`). That bound is
/// what makes the worst case `O(pattern * value)` instead of exponential.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Glob {
    pattern: Vec<char>,
}
impl Glob {
    pub(super) fn parse(pattern: &str) -> Result<Self, PolicyError> {
        if pattern.is_empty() {
            return Err(PolicyError::InvalidPolicy("glob cannot be empty".into()));
        }
        let mut chars = pattern.chars().peekable();
        let mut parsed = Vec::with_capacity(pattern.len());
        while let Some(ch) = chars.next() {
            if ch == '*' && chars.peek() == Some(&'*') {
                return Err(PolicyError::InvalidPolicy(
                    "consecutive '*' is not allowed".into(),
                ));
            }
            parsed.push(ch);
        }
        Ok(Self { pattern: parsed })
    }

    pub(super) fn matches(&self, value: &str) -> bool {
        let pat = &self.pattern[..];
        let val: Vec<char> = value.chars().collect();
        let mut pi = 0usize;
        let mut vi = 0usize;
        let mut star_pi: Option<usize> = None;
        let mut star_vi = 0usize;
        while vi < val.len() {
            if pi < pat.len() && (pat[pi] == '?' || pat[pi] == val[vi]) {
                pi += 1;
                vi += 1;
            } else if pi < pat.len() && pat[pi] == '*' {
                star_pi = Some(pi);
                star_vi = vi;
                pi += 1;
            } else if let Some(sp) = star_pi {
                // The last '*' absorbs one more value character and the scan
                // restarts just past it. There is only ever one such point.
                star_vi += 1;
                vi = star_vi;
                pi = sp + 1;
            } else {
                return false;
            }
        }
        while pi < pat.len() && pat[pi] == '*' {
            pi += 1;
        }
        pi == pat.len()
    }
}

/// Item selector: an exact UUID, any matching tag, or `*`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ItemMatcher {
    /// Exact item identifier string.
    Id(Uuid),
    /// Match one tag in the authenticated item payload.
    Tag(String),
    /// Match every item.
    Any,
}
impl ItemMatcher {
    pub(super) fn parse(pattern: &str) -> Result<Self, PolicyError> {
        match pattern {
            "*" => Ok(Self::Any),
            value if value.starts_with("tag:") => {
                let tag = value.trim_start_matches("tag:");
                if tag.is_empty() {
                    return Err(PolicyError::InvalidPolicy("empty tag matcher".into()));
                }
                Ok(Self::Tag(tag.into()))
            }
            value => Uuid::parse_str(value)
                .map(Self::Id)
                .map_err(|_| PolicyError::InvalidPolicy(format!("invalid item matcher: {value}"))),
        }
    }

    pub(super) fn matches(&self, id: Uuid, tags: &[String]) -> bool {
        match self {
            Self::Id(expected) => *expected == id,
            Self::Tag(tag) => tags.iter().any(|value| value == tag),
            Self::Any => true,
        }
    }
}

/// Purpose selector: one purpose kind or `*`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PurposeMatcher {
    /// Match an exec request.
    Exec,
    /// Match an HTTP request.
    Http,
    /// Match a browser fill request.
    Browser,
    /// Match an SSH askpass request.
    Ssh,
    /// Match every purpose.
    Any,
}
impl PurposeMatcher {
    pub(super) fn parse(pattern: &str) -> Result<Self, PolicyError> {
        match pattern {
            "exec" => Ok(Self::Exec),
            "http" => Ok(Self::Http),
            "browser" => Ok(Self::Browser),
            "ssh" => Ok(Self::Ssh),
            "*" => Ok(Self::Any),
            other => Err(PolicyError::InvalidPolicy(format!(
                "invalid purpose: {other}"
            ))),
        }
    }

    pub(super) fn matches(self, kind: PolicyPurposeKind) -> bool {
        match self {
            Self::Exec => kind == PolicyPurposeKind::Exec,
            Self::Http => kind == PolicyPurposeKind::Http,
            Self::Browser => kind == PolicyPurposeKind::Browser,
            Self::Ssh => kind == PolicyPurposeKind::Ssh,
            Self::Any => true,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;

    fn glob(pattern: &str) -> Glob {
        Glob::parse(pattern).expect("glob parses")
    }

    #[test]
    fn glob_matches_every_trailing_star_shape() {
        for (pattern, value) in [
            ("*", ""),
            ("agent*", "agent"),
            ("claude*", "claude"),
            ("a*", "a"),
        ] {
            assert!(glob(pattern).matches(value), "{pattern:?} vs {value:?}");
        }
    }

    #[test]
    fn glob_matches_star_shapes_that_need_backtracking() {
        for (pattern, value) in [
            ("*a", "aa"),
            ("?*", "x"),
            ("a*b", "ab"),
            ("a*b", "axxxb"),
            ("*a*b*", "xxayybzz"),
        ] {
            assert!(glob(pattern).matches(value), "{pattern:?} vs {value:?}");
        }
    }

    #[test]
    fn glob_rejects_values_the_pattern_cannot_cover() {
        for (pattern, value) in [("?*", ""), ("a*b", "axxxc"), ("host-?", "host-12")] {
            assert!(!glob(pattern).matches(value), "{pattern:?} vs {value:?}");
        }
    }

    #[test]
    fn glob_counts_unicode_scalars_not_bytes() {
        assert!(glob("ferryx:ws1:*").matches("ferryx:ws1:session"));
        assert!(glob("?").matches("\u{f6}"));
        assert!(glob("x*y").matches("x\u{1f600}y"));
        assert!(!glob("??").matches("\u{f6}"));
    }

    #[test]
    fn glob_rejects_consecutive_stars() {
        assert!(Glob::parse("a**b").is_err());
        assert!(Glob::parse("**").is_err());
        assert!(Glob::parse("").is_err());
    }

    /// A backtracking matcher explodes on a near-miss like this; the two-pointer
    /// scan stays polynomial. The elapsed bound is a hang detector, not a budget.
    #[test]
    fn glob_finishes_on_a_pathological_star_pattern() {
        let pattern = format!("{}b", "a*".repeat(41));
        assert_eq!(pattern.chars().filter(|ch| *ch == '*').count(), 41);
        let compiled = glob(&pattern);
        let value = "a".repeat(20_000);

        let started = Instant::now();
        let with_tail = compiled.matches(&format!("{value}b"));
        let without_tail = compiled.matches(&value);
        let elapsed = started.elapsed();

        assert!(
            with_tail,
            "the final star absorbs the remaining a's before 'b'"
        );
        assert!(
            !without_tail,
            "the pattern ends in a literal 'b', so a value without one must miss"
        );
        assert!(!compiled.matches(&"a".repeat(41)), "too short to match");
        assert!(
            elapsed < Duration::from_secs(5),
            "pathological glob took {elapsed:?}; the scan is not bounded"
        );
    }
}
