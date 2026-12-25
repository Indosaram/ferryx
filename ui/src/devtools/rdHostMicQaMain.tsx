import { mockIPC, mockWindows } from "@tauri-apps/api/mocks";
import React from "react";
import ReactDOM from "react-dom/client";

import "../index.css";
import "../settings-runtime.css";
import { applyAppearanceSettings, loadAppearanceSettings } from "../lib/appearanceSettings";
import { APPEARANCE_SETTINGS_STORAGE_KEY } from "../lib/storageKeys";
import type { RdHostState } from "../lib/remoteDesktop";
import { RemoteDesktopHostSection } from "../components/settings/remote/RemoteDesktopHostSection";
import fixtures from "./fixtures/rd-host-mic-states.json";

// Host settings' microphone states against the real command names. The fixtures are the
// backend's own replies: src-tauri's `ui_mic_fixtures_match_the_host_state_contract` parses each
// one as `RdHostState` and serializes it back unchanged.
type Scenario = "grant-off" | "grant-on" | "not-installed" | "install-error" | "in-use";
const SCENARIO_STATE: Record<Scenario, RdHostState> = {
  "grant-off": fixtures.grantOff as RdHostState,
  "grant-on": fixtures.grantOn as RdHostState,
  "not-installed": fixtures.notInstalled as RdHostState,
  "install-error": fixtures.notInstalled as RdHostState,
  "in-use": fixtures.inUse as RdHostState,
};

const params = new URLSearchParams(window.location.search);
const theme = params.get("theme") === "light" ? "light" : "dark";
const requested = params.get("state") as Scenario | null;
const scenario: Scenario = requested && requested in SCENARIO_STATE ? requested : "grant-off";
document.documentElement.dataset.theme = theme;
window.localStorage.setItem(APPEARANCE_SETTINGS_STORAGE_KEY, JSON.stringify({ theme }));
applyAppearanceSettings(loadAppearanceSettings());

mockWindows("main");
(window as unknown as { isTauri?: boolean }).isTauri = true;
mockIPC((command) => {
  if (command === "cmd_rd_supported") return true;
  if (command === "cmd_rd_host_state") return SCENARIO_STATE[scenario];
  if (command === "cmd_remote_devices") return [{ id: "dev-1", name: "MacBook Air" }];
  if (command === "cmd_rd_host_mic_driver") {
    if (scenario === "install-error") throw { ...fixtures.installError, details: {} };
    return fixtures.grantOff;
  }
  if (command === "plugin:event|listen") return 1;
  if (command === "plugin:event|unlisten") return null;
  return null;
});

const root = document.getElementById("root");
if (root) {
  ReactDOM.createRoot(root).render(
    <React.StrictMode>
      <main className="min-h-screen bg-background p-6 text-foreground" data-qa-scenario={scenario}>
        <div className="mx-auto max-w-[560px]">
          <RemoteDesktopHostSection />
        </div>
      </main>
    </React.StrictMode>,
  );
}
