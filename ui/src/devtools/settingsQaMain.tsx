// Settings QA harness: SettingsDialog + every section over mocked IPC.
// Query params: section (default general), theme=light|dark (default dark).
// Vault: section=vault, vault=empty for a new vault, approval=http,exec,need for waiting requests,
// phone=1 (accepted) or phone=setup for the approval card a phone shows.
import { mockIPC } from "@tauri-apps/api/mocks";
import React, { useEffect } from "react";
import ReactDOM from "react-dom/client";

import "../index.css";
import "../settings-runtime.css";
import { applyAppearanceSettings, loadAppearanceSettings } from "../lib/appearanceSettings";
import { APPEARANCE_SETTINGS_STORAGE_KEY } from "../lib/storageKeys";
import { SettingsDialog } from "../components/SettingsDialog";
import { VaultApprovalCard } from "../components/VaultApprovalCard";
import { PhoneVaultApprovals } from "../remote/vault/PhoneVaultApprovals";
import { QA_VAULT_ITEMS, qaApprovals, qaVaultOwnerOp } from "./vaultQaMock";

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

Object.defineProperty(globalThis, "isTauri", { value: true, configurable: true });

const approval = params.get("approval");
const phone = params.get("phone");

mockIPC((cmd, args) => {
  switch (cmd) {
    case "cmd_vault_status":
      return { ready: true };
    case "cmd_vault_owner_op":
      return qaVaultOwnerOp((args as { op: { method: string } }).op, approval, params.get("vault") === "empty");
    case "cmd_remote_devices":
      return [{ id: "build-linux", name: "Build server" }];
    case "vault_approver_create":
      return { id: "phone-1", publicKey: "qa" };
    case "get_terminal_settings":
    case "get_terminal_native_preferences":
      return { fontFamily: null, fontSize: null, macosOptionAsAlt: null, shell: null, scrollback: null, scrollbackCompression: null, persistScrollbackAcrossReboots: true, source: "builtin", status: "none", sourcePath: null };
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
    case "cmd_agents_detect":
      return [{ name: "claude", available: true }];
    case "cmd_agent_integration_get":
      return { enabled: params.get("integration") !== "off" };
    case "cmd_agent_integration_set":
      return { enabled: (args as { enabled: boolean }).enabled };
    case "cmd_agent_guard_get":
      return { mode: "enforce", opaqueShell: "ask" };
    case "cmd_agent_guard_set":
      return (args as { settings: unknown }).settings;
    case "get_account_session":
      return null;
    default:
      return null;
  }
});

/** The connected computer, as the phone reaches it. */
async function phoneRequest(path: string): Promise<Response> {
  return Response.json(
    path.endsWith("/approvals")
      ? { approvals: qaApprovals(approval).map((entry) => JSON.stringify(entry)), items: QA_VAULT_ITEMS, machines: [{ id: "build-linux", name: "Build server" }], approvers: ["phone-1"] }
      : { code: "K7QM-24TX" },
  );
}
if (phone === "1") window.localStorage.setItem("ferryx.vaultApprover", JSON.stringify({ id: "phone-1", publicKey: "qa" }));
if (phone === "setup") window.localStorage.removeItem("ferryx.vaultApprover");

function Harness() {
  useEffect(() => {
    document.documentElement.dataset.qaReady = "true";
    return () => { delete document.documentElement.dataset.qaReady; };
  }, []);
  if (phone) return <PhoneVaultApprovals request={phoneRequest} hostLabel="MacBook Pro" />;
  return (
    <>
      {approval ? <VaultApprovalCard /> : null}
      <SettingsDialog
        open
        onClose={() => {}}
        initialSection={section as Parameters<typeof SettingsDialog>[0]["initialSection"]}
      />
    </>
  );
}

const root = document.getElementById("root");
if (root) ReactDOM.createRoot(root).render(<React.StrictMode><Harness /></React.StrictMode>);
