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
    /// The act needs the tab visible, and the tab is hidden: a trusted click is hit-tested where
    /// it lands, and a hidden WebView2 controller never answers a capture. Acts that commit on a
    /// hidden tab (CDP `Input.*`, keys, text insertion, a WebView2 press/release) never see this
    /// reason; it exists only where the act provably cannot commit.
    TabHidden,
    /// A trusted input step waited its full time for the tab's UI thread and the UI thread
    /// never picked it up. The step was withdrawn before it ran, so nothing was dispatched and
    /// a retry cannot double the input.
    UiThreadBusy,
    /// A trusted input step was dispatched on the tab's UI thread but did not report back in
    /// time, so whether the page saw it is unknown: observe before retrying.
    InputUnconfirmed,
    /// The operation requires a visible desktop window (focus, native input, tab activation),
    /// and the daemon's browser host is running headless without a desktop window.
    Headless,
}

impl AutomationLimit {
    pub const fn as_token(self) -> &'static str {
        match self {
            Self::FrameUnsupported => "frame_unsupported",
            Self::FrameGrantRequired => "frame_grant_required",
            Self::EngineUpdateRequired => "engine_update_required",
            Self::SystemWebview => "system_webview",
            Self::FrameGone => "frame_gone",
            Self::TabHidden => "tab_hidden",
            Self::UiThreadBusy => "ui_thread_busy",
            Self::InputUnconfirmed => "input_unconfirmed",
            Self::Headless => "headless",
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
            Self::TabHidden => "the tab is hidden; show it first, this act needs it on screen",
            Self::UiThreadBusy => {
                "the tab's UI thread did not take the trusted input in time; nothing was dispatched, retry"
            }
            Self::InputUnconfirmed => {
                "the trusted input was dispatched but the tab did not confirm it in time; observe the page before retrying"
            }
            Self::Headless => {
                "this operation requires a desktop window and cannot run in headless mode"
            }
        }
    }

    /// Whether a request refused with this limit provably did nothing, so it may be retried as
    /// if it had never been sent. Only `input_unconfirmed` answers after its input was
    /// dispatched; every other limit is decided before anything reaches the page.
    pub const fn committed_nothing(self) -> bool {
        !matches!(self, Self::InputUnconfirmed)
    }

    /// Reads a wire token back; an unknown token is `None`, never a guess.
    pub fn from_token(token: &str) -> Option<Self> {
        [
            Self::FrameUnsupported,
            Self::FrameGrantRequired,
            Self::EngineUpdateRequired,
            Self::SystemWebview,
            Self::FrameGone,
            Self::TabHidden,
            Self::UiThreadBusy,
            Self::InputUnconfirmed,
            Self::Headless,
        ]
        .into_iter()
        .find(|limit| limit.as_token() == token)
    }

    /// The limit an `UNSUPPORTED` answer names in its `details.reason`; any other detail (a
    /// free-text reason, an unknown token) is `None`, never a guess.
    pub fn from_details(details: Option<&serde_json::Value>) -> Option<Self> {
        details?.get("reason")?.as_str().and_then(Self::from_token)
    }

    /// `message` with the typed limit of `details` appended, so a surface that prints one line
    /// of text (the CLI, an MCP text block) still names the token a caller matches on.
    pub fn annotate(message: String, details: Option<&serde_json::Value>) -> String {
        match Self::from_details(details) {
            Some(limit) => format!("{message} (reason: {})", limit.as_token()),
            None => message,
        }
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
            AutomationLimit::TabHidden,
            AutomationLimit::UiThreadBusy,
            AutomationLimit::InputUnconfirmed,
            AutomationLimit::Headless,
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

    #[test]
    fn annotate_names_only_a_typed_limit() {
        let typed = serde_json::json!({ "reason": "engine_update_required" });
        assert_eq!(
            AutomationLimit::annotate("Unsupported: old".into(), Some(&typed)),
            "Unsupported: old (reason: engine_update_required)"
        );
        // A free-text or unknown reason, or no details, leaves the message as it is.
        for details in [
            Some(serde_json::json!({ "reason": "the daemon is busy" })),
            Some(serde_json::json!({ "type": "confirm" })),
            None,
        ] {
            assert_eq!(
                AutomationLimit::annotate("m".into(), details.as_ref()),
                "m",
                "{details:?}"
            );
        }
    }
}
