import { useCallback, useEffect, useMemo, useRef, useState, useSyncExternalStore, type ComponentType, type ReactNode } from "react";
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
  Plug,
  Radio,
  Search,
  Settings2,
  Shield,
  TerminalSquare,
  User,
} from "lucide-react";

import { isMacShortcutPlatform } from "../lib/shortcuts";
import { useAdvancedFeatures } from "../lib/advancedFeatures";
import { listBrowsers, onBrowserSessionCreated } from "../lib/browserTauri";
import { browserViewportCoordinator } from "../lib/browserViewportCoordinator";
import { listWorkspaceSnapshots, subscribeWorkspaceSnapshots } from "../state/workspaceSnapshotCache";
import { useBrowserStore } from "../state/browserStore";
import { useShortcutOverrides, useShortcutPreset } from "../lib/shortcutOverrides";
import { DEFAULT_TERMINAL_SETTINGS, useTerminalSettings } from "../lib/terminalSettings";
import { ACCOUNT_SESSION_CHANGED_EVENT, getConfiguredAccountOrigin, getStoredAccountSessionToken } from "../remote/accountSession";
import { AccountSection, formatOriginHost } from "./settings/AccountSection";
import { AgentAccountsSection } from "./settings/AgentAccountsSection";
import { AgentsSection } from "./settings/AgentsSection";
import { SessionSummarySettings } from "./settings/SessionSummarySettings";
import { AppearanceSection } from "./settings/AppearanceSection";
import { BrowserSection } from "./settings/BrowserSection";
import { ChatSection } from "./settings/ChatSection";
import { GeneralSection } from "./settings/GeneralSection";
import { McpSection } from "./settings/McpSection";
import { NotificationsSection } from "./settings/NotificationsSection";
import { PermissionsSection } from "./settings/PermissionsSection";
import { VoiceSection } from "./settings/VoiceSection";
import { PlanSection } from "./settings/PlanSection";
import { RemoteSection } from "./settings/RemoteSection";
import type { MachineProjectTarget, RemoteContext } from "../lib/machineNavigation";
import { ShortcutsSection } from "./settings/ShortcutsSection";
import { TerminalSection } from "./settings/TerminalSection";
import { VaultSection } from "./settings/VaultSection";
import { Button } from "./ui/button";
import { SETTINGS_NAV_GROUPS } from "./settings/sections";
import type { SectionId } from "./settings/types";

export type SettingsDialogProps = {
  open: boolean;
  onClose: () => void;
  initialSection?: SectionId;
  initialAnchor?: string;
  navigationNonce?: number;
  hasActiveWorkspaceBrowser?: boolean;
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
  "account",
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
  "mcp",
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

function hasWorktreeBrowserSession(): boolean {
  for (const [, state] of listWorkspaceSnapshots()) {
    if (state.layout.tabs.some((tab) => tab.kind === "browser")) return true;
    for (const tabLayout of Object.values(state.layout.layoutsByTabId)) {
      for (const content of Object.values(tabLayout.contentsByLeafId ?? {})) {
        if (content?.kind === "browser") return true;
      }
    }
  }
  return false;
}

function SettingsDialogBody({ onClose, initialSection, initialAnchor, navigationNonce, hasActiveWorkspaceBrowser = false, onOpenSshProject, onOpenMachineProject, onOpenRemoteDesktop, remoteContext, accountOrigin, globalHotkeyStatus }: SettingsDialogBodyProps) {
  const { settings, localSettings, nativePreferences, updateSettings, refreshNativePreferences } = useTerminalSettings();
  const [planAuth, setPlanAuth] = useState<PlanAuth>(() => resolvePlanAuth(accountOrigin));
  const [planUnavailable, setPlanUnavailable] = useState(false);
  const planAvailable = planAuth.token !== null && !planUnavailable;
  useEffect(() => {
    const syncAuth = () => {
      const next = resolvePlanAuth(accountOrigin);
      setPlanAuth((prev) => (prev.origin === next.origin && prev.token === next.token ? prev : next));
      setPlanUnavailable(false);
    };
    window.addEventListener(ACCOUNT_SESSION_CHANGED_EVENT, syncAuth);
    window.addEventListener("storage", syncAuth);
    return () => {
      window.removeEventListener(ACCOUNT_SESSION_CHANGED_EVENT, syncAuth);
      window.removeEventListener("storage", syncAuth);
    };
  }, [accountOrigin]);
  const [section, setSection] = useState<SectionId>(() =>
    resolveInitialSection(initialSection),
  );
  useEffect(() => {
    if (initialSection !== undefined) {
      setSection(resolveInitialSection(initialSection));
    }
  }, [initialSection, navigationNonce]);
  const lastScrolledAnchorKeyRef = useRef<string | null>(null);
  useEffect(() => {
    if (!initialAnchor) {
      lastScrolledAnchorKeyRef.current = null;
      return;
    }
    const anchorKey = `${navigationNonce ?? 0}::${initialAnchor}`;
    if (lastScrolledAnchorKeyRef.current === anchorKey) return;
    const raf = window.requestAnimationFrame(() => {
      const el = document.getElementById(initialAnchor);
      if (el) {
        lastScrolledAnchorKeyRef.current = anchorKey;
        el.scrollIntoView({ block: "start" });
      }
    });
    return () => window.cancelAnimationFrame(raf);
  }, [initialAnchor, navigationNonce, section]);
  const isMac = isMacShortcutPlatform();
  const advancedFeatures = useAdvancedFeatures();
  const hasStoreBrowser = useBrowserStore(
    (state) =>
      Object.keys(state.tabs).length > 0 ||
      state.miniBrowserId !== null ||
      Object.keys(state.splitAttachments).length > 0,
  );
  const hasWorktreeBrowser = useSyncExternalStore(
    subscribeWorkspaceSnapshots,
    hasWorktreeBrowserSession,
    hasWorktreeBrowserSession,
  );
  const hasMountedBrowserPane = useSyncExternalStore(
    browserViewportCoordinator.subscribeClaims,
    browserViewportCoordinator.hasActiveClaims,
    () => false,
  );
  const [hasHostBrowserSession, setHasHostBrowserSession] = useState(false);
  useEffect(() => {
    let disposed = false;
    let unlisten: (() => void) | undefined;
    void Promise.resolve()
      .then(() => listBrowsers())
      .then((sessions) => {
        if (!disposed) setHasHostBrowserSession(Array.isArray(sessions) && sessions.length > 0);
      })
      .catch(() => {
        if (!disposed) setHasHostBrowserSession(false);
      });
    void Promise.resolve()
      .then(() =>
        onBrowserSessionCreated(() => {
          if (!disposed) setHasHostBrowserSession(true);
        }),
      )
      .then((cleanup) => {
        if (disposed) cleanup?.();
        else unlisten = cleanup;
      })
      .catch(() => undefined);
    return () => {
      disposed = true;
      unlisten?.();
    };
  }, []);
  const allowBrowserSection =
    advancedFeatures ||
    initialSection === "browser" ||
    section === "browser" ||
    hasActiveWorkspaceBrowser ||
    hasMountedBrowserPane ||
    hasStoreBrowser ||
    hasWorktreeBrowser ||
    hasHostBrowserSession;
  const [navQuery, setNavQuery] = useState("");
  const isNavItemDisabled = useCallback(
    (id: SectionId) =>
      (id === "browser" && !allowBrowserSection) ||
      (id === "plan" && !planAvailable),
    [allowBrowserSection, planAvailable],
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
        <div className="flex min-h-0 flex-1 flex-col px-3 pb-3 pt-2">
          <button
            ref={backButtonRef}
            type="button"
            onClick={onClose}
            className="no-drag mb-3 flex h-9 w-full shrink-0 items-center gap-2 rounded-md px-2 text-left text-[14px] font-medium text-muted-foreground transition-colors hover:bg-accent hover:text-foreground"
          >
            <ArrowLeft className="size-4" />
            Back to app
          </button>
          <div className="mb-3 flex h-8 shrink-0 items-center gap-2 rounded-md border border-input bg-card px-2.5 text-muted-foreground">
            <Search className="size-3.5 shrink-0" />
            <input
              type="search"
              value={navQuery}
              onChange={(event) => setNavQuery(event.target.value)}
              placeholder="Search"
              aria-label="Search settings"
              className="w-full bg-transparent text-[13px] text-foreground placeholder:text-muted-foreground/70 focus:outline-none"
            />
          </div>
          <nav aria-label="Settings sections" className="min-h-0 flex-1 space-y-px overflow-y-auto scrollbar-sleek">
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
                    sub={
                      item.id === "account" && planAuth.token !== null
                        ? formatOriginHost(planAuth.origin)
                        : item.sub
                    }
                    statusDot={item.id === "account" && planAuth.token !== null}
                    onClick={() => setSection(item.id)}
                  />
                ))}
              </div>
            ))}
            {filteredNavGroups.length === 0 ? (
              <div className="py-8 text-center text-[13px] text-muted-foreground">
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
          {section === "account" ? (
            <AccountSection
              accountOrigin={accountOrigin}
              onAccountSessionChange={handleAccountSessionChange}
              onOpenPlan={planAvailable ? () => setSection("plan") : undefined}
              onOpenRemote={() => setSection("remote")}
            />
          ) : null}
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
              persistScrollbackAcrossReboots={settings.persistScrollbackAcrossReboots}
              copyOnSelect={localSettings.copyOnSelect}
              scrollOnOutput={localSettings.scrollOnOutput}
              cursorStyle={settings.cursorStyle}
              cursorBlink={settings.cursorBlink}
              ligatures={settings.ligatures}
              padding={settings.paddingX}
              backgroundOpacity={settings.backgroundOpacity}
              unsupportedGhosttyKeys={nativePreferences.unsupportedGhosttyKeys ?? []}
              source={terminalSource}
              sourcePath={nativePreferences.sourcePath}
              onFontFamily={(fontFamily) => updateSettings({ fontFamily })}
              onFontSize={(fontSize) => updateSettings({ fontSize })}
              onOptionAsAlt={(macosOptionAsAlt) => updateSettings({ macosOptionAsAlt })}
              onShell={(shell) => updateSettings({ shell })}
              onScrollback={(scrollback) => updateSettings({ scrollback })}
              onScrollbackCompression={(scrollbackCompression) => updateSettings({ scrollbackCompression })}
              onPersistScrollbackAcrossReboots={(persistScrollbackAcrossReboots) =>
                updateSettings({ persistScrollbackAcrossReboots })
              }
              onCopyOnSelect={(copyOnSelect) => updateSettings({ copyOnSelect })}
              onScrollOnOutput={(scrollOnOutput) => updateSettings({ scrollOnOutput })}
              onCursorStyle={(cursorStyle) => updateSettings({ cursorStyle })}
              onCursorBlink={(cursorBlink) => updateSettings({ cursorBlink })}
              onLigatures={(ligatures) => updateSettings({ ligatures })}
              onPadding={(padding) => updateSettings({ padding })}
              onBackgroundOpacity={(backgroundOpacity) => updateSettings({ backgroundOpacity })}
              onUseImported={() => {
                updateSettings({
                  fontFamily: null,
                  macosOptionAsAlt: null,
                  fontSize: null,
                  shell: null,
                  scrollback: DEFAULT_TERMINAL_SETTINGS.scrollback,
                  scrollbackCompression: null,
                  cursorStyle: null,
                  cursorBlink: null,
                  ligatures: null,
                  padding: null,
                  backgroundOpacity: null,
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
          {section === "mcp" ? <McpSection /> : null}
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
              onOpenAccount={() => setSection("account")}
              accountOrigin={accountOrigin}
              onAccountSessionChange={handleAccountSessionChange}
            />
          ) : null}
          {section === "plan" ? (
            planAvailable ? (
              <PlanSection
                accountOrigin={planAuth.origin}
                accountSessionToken={planAuth.token}
                onUnavailable={hidePlanSection}
              />
            ) : (
              <div className="flex flex-wrap items-center justify-between gap-3 rounded-[10px] border border-border bg-panel p-4 text-[13px] text-muted-foreground">
                <span>
                  Sign in to a Ferryx account in <span className="font-medium text-foreground">Account</span> settings to view your plan and usage.
                </span>
                <Button type="button" size="sm" variant="outline" onClick={() => setSection("account")}>
                  Go to Account
                </Button>
              </div>
            )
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
  /** One-line hint under the label, mirroring the section's purpose. */
  sub: string;
  keywords: string;
}

interface NavGroup {
  heading: string;
  items: NavItem[];
}

const SECTION_ICONS: Record<Exclude<SectionId, "ssh">, ComponentType<{ className?: string }>> = {
  account: User,
  general: Settings2,
  appearance: Palette,
  terminal: TerminalSquare,
  shortcuts: Keyboard,
  chat: MessageSquare,
  agents: Bot,
  voice: Mic,
  remote: Radio,
  mcp: Plug,
  browser: Globe,
  notifications: Bell,
  plan: CreditCard,
  vault: KeyRound,
  permissions: Shield,
};

const NAV_GROUPS: NavGroup[] = SETTINGS_NAV_GROUPS.map((group) => ({
  heading: group.heading,
  items: group.items.map((item) => ({
    ...item,
    icon: SECTION_ICONS[item.id as Exclude<SectionId, "ssh">] ?? Settings2,
  })),
}));

function NavCategoryHeading({ children }: { children: ReactNode }) {
  return (
    <h3 className="mb-1 mt-4 px-2.5 text-[11px] font-semibold uppercase tracking-[0.06em] text-muted-foreground first:mt-0">
      {children}
    </h3>
  );
}

function NavButton({
  active,
  disabled,
  icon,
  iconClass,
  label,
  sub,
  statusDot,
  onClick,
}: {
  active: boolean;
  disabled?: boolean;
  icon: ReactNode;
  iconClass?: string;
  label: string;
  sub: string;
  statusDot?: boolean;
  onClick: () => void;
}) {
  return (
    <button
      type="button"
      onClick={onClick}
      disabled={disabled}
      aria-current={active ? "page" : undefined}
      aria-label={label}
      title={disabled ? `${label} is not available yet` : undefined}
      className={`no-drag flex min-h-[46px] w-full items-center gap-2.5 rounded-md px-2.5 py-1.5 text-left transition-colors ${
        active
          ? "bg-accent"
          : disabled
            ? "cursor-not-allowed"
            : "hover:bg-accent/60"
      }`}
    >
      <span className={`flex size-[24px] shrink-0 items-center justify-center rounded-[6px] text-white ${disabled ? "opacity-40 saturate-0" : ""} ${iconClass ?? ""} [&>svg]:size-[14px]`}>
        {icon}
      </span>
      <span className="min-w-0">
        <span className={`flex items-center gap-1.5 truncate text-[14px] leading-[18px] ${
          active
            ? "font-medium text-foreground"
            : disabled
              ? "text-muted-foreground/60"
              : "text-foreground"
        }`}>
          <span className="truncate">{label}</span>
          {statusDot ? <span aria-hidden="true" className="size-1.5 shrink-0 rounded-full bg-status-success" /> : null}
        </span>
        <span className={`block truncate text-[12px] leading-[16px] ${disabled ? "text-muted-foreground/60" : "text-muted-foreground"}`}>
          {sub}
        </span>
      </span>
    </button>
  );
}

export { AccountSection } from "./settings/AccountSection";

export { GeneralSection, GeneralSection as GeneralSettings, SoftwareUpdateCard, CliLauncherCard } from "./settings/GeneralSection";
export { AppearanceSection, AppearanceSection as AppearanceSettings } from "./settings/AppearanceSection";
export { TerminalSection, TerminalSection as TerminalSettings } from "./settings/TerminalSection";
export { ShortcutsSection, ShortcutsSection as ShortcutSettings } from "./settings/ShortcutsSection";
export { AgentsSection, AgentsSection as AgentsSettings } from "./settings/AgentsSection";
export { BrowserSection, BrowserSection as BrowserSettings, BrowserSection as BrowserSettingsPanel } from "./settings/BrowserSection";
export { VaultSection, VaultSection as VaultSettings } from "./settings/VaultSection";
export { NotificationsSection, NotificationsSection as NotificationSettings } from "./settings/NotificationsSection";
export { McpSection, McpSection as McpSettings } from "./settings/McpSection";
export { RemoteAccessSection, RemoteAccessSection as RemoteAccessSettings } from "./settings/RemoteAccessSection";
