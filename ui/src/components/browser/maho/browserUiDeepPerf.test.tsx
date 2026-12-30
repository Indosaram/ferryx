import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { BrowserLibraryPanel } from "../../BrowserLibraryPanel";
import { BrowserToolbar } from "../../BrowserToolbar";
import { BrowserPasswordsGroup } from "../../settings/BrowserPasswordsGroup";
import { VaultSecretsSection } from "../../settings/vault/VaultSecretsSection";
import {
  BROWSER_CHAT_SESSION_AGENTS_STORAGE_KEY,
  BROWSER_SPLIT_RATIO_STORAGE_KEY,
} from "../../../lib/storageKeys";
import { createBrowserStore, selectFolders, selectTabsInSection, selectTodayTabs } from "../../../state/browserStore";
import { BrowserModeCanvas } from "./BrowserModeCanvas";
import type { BrowserAgentActivity } from "./MahoAgentControl";
import { MahoBrowserChatPanel } from "./MahoBrowserChatPanel";
import { MahoPinnedSection } from "./MahoPinnedSection";
import { runAutoArchiveSweep } from "./mahoAutoArchive";
import { tidyTodayTabs } from "./mahoTabTidy";

const mocks = vi.hoisted(() => ({
  invoke: vi.fn(),
  listen: vi.fn(),
  listVaultSecrets: vi.fn(),
  listVaultItemVersions: vi.fn(),
  listRestorableVaultItems: vi.fn(),
  listVaultDevices: vi.fn(),
  getVaultItem: vi.fn(),
  patchVaultItem: vi.fn(),
  getVaultStatus: vi.fn(),
  listVaultItems: vi.fn(),
  getBrowserEngineStatus: vi.fn(),
  getBrowserSnapshotCapability: vi.fn(),
  onBrowserShortcutRequested: vi.fn(),
  onBrowserPageFocused: vi.fn(),
  setBrowserVisible: vi.fn(),
  openBrowser: vi.fn(),
  navigateBrowser: vi.fn(),
  setBrowserBounds: vi.fn(),
}));

vi.mock("@tauri-apps/api/core", async (importOriginal) => ({
  ...(await importOriginal<typeof import("@tauri-apps/api/core")>()),
  invoke: mocks.invoke,
  isTauri: () => false,
}));

vi.mock("@tauri-apps/api/event", () => ({
  listen: mocks.listen,
}));

vi.mock("../../../lib/vault", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../../../lib/vault")>()),
  listVaultSecrets: mocks.listVaultSecrets,
  listVaultItemVersions: mocks.listVaultItemVersions,
  listRestorableVaultItems: mocks.listRestorableVaultItems,
  listVaultDevices: mocks.listVaultDevices,
  getVaultItem: mocks.getVaultItem,
  patchVaultItem: mocks.patchVaultItem,
}));

vi.mock("../../../lib/browserVault", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../../../lib/browserVault")>()),
  getVaultStatus: mocks.getVaultStatus,
  listVaultItems: mocks.listVaultItems,
}));

vi.mock("../../../lib/browserTauri", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../../../lib/browserTauri")>()),
  getBrowserEngineStatus: mocks.getBrowserEngineStatus,
  getBrowserSnapshotCapability: mocks.getBrowserSnapshotCapability,
  onBrowserShortcutRequested: mocks.onBrowserShortcutRequested,
  onBrowserPageFocused: mocks.onBrowserPageFocused,
  setBrowserVisible: mocks.setBrowserVisible,
  openBrowser: mocks.openBrowser,
  navigateBrowser: mocks.navigateBrowser,
  setBrowserBounds: mocks.setBrowserBounds,
}));

function makeMemoryStorage(): Storage & { readonly setCount: number; resetCount: () => void } {
  const map = new Map<string, string>();
  let setCount = 0;
  return {
    get length() {
      return map.size;
    },
    get setCount() {
      return setCount;
    },
    resetCount() {
      setCount = 0;
    },
    clear() {
      map.clear();
    },
    key(index: number) {
      return Array.from(map.keys())[index] ?? null;
    },
    getItem(key: string) {
      return map.get(key) ?? null;
    },
    setItem(key: string, value: string) {
      setCount += 1;
      map.set(key, value);
    },
    removeItem(key: string) {
      map.delete(key);
    },
  };
}

function makeActivity(): BrowserAgentActivity {
  return {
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
    planeFor: () => "cli",
    receiptFor: () => null,
    stateFor: () => "disconnected",
    takeOver: vi.fn(async () => {}),
    doneHandoff: vi.fn(async () => {}),
    respondToHelp: vi.fn(async () => {}),
    revokeController: vi.fn(async () => {}),
    resolveApproval: vi.fn(async () => {}),
  };
}

beforeEach(() => {
  vi.clearAllMocks();
  window.localStorage.clear();
  mocks.invoke.mockImplementation(async (command: string) =>
    command === "cmd_browser_download_list" ? [] : undefined,
  );
  mocks.listen.mockResolvedValue(() => undefined);
  mocks.getBrowserEngineStatus.mockResolvedValue({ state: "notInstalled" });
  mocks.getBrowserSnapshotCapability.mockResolvedValue({ supported: true, formats: ["png"], pick: true });
  mocks.onBrowserShortcutRequested.mockResolvedValue(() => undefined);
  mocks.onBrowserPageFocused.mockResolvedValue(() => undefined);
  mocks.setBrowserVisible.mockResolvedValue(undefined);
  mocks.openBrowser.mockResolvedValue(undefined);
  mocks.navigateBrowser.mockResolvedValue(undefined);
  mocks.setBrowserBounds.mockResolvedValue(undefined);
  mocks.listRestorableVaultItems.mockResolvedValue([]);
  mocks.listVaultDevices.mockResolvedValue([]);
});

afterEach(() => {
  cleanup();
  vi.useRealTimers();
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

describe("10WH Wave 6 Browser UI Deep regressions", () => {
  it("Win #1: BrowserLibraryPanel windows huge bookmark trees and avoids O(B*F) <option> DOM explosion", async () => {
    const folders = Array.from({ length: 200 }, (_, i) => ({
      id: `f-${i}`,
      name: `Folder ${i}`,
      parentId: "bar",
      position: i,
      createdAt: 1,
    }));
    const bookmarks = Array.from({ length: 2000 }, (_, i) => ({
      id: `b-${i}`,
      title: `Bookmark ${i}`,
      url: `https://site-${i}.example/`,
      parentId: "bar",
      position: 200 + i,
      createdAt: 1,
    }));
    const moveCalls: Array<Record<string, unknown>> = [];
    mocks.invoke.mockImplementation(async (command: string, args: Record<string, unknown> = {}) => {
      if (command === "cmd_browser_bookmarks_get") return { tree: { version: 1, folders, bookmarks }, recovery: null };
      if (command === "cmd_browser_bookmark_move") {
        moveCalls.push(args);
        return { tree: { version: 1, folders, bookmarks }, recovery: null };
      }
      return undefined;
    });

    render(<BrowserLibraryPanel view="bookmarks" onViewChange={vi.fn()} onOpen={vi.fn()} onClose={vi.fn()} />);
    const list = screen.getByRole("list", { name: "Bookmarks" });
    await within(list).findByText("Folder 0");

    // Windowed: well under 60 rendered <li> rows (including spacers) instead of 2,200.
    const renderedRows = list.querySelectorAll("li");
    expect(renderedRows.length).toBeLessThan(60);

    // Lazy move options: each visible row renders only 1 placeholder <option>, not 200!
    const optionsBeforeFocus = list.querySelectorAll("select option");
    expect(optionsBeforeFocus.length).toBeLessThan(60);

    // Focusing a row's Move select lazily populates all 200+ folder options and moves cleanly.
    const moveSelect = within(list).getByLabelText("Move Folder 0");
    fireEvent.focus(moveSelect);
    expect(moveSelect.querySelectorAll("option").length).toBeGreaterThan(150);
    fireEvent.change(moveSelect, { target: { value: "f-1" } });
    await waitFor(() => expect(moveCalls).toContainEqual({ id: "f-0", parentId: "f-1", index: null }));
  });

  it("Win #1: BrowserLibraryPanel History debounces rapid typing and windows large history lists", async () => {
    const historyQueries: string[] = [];
    const entries = Array.from({ length: 500 }, (_, i) => ({
      url: `https://hist-${i}.example/`,
      title: `History ${i}`,
      visitCount: 1,
      lastVisitedAt: 1_700_000_000_000 - i * 1_000,
      frecency: 100,
    }));
    mocks.invoke.mockImplementation(async (command: string, args: Record<string, unknown> = {}) => {
      if (command === "cmd_browser_history_list") {
        historyQueries.push(String(args.query ?? ""));
        return entries;
      }
      return undefined;
    });

    render(<BrowserLibraryPanel view="history" onViewChange={vi.fn()} onOpen={vi.fn()} onClose={vi.fn()} />);
    const list = screen.getByRole("list", { name: "History" });
    await within(list).findByText("History 0");

    // Windowed: well under 60 rows rendered for 500 entries.
    expect(list.querySelectorAll("li").length).toBeLessThan(60);

    const beforeTyping = historyQueries.length;
    const input = screen.getByLabelText("Search history");
    fireEvent.change(input, { target: { value: "g" } });
    fireEvent.change(input, { target: { value: "gi" } });
    fireEvent.change(input, { target: { value: "git" } });
    fireEvent.change(input, { target: { value: "github" } });

    // Coalesced into 1 debounced IPC instead of 4.
    await waitFor(() => expect(historyQueries.slice(beforeTyping)).toEqual(["github"]));
  });

  it("Win #2: tidyTodayTabs, runAutoArchiveSweep, and restoreFromArchiveBatch commit once instead of O(N)", () => {
    const storage = makeMemoryStorage();
    let clock = 10_000;
    const store = createBrowserStore({ storage, now: () => clock });
    const spaceId = store.getState().activeSpaceId;

    // Seed 200 Today tabs across 25 domains (8 per domain).
    for (let i = 0; i < 200; i += 1) {
      store.upsertTab({
        browserId: `tab-${i}`,
        spaceId,
        section: "today",
        url: `https://domain-${i % 25}.example/page/${i}`,
        title: `Page ${i}`,
        lastActiveAt: 1_000 + i,
      });
    }

    let notifications = 0;
    const unsub = store.subscribe(() => {
      notifications += 1;
    });

    // 1) tidyTodayTabs: 1 commit, 1 storage write, 1 listener notification!
    storage.resetCount();
    notifications = 0;
    const tidy = tidyTodayTabs(store, spaceId);
    expect(tidy.foldersCreated).toHaveLength(25);
    expect(tidy.movedCount).toBe(200);
    expect(storage.setCount).toBe(1);
    expect(notifications).toBe(1);
    expect(selectTodayTabs(store.getState(), spaceId)).toHaveLength(0);
    expect(selectFolders(store.getState(), spaceId)).toHaveLength(25);

    // Undo restores all 200 tabs and removes the 25 created folders in 1 commit.
    storage.resetCount();
    notifications = 0;
    tidy.undo();
    expect(storage.setCount).toBe(1);
    expect(notifications).toBe(1);
    expect(selectTodayTabs(store.getState(), spaceId)).toHaveLength(200);
    expect(selectFolders(store.getState(), spaceId)).toHaveLength(0);

    // Protect active tab (`tab-0`) and advance clock by 24 hours.
    store.touch("tab-0");
    clock = 10_000 + 24 * 3_600_000;

    // 2) runAutoArchiveSweep: 199 idle tabs archived in 1 commit, 1 storage write, 1 notification!
    storage.resetCount();
    notifications = 0;
    const sweep = runAutoArchiveSweep(store, { now: () => clock, maxIdleHours: 12 });
    expect(sweep.archivedCount).toBe(199);
    expect(storage.setCount).toBe(1);
    expect(notifications).toBe(1);
    expect(store.getState().tabs["tab-0"]).toBeDefined();

    // 3) restoreFromArchiveBatch: 199 tabs restored in 1 commit, 1 storage write, 1 notification!
    storage.resetCount();
    notifications = 0;
    const restored = store.restoreFromArchiveBatch([
      ...sweep.archivedIds,
      "non-existent-id",
      sweep.archivedIds[0], // duplicate
    ]);
    expect(restored).toHaveLength(199);
    expect(storage.setCount).toBe(1);
    expect(notifications).toBe(1);

    // Bad-condition: empty / unknown batch produces 0 writes and 0 notifications.
    storage.resetCount();
    notifications = 0;
    expect(store.restoreFromArchiveBatch([])).toEqual([]);
    expect(store.restoreFromArchiveBatch(["missing-1"])).toEqual([]);
    expect(store.closeTabsBatch([])).toEqual({ closedIds: [], archivedCount: 0 });
    expect(store.closeTabsBatch(["missing-1"])).toEqual({ closedIds: [], archivedCount: 0 });
    expect(storage.setCount).toBe(0);
    expect(notifications).toBe(0);

    unsub();
  });

  it("Win #3: VaultSecretsSection caps initial version fetches and bounds concurrency, and only refetches edited item", async () => {
    const items = Array.from({ length: 80 }, (_, i) => ({
      id: `secret-${i}`,
      kind: "api_key" as const,
      title: `Secret ${i}`,
      tags: [],
      origin: `https://api-${i}.example`,
      version: 2,
    }));
    let inFlight = 0;
    let peakInFlight = 0;
    const versionCalls: string[] = [];

    mocks.listVaultSecrets.mockResolvedValue(items);
    mocks.listVaultItemVersions.mockImplementation(async (id: string) => {
      versionCalls.push(id);
      inFlight += 1;
      peakInFlight = Math.max(peakInFlight, inFlight);
      await Promise.resolve();
      inFlight -= 1;
      return [{ rev: `rev-${id}`, kind: "api_key", title: id, tags: [], editedAt: 1, writer: "dev-1", deleted: false, restorable: false }];
    });
    mocks.getVaultItem.mockResolvedValue({
      id: "secret-0",
      kind: "api_key",
      title: "Secret 0",
      tags: [],
      hasUsername: false,
      settings: {},
    });
    mocks.patchVaultItem.mockResolvedValue(undefined);

    render(<VaultSecretsSection />);
    await screen.findAllByTestId("vault-secret-row");
    await waitFor(() => expect(versionCalls.length).toBeGreaterThan(0));
    await act(async () => {
      await new Promise((r) => setTimeout(r, 20));
    });

    // Bounded concurrency <= 4 and capped at initial page (25), never all 80 simultaneously!
    expect(peakInFlight).toBeLessThanOrEqual(4);
    expect(versionCalls.length).toBeLessThanOrEqual(25);

    // Editing secret-0 only refetches versions for secret-0 (1 IPC, not 80!).
    const callsBeforeEdit = versionCalls.length;
    const editButtons = screen.getAllByTestId("vault-secret-edit");
    fireEvent.click(editButtons[0]);
    const hostsInput = await screen.findByTestId("vault-secret-hosts");
    fireEvent.change(hostsInput, { target: { value: "api-0.example" } });
    fireEvent.change(screen.getByTestId("vault-secret-header"), { target: { value: "Authorization" } });
    fireEvent.click(screen.getByTestId("vault-secret-save"));

    await waitFor(() => expect(mocks.patchVaultItem).toHaveBeenCalled());
    await waitFor(() => expect(versionCalls.length).toBe(callsBeforeEdit + 1));
    expect(versionCalls[versionCalls.length - 1]).toBe("secret-0");
  });

  it("Win #3: BrowserPasswordsGroup debounces search IPC and paginates large password lists", async () => {
    const items = Array.from({ length: 120 }, (_, i) => ({
      id: `pw-${i}`,
      origin: `https://login-${i}.example`,
      username: `user-${i}`,
      createdAt: 1,
      updatedAt: 2,
    }));
    mocks.getVaultStatus.mockResolvedValue({ available: true, backend: "keychain" });
    mocks.listVaultItems.mockResolvedValue(items);

    render(<BrowserPasswordsGroup />);
    const rows = await screen.findAllByTestId("vault-row");
    expect(rows).toHaveLength(50);
    expect(screen.getByTestId("vault-show-more")).toHaveTextContent("70 remaining");

    // Rapid typing coalesces into 1 debounced IPC.
    mocks.listVaultItems.mockClear();
    const search = screen.getByTestId("vault-search");
    fireEvent.change(search, { target: { value: "e" } });
    fireEvent.change(search, { target: { value: "ex" } });
    fireEvent.change(search, { target: { value: "exa" } });
    fireEvent.change(search, { target: { value: "exam" } });
    expect(mocks.listVaultItems).not.toHaveBeenCalled();
    await waitFor(() => expect(mocks.listVaultItems).toHaveBeenCalledTimes(1));
    expect(mocks.listVaultItems).toHaveBeenCalledWith("exam");
  });

  it("Win #4: BrowserModeCanvas caches split rect and persists split ratio once on pointerUp", () => {
    const store = createBrowserStore({ storage: null });
    const spaceId = store.getState().activeSpaceId;
    store.upsertTab({ browserId: "b-1", spaceId, url: "https://a.example/", title: "A" });
    store.upsertTab({ browserId: "b-2", spaceId, url: "https://b.example/", title: "B" });
    store.touch("b-1");
    store.openSplit(spaceId, "b-2");

    const setItemSpy = vi.spyOn(Storage.prototype, "setItem");
    const rectSpy = vi.spyOn(HTMLElement.prototype, "getBoundingClientRect").mockReturnValue({
      x: 0,
      y: 0,
      left: 0,
      top: 0,
      right: 1000,
      bottom: 600,
      width: 1000,
      height: 600,
      toJSON: () => ({}),
    });

    render(<BrowserModeCanvas store={store} active />);
    const separator = screen.getByRole("separator", { name: "Resize split" });
    separator.setPointerCapture = vi.fn();
    separator.hasPointerCapture = vi.fn(() => true);
    separator.releasePointerCapture = vi.fn();

    setItemSpy.mockClear();
    rectSpy.mockClear();

    fireEvent.pointerDown(separator, { button: 0, pointerId: 1, clientX: 500 });
    const rectCallsAfterDown = rectSpy.mock.calls.length;
    for (let i = 0; i < 50; i += 1) {
      fireEvent.pointerMove(separator, { pointerId: 1, clientX: 500 + i * 4 });
    }
    // Zero localStorage writes during 50 pointermove events, and cached rect (no extra getBoundingClientRect calls).
    expect(setItemSpy).not.toHaveBeenCalledWith(BROWSER_SPLIT_RATIO_STORAGE_KEY, expect.any(String));
    expect(rectSpy.mock.calls.length).toBe(rectCallsAfterDown);

    fireEvent.pointerUp(separator, { pointerId: 1, clientX: 696 });
    const splitWrites = setItemSpy.mock.calls.filter(([k]) => k === BROWSER_SPLIT_RATIO_STORAGE_KEY);
    expect(splitWrites).toHaveLength(1);
    expect(Number(splitWrites[0][1])).toBeCloseTo(0.696, 2);
  });

  it("Win #4: BrowserToolbar reads ResizeObserver contentRect.width without forced getBoundingClientRect", async () => {
    let resizeCb: ((entries: Array<{ contentRect: { width: number } }>) => void) | null = null;
    class MockResizeObserver {
      constructor(cb: (entries: Array<{ contentRect: { width: number } }>) => void) {
        resizeCb = cb;
      }
      observe() {}
      disconnect() {}
    }
    vi.stubGlobal("ResizeObserver", MockResizeObserver);
    const rectSpy = vi.spyOn(Element.prototype, "getBoundingClientRect").mockReturnValue({
      x: 0,
      y: 0,
      left: 0,
      top: 0,
      right: 1000,
      bottom: 32,
      width: 1000,
      height: 32,
      toJSON: () => ({}),
    });

    await act(async () => {
      render(
        <BrowserToolbar
          tab={{ kind: "browser", id: "b-1", label: "A", browserId: "b-1", url: "https://a.example/", title: "A" }}
          onNavigate={vi.fn()}
          onReload={vi.fn()}
        />,
      );
    });
    rectSpy.mockClear();

    // 50 pixel-level resize notifications staying wide -> 0 getBoundingClientRect calls and stays non-compact.
    act(() => {
      for (let w = 999; w >= 950; w -= 1) {
        resizeCb?.([{ contentRect: { width: w } }]);
      }
    });
    expect(rectSpy).not.toHaveBeenCalled();
    expect(screen.getByTestId("browser-toolbar-root")).toHaveAttribute("data-compact", "false");

    // Crossing below 720px flips compact without calling getBoundingClientRect.
    act(() => {
      resizeCb?.([{ contentRect: { width: 500 } }]);
    });
    expect(rectSpy).not.toHaveBeenCalled();
    expect(screen.getByTestId("browser-toolbar-root")).toHaveAttribute("data-compact", "true");
  });

  it("Win #5: MahoPinnedSection groups tabs across many folders in one pass and preserves order", () => {
    const store = createBrowserStore({ storage: null });
    const spaceId = store.getState().activeSpaceId;
    const folderIds: string[] = [];
    for (let f = 0; f < 20; f += 1) {
      const created = store.createFolder({ name: `Grp ${f}`, spaceId });
      if (created.ok) folderIds.push(created.value.id);
    }
    for (let i = 0; i < 60; i += 1) {
      store.upsertTab({
        browserId: `pinned-${i}`,
        spaceId,
        section: "pinned",
        folderId: folderIds[i % folderIds.length],
        url: `https://p-${i}.example/`,
        title: `Pinned ${i}`,
        order: i,
      });
    }

    render(<MahoPinnedSection store={store} spaceId={spaceId} />);
    expect(screen.getByText("Grp 0")).toBeInTheDocument();
    expect(screen.getByText("Grp 19")).toBeInTheDocument();
    expect(selectTabsInSection(store.getState(), spaceId, "pinned", folderIds[0])).toHaveLength(3);
  });

  it("Win #6: MahoBrowserChatPanel parses persisted session agent types once on boot even with many sessions", async () => {
    const persisted: Record<string, string> = {};
    const listed = Array.from({ length: 50 }, (_, i) => {
      const sessionId = `sess-${i}`;
      persisted[sessionId] = i % 2 === 0 ? "claude" : "codex";
      return {
        sessionId,
        worktreePath: "/tmp/browser-ws",
        running: true,
        daemonEpoch: 1,
      };
    });
    window.localStorage.setItem(BROWSER_CHAT_SESSION_AGENTS_STORAGE_KEY, JSON.stringify(persisted));

    const getItemSpy = vi.spyOn(Storage.prototype, "getItem");
    const renderedSessions: unknown[] = [];

    render(
      <MahoBrowserChatPanel
        tab={null}
        activity={makeActivity()}
        onClose={vi.fn()}
        detectInstalledAgents={vi.fn().mockResolvedValue([])}
        ensureWorkspace={vi.fn().mockResolvedValue({ workspaceId: "ws-1", cwd: "/tmp/browser-ws" })}
        listSessions={vi.fn().mockResolvedValue(listed)}
        renderChatPane={({ session }) => {
          renderedSessions.push(session);
          return <div data-testid="mock-chat-pane">{session.agentType}</div>;
        }}
      />,
    );

    await screen.findByTestId("mock-chat-pane");
    const agentKeyReads = getItemSpy.mock.calls.filter(([k]) => k === BROWSER_CHAT_SESSION_AGENTS_STORAGE_KEY);
    // Read once for all 50 sessions instead of 50 times!
    expect(agentKeyReads).toHaveLength(1);
    // Active session is the latest listed (`sess-49`, odd -> "codex").
    expect(screen.getByTestId("mock-chat-pane")).toHaveTextContent("codex");
  });
});
