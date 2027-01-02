//! The worker backends the hub drives and what each one supports.
use serde::Serialize;

/// What the hub can do with a backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Capabilities {
    /// The worker can call hub tools (`lane_report`) from its own authenticated connection.
    pub hub_tools: bool,
    /// The hub reads a trustworthy idle/working state for it.
    pub idle_working: bool,
    /// The hub can hold it and read the hold back.
    pub hold: bool,
    /// A typed agent event stream exists for it (mhc RPC, or the Ferryx hook/agent-state
    /// ingress). Screen text never grants this capability.
    pub typed_events: bool,
}

/// The worker backend of a lane, as far as the hub can tell.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Backend {
    /// A local Ferryx pane running mhc.
    MhcPane,
    /// A local Ferryx pane running Claude Code.
    Claude,
    /// A local Ferryx pane running Codex.
    Codex,
    /// A coding agent pane (mhc, Claude Code or Codex) on a paired host.
    PairedHost,
    /// The mhc engine's native goal (supervisor `mhc` binding).
    MhcEngine,
    Unknown,
}

impl Backend {
    /// The capability matrix. Panes are held by the hub-loop fence (an open pause block:
    /// no hub instruction reaches a held lane) plus a stop of the running turn on the pane's host; the
    /// mhc engine's native goal has no confirmed hold (`hold::confirm` reports
    /// `HOLD_UNCONFIRMED`). A paired host pane's state is the host's typed provider events the
    /// fleet listing forwards (`stateSource: provider` with an event sequence), never its screen.
    pub const fn capabilities(self) -> Capabilities {
        match self {
            // Local panes are typed-event sources: mhc RPC events, and the existing Ferryx
            // agent hook / agent-state Observation ingress for claude and codex. Sequence gaps
            // still downgrade a reading to Unknown until a snapshot resyncs it.
            Self::MhcPane | Self::Claude | Self::Codex => Capabilities {
                hub_tools: true,
                idle_working: true,
                hold: true,
                typed_events: true,
            },
            // Its worker reports reach the hub as forwarded typed observations, not as hub
            // tool calls from its own connection.
            Self::PairedHost => Capabilities {
                hub_tools: false,
                idle_working: true,
                hold: true,
                typed_events: true,
            },
            Self::MhcEngine | Self::Unknown => Capabilities {
                hub_tools: false,
                idle_working: false,
                hold: false,
                typed_events: false,
            },
        }
    }

    /// Reminders, stall alerts and ceiling holds apply only here. A backend without typed
    /// events is observe-only even when a pane happens to show a readable screen.
    pub const fn active(self) -> bool {
        let caps = self.capabilities();
        caps.idle_working && caps.hold && caps.typed_events
    }

    /// Whether this backend may take supervisor state from typed agent events at all.
    pub const fn typed_events(self) -> bool {
        self.capabilities().typed_events
    }

    /// What is typed into a pane of this agent to run its failed or stopped turn again. Every one
    /// of them starts a new turn on a plain message; `None` is an agent nothing is known about.
    pub const fn resume_text(self) -> Option<&'static str> {
        match self {
            Self::MhcPane | Self::Claude | Self::Codex => Some("continue"),
            Self::PairedHost | Self::MhcEngine | Self::Unknown => None,
        }
    }

    /// The backend of a pane from its fleet `agent` and host. A paired host pane running no
    /// known coding agent is [`Self::Unknown`], as a local one is.
    pub fn of_pane(agent: &str, local: bool) -> Self {
        let backend = match agent.trim().to_ascii_lowercase().as_str() {
            // `omo` and `pi` are what a pane on the same engine reports when mhc's ownership of
            // it was not proven.
            "mhc" | "maho" | "omo" | "pi" | "omp" => Self::MhcPane,
            "claude" | "claude-code" => Self::Claude,
            "codex" => Self::Codex,
            _ => return Self::Unknown,
        };
        if local {
            backend
        } else {
            Self::PairedHost
        }
    }

    pub fn parse(raw: &str) -> Self {
        match raw {
            "mhc_pane" => Self::MhcPane,
            "claude" => Self::Claude,
            "codex" => Self::Codex,
            "paired_host" => Self::PairedHost,
            "mhc_engine" => Self::MhcEngine,
            _ => Self::Unknown,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::MhcPane => "mhc_pane",
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::PairedHost => "paired_host",
            Self::MhcEngine => "mhc_engine",
            Self::Unknown => "unknown",
        }
    }
}
