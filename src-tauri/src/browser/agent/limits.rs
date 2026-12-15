//! Typed reasons an automation request cannot run on this tab, engine or frame.
//!
//! Each reason has one wire token ([`AutomationLimit::as_token`]), reported as the `reason` of an
//! `UNSUPPORTED` error and of a frame an observe could not enter. Callers match the token or the
//! enum, never the message text.

use serde::{Serialize, Serializer};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AutomationLimit {
    /// A cross-origin frame this engine cannot run agent scripts in: a system webview has no
    /// public API to evaluate in another origin's frame (see `docs/browser/OS_WEBVIEW_LIMITS.md`).
    FrameUnsupported,
    /// The frame's own origin has no grant of the scope the request needs. Each frame's origin
    /// is checked on its own; the tab's grant never covers an embedded origin.
    FrameGrantRequired,
    /// The tool needs a Chromium engine feature (child DevTools sessions or forwarded events)
    /// that the installed engine build predates.
    EngineUpdateRequired,
    /// The tool runs only on Chromium engine tabs; the system webview has no equivalent.
    SystemWebview,
    /// The frame went away (navigated or detached) between the observe and this request.
    FrameGone,
}

impl AutomationLimit {
    pub const fn as_token(self) -> &'static str {
        match self {
            Self::FrameUnsupported => "frame_unsupported",
            Self::FrameGrantRequired => "frame_grant_required",
            Self::EngineUpdateRequired => "engine_update_required",
            Self::SystemWebview => "system_webview",
            Self::FrameGone => "frame_gone",
        }
    }

    pub const fn message(self) -> &'static str {
        match self {
            Self::FrameUnsupported => "this engine cannot run agent scripts in a cross-origin frame",
            Self::FrameGrantRequired => {
                "the frame's origin has no grant for this scope; request one for that origin"
            }
            Self::EngineUpdateRequired => {
                "the installed Chromium engine predates this tool; update the engine in Settings > Browser"
            }
            Self::SystemWebview => {
                "this tool needs a Chromium engine tab; the system webview has no equivalent"
            }
            Self::FrameGone => "the frame was navigated or removed since the observe; observe again",
        }
    }

    /// Reads a wire token back; an unknown token is `None`, never a guess.
    pub fn from_token(token: &str) -> Option<Self> {
        [
            Self::FrameUnsupported,
            Self::FrameGrantRequired,
            Self::EngineUpdateRequired,
            Self::SystemWebview,
            Self::FrameGone,
        ]
        .into_iter()
        .find(|limit| limit.as_token() == token)
    }
}

impl std::fmt::Display for AutomationLimit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message())
    }
}

impl Serialize for AutomationLimit {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_token())
    }
}

impl<'de> serde::Deserialize<'de> for AutomationLimit {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let token = String::deserialize(deserializer)?;
        Self::from_token(&token)
            .ok_or_else(|| serde::de::Error::custom(format!("unknown automation limit `{token}`")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_round_trip_and_unknown_tokens_are_refused() {
        for limit in [
            AutomationLimit::FrameUnsupported,
            AutomationLimit::FrameGrantRequired,
            AutomationLimit::EngineUpdateRequired,
            AutomationLimit::SystemWebview,
            AutomationLimit::FrameGone,
        ] {
            assert_eq!(AutomationLimit::from_token(limit.as_token()), Some(limit));
            let json = serde_json::to_value(limit).unwrap();
            assert_eq!(json, limit.as_token());
            assert_eq!(
                serde_json::from_value::<AutomationLimit>(json).unwrap(),
                limit
            );
        }
        assert_eq!(AutomationLimit::from_token("frame"), None);
        assert!(serde_json::from_str::<AutomationLimit>("\"nope\"").is_err());
    }
}
