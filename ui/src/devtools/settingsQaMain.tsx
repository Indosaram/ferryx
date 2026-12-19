// Settings QA harness: SettingsDialog + every section over mocked IPC.
// Query params: section (default general), theme=light|dark (default dark).
import { mockIPC } from "@tauri-apps/api/mocks";
import React, { useEffect } from "react";
import ReactDOM from "react-dom/client";

import "../index.css";
import "../settings-runtime.css";
import { applyAppearanceSettings, loadAppearanceSettings } from "../lib/appearanceSettings";
import { APPEARANCE_SETTINGS_STORAGE_KEY } from "../lib/storageKeys";
import { SettingsDialog } from "../components/SettingsDialog";

const params = new URLSearchParams(window.location.search);
const theme = params.get("theme") === "light" ? "light" : "dark";
const section = params.get("section") ?? "general";
// Nav gating QA: features=off renders Browser/Notifications as disabled rows;
// signedout=1 renders Plan as a disabled row.
if (params.get("features") === "off") {
  window.localStorage.setItem("ferryx.ui.advancedFeatures", "false");
}

document.documentElement.dataset.theme = theme;
window.localStorage.setItem(APPEARANCE_SETTINGS_STORAGE_KEY, JSON.stringify({ theme }));
applyAppearanceSettings(loadAppearanceSettings());

mockIPC((cmd) => {
  switch (cmd) {
    case "get_terminal_settings":
    case "get_terminal_native_preferences":
      return { fontFamily: null, fontSize: null, macosOptionAsAlt: null, shell: null, scrollback: null, scrollbackCompression: null, source: "builtin", status: "none", sourcePath: null };
    case "get_update_status":
      return { state: "idle" };
    case "get_current_version":
      return "2026.1219.0";
    case "updates_managed_externally":
      return false;
    case "get_update_channel":
      return "stable";
    case "get_background_update_download":
      return false;
    case "get_cli_launcher_status":
      return { installed: false, path: null };
    case "get_daemon_supervisor":
      return { enabled: false };
    case "list_agent_accounts":
    case "list_paired_machines":
    case "list_ssh_hosts":
    case "list_worktrees":
      return [];
    case "get_account_session":
      return null;
    default:
      return null;
  }
});

function Harness() {
  useEffect(() => {
    document.documentElement.dataset.qaReady = "true";
    return () => { delete document.documentElement.dataset.qaReady; };
  }, []);
  return (
    <SettingsDialog
      open
      onClose={() => {}}
      initialSection={section as Parameters<typeof SettingsDialog>[0]["initialSection"]}
    />
  );
}

const root = document.getElementById("root");
if (root) ReactDOM.createRoot(root).render(<React.StrictMode><Harness /></React.StrictMode>);
