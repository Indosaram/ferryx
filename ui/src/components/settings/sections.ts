import type { SectionId } from "./types";

export interface SettingsSectionMeta {
  readonly id: SectionId;
  readonly label: string;
  readonly group: string;
  readonly iconClass: string;
  /** One-line hint under the label, mirroring the section's purpose. */
  readonly sub: string;
  readonly keywords: string;
}

export interface SettingsNavGroupMeta {
  readonly heading: string;
  readonly items: readonly SettingsSectionMeta[];
}

export const SETTINGS_NAV_GROUPS: readonly SettingsNavGroupMeta[] = [
  {
    heading: "Account",
    items: [
      { id: "account", label: "Account", group: "Account", iconClass: "bg-status-working", sub: "Sign in to sync", keywords: "account sign in login logout email server pairing" },
      { id: "plan", label: "Plan", group: "Account", iconClass: "bg-status-success", sub: "Usage and billing", keywords: "plan usage billing subscription account" },
      { id: "vault", label: "Vault", group: "Account", iconClass: "bg-status-warning", sub: "Secrets and keys", keywords: "vault secrets keys devices audit mcp" },
    ],
  },
  {
    heading: "Workspace",
    items: [
      { id: "general", label: "General", group: "Workspace", iconClass: "bg-status-idle", sub: "Startup, tabs, updates", keywords: "general startup tab sidebar behavior update cli diagnostics logs export import move settings bug report" },
      { id: "appearance", label: "Appearance", group: "Workspace", iconClass: "bg-accent", sub: "Theme and colors", keywords: "appearance theme color dark light t3code" },
      { id: "terminal", label: "Terminal", group: "Workspace", iconClass: "bg-status-success", sub: "Font, shell, scrollback", keywords: "terminal font shell scrollback scroll copy select ghostty profile environment variables color start folder" },
      { id: "shortcuts", label: "Keyboard Shortcuts", group: "Workspace", iconClass: "bg-muted-foreground", sub: "Modifier chords", keywords: "keyboard shortcuts hotkey keybinding chord" },
      { id: "permissions", label: "Permissions", group: "Workspace", iconClass: "bg-status-idle", sub: "OS access", keywords: "permissions screen recording accessibility microphone" },
    ],
  },
  {
    heading: "Agents",
    items: [
      { id: "chat", label: "Chat", group: "Agents", iconClass: "bg-status-working", sub: "Tool calls, math", keywords: "chat display tool calls math screen reader links" },
      { id: "agents", label: "Agents", group: "Agents", iconClass: "bg-primary", sub: "Defaults and installs", keywords: "agents cli codex claude default supervisor usage limit auto-resume reset" },
      { id: "voice", label: "Voice", group: "Agents", iconClass: "bg-status-warning", sub: "Dictation provider", keywords: "voice dictation speech api key realtime" },
    ],
  },
  {
    heading: "Connections",
    items: [
      { id: "remote", label: "Remote", group: "Connections", iconClass: "bg-status-working", sub: "Machines and sharing", keywords: "remote machine ssh pairing pair phone device mobile gateway toggle relay access share this machine authorized discovered tailscale tunnels cloud desktop" },
      { id: "mcp", label: "MCP Server", group: "Connections", iconClass: "bg-status-success", sub: "Local agent bridge", keywords: "mcp server loopback token bearer claude codex cursor audit" },
      { id: "browser", label: "Browser", group: "Connections", iconClass: "bg-accent", sub: "Engine and extensions", keywords: "browser engine default extensions passwords sync site link routing localhost" },
      { id: "notifications", label: "Notifications", group: "Connections", iconClass: "bg-destructive", sub: "Sounds and alerts", keywords: "notifications sound volume bell alert" },
    ],
  },
];

export const SETTINGS_NAV_SECTIONS: readonly SettingsSectionMeta[] = SETTINGS_NAV_GROUPS.flatMap((group) => group.items);
