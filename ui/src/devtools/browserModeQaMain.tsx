// Browser-rendered harness for Maho Browser mode: mounts all real Maho surfaces over mocked IPC.
// Supports legacy params (`?state=empty|page`, `?theme=light|dark`, `?open=command|agent`)
// plus `?view=<surface>` for comprehensive OpenGestalt multi-surface visual auditing:
//   sidebar | create-space | canvas-split | canvas-empty | canvas-error |
//   command-bar | command-bar-multi | command-bar-ask | tab-switcher |
//   library-archive | library-downloads | library-bookmarks | library-history | library-spaces |
//   agent-surfaces | agent-chat | mini-media | mini-compact
import { mockIPC, mockWindows } from "@tauri-apps/api/mocks";
import React, { useEffect } from "react";
import ReactDOM from "react-dom/client";

import "../index.css";
import "../settings-runtime.css";
import { applyAppearanceSettings, loadAppearanceSettings } from "../lib/appearanceSettings";
import { browserMediaStore } from "../lib/browserMedia";
import { BROWSER_MODE_SHORTCUT_EVENT, useMahoBrowserShell } from "../components/browser/maho/MahoBrowserShell";
import type { BrowserAgentActivity } from "../components/browser/maho/MahoAgentControl";
import { MahoLibraryMode, type MahoLibraryCategory } from "../components/browser/maho/MahoLibraryMode";
import { spacePaletteStyle } from "../components/browser/maho/mahoSpacePalette";
import { useMahoThemeBase } from "../components/browser/maho/mahoThemeBase";
import { APPEARANCE_SETTINGS_STORAGE_KEY } from "../lib/storageKeys";
import { browserStore } from "../state/browserStore";
import type { DownloadRecord } from "../lib/browserTauri";
import type { BookmarksView, HostHistoryEntry } from "../lib/browserLibrary";

const params = new URLSearchParams(window.location.search);
const t3Theme = params.get("t3theme")?.trim() || null;
const theme = params.get("theme") === "light" ? "light" : "dark";
const view = params.get("view") ?? "";
const now = Date.now();

const storedAppearance =
  t3Theme === "charcoal" || t3Theme === "dark" || t3Theme === "light"
    ? { theme: t3Theme, customThemes: [], activeCustomThemeId: null }
    : t3Theme
      ? { theme, customThemes: [], activeCustomThemeId: t3Theme }
      : { theme, customThemes: [], activeCustomThemeId: null };

document.documentElement.dataset.theme = theme;
window.localStorage.setItem(APPEARANCE_SETTINGS_STORAGE_KEY, JSON.stringify(storedAppearance));
applyAppearanceSettings(loadAppearanceSettings());

const MOCK_DOWNLOADS: DownloadRecord[] = [
  {
    id: "dl-1",
    url: "https://releases.ferryx.dev/builds/ferryx-2026.12.24-arm64.dmg",
    filePath: "/Users/indo/Downloads/ferryx-2026.12.24-arm64.dmg",
    status: "inProgress",
    totalBytes: 128_000_000,
    receivedBytes: 82_400_000,
    createdAtMs: now - 45_000,
    updatedAtMs: now - 1_000,
    canPause: true,
    canCancel: true,
  },
  {
    id: "dl-2",
    url: "https://cdn.w3.org/specs/css-color-5-spec.pdf",
    filePath: "/Users/indo/Downloads/css-color-5-spec.pdf",
    status: "completed",
    totalBytes: 4_820_000,
    receivedBytes: 4_820_000,
    createdAtMs: now - 3_600_000,
    updatedAtMs: now - 3_550_000,
  },
  {
    id: "dl-3",
    url: "https://assets.example.com/design-tokens-v4.zip",
    filePath: "/Users/indo/Downloads/design-tokens-v4.zip",
    status: "completed",
    totalBytes: 18_400_000,
    receivedBytes: 18_400_000,
    createdAtMs: now - 26 * 3_600_000,
    updatedAtMs: now - 26 * 3_600_000,
  },
  {
    id: "dl-4",
    url: "https://artifacts.internal.dev/nightly-symbols.tar.gz",
    filePath: "/Users/indo/Downloads/nightly-symbols.tar.gz",
    status: "failed",
    totalBytes: 64_000_000,
    receivedBytes: 11_200_000,
    failure: "network",
    error: "Connection reset by peer",
    createdAtMs: now - 2 * 86_400_000,
    updatedAtMs: now - 2 * 86_400_000,
  },
];

const MOCK_BOOKMARKS: BookmarksView = {
  tree: {
    version: 1,
    folders: [
      { id: "bm-f1", name: "Engineering", parentId: "bar", position: 0, createdAt: now - 86_400_000 },
    ],
    bookmarks: [
      { id: "bm-1", title: "Ferryx Architecture Notes", url: "https://github.com/Indosaram/ferryx/blob/main/AGENTS.md", parentId: "bar", position: 0, createdAt: now - 72_000_000 },
      { id: "bm-2", title: "Tauri v2 Plugin Reference", url: "https://v2.tauri.app/reference/javascript/api/", parentId: "bar", position: 1, createdAt: now - 64_000_000 },
      { id: "bm-3", title: "MDN CSS Nesting & Color Mix", url: "https://developer.mozilla.org/en-US/docs/Web/CSS/color_value/color-mix", parentId: "bar", position: 2, createdAt: now - 48_000_000 },
      { id: "bm-4", title: "WCAG 2.2 Contrast Guidelines", url: "https://www.w3.org/WAI/WCAG22/Understanding/contrast-minimum.html", parentId: "bar", position: 3, createdAt: now - 24_000_000 },
    ],
  },
  recovery: null,
};

const MOCK_HISTORY: HostHistoryEntry[] = [
  { url: "https://github.com/Indosaram/ferryx/pulls", title: "Pull requests · Indosaram/ferryx", visitCount: 18, lastVisitedAt: now - 12 * 60_000, frecency: 98 },
  { url: "https://linear.app/ferryx/view/active", title: "Active Cycle · Linear", visitCount: 14, lastVisitedAt: now - 35 * 60_000, frecency: 92 },
  { url: "https://developer.mozilla.org/en-US/docs/Web/API/Popover_API", title: "Popover API - Web APIs | MDN", visitCount: 6, lastVisitedAt: now - 2 * 3_600_000, frecency: 78 },
  { url: "https://vercel.com/dashboard", title: "Deployments · Vercel", visitCount: 9, lastVisitedAt: now - 5 * 3_600_000, frecency: 74 },
  { url: "https://crates.io/crates/wgpu", title: "wgpu - crates.io", visitCount: 4, lastVisitedAt: now - 27 * 3_600_000, frecency: 61 },
];

mockWindows("main");
mockIPC((command) => {
  if (command === "cmd_browser_download_list") return MOCK_DOWNLOADS;
  if (command === "cmd_browser_list") return [];
  if (command === "cmd_browser_bookmarks_get") return MOCK_BOOKMARKS;
  if (command === "cmd_browser_history_list" || command === "cmd_browser_history_suggest") return MOCK_HISTORY;
  if (command === "cmd_browser_capture_thumbnail") return "";
  if (command === "cmd_browser_workspace_ensure") {
    return { workspaceId: "app.ferryx-browser", cwd: "/tmp/ferryx-browser-qa" };
  }
  if (command === "cmd_terminal_list") return [];
  if (command === "cmd_agents_detect") {
    return [{ name: "claude", available: true, version: "1.0.0", path: "/usr/local/bin/claude" }];
  }
  if (command === "cmd_terminal_spawn") {
    return {
      sessionId: "qa-browser-chat-session-1",
      daemonEpoch: "qa-epoch-1",
      session: { cwd: "/tmp/ferryx-browser-qa" },
    };
  }
  if (command === "cmd_supervisor_converse") {
    return {
      reply: {
        id: "qa-reply-1",
        text: "Inspected the page via browser tools and ready for your next step.",
        createdAt: Date.now(),
      },
    };
  }
  return null;
});

function seedFullBrowserStore() {
  const defaultSpaceId = browserStore.getState().activeSpaceId;
  browserStore.renameSpace(defaultSpaceId, "Workspace");
  browserStore.recolorSpace(defaultSpaceId, "#2e8de6");
  browserStore.setSpaceIcon(defaultSpaceId, "Code");

  const research = browserStore.createSpace({ name: "Research", color: "#8a2ee6", icon: "BookOpen" });
  const personal = browserStore.createSpace({ name: "Personal", color: "#e62e86", icon: "House" });

  // Favorites (4 tiles)
  const favs = [
    { browserId: "fav-gh", url: "https://github.com/Indosaram/ferryx", title: "GitHub" },
    { browserId: "fav-lin", url: "https://linear.app/ferryx", title: "Linear" },
    { browserId: "fav-tauri", url: "https://v2.tauri.app/start/", title: "Tauri 2" },
    { browserId: "fav-vercel", url: "https://vercel.com/dashboard", title: "Vercel" },
  ];
  for (const fav of favs) {
    browserStore.upsertTab({ ...fav, spaceId: defaultSpaceId, section: "favorite" });
  }

  // Pinned + Folder
  const folder = browserStore.createFolder({ spaceId: defaultSpaceId, name: "Design & Specs" });
  browserStore.upsertTab({
    browserId: "pin-rfc",
    url: "https://docs.ferryx.dev/browser/maho-spec",
    title: "Maho Browser Architecture",
    spaceId: defaultSpaceId,
    section: "pinned",
  });
  browserStore.upsertTab({
    browserId: "pin-figma",
    url: "https://www.figma.com/file/maho-tokens",
    title: "Token Matrix & Contrast Audit",
    spaceId: defaultSpaceId,
    section: "pinned",
    folderId: folder.ok ? folder.value.id : undefined,
  });
  browserStore.upsertTab({
    browserId: "pin-mdn",
    url: "https://developer.mozilla.org/en-US/docs/Web/CSS",
    title: "MDN CSS Reference",
    spaceId: defaultSpaceId,
    section: "pinned",
    folderId: folder.ok ? folder.value.id : undefined,
  });

  // Today tabs
  const todayTabs = [
    {
      browserId: "gh",
      url: "https://github.com/Indosaram/ferryx/pull/412",
      title: "feat(browser): refine Maho surfaces & focus rings",
      canGoBack: true,
      canGoForward: false,
      agentControlled: view === "agent-surfaces" || view === "agent-chat",
      worktreeTag: { workspaceId: "ws-1", worktreePath: "/Volumes/T9-Mac/project/ferryx", label: "main" },
    },
    {
      browserId: "docs",
      url: "https://v2.tauri.app/develop/calling-rust/",
      title: "Calling Rust from the Frontend · Tauri",
      canGoBack: true,
      canGoForward: true,
    },
    {
      browserId: "mdn",
      url: "https://developer.mozilla.org/en-US/docs/Web/Accessibility/ARIA",
      title: "ARIA Roles & States · MDN Web Docs",
      suspended: true,
    },
    {
      browserId: "err-tab",
      url: "https://staging.internal.dev/preview",
      title: "Staging Preview",
      hydrationError: view === "canvas-error" || view === "sidebar" ? "BROWSER_ENGINE_EXITED" : undefined,
    },
  ];
  for (const tab of todayTabs) {
    browserStore.upsertTab({ ...tab, spaceId: defaultSpaceId, section: "today" });
  }
  if (view === "canvas-error" || view === "sidebar") {
    browserStore.setState((current) => {
      const errTab = current.tabs["err-tab"];
      if (!errTab) return current;
      return {
        ...current,
        tabs: { ...current.tabs, "err-tab": { ...errTab, hydrationError: "BROWSER_ENGINE_EXITED" } },
      };
    });
  }

  // Secondary space tabs (for Library -> Spaces)
  if (research.ok) {
    browserStore.upsertTab({
      browserId: "res-1",
      url: "https://arxiv.org/abs/2501.09123",
      title: "Closed-Loop UI Reinforcement Learning",
      spaceId: research.value.id,
      section: "today",
    });
  }
  if (personal.ok) {
    browserStore.upsertTab({
      browserId: "per-1",
      url: "https://music.youtube.com/watch?v=ambient-focus",
      title: "Midnight Lo-Fi Instrumental Session",
      spaceId: personal.value.id,
      section: "today",
    });
  }

  // Archive entries (for Library -> Archive)
  browserStore.setState((current) => ({
    ...current,
    archive: [
      {
        tab: {
          browserId: "arc-1",
          spaceId: defaultSpaceId,
          url: "https://webkit.org/blog/15865/introducing-css-anchor-positioning/",
          title: "Introducing CSS Anchor Positioning",
          section: "today",
          order: 0,
          lastActiveAt: now - 3_600_000,
        },
        archivedAt: now - 2 * 3_600_000,
        reason: "cleared",
      },
      {
        tab: {
          browserId: "arc-2",
          spaceId: defaultSpaceId,
          url: "https://tailwindcss.com/docs/customizing-colors",
          title: "Customizing Colors - Tailwind CSS",
          section: "today",
          order: 1,
          lastActiveAt: now - 25 * 3_600_000,
        },
        archivedAt: now - 26 * 3_600_000,
        reason: "closed",
      },
      {
        tab: {
          browserId: "arc-3",
          spaceId: defaultSpaceId,
          url: "https://www.radix-ui.com/primitives/docs/components/dialog",
          title: "Dialog – Radix Primitives",
          section: "today",
          order: 2,
          lastActiveAt: now - 4 * 86_400_000,
        },
        archivedAt: now - 4 * 86_400_000,
        reason: "cleared",
      },
    ],
  }));

  if (view === "canvas-error") {
    browserStore.touch("err-tab");
  } else {
    browserStore.touch("docs");
    browserStore.touch("gh");
  }

  if (view === "mini-media" || view === "mini-compact") {
    browserStore.upsertTab({
      browserId: "mini:peek-1",
      url: "https://docs.rs/tauri/latest/tauri/webview/struct.Webview.html",
      title: "Webview in tauri::webview - Rust",
      spaceId: defaultSpaceId,
      section: "today",
    });
    browserStore.setMini("mini:peek-1");
    browserMediaStore.apply({
      browserId: "docs",
      title: "Ambient Study — Tape Loop 04",
      artist: "Nils Frahm · Spaces",
      album: "Spaces",
      artworkUrl: "",
      playing: true,
      muted: false,
      hasMedia: true,
      sessionId: "media-qa-1",
      positionMs: 94_000,
      durationMs: 248_000,
      canSeek: true,
      canPrevious: true,
      canNext: true,
    });
  }
}

const isEmptyView = params.get("state") === "empty" || view === "canvas-empty";
if (!isEmptyView) {
  seedFullBrowserStore();
}

const idleActivity: BrowserAgentActivity = {
  activeTasks: [],
  pendingApprovals: [],
  controlledBrowserIds: [],
  handoffRequests: [],
  badgeCount: 0,
  errorCode: null,
  busy: false,
  controllers: [],
  controllerLabelFor: () => null,
  controllerIdFor: () => null,
  taskStatusFor: () => "running",
  planeFor: () => "embedded",
  receiptFor: () => null,
  stateFor: () => "idle",
  takeOver: async () => undefined,
  doneHandoff: async () => undefined,
  respondToHelp: async () => undefined,
  revokeController: async () => undefined,
  resolveApproval: async () => undefined,
};

const activeAgentActivity: BrowserAgentActivity = {
  activeTasks: [
    {
      browserId: "gh",
      title: "feat(browser): refine Maho surfaces & focus rings",
      controllerId: "ctrl-claude",
      controllerLabel: "Claude Code",
      status: "running",
      plane: "mcp",
      receiptSummary: "Clicked 'Files changed' tab (14 files)",
      isBackgroundTab: false,
    },
    {
      browserId: "docs",
      title: "Calling Rust from the Frontend · Tauri",
      controllerId: "ctrl-codex",
      controllerLabel: "Codex CLI",
      status: "waiting",
      plane: "cli",
      receiptSummary: "Waiting for form confirmation",
      isBackgroundTab: true,
    },
    {
      browserId: "mdn",
      title: "ARIA Roles & States · MDN Web Docs",
      controllerId: "ctrl-claude",
      controllerLabel: "Claude Code",
      status: "done",
      plane: "mcp",
      receiptSummary: "Extracted 12 combobox roles",
      isBackgroundTab: true,
    },
  ],
  pendingApprovals: [
    {
      id: "apr-1",
      kind: "originGrant",
      controller: "ctrl-claude",
      origin: "https://github.com",
      breadth: "exact",
      scopes: ["read", "interact"],
      expiresInMs: 60_000,
    },
  ],
  controlledBrowserIds: ["gh", "docs"],
  handoffRequests: [
    {
      requestId: "hoff-1",
      browserId: "gh",
      reason: "Sign in with your passkey to approve deployment review",
      controllerLabel: "Claude Code",
    },
  ],
  badgeCount: 3,
  errorCode: null,
  busy: false,
  controllers: [
    {
      id: "ctrl-claude",
      label: "Claude Code",
      revoked: false,
      grants: [],
    },
  ],
  controllerLabelFor: (id) => (id === "gh" ? "Claude Code" : id === "docs" ? "Codex CLI" : null),
  controllerIdFor: (id) => (id === "gh" ? "ctrl-claude" : id === "docs" ? "ctrl-codex" : null),
  taskStatusFor: (id) => (id === "docs" ? "waiting" : id === "mdn" ? "done" : "running"),
  planeFor: (id) => (id === "docs" ? "cli" : "mcp"),
  receiptFor: (id) => (id === "gh" ? "Clicked 'Files changed' tab (14 files)" : null),
  stateFor: (id) => (id === "gh" ? "acting" : id === "docs" ? "waitingApproval" : "idle"),
  takeOver: async () => undefined,
  doneHandoff: async () => undefined,
  respondToHelp: async () => undefined,
  revokeController: async () => undefined,
  resolveApproval: async () => undefined,
};

const activity = view === "agent-surfaces" || view === "agent-chat" ? activeAgentActivity : idleActivity;

function libraryCategoryForView(v: string): MahoLibraryCategory | null {
  if (v === "library-archive") return "archive";
  if (v === "library-downloads") return "downloads";
  if (v === "library-bookmarks") return "bookmarks";
  if (v === "library-history") return "history";
  if (v === "library-spaces") return "spaces";
  return null;
}

function Harness() {
  const shell = useMahoBrowserShell({
    active: true,
    drawerOpen: true,
    activity,
    onOpenBesideTerminal: () => undefined,
  });

  useEffect(() => {
    const timers: number[] = [];
    const schedule = (fn: () => void, ms = 120) => {
      timers.push(window.setTimeout(fn, ms));
    };

    if (params.get("open") === "command" || view === "command-bar") {
      schedule(() => {
        window.dispatchEvent(new CustomEvent(BROWSER_MODE_SHORTCUT_EVENT, { detail: { action: "command-bar" } }));
      });
    } else if (view === "command-bar-multi") {
      schedule(() => {
        window.dispatchEvent(new CustomEvent(BROWSER_MODE_SHORTCUT_EVENT, { detail: { action: "new-tab" } }));
      });
    } else if (view === "command-bar-ask") {
      schedule(() => {
        window.dispatchEvent(new CustomEvent(BROWSER_MODE_SHORTCUT_EVENT, { detail: { action: "command-bar" } }));
        schedule(() => {
          const btn = document.querySelector<HTMLButtonElement>('button[aria-label="Choose search mode or engine"]');
          btn?.click();
          schedule(() => {
            const buttons = Array.from(document.querySelectorAll<HTMLButtonElement>(".maho-command-picker button"));
            buttons.find((b) => b.textContent?.includes("Ask Agent"))?.click();
            schedule(() => {
              document.querySelector<HTMLButtonElement>('button[aria-label="Choose search mode or engine"]')?.click();
            }, 60);
          }, 60);
        }, 80);
      });
    } else if (view === "tab-switcher") {
      schedule(() => {
        window.dispatchEvent(new CustomEvent(BROWSER_MODE_SHORTCUT_EVENT, { detail: { action: "switcher-next" } }));
      });
    } else if (view === "create-space") {
      schedule(() => {
        document.querySelector<HTMLButtonElement>('button[aria-label="Create Space"]')?.click();
        schedule(() => {
          document.querySelector<HTMLButtonElement>('button[aria-label="Choose space icon"]')?.click();
        }, 80);
      });
    } else if (view === "canvas-split") {
      schedule(() => {
        document.querySelector<HTMLButtonElement>('button[aria-label="Split view"]')?.click();
      });
    } else if (params.get("open") === "agent" || view === "agent-surfaces") {
      schedule(() => {
        document.querySelector<HTMLButtonElement>('[data-testid="maho-contents-header-ask-agent"]')?.click();
      });
    } else if (view === "agent-chat") {
      schedule(() => {
        document.querySelector<HTMLButtonElement>('[data-testid="maho-contents-header-ask-agent"]')?.click();
        schedule(() => {
          document.querySelector<HTMLElement>('[data-testid="maho-browser-chat-panel"]')?.focus();
        }, 120);
      });
    } else if (view === "mini-compact") {
      schedule(() => {
        document.querySelector<HTMLButtonElement>('button[aria-label="Compact Mini window"]')?.click();
      }, 120);
    }

    return () => {
      for (const id of timers) window.clearTimeout(id);
    };
  }, []);

  const themeBase = useMahoThemeBase(theme);
  const libCat = libraryCategoryForView(view);
  if (libCat) {
    return (
      <div className="flex h-screen w-screen overflow-hidden bg-background text-foreground">
        <div className="w-12 shrink-0 border-r border-border bg-sidebar" data-testid="harness-activity-rail" />
        <div
          className="relative flex h-full w-[472px] shrink-0 border-r border-border"
          data-maho-space="space-default"
          data-maho-scheme={theme}
          style={spacePaletteStyle("#2e8de6", theme, themeBase) as React.CSSProperties}
        >
          <MahoLibraryMode
            store={browserStore}
            defaultCategory={libCat}
            onClose={() => undefined}
            onOpenTab={() => undefined}
            onOpenUrl={() => undefined}
          />
        </div>
        {shell.canvas}
      </div>
    );
  }

  return (
    <div
      className={`flex h-screen w-screen overflow-hidden bg-background text-foreground ${view === "mini-media" ? "qa-expand-now-playing" : ""}`}
    >
      {view === "mini-media" ? (
        <style>{`.qa-expand-now-playing .maho-now-playing__metadata { display: block !important; }`}</style>
      ) : null}
      <div className="w-12 shrink-0 border-r border-border bg-sidebar" data-testid="harness-activity-rail" />
      {shell.drawer}
      {shell.canvas}
      {shell.overlays}
    </div>
  );
}

const el = document.getElementById("root");
if (el) {
  ReactDOM.createRoot(el).render(
    <React.StrictMode>
      <Harness />
    </React.StrictMode>,
  );
}
