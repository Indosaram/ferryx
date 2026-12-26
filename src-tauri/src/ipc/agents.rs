//! Desktop Tauri commands for agent detection and state reset, re-exporting pure discovery
//! helpers from [`ferryx_scope::agent_discovery`].

#[cfg(feature = "desktop")]
use tauri::Manager;

pub use ferryx_scope::agent_discovery::{detect_agents, prove_pane_owner, AgentDetection};
pub(crate) use ferryx_scope::agent_discovery::{
    await_search_paths, discover_agent_session, extract_session_id_from_path,
    find_antigravity_conversation_id, omo_conversation_owner, omo_session_id_for_ferryx_session,
    parse_opencode_session_list_json, prewarm_search_paths, resolve_binary,
    resolved_search_paths, search_paths, DiscoverySource,
};

#[cfg(all(test, unix, feature = "desktop"))]
#[path = "agents_reset_event_tests.rs"]
mod reset_event_tests;

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_agents_detect(names: Vec<String>) -> Result<Vec<AgentDetection>, super::IpcError> {
    super::run_blocking(move || Ok(detect_agents(&names))).await
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_agent_session_discover(
    daemon_client: tauri::State<'_, std::sync::Arc<crate::daemon::client::DaemonClient>>,
    session_id: String,
    agent_type: String,
) -> Result<Option<String>, super::IpcError> {
    daemon_client
        .discover_agent_session(&session_id, &agent_type)
        .await
}

#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_agent_state_reset<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    daemon_client: tauri::State<'_, std::sync::Arc<crate::daemon::client::DaemonClient>>,
    session_id: String,
) -> Result<(), super::IpcError> {
    daemon_client.reset_agent_state(&session_id).await?;
    #[cfg(feature = "native-terminal")]
    if let Some(host) =
        app.try_state::<crate::native_terminal::surface_host::NativeTerminalSurfaceHostState>()
    {
        host.reset_agent_state::<tauri::AppHandle<R>>(&session_id, Some(&app));
    }
    #[cfg(not(feature = "native-terminal"))]
    let _ = app;
    Ok(())
}

/// A focused pane has been read: the daemon drops the program's OSC 7501 `done`/`error` outcome.
#[cfg(feature = "desktop")]
#[tauri::command]
pub async fn cmd_agent_acknowledge_outcome(
    daemon_client: tauri::State<'_, std::sync::Arc<crate::daemon::client::DaemonClient>>,
    session_id: String,
    expected_episode: Option<String>,
) -> Result<(), super::IpcError> {
    daemon_client
        .acknowledge_agent_outcome_episode(&session_id, expected_episode)
        .await?;
    Ok(())
}
