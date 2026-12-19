import { useCallback, useEffect, useMemo, useRef, useState, type ComponentType, type ReactNode } from "react";
import {
  ArrowLeft,
  Bell,
  Bot,
  CreditCard,
  Globe,
  Keyboard,
  KeyRound,
  MessageSquare,
  Mic,
  Palette,
  Radio,
  Search,
  Settings2,
  Shield,
  TerminalSquare,
} from "lucide-react";

import { isMacShortcutPlatform } from "../lib/shortcuts";
import { useAdvancedFeatures } from "../lib/advancedFeatures";
import { useShortcutOverrides, useShortcutPreset } from "../lib/shortcutOverrides";
import { DEFAULT_TERMINAL_SETTINGS, useTerminalSettings } from "../lib/terminalSettings";
import { getConfiguredAccountOrigin, getStoredAccountSessionToken } from "../remote/accountSession";
import { AgentAccountsSection } from "./settings/AgentAccountsSection";
import { AgentsSection } from "./settings/AgentsSection";
import { SessionSummarySettings } from "./settings/SessionSummarySettings";
import { AppearanceSection } from "./settings/AppearanceSection";
import { BrowserSection } from "./settings/BrowserSection";
import { ChatSection } from "./settings/ChatSection";
import { GeneralSection } from "./settings/GeneralSection";
import { NotificationsSection } from "./settings/NotificationsSection";
import { PermissionsSection } from "./settings/PermissionsSection";
import { VoiceSection } from "./settings/VoiceSection";
import { PlanSection } from "./settings/PlanSection";
import { RemoteSection } from "./settings/RemoteSection";
import type { MachineProjectTarget, RemoteContext } from "../lib/machineNavigation";
import { ShortcutsSection } from "./settings/ShortcutsSection";
import { TerminalSection } from "./settings/TerminalSection";
import { VaultSection } from "./settings/VaultSection";
import type { SectionId } from "./settings/types";

export type SettingsDialogProps = {
  open: boolean;
  onClose: () => void;
  initialSection?: SectionId;
  remoteContext?: RemoteContext;
  onOpenMachineProject?: (target: MachineProjectTarget, context: RemoteContext) => void;
  onOpenSshProject?: (hostId: string) => void;
  onOpenRemoteDesktop?: (hostId: string, label: string) => void;
  accountOrigin?: string;
  /** Registration outcome of the global summon hotkey, shown under its row in Keyboard Shortcuts. */
  globalHotkeyStatus?: string;
};

export function SettingsDialog({
  open,
  ...props
}: SettingsDialogProps) {
  if (!open) return null;
  return <SettingsDialogBody {...props} />;
}

type SettingsDialogBodyProps = Omit<SettingsDialogProps, "open">;

const VALID_SECTIONS: readonly SectionId[] = [
  "general",
  "appearance",
  "terminal",
  "shortcuts",
  "chat",
  "agents",
  "vault",
  "browser",
  "notifications",
  "remote",
  "permissions",
  "ssh",
  "voice",
  "plan",
];

function sanitizeSectionId(candidate: unknown): SectionId {
  if (candidate === "ssh") return "remote";
  if (typeof candidate === "string" && VALID_SECTIONS.includes(candidate as SectionId)) {
    return candidate as SectionId;
  }
  return "general";
}

function resolveInitialSection(candidate: unknown): SectionId {
  return sanitizeSectionId(candidate);
}

interface PlanAuth {
  readonly origin: string;
  readonly token: string | null;
}

function resolvePlanAuth(accountOrigin?: string): PlanAuth {
  const origin = accountOrigin ?? getConfiguredAccountOrigin();
  return { origin, token: getStoredAccountSessionToken(origin) };
}

function SettingsDialogBody({ onClose, initialSection, onOpenSshProject, onOpenMachineProject, onOpenRemoteDesktop, remoteContext, accountOrigin, globalHotkeyStatus }: SettingsDialogBodyProps) {
  const { settings, localSettings, nativePreferences, updateSettings, refreshNativePreferences } = useTerminalSettings();
  const [planAuth, setPlanAuth] = useState<PlanAuth>(() => resolvePlanAuth(accountOrigin));
  const [planUnavailable, setPlanUnavailable] = useState(false);
  const planAvailable = planAuth.token !== null && !planUnavailable;
  const [section, setSection] = useState<SectionId>(() =>
    resolveInitialSection(initialSection),
  );
  const isMac = isMacShortcutPlatform();
  const advancedFeatures = useAdvancedFeatures();
  const [navQuery, setNavQuery] = useState("");
  const isNavItemDisabled = useCallback(
    (id: SectionId) =>
      ((id === "browser" || id === "notifications") && !advancedFeatures) || (id === "plan" && !planAvailable),
    [advancedFeatures, planAvailable],
  );
  const filteredNavGroups = useMemo(() => {
    const query = navQuery.trim().toLowerCase();
    if (!query) return NAV_GROUPS;
    return NAV_GROUPS.map((group) => ({
      ...group,
      items: group.items.filter(
        (item) =>
          item.label.toLowerCase().includes(query) || item.keywords.includes(query),
      ),
    })).filter((group) => group.items.length > 0);
  }, [navQuery]);
  const { overrides: shortcutOverrides, setOverride: setShortcutOverride, resetOverrides: resetShortcutOverrides } = useShortcutOverrides();
  const { preset: shortcutPreset, setPreset: setShortcutPreset } = useShortcutPreset(isMac);
  const backButtonRef = useRef<HTMLButtonElement | null>(null);

  const handleAccountSessionChange = useCallback((token: string | null, origin: string) => {
    setPlanAuth({ origin, token });
    setPlanUnavailable(false);
    if (token === null) {
      setSection((current) => (current === "plan" ? "general" : current));
    }
  }, []);

  const hidePlanSection = useCallback(() => {
    setPlanUnavailable(true);
    setSection((current) => (current === "plan" ? "general" : current));
  }, []);

  useEffect(() => {
    if (!remoteContext?.machine) backButtonRef.current?.focus();
  }, []);

  useEffect(() => {
    const handleKeyDown = (event: KeyboardEvent) => {
      if (event.key !== "Escape") return;
      if (event.defaultPrevented) return;

      const target = event.target;
      if (target instanceof Element) {
        if (target.closest('[data-state="open"], [role="listbox"]')) {
          return;
        }
        if (
          (target instanceof HTMLInputElement &&
            (target.type === "search" || target.getAttribute("role") === "searchbox")) ||
          target.closest('[role="search"]')
        ) {
          return;
        }
        if (document.querySelector('[role="listbox"], [role="dialog"][data-state="open"]')) {
          return;
        }
      }

      event.preventDefault();
      onClose();
    };
    window.addEventListener("keydown", handleKeyDown);
    return () => window.removeEventListener("keydown", handleKeyDown);
  }, [onClose]);

  const hasLocalTerminalOverride =
    settings.fontFamilySource === "local" ||
    settings.macosOptionAsAltSource === "local" ||
    settings.fontSizeSource === "local" ||
    localSettings.shell !== null ||
    localSettings.scrollback !== DEFAULT_TERMINAL_SETTINGS.scrollback ||
    localSettings.scrollbackCompression !== null;
  let terminalSource = "Built-in defaults";
  if (hasLocalTerminalOverride) {
    terminalSource = "Local override";
  } else if (nativePreferences.source === "ghostty" && nativePreferences.status === "imported") {
    terminalSource = "Ghostty · Imported";
  } else if (nativePreferences.status === "malformed") {
    terminalSource = "Ghostty · Malformed · Safe defaults";
  }

  return (
    <div
      role="dialog"
      aria-label="Settings"
      aria-modal={false}
      className="fixed inset-0 z-50 flex overflow-hidden bg-background text-foreground"
    >
      <aside data-testid="settings-nav" className="flex w-[280px] shrink-0 flex-col border-r border-border bg-background">
        <div data-tauri-drag-region className="h-titlebar shrink-0" />
        <div className="px-3 pb-3 pt-2">
          <button
            ref={backButtonRef}
            type="button"
            onClick={onClose}
            className="no-drag mb-4 flex h-9 w-full items-center gap-2 rounded-md px-2 text-left text-[13px] text-muted-foreground transition-colors hover:bg-accent hover:text-foreground"
          >
            <ArrowLeft className="size-3.5" />
            Back to app
          </button>
          <div className="mb-3 flex h-8 items-center gap-2 rounded-md border border-input bg-card px-2.5 text-muted-foreground">
            <Search className="size-3.5 shrink-0" />
            <input
              type="search"
              value={navQuery}
              onChange={(event) => setNavQuery(event.target.value)}
              placeholder="Search"
              aria-label="Search settings"
              className="w-full bg-transparent text-[12.5px] text-foreground placeholder:text-muted-foreground/70 focus:outline-none"
            />
          </div>
          <nav aria-label="Settings sections" className="space-y-px overflow-y-auto">
            {filteredNavGroups.map((group) => (
              <div key={group.heading}>
                <NavCategoryHeading>{group.heading}</NavCategoryHeading>
                {group.items.map((item) => (
                  <NavButton
                    key={item.id}
                    active={section === item.id}
                    disabled={isNavItemDisabled(item.id)}
                    icon={<item.icon />}
                    iconClass={item.iconClass}
                    label={item.label}
                    onClick={() => setSection(item.id)}
                  />
                ))}
              </div>
            ))}
            {filteredNavGroups.length === 0 ? (
              <div className="py-8 text-center text-[12px] text-muted-foreground">
                No settings matching &quot;{navQuery}&quot;.
              </div>
            ) : null}
          </nav>
        </div>
      </aside>

      <main data-settings-page-scroll="" className="min-w-0 flex-1 overflow-y-auto bg-background scrollbar-sleek">
        <div data-tauri-drag-region className="h-titlebar shrink-0" />
        {/* Labels and descriptions are app chrome: Ctrl/Cmd+A must not select them. Inputs stay
            editable, and values worth copying (paths, commands) opt in with `selectable`. */}
        <div data-testid="settings-content" className="mx-auto w-full max-w-[780px] px-8 pb-24 pt-9">
          {section === "general" ? <GeneralSection /> : null}
          {section === "appearance" ? <AppearanceSection /> : null}
          {section === "chat" ? <ChatSection /> : null}
          {section === "terminal" ? (
            <TerminalSection
              fontFamily={settings.fontFamily}
              fontSize={settings.fontSize}
              macosOptionAsAlt={settings.macosOptionAsAlt}
              shell={localSettings.shell}
              scrollback={localSettings.scrollback}
              scrollbackCompression={settings.scrollbackCompression}
              source={terminalSource}
              sourcePath={nativePreferences.sourcePath}
              onFontFamily={(fontFamily) => updateSettings({ fontFamily })}
              onFontSize={(fontSize) => updateSettings({ fontSize })}
              onOptionAsAlt={(macosOptionAsAlt) => updateSettings({ macosOptionAsAlt })}
              onShell={(shell) => updateSettings({ shell })}
              onScrollback={(scrollback) => updateSettings({ scrollback })}
              onScrollbackCompression={(scrollbackCompression) => updateSettings({ scrollbackCompression })}
              onUseImported={() => {
                updateSettings({
                  fontFamily: null,
                  macosOptionAsAlt: null,
                  fontSize: null,
                  shell: null,
                  scrollback: DEFAULT_TERMINAL_SETTINGS.scrollback,
                  scrollbackCompression: null,
                });
                void refreshNativePreferences();
              }}
            />
          ) : null}
          {section === "shortcuts" ? (
            <ShortcutsSection
              isMac={isMac}
              overrides={shortcutOverrides}
              preset={shortcutPreset}
              onChangePreset={setShortcutPreset}
              onChangeOverride={setShortcutOverride}
              onResetAll={resetShortcutOverrides}
              globalHotkeyStatus={globalHotkeyStatus}
            />
          ) : null}
          {section === "agents" ? (
            <>
              <AgentsSection />
              <AgentAccountsSection />
              <SessionSummarySettings />
            </>
          ) : null}
          {section === "vault" ? <VaultSection /> : null}
          {section === "browser" ? <BrowserSection /> : null}
          {section === "notifications" ? <NotificationsSection /> : null}
          {section === "permissions" ? <PermissionsSection /> : null}
          {section === "voice" ? <VoiceSection /> : null}
          {section === "remote" ? (
            <RemoteSection
              initialContext={remoteContext}
              legacySsh={initialSection === "ssh"}
              onOpenProject={onOpenMachineProject}
              onOpenSshProject={onOpenSshProject}
              onOpenRemoteDesktop={onOpenRemoteDesktop}
              accountOrigin={accountOrigin}
              onAccountSessionChange={handleAccountSessionChange}
            />
          ) : null}
          {section === "plan" && planAvailable ? (
            <PlanSection
              accountOrigin={planAuth.origin}
              accountSessionToken={planAuth.token}
              onUnavailable={hidePlanSection}
            />
          ) : null}
        </div>
      </main>
    </div>
  );
}

interface NavItem {
  id: SectionId;
  label: string;
  icon: ComponentType<{ className?: string }>;
  iconClass: string;
  keywords: string;
}

interface NavGroup {
  heading: string;
  items: NavItem[];
}

const NAV_GROUPS: NavGroup[] = [
  {
    heading: "Workspace",
    items: [
      { id: "general", label: "General", icon: Settings2, iconClass: "bg-[#5856d6]", keywords: "general startup tab sidebar behavior update cli" },
      { id: "appearance", label: "Appearance", icon: Palette, iconClass: "bg-[#a2845e]", keywords: "appearance theme color dark light t3code" },
      { id: "terminal", label: "Terminal", icon: TerminalSquare, iconClass: "bg-[#34c759]", keywords: "terminal font shell scrollback ghostty" },
      { id: "shortcuts", label: "Keyboard Shortcuts", icon: Keyboard, iconClass: "bg-[#8e8e93]", keywords: "keyboard shortcuts hotkey keybinding chord" },
    ],
  },
  {
    heading: "Agents",
    items: [
      { id: "chat", label: "Chat", icon: MessageSquare, iconClass: "bg-[#0a84ff]", keywords: "chat display tool calls math screen reader" },
      { id: "agents", label: "Agents", icon: Bot, iconClass: "bg-[#af52de]", keywords: "agents cli codex claude default supervisor" },
      { id: "voice", label: "Voice", icon: Mic, iconClass: "bg-[#ff9f0a]", keywords: "voice dictation speech api key realtime" },
    ],
  },
  {
    heading: "Connections",
    items: [
      { id: "remote", label: "Remote", icon: Radio, iconClass: "bg-[#30b0c7]", keywords: "remote machine ssh pairing discovered tailscale" },
      { id: "browser", label: "Browser", icon: Globe, iconClass: "bg-[#5e5ce6]", keywords: "browser engine default extensions passwords sync site" },
      { id: "notifications", label: "Notifications", icon: Bell, iconClass: "bg-[#ff453a]", keywords: "notifications sound volume bell alert" },
    ],
  },
  {
    heading: "Account",
    items: [
      { id: "plan", label: "Plan", icon: CreditCard, iconClass: "bg-[#30d158]", keywords: "plan usage billing subscription account" },
      { id: "vault", label: "Vault", icon: KeyRound, iconClass: "bg-[#ffd60a]", keywords: "vault secrets keys devices audit mcp" },
      { id: "permissions", label: "Permissions", icon: Shield, iconClass: "bg-[#66d4cf]", keywords: "permissions screen recording accessibility microphone" },
    ],
  },
];

function NavCategoryHeading({ children }: { children: ReactNode }) {
  return (
    <div className="mb-1 mt-5 px-2.5 text-[11px] font-semibold uppercase tracking-[0.06em] text-muted-foreground/60 first:mt-0">
      {children}
    </div>
  );
}

function NavButton({
  active,
  disabled,
  icon,
  iconClass,
  label,
  onClick,
}: {
  active: boolean;
  disabled?: boolean;
  icon: ReactNode;
  iconClass?: string;
  label: string;
  onClick: () => void;
}) {
  return (
    <button
      type="button"
      onClick={onClick}
      disabled={disabled}
      aria-current={active ? "page" : undefined}
      title={disabled ? `${label} is not available yet` : undefined}
      className={`no-drag flex h-[38px] w-full items-center gap-2.5 rounded-md px-2.5 text-left text-[13px] transition-colors ${
        active
          ? "bg-accent font-medium text-foreground"
          : disabled
            ? "cursor-not-allowed text-muted-foreground/45"
            : "text-muted-foreground hover:bg-accent/60 hover:text-foreground"
      }`}
    >
      <span className={`flex size-[22px] shrink-0 items-center justify-center rounded-[6px] text-white ${disabled ? "opacity-40 saturate-0" : ""} ${iconClass ?? ""} [&>svg]:size-[13px]`}>
        {icon}
      </span>
      {label}
    </button>
  );
}

export { GeneralSection, GeneralSection as GeneralSettings, SoftwareUpdateCard, CliLauncherCard } from "./settings/GeneralSection";
export { AppearanceSection, AppearanceSection as AppearanceSettings } from "./settings/AppearanceSection";
export { TerminalSection, TerminalSection as TerminalSettings } from "./settings/TerminalSection";
export { ShortcutsSection, ShortcutsSection as ShortcutSettings } from "./settings/ShortcutsSection";
export { AgentsSection, AgentsSection as AgentsSettings } from "./settings/AgentsSection";
export { BrowserSection, BrowserSection as BrowserSettings, BrowserSection as BrowserSettingsPanel } from "./settings/BrowserSection";
export { VaultSection, VaultSection as VaultSettings } from "./settings/VaultSection";
export { NotificationsSection, NotificationsSection as NotificationSettings } from "./settings/NotificationsSection";
export { RemoteAccessSection, RemoteAccessSection as RemoteAccessSettings } from "./settings/RemoteAccessSection";
