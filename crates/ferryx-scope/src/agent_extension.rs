//! Pure agent-state extension and plugin tables, filenames, and identity rewriting shared by
//! the local daemon installer and the SSH remote integration.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

pub const EXTENSION_SOURCE: &str =
    include_str!("../../../src-tauri/resources/agent-extensions/ferryx-agent-state.ts");
pub const EXTENSION_FILE_NAME: &str = "ferryx-agent-state.ts";

/// Opencode exposes no command hook, only a plugin API, so its reporter is a plugin file that
/// sends the wire line itself (facts/local-1-evidence/opencode-events.ndjson).
pub const PLUGIN_SOURCE: &str =
    include_str!("../../../src-tauri/resources/agent-extensions/ferryx-opencode-plugin.js");
pub const PLUGIN_FILE_NAME: &str = "ferryx-agent-state.js";

/// Agents whose reporter is a plugin file: the agent's registry id, the config directory whose
/// existence gates the install, and the subdirectory the plugin goes in. The config directory is
/// `$XDG_CONFIG_HOME` (default `~/.config`) rooted, matching the herdr plugin's own location.
pub const PLUGIN_AGENTS: [(&str, &str, &str); 1] = [("opencode", "opencode", "plugins")];

/// The opt-out setting file, kept beside `remote-config.json` in the per-user remote data dir.
pub const AGENT_INTEGRATION_FILE_NAME: &str = "agent-integration.json";

#[derive(Debug, Serialize, Deserialize)]
pub struct PersistedAgentIntegration {
    pub enabled: bool,
}

/// Whether the setting file at `path` leaves the integration on. An absent, unreadable or malformed
/// file means enabled: only an explicit, readable opt-out turns it off.
pub fn read_integration_enabled(path: &Path) -> bool {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return true,
        Err(error) => {
            tracing::warn!(path = %path.display(), %error, "Unreadable agent integration setting; keeping it enabled");
            return true;
        }
    };
    match serde_json::from_slice::<PersistedAgentIntegration>(&bytes) {
        Ok(setting) => setting.enabled,
        Err(error) => {
            tracing::warn!(path = %path.display(), %error, "Malformed agent integration setting; keeping it enabled");
            true
        }
    }
}

/// The host-wide agent guard snapshot a pane's PreToolUse hook reads through
/// `FERRYX_GUARD_SNAPSHOT`, kept in the Ferryx data directory.
pub const AGENT_GUARD_SNAPSHOT_FILE_NAME: &str = "agent-guard-rules.json";

/// `<data>/agent-guard-rules.json`.
pub fn agent_guard_snapshot_path(data_dir: &Path) -> PathBuf {
    data_dir.join(AGENT_GUARD_SNAPSHOT_FILE_NAME)
}

/// The agent the bundled body declares, and the identity every rewrite starts from.
pub const BASE_AGENT_ID: &str = "omo";

/// The extension directories that load this integration, each with the registry id the agent
/// inside them must report as.
///
/// The id is not decoration: it is what `AgentStateReport.agent` carries, and the daemon keys both
/// its machine-admission list and its history reader on it. The bundled body ships declaring
/// [`BASE_AGENT_ID`], so installing those bytes unchanged into `.pi` would have a pi pane report
/// itself as omo - a mislabelled identity no report can correct afterwards.
pub const EXTENSION_AGENTS: [(&str, &str); 3] =
    [("\u{2e}omo", "omo"), (".pi", "pi"), (".omp", "omp")];

/// The variable naming senpi's agent directory. senpi is the engine the measured `pi` command runs,
/// and it autoloads `<agentDir>/extensions/*.ts` with agentDir `$SENPI_CODING_AGENT_DIR`, else
/// `~/.senpi/agent` (facts/local-1.md:341-376, facts/local.md:181,189). Upstream pi keeps
/// `~/.pi/agent`, which [`EXTENSION_AGENTS`] covers; both are installed where they exist.
pub const SENPI_AGENT_DIR_ENV: &str = "SENPI_CODING_AGENT_DIR";

/// The header line the extension carries its integration id on.
pub const INTEGRATION_ID_PREFIX: &str = "// FERRYX_INTEGRATION_ID=";
/// The declaration the extension carries its own agent id on.
pub const AGENT_ID_DECLARATION: &str = "const AGENT_ID =";

/// Rewrite a bundled body so it declares `agent`'s own identity.
///
/// Returns `None` when the body no longer carries the two lines to rewrite, so a body change fails
/// the install loudly instead of silently writing a mislabelled identity.
pub fn rewrite_identity(source: &str, agent: &str) -> Option<String> {
    let integration_line = format!("{INTEGRATION_ID_PREFIX}{BASE_AGENT_ID}");
    let declaration = format!("{AGENT_ID_DECLARATION} \"{BASE_AGENT_ID}\";");
    if !source.contains(&integration_line) || !source.contains(&declaration) {
        return None;
    }
    Some(
        source
            .replace(
                &integration_line,
                &format!("{INTEGRATION_ID_PREFIX}{agent}"),
            )
            .replace(
                &declaration,
                &format!("{AGENT_ID_DECLARATION} \"{agent}\";"),
            ),
    )
}

/// The extension payload installed for one agent.
pub fn extension_source_for(agent: &str) -> Option<String> {
    rewrite_identity(EXTENSION_SOURCE, agent)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The identity lines are the only difference between the payloads, so mask them and compare.
    fn masked_identity(source: &str, agent: &str) -> String {
        source
            .replace(
                &format!("{INTEGRATION_ID_PREFIX}{agent}"),
                "// FERRYX_INTEGRATION_ID=<agent>",
            )
            .replace(
                &format!("{AGENT_ID_DECLARATION} \"{agent}\";"),
                "const AGENT_ID = \"<agent>\";",
            )
    }

    #[test]
    fn each_agent_gets_a_payload_declaring_its_own_identity() {
        for (dir, agent) in EXTENSION_AGENTS {
            assert!(
                dir.starts_with('.'),
                "extension directories are dot directories"
            );
            let source =
                extension_source_for(agent).expect("the bundled body declares its identity");
            assert!(
                source.contains(&format!("{AGENT_ID_DECLARATION} \"{agent}\";")),
                "the {agent} payload must declare {agent} as its own agent id"
            );
            assert!(
                source.contains(&format!("{INTEGRATION_ID_PREFIX}{agent}")),
                "the {agent} payload must carry {agent} as its integration id"
            );
            if agent != BASE_AGENT_ID {
                assert!(
                    !source.contains(&format!("{AGENT_ID_DECLARATION} \"{BASE_AGENT_ID}\";")),
                    "the {agent} payload must not keep {BASE_AGENT_ID}'s declaration"
                );
            }
        }
    }

    #[test]
    fn the_rewrite_changes_the_identity_lines_and_nothing_else() {
        for (_, agent) in EXTENSION_AGENTS {
            let source = extension_source_for(agent).unwrap();
            assert_eq!(
                masked_identity(&source, agent),
                masked_identity(EXTENSION_SOURCE, BASE_AGENT_ID),
                "the {agent} payload must be the bundled body with only its identity rewritten"
            );
        }
    }

    #[test]
    fn the_generated_payload_still_publishes_the_provider_transcript_path() {
        for (_, agent) in EXTENSION_AGENTS {
            let source = extension_source_for(agent).unwrap();
            assert!(
                source.contains("transcriptPath"),
                "the {agent} payload must keep reporting the provider transcript path"
            );
            assert!(
                source.contains("agent: reportedAgentId()"),
                "the {agent} payload must carry its identity on every report"
            );
        }
    }

    #[test]
    fn a_body_that_no_longer_declares_its_identity_is_refused() {
        assert!(rewrite_identity("const X = 1;\n", "pi").is_none());
        assert!(rewrite_identity("", "pi").is_none());
        assert!(rewrite_identity(EXTENSION_SOURCE, "pi").is_some());
    }

    #[test]
    fn bundled_extension_reports_only_known_states() {
        assert!(EXTENSION_SOURCE.contains("FERRYX_AGENT_STATE_SOCKET"));
        assert!(EXTENSION_SOURCE.contains("FERRYX_SESSION_ID"));
        for state in ["working", "blocked", "idle"] {
            assert!(
                EXTENSION_SOURCE.contains(state),
                "extension must be able to report {state}"
            );
        }
    }

    #[test]
    fn bundled_extension_derives_provider_session_from_session_manager() {
        assert!(
            EXTENSION_SOURCE.contains("sessionManager"),
            "extension must read the provider session from ctx.sessionManager"
        );
        assert!(
            EXTENSION_SOURCE.contains("getSessionId"),
            "extension must derive the provider session id via getSessionId"
        );
        assert!(
            EXTENSION_SOURCE.contains("\"session_id\""),
            "provider reference must use the daemon's session_id key"
        );
    }

    #[test]
    fn bundled_extension_publishes_a_rotated_provider_session() {
        assert!(
            EXTENSION_SOURCE.contains("lastProviderSession"),
            "extension must remember the provider session it last published"
        );
        assert!(
            EXTENSION_SOURCE.contains("!rotated"),
            "a rotated provider session must publish even when the activity state repeats"
        );
    }

    #[test]
    fn bundled_extension_listens_to_the_events_senpi_actually_emits() {
        assert!(
            EXTENSION_SOURCE.contains("\"herdr:blocked\""),
            "extension must subscribe to the event the ask machinery emits"
        );
        assert!(
            EXTENSION_SOURCE.contains("\"ask-user:asked\""),
            "extension must read waitForAnswer from ask-user:asked"
        );
        assert!(
            !EXTENSION_SOURCE.contains("\"ferryx:blocked\""),
            "no producer emits ferryx:blocked; subscribing to it silently disables blocked state"
        );
    }

    #[test]
    fn bundled_extension_ignores_questions_the_agent_keeps_working_through() {
        assert!(
            EXTENSION_SOURCE.contains("waitForAnswer === false"),
            "a non-blocking question must be excluded from the blocked count"
        );
        assert!(
            EXTENSION_SOURCE.contains("nonBlockingIds"),
            "the non-blocking set must exist so the later release does not unpublish a real block"
        );
    }

    #[test]
    fn bundled_extension_settles_and_blocks_on_the_events_omp_actually_emits() {
        assert!(
            EXTENSION_SOURCE.contains("\"agent_end\""),
            "extension must settle omp runs on agent_end"
        );
        assert!(
            EXTENSION_SOURCE.contains("willContinue !== false"),
            "agent_end must settle only when the runtime says no run follows"
        );
        assert!(
            EXTENSION_SOURCE.contains("\"agent_settled\""),
            "omo and pi still settle through agent_settled"
        );
        assert!(
            EXTENSION_SOURCE.contains("\"tool_approval_requested\""),
            "an omp tool approval must report blocked"
        );
        assert!(
            EXTENSION_SOURCE.contains("\"tool_approval_resolved\""),
            "a resolved omp tool approval must release the block"
        );
    }

    #[test]
    fn bundled_extension_sends_the_blocked_detail() {
        assert!(
            EXTENSION_SOURCE.contains("detail"),
            "the extension must send the blocked detail"
        );
        assert!(
            EXTENSION_SOURCE.contains("questionLabel"),
            "the detail must be derived from the question, not from a bare state word"
        );
    }

    #[test]
    fn the_opencode_plugin_maps_the_measured_events() {
        for event in [
            "session.status",
            "session.idle",
            "session.updated",
            "permission.asked",
            "permission.replied",
        ] {
            assert!(
                PLUGIN_SOURCE.contains(event),
                "the plugin must handle {event}"
            );
        }
        for state in ["idle", "working", "blocked"] {
            assert!(
                PLUGIN_SOURCE.contains(state),
                "the plugin must report {state}"
            );
        }
        for marker in [
            "agentState",
            "FERRYX_AGENT_STATE_SOCKET",
            "FERRYX_AGENT_STATE_PORT",
            "FERRYX_AGENT_STATE_TOKEN",
            "FERRYX_SESSION_ID",
        ] {
            assert!(
                PLUGIN_SOURCE.contains(marker),
                "the plugin must use {}",
                marker
            );
        }
        assert!(PLUGIN_SOURCE.contains("\"session_id\""));
        assert!(PLUGIN_SOURCE.contains("sessionID"));
        assert!(PLUGIN_SOURCE.contains("parentID"));
        assert!(PLUGIN_SOURCE.contains(&format!("AGENT_ID = \"{}\";", "opencode")));
    }
}
