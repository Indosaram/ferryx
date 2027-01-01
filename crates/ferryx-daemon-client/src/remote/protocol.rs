use serde::Deserialize;
use serde::Serialize;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct RemoteTerminalTabInfo {
    #[serde(alias = "tabId")]
    pub id: String,
    #[serde(alias = "tabLabel", alias = "title")]
    pub label: String,
    #[serde(
        default,
        alias = "activity_state",
        alias = "state",
        skip_serializing_if = "Option::is_none"
    )]
    pub activity_state: Option<String>,
    #[serde(default, alias = "agent_type", skip_serializing_if = "Option::is_none")]
    pub agent_type: Option<String>,
    #[serde(
        default,
        alias = "worktree_slug",
        skip_serializing_if = "Option::is_none"
    )]
    pub worktree_slug: Option<String>,
    #[serde(
        default,
        alias = "worktree_label",
        skip_serializing_if = "Option::is_none"
    )]
    pub worktree_label: Option<String>,
    #[serde(default, alias = "session_id", skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// Absent means the desktop did not say. A live registry session is never served as exited.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub running: Option<bool>,
    /// Provider session of an exited agent pane. Same wire shape as a sessions-list row.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_session: Option<crate::daemon::protocol::AgentProviderSession>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteWorktreeAttention {
    pub workspace_id: String,
    pub worktree_slug: Option<String>,
    pub worktree_label: Option<String>,
    pub state: Option<String>,
}

/// One desktop session that waits on the user or finished unseen, in any project.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteSessionAttention {
    pub backend_session_id: String,
    pub workspace_id: String,
    #[serde(default)]
    pub worktree_slug: Option<String>,
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_type: Option<String>,
}

/// One paired device in the owner's grant list: its grant, or none and what it last asked for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteGrantInfo {
    pub device_id: String,
    pub device_name: String,
    pub granted: bool,
    /// A Machine-scope pairing, which has full host access until the owner scopes it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub machine: bool,
    /// Whether the device is limited to what is listed here.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub restricted: bool,
    /// Workspace ids, or `*` for every local pane.
    #[serde(default)]
    pub allowed_workspaces: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_sessions: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_sessions: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested_workspace_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested_session_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct RemoteActiveDesktopSelection {
    #[serde(default)]
    pub attention_inventory: Vec<RemoteWorktreeAttention>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub session_attention: Vec<RemoteSessionAttention>,
    #[serde(default)]
    pub workspace_id: Option<String>,
    #[serde(default)]
    pub worktree_slug: Option<String>,
    #[serde(default)]
    pub worktree_label: Option<String>,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default, alias = "activeTabId")]
    pub tab_id: Option<String>,
    #[serde(default, alias = "tabs")]
    pub terminal_tabs: Vec<RemoteTerminalTabInfo>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RemoteGridCursorVisualStyle {
    Bar,
    Block,
    Underline,
    BlockHollow,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteGridCursor {
    pub x: u16,
    pub y: u16,
    pub visible: bool,
    pub blinking: bool,
    pub wide_tail: bool,
    pub visual_style: RemoteGridCursorVisualStyle,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteGridRun {
    pub text: String,
    pub fg: Option<[u8; 3]>,
    pub bg: Option<[u8; 3]>,
    pub attrs: u8,
    /// Grid columns this run occupies (wide cells count 2). Lets DOM renderers
    /// snap run boundaries to the terminal grid so the cursor overlay aligns
    /// with CJK/Hangul text.
    pub cells: u16,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteGridLine {
    pub index: u16,
    pub runs: Vec<RemoteGridRun>,
    /// The terminal soft-wrapped this row into the next one.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub wrapped: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum RemoteGridFrame {
    #[serde(rename = "grid")]
    Grid {
        cols: u16,
        rows: u16,
        cursor: RemoteGridCursor,
        lines: Vec<RemoteGridLine>,
        /// Whether the application has bracketed paste (DEC 2004) on. Absent from older hosts.
        #[serde(
            rename = "bracketedPaste",
            default,
            skip_serializing_if = "Option::is_none"
        )]
        bracketed_paste: Option<bool>,
        /// The socket that sent this frame answers `search` and `searchJump` controls.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        search: Option<bool>,
    },
    #[serde(rename = "gridDiff")]
    GridDiff {
        cols: u16,
        rows: u16,
        cursor: RemoteGridCursor,
        lines: Vec<RemoteGridLine>,
        /// Whether the application has bracketed paste (DEC 2004) on. Absent from older hosts.
        #[serde(
            rename = "bracketedPaste",
            default,
            skip_serializing_if = "Option::is_none"
        )]
        bracketed_paste: Option<bool>,
        /// The socket that sent this frame answers `search` and `searchJump` controls.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        search: Option<bool>,
    },
}

#[cfg(test)]
mod grid_frame_compat_tests {
    use super::*;

    #[test]
    fn grid_frames_from_older_hosts_parse_without_the_new_fields() {
        let json = r#"{"type":"gridDiff","cols":8,"rows":2,"cursor":{"x":0,"y":0,"visible":true,"blinking":false,"wideTail":false,"visualStyle":"block"},"lines":[{"index":0,"runs":[]}]}"#;
        let frame: RemoteGridFrame = serde_json::from_str(json).expect("older frame");
        let RemoteGridFrame::GridDiff {
            lines,
            bracketed_paste,
            search,
            ..
        } = &frame
        else {
            panic!("expected a diff");
        };
        assert!(!lines[0].wrapped);
        assert_eq!((*bracketed_paste, *search), (None, None));
        let encoded = serde_json::to_string(&frame).expect("encode");
        for absent in ["wrapped", "bracketedPaste", "search"] {
            assert!(!encoded.contains(absent), "{encoded}");
        }
    }
}
