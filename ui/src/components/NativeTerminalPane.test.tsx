import { TerminalSearchOverlay } from "./TerminalSearchOverlay";
import { filePreviewController } from "../lib/filePreview";
import * as switchDebugModule from "../lib/switchDebug";
import { act, cleanup, fireEvent, render, waitFor } from "@testing-library/react";
import { Profiler } from "react";
import { afterEach, beforeEach, describe, expect, it, onTestFinished, vi } from "vitest";

import type { TerminalSession } from "../lib/types";
import type { TerminalActivity } from "../lib/activity";
import { resetAgentOutcomeAcksForTest } from "../lib/agentOutcomeAck";
import { resetPairedSessionOwnersForTest, resolvePairedSessionOwners, subscribePairedSessionOwners } from "../lib/pairedSessionOwners";
import { nativeQaKnownOff, resetNativeQaCapabilityForTest } from "../lib/nativeQaReceipts";
import {
  resetNativeTerminalLifecycleForTest,
} from "../lib/nativeTerminalLifecycle";
import { attachNativeTerminalRebind, terminalEventBus } from "../lib/terminalEvents";
import { TERMINAL_PROMPT_JUMP_EVENT } from "../lib/terminalPromptJump";
import { saveTerminalSettings } from "../lib/terminalSettings";
import { useShortcuts } from "../lib/shortcuts";
import * as shortcutsModule from "../lib/shortcuts";
import {
  NativeTerminalPane,
  dragDropPositionToLogical,
  resetNativeTerminalPaneForTest,
  setNativeTerminalWheelCoalescingForTest,
  snapBoundsToDevicePixels,
} from "./NativeTerminalPane";
import {
  NativeTerminalQueueOverflowError,
  getTerminalInputDropCount,
  getTerminalInputDropTotals,
  resetTerminalInputDropCountsForTest,
} from "../lib/nativeTerminalInputQueue";
import { registerBuiltInBrowserLinkOpener } from "../lib/linkRouting";
import { saveBrowserSettings } from "../lib/browserSettings";
import {
  NativeTerminalVisibilityProvider,
  resetNativeTerminalVisibilityForTests,
} from "../lib/nativeTerminalVisibility";
import { setSessionMouseTracking, type TerminalFileLinkActionDetail } from "../lib/terminalLinkTarget";

const tauriCoreMocks = vi.hoisted(() => ({
  invoke: vi.fn<(cmd: string, args?: any) => Promise<any>>(async () => undefined),
  isTauri: vi.fn(() => true),
}));

const tauriEventMocks = vi.hoisted(() => ({
  listeners: new Map<string, Set<(event: { payload: unknown }) => void>>(),
}));

// b2e3ea0e registers stream-ended recovery through the Tauri event bridge before attaching.
vi.mock("@tauri-apps/api/event", () => ({
  listen: vi.fn(async (name: string, handler: (event: { payload: unknown }) => void) => {
    const listeners = tauriEventMocks.listeners.get(name) ?? new Set();
    listeners.add(handler);
    tauriEventMocks.listeners.set(name, listeners);
    return () => { listeners.delete(handler); };
  }),
}));

const toastMocks = vi.hoisted(() => ({
  error: vi.fn(),
  info: vi.fn(),
  loading: vi.fn(),
  success: vi.fn(),
  dismiss: vi.fn(),
}));

vi.mock("sonner", () => ({
  toast: {
    error: (...args: any[]) => toastMocks.error(...args),
    info: (...args: any[]) => toastMocks.info(...args),
    loading: (...args: any[]) => toastMocks.loading(...args),
    success: (...args: any[]) => toastMocks.success(...args),
    dismiss: (...args: any[]) => toastMocks.dismiss(...args),
  },
}));

const tauriWindowMocks = vi.hoisted(() => {
  let dragDropListeners: Array<(event: { payload: any }) => void> = [];
  const unlisten = vi.fn();
  const onDragDropEvent = vi.fn(async (handler: (event: { payload: any }) => void) => {
    dragDropListeners.push(handler);
    return unlisten;
  });
  return {
    onDragDropEvent,
    unlisten,
    getDragDropListener: () => dragDropListeners.at(-1) ?? null,
    getDragDropListeners: () => [...dragDropListeners],
    reset: () => {
      dragDropListeners = [];
      unlisten.mockClear();
      onDragDropEvent.mockClear();
    },
  };
});

const nativeTerminalEventMocks = vi.hoisted(() => ({
  scrollbarListener: null as ((payload: { sessionId: string; total: number; offset: number; len: number }) => void) | null,
  inputReceiptListeners: [] as Array<
    (payload: {
      sessionId: string;
      presented: boolean;
      cursorCol: number;
      cursorRow: number;
      cellWidthPx: number;
      cellHeightPx: number;
    }) => void
  >,
  focusListeners: [] as Array<(sessionId: string) => void>,
  pasteListeners: [] as Array<() => void>,
  copyOrInterruptListeners: [] as Array<() => void>,
  scrollbarOverlayCalls: [] as Array<{ sessionId: string; visible: boolean }>,
  setNativeTerminalScrollbarOverlay: vi.fn(async (sessionId: string, visible: boolean) => {
    nativeTerminalEventMocks.scrollbarOverlayCalls.push({ sessionId, visible });
  }),
  attentionFrameCalls: [] as Array<{ sessionId: string; attention: boolean }>,
  setNativeTerminalAttentionFrame: vi.fn(async (sessionId: string, attention: boolean) => {
    nativeTerminalEventMocks.attentionFrameCalls.push({ sessionId, attention });
  }),
  loadPairedHistory: vi.fn(async (_sessionId: string) => undefined),
  onNativeTerminalScrollbar: vi.fn(async (handler: (payload: {
    sessionId: string;
    total: number;
    offset: number;
    len: number;
  }) => void) => {
    nativeTerminalEventMocks.scrollbarListener = handler;
    return () => undefined;
  }),
  onNativeTerminalInputReceipt: vi.fn(
    async (
      handler: (payload: {
        sessionId: string;
        presented: boolean;
        cursorCol: number;
        cursorRow: number;
        cellWidthPx: number;
        cellHeightPx: number;
      }) => void,
    ) => {
      nativeTerminalEventMocks.inputReceiptListeners.push(handler);
      return () => {
        nativeTerminalEventMocks.inputReceiptListeners =
          nativeTerminalEventMocks.inputReceiptListeners.filter(
            (candidate) => candidate !== handler,
          );
      };
    },
  ),
  onNativeTerminalFocus: vi.fn(async (handler: (sessionId: string) => void) => {
    nativeTerminalEventMocks.focusListeners.push(handler);
    return () => {
      nativeTerminalEventMocks.focusListeners = nativeTerminalEventMocks.focusListeners.filter(
        (candidate) => candidate !== handler,
      );
    };
  }),
  onNativeTerminalPaste: vi.fn(async (handler: () => void) => {
    nativeTerminalEventMocks.pasteListeners.push(handler);
    return () => {
      nativeTerminalEventMocks.pasteListeners = nativeTerminalEventMocks.pasteListeners.filter(
        (candidate) => candidate !== handler,
      );
    };
  }),
  onNativeTerminalCopyOrInterrupt: vi.fn(async (handler: () => void) => {
    nativeTerminalEventMocks.copyOrInterruptListeners.push(handler);
    return () => {
      nativeTerminalEventMocks.copyOrInterruptListeners = nativeTerminalEventMocks.copyOrInterruptListeners.filter(
        (candidate) => candidate !== handler,
      );
    };
  }),
}));

vi.mock("@tauri-apps/api/core", () => ({
  invoke: async (command: string, args?: Record<string, unknown>) => {
    const result = await (args === undefined
      ? tauriCoreMocks.invoke(command)
      : tauriCoreMocks.invoke(command, args));
    if (command === "cmd_native_terminal_set_bounds" && result && typeof result === "object") {
      return { attachTuple: args?.attachTuple, ...result };
    }
    return result;
  },
  isTauri: tauriCoreMocks.isTauri,
}));

vi.mock("../lib/localSplitLifecycle", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../lib/localSplitLifecycle")>()),
  // Model the asynchronous durable write; lifecycle registration still runs in production code.
  persistNativeBinding: async (session: TerminalSession) => {
    await Promise.resolve();
    persistedNativeSessions.set(session.id, structuredClone(session));
  },
}));

const persistedNativeSessions = new Map<string, TerminalSession>();

beforeEach(() => {
  tauriEventMocks.listeners.clear();
  persistedNativeSessions.clear();
  resetNativeTerminalLifecycleForTest();
  resetAgentOutcomeAcksForTest();
});

vi.mock("@tauri-apps/api/window", () => ({
  getCurrentWindow: () => ({
    onDragDropEvent: tauriWindowMocks.onDragDropEvent,
  }),
}));

vi.mock("../lib/tauri", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../lib/tauri")>()),
  onNativeTerminalFocus: nativeTerminalEventMocks.onNativeTerminalFocus,
  onNativeTerminalPaste: nativeTerminalEventMocks.onNativeTerminalPaste,
  onNativeTerminalCopyOrInterrupt: nativeTerminalEventMocks.onNativeTerminalCopyOrInterrupt,
  onNativeTerminalScrollbar: nativeTerminalEventMocks.onNativeTerminalScrollbar,
  loadPairedHistory: nativeTerminalEventMocks.loadPairedHistory,
  // Input receipts arrive out of band now; without a mock this reaches the real Tauri event
  // bridge, which is absent under jsdom and throws on every render.
  onNativeTerminalInputReceipt: nativeTerminalEventMocks.onNativeTerminalInputReceipt,
  setNativeTerminalScrollbarOverlay: nativeTerminalEventMocks.setNativeTerminalScrollbarOverlay,
  setNativeTerminalAttentionFrame: nativeTerminalEventMocks.setNativeTerminalAttentionFrame,
  attachTerminal: vi.fn(async (request) => tauriCoreMocks.invoke("cmd_terminal_attach", request)),
}));

type ResizeRecord = {
  observer: MockResizeObserver;
  callback: ResizeObserverCallback;
  observedElements: Set<Element>;
};

const resizeRecords: ResizeRecord[] = [];

class MockResizeObserver implements ResizeObserver {
  readonly observe = vi.fn((target: Element) => {
    this.observedElements.add(target);
  });
  readonly unobserve = vi.fn((target: Element) => {
    this.observedElements.delete(target);
  });
  readonly disconnect = vi.fn(() => {
    this.observedElements.clear();
  });
  readonly observedElements = new Set<Element>();

  constructor(public callback: ResizeObserverCallback) {
    resizeRecords.push({
      observer: this,
      callback: this.callback,
      observedElements: this.observedElements,
    });
  }
}

// jsdom reports an all-zero rect, which the compositor rejects as invalid
// dimensions, so panes under test must measure a real area to reach set_bounds.
const PANE_RECT = {
  x: 10,
  y: 20,
  width: 800,
  height: 600,
  top: 20,
  bottom: 620,
  left: 10,
  right: 810,
  toJSON: () => ({}),
} as DOMRect;

function stubPaneRect(): () => void {
  const original = HTMLElement.prototype.getBoundingClientRect;
  HTMLElement.prototype.getBoundingClientRect = function () {
    return PANE_RECT;
  };
  return () => {
    HTMLElement.prototype.getBoundingClientRect = original;
  };
}

// 5464da0d makes native lifecycle requests carry the exact durable pane binding.
async function renderNative(...args: Parameters<typeof render>) {
  const view = render(...args);
  await act(async () => undefined);
  return view;
}

function expectedNativeBinding(backendSessionId: string | null) {
  const owner = [...persistedNativeSessions.values()].find(session => session.backendSessionId === backendSessionId);
  if (!owner?.attachTuple) throw new Error("Expected a persisted native binding");
  return owner.attachTuple;
}

// Paste chords are platform-specific: Ctrl+V pastes only off macOS.
function useNonMacShortcutPlatform(): void {
  const spy = vi.spyOn(shortcutsModule, "isMacShortcutPlatform").mockReturnValue(false);
  onTestFinished(() => spy.mockRestore());
}

function createSession(
  sessionId = "term-session-1",
  backendSessionId: string | null = sessionId,
): TerminalSession {
  return {
    id: sessionId,
    cwd: "/workspace/orca-lite",
    workspaceId: "ws-main",
    worktree: { wsId: "ws-main", slug: "main" },
    backendSessionId,
    lifecycle: "working",
  };
}

describe("NativeTerminalPane IPC failure reporting and visible error state", () => {
  let restorePaneRect: () => void;
  beforeEach(() => {
    restorePaneRect = stubPaneRect();
    tauriCoreMocks.invoke.mockReset();
    tauriCoreMocks.invoke.mockResolvedValue(undefined);
    tauriCoreMocks.isTauri.mockReset();
    tauriCoreMocks.isTauri.mockReturnValue(true);
    tauriWindowMocks.reset();
    nativeTerminalEventMocks.scrollbarListener = null;
    nativeTerminalEventMocks.focusListeners = [];
    nativeTerminalEventMocks.inputReceiptListeners = [];
    nativeTerminalEventMocks.pasteListeners = [];
    nativeTerminalEventMocks.copyOrInterruptListeners = [];
    nativeTerminalEventMocks.onNativeTerminalFocus.mockClear();
    nativeTerminalEventMocks.onNativeTerminalPaste.mockClear();
    nativeTerminalEventMocks.onNativeTerminalCopyOrInterrupt.mockClear();
    nativeTerminalEventMocks.onNativeTerminalScrollbar.mockClear();
    nativeTerminalEventMocks.scrollbarOverlayCalls = [];
    nativeTerminalEventMocks.setNativeTerminalScrollbarOverlay.mockClear();
    nativeTerminalEventMocks.attentionFrameCalls = [];
    nativeTerminalEventMocks.setNativeTerminalAttentionFrame.mockClear();
    resizeRecords.length = 0;
    vi.stubGlobal("ResizeObserver", MockResizeObserver);
  });

  afterEach(() => {
    restorePaneRect();
    cleanup();
    vi.unstubAllGlobals();
  });

  it("asks for older history once per visit to the top, and never from the bottom", async () => {
    const load = nativeTerminalEventMocks.loadPairedHistory;
    load.mockClear();
    render(<NativeTerminalPane session={createSession("daemon-session:a")} />);
    await waitFor(() => expect(nativeTerminalEventMocks.scrollbarListener).not.toBeNull());
    const scrolled = (offset: number, total = 500) => act(() => {
      nativeTerminalEventMocks.scrollbarListener?.({ sessionId: "daemon-session:a", total, offset, len: 24 });
    });

    scrolled(6, 30);
    scrolled(400);
    expect(load).not.toHaveBeenCalled();
    scrolled(40);
    scrolled(10);
    expect(load).toHaveBeenCalledTimes(1);
    expect(load).toHaveBeenCalledWith("daemon-session:a");
    scrolled(476);
    scrolled(0);
    expect(load).toHaveBeenCalledTimes(2);
  });

  it("suppresses the attach error banner across fast retries, surfaces it once the failure persists, and clears it on retry", async () => {
    vi.useFakeTimers();
    const consoleSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    try {
      const session = createSession("term-session-1");

      tauriCoreMocks.invoke.mockImplementation(async (cmd) => {
        if (cmd === "cmd_native_terminal_attach") {
          throw new Error("failed to attach native terminal surface at /Users/secret/path/project");
        }
        return undefined;
      });

      const { queryByRole, rerender } = await renderNative(<NativeTerminalPane sessionId="term-session-1" session={session} />);

      // Attempt 1 fails. The failure is reported to the IPC failure channel immediately, but the
      // banner stays hidden because a fast retry is already pending.
      await act(async () => {
        await Promise.resolve();
      });
      expect(consoleSpy).toHaveBeenCalledWith("Native terminal IPC command failed", {
        command: "cmd_native_terminal_attach",
        error: expect.any(Error),
      });
      expect(queryByRole("alert")).not.toBeInTheDocument();

      // Backoff 1 (250ms) -> attempt 2 fails: still inside the fast-retry window, still silent.
      await act(async () => {
        await vi.advanceTimersByTimeAsync(250);
      });
      expect(queryByRole("alert")).not.toBeInTheDocument();

      // Backoff 2 (500ms) -> attempt 3 fails: the failure has outlived the fast retries, so the
      // accessible banner surfaces, with the raw filesystem path redacted.
      await act(async () => {
        await vi.advanceTimersByTimeAsync(500);
      });
      const alert = queryByRole("alert");
      expect(alert).toBeInTheDocument();
      expect(alert?.querySelector("span")).toHaveTextContent("Failed to attach native terminal");
      expect(alert?.querySelector("span")).not.toHaveTextContent("/Users/secret/path/project");
      expect(alert?.querySelector("details")).not.toHaveAttribute("open");

      // When attach succeeds on next mount / session change
      tauriCoreMocks.invoke.mockImplementation(async () => undefined);
      rerender(
        <NativeTerminalPane sessionId="term-session-2" session={createSession("term-session-2")} />,
      );

      await act(async () => {
        await vi.advanceTimersByTimeAsync(1);
        await vi.advanceTimersByTimeAsync(1);
      });
      expect(queryByRole("alert")).not.toBeInTheDocument();
    } finally {
      consoleSpy.mockRestore();
      vi.useRealTimers();
    }
  });

  it("allows clicking the attach error banner to retry connection immediately", async () => {
    vi.useFakeTimers();
    const consoleSpy = vi.spyOn(console, "error").mockImplementation(() => undefined);
    try {
      let attempts = 0;
      let shouldFail = true;
      tauriCoreMocks.invoke.mockImplementation(async (cmd) => {
        if (cmd === "cmd_native_terminal_attach") {
          attempts += 1;
          if (shouldFail) {
            throw new Error("mount attach failed");
          }
          return undefined;
        }
        return undefined;
      });

      const session = createSession("term-session-retry-click");
      const { queryByRole } = await renderNative(<NativeTerminalPane sessionId="term-session-retry-click" session={session} />);

      // Advance through initial failure and retries to surface the error banner (750ms)
      await act(async () => {
        await vi.advanceTimersByTimeAsync(750);
      });

      const alert = queryByRole("alert");
      expect(alert).toBeInTheDocument();
      expect(alert).toHaveTextContent("Failed to attach native terminal");

      // Now backend is ready, clicking the banner retries immediately
      shouldFail = false;
      await act(async () => {
        fireEvent.click(alert!);
      });

      await act(async () => {
        await vi.advanceTimersByTimeAsync(1);
      });

      expect(queryByRole("alert")).not.toBeInTheDocument();
      expect(attempts).toBeGreaterThanOrEqual(4);
    } finally {
      consoleSpy.mockRestore();
      vi.useRealTimers();
    }
  });

  it("does not attempt attach or show error banner when session lifecycle is exited", async () => {
    const session = {
      ...createSession("term-session-exited"),
      lifecycle: "exited" as const,
      backendSessionId: "backend-session-dead",
    };

    let attachCalled = false;
    tauriCoreMocks.invoke.mockImplementation(async (cmd) => {
      if (cmd === "cmd_native_terminal_attach") {
        attachCalled = true;
        throw new Error("Session 'backend-session-dead' not found");
      }
      return undefined;
    });

    const { queryByRole } = await renderNative(<NativeTerminalPane sessionId="term-session-exited" session={session} />);

    await act(async () => {
      await Promise.resolve();
    });

    expect(attachCalled).toBe(false);
    expect(queryByRole("alert")).not.toBeInTheDocument();
  });

  it("re-attempts attach when same backendSessionId receives a new daemonEpoch", async () => {
    vi.useFakeTimers();
    const consoleSpy = vi.spyOn(console, "error").mockImplementation(() => undefined);
    try {
      let attachAttempts = 0;
      tauriCoreMocks.invoke.mockImplementation(async (cmd) => {
        if (cmd === "cmd_native_terminal_attach") {
          attachAttempts += 1;
          throw new Error("Session 'backend-1' not found");
        }
        return undefined;
      });

      const sessionEpoch1 = {
        ...createSession("term-1"),
        backendSessionId: "backend-1",
        daemonEpoch: "1",
      };

      const { rerender } = await renderNative(<NativeTerminalPane sessionId="term-1" session={sessionEpoch1} />);

      await act(async () => {
        await Promise.resolve();
      });
      expect(attachAttempts).toBe(1);

      // Now same session and same backendSessionId receives a new daemonEpoch (e.g. "2")
      const sessionEpoch2 = {
        ...createSession("term-1"),
        backendSessionId: "backend-1",
        daemonEpoch: "2",
      };

      rerender(
        <NativeTerminalPane sessionId="term-1" session={sessionEpoch2} />,
      );

      await act(async () => {
        await Promise.resolve();
      });
      expect(attachAttempts).toBe(2);
    } finally {
      consoleSpy.mockRestore();
      vi.useRealTimers();
    }
  });

  it("displays an accessible error banner when bounds IPC fails and does not show detach errors on unmount", async () => {
    const consoleSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    const session = createSession("term-session-1");

    tauriCoreMocks.invoke.mockImplementation(async (cmd) => {
      if (cmd === "cmd_native_terminal_set_bounds") {
        throw new Error("bounds calculation failure at /Users/secret/path/bounds");
      }
      if (cmd === "cmd_native_terminal_detach") {
        throw new Error("detach cleanup failure");
      }
      return undefined;
    });

    const { findByRole, unmount } = await renderNative(<NativeTerminalPane sessionId="term-session-1" session={session} />);

    const alert = await findByRole("alert");
    expect(alert).toBeInTheDocument();
    expect(alert.querySelector("span")).toHaveTextContent("Failed to update native terminal bounds");
    expect(alert.querySelector("span")).not.toHaveTextContent("/Users/secret/path/bounds");
    expect(alert.querySelector("details")).not.toHaveAttribute("open");

    // Unmounting invokes detach failure which must still be logged but not crash / render UI
    unmount();
    await waitFor(() => {
      expect(consoleSpy).toHaveBeenCalledWith("Native terminal IPC command failed", {
        command: "cmd_native_terminal_detach",
        error: expect.any(Error),
      });
    });

    consoleSpy.mockRestore();
  });

  it("keeps the terminal uncovered when a bounds failure is shown", async () => {
    vi.useFakeTimers();
    try {
    const consoleSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    tauriCoreMocks.invoke.mockImplementation(async (command) => {
      if (command === "cmd_native_terminal_set_bounds") {
        throw { code: "INTERNAL_ERROR", message: "Native surface unavailable" };
      }
      return undefined;
    });

    const view = await renderNative(<NativeTerminalPane session={createSession("uncovered-bounds")} />);
    // The error is shown once the startup backoff (3.1 s) has run out.
    await act(async () => { await vi.advanceTimersByTimeAsync(3_100); });

    expect(view.getByRole("alert")).toBeInTheDocument();
    expect(view.getByTestId("native-terminal-pane")).toHaveAttribute(
      "data-native-terminal-visible",
      "true",
    );
    expect(view.queryByTestId("native-terminal-error-backing")).toBeNull();
    expect(tauriCoreMocks.invoke.mock.calls.filter(
      ([command]) => command === "cmd_native_terminal_detach",
    )).toHaveLength(0);
    consoleSpy.mockRestore();
    } finally {
      vi.useRealTimers();
    }
  });

  it("stays silent when a bounds update loses the race with its own detach", async () => {
    const consoleSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    const session = createSession("term-session-1");

    // The compositor released this surface before the in-flight geometry update landed, which is
    // exactly what rapid tab switching produces. It is a benign no-op, not a terminal failure.
    tauriCoreMocks.invoke.mockImplementation(async (cmd) => {
      if (cmd === "cmd_native_terminal_set_bounds") {
        throw {
          code: "SESSION_NOT_FOUND",
          message: "Native terminal session term-session-1 has no attached surface",
        };
      }
      return undefined;
    });

    const { queryByRole } = await renderNative(<NativeTerminalPane sessionId="term-session-1" session={session} />);

    await waitFor(() => {
      expect(tauriCoreMocks.invoke).toHaveBeenCalledWith(
        "cmd_native_terminal_set_bounds",
        expect.anything(),
      );
    });

    expect(queryByRole("alert")).not.toBeInTheDocument();
    expect(consoleSpy).not.toHaveBeenCalledWith(
      "Native terminal IPC command failed",
      expect.objectContaining({ command: "cmd_native_terminal_set_bounds" }),
    );

    consoleSpy.mockRestore();
  });
});

describe("NativeTerminalPane bounded wheel normalization", () => {
  let restorePaneRect: () => void;

  beforeEach(() => {
    resetNativeTerminalPaneForTest();
    resetNativeTerminalLifecycleForTest();
    restorePaneRect = stubPaneRect();
    tauriCoreMocks.invoke.mockReset();
    tauriCoreMocks.isTauri.mockReturnValue(true);
    tauriWindowMocks.reset();
    nativeTerminalEventMocks.scrollbarListener = null;
    nativeTerminalEventMocks.onNativeTerminalScrollbar.mockClear();
    vi.stubGlobal("ResizeObserver", MockResizeObserver);
  });

  afterEach(() => {
    cleanup();
    restorePaneRect();
    resetNativeTerminalPaneForTest();
    resetNativeTerminalLifecycleForTest();
    vi.unstubAllGlobals();
  });

  const scrollCalls = () => tauriCoreMocks.invoke.mock.calls
    .filter(([command]) => command === "cmd_native_terminal_scroll")
    .map(([, args]) => args);

  async function mountWheelPane(session = createSession("wheel-pane", "wheel-backend")) {
    let boundsReported!: () => void;
    const ready = new Promise<void>((resolve) => { boundsReported = resolve; });
    tauriCoreMocks.invoke.mockImplementation(async (command) => {
      if (command === "cmd_native_terminal_set_bounds") {
        boundsReported();
        return { presented: true, renderDeferred: false };
      }
      if (command === "cmd_native_terminal_scrollbar") return { total: 200, offset: 0, len: 24 };
      return undefined;
    });
    const view = await renderNative(<NativeTerminalVisibilityProvider visible>
        <NativeTerminalPane session={session} />
      </NativeTerminalVisibilityProvider>);
    // Subscribe before mount; Vitest's bounded test timeout is the failure deadline.
    // The real bounds command and exact listener registration, not elapsed time, gate input.
    await act(async () => { await ready; });
    expect(nativeTerminalEventMocks.onNativeTerminalScrollbar).toHaveBeenCalledOnce();
    expect(nativeTerminalEventMocks.scrollbarListener).toBeTypeOf("function");
    expect(view.getByTestId("native-terminal-pane")).toHaveAttribute("data-native-terminal-presented", "true");
    return view;
  }

  it.each([
    { name: "zero", mode: 0, deltas: [0, -0], expected: [] },
    { name: "horizontal-only", mode: 0, deltas: [0], expected: [], deltaX: 80 },
    { name: "line notches", mode: 1, deltas: [1, -2], expected: [3, -6] },
    { name: "visible pages", mode: 2, deltas: [1, -2], expected: [24, -48] },
    { name: "fractional pixels", mode: 0, deltas: [0.5, 9.5, 9, 1, 25, 15], expected: [1, 1, 1] },
    { name: "negative fractional pixels", mode: 0, deltas: [-0.5, -9.5, -9, -1, -25, -15], expected: [-1, -1, -1] },
    { name: "direction cancellation", mode: 0, deltas: [15, -10, -5, -20], expected: [-1] },
    { name: "pixel i16 saturation", mode: 0, deltas: [1e9, 20, -1e9, -20], expected: [32767, 1, -32768, -1] },
    { name: "line i16 saturation", mode: 1, deltas: [1e9, -1e9], expected: [32767, -32768] },
    { name: "page i16 saturation", mode: 2, deltas: [1e9, -1e9], expected: [32767, -32768] },
  ])("normalizes $name through mounted onWheel", async ({ mode, deltas, expected, deltaX }) => {
    const view = await mountWheelPane();
    await act(async () => {
      for (const deltaY of deltas) {
        fireEvent.wheel(view.getByTestId("native-terminal-pane"), { deltaY, deltaX: deltaX ?? 0, deltaMode: mode });
      }
    });
    expect(scrollCalls()).toEqual(expected.map((rows) => ({
      sessionId: "wheel-backend", behavior: { type: "delta", rows },
      wheel: { position: { x: -10, y: -20 }, modifiers: { shift: false, ctrl: false, alt: false, superKey: false, capsLock: false, numLock: false } },
    })));
  });

  it("forwards pane-local wheel position and all modifier states", async () => {
    const view = await mountWheelPane();
    vi.spyOn(view.getByTestId("native-terminal-viewport"), "getBoundingClientRect").mockReturnValue({
      left: 100, top: 50, right: 900, bottom: 530, width: 800, height: 480,
      x: 100, y: 50, toJSON: () => ({}),
    });
    const event = new WheelEvent("wheel", {
      bubbles: true, deltaY: -20, clientX: 125, clientY: 120,
      ctrlKey: true, shiftKey: true, altKey: true, metaKey: true,
    });
    Object.defineProperty(event, "getModifierState", {
      value: (key: string) => key === "CapsLock" || key === "NumLock",
    });
    await act(async () => { view.getByTestId("native-terminal-pane").dispatchEvent(event); });
    await waitFor(() => {
      expect(scrollCalls()).toEqual([{
        sessionId: "wheel-backend", behavior: { type: "delta", rows: -1 },
        wheel: {
          position: { x: 25, y: 70 },
          modifiers: { shift: true, ctrl: true, alt: true, superKey: true, capsLock: true, numLock: true },
        },
      }]);
    });
  });

  it("uses updated visible rows and ignores sibling scrollbar metrics", async () => {
    const view = await mountWheelPane();
    act(() => {
      nativeTerminalEventMocks.scrollbarListener!({ sessionId: "wheel-backend", total: 200, offset: 0, len: 40 });
      nativeTerminalEventMocks.scrollbarListener!({ sessionId: "sibling", total: 200, offset: 0, len: 7 });
    });
    await act(async () => { fireEvent.wheel(view.getByTestId("native-terminal-pane"), { deltaY: 1, deltaMode: 2 }); });
    await waitFor(() => {
      expect(scrollCalls()).toEqual([{ sessionId: "wheel-backend", behavior: { type: "delta", rows: 40 },
        wheel: { position: { x: -10, y: -20 }, modifiers: { shift: false, ctrl: false, alt: false, superKey: false, capsLock: false, numLock: false } },
      }]);
    });
  });

  it.each(["session", "generation", "daemon epoch", "hidden"])("discards fractional movement across a %s transition", async (transition) => {
    const session = { ...createSession("wheel-pane", "wheel-backend"), workspaceId: "ssh:wheel", remoteGeneration: 1, daemonEpoch: "1" };
    const view = await mountWheelPane(session);
    const wheel = () => fireEvent.wheel(view.getByTestId("native-terminal-pane"), { deltaY: 10 });
    await act(async () => { wheel(); });
    const next = {
      ...session,
      ...(transition === "session" ? { id: "next-pane", backendSessionId: "next-backend" } : {}),
      ...(transition === "generation" ? { remoteGeneration: 2 } : {}),
      ...(transition === "daemon epoch" ? { daemonEpoch: "2" } : {}),
    };
    if (transition === "hidden") {
      await act(async () => {
        view.rerender(<NativeTerminalVisibilityProvider visible={false}><NativeTerminalPane session={session} /></NativeTerminalVisibilityProvider>);
      });
      expect(view.getByTestId("native-terminal-pane")).toHaveAttribute("data-native-terminal-input-enabled", "false");
      await act(async () => { wheel(); });
    }
    await act(async () => {
      view.rerender(<NativeTerminalVisibilityProvider visible><NativeTerminalPane session={next} /></NativeTerminalVisibilityProvider>);
    });
    expect(view.getByTestId("native-terminal-pane")).toHaveAttribute("data-native-terminal-input-enabled", "true");
    await act(async () => { wheel(); });
    expect(scrollCalls()).toEqual([]);
    await act(async () => { wheel(); });
    expect(scrollCalls()).toEqual([{ sessionId: next.backendSessionId, generation: next.remoteGeneration, behavior: { type: "delta", rows: 1 },
      wheel: { position: { x: -10, y: -20 }, modifiers: { shift: false, ctrl: false, alt: false, superKey: false, capsLock: false, numLock: false } },
    }]);
  });

  it("does not send wheel IPC outside Tauri", async () => {
    tauriCoreMocks.isTauri.mockReturnValue(false);
    const view = await renderNative(<NativeTerminalPane session={createSession("web-wheel")} />);
    await act(async () => { fireEvent.wheel(view.getByTestId("native-terminal-pane"), { deltaY: 60 }); });
    expect(scrollCalls()).toEqual([]);
    expect(nativeTerminalEventMocks.onNativeTerminalScrollbar).not.toHaveBeenCalled();
  });

  it("coalesces trusted high-frequency wheel bursts into one rAF IPC with exact total rows (10WH_BENCH)", async () => {
    setNativeTerminalWheelCoalescingForTest(true);
    const view = await mountWheelPane();
    const rafCallbacks: FrameRequestCallback[] = [];
    const rafSpy = vi.spyOn(window, "requestAnimationFrame").mockImplementation((cb) => {
      rafCallbacks.push(cb);
      return rafCallbacks.length;
    });
    const cafSpy = vi.spyOn(window, "cancelAnimationFrame").mockImplementation(() => {});
    const rectSpy = vi.spyOn(view.getByTestId("native-terminal-viewport"), "getBoundingClientRect").mockReturnValue({
      left: 10, top: 20, right: 810, bottom: 500, width: 800, height: 480,
      x: 10, y: 20, toJSON: () => ({}),
    });
    const pane = view.getByTestId("native-terminal-pane");

    const frames = 6;
    const eventsPerFrame = 17; // ~1000Hz mouse at 60Hz display
    const totalEvents = frames * eventsPerFrame;
    const t0 = performance.now();
    await act(async () => {
      for (let f = 0; f < frames; f += 1) {
        for (let i = 0; i < eventsPerFrame; i += 1) {
          fireEvent.wheel(pane, { deltaY: 20, clientX: 50, clientY: 80 });
        }
        expect(scrollCalls()).toHaveLength(f);
        const pending = rafCallbacks.splice(0);
        expect(pending.length).toBeGreaterThanOrEqual(1);
        for (const cb of pending) {
          cb(performance.now());
        }
        await new Promise((resolve) => setTimeout(resolve, 0));
      }
    });
    const elapsedMs = performance.now() - t0;

    const calls = scrollCalls();
    expect(calls).toHaveLength(frames);
    const totalRows = calls.reduce((acc, call) => acc + call.behavior.rows, 0);
    expect(totalRows).toBe(totalEvents);
    expect(rectSpy.mock.calls.length).toBeLessThanOrEqual(frames);
    console.log(
      `10WH_BENCH win6_native_wheel_coalescing events=${totalEvents} ipc_calls=${calls.length} reflows=${rectSpy.mock.calls.length} reduction=${(totalEvents / calls.length).toFixed(1)}x total_rows=${totalRows} elapsed_ms=${elapsedMs.toFixed(2)}`,
    );
    rafSpy.mockRestore();
    cafSpy.mockRestore();
  });

  it("flushes pending trusted wheel burst immediately when modifier keys change mid-frame", async () => {
    setNativeTerminalWheelCoalescingForTest(true);
    const view = await mountWheelPane();
    const rafCallbacks: FrameRequestCallback[] = [];
    const rafSpy = vi.spyOn(window, "requestAnimationFrame").mockImplementation((cb) => {
      rafCallbacks.push(cb);
      return rafCallbacks.length;
    });
    const cafSpy = vi.spyOn(window, "cancelAnimationFrame").mockImplementation(() => {});
    const pane = view.getByTestId("native-terminal-pane");

    await act(async () => {
      fireEvent.wheel(pane, { deltaY: 20, shiftKey: false });
      fireEvent.wheel(pane, { deltaY: 20, shiftKey: false });
      expect(scrollCalls()).toHaveLength(0);
      // Modifier changes mid-frame -> previous burst flushes immediately with shift=false
      fireEvent.wheel(pane, { deltaY: 40, shiftKey: true });
      expect(scrollCalls()).toHaveLength(1);
      expect(scrollCalls()[0]).toMatchObject({ behavior: { type: "delta", rows: 2 }, wheel: { modifiers: { shift: false } } });
      // Flush the remaining shift=true burst on rAF
      const cb = rafCallbacks.pop();
      expect(cb).toBeDefined();
      cb!(performance.now());
    });

    expect(scrollCalls()).toHaveLength(2);
    expect(scrollCalls()[1]).toMatchObject({ behavior: { type: "delta", rows: 2 }, wheel: { modifiers: { shift: true } } });
    rafSpy.mockRestore();
    cafSpy.mockRestore();
  });

  it("cancels pending trusted wheel burst on session transition so stale scroll never leaks", async () => {
    setNativeTerminalWheelCoalescingForTest(true);
    const session = { ...createSession("wheel-pane", "wheel-backend"), workspaceId: "ssh:wheel", remoteGeneration: 1 };
    const view = await mountWheelPane(session);
    const rafCallbacks = new Map<number, FrameRequestCallback>();
    let nextRafId = 1;
    const rafSpy = vi.spyOn(window, "requestAnimationFrame").mockImplementation((cb) => {
      const id = nextRafId++;
      rafCallbacks.set(id, cb);
      return id;
    });
    const cafSpy = vi.spyOn(window, "cancelAnimationFrame").mockImplementation((id) => {
      rafCallbacks.delete(id);
    });
    const pane = view.getByTestId("native-terminal-pane");

    await act(async () => {
      fireEvent.wheel(pane, { deltaY: 60 });
    });
    expect(rafCallbacks.size).toBe(1);
    expect(scrollCalls()).toHaveLength(0);

    // Switch session before rAF fires -> pending wheel rAF is cancelled and discarded
    const nextSession = { ...session, id: "next-pane", backendSessionId: "next-backend" };
    await act(async () => {
      view.rerender(<NativeTerminalVisibilityProvider visible><NativeTerminalPane session={nextSession} /></NativeTerminalVisibilityProvider>);
    });
    expect(rafCallbacks.size).toBe(0);
    expect(scrollCalls()).toHaveLength(0);
    rafSpy.mockRestore();
    cafSpy.mockRestore();
  });
});

describe("snapBoundsToDevicePixels", () => {
  it("leaves an already pixel-aligned rect untouched", () => {
    expect(snapBoundsToDevicePixels({ x: 319, y: 44, width: 1617, height: 900 }, 1)).toEqual({
      x: 319,
      y: 44,
      width: 1617,
      height: 900,
    });
  });

  it("treats a half CSS pixel as aligned at 2x because it is a whole device pixel", () => {
    expect(snapBoundsToDevicePixels({ x: 10.5, y: 20, width: 800, height: 600 }, 2)).toEqual({
      x: 10.5,
      y: 20,
      width: 800,
      height: 600,
    });
  });

  it("clamps negative origin coordinates to 0 to prevent compositor layout errors", () => {
    expect(
      snapBoundsToDevicePixels({ x: -0.4, y: -0.2, width: 800, height: 600 }, 1),
    ).toEqual({ x: 0, y: 0, width: 800, height: 600 });
  });

  it("snaps the fractional origin a later split pane inherits outward", () => {
    // Pane B of the reported 4-pane layout: 3840px display, 319px sidebar.
    // The surface must cover the whole reported box, so the origin floors and
    // the trailing edge ceilings instead of rounding to nearest.
    expect(
      snapBoundsToDevicePixels({ x: 1936.8432, y: 44, width: 951.5784, height: 900 }, 1),
    ).toEqual({ x: 1936, y: 44, width: 953, height: 900 });
  });

  it("never leaves a pixel of the reported box uncovered", () => {
    // Every case here used to round one edge inward and expose the webview
    // through the DOM hole as a light seam along the pane border.
    const rects = [
      { x: 1936.8432, y: 44, width: 951.5784, height: 900 },
      { x: 319.4, y: 44.1, width: 1616.3, height: 899.9 },
      { x: 10.5, y: 20.25, width: 800.2, height: 600.49 },
    ];
    for (const rect of rects) {
      for (const scale of [1, 2]) {
        const snapped = snapBoundsToDevicePixels(rect, scale);
        expect(snapped.x).toBeLessThanOrEqual(rect.x);
        expect(snapped.y).toBeLessThanOrEqual(rect.y);
        expect(snapped.x + snapped.width).toBeGreaterThanOrEqual(rect.x + rect.width);
        expect(snapped.y + snapped.height).toBeGreaterThanOrEqual(rect.y + rect.height);
        // Snapping still lands on the device pixel grid.
        for (const edge of [snapped.x, snapped.y, snapped.x + snapped.width, snapped.y + snapped.height]) {
          expect(Math.abs(edge * scale - Math.round(edge * scale))).toBeLessThan(1e-9);
        }
      }
    }
  });

  it("covers a 1px inset relative to the DOM box instead of opening a seam", () => {
    // A divider sits between the panes in the webview layer, so growing the
    // surface to the divider costs nothing visually.
    const paneA = snapBoundsToDevicePixels({ x: 319, y: 44, width: 1616.8432, height: 900 }, 1);
    const paneB = snapBoundsToDevicePixels(
      { x: 319 + 1616.8432 + 1, y: 44, width: 951.5784, height: 900 },
      1,
    );

    expect(paneB.x - (paneA.x + paneA.width)).toBeLessThanOrEqual(0);
    expect(paneA.width).toBe(1617);
  });

  it("covers the panes the native compositor reported on a 448pt retina pane", () => {
    // Geometry from the running app's layer dump: pane A x=381 w=448 and pane B
    // x=832 w=447 at DPR 2, where the drawable was 900x1636 for a 448pt frame.
    // Whole-point frames must pass through untouched at both scales.
    for (const rect of [
      { x: 381, y: 1, width: 448, height: 816 },
      { x: 832, y: 1, width: 447, height: 816 },
    ]) {
      expect(snapBoundsToDevicePixels(rect, 2)).toEqual(rect);
      expect(snapBoundsToDevicePixels(rect, 1)).toEqual(rect);
    }
  });

  it("grows only towards the neighbour, never into the reported box", () => {
    // The 1 px divider case: each pane's trailing edge ceilings towards the
    // divider instead of stopping short of it.
    const paneA = snapBoundsToDevicePixels({ x: 381.4, y: 1, width: 448.3, height: 816 }, 1);
    const paneB = snapBoundsToDevicePixels({ x: 830.8, y: 1, width: 447.2, height: 816 }, 1);

    expect(paneA).toEqual({ x: 381, y: 1, width: 449, height: 816 });
    expect(paneB).toEqual({ x: 830, y: 1, width: 448, height: 816 });
    // A ends exactly where B starts: no gap for the window backdrop to show
    // through, which is what the nearest-rounding version failed to guarantee.
    expect(paneB.x).toBe(paneA.x + paneA.width);
  });

  it("returns the rect unchanged when the scale factor is not usable", () => {
    const bounds = { x: 1936.8432, y: 44, width: 951.5784, height: 900 };

    expect(snapBoundsToDevicePixels(bounds, 0)).toEqual(bounds);
    expect(snapBoundsToDevicePixels(bounds, Number.NaN)).toEqual(bounds);
  });
});

describe("NativeTerminalPane geometry reporting contract", () => {
  const PRESENTED = {
    presented: true, cursorCol: 2, cursorRow: 3, cellWidthPx: 10, cellHeightPx: 20,
  };
  type NativeTerminalReceipt = typeof PRESENTED;

  function deferred<T = void>() {
    let resolve!: (value: T) => void;
    const promise = new Promise<T>((res) => { resolve = res; });
    return { promise, resolve };
  }

  let originalPixelRatio: number;
  let originalGetBoundingClientRect: typeof HTMLElement.prototype.getBoundingClientRect;

  beforeEach(() => {
    tauriCoreMocks.invoke.mockReset();
    tauriCoreMocks.invoke.mockResolvedValue(undefined);
    tauriCoreMocks.isTauri.mockReset();
    tauriCoreMocks.isTauri.mockReturnValue(true);
    nativeTerminalEventMocks.scrollbarListener = null;
    nativeTerminalEventMocks.onNativeTerminalScrollbar.mockClear();

    resizeRecords.length = 0;
    vi.stubGlobal("ResizeObserver", MockResizeObserver);

    originalPixelRatio = window.devicePixelRatio;
    Object.defineProperty(window, "devicePixelRatio", {
      configurable: true,
      value: 2,
    });

    originalGetBoundingClientRect = HTMLElement.prototype.getBoundingClientRect;
    HTMLElement.prototype.getBoundingClientRect = function () {
      return {
        x: 10,
        y: 20,
        width: 800,
        height: 600,
        top: 20,
        bottom: 620,
        left: 10,
        right: 810,
        toJSON: () => ({}),
      } as DOMRect;
    };
  });

  afterEach(() => {
    cleanup();
    vi.unstubAllGlobals();
    Object.defineProperty(window, "devicePixelRatio", {
      configurable: true,
      value: originalPixelRatio,
    });
    HTMLElement.prototype.getBoundingClientRect = originalGetBoundingClientRect;
  });

  it("measures viewport DOM geometry and passes bounds and scaleFactor in cmd_native_terminal_attach on mount", async () => {
    const session = createSession("term-session-presize");

    await renderNative(<NativeTerminalPane sessionId="term-session-presize" session={session} />);

    expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_native_terminal_attach", {
        attachTuple: expectedNativeBinding("term-session-presize"),
        remainingMs: expect.any(Number),
      sessionId: "term-session-presize",
      bounds: {
        x: 10,
        y: 20,
        width: 800,
        height: 600,
      },
      scaleFactor: 2,
    });
  });

  it("snaps a fractional split-pane rect to cover the whole reported box before attaching", async () => {
    Object.defineProperty(window, "devicePixelRatio", { configurable: true, value: 1 });
    HTMLElement.prototype.getBoundingClientRect = function () {
      return {
        x: 1936.8432,
        y: 44.5,
        width: 951.5784,
        height: 900.25,
        top: 44.5,
        bottom: 944.75,
        left: 1936.8432,
        right: 2888.4216,
        toJSON: () => ({}),
      } as DOMRect;
    };

    const session = createSession("term-session-fractional");
    await renderNative(<NativeTerminalPane sessionId="term-session-fractional" session={session} />);

    expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_native_terminal_attach", {
        attachTuple: expectedNativeBinding("term-session-fractional"),
        remainingMs: expect.any(Number),
      sessionId: "term-session-fractional",
      // 1936.8432 floors to 1936 and 2888.4216 ceilings to 2889: the surface
      // is a superset of the DOM hole, so no webview chrome can show through
      // an uncovered edge. Rounding to nearest used to give x: 1937 here,
      // which started the surface 0.16px inside the pane.
      bounds: { x: 1936, y: 44, width: 953, height: 901 },
      scaleFactor: 1,
    });
  });

  it("rebuilds the resolution query only when the pixel density changes", async () => {
    const matchMedia = vi.spyOn(window, "matchMedia");
    const session = createSession("term-session-dpr-query");
    await renderNative(<NativeTerminalPane sessionId="term-session-dpr-query" session={session} />);
    const queries = () => matchMedia.mock.calls
      .map(([query]) => query)
      .filter((query) => query.startsWith("(resolution:"));
    const mounted = queries().length;
    expect(queries().at(-1)).toBe("(resolution: 2dppx)");

    // When: the window is dragged to a new size at the same density.
    act(() => {
      for (let event = 0; event < 5; event += 1) window.dispatchEvent(new Event("resize"));
    });

    // Then: the existing query keeps watching that density.
    expect(queries()).toHaveLength(mounted);

    // When: the window lands on a monitor with another density.
    Object.defineProperty(window, "devicePixelRatio", { configurable: true, value: 1.5 });
    act(() => { window.dispatchEvent(new Event("resize")); });

    // Then: the query follows the new density once.
    expect(queries()).toHaveLength(mounted + 1);
    expect(queries().at(-1)).toBe("(resolution: 1.5dppx)");
  });

  it.each([
    { qa: "on", measured: true },
    { qa: "off", measured: false },
  ])("measures the QA geometry snapshot on a bounds update only while QA is $qa", async ({ qa, measured }) => {
    resetNativeQaCapabilityForTest();
    onTestFinished(resetNativeQaCapabilityForTest);
    // A QA run keeps an output listener on the pane; its byte channel is outside this contract.
    vi.spyOn(terminalEventBus, "subscribeOutput").mockReturnValue(() => undefined);
    tauriCoreMocks.invoke.mockImplementation(async (command) =>
      command === "cmd_native_qa_enabled" ? qa === "on" : undefined,
    );
    const session = createSession("term-session-qa-snapshot");
    const { getByTestId } = await renderNative(<NativeTerminalPane sessionId="term-session-qa-snapshot" session={session} />);
    await act(async () => undefined);
    expect(nativeQaKnownOff()).toBe(qa === "off");
    const measuredRect = HTMLElement.prototype.getBoundingClientRect;
    HTMLElement.prototype.getBoundingClientRect = function () {
      return { ...measuredRect.call(this), width: 900, right: 910, toJSON: () => ({}) } as DOMRect;
    };
    const measureInput = vi.spyOn(getByTestId("native-terminal-focus-sink"), "getBoundingClientRect");
    tauriCoreMocks.invoke.mockClear();

    // When: the pane is resized and sends its new bounds.
    act(() => { window.dispatchEvent(new Event("resize")); });

    // Then: the input is measured for the snapshot only when QA can consume it.
    expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_native_terminal_set_bounds", expect.objectContaining({
      bounds: expect.objectContaining({ width: 900 }),
    }));
    expect(measureInput.mock.calls.length > 0).toBe(measured);
  });

  it("omits geometry in cmd_native_terminal_attach when viewport has zero-area dimensions on mount", async () => {
    HTMLElement.prototype.getBoundingClientRect = function () {
      return {
        x: 0,
        y: 0,
        width: 0,
        height: 0,
        top: 0,
        bottom: 0,
        left: 0,
        right: 0,
        toJSON: () => ({}),
      } as DOMRect;
    };

    const session = createSession("term-session-zero");
    await renderNative(<NativeTerminalPane sessionId="term-session-zero" session={session} />);

    expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_native_terminal_attach", {
        attachTuple: expectedNativeBinding("term-session-zero"),
        remainingMs: expect.any(Number),
      sessionId: "term-session-zero",
    });
  });

  it("observes DOM rectangle, explicitly attaches session, and reports initial bounds on mount in Tauri mode", async () => {
    const session = createSession("term-session-1");

    await renderNative(<NativeTerminalPane sessionId="term-session-1" session={session} />);

    expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_native_terminal_attach", {
        attachTuple: expectedNativeBinding("term-session-1"),
        remainingMs: expect.any(Number),
      sessionId: "term-session-1",
      bounds: {
        x: 10,
        y: 20,
        width: 800,
        height: 600,
      },
      scaleFactor: 2,
    });

    await waitFor(() => {
      expect(resizeRecords.length).toBeGreaterThan(0);
      expect(tauriCoreMocks.invoke).toHaveBeenCalledWith(
        "cmd_native_terminal_set_bounds",
        {
        attachTuple: expectedNativeBinding("term-session-1"),
        remainingMs: expect.any(Number),
          sessionId: "term-session-1",
          bounds: {
            x: 10,
            y: 20,
            width: 800,
            height: 600,
          },
          scaleFactor: 2,
        },
      );
    });

    const primaryRecord = resizeRecords[0];
    expect(primaryRecord.observer.observe).toHaveBeenCalled();
  });

  it("uses the entire pane height beneath the handle and bottom overlays", async () => {
    // Given: the browser measures the full pane slot.
    const session = createSession("term-session-1");
    let reportBounds = () => {};
    const boundsReported = new Promise<void>((resolve) => { reportBounds = resolve; });
    tauriCoreMocks.invoke.mockImplementation(async (command) => {
      if (command === "cmd_native_terminal_set_bounds") reportBounds();
      return undefined;
    });

    // When: the terminal attaches and reports its viewport.
    const { getByTestId } = await renderNative(<NativeTerminalPane session={session} />);
    await act(async () => { await boundsReported; });

    // Then: neither CSS nor the native bounds subtract permanent chrome space.
    const pane = getByTestId("native-terminal-pane");
    expect(pane.style.marginTop).toBe("");
    expect(pane.style.height).toBe("");
    expect(pane).toHaveClass("h-full");
    expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_native_terminal_set_bounds", {
        attachTuple: expectedNativeBinding("term-session-1"),
        remainingMs: expect.any(Number),
      sessionId: "term-session-1",
      bounds: { x: 10, y: 20, width: 800, height: 600 },
      scaleFactor: 2,
    });
  });

  it("reports changed bounds payload once when geometry changes", async () => {
    const session = createSession("term-session-1");

    const { container } = await renderNative(<NativeTerminalPane sessionId="term-session-1" session={session} />);

    await waitFor(() => {
      expect(resizeRecords.length).toBeGreaterThan(0);
    });

    const observedElement = container.firstElementChild as HTMLElement;
    expect(observedElement).toBeTruthy();

    HTMLElement.prototype.getBoundingClientRect = function () {
      return {
        x: 15,
        y: 25,
        width: 1024,
        height: 768,
        top: 25,
        bottom: 793,
        left: 15,
        right: 1039,
        toJSON: () => ({}),
      } as DOMRect;
    };

    const primaryRecord = resizeRecords[0];
    act(() => {
      primaryRecord.callback(
        [
          {
            target: observedElement,
            contentRect: new DOMRectReadOnly(15, 25, 1024, 768),
            borderBoxSize: [],
            contentBoxSize: [],
            devicePixelContentBoxSize: [],
          } as unknown as ResizeObserverEntry,
        ],
        primaryRecord.observer,
      );
    });

    await waitFor(() => {
      expect(tauriCoreMocks.invoke).toHaveBeenCalledWith(
        "cmd_native_terminal_set_bounds",
        {
        attachTuple: expectedNativeBinding("term-session-1"),
        remainingMs: expect.any(Number),
          sessionId: "term-session-1",
          bounds: {
            x: 15,
            y: 25,
            width: 1024,
            height: 768,
          },
          scaleFactor: 2,
        },
      );
    });
  });

  it("does not retry a resize frame deferred by synchronized output", async () => {
    const session = createSession("term-session-deferred-redraw");
    let renderDeferred = false;
    tauriCoreMocks.invoke.mockImplementation(async (command) => {
      if (command === "cmd_native_terminal_set_bounds") {
        return { presented: !renderDeferred, renderDeferred };
      }
      return undefined;
    });
    await act(async () => {
      await renderNative(<NativeTerminalPane sessionId={session.id} session={session} />);
    });
    const frames: FrameRequestCallback[] = [];
    const requestFrame = vi.spyOn(window, "requestAnimationFrame").mockImplementation((callback) => {
      frames.push(callback);
      return frames.length;
    });
    renderDeferred = true;
    HTMLElement.prototype.getBoundingClientRect = () => new DOMRect(10, 20, 800, 700);
    const record = resizeRecords[0];
    expect(record).toBeDefined();

    await act(async () => {
      record.callback([], record.observer);
    });
    // The resize itself is reported on the next frame.
    expect(requestFrame).toHaveBeenCalledTimes(1);
    await act(async () => {
      frames.shift()!(16);
    });

    expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_native_terminal_set_bounds", {
        attachTuple: expectedNativeBinding(session.id),
        remainingMs: expect.any(Number),
      sessionId: session.id,
      bounds: { x: 10, y: 20, width: 800, height: 700 },
      scaleFactor: 2,
    });
    expect(requestFrame).toHaveBeenCalledTimes(1);
  });

  it("coalesces rapid height increases until the prior native resize completes", async () => {
    const session = createSession("term-session-resize-coalesce");
    let resolveInitialBounds!: () => void;
    const initialBounds = new Promise<void>((resolve) => {
      resolveInitialBounds = resolve;
    });
    tauriCoreMocks.invoke.mockImplementation(async (command, args) => {
      if (
        command === "cmd_native_terminal_set_bounds" &&
        args?.bounds.height === 600
      ) {
        await initialBounds;
      }
      return undefined;
    });

    const { container } = await renderNative(<NativeTerminalPane sessionId={session.id} session={session} />);
    const boundsCalls = () =>
      tauriCoreMocks.invoke.mock.calls.filter(
        ([command]) => command === "cmd_native_terminal_set_bounds",
      );

    await waitFor(() => {
      expect(boundsCalls()).toHaveLength(1);
    });

    const observedElement = container.firstElementChild as HTMLElement;
    const primaryRecord = resizeRecords[0];
    let height = 700;
    HTMLElement.prototype.getBoundingClientRect = function () {
      return {
        x: 10,
        y: 20,
        width: 800,
        height,
        top: 20,
        bottom: 20 + height,
        left: 10,
        right: 810,
        toJSON: () => ({}),
      } as DOMRect;
    };

    act(() => {
      primaryRecord.callback(
        [
          {
            target: observedElement,
            contentRect: new DOMRectReadOnly(10, 20, 800, height),
            borderBoxSize: [],
            contentBoxSize: [],
            devicePixelContentBoxSize: [],
          } as unknown as ResizeObserverEntry,
        ],
        primaryRecord.observer,
      );
      height = 800;
      primaryRecord.callback(
        [
          {
            target: observedElement,
            contentRect: new DOMRectReadOnly(10, 20, 800, height),
            borderBoxSize: [],
            contentBoxSize: [],
            devicePixelContentBoxSize: [],
          } as unknown as ResizeObserverEntry,
        ],
        primaryRecord.observer,
      );
    });

    expect(boundsCalls()).toHaveLength(1);

    resolveInitialBounds();
    await waitFor(() => {
      expect(boundsCalls()).toHaveLength(2);
      expect(boundsCalls()[1]).toEqual([
        "cmd_native_terminal_set_bounds",
        {
          attachTuple: expectedNativeBinding("term-session-resize-coalesce"),
          remainingMs: expect.any(Number),
          sessionId: "term-session-resize-coalesce",
          bounds: { x: 10, y: 20, width: 800, height: 800 },
          scaleFactor: 2,
        },
      ]);
    });
  });

  it("reports a burst of resize notifications within one frame as a single bounds update", async () => {
    const session = createSession("term-session-resize-burst");
    const { container } = await renderNative(<NativeTerminalPane sessionId={session.id} session={session} />);
    const boundsCalls = () =>
      tauriCoreMocks.invoke.mock.calls.filter(
        ([command]) => command === "cmd_native_terminal_set_bounds",
      );
    await waitFor(() => {
      expect(boundsCalls()).toHaveLength(1);
    });

    const frames: FrameRequestCallback[] = [];
    const requestFrame = vi.spyOn(window, "requestAnimationFrame").mockImplementation((callback) => {
      frames.push(callback);
      return frames.length;
    });
    let height = 600;
    HTMLElement.prototype.getBoundingClientRect = function () {
      return new DOMRect(10, 20, 800, height);
    };
    const observedElement = container.firstElementChild as HTMLElement;
    const record = resizeRecords[0];
    act(() => {
      for (let step = 1; step <= 60; step += 1) {
        height = 600 + step;
        record.callback(
          [
            {
              target: observedElement,
              contentRect: new DOMRectReadOnly(10, 20, 800, height),
              borderBoxSize: [],
              contentBoxSize: [],
              devicePixelContentBoxSize: [],
            } as unknown as ResizeObserverEntry,
          ],
          record.observer,
        );
      }
    });
    expect(boundsCalls()).toHaveLength(1);
    expect(requestFrame).toHaveBeenCalledTimes(1);

    await act(async () => {
      frames.shift()!(16);
    });

    expect(boundsCalls()).toHaveLength(2);
    expect(boundsCalls()[1]).toEqual([
      "cmd_native_terminal_set_bounds",
      {
        attachTuple: expectedNativeBinding(session.id),
        remainingMs: expect.any(Number),
        sessionId: session.id,
        bounds: { x: 10, y: 20, width: 800, height: 660 },
        scaleFactor: 2,
      },
    ]);
  });

  it("refreshes the thumb metrics after a height resize changes visible rows", async () => {
    const session = createSession("term-session-resize-scrollbar");
    let metrics = { total: 200, offset: 0, len: 20 };
    tauriCoreMocks.invoke.mockImplementation(async (command) => {
      if (command === "cmd_native_terminal_scrollbar") return metrics;
      return undefined;
    });

    const { container, getByTestId } = await renderNative(<NativeTerminalPane sessionId={session.id} session={session} />);
    const thumb = await waitFor(() => getByTestId("native-terminal-scrollbar-thumb"));
    expect(thumb).toHaveStyle({ height: "10%" });

    metrics = { total: 200, offset: 0, len: 40 };
    HTMLElement.prototype.getBoundingClientRect = function () {
      return {
        x: 10,
        y: 20,
        width: 800,
        height: 800,
        top: 20,
        bottom: 820,
        left: 10,
        right: 810,
        toJSON: () => ({}),
      } as DOMRect;
    };
    const primaryRecord = resizeRecords[0];
    act(() => {
      primaryRecord.callback(
        [
          {
            target: container.firstElementChild as HTMLElement,
            contentRect: new DOMRectReadOnly(10, 20, 800, 800),
            borderBoxSize: [],
            contentBoxSize: [],
            devicePixelContentBoxSize: [],
          } as unknown as ResizeObserverEntry,
        ],
        primaryRecord.observer,
      );
    });

    // The hidden track draws the refreshed metrics once it is revealed.
    await act(async () => undefined);
    fireEvent.pointerEnter(getByTestId("native-terminal-scrollbar-track"));
    await waitFor(() => {
      expect(thumb).toHaveStyle({ height: "20%" });
    });
  });

  it("skips the rejected zero-area measurement and reports the first real one", async () => {
    // A freshly split pane measures zero-area mid-layout. The compositor rejects
    // those dimensions, so the pane must not spend a request on them, and the
    // skipped measurement must not be cached as already-sent, or the pane would
    // stay blank with no bounds and no presentation signal.
    const session = createSession("term-session-1");
    let rect = {
      x: 0,
      y: 0,
      width: 0,
      height: 0,
      top: 0,
      bottom: 0,
      left: 0,
      right: 0,
      toJSON: () => ({}),
    } as DOMRect;
    HTMLElement.prototype.getBoundingClientRect = function () {
      return rect;
    };

    const { container } = await renderNative(<NativeTerminalPane sessionId="term-session-1" session={session} />);

    const boundsCalls = () =>
      tauriCoreMocks.invoke.mock.calls.filter(
        ([command]) => command === "cmd_native_terminal_set_bounds",
      );

    await waitFor(() => {
      expect(resizeRecords.length).toBeGreaterThan(0);
    });
    expect(boundsCalls()).toHaveLength(0);

    const observedElement = container.firstElementChild as HTMLElement;
    rect = {
      x: 236,
      y: 32,
      width: 522,
      height: 818,
      top: 32,
      bottom: 850,
      left: 236,
      right: 758,
      toJSON: () => ({}),
    } as DOMRect;
    const zeroAreaRecord = resizeRecords[0];
    act(() => {
      zeroAreaRecord.callback(
        [
          {
            target: observedElement,
            contentRect: new DOMRectReadOnly(236, 32, 522, 818),
            borderBoxSize: [],
            contentBoxSize: [],
            devicePixelContentBoxSize: [],
          } as unknown as ResizeObserverEntry,
        ],
        zeroAreaRecord.observer,
      );
    });

    await waitFor(() => {
      expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_native_terminal_set_bounds", {
        attachTuple: expectedNativeBinding("term-session-1"),
        remainingMs: expect.any(Number),
        sessionId: "term-session-1",
        bounds: { x: 236, y: 32, width: 522, height: 818 },
        scaleFactor: 2,
      });
    });
    expect(boundsCalls()).toHaveLength(1);
  });

  it("retries an identical measurement after a rejected bounds request", async () => {
    // The cached geometry means "the compositor already has this". A failed
    // request must clear it, otherwise a retry carrying the same rect is deduped
    // away and the surface never receives bounds.
    const consoleSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    const session = createSession("term-session-1");
    let failBounds = true;
    tauriCoreMocks.invoke.mockImplementation(async (command) => {
      if (command === "cmd_native_terminal_set_bounds" && failBounds) {
        throw new Error("invalid dimensions");
      }
      return undefined;
    });

    const { container } = await renderNative(<NativeTerminalPane sessionId="term-session-1" session={session} />);

    const boundsCalls = () =>
      tauriCoreMocks.invoke.mock.calls.filter(
        ([command]) => command === "cmd_native_terminal_set_bounds",
      );
    await waitFor(() => {
      expect(boundsCalls()).toHaveLength(1);
    });

    failBounds = false;
    const observedElement = container.firstElementChild as HTMLElement;
    const retryRecord = resizeRecords[0];
    act(() => {
      retryRecord.callback(
        [
          {
            target: observedElement,
            contentRect: new DOMRectReadOnly(10, 20, 800, 600),
            borderBoxSize: [],
            contentBoxSize: [],
            devicePixelContentBoxSize: [],
          } as unknown as ResizeObserverEntry,
        ],
        retryRecord.observer,
      );
    });

    await waitFor(() => {
      expect(boundsCalls()).toHaveLength(2);
    });
    consoleSpy.mockRestore();
  });

  it("disconnects ResizeObserver and invokes detach on unmount", async () => {
    const session = createSession("term-session-1");

    const { unmount } = await renderNative(<NativeTerminalPane sessionId="term-session-1" session={session} />);

    await waitFor(() => {
      expect(resizeRecords.length).toBeGreaterThan(0);
    });
    const primaryRecord = resizeRecords[0];

    unmount();

    expect(primaryRecord.observer.disconnect).toHaveBeenCalled();
    await waitFor(() => {
      expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_native_terminal_detach", {
        attachTuple: expectedNativeBinding("term-session-1"),
        sessionId: "term-session-1",
      });
    });
  });

  it("presents the replacement terminal before detaching the outgoing terminal", async () => {
    const firstSession = createSession("term-session-1");
    const secondSession = createSession("term-session-2");
    const { rerender } = await renderNative(<NativeTerminalPane sessionId={firstSession.id} session={firstSession} />);
    const replacementBounds = deferred<NativeTerminalReceipt>();
    const replacementPresented = deferred();
    const outgoingDetached = deferred();
    const invocation = tauriCoreMocks.invoke.getMockImplementation();
    tauriCoreMocks.invoke.mockImplementation(async (command, args) => {
      if (command === "cmd_native_terminal_set_bounds" && args?.sessionId === secondSession.backendSessionId) {
        const receipt = await replacementBounds.promise;
        if (receipt?.presented === true) replacementPresented.resolve();
        return receipt;
      }
      if (command === "cmd_native_terminal_detach" && args?.sessionId === firstSession.backendSessionId) outgoingDetached.resolve();
      return invocation?.(command, args);
    });

    await waitFor(() => {
      expect(tauriCoreMocks.invoke).toHaveBeenCalledWith(
        "cmd_native_terminal_set_bounds",
        expect.objectContaining({ sessionId: firstSession.backendSessionId }),
      );
    });
    tauriCoreMocks.invoke.mockClear();

    rerender(<NativeTerminalPane sessionId={secondSession.id} session={secondSession} />);

    await waitFor(() => expect(tauriCoreMocks.invoke).toHaveBeenCalledWith(
      "cmd_native_terminal_set_bounds",
      expect.objectContaining({ sessionId: secondSession.backendSessionId }),
    ));
    expect(tauriCoreMocks.invoke).not.toHaveBeenCalledWith("cmd_native_terminal_detach", {
      attachTuple: expectedNativeBinding(firstSession.backendSessionId),
      sessionId: firstSession.backendSessionId,
    });
    await act(async () => { replacementBounds.resolve({ ...PRESENTED, presented: true }); await replacementPresented.promise; });
    await act(async () => { await outgoingDetached.promise; });

    const commands = tauriCoreMocks.invoke.mock.calls.map(([command]) => command);
    expect(commands.indexOf("cmd_native_terminal_set_bounds")).toBeLessThan(
      commands.indexOf("cmd_native_terminal_detach"),
    );
  });

  it("keeps the outgoing terminal until the last rapid replacement is presented", async () => {
    const firstSession = createSession("term-session-1");
    const secondSession = createSession("term-session-2");
    const thirdSession = createSession("term-session-3");
    let resolveSecondBounds!: (value: NativeTerminalReceipt) => void;
    const secondBounds = new Promise<NativeTerminalReceipt>((resolve) => {
      resolveSecondBounds = resolve;
    });
    const thirdBounds = deferred<NativeTerminalReceipt>();
    const thirdPresented = deferred<NativeTerminalReceipt>();
    const detachedSessions = new Set<string>();
    tauriCoreMocks.invoke.mockImplementation(async (command, args) => {
      if (
        command === "cmd_native_terminal_set_bounds" &&
        args?.sessionId === secondSession.backendSessionId
      ) {
        return secondBounds;
      }
      if (command === "cmd_native_terminal_set_bounds" && args?.sessionId === thirdSession.backendSessionId) {
        const receipt = await thirdBounds.promise;
        if (receipt.presented === true) thirdPresented.resolve(receipt);
        return receipt;
      }
      if (command === "cmd_native_terminal_detach") detachedSessions.add(args?.sessionId);
      return undefined;
    });

    const { rerender } = await renderNative(<NativeTerminalPane sessionId={firstSession.id} session={firstSession} />);
    await waitFor(() => {
      expect(tauriCoreMocks.invoke).toHaveBeenCalledWith(
        "cmd_native_terminal_set_bounds",
        expect.objectContaining({ sessionId: firstSession.backendSessionId }),
      );
    });
    tauriCoreMocks.invoke.mockClear();

    rerender(<NativeTerminalPane sessionId={secondSession.id} session={secondSession} />);
    await waitFor(() => {
      expect(tauriCoreMocks.invoke).toHaveBeenCalledWith(
        "cmd_native_terminal_set_bounds",
        expect.objectContaining({ sessionId: secondSession.backendSessionId }),
      );
    });
    expect(tauriCoreMocks.invoke).not.toHaveBeenCalledWith("cmd_native_terminal_detach", {
        attachTuple: expectedNativeBinding(firstSession.backendSessionId),
      sessionId: firstSession.backendSessionId,
    });

    rerender(<NativeTerminalPane sessionId={thirdSession.id} session={thirdSession} />);
    await waitFor(() => expect(tauriCoreMocks.invoke).toHaveBeenCalledWith(
      "cmd_native_terminal_set_bounds",
      expect.objectContaining({ sessionId: thirdSession.backendSessionId }),
    ));
    expect(detachedSessions).not.toContain(firstSession.backendSessionId);
    expect(detachedSessions).not.toContain(secondSession.backendSessionId);
    await act(async () => { thirdBounds.resolve({ ...PRESENTED, presented: true }); await thirdPresented.promise; });
    await waitFor(() => {
      expect(detachedSessions).toContain(firstSession.backendSessionId);
      expect(detachedSessions).toContain(secondSession.backendSessionId);
    });

    const commands = tauriCoreMocks.invoke.mock.calls.map(([command]) => command);
    const thirdBoundsIndex = commands.lastIndexOf("cmd_native_terminal_set_bounds");
    expect(thirdBoundsIndex).toBeLessThan(commands.indexOf("cmd_native_terminal_detach"));

    resolveSecondBounds({ ...PRESENTED, presented: true });
  });

  it("does not report Tauri geometry bounds in remote/web non-Tauri mode", async () => {
    tauriCoreMocks.isTauri.mockReturnValue(false);
    const session = createSession("term-session-1");

    await renderNative(<NativeTerminalPane sessionId="term-session-1" session={session} />);

    expect(tauriCoreMocks.invoke).not.toHaveBeenCalled();
  });

  it("converts physical native cursor cells to a high-DPI IME anchor", async () => {
    tauriCoreMocks.invoke.mockResolvedValue({
      cols: 160,
      rows: 60,
      rebuiltRows: 1,
      reusedRows: 59,
      cursorCol: 3,
      cursorRow: 2,
      cellWidthPx: 10,
      cellHeightPx: 20,
    });
    const session = createSession("term-session-1");
    const { getByTestId } = await renderNative(<NativeTerminalPane sessionId="term-session-1" session={session} />);
    const textarea = getByTestId("native-terminal-focus-sink") as HTMLTextAreaElement;

    await waitFor(() => {
      expect(textarea.style.left).toBe("15px");
      expect(textarea.style.top).toBe("20px");
      expect(textarea.style.width).toBe("5px");
      expect(textarea.style.height).toBe("10px");
    });
  });
});

describe("NativeTerminalPane focus, keyboard, and IME prototype contract", () => {
  let restorePaneRect: () => void;
  beforeEach(() => {
    // This group exercises Cmd-based macOS shortcuts by default. Ctrl-based cases
    // explicitly opt into useNonMacShortcutPlatform rather than depending on the CI host.
    vi.spyOn(shortcutsModule, "isMacShortcutPlatform").mockReturnValue(true);
    resetNativeTerminalPaneForTest();
    resetNativeTerminalLifecycleForTest();
    restorePaneRect = stubPaneRect();
    tauriCoreMocks.invoke.mockReset();
    tauriCoreMocks.invoke.mockResolvedValue(undefined);
    tauriCoreMocks.isTauri.mockReset();
    tauriCoreMocks.isTauri.mockReturnValue(true);
    tauriWindowMocks.reset();
    toastMocks.error.mockClear();
    toastMocks.info.mockClear();
    toastMocks.loading.mockClear();
    toastMocks.success.mockClear();
    toastMocks.dismiss.mockClear();
    resetNativeTerminalVisibilityForTests();
    vi.stubGlobal("ResizeObserver", MockResizeObserver);
  });

  afterEach(() => {
    restorePaneRect();
    cleanup();
    resetNativeTerminalPaneForTest();
    resetNativeTerminalLifecycleForTest();
    resetNativeTerminalVisibilityForTests();
    vi.unstubAllGlobals();
  });

  async function withMacHost<T>(fn: () => T | Promise<T>): Promise<T> {
    const originalPlatform = navigator.platform;
    const originalUserAgent = navigator.userAgent;
    const originalProcessPlatform = process.platform;
    try {
      Object.defineProperty(process, "platform", {
        value: "darwin",
        configurable: true,
      });
      Object.defineProperty(navigator, "platform", {
        value: "MacIntel",
        configurable: true,
      });
      Object.defineProperty(navigator, "userAgent", {
        value: "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15",
        configurable: true,
      });
      return await fn();
    } finally {
      Object.defineProperty(process, "platform", {
        value: originalProcessPlatform,
        configurable: true,
      });
      Object.defineProperty(navigator, "platform", {
        value: originalPlatform,
        configurable: true,
      });
      Object.defineProperty(navigator, "userAgent", {
        value: originalUserAgent,
        configurable: true,
      });
    }
  }

  async function withWindowsHost<T>(fn: () => T | Promise<T>): Promise<T> {
    const originalPlatform = Object.getOwnPropertyDescriptor(navigator, "platform");
    const originalUserAgent = Object.getOwnPropertyDescriptor(navigator, "userAgent");
    const originalProcessPlatform = Object.getOwnPropertyDescriptor(process, "platform");
    try {
      Object.defineProperty(navigator, "platform", { value: "Win32", configurable: true });
      Object.defineProperty(navigator, "userAgent", {
        value: "Mozilla/5.0 (Windows NT 10.0; Win64; x64)",
        configurable: true,
      });
      Object.defineProperty(process, "platform", { value: "win32", configurable: true });
      return await fn();
    } finally {
      for (const [target, key, descriptor] of [
        [navigator, "platform", originalPlatform],
        [navigator, "userAgent", originalUserAgent],
        [process, "platform", originalProcessPlatform],
      ] as const) {
        if (descriptor) Object.defineProperty(target, key, descriptor);
        else Reflect.deleteProperty(target, key);
      }
    }
  }

  it("focuses the hidden input sink and notifies native focus after successful attach", async () => {
    const session = createSession("term-session-1", "daemon-pty-123");
    const { getByTestId } = await renderNative(<NativeTerminalPane sessionId="term-session-1" session={session} />);
    const textarea = getByTestId("native-terminal-focus-sink") as HTMLTextAreaElement;

    await waitFor(() => {
      expect(document.activeElement).toBe(textarea);
      expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_native_terminal_set_focus", {
        sessionId: "daemon-pty-123",
        focused: true,
      });
    });
  });

  it("sends nothing on focus without an outcome and one acknowledgement for the first visible outcome", async () => {
    const session = createSession("term-session-ack", "daemon-pty-ack");
    const acknowledgements = () => tauriCoreMocks.invoke.mock.calls.filter(([cmd]) => cmd === "cmd_agent_acknowledge_outcome");
    const working: TerminalActivity = { isAgent: true, state: "working", title: "omo" };
    const { rerender } = await renderNative(<NativeTerminalPane sessionId="term-session-ack" session={session} activity={working} active={false} />);
    const before = acknowledgements().length;

    await act(async () => {
      rerender(<NativeTerminalPane sessionId="term-session-ack" session={session} activity={working} active />);
    });
    await act(async () => { window.dispatchEvent(new Event("focus")); });
    expect(acknowledgements()).toHaveLength(before);

    const failed: TerminalActivity = { ...working, state: "done", outcome: "error" };
    await act(async () => {
      rerender(<NativeTerminalPane sessionId="term-session-ack" session={session} activity={failed} active />);
    });
    await act(async () => { window.dispatchEvent(new Event("focus")); });
    expect(acknowledgements().slice(before)).toEqual([["cmd_agent_acknowledge_outcome", { sessionId: "daemon-pty-ack" }]]);
  });

  it("acknowledges a screen-rule outcome with no daemon key once across repeated focus", async () => {
    const session = createSession("term-session-local-ack", "daemon-pty-local-ack");
    const acknowledgements = () => tauriCoreMocks.invoke.mock.calls.filter(
      ([cmd, args]) => cmd === "cmd_agent_acknowledge_outcome" && (args as { sessionId?: string })?.sessionId === "daemon-pty-local-ack",
    );
    const screenRule: TerminalActivity = { isAgent: true, state: "done", title: "omo", outcome: "done" };
    const { rerender } = await renderNative(<NativeTerminalPane sessionId="term-session-local-ack" session={session} activity={screenRule} active />);
    expect(acknowledgements()).toHaveLength(0);
    await act(async () => { window.dispatchEvent(new Event("focus")); });
    await waitFor(() => expect(acknowledgements()).toHaveLength(1));
    expect(acknowledgements()[0]).toEqual(["cmd_agent_acknowledge_outcome", { sessionId: "daemon-pty-local-ack" }]);

    for (let i = 0; i < 3; i += 1) {
      await act(async () => { window.dispatchEvent(new Event("focus")); });
      await act(async () => {
        rerender(<NativeTerminalPane sessionId="term-session-local-ack" session={session} activity={screenRule} active={false} />);
      });
      await act(async () => {
        rerender(<NativeTerminalPane sessionId="term-session-local-ack" session={session} activity={{ ...screenRule }} active />);
      });
    }
    expect(acknowledgements()).toHaveLength(1);
  });

  it("resolves target.hostId for daemon:<sha256> projects when sending observeAttention on focus", async () => {
    const digestWorkspaceId = `daemon:${"a".repeat(64)}`;
    localStorage.setItem(
      "ferryx.projects",
      JSON.stringify([
        {
          workspaceId: digestWorkspaceId,
          repoRoot: "/srv/repo",
          target: { kind: "pairedDaemon", hostId: "omarchy", repoPath: "/srv/repo" },
        },
      ]),
    );
    try {
      const session: TerminalSession = {
        ...createSession("term-session-paired", "daemon-pty-omarchy"),
        workspaceId: digestWorkspaceId,
      };
      await renderNative(<NativeTerminalPane sessionId="term-session-paired" session={session} active />);
      await act(async () => {
        window.dispatchEvent(new Event("focus"));
      });
      const observeCalls = tauriCoreMocks.invoke.mock.calls.filter(([cmd]) => cmd === "cmd_attention_observe");
      expect(observeCalls.length).toBeGreaterThan(0);
      expect(observeCalls[observeCalls.length - 1]?.[1]).toMatchObject({
        args: {
          activeSessionRef: "omarchy:daemon-pty-omarchy",
        },
      });
    } finally {
      localStorage.removeItem("ferryx.projects");
    }
  });

  it("reports a paired pane by its owner's session id on focus, input and sink focus", async () => {
    onTestFinished(resetPairedSessionOwnersForTest);
    tauriCoreMocks.invoke.mockImplementation(async (command: string) =>
      command === "cmd_paired_session_owner" ? "owner-1" : undefined);
    const resolved = new Promise<void>((resolve) => {
      const unsubscribe = subscribePairedSessionOwners(() => { unsubscribe(); resolve(); });
    });
    resolvePairedSessionOwners(["daemon-session:p1"]);
    await resolved;

    const session = createSession("term-session-proxy", "daemon-session:p1");
    const { getByTestId } = await renderNative(
      <NativeTerminalPane hostId="omarchy" sessionId="term-session-proxy" session={session} active />,
    );
    const sink = getByTestId("native-terminal-focus-sink");
    const triggers = {
      windowFocus: () => window.dispatchEvent(new Event("focus")),
      input: () => window.dispatchEvent(new CustomEvent("ferryx:session-interacted", { detail: { sessionId: "term-session-proxy" } })),
      sinkFocus: () => fireEvent.focus(sink),
    };
    for (const [name, trigger] of Object.entries(triggers)) {
      tauriCoreMocks.invoke.mockClear();
      await act(async () => { trigger(); });
      const refs = tauriCoreMocks.invoke.mock.calls
        .filter(([command]) => command === "cmd_attention_observe")
        .map(([, args]) => (args as { args: { activeSessionRef: string } }).args.activeSessionRef);
      expect(refs.length, name).toBeGreaterThan(0);
      expect(new Set(refs), name).toEqual(new Set(["omarchy:owner-1"]));
    }
  });

  it("acknowledges paired pane outcomes via cmd_session_acknowledge with hostId:ownerId and local panes via cmd_agent_acknowledge_outcome", async () => {
    onTestFinished(resetPairedSessionOwnersForTest);
    tauriCoreMocks.invoke.mockImplementation(async (command: string) =>
      command === "cmd_paired_session_owner" ? "owner-9" : undefined);
    const resolved = new Promise<void>((resolve) => {
      const unsubscribe = subscribePairedSessionOwners(() => { unsubscribe(); resolve(); });
    });
    resolvePairedSessionOwners(["daemon-session:p9"]);
    await resolved;

    const pairedSession = createSession("term-session-paired-ack", "daemon-session:p9");
    const pairedActivity: TerminalActivity = {
      state: "done",
      title: "Finished",
      isAgent: true,
      episodeId: "ep-paired-9",
    };
    const pairedView = await renderNative(
      <NativeTerminalPane
        hostId="omarchy"
        sessionId="term-session-paired-ack"
        session={pairedSession}
        activity={pairedActivity}
        active
      />,
    );
    tauriCoreMocks.invoke.mockClear();
    await act(async () => {
      window.dispatchEvent(new Event("focus"));
    });
    expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_session_acknowledge", {
      sessionRef: "omarchy:owner-9",
      expectedEpisode: "ep-paired-9",
    });
    expect(
      tauriCoreMocks.invoke.mock.calls.some(([command]) => command === "cmd_agent_acknowledge_outcome"),
    ).toBe(false);
    pairedView.unmount();

    const localSession = createSession("term-session-local-ack", "backend-local-ack");
    const localActivity: TerminalActivity = {
      state: "done",
      title: "Finished local",
      isAgent: true,
      episodeId: "ep-local-1",
    };
    await renderNative(
      <NativeTerminalPane
        sessionId="term-session-local-ack"
        session={localSession}
        activity={localActivity}
        active
      />,
    );
    tauriCoreMocks.invoke.mockClear();
    await act(async () => {
      window.dispatchEvent(new Event("focus"));
    });
    expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_agent_acknowledge_outcome", {
      sessionId: "backend-local-ack",
      expectedEpisode: "ep-local-1",
    });
    expect(
      tauriCoreMocks.invoke.mock.calls.some(([command]) => command === "cmd_session_acknowledge"),
    ).toBe(false);
  });

  it("positions the IME input sink at the native cursor receipt", async () => {
    tauriCoreMocks.invoke.mockResolvedValue({
      cols: 80,
      rows: 24,
      rebuiltRows: 1,
      reusedRows: 23,
      cursorCol: 3,
      cursorRow: 2,
      cellWidthPx: 10,
      cellHeightPx: 20,
    });
    const session = createSession("term-session-1");
    const { getByTestId } = await renderNative(<NativeTerminalPane sessionId="term-session-1" session={session} />);
    const textarea = getByTestId("native-terminal-focus-sink") as HTMLTextAreaElement;

    await waitFor(() => {
      expect(textarea.style.left).toBe("30px");
      expect(textarea.style.top).toBe("40px");
      expect(textarea.style.width).toBe("10px");
      expect(textarea.style.height).toBe("20px");
    });
  });

  it("moves the IME anchor from an out-of-band input receipt, and ignores receipts for other sessions", async () => {
    // T2: the send command no longer returns a receipt, so the candidate window follows the
    // `native_terminal_input_receipt` event. A receipt addressed to a different session must not
    // drag this pane's anchor.
    tauriCoreMocks.invoke.mockResolvedValue({
      cols: 80,
      rows: 24,
      rebuiltRows: 1,
      reusedRows: 23,
      cursorCol: 3,
      cursorRow: 2,
      cellWidthPx: 10,
      cellHeightPx: 20,
    });
    const session = createSession("term-session-1");
    const { getByTestId } = await renderNative(<NativeTerminalPane sessionId="term-session-1" session={session} />);
    const textarea = getByTestId("native-terminal-focus-sink") as HTMLTextAreaElement;

    await waitFor(() => {
      expect(textarea.style.left).toBe("30px");
      expect(textarea.style.top).toBe("40px");
    });
    await waitFor(() => {
      expect(nativeTerminalEventMocks.inputReceiptListeners.length).toBeGreaterThan(0);
    });

    const emitReceipt = (payload: {
      sessionId: string;
      cursorCol: number;
      cursorRow: number;
    }) => {
      act(() => {
        for (const listener of nativeTerminalEventMocks.inputReceiptListeners) {
          listener({
            presented: true,
            cellWidthPx: 10,
            cellHeightPx: 20,
            ...payload,
          });
        }
      });
    };

    emitReceipt({ sessionId: "some-other-session", cursorCol: 9, cursorRow: 9 });
    expect(textarea.style.left).toBe("30px");
    expect(textarea.style.top).toBe("40px");

    emitReceipt({ sessionId: "term-session-1", cursorCol: 5, cursorRow: 6 });
    await waitFor(() => {
      expect(textarea.style.left).toBe("50px");
      expect(textarea.style.top).toBe("120px");
    });
  });

  it("does not re-render for input receipts that leave the IME anchor in place", async () => {
    const session = createSession("term-session-ime-still");
    let commits = 0;
    const { getByTestId } = await renderNative(
      <Profiler id="native-pane" onRender={() => { commits += 1; }}>
        <NativeTerminalPane sessionId="term-session-ime-still" session={session} />
      </Profiler>,
    );
    const textarea = getByTestId("native-terminal-focus-sink") as HTMLTextAreaElement;
    await waitFor(() => {
      expect(nativeTerminalEventMocks.inputReceiptListeners.length).toBeGreaterThan(0);
    });
    const emitReceipt = () => {
      for (const listener of nativeTerminalEventMocks.inputReceiptListeners) {
        listener({ sessionId: "term-session-ime-still", presented: true, cursorCol: 5, cursorRow: 6, cellWidthPx: 10, cellHeightPx: 20 });
      }
    };
    act(emitReceipt);
    const anchored = textarea.style.cssText;
    expect(anchored).toContain("left");
    const committed = commits;

    // When: every keystroke answers with a receipt for the same cursor cell.
    act(() => {
      for (let keystroke = 0; keystroke < 10; keystroke += 1) emitReceipt();
    });

    // Then: the pane does not re-render for an anchor that did not move.
    expect(commits).toBe(committed);
    expect(textarea.style.cssText).toBe(anchored);
  });

  it("records an intercepted pointer even when pane input is disabled", () => {
    const debugSpy = vi.spyOn(switchDebugModule, "switchDebug");
    try {
      const session = createSession("term-session-intercepted");
      render(
        <NativeTerminalVisibilityProvider visible={false}>
          <NativeTerminalPane session={session} />
        </NativeTerminalVisibilityProvider>,
      );
      const overlay = document.createElement("div");
      overlay.setAttribute("data-testid", "intercepting-overlay");
      document.body.appendChild(overlay);
      try {
        fireEvent(overlay, new MouseEvent("pointerdown", {
          bubbles: true,
          clientX: 24,
          clientY: 36,
        }));
        expect(debugSpy).toHaveBeenCalledWith(
          "terminal.surface.input.gate.pointer",
          expect.objectContaining({
            backendSessionId: "term-session-intercepted",
            visible: false,
            reachesPane: false,
            targetTestId: "intercepting-overlay",
          }),
        );
        expect(tauriCoreMocks.invoke.mock.calls.some(([command]) => command === "cmd_native_terminal_mouse")).toBe(false);
      } finally {
        overlay.remove();
      }
    } finally {
      debugSpy.mockRestore();
    }
  });

  it("forwards a primary pointer press for native selection without cancelling the gesture", async () => {
    tauriCoreMocks.invoke.mockResolvedValue({
      cols: 80,
      rows: 24,
      rebuiltRows: 1,
      reusedRows: 23,
      cursorCol: 3,
      cursorRow: 2,
      cellWidthPx: 10,
      cellHeightPx: 20,
    });
    const session = createSession("term-session-1");
    const { getByTestId } = await renderNative(<NativeTerminalPane sessionId="term-session-1" session={session} />);

    const textarea = getByTestId("native-terminal-focus-sink") as HTMLTextAreaElement;
    expect(textarea).toBeInTheDocument();
    expect(textarea.tagName).toBe("TEXTAREA");
    await waitFor(() => {
      expect(textarea.style.width).toBe("10px");
      expect(textarea.style.height).toBe("20px");
    });

    const container = getByTestId("native-terminal-pane");
    tauriCoreMocks.invoke.mockClear();
    const pointerEvent = new MouseEvent("pointerdown", {
      bubbles: true,
      button: 0,
      cancelable: true,
      clientX: 24,
      clientY: 36,
    });

    act(() => {
      container.dispatchEvent(pointerEvent);
    });

    expect(pointerEvent.defaultPrevented).toBe(false);
    expect(document.activeElement).toBe(textarea);
    const pressCall = tauriCoreMocks.invoke.mock.calls.find(
      ([command]) => command === "cmd_native_terminal_mouse",
    );
    expect(pressCall?.[1]).toEqual({
      sessionId: "term-session-1",
      requestId: expect.stringMatching(/^req-.*-term-session-1-\d+$/),
      event: {
        action: "Press",
        button: "Left",
        position: { x: 14, y: 16 },
        modifiers: {
          shift: false,
          ctrl: false,
          alt: false,
          superKey: false,
          capsLock: false,
          numLock: false,
        },
        timestampNs: expect.any(Number),
      },
    });
  });

  it("forwards drag motion and release for native selection without cancelling pointer events", async () => {
    tauriCoreMocks.invoke.mockResolvedValue({
      cols: 80,
      rows: 24,
      rebuiltRows: 1,
      reusedRows: 23,
      cursorCol: 3,
      cursorRow: 2,
      cellWidthPx: 10,
      cellHeightPx: 20,
    });
    const session = createSession("term-session-1");
    const { getByTestId } = await renderNative(<NativeTerminalPane sessionId="term-session-1" session={session} />);
    const textarea = getByTestId("native-terminal-focus-sink") as HTMLTextAreaElement;
    await waitFor(() => {
      expect(textarea.style.width).toBe("10px");
      expect(textarea.style.height).toBe("20px");
    });
    const container = getByTestId("native-terminal-pane");
    tauriCoreMocks.invoke.mockClear();

    const press = new MouseEvent("pointerdown", {
      bubbles: true,
      button: 0,
      cancelable: true,
      clientX: 24,
      clientY: 36,
    });
    Object.defineProperty(press, "pointerId", { value: 7 });
    const move = new MouseEvent("pointermove", {
      bubbles: true,
      cancelable: true,
      clientX: 72,
      clientY: 54,
    });
    Object.defineProperty(move, "pointerId", { value: 7 });
    const release = new MouseEvent("pointerup", {
      bubbles: true,
      cancelable: true,
      clientX: 72,
      clientY: 54,
    });
    Object.defineProperty(release, "pointerId", { value: 7 });

    let motionFrame: FrameRequestCallback | null = null;
    vi.spyOn(window, "requestAnimationFrame").mockImplementation((callback) => {
      motionFrame = callback;
      return 1;
    });

    act(() => {
      container.dispatchEvent(press);
      document.dispatchEvent(move);
    });
    act(() => {
      motionFrame?.(performance.now());
    });
    act(() => {
      document.dispatchEvent(release);
    });

    expect(press.defaultPrevented).toBe(false);
    expect(move.defaultPrevented).toBe(false);
    expect(release.defaultPrevented).toBe(false);
    await waitFor(() => {
      const mouseCalls = tauriCoreMocks.invoke.mock.calls.filter(
        ([command]) => command === "cmd_native_terminal_mouse",
      );
      expect(mouseCalls.find(([, args]) => args.event.action === "Motion")?.[1]).toEqual({
        sessionId: "term-session-1",
        requestId: expect.stringMatching(/^req-/),
        event: {
          action: "Motion",
          button: "Left",
          position: { x: 62, y: 34 },
          modifiers: {
            shift: false,
            ctrl: false,
            alt: false,
            superKey: false,
            capsLock: false,
            numLock: false,
          },
          timestampNs: expect.any(Number),
        },
      });
      expect(mouseCalls.find(([, args]) => args.event.action === "Release")?.[1]).toEqual({
        sessionId: "term-session-1",
        requestId: expect.stringMatching(/^req-/),
        event: {
          action: "Release",
          button: "Left",
          position: { x: 62, y: 34 },
          modifiers: {
            shift: false,
            ctrl: false,
            alt: false,
            superKey: false,
            capsLock: false,
            numLock: false,
          },
          timestampNs: expect.any(Number),
        },
      });
    });
  });

  it("flushes coalesced drag motion before the release so a short drag still selects", async () => {
    tauriCoreMocks.invoke.mockResolvedValue({
      cols: 80,
      rows: 24,
      rebuiltRows: 1,
      reusedRows: 23,
      cursorCol: 3,
      cursorRow: 2,
      cellWidthPx: 10,
      cellHeightPx: 20,
    });
    const session = createSession("term-session-1");
    const { getByTestId } = await renderNative(<NativeTerminalPane sessionId="term-session-1" session={session} />);
    const textarea = getByTestId("native-terminal-focus-sink") as HTMLTextAreaElement;
    await waitFor(() => {
      expect(textarea.style.width).toBe("10px");
      expect(textarea.style.height).toBe("20px");
    });
    const container = getByTestId("native-terminal-pane");
    tauriCoreMocks.invoke.mockClear();

    const press = new MouseEvent("pointerdown", {
      bubbles: true,
      button: 0,
      cancelable: true,
      clientX: 24,
      clientY: 36,
    });
    Object.defineProperty(press, "pointerId", { value: 9 });
    const move = new MouseEvent("pointermove", {
      bubbles: true,
      cancelable: true,
      clientX: 52,
      clientY: 26,
    });
    Object.defineProperty(move, "pointerId", { value: 9 });
    const release = new MouseEvent("pointerup", {
      bubbles: true,
      cancelable: true,
      clientX: 52,
      clientY: 26,
    });
    Object.defineProperty(release, "pointerId", { value: 9 });

    // The pointer never survives a full animation frame, so the motion stays coalesced.
    vi.spyOn(window, "requestAnimationFrame").mockImplementation(() => 1);

    act(() => {
      container.dispatchEvent(press);
      document.dispatchEvent(move);
      document.dispatchEvent(release);
    });

    await waitFor(() => {
      const actions = tauriCoreMocks.invoke.mock.calls
        .filter(([command]) => command === "cmd_native_terminal_mouse")
        .map(([, args]) => args.event);
      expect(actions.map((event) => [event.action, event.button])).toEqual([
        ["Press", "Left"],
        ["Motion", "Left"],
        ["Release", "Left"],
      ]);
      expect(actions[1]?.position).toEqual({ x: 42, y: 6 });
    });
  });

  it.each([
    { copyOnSelect: true, selectionFinished: true, copies: 1 },
    { copyOnSelect: false, selectionFinished: true, copies: 0 },
    // A plain click leaves no selection behind.
    { copyOnSelect: true, selectionFinished: false, copies: 0 },
  ])("copies $copies time(s) on release with copyOnSelect=$copyOnSelect, selectionFinished=$selectionFinished", async ({
    copyOnSelect,
    selectionFinished,
    copies,
  }) => {
    saveTerminalSettings({ copyOnSelect });
    onTestFinished(() => localStorage.clear());
    let finishRelease: ((receipt: unknown) => void) | undefined;
    const release = new Promise((resolve) => {
      finishRelease = resolve;
    });
    tauriCoreMocks.invoke.mockImplementation(async (cmd, args) =>
      cmd === "cmd_native_terminal_mouse" && args.event.action === "Release" ? release : undefined,
    );
    const callsOf = (cmd: string) => tauriCoreMocks.invoke.mock.calls.filter(([command]) => command === cmd);
    const { getByTestId } = await renderNative(
      <NativeTerminalPane sessionId="term-session-1" session={createSession("term-session-1")} />,
    );

    fireEvent.pointerDown(getByTestId("native-terminal-pane"), { button: 0, pointerId: 3, clientX: 24, clientY: 36 });
    fireEvent.pointerUp(window, { button: 0, pointerId: 3, clientX: 72, clientY: 36 });
    await waitFor(() =>
      expect(callsOf("cmd_native_terminal_mouse").map(([, args]) => args.event.action)).toContain("Release"),
    );
    expect(callsOf("cmd_native_terminal_copy_selection")).toHaveLength(0);

    await act(async () => {
      finishRelease!({ mouseTrackingEnabled: false, selectionFinished });
      await release;
    });
    expect(callsOf("cmd_native_terminal_copy_selection")).toHaveLength(copies);
  });

  it("sends typed native focus and blur intent through IPC", () => {
    const session = createSession("term-session-1");
    const { getByTestId } = render(<NativeTerminalPane sessionId="term-session-1" session={session} />);

    const textarea = getByTestId("native-terminal-focus-sink");

    act(() => {
      textarea.dispatchEvent(new FocusEvent("focusin", { bubbles: true }));
    });

    expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_native_terminal_set_focus", {
      sessionId: "term-session-1",
      focused: true,
    });

    act(() => {
      textarea.dispatchEvent(new FocusEvent("focusout", { bubbles: true }));
    });

    expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_native_terminal_set_focus", {
      sessionId: "term-session-1",
      focused: false,
    });
  });

  it("reports rejected native input IPC commands", async () => {
    const session = createSession("term-session-1");
    const error = new Error("native surface unavailable");
    const consoleErrorSpy = vi.spyOn(console, "error").mockImplementation(() => undefined);
    const { getByTestId } = await renderNative(<NativeTerminalPane sessionId="term-session-1" session={session} />);
    const textarea = getByTestId("native-terminal-focus-sink") as HTMLTextAreaElement;
    tauriCoreMocks.invoke.mockClear();
    tauriCoreMocks.invoke.mockRejectedValue(error);

    try {
      act(() => {
        textarea.value = "a";
        textarea.dispatchEvent(new Event("input", { bubbles: true }));
      });

      await waitFor(() => {
        expect(consoleErrorSpy).toHaveBeenCalledWith("Native terminal IPC command failed", {
          command: "cmd_native_terminal_send_input",
          error,
        });
      });
    } finally {
      consoleErrorSpy.mockRestore();
    }
  });

  it("self-heals detached session on send_input error by re-attaching and retrying input once", async () => {
    const session = createSession("term-session-self-heal");
    const { getByTestId } = await renderNative(<NativeTerminalPane sessionId="term-session-self-heal" session={session} />);
    const textarea = getByTestId("native-terminal-focus-sink");
    await act(async () => {});

    tauriCoreMocks.invoke.mockClear();

    let sendInputAttempts = 0;
    let attachCount = 0;
    tauriCoreMocks.invoke.mockImplementation(async (cmd) => {
      if (cmd === "cmd_native_terminal_send_input") {
        sendInputAttempts++;
        if (sendInputAttempts === 1) {
          throw { code: "SESSION_NOT_FOUND", message: "NoValue", details: { inputWritten: false } };
        }
        return { cursorCol: 5, cursorRow: 10, cellWidthPx: 8, cellHeightPx: 16 };
      }
      if (cmd === "cmd_native_terminal_attach") {
        attachCount++;
        return undefined;
      }
      return undefined;
    });

    await act(async () => {
      fireEvent.input(textarea, { target: { value: "x" } });
    });

    expect(sendInputAttempts).toBe(2);
    expect(attachCount).toBe(1);
  });

  it("does not loop infinitely when input retry repeatedly fails", async () => {
    const session = createSession("term-session-retry-fail");
    const consoleErrorSpy = vi.spyOn(console, "error").mockImplementation(() => undefined);
    const { getByTestId, getByRole } = await renderNative(<NativeTerminalPane sessionId="term-session-retry-fail" session={session} />);
    const textarea = getByTestId("native-terminal-focus-sink");
    await act(async () => {});

    tauriCoreMocks.invoke.mockClear();

    let sendInputAttempts = 0;
    let attachCount = 0;
    tauriCoreMocks.invoke.mockImplementation(async (cmd) => {
      if (cmd === "cmd_native_terminal_send_input") {
        sendInputAttempts++;
        throw { code: "SESSION_NOT_FOUND", message: "PermanentDetachedError", details: { inputWritten: false } };
      }
      if (cmd === "cmd_native_terminal_attach") {
        attachCount++;
        return undefined;
      }
      return undefined;
    });

    try {
      await act(async () => {
        fireEvent.input(textarea, { target: { value: "z" } });
      });

      const alert = getByRole("alert");
      expect(alert).toHaveTextContent("Failed to send terminal input");
      expect(sendInputAttempts).toBe(2);
      expect(attachCount).toBe(1);
    } finally {
      consoleErrorSpy.mockRestore();
    }
  });

  it("tells the user when input was dropped by queue overflow instead of failing silently", async () => {
    // A dropped keystroke that says nothing is the worst outcome: the user believes they typed it.
    const session = createSession("term-session-overflow");
    const { getByTestId, getByRole } = await renderNative(<NativeTerminalPane sessionId="term-session-overflow" session={session} />);
    const textarea = getByTestId("native-terminal-focus-sink");
    await act(async () => {});

    tauriCoreMocks.invoke.mockClear();
    tauriCoreMocks.invoke.mockImplementation(async (cmd) => {
      if (cmd === "cmd_native_terminal_send_input") {
        throw new NativeTerminalQueueOverflowError();
      }
      return undefined;
    });

    await act(async () => {
      fireEvent.input(textarea, { target: { value: "q" } });
    });

    expect(getByRole("alert")).toHaveTextContent("Input dropped");
  });

  it("shows partial input delivery without retrying the whole input", async () => {
    const session = createSession("term-session-partial");
    const { getByTestId, getByRole } = await renderNative(<NativeTerminalPane sessionId="term-session-partial" session={session} />);
    tauriCoreMocks.invoke.mockClear();
    tauriCoreMocks.invoke.mockImplementation(async (cmd) => {
      if (cmd === "cmd_native_terminal_send_input") {
        throw { code: "PTY_IO_ERROR", message: "stalled", details: { inputWritten: true, partial: true, bytesWritten: 1 } };
      }
      return undefined;
    });
    await act(async () => {
      fireEvent.input(getByTestId("native-terminal-focus-sink"), { target: { value: "ab" } });
    });
    expect(getByRole("alert")).toBeVisible();
    expect(tauriCoreMocks.invoke.mock.calls.filter(([cmd]) => cmd === "cmd_native_terminal_send_input")).toHaveLength(1);
  });

  it.each([true, false])("shows a paste failure without replay when its byte count is exact=%s", async (exact) => {
    const session = createSession("term-session-paste-failure");
    const { getByTestId, getByRole } = await renderNative(<NativeTerminalPane sessionId={session.id} session={session} />);
    tauriCoreMocks.invoke.mockClear();
    tauriCoreMocks.invoke.mockImplementation(async (cmd) => {
      if (cmd === "cmd_native_terminal_paste") {
        throw { code: "PTY_IO_ERROR", message: "stalled", details: {
          inputWritten: exact ? true : null, partial: true,
          bytesWritten: exact ? 1 : 0, bytesWrittenExact: exact,
        } };
      }
      return undefined;
    });
    await act(async () => {
      fireEvent.paste(getByTestId("native-terminal-focus-sink"), {
        clipboardData: { types: ["text/plain"], getData: () => "ab", files: [] },
      });
    });
    expect(getByRole("alert")).toBeVisible();
    expect(tauriCoreMocks.invoke.mock.calls.filter(([cmd]) => cmd === "cmd_native_terminal_paste")).toHaveLength(1);
  });

  it("delivers every key of a printable burst typed faster than the input IPC round trip", async () => {
    // One sendInput per printable key; the queue admits at most 17 entries per session (the
    // daemon's pending-operation bound), so a longer burst must not lose its tail while the
    // head IPC is still pending.
    const session = createSession("term-session-burst");
    const { getByTestId } = await renderNative(<NativeTerminalPane sessionId="term-session-burst" session={session} />);
    const textarea = getByTestId("native-terminal-focus-sink");
    await act(async () => {});

    let releaseHead!: () => void;
    const headPending = new Promise<void>((resolve) => {
      releaseHead = resolve;
    });
    const sentTexts: string[] = [];
    tauriCoreMocks.invoke.mockClear();
    tauriCoreMocks.invoke.mockImplementation(async (cmd, args) => {
      if (cmd === "cmd_native_terminal_send_input") {
        const text = (args?.input as { text?: string } | undefined)?.text;
        if (typeof text === "string") sentTexts.push(text);
        if (sentTexts.length === 1) await headPending;
      }
      return undefined;
    });

    const burst = "abcdefghijklmnopqrstuvwxyz0123";
    expect(burst.length).toBeGreaterThan(17);
    act(() => {
      for (const key of burst) {
        textarea.dispatchEvent(new KeyboardEvent("keydown", { key, bubbles: true, cancelable: true }));
      }
    });
    expect(sentTexts).toEqual(["a"]);

    await act(async () => {
      releaseHead();
    });

    await waitFor(() => {
      expect(sentTexts.join("")).toBe(burst);
    });
    expect(getTerminalInputDropCount("overflow")).toBe(0);
  });

  it("encodes and forwards non-printable control keys on keydown without duplicating printable input", async () => {
    const session = createSession("term-session-1");
    const { getByTestId } = await renderNative(<NativeTerminalPane sessionId="term-session-1" session={session} />);

    const textarea = getByTestId("native-terminal-focus-sink");

    act(() => {
      textarea.dispatchEvent(
        new KeyboardEvent("keydown", {
          key: "Enter",
          code: "Enter",
          bubbles: true,
          cancelable: true,
        }),
      );
    });

    await waitFor(() => {
      expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_native_terminal_send_input", {
        requestId: expect.stringMatching(/^req-/),
        sessionId: "term-session-1",
        input: {
          keyEvent: {
            key: "Enter",
            action: "Press",
            modifiers: {
              shift: false,
              ctrl: false,
              alt: false,
              superKey: false,
              capsLock: false,
              numLock: false,
            },
            utf8: null,
          },
        },
      });
    });

    act(() => {
      textarea.dispatchEvent(
        new KeyboardEvent("keydown", {
          key: "ArrowUp",
          code: "ArrowUp",
          shiftKey: true,
          bubbles: true,
          cancelable: true,
        }),
      );
    });

    await waitFor(() => {
      expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_native_terminal_send_input", {
        requestId: expect.stringMatching(/^req-/),
        sessionId: "term-session-1",
        input: {
          keyEvent: {
            key: "ArrowUp",
            action: "Press",
            modifiers: {
              shift: true,
              ctrl: false,
              alt: false,
              superKey: false,
              capsLock: false,
              numLock: false,
            },
            utf8: null,
          },
        },
      });
    });
  });

  it("forwards macOS word-navigation and word-deletion chords instead of letting the focus sink edit itself", async () => {
    const session = createSession("term-session-1");
    const { getByTestId } = await renderNative(<NativeTerminalPane sessionId="term-session-1" session={session} />);
    const textarea = getByTestId("native-terminal-focus-sink");

    const chords = [
      { key: "ArrowLeft", altKey: true, expected: { alt: true, superKey: false } },
      { key: "ArrowRight", altKey: true, expected: { alt: true, superKey: false } },
      { key: "ArrowLeft", metaKey: true, expected: { alt: false, superKey: true } },
      { key: "Backspace", altKey: true, expected: { alt: true, superKey: false } },
      { key: "Backspace", metaKey: true, expected: { alt: false, superKey: true } },
      { key: "Delete", altKey: true, expected: { alt: true, superKey: false } },
    ] as const;

    for (const chord of chords) {
      tauriCoreMocks.invoke.mockClear();
      const event = new KeyboardEvent("keydown", {
        key: chord.key,
        code: chord.key,
        altKey: "altKey" in chord ? chord.altKey : false,
        metaKey: "metaKey" in chord ? chord.metaKey : false,
        bubbles: true,
        cancelable: true,
      });

      act(() => {
        textarea.dispatchEvent(event);
      });

      expect(event.defaultPrevented).toBe(true);
      await waitFor(() => {
        expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_native_terminal_send_input", {
          requestId: expect.stringMatching(/^req-/),
          sessionId: "term-session-1",
          input: {
            keyEvent: {
              key: chord.key,
              action: "Press",
              modifiers: {
                shift: false,
                ctrl: false,
                alt: chord.expected.alt,
                superKey: chord.expected.superKey,
                capsLock: false,
                numLock: false,
              },
              utf8: null,
            },
          },
        });
      });
    }
  });

  it("recovers the physical key when macOS translates an Option chord into a glyph", async () => {
    const session = createSession("term-session-1");
    const { getByTestId } = await renderNative(<NativeTerminalPane sessionId="term-session-1" session={session} />);
    const textarea = getByTestId("native-terminal-focus-sink");

    const chords = [
      { key: "\u0192", code: "KeyF", shiftKey: false, expected: "f" },
      { key: "\u222B", code: "KeyB", shiftKey: false, expected: "b" },
      { key: "\u00C1", code: "KeyF", shiftKey: true, expected: "F" },
      { key: "\u00BA", code: "Digit1", shiftKey: false, expected: "1" },
    ] as const;

    for (const chord of chords) {
      tauriCoreMocks.invoke.mockClear();

      act(() => {
        textarea.dispatchEvent(
          new KeyboardEvent("keydown", {
            key: chord.key,
            code: chord.code,
            altKey: true,
            shiftKey: chord.shiftKey,
            bubbles: true,
            cancelable: true,
          }),
        );
      });

      await waitFor(() => {
        expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_native_terminal_send_input", {
          requestId: expect.stringMatching(/^req-/),
          sessionId: "term-session-1",
          input: {
            keyEvent: {
              key: chord.expected,
              action: "Press",
              modifiers: {
                shift: chord.shiftKey,
                ctrl: false,
                alt: true,
                superKey: false,
                capsLock: false,
                numLock: false,
              },
              utf8: null,
            },
          },
        });
      });
    }
  });

  it("forwards modified character keys through the typed key IPC payload", async () => {
    const session = createSession("term-session-1");
    const { getByTestId } = await renderNative(<NativeTerminalPane sessionId="term-session-1" session={session} />);
    const textarea = getByTestId("native-terminal-focus-sink");
    tauriCoreMocks.invoke.mockClear();

    act(() => {
      textarea.dispatchEvent(
        new KeyboardEvent("keydown", {
          key: "c",
          ctrlKey: true,
          bubbles: true,
          cancelable: true,
        }),
      );
    });

    await waitFor(() => {
      expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_native_terminal_send_input", {
        requestId: expect.stringMatching(/^req-/),
        sessionId: "term-session-1",
        input: {
          keyEvent: {
            key: "c",
            action: "Press",
            modifiers: {
              shift: false,
              ctrl: true,
              alt: false,
              superKey: false,
              capsLock: false,
              numLock: false,
            },
            utf8: null,
          },
        },
      });
    });
  });

  it("sends DOM text paste as one bracketed paste IPC payload", async () => {
    const session = createSession("term-session-1");
    const { getByTestId } = await renderNative(<NativeTerminalPane sessionId="term-session-1" session={session} />);
    const textarea = getByTestId("native-terminal-focus-sink");
    tauriCoreMocks.invoke.mockClear();

    const pasteEvent = new Event("paste", { bubbles: true, cancelable: true });
    Object.defineProperty(pasteEvent, "clipboardData", {
      value: { getData: () => "pasted text from clipboard" },
    });
    act(() => {
      textarea.dispatchEvent(pasteEvent);
    });

    expect(pasteEvent.defaultPrevented).toBe(true);
    await waitFor(() => {
      expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_native_terminal_paste", {
        sessionId: "term-session-1",
        text: "pasted text from clipboard",
      });
    });
  });

  it("sends multiline DOM text paste as a single payload to cmd_native_terminal_paste", async () => {
    const session = createSession("term-session-multiline");
    const { getByTestId } = await renderNative(<NativeTerminalPane sessionId="term-session-multiline" session={session} />);
    const textarea = getByTestId("native-terminal-focus-sink");
    tauriCoreMocks.invoke.mockClear();

    const multilineText = "line 1\r\nline 2\nline 3";
    const pasteEvent = new Event("paste", { bubbles: true, cancelable: true });
    Object.defineProperty(pasteEvent, "clipboardData", {
      value: { getData: () => multilineText },
    });
    act(() => {
      textarea.dispatchEvent(pasteEvent);
    });

    expect(pasteEvent.defaultPrevented).toBe(true);
    await waitFor(() => {
      expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_native_terminal_paste", {
        sessionId: "term-session-multiline",
        text: multilineText,
      });
      const pasteCalls = tauriCoreMocks.invoke.mock.calls.filter(
        ([cmd]) => cmd === "cmd_native_terminal_paste",
      );
      expect(pasteCalls).toHaveLength(1);
    });
  });

  it.each([
    { key: "v", code: "KeyV", description: "Latin v" },
    { key: "ㅍ", code: "KeyV", description: "Korean character ㅍ" },
    { key: "Process", code: "KeyV", description: "IME Process key" },
  ])(
    "claims macOS Cmd+V ($description) on focused textarea and routes native text clipboard content without DOM paste",
    async ({ key, code }) => {
      const session = createSession(`term-session-native-paste-${key}`);
      tauriCoreMocks.invoke.mockImplementation(async (cmd: string) => {
        if (cmd === "cmd_native_terminal_clipboard_content") {
          return { kind: "text", text: "native text from pasteboard" };
        }
        return undefined;
      });

      const { getByTestId } = await renderNative(<NativeTerminalPane sessionId={`term-session-native-paste-${key}`} session={session} />);
      const textarea = getByTestId("native-terminal-focus-sink");
      textarea.focus();
      tauriCoreMocks.invoke.mockClear();

      const pasteShortcut = new KeyboardEvent("keydown", {
        key,
        code,
        metaKey: true,
        bubbles: true,
        cancelable: true,
      });

      act(() => {
        textarea.dispatchEvent(pasteShortcut);
      });

      expect(pasteShortcut.defaultPrevented).toBe(true);

      await waitFor(() => {
        expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_native_terminal_clipboard_content");
        expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_native_terminal_paste", {
          sessionId: `term-session-native-paste-${key}`,
          text: "native text from pasteboard",
        });
      });

      const pasteCalls = tauriCoreMocks.invoke.mock.calls.filter(
        ([cmd]) => cmd === "cmd_native_terminal_paste",
      );
      expect(pasteCalls).toHaveLength(1);
    },
  );

  it("claims macOS Cmd+V on focused textarea and saves clipboard image locally, pasting the local path", async () => {
    const session = createSession("term-session-native-image-paste");
    tauriCoreMocks.invoke.mockImplementation(async (cmd: string) => {
      if (cmd === "cmd_native_terminal_clipboard_content") {
        return { kind: "image" };
      }
      if (cmd === "cmd_local_paste_clipboard_image") {
        return { localPath: "/tmp/ferryx-paste/local-img.png", byteLength: 5678 };
      }
      return undefined;
    });

    const { getByTestId } = await renderNative(<NativeTerminalPane sessionId="term-session-native-image-paste" session={session} />);
    const textarea = getByTestId("native-terminal-focus-sink");
    textarea.focus();
    tauriCoreMocks.invoke.mockClear();

    const pasteShortcut = new KeyboardEvent("keydown", {
      key: "ㅍ",
      code: "KeyV",
      metaKey: true,
      bubbles: true,
      cancelable: true,
    });

    act(() => {
      textarea.dispatchEvent(pasteShortcut);
    });

    expect(pasteShortcut.defaultPrevented).toBe(true);

    await waitFor(() => {
      expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_native_terminal_clipboard_content");
      expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_local_paste_clipboard_image", { sessionId: "term-session-native-image-paste" });
      expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_native_terminal_paste", {
        sessionId: "term-session-native-image-paste",
        text: "/tmp/ferryx-paste/local-img.png ",
      });
    });
  });

  it.each([
    {
      description: "pastes the uploaded remote path",
      result: { remotePath: "/tmp/ferryx-paste/7f3a.png", byteLength: 1234 },
      expectedPaste: "/tmp/ferryx-paste/7f3a.png ",
      expectedChordCalls: 0,
    },
    {
      description: "degrades to the agent's paste chord without an error toast when the clipboard held no image",
      result: null,
      expectedPaste: null,
      expectedChordCalls: 1,
    },
  ])(
    "sends a clipboard image to the SSH host owning a remote pane and $description",
    async ({ result, expectedPaste, expectedChordCalls }) => {
      const sessionId = `term-session-remote-image-${result ? "ok" : "none"}`;
      const session = { ...createSession(sessionId), workspaceId: "ssh:9f2c" };
      tauriCoreMocks.invoke.mockImplementation(async (cmd: string) => {
        if (cmd === "cmd_native_terminal_clipboard_content") return { kind: "image" };
        if (cmd === "cmd_ssh_paste_clipboard_image") return result;
        return undefined;
      });

      const { getByTestId } = await renderNative(<NativeTerminalPane sessionId={sessionId} session={session} />);
      const textarea = getByTestId("native-terminal-focus-sink");
      textarea.focus();
      tauriCoreMocks.invoke.mockClear();
      toastMocks.error.mockClear();

      act(() => {
        textarea.dispatchEvent(
          new KeyboardEvent("keydown", {
            key: "v",
            code: "KeyV",
            metaKey: true,
            bubbles: true,
            cancelable: true,
          }),
        );
      });

      await waitFor(() => {
        expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_ssh_paste_clipboard_image", {
          workspaceId: "ssh:9f2c",
        });
      });

      await waitFor(() => {
        const chordCalls = tauriCoreMocks.invoke.mock.calls.filter(
          ([cmd, args]) =>
            cmd === "cmd_native_terminal_send_input" && args?.input?.text === "\u0016",
        );
        expect(chordCalls).toHaveLength(expectedChordCalls);
        const pasteCalls = tauriCoreMocks.invoke.mock.calls.filter(
          ([cmd]) => cmd === "cmd_native_terminal_paste",
        );
        expect(pasteCalls.map(([, args]) => args?.text)).toEqual(
          expectedPaste === null ? [] : [expectedPaste],
        );
        if (result === null) {
          // A host that cannot read a clipboard image is not a failure: the pane hands the paste
          // back to the terminal, so the agent reads the clipboard through its own paste chord.
          expect(toastMocks.error).not.toHaveBeenCalled();
        }
      });
    },
  );

  it("saves a local pane clipboard image and never uploads it over SSH or daemon", async () => {
    const session = createSession("term-session-local-image-paste");
    tauriCoreMocks.invoke.mockImplementation(async (cmd: string) => {
      if (cmd === "cmd_native_terminal_clipboard_content") return { kind: "image" };
      if (cmd === "cmd_local_paste_clipboard_image") {
        return { localPath: "/tmp/ferryx-paste/local-pane.png", byteLength: 1234 };
      }
      return undefined;
    });

    const { getByTestId } = await renderNative(<NativeTerminalPane sessionId="term-session-local-image-paste" session={session} />);
    const textarea = getByTestId("native-terminal-focus-sink");
    textarea.focus();
    tauriCoreMocks.invoke.mockClear();

    act(() => {
      textarea.dispatchEvent(
        new KeyboardEvent("keydown", {
          key: "v",
          code: "KeyV",
          metaKey: true,
          bubbles: true,
          cancelable: true,
        }),
      );
    });

    await waitFor(() => {
      expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_local_paste_clipboard_image", { sessionId: "term-session-local-image-paste" });
      expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_native_terminal_paste", {
        sessionId: "term-session-local-image-paste",
        text: "/tmp/ferryx-paste/local-pane.png ",
      });
    });
    expect(tauriCoreMocks.invoke).not.toHaveBeenCalledWith(
      "cmd_ssh_paste_clipboard_image",
      expect.anything(),
    );
    expect(tauriCoreMocks.invoke).not.toHaveBeenCalledWith(
      "cmd_daemon_paste_clipboard_image",
      expect.anything(),
    );
  });

  it("claims Ctrl+V with Korean layout key ㅍ on focused textarea and routes native text clipboard content", async () => {
    useNonMacShortcutPlatform();
    const session = createSession("term-session-korean-ctrl-v");
    tauriCoreMocks.invoke.mockImplementation(async (cmd: string) => {
      if (cmd === "cmd_native_terminal_clipboard_content") {
        return { kind: "text", text: "native text from pasteboard" };
      }
      return undefined;
    });

    const { getByTestId } = await renderNative(<NativeTerminalPane sessionId="term-session-korean-ctrl-v" session={session} />);
    const textarea = getByTestId("native-terminal-focus-sink");
    textarea.focus();
    tauriCoreMocks.invoke.mockClear();

    const pasteShortcut = new KeyboardEvent("keydown", {
      key: "ㅍ",
      code: "KeyV",
      ctrlKey: true,
      bubbles: true,
      cancelable: true,
    });

    act(() => {
      textarea.dispatchEvent(pasteShortcut);
    });

    expect(pasteShortcut.defaultPrevented).toBe(true);

    await waitFor(() => {
      expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_native_terminal_clipboard_content");
      expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_native_terminal_paste", {
        sessionId: "term-session-korean-ctrl-v",
        text: "native text from pasteboard",
      });
    });

    const pasteCalls = tauriCoreMocks.invoke.mock.calls.filter(
      ([cmd]) => cmd === "cmd_native_terminal_paste",
    );
    expect(pasteCalls).toHaveLength(1);
  });

  it("claims Ctrl+V with Latin v on focused textarea and routes native text clipboard content", async () => {
    useNonMacShortcutPlatform();
    const session = createSession("term-session-latin-ctrl-v");
    tauriCoreMocks.invoke.mockImplementation(async (cmd: string) => {
      if (cmd === "cmd_native_terminal_clipboard_content") {
        return { kind: "text", text: "native text from pasteboard" };
      }
      return undefined;
    });

    const { getByTestId } = await renderNative(<NativeTerminalPane sessionId="term-session-latin-ctrl-v" session={session} />);
    const textarea = getByTestId("native-terminal-focus-sink");
    textarea.focus();
    tauriCoreMocks.invoke.mockClear();

    const pasteShortcut = new KeyboardEvent("keydown", {
      key: "v",
      code: "KeyV",
      ctrlKey: true,
      bubbles: true,
      cancelable: true,
    });

    act(() => {
      textarea.dispatchEvent(pasteShortcut);
    });

    expect(pasteShortcut.defaultPrevented).toBe(true);

    await waitFor(() => {
      expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_native_terminal_clipboard_content");
      expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_native_terminal_paste", {
        sessionId: "term-session-latin-ctrl-v",
        text: "native text from pasteboard",
      });
    });

    const pasteCalls = tauriCoreMocks.invoke.mock.calls.filter(
      ([cmd]) => cmd === "cmd_native_terminal_paste",
    );
    expect(pasteCalls).toHaveLength(1);
  });

  it("claims Ctrl+Shift+V on focused textarea and routes native text clipboard content", async () => {
    useNonMacShortcutPlatform();
    const session = createSession("term-session-ctrl-shift-v");
    tauriCoreMocks.invoke.mockImplementation(async (cmd: string) => {
      if (cmd === "cmd_native_terminal_clipboard_content") {
        return { kind: "text", text: "ctrl shift v text" };
      }
      return undefined;
    });

    const { getByTestId } = await renderNative(<NativeTerminalPane sessionId="term-session-ctrl-shift-v" session={session} />);
    const textarea = getByTestId("native-terminal-focus-sink");
    textarea.focus();
    tauriCoreMocks.invoke.mockClear();

    const pasteShortcut = new KeyboardEvent("keydown", {
      key: "V",
      code: "KeyV",
      ctrlKey: true,
      shiftKey: true,
      bubbles: true,
      cancelable: true,
    });

    act(() => {
      textarea.dispatchEvent(pasteShortcut);
    });

    expect(pasteShortcut.defaultPrevented).toBe(true);

    await waitFor(() => {
      expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_native_terminal_clipboard_content");
      expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_native_terminal_paste", {
        sessionId: "term-session-ctrl-shift-v",
        text: "ctrl shift v text",
      });
    });
  });

  it("claims Shift+Insert on focused textarea and routes native text clipboard content", async () => {
    const session = createSession("term-session-shift-insert");
    tauriCoreMocks.invoke.mockImplementation(async (cmd: string) => {
      if (cmd === "cmd_native_terminal_clipboard_content") {
        return { kind: "text", text: "shift insert text" };
      }
      return undefined;
    });

    const { getByTestId } = await renderNative(<NativeTerminalPane sessionId="term-session-shift-insert" session={session} />);
    const textarea = getByTestId("native-terminal-focus-sink");
    textarea.focus();
    tauriCoreMocks.invoke.mockClear();

    const pasteShortcut = new KeyboardEvent("keydown", {
      key: "Insert",
      code: "Insert",
      shiftKey: true,
      bubbles: true,
      cancelable: true,
    });

    act(() => {
      textarea.dispatchEvent(pasteShortcut);
    });

    expect(pasteShortcut.defaultPrevented).toBe(true);

    await waitFor(() => {
      expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_native_terminal_clipboard_content");
      expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_native_terminal_paste", {
        sessionId: "term-session-shift-insert",
        text: "shift insert text",
      });
    });
  });

  it("delivers Escape during a pending large paste before later text", async () => {
    const session = createSession("term-paste-control");
    let releasePaste!: () => void;
    let pasteStarted!: () => void;
    let controlSent!: () => void;
    const pendingPaste = new Promise<void>(resolve => { releasePaste = resolve; });
    const started = new Promise<void>(resolve => { pasteStarted = resolve; });
    const interrupted = new Promise<void>(resolve => { controlSent = resolve; });
    const delivered: string[] = [];
    tauriCoreMocks.invoke.mockImplementation(async cmd => {
      if (cmd === "cmd_native_terminal_clipboard_content") return { kind: "text", text: "x".repeat(300 * 1024) };
      if (cmd === "cmd_native_terminal_paste") {
        pasteStarted();
        await pendingPaste;
        delivered.push("paste");
      }
      if (cmd === "cmd_native_terminal_send_input") {
        delivered.push("key");
        controlSent();
      }
      return undefined;
    });
    const view = await renderNative(<NativeTerminalPane sessionId={session.id} session={session} />);
    const sink = view.getByTestId("native-terminal-focus-sink");
    sink.focus();
    let deadlineTimer!: ReturnType<typeof setTimeout>;
    const deadline = new Promise<never>((_, reject) => {
      deadlineTimer = setTimeout(() => reject(new Error("Paste/control IPC event not received")), 2000);
    });
    try {
      await act(async () => {
        fireEvent.keyDown(sink, { key: "Insert", code: "Insert", shiftKey: true });
        await Promise.race([started, deadline]);
      });
      await act(async () => {
        fireEvent.keyDown(sink, { key: "Escape", code: "Escape" });
        await Promise.race([interrupted, deadline]);
      });
      expect(delivered).toEqual(["key"]);
    } finally {
      clearTimeout(deadlineTimer);
      await act(async () => { releasePaste(); await pendingPaste; });
    }
    expect(delivered).toEqual(["key", "paste"]);
  });

  it("claims Ctrl+V on focused textarea and saves clipboard image locally, pasting the local path", async () => {
    useNonMacShortcutPlatform();
    const session = createSession("term-session-native-image-paste-ctrl-v");
    tauriCoreMocks.invoke.mockImplementation(async (cmd: string) => {
      if (cmd === "cmd_native_terminal_clipboard_content") {
        return { kind: "image" };
      }
      if (cmd === "cmd_local_paste_clipboard_image") {
        return { localPath: "/tmp/ferryx-paste/ctrl-v.png", byteLength: 999 };
      }
      return undefined;
    });

    const { getByTestId } = await renderNative(<NativeTerminalPane sessionId="term-session-native-image-paste-ctrl-v" session={session} />);
    const textarea = getByTestId("native-terminal-focus-sink");
    textarea.focus();
    tauriCoreMocks.invoke.mockClear();

    const pasteShortcut = new KeyboardEvent("keydown", {
      key: "ㅍ",
      code: "KeyV",
      ctrlKey: true,
      bubbles: true,
      cancelable: true,
    });

    act(() => {
      textarea.dispatchEvent(pasteShortcut);
    });

    expect(pasteShortcut.defaultPrevented).toBe(true);

    await waitFor(() => {
      expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_native_terminal_clipboard_content");
      expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_local_paste_clipboard_image", { sessionId: "term-session-native-image-paste-ctrl-v" });
      expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_native_terminal_paste", {
        sessionId: "term-session-native-image-paste-ctrl-v",
        text: "/tmp/ferryx-paste/ctrl-v.png ",
      });
    });
  });

  it("routes AppKit-consumed macOS Cmd+V to the last-focused split terminal exactly once", async () => {
    const leftSession = createSession("term-session-native-menu-paste-left");
    const rightSession = createSession("term-session-native-menu-paste-right");
    tauriCoreMocks.invoke.mockImplementation(async (cmd: string) => {
      if (cmd === "cmd_native_terminal_clipboard_content") {
        return { kind: "image" };
      }
      if (cmd === "cmd_local_paste_clipboard_image") {
        return { localPath: "/tmp/ferryx-paste/right.png", byteLength: 100 };
      }
      return undefined;
    });

    const { getAllByTestId } = await renderNative(<div>
        <NativeTerminalPane sessionId="term-session-native-menu-paste-left" session={leftSession} />
        <NativeTerminalPane sessionId="term-session-native-menu-paste-right" session={rightSession} />
      </div>);
    const [leftSink, rightSink] = getAllByTestId("native-terminal-focus-sink");
    act(() => {
      leftSink.focus();
      rightSink.focus();
    });
    tauriCoreMocks.invoke.mockClear();

    act(() => {
      for (const listener of nativeTerminalEventMocks.pasteListeners) {
        listener();
      }
    });

    await waitFor(() => {
      expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_native_terminal_clipboard_content");
      expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_local_paste_clipboard_image", { sessionId: "term-session-native-menu-paste-right" });
      expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_native_terminal_paste", {
        sessionId: "term-session-native-menu-paste-right",
        text: "/tmp/ferryx-paste/right.png ",
      });
    });
    const leftPastes = tauriCoreMocks.invoke.mock.calls.filter(
      ([cmd, args]) =>
        cmd === "cmd_native_terminal_paste" &&
        (args as { sessionId?: string })?.sessionId === "term-session-native-menu-paste-left",
    );
    const rightPastes = tauriCoreMocks.invoke.mock.calls.filter(
      ([cmd, args]) =>
        cmd === "cmd_native_terminal_paste" &&
        (args as { sessionId?: string })?.sessionId === "term-session-native-menu-paste-right",
    );
    expect(leftPastes).toHaveLength(0);
    expect(rightPastes).toHaveLength(1);
  });

  it("routes AppKit-consumed Cmd+V to the pane whose focus sink holds DOM focus when the last-focused id is stale", async () => {
    const leftSession = createSession("term-session-native-stale-left");
    const rightSession = createSession("term-session-native-stale-right");
    tauriCoreMocks.invoke.mockImplementation(async (cmd: string) => {
      if (cmd === "cmd_native_terminal_clipboard_content") return { kind: "text", text: "pasted" };
      return undefined;
    });

    const { getAllByTestId } = await renderNative(<div>
        <NativeTerminalPane sessionId="term-session-native-stale-left" session={leftSession} />
        <NativeTerminalPane sessionId="term-session-native-stale-right" session={rightSession} />
      </div>);
    const [leftSink, rightSink] = getAllByTestId("native-terminal-focus-sink");
    act(() => {
      leftSink.focus();
    });
    // A native focus event names the right pane, but its sink cannot take DOM focus (the surface
    // is mid-relayout), so DOM focus stays in the left sink while the last-focused id moves right.
    rightSink.focus = () => undefined;
    act(() => {
      for (const listener of nativeTerminalEventMocks.focusListeners) listener("term-session-native-stale-right");
    });
    expect(document.activeElement).toBe(leftSink);
    tauriCoreMocks.invoke.mockClear();

    act(() => {
      for (const listener of nativeTerminalEventMocks.pasteListeners) listener();
    });

    await waitFor(() => {
      const pastes = tauriCoreMocks.invoke.mock.calls.filter(([cmd]) => cmd === "cmd_native_terminal_paste");
      expect(pastes).toEqual([["cmd_native_terminal_paste", { sessionId: "term-session-native-stale-left", text: "pasted" }]]);
    });
  });

  it("pastes the image, not its address, when a DOM paste carries a lone URL beside image data", async () => {
    const sessionId = "term-session-dom-url-image";
    const session = createSession(sessionId);
    tauriCoreMocks.invoke.mockImplementation(async (cmd: string) => {
      if (cmd === "cmd_local_paste_clipboard_image") return { localPath: "/tmp/ferryx-paste/u.png", byteLength: 1 };
      return undefined;
    });

    const { getByTestId } = await renderNative(<NativeTerminalPane sessionId={sessionId} session={session} />);
    const textarea = getByTestId("native-terminal-focus-sink");
    textarea.focus();
    tauriCoreMocks.invoke.mockClear();

    const pasteEvent = new Event("paste", { bubbles: true, cancelable: true });
    Object.defineProperty(pasteEvent, "clipboardData", {
      value: {
        getData: (type: string) => (type === "text/plain" ? "https://cdn.example.com/cat.png" : ""),
        items: [{ kind: "string", type: "text/plain" }, { kind: "file", type: "image/png" }],
      },
    });
    act(() => {
      textarea.dispatchEvent(pasteEvent);
    });

    await waitFor(() => {
      expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_local_paste_clipboard_image", { sessionId });
      expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_native_terminal_paste", { sessionId, text: "/tmp/ferryx-paste/u.png " });
    });
    expect(tauriCoreMocks.invoke).not.toHaveBeenCalledWith("cmd_native_terminal_paste", {
      sessionId,
      text: "https://cdn.example.com/cat.png",
    });
  });

  it("treats a pane whose session already names its agent as an agent before activity arrives", async () => {
    // agentReadsLocalClipboard is gated by isWindowsHost(), which reads process.platform before any
    // navigator signal, so this group's shortcut-platform mock alone does not make the host macOS.
    await withMacHost(async () => {
      const sessionId = "term-session-agent-type-before-activity";
      const session = { ...createSession(sessionId), agentType: "claude" };
      tauriCoreMocks.invoke.mockImplementation(async (cmd: string) => {
        if (cmd === "cmd_local_paste_clipboard_image") return null;
        return undefined;
      });

      const { getByTestId } = await renderNative(<NativeTerminalPane sessionId={sessionId} session={session} />);
      const textarea = getByTestId("native-terminal-focus-sink");
      textarea.focus();
      tauriCoreMocks.invoke.mockClear();

      const pasteEvent = new Event("paste", { bubbles: true, cancelable: true });
      Object.defineProperty(pasteEvent, "clipboardData", { value: { getData: () => "" } });
      act(() => {
        textarea.dispatchEvent(pasteEvent);
      });

      await waitFor(() => {
        expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_local_paste_clipboard_image", { sessionId, agentPaste: true });
      });
    });
  });

  it("leaves AppKit-consumed Cmd+V to an external editable instead of a terminal", () => {
    const session = createSession("term-session-native-menu-external-input");
    const { getByTestId } = render(
      <div>
        <input data-testid="external-native-paste-input" />
        <NativeTerminalPane
          sessionId="term-session-native-menu-external-input"
          session={session}
        />
      </div>,
    );
    const input = getByTestId("external-native-paste-input");
    input.focus();
    tauriCoreMocks.invoke.mockClear();

    act(() => {
      for (const listener of nativeTerminalEventMocks.pasteListeners) {
        listener();
      }
    });

    expect(tauriCoreMocks.invoke).not.toHaveBeenCalledWith(
      "cmd_native_terminal_clipboard_content",
    );
    expect(tauriCoreMocks.invoke).not.toHaveBeenCalledWith(
      "cmd_native_terminal_paste",
      expect.anything(),
    );
  });

  it("claims macOS Cmd+V on focused textarea and sends no terminal input when clipboard is empty", async () => {
    const session = createSession("term-session-native-empty-paste");
    tauriCoreMocks.invoke.mockImplementation(async (cmd: string) => {
      if (cmd === "cmd_native_terminal_clipboard_content") {
        return { kind: "empty" };
      }
      return undefined;
    });

    const { getByTestId } = await renderNative(<NativeTerminalPane sessionId="term-session-native-empty-paste" session={session} />);
    const textarea = getByTestId("native-terminal-focus-sink");
    textarea.focus();
    tauriCoreMocks.invoke.mockClear();

    const pasteShortcut = new KeyboardEvent("keydown", {
      key: "v",
      code: "KeyV",
      metaKey: true,
      bubbles: true,
      cancelable: true,
    });

    act(() => {
      textarea.dispatchEvent(pasteShortcut);
    });

    expect(pasteShortcut.defaultPrevented).toBe(true);

    await waitFor(() => {
      expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_native_terminal_clipboard_content");
    });

    expect(tauriCoreMocks.invoke).not.toHaveBeenCalledWith(
      "cmd_native_terminal_paste",
      expect.anything(),
    );
    expect(tauriCoreMocks.invoke).not.toHaveBeenCalledWith(
      "cmd_native_terminal_send_input",
      expect.anything(),
    );
  });

  it.each([
    { key: "ㅍ", description: "Korean character ㅍ" },
    { key: "Process", description: "IME Process key" },
  ])(
    "recognizes macOS Korean layout Cmd+V ($description) through neutral document capture fallback, claims focus, and routes native paste without DOM paste",
    async ({ key }) => {
      const session = createSession(`term-session-korean-fallback-${key}`);
      tauriCoreMocks.invoke.mockImplementation(async (cmd: string) => {
        if (cmd === "cmd_native_terminal_clipboard_content") {
          return { kind: "text", text: "fallback native text" };
        }
        return undefined;
      });

      const { getByTestId } = await renderNative(<NativeTerminalPane sessionId={`term-session-korean-fallback-${key}`} session={session} />);
      const textarea = getByTestId("native-terminal-focus-sink");

      tauriCoreMocks.invoke.mockClear();
      (document.activeElement as HTMLElement)?.blur?.();
      expect(document.activeElement).toBe(document.body);

      const pasteShortcut = new KeyboardEvent("keydown", {
        key,
        code: "KeyV",
        metaKey: true,
        bubbles: true,
        cancelable: true,
      });

      act(() => {
        document.dispatchEvent(pasteShortcut);
      });

      expect(pasteShortcut.defaultPrevented).toBe(true);
      expect(document.activeElement).toBe(textarea);

      await waitFor(() => {
        expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_native_terminal_clipboard_content");
        expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_native_terminal_paste", {
          sessionId: `term-session-korean-fallback-${key}`,
          text: "fallback native text",
        });
      });
    },
  );

  it("suppresses a subsequent DOM paste event exactly once after macOS Cmd+V keydown fallback", async () => {
    const session = createSession("term-session-suppress-duplicate-paste");
    tauriCoreMocks.invoke.mockImplementation(async (cmd: string) => {
      if (cmd === "cmd_native_terminal_clipboard_content") {
        return { kind: "text", text: "native text from keydown" };
      }
      return undefined;
    });

    const { getByTestId } = await renderNative(<NativeTerminalPane sessionId="term-session-suppress-duplicate-paste" session={session} />);
    const textarea = getByTestId("native-terminal-focus-sink");
    textarea.focus();
    tauriCoreMocks.invoke.mockClear();

    // 1. Keydown Cmd+V fires and triggers native clipboard inspection
    const pasteShortcut = new KeyboardEvent("keydown", {
      key: "v",
      code: "KeyV",
      metaKey: true,
      bubbles: true,
      cancelable: true,
    });

    act(() => {
      textarea.dispatchEvent(pasteShortcut);
    });

    expect(pasteShortcut.defaultPrevented).toBe(true);

    // 2. WebKit also emits a DOM paste event synchronously / immediately after
    const pasteEvent = new Event("paste", { bubbles: true, cancelable: true });
    Object.defineProperty(pasteEvent, "clipboardData", {
      value: { getData: () => "duplicate dom paste text" },
    });

    act(() => {
      textarea.dispatchEvent(pasteEvent);
    });

    // The subsequent DOM paste must be prevented and NOT routed as a second paste
    expect(pasteEvent.defaultPrevented).toBe(true);

    await waitFor(() => {
      expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_native_terminal_paste", {
        sessionId: "term-session-suppress-duplicate-paste",
        text: "native text from keydown",
      });
    });

    const pasteCalls = tauriCoreMocks.invoke.mock.calls.filter(
      ([cmd]) => cmd === "cmd_native_terminal_paste",
    );
    expect(pasteCalls).toHaveLength(1);
  });

  it("keeps duplicate-paste suppression through async clipboard inspection until KeyV keyup", async () => {
    const session = createSession("term-session-async-suppress-duplicate-paste");
    tauriCoreMocks.invoke.mockImplementation(async (cmd: string) => {
      if (cmd === "cmd_native_terminal_clipboard_content") {
        return { kind: "text", text: "native async text" };
      }
      return undefined;
    });

    const { getByTestId } = await renderNative(<NativeTerminalPane
        sessionId="term-session-async-suppress-duplicate-paste"
        session={session}
      />);
    const textarea = getByTestId("native-terminal-focus-sink");
    textarea.focus();
    tauriCoreMocks.invoke.mockClear();

    const pasteShortcut = new KeyboardEvent("keydown", {
      key: "ㅍ",
      code: "KeyV",
      metaKey: true,
      bubbles: true,
      cancelable: true,
    });

    act(() => {
      textarea.dispatchEvent(pasteShortcut);
    });

    await waitFor(() => {
      expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_native_terminal_paste", {
        sessionId: "term-session-async-suppress-duplicate-paste",
        text: "native async text",
      });
    });

    const pasteEvent = new Event("paste", { bubbles: true, cancelable: true });
    Object.defineProperty(pasteEvent, "clipboardData", {
      value: { getData: () => "late duplicate DOM paste" },
    });

    act(() => {
      textarea.dispatchEvent(pasteEvent);
    });

    expect(pasteEvent.defaultPrevented).toBe(true);
    const pasteCallsBeforeKeyup = tauriCoreMocks.invoke.mock.calls.filter(
      ([cmd]) => cmd === "cmd_native_terminal_paste",
    );
    expect(pasteCallsBeforeKeyup).toHaveLength(1);

    act(() => {
      textarea.dispatchEvent(
        new KeyboardEvent("keyup", {
          key: "ㅍ",
          code: "KeyV",
          bubbles: true,
          cancelable: true,
        }),
      );
    });

    const laterPasteEvent = new Event("paste", { bubbles: true, cancelable: true });
    Object.defineProperty(laterPasteEvent, "clipboardData", {
      value: { getData: () => "independent later paste" },
    });

    act(() => {
      textarea.dispatchEvent(laterPasteEvent);
    });

    await waitFor(() => {
      expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_native_terminal_paste", {
        sessionId: "term-session-async-suppress-duplicate-paste",
        text: "independent later paste",
      });
    });
  });

  it("clears native paste suppression when the window loses focus before KeyV keyup", async () => {
    const session = createSession("term-session-blur-clears-paste-suppression");
    tauriCoreMocks.invoke.mockImplementation(async (cmd: string) => {
      if (cmd === "cmd_native_terminal_clipboard_content") {
        return { kind: "empty" };
      }
      return undefined;
    });

    const { getByTestId } = await renderNative(<NativeTerminalPane
        sessionId="term-session-blur-clears-paste-suppression"
        session={session}
      />);
    const textarea = getByTestId("native-terminal-focus-sink");
    textarea.focus();
    tauriCoreMocks.invoke.mockClear();

    act(() => {
      textarea.dispatchEvent(
        new KeyboardEvent("keydown", {
          key: "ㅍ",
          code: "KeyV",
          metaKey: true,
          bubbles: true,
          cancelable: true,
        }),
      );
    });

    await waitFor(() => {
      expect(tauriCoreMocks.invoke).toHaveBeenCalledWith(
        "cmd_native_terminal_clipboard_content",
      );
    });

    act(() => {
      window.dispatchEvent(new Event("blur"));
    });

    const independentPaste = new Event("paste", { bubbles: true, cancelable: true });
    Object.defineProperty(independentPaste, "clipboardData", {
      value: { getData: () => "paste after window blur" },
    });

    act(() => {
      textarea.dispatchEvent(independentPaste);
    });

    await waitFor(() => {
      expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_native_terminal_paste", {
        sessionId: "term-session-blur-clears-paste-suppression",
        text: "paste after window blur",
      });
    });
  });

  it("routes neutral BODY Cmd+V native clipboard fallback only to the last-focused split terminal", async () => {
    const leftSession = createSession("term-session-split-left");
    const rightSession = createSession("term-session-split-right");
    tauriCoreMocks.invoke.mockImplementation(async (cmd: string) => {
      if (cmd === "cmd_native_terminal_clipboard_content") {
        return { kind: "text", text: "split targeted native text" };
      }
      return undefined;
    });

    const { getAllByTestId } = await renderNative(<div>
        <NativeTerminalPane sessionId="term-session-split-left" session={leftSession} />
        <NativeTerminalPane sessionId="term-session-split-right" session={rightSession} />
      </div>);

    const [leftSink, rightSink] = getAllByTestId("native-terminal-focus-sink");

    // Focus left, then focus right so right becomes last focused
    act(() => {
      leftSink.focus();
    });
    act(() => {
      rightSink.focus();
    });

    // Blur to neutral BODY
    act(() => {
      (document.activeElement as HTMLElement)?.blur?.();
    });
    expect(document.activeElement).toBe(document.body);
    tauriCoreMocks.invoke.mockClear();

    const pasteShortcut = new KeyboardEvent("keydown", {
      key: "ㅍ",
      code: "KeyV",
      metaKey: true,
      bubbles: true,
      cancelable: true,
    });

    act(() => {
      document.dispatchEvent(pasteShortcut);
    });

    expect(pasteShortcut.defaultPrevented).toBe(true);

    await waitFor(() => {
      expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_native_terminal_paste", {
        sessionId: "term-session-split-right",
        text: "split targeted native text",
      });
    });

    const leftPastes = tauriCoreMocks.invoke.mock.calls.filter(
      ([cmd, args]) =>
        cmd === "cmd_native_terminal_paste" &&
        (args as { sessionId?: string })?.sessionId === "term-session-split-left",
    );
    expect(leftPastes).toHaveLength(0);
  });

  it("does not claim macOS Cmd+V when an external editable input is focused", () => {
    const session = createSession("term-session-external-input");
    const { getByTestId } = render(
      <div>
        <input data-testid="external-search-input" />
        <NativeTerminalPane sessionId="term-session-external-input" session={session} />
      </div>,
    );

    const input = getByTestId("external-search-input");
    input.focus();
    expect(document.activeElement).toBe(input);
    tauriCoreMocks.invoke.mockClear();

    const pasteShortcut = new KeyboardEvent("keydown", {
      key: "v",
      code: "KeyV",
      metaKey: true,
      bubbles: true,
      cancelable: true,
    });

    act(() => {
      document.dispatchEvent(pasteShortcut);
    });

    expect(pasteShortcut.defaultPrevented).toBe(false);
    expect(tauriCoreMocks.invoke).not.toHaveBeenCalledWith(
      "cmd_native_terminal_clipboard_content",
    );
    expect(tauriCoreMocks.invoke).not.toHaveBeenCalledWith(
      "cmd_native_terminal_paste",
      expect.anything(),
    );
  });

  it("claims native fallback on non-macOS platforms for Ctrl+V", async () => {
    useNonMacShortcutPlatform();
    const originalPlatform = navigator.platform;
    const originalUserAgent = navigator.userAgent;
    try {
      Object.defineProperty(navigator, "platform", {
        value: "Linux x86_64",
        configurable: true,
      });
      Object.defineProperty(navigator, "userAgent", {
        value: "Mozilla/5.0 (X11; Linux x86_64)",
        configurable: true,
      });

      const session = createSession("term-session-linux-ctrl-v");
      tauriCoreMocks.invoke.mockImplementation(async (cmd: string) => {
        if (cmd === "cmd_native_terminal_clipboard_content") {
          return { kind: "text", text: "linux text from pasteboard" };
        }
        return undefined;
      });

      const { getByTestId } = await renderNative(<NativeTerminalPane sessionId="term-session-linux-ctrl-v" session={session} />);
      const textarea = getByTestId("native-terminal-focus-sink");
      textarea.focus();
      tauriCoreMocks.invoke.mockClear();

      const ctrlVShortcut = new KeyboardEvent("keydown", {
        key: "v",
        code: "KeyV",
        ctrlKey: true,
        bubbles: true,
        cancelable: true,
      });

      act(() => {
        textarea.dispatchEvent(ctrlVShortcut);
      });

      expect(ctrlVShortcut.defaultPrevented).toBe(true);

      await waitFor(() => {
        expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_native_terminal_clipboard_content");
        expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_native_terminal_paste", {
          sessionId: "term-session-linux-ctrl-v",
          text: "linux text from pasteboard",
        });
      });
    } finally {
      Object.defineProperty(navigator, "platform", {
        value: originalPlatform,
        configurable: true,
      });
      Object.defineProperty(navigator, "userAgent", {
        value: originalUserAgent,
        configurable: true,
      });
    }
  });

  it("forwards macOS Ctrl+V to the PTY instead of claiming it as paste", async () => {
    const spy = vi.spyOn(shortcutsModule, "isMacShortcutPlatform").mockReturnValue(true);
    onTestFinished(() => spy.mockRestore());
    const session = createSession("term-session-mac-ctrl-v");
    const { getByTestId } = await renderNative(<NativeTerminalPane sessionId="term-session-mac-ctrl-v" session={session} />);
    const textarea = getByTestId("native-terminal-focus-sink");
    textarea.focus();
    tauriCoreMocks.invoke.mockClear();

    act(() => {
      textarea.dispatchEvent(new KeyboardEvent("keydown", { key: "v", code: "KeyV", ctrlKey: true, bubbles: true, cancelable: true }));
    });

    await waitFor(() => {
      expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_native_terminal_send_input", expect.objectContaining({
        sessionId: "term-session-mac-ctrl-v",
        input: expect.objectContaining({ keyEvent: expect.objectContaining({ modifiers: expect.objectContaining({ ctrl: true }) }) }),
      }));
    });
    expect(tauriCoreMocks.invoke).not.toHaveBeenCalledWith("cmd_native_terminal_clipboard_content");
  });

  it("ignores standalone Meta key before Korean Cmd+V (ㅍ) across capture fallback and textarea", async () => {
    const session = createSession("term-session-korean-meta-sequence");
    tauriCoreMocks.invoke.mockImplementation(async (cmd: string) => {
      if (cmd === "cmd_native_terminal_clipboard_content") {
        return { kind: "text", text: "korean meta sequence text" };
      }
      return undefined;
    });

    const { getByTestId } = await renderNative(<NativeTerminalPane sessionId="term-session-korean-meta-sequence" session={session} />);
    const textarea = getByTestId("native-terminal-focus-sink");

    (document.activeElement as HTMLElement)?.blur?.();
    expect(document.activeElement).toBe(document.body);
    tauriCoreMocks.invoke.mockClear();

    // 1. Standalone Meta keydown on neutral BODY
    const metaEvent = new KeyboardEvent("keydown", {
      key: "Meta",
      code: "MetaLeft",
      metaKey: true,
      bubbles: true,
      cancelable: true,
    });
    act(() => {
      document.dispatchEvent(metaEvent);
    });

    expect(metaEvent.defaultPrevented).toBe(false);
    expect(tauriCoreMocks.invoke).not.toHaveBeenCalled();

    // 2. Korean Cmd+V keydown on document
    const pasteShortcut = new KeyboardEvent("keydown", {
      key: "ㅍ",
      code: "KeyV",
      metaKey: true,
      bubbles: true,
      cancelable: true,
    });
    act(() => {
      document.dispatchEvent(pasteShortcut);
    });

    expect(pasteShortcut.defaultPrevented).toBe(true);
    expect(tauriCoreMocks.invoke).not.toHaveBeenCalledWith("cmd_native_terminal_send_input", expect.anything());
    expect(document.activeElement).toBe(textarea);

    await waitFor(() => {
      expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_native_terminal_paste", {
        sessionId: "term-session-korean-meta-sequence",
        text: "korean meta sequence text",
      });
    });
  });

  it("forwards a DOM image paste through the agent's Ctrl+V shortcut", () => {
    const session = createSession("term-session-image-dom");
    const { getByTestId } = render(<NativeTerminalPane sessionId="term-session-image-dom" session={session} />);
    const textarea = getByTestId("native-terminal-focus-sink");
    tauriCoreMocks.invoke.mockClear();

    const pasteEvent = new Event("paste", { bubbles: true, cancelable: true });
    Object.defineProperty(pasteEvent, "clipboardData", {
      value: { getData: () => "" },
    });

    act(() => {
      textarea.dispatchEvent(pasteEvent);
    });

    expect(pasteEvent.defaultPrevented).toBe(true);
    expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_local_paste_clipboard_image", { sessionId: "term-session-image-dom" });
  });

  it("forwards a fixture PNG paste at the DOM paste seam through the agent's Ctrl+V shortcut", () => {
    const session = createSession("term-session-fixture-png");
    const { getByTestId } = render(<NativeTerminalPane sessionId="term-session-fixture-png" session={session} />);
    const textarea = getByTestId("native-terminal-focus-sink");
    tauriCoreMocks.invoke.mockClear();

    const pngBytes = new Uint8Array([
      0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a,
      0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52,
      0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01,
      0x08, 0x06, 0x00, 0x00, 0x00, 0x1f, 0x15, 0xc4,
      0x89, 0x00, 0x00, 0x00, 0x0a, 0x49, 0x44, 0x41,
      0x54, 0x78, 0x9c, 0x63, 0x00, 0x01, 0x00, 0x00,
      0x05, 0x00, 0x01, 0x0d, 0x0a, 0x2d, 0xb4, 0x00,
      0x00, 0x00, 0x00, 0x49, 0x45, 0x4e, 0x44, 0xae,
      0x42, 0x60, 0x82,
    ]);
    const file = new File([pngBytes], "c2-image-fixture.png", { type: "image/png" });

    const pasteEvent = new Event("paste", { bubbles: true, cancelable: true });
    Object.defineProperty(pasteEvent, "clipboardData", {
      value: {
        types: ["Files", "image/png"],
        files: [file],
        items: [{ kind: "file", type: "image/png", getAsFile: () => file }],
        getData: (type: string) => (type === "text" || type === "text/plain" ? "" : ""),
      },
    });

    act(() => {
      textarea.dispatchEvent(pasteEvent);
    });

    expect(pasteEvent.defaultPrevented).toBe(true);
    expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_local_paste_clipboard_image", { sessionId: "term-session-fixture-png" });
  });

  it("routes an image-only paste targeting the terminal pane when the focus sink is not active exclusively through Ctrl+V exactly once", () => {
    const session = createSession("term-session-image-pane-target");
    const { getByTestId } = render(<NativeTerminalPane sessionId="term-session-image-pane-target" session={session} />);
    const pane = getByTestId("native-terminal-pane");
    const textarea = getByTestId("native-terminal-focus-sink");
    // Ensure the textarea sink is not focused
    textarea.blur();
    expect(document.activeElement).not.toBe(textarea);
    tauriCoreMocks.invoke.mockClear();

    const imageFile = new File([new Uint8Array([137, 80, 78, 71])], "screenshot.png", { type: "image/png" });
    const pasteEvent = new Event("paste", { bubbles: true, cancelable: true });
    Object.defineProperty(pasteEvent, "clipboardData", {
      value: {
        types: ["image/png"],
        files: [imageFile],
        items: [{ kind: "file", type: "image/png", getAsFile: () => imageFile }],
        getData: (format: string) => (format === "text" || format === "text/plain" ? "" : ""),
      },
    });

    act(() => {
      pane.dispatchEvent(pasteEvent);
    });

    expect(pasteEvent.defaultPrevented).toBe(true);
    const localPasteCalls = tauriCoreMocks.invoke.mock.calls.filter(
      ([cmd]) => cmd === "cmd_local_paste_clipboard_image",
    );
    expect(localPasteCalls).toHaveLength(1);
    expect(tauriCoreMocks.invoke).not.toHaveBeenCalledWith(
      "cmd_native_terminal_paste",
      expect.anything(),
    );
  });

  it("DOM paste with an image on an ssh pane invokes cmd_ssh_paste_clipboard_image and sends no 0x16", async () => {
    const workspaceId = `ssh:${"a".repeat(64)}`;
    const sessionId = "term-session-ssh-dom-paste";
    const session = { ...createSession(sessionId), workspaceId };
    tauriCoreMocks.invoke.mockImplementation(async (cmd: string) => {
      if (cmd === "cmd_ssh_paste_clipboard_image") {
        return { remotePath: "/tmp/ssh-paste.png", byteLength: 1234 };
      }
      return undefined;
    });

    const { getByTestId } = await renderNative(<NativeTerminalPane sessionId={sessionId} session={session} />);
    const textarea = getByTestId("native-terminal-focus-sink");
    textarea.focus();
    tauriCoreMocks.invoke.mockClear();

    const pasteEvent = new Event("paste", { bubbles: true, cancelable: true });
    Object.defineProperty(pasteEvent, "clipboardData", {
      value: { getData: () => "" },
    });

    act(() => {
      textarea.dispatchEvent(pasteEvent);
    });

    expect(pasteEvent.defaultPrevented).toBe(true);

    await waitFor(() => {
      expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_ssh_paste_clipboard_image", {
        workspaceId,
      });
    });

    const sendInputCalls = tauriCoreMocks.invoke.mock.calls.filter(
      ([cmd, args]) =>
        cmd === "cmd_native_terminal_send_input" && args?.input?.text === "\u0016",
    );
    expect(sendInputCalls).toHaveLength(0);
  });

  it("DOM paste with an image on a daemon pane invokes cmd_daemon_paste_clipboard_image and sends no 0x16", async () => {
    const workspaceId = `daemon:${"b".repeat(64)}`;
    const sessionId = "term-session-daemon-dom-paste";
    const session = { ...createSession(sessionId), workspaceId };
    tauriCoreMocks.invoke.mockImplementation(async (cmd: string) => {
      if (cmd === "cmd_daemon_paste_clipboard_image") {
        return { remotePath: "/tmp/daemon-paste.png", byteLength: 5678 };
      }
      return undefined;
    });

    const { getByTestId } = await renderNative(<NativeTerminalPane sessionId={sessionId} session={session} />);
    const textarea = getByTestId("native-terminal-focus-sink");
    textarea.focus();
    tauriCoreMocks.invoke.mockClear();

    const pasteEvent = new Event("paste", { bubbles: true, cancelable: true });
    Object.defineProperty(pasteEvent, "clipboardData", {
      value: { getData: () => "" },
    });

    act(() => {
      textarea.dispatchEvent(pasteEvent);
    });

    expect(pasteEvent.defaultPrevented).toBe(true);

    await waitFor(() => {
      expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_daemon_paste_clipboard_image", {
        workspaceId,
      });
    });

    const sendInputCalls = tauriCoreMocks.invoke.mock.calls.filter(
      ([cmd, args]) =>
        cmd === "cmd_native_terminal_send_input" && args?.input?.text === "\u0016",
    );
    expect(sendInputCalls).toHaveLength(0);
  });

  it("DOM paste with an image on a local pane invokes cmd_local_paste_clipboard_image and sends no 0x16", async () => {
    const sessionId = "term-session-local-dom-paste";
    const session = createSession(sessionId);
    tauriCoreMocks.invoke.mockImplementation(async (cmd: string) => {
      if (cmd === "cmd_local_paste_clipboard_image") {
        return { localPath: "/tmp/ferryx-paste/dom-local.png", byteLength: 4321 };
      }
      return undefined;
    });

    const { getByTestId } = await renderNative(<NativeTerminalPane sessionId={sessionId} session={session} />);
    const textarea = getByTestId("native-terminal-focus-sink");
    textarea.focus();
    tauriCoreMocks.invoke.mockClear();

    const pasteEvent = new Event("paste", { bubbles: true, cancelable: true });
    Object.defineProperty(pasteEvent, "clipboardData", {
      value: { getData: () => "" },
    });

    act(() => {
      textarea.dispatchEvent(pasteEvent);
    });

    expect(pasteEvent.defaultPrevented).toBe(true);

    await waitFor(() => {
      expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_local_paste_clipboard_image", { sessionId: sessionId });
      expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_native_terminal_paste", {
        sessionId,
        text: "/tmp/ferryx-paste/dom-local.png ",
      });
    });

    const sendInputCalls = tauriCoreMocks.invoke.mock.calls.filter(
      ([cmd, args]) =>
        cmd === "cmd_native_terminal_send_input" && args?.input?.text === "\u0016",
    );
    expect(sendInputCalls).toHaveLength(0);
  });

  it("hands a local agent pane's image paste to the agent's own paste chord instead of a temp-file path", async () => {
    // Same gate as the case above: isWindowsHost() short-circuits the agent-paste branch from the
    // runtime field, so the fixture pins it rather than only the shortcut-platform mock.
    await withMacHost(async () => {
      const sessionId = "term-session-local-agent-image-paste";
      const session = createSession(sessionId);
      const activity: TerminalActivity = { isAgent: true, state: "waiting", title: "OmO" };
      tauriCoreMocks.invoke.mockImplementation(async (cmd: string) => {
        if (cmd === "cmd_local_paste_clipboard_image") return null;
        return undefined;
      });

      const { getByTestId } = await renderNative(<NativeTerminalPane sessionId={sessionId} session={session} activity={activity} />);
      const textarea = getByTestId("native-terminal-focus-sink");
      textarea.focus();
      tauriCoreMocks.invoke.mockClear();

      const pasteEvent = new Event("paste", { bubbles: true, cancelable: true });
      Object.defineProperty(pasteEvent, "clipboardData", {
        value: { getData: () => "" },
      });
      act(() => {
        textarea.dispatchEvent(pasteEvent);
      });

      await waitFor(() => {
        expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_local_paste_clipboard_image", { sessionId, agentPaste: true });
        const chordCalls = tauriCoreMocks.invoke.mock.calls.filter(
          ([cmd, args]) => cmd === "cmd_native_terminal_send_input" && args?.input?.text === "\u0016",
        );
        expect(chordCalls).toHaveLength(1);
      });
      expect(tauriCoreMocks.invoke).not.toHaveBeenCalledWith("cmd_native_terminal_paste", expect.anything());
    });
  });

  it("writes a Windows local agent's image paste as a temp-file path instead of the agent's own paste chord", async () => {
    // Windows agents bind image paste to a different chord than 0x16, so the pane must keep the path.
    await withWindowsHost(async () => {
      useNonMacShortcutPlatform();
      const sessionId = "term-session-windows-agent-image-paste";
      const session = { ...createSession(sessionId), agentType: "claude" };
      const localPath = "C:\\Users\\dev\\AppData\\Local\\Temp\\ferryx-paste\\win-agent.png";
      let settlePathPaste!: () => void;
      const pathPasteSent = new Promise<void>((resolve) => {
        settlePathPaste = resolve;
      });
      tauriCoreMocks.invoke.mockImplementation(async (cmd: string, args?: { agentPaste?: boolean }) => {
        if (cmd === "cmd_local_paste_clipboard_image") {
          return args?.agentPaste === true ? null : { localPath, byteLength: 2048 };
        }
        if (cmd === "cmd_native_terminal_paste") settlePathPaste();
        return undefined;
      });

      const { getByTestId } = await renderNative(<NativeTerminalPane sessionId={sessionId} session={session} />);
      const textarea = getByTestId("native-terminal-focus-sink");
      textarea.focus();
      tauriCoreMocks.invoke.mockClear();

      const pasteEvent = new Event("paste", { bubbles: true, cancelable: true });
      Object.defineProperty(pasteEvent, "clipboardData", {
        value: { getData: () => "" },
      });
      act(() => {
        textarea.dispatchEvent(pasteEvent);
      });

      await act(async () => {
        await pathPasteSent;
      });
      expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_native_terminal_paste", {
        sessionId,
        text: "'" + localPath + "' ",
      });
      const localCalls = tauriCoreMocks.invoke.mock.calls.filter(
        ([cmd]) => cmd === "cmd_local_paste_clipboard_image",
      );
      expect(localCalls).toEqual([["cmd_local_paste_clipboard_image", { sessionId }]]);
      const chordCalls = tauriCoreMocks.invoke.mock.calls.filter(
        ([cmd, args]) => cmd === "cmd_native_terminal_send_input" && args?.input?.text === "\u0016",
      );
      expect(chordCalls).toHaveLength(0);
    });
  });

  it("degrades to the agent's paste chord with no error toast when the remote host cannot read a clipboard image", async () => {
    const workspaceId = `ssh:${"c".repeat(64)}`;
    const sessionId = "term-session-ssh-dom-paste-null";
    const session = { ...createSession(sessionId), workspaceId };
    tauriCoreMocks.invoke.mockImplementation(async (cmd: string) => {
      if (cmd === "cmd_ssh_paste_clipboard_image") {
        return null;
      }
      return undefined;
    });

    const { getByTestId } = await renderNative(<NativeTerminalPane sessionId={sessionId} session={session} />);
    const textarea = getByTestId("native-terminal-focus-sink");
    textarea.focus();
    tauriCoreMocks.invoke.mockClear();
    toastMocks.error.mockClear();

    const pasteEvent = new Event("paste", { bubbles: true, cancelable: true });
    Object.defineProperty(pasteEvent, "clipboardData", {
      value: { getData: () => "" },
    });

    act(() => {
      textarea.dispatchEvent(pasteEvent);
    });

    expect(pasteEvent.defaultPrevented).toBe(true);

    await waitFor(() => {
      const chordCalls = tauriCoreMocks.invoke.mock.calls.filter(
        ([cmd, args]) =>
          cmd === "cmd_native_terminal_send_input" && args?.input?.text === "\u0016",
      );
      expect(chordCalls).toHaveLength(1);
    });

    expect(toastMocks.error).not.toHaveBeenCalled();
    expect(tauriCoreMocks.invoke).not.toHaveBeenCalledWith("cmd_native_terminal_paste", expect.anything());
  });

  it("degrades to the agent's paste chord with no error toast when this platform cannot read a clipboard image", async () => {
    const sessionId = "term-session-local-dom-paste-null";
    const session = createSession(sessionId);
    tauriCoreMocks.invoke.mockImplementation(async (cmd: string) => {
      if (cmd === "cmd_local_paste_clipboard_image") {
        return null;
      }
      return undefined;
    });

    const { getByTestId } = await renderNative(<NativeTerminalPane sessionId={sessionId} session={session} />);
    const textarea = getByTestId("native-terminal-focus-sink");
    textarea.focus();
    tauriCoreMocks.invoke.mockClear();
    toastMocks.error.mockClear();

    const pasteEvent = new Event("paste", { bubbles: true, cancelable: true });
    Object.defineProperty(pasteEvent, "clipboardData", {
      value: { getData: () => "" },
    });

    act(() => {
      textarea.dispatchEvent(pasteEvent);
    });

    expect(pasteEvent.defaultPrevented).toBe(true);

    await waitFor(() => {
      expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_local_paste_clipboard_image", { sessionId: sessionId });
      const chordCalls = tauriCoreMocks.invoke.mock.calls.filter(
        ([cmd, args]) =>
          cmd === "cmd_native_terminal_send_input" && args?.input?.text === "\u0016",
      );
      expect(chordCalls).toHaveLength(1);
    });

    expect(toastMocks.error).not.toHaveBeenCalled();
  });

  function dispatchImageDomPaste(target: HTMLElement) {
    const pasteEvent = new Event("paste", { bubbles: true, cancelable: true });
    Object.defineProperty(pasteEvent, "clipboardData", {
      value: { getData: () => "" },
    });
    act(() => {
      target.dispatchEvent(pasteEvent);
    });
  }

  it.each([
    {
      description: "a POSIX path on a manually typed SSH host",
      localPath: "/home/dev/.cache/ferryx-paste/a1.png",
      expectedPaste: "/home/dev/.cache/ferryx-paste/a1.png ",
    },
    {
      description: "a Windows path on a manually typed SSH host",
      localPath: "C:\\Users\\dev\\AppData\\Local\\Temp\\ferryx-paste\\a1.png",
      expectedPaste: "'C:\\Users\\dev\\AppData\\Local\\Temp\\ferryx-paste\\a1.png' ",
    },
  ])(
    "sends the pane's backend session ID (not the frontend ID) and pastes $description",
    async ({ localPath, expectedPaste }) => {
      const session = createSession("pane-frontend-id", "daemon-backend-id");
      tauriCoreMocks.invoke.mockImplementation(async (cmd: string) => {
        if (cmd === "cmd_local_paste_clipboard_image") return { localPath, byteLength: 10 };
        return undefined;
      });

      const { getByTestId } = await renderNative(<NativeTerminalPane sessionId="pane-frontend-id" session={session} />);
      const textarea = getByTestId("native-terminal-focus-sink");
      textarea.focus();
      tauriCoreMocks.invoke.mockClear();

      dispatchImageDomPaste(textarea);

      await waitFor(() => {
        expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_native_terminal_paste", {
          sessionId: "daemon-backend-id",
          text: expectedPaste,
        });
      });
      const localCalls = tauriCoreMocks.invoke.mock.calls.filter(
        ([cmd]) => cmd === "cmd_local_paste_clipboard_image",
      );
      expect(localCalls).toEqual([["cmd_local_paste_clipboard_image", { sessionId: "daemon-backend-id" }]]);
      expect(tauriCoreMocks.invoke).not.toHaveBeenCalledWith("cmd_ssh_paste_clipboard_image", expect.anything());
    },
  );

  it("does not paste any path when the session-aware upload fails", async () => {
    const session = createSession("pane-upload-fail", "daemon-upload-fail");
    tauriCoreMocks.invoke.mockImplementation(async (cmd: string) => {
      if (cmd === "cmd_local_paste_clipboard_image") {
        throw { code: "INTERNAL_ERROR", message: "remote upload failed", details: {} };
      }
      return undefined;
    });

    const { getByTestId } = await renderNative(<NativeTerminalPane sessionId="pane-upload-fail" session={session} />);
    const textarea = getByTestId("native-terminal-focus-sink");
    textarea.focus();
    tauriCoreMocks.invoke.mockClear();
    toastMocks.error.mockClear();

    dispatchImageDomPaste(textarea);

    await waitFor(() => {
      expect(toastMocks.error).toHaveBeenCalledTimes(1);
    });
    expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_local_paste_clipboard_image", {
      sessionId: "daemon-upload-fail",
    });
    expect(tauriCoreMocks.invoke).not.toHaveBeenCalledWith("cmd_native_terminal_paste", expect.anything());
    const chordCalls = tauriCoreMocks.invoke.mock.calls.filter(
      ([cmd, args]) => cmd === "cmd_native_terminal_send_input" && args?.input?.text === "\u0016",
    );
    expect(chordCalls).toHaveLength(0);
  });

  it.each([
    { transition: "none", expectPaste: true },
    { transition: "rebind", expectPaste: false },
    { transition: "unmount", expectPaste: false },
  ] as const)(
    "a clipboard upload resolving after transition=$transition pastes only into the pane that requested it",
    async ({ transition, expectPaste }) => {
      const session = createSession("pane-late-upload", "daemon-late-a");
      let resolveUpload: (value: { localPath: string; byteLength: number }) => void = () => {};
      const upload = new Promise<{ localPath: string; byteLength: number }>((resolve) => {
        resolveUpload = resolve;
      });
      tauriCoreMocks.invoke.mockImplementation(async (cmd: string) => {
        if (cmd === "cmd_local_paste_clipboard_image") return upload;
        return undefined;
      });

      const { getByTestId, rerender, unmount } = await renderNative(<NativeTerminalPane sessionId="pane-late-upload" session={session} />);
      const textarea = getByTestId("native-terminal-focus-sink");
      textarea.focus();
      tauriCoreMocks.invoke.mockClear();

      dispatchImageDomPaste(textarea);
      await waitFor(() => {
        expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_local_paste_clipboard_image", {
          sessionId: "daemon-late-a",
        });
      });

      if (transition === "rebind") {
        rerender(
          <NativeTerminalPane
            sessionId="pane-late-upload"
            session={{ ...session, backendSessionId: "daemon-late-b" }}
          />,
        );
      } else if (transition === "unmount") {
        unmount();
      }

      await act(async () => {
        resolveUpload({ localPath: "/home/dev/.cache/ferryx-paste/late.png", byteLength: 10 });
        await upload;
        // Drain the microtask chain (invoke -> adapter -> then handler -> input queue pump). No
        // timers are involved; the transition=none case proves this drain reaches the paste IPC.
        for (let i = 0; i < 50; i += 1) await Promise.resolve();
      });

      const pastes = tauriCoreMocks.invoke.mock.calls.filter(([cmd]) => cmd === "cmd_native_terminal_paste");
      expect(pastes).toEqual(
        expectPaste
          ? [["cmd_native_terminal_paste", { sessionId: "daemon-late-a", text: "/home/dev/.cache/ferryx-paste/late.png " }]]
          : [],
      );
    },
  );

  it("routes a text paste targeting the terminal pane when the focus sink is not active to cmd_native_terminal_paste", () => {
    const session = createSession("term-session-text-pane-target");
    const { getByTestId } = render(<NativeTerminalPane sessionId="term-session-text-pane-target" session={session} />);
    const pane = getByTestId("native-terminal-pane");
    const textarea = getByTestId("native-terminal-focus-sink");
    textarea.blur();
    expect(document.activeElement).not.toBe(textarea);
    tauriCoreMocks.invoke.mockClear();

    const pasteEvent = new Event("paste", { bubbles: true, cancelable: true });
    Object.defineProperty(pasteEvent, "clipboardData", {
      value: {
        types: ["text/plain"],
        getData: () => "echo 'hello world'",
      },
    });

    act(() => {
      pane.dispatchEvent(pasteEvent);
    });

    expect(pasteEvent.defaultPrevented).toBe(true);
    const pasteCalls = tauriCoreMocks.invoke.mock.calls.filter(
      ([cmd]) => cmd === "cmd_native_terminal_paste",
    );
    expect(pasteCalls).toHaveLength(1);
    expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_native_terminal_paste", {
      sessionId: "term-session-text-pane-target",
      text: "echo 'hello world'",
    });
  });

  it("routes a body-target image paste only to the last-focused split terminal", () => {
    const leftSession = createSession("split-image-left", "daemon-image-left");
    const rightSession = createSession("split-image-right", "daemon-image-right");
    const { getAllByTestId } = render(
      <>
        <NativeTerminalPane sessionId="split-image-left" session={leftSession} />
        <NativeTerminalPane sessionId="split-image-right" session={rightSession} />
      </>,
    );
    const [, rightSink] = getAllByTestId("native-terminal-focus-sink");

    act(() => {
      rightSink.focus();
      rightSink.blur();
    });
    expect(document.activeElement).toBe(document.body);
    tauriCoreMocks.invoke.mockClear();

    const pasteEvent = new Event("paste", { bubbles: true, cancelable: true });
    Object.defineProperty(pasteEvent, "clipboardData", {
      value: { types: ["Files", "image/png"], getData: () => "" },
    });

    act(() => {
      document.body.dispatchEvent(pasteEvent);
    });

    const sends = tauriCoreMocks.invoke.mock.calls.filter(
      ([command]) => command === "cmd_local_paste_clipboard_image",
    );
    expect(sends).toHaveLength(1);
  });

  it("routes neutral BODY keyboard input only to the last-focused split terminal", async () => {
    const leftSession = createSession("split-key-left", "daemon-key-left");
    const rightSession = createSession("split-key-right", "daemon-key-right");
    const { getAllByTestId } = await renderNative(<>
        <NativeTerminalPane sessionId="split-key-left" session={leftSession} />
        <NativeTerminalPane sessionId="split-key-right" session={rightSession} />
      </>);
    const [, rightSink] = getAllByTestId("native-terminal-focus-sink");

    act(() => {
      rightSink.focus();
      rightSink.blur();
    });
    expect(document.activeElement).toBe(document.body);
    tauriCoreMocks.invoke.mockClear();

    act(() => {
      document.body.dispatchEvent(
        new KeyboardEvent("keydown", {
          key: "x",
          code: "KeyX",
          bubbles: true,
          cancelable: true,
        }),
      );
    });

    await waitFor(() => {
      const sends = tauriCoreMocks.invoke.mock.calls.filter(
        ([command]) => command === "cmd_native_terminal_send_input",
      );
      expect(sends).toHaveLength(1);
      expect(sends[0]?.[1]).toMatchObject({
        sessionId: "daemon-key-right",
        input: { text: "x" },
      });
    });
  });

  it("gives a pane-target paste precedence over a previously focused sibling", () => {
    const leftSession = createSession("split-target-left", "daemon-target-left");
    const rightSession = createSession("split-target-right", "daemon-target-right");
    const { getAllByTestId } = render(
      <>
        <NativeTerminalPane sessionId="split-target-left" session={leftSession} />
        <NativeTerminalPane sessionId="split-target-right" session={rightSession} />
      </>,
    );
    const [leftSink] = getAllByTestId("native-terminal-focus-sink");
    const [, rightPane] = getAllByTestId("native-terminal-pane");

    act(() => {
      leftSink.focus();
      leftSink.blur();
    });
    tauriCoreMocks.invoke.mockClear();

    const pasteEvent = new Event("paste", { bubbles: true, cancelable: true });
    Object.defineProperty(pasteEvent, "clipboardData", {
      value: { types: ["text/plain"], getData: () => "targeted paste" },
    });

    act(() => {
      rightPane.dispatchEvent(pasteEvent);
    });

    const pastes = tauriCoreMocks.invoke.mock.calls.filter(
      ([command]) => command === "cmd_native_terminal_paste",
    );
    expect(pastes).toHaveLength(1);
    expect(pastes[0]?.[1]).toEqual({
      sessionId: "daemon-target-right",
      text: "targeted paste",
    });
  });

  it("lets the sole remaining pane claim BODY paste after the previous owner unmounts", () => {
    const leftSession = createSession("split-unmount-left", "daemon-unmount-left");
    const rightSession = createSession("split-unmount-right", "daemon-unmount-right");
    const { getAllByTestId, rerender } = render(
      <>
        <NativeTerminalPane sessionId="split-unmount-left" session={leftSession} />
        <NativeTerminalPane sessionId="split-unmount-right" session={rightSession} />
      </>,
    );
    const [, rightSink] = getAllByTestId("native-terminal-focus-sink");

    act(() => {
      rightSink.focus();
      rightSink.blur();
    });
    rerender(<NativeTerminalPane sessionId="split-unmount-left" session={leftSession} />);
    tauriCoreMocks.invoke.mockClear();

    const pasteEvent = new Event("paste", { bubbles: true, cancelable: true });
    Object.defineProperty(pasteEvent, "clipboardData", {
      value: { types: ["Files", "image/png"], getData: () => "" },
    });

    act(() => {
      document.body.dispatchEvent(pasteEvent);
    });

    const sends = tauriCoreMocks.invoke.mock.calls.filter(
      ([command]) => command === "cmd_local_paste_clipboard_image",
    );
    expect(sends).toHaveLength(1);
  });

  it("uses half-open native drop bounds so a split divider belongs to only the right pane", async () => {
    const leftSession = createSession("split-drop-left", "daemon-drop-left");
    const rightSession = createSession("split-drop-right", "daemon-drop-right");
    const { getAllByTestId } = await renderNative(<>
        <NativeTerminalPane sessionId="split-drop-left" session={leftSession} />
        <NativeTerminalPane sessionId="split-drop-right" session={rightSession} />
      </>);
    const [leftPane, rightPane] = getAllByTestId("native-terminal-pane");
    leftPane.getBoundingClientRect = () => ({
      x: 0, y: 0, width: 400, height: 600,
      top: 0, bottom: 600, left: 0, right: 400,
      toJSON: () => ({}),
    }) as DOMRect;
    rightPane.getBoundingClientRect = () => ({
      x: 400, y: 0, width: 400, height: 600,
      top: 0, bottom: 600, left: 400, right: 800,
      toJSON: () => ({}),
    }) as DOMRect;

    await waitFor(() => {
      expect(tauriWindowMocks.getDragDropListeners()).toHaveLength(2);
    });
    tauriCoreMocks.invoke.mockClear();

    act(() => {
      for (const listener of tauriWindowMocks.getDragDropListeners()) {
        listener({
          payload: {
            type: "drop",
            paths: ["/Users/indo/divider file.txt"],
            position: { x: 400, y: 100 },
          },
        });
      }
    });

    const pastes = tauriCoreMocks.invoke.mock.calls.filter(
      ([command]) => command === "cmd_native_terminal_paste",
    );
    expect(pastes).toHaveLength(1);
    expect(pastes[0]?.[1]).toEqual({
      sessionId: "daemon-drop-right",
      text: "'/Users/indo/divider file.txt' ",
    });
  });

  it("subscribes to Tauri onDragDropEvent, atomically pasting dropped files inside bounds and ignoring drops outside bounds", () =>
    withMacHost(async () => {
      const originalDpr = window.devicePixelRatio;
      Object.defineProperty(window, "devicePixelRatio", {
        configurable: true,
        value: 2,
      });

      try {
        const session = createSession("term-session-tauri-dnd");
        const { unmount } = await renderNative(<NativeTerminalPane sessionId="term-session-tauri-dnd" session={session} />);

        await waitFor(() => {
          expect(tauriWindowMocks.onDragDropEvent).toHaveBeenCalled();
        });

        const listener = tauriWindowMocks.getDragDropListener();
        expect(listener).not.toBeNull();
        tauriCoreMocks.invoke.mockClear();

        // 1. Drop inside the pane (bounds left: 10, top: 32, size 800x588) pastes the
        // shell-quoted path. Raw payload read verbatim (macOS contract).
        const insidePayload = { x: 50, y: 100 };
        const insideLogical = dragDropPositionToLogical(insidePayload, 2, false);
        expect(insideLogical).toEqual(insidePayload);
        act(() => {
          listener?.({
            payload: {
              type: "drop",
              paths: ["/Users/indo/Inside/file.txt"],
              position: insidePayload,
            },
          });
        });

        await waitFor(() => {
          expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_native_terminal_paste", {
            sessionId: "term-session-tauri-dnd",
            text: "/Users/indo/Inside/file.txt ",
          });
        });

        // 1b. Regression discriminator: raw (19, 100) is INSIDE on macOS (19 >= 10),
        // but the pre-fix ÷DPR code misread it as (9.5, 50) and wrongly dropped it.
        const boundaryPayload = { x: 19, y: 100 };
        act(() => {
          listener?.({
            payload: {
              type: "drop",
              paths: ["/Users/indo/Boundary/file.txt"],
              position: boundaryPayload,
            },
          });
        });

        await waitFor(() => {
          expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_native_terminal_paste", {
            sessionId: "term-session-tauri-dnd",
            text: "/Users/indo/Boundary/file.txt ",
          });
        });

        // 2. Point outside the pane (left of left edge 10 / above top 32); macOS reads
        // the raw payload with no DPR halving. Must not paste.
        const outsidePayload = { x: 5, y: 20 };
        const outsideLogical = dragDropPositionToLogical(outsidePayload, 2, false);
        expect(outsideLogical).toEqual(outsidePayload);

        // 2. Event inside pane bounds -> raw payload (100, 100) read as logical (100, 100) on
        // macOS (wry forwards AppKit points verbatim; the pre-fix code would have halved it to
        // (50, 50)), inside bounds [10..810, 32..620], atomically pasted with shell-safe quoting
        act(() => {
          listener?.({
            payload: {
              type: "drop",
              paths: ["/Users/indo/Documents/project report.pdf", "/Users/indo/file2.txt"],
              position: { x: 100, y: 100 },
            },
          });
        });

        await waitFor(() => {
          expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_native_terminal_paste", {
            sessionId: "term-session-tauri-dnd",
            text: "'/Users/indo/Documents/project report.pdf' /Users/indo/file2.txt ",
          });
        });

        // 3. Unmount -> invokes unlisten callback
        unmount();
        expect(tauriWindowMocks.unlisten).toHaveBeenCalled();
      } finally {
        Object.defineProperty(window, "devicePixelRatio", {
          configurable: true,
          value: originalDpr,
        });
      }
    }));

  it.each([
    { platform: "linux", expected: "/tmp/logical.txt " },
    { platform: "win32", expected: "/tmp/physical.txt " },
  ])("reads a dropped file's position in the units $platform reports at 2x scale", async ({ platform, expected }) => {
    const originalPlatform = process.platform;
    const originalDpr = window.devicePixelRatio;
    Object.defineProperty(process, "platform", { configurable: true, value: platform });
    Object.defineProperty(window, "devicePixelRatio", { configurable: true, value: 2 });
    try {
      const session = createSession("term-session-drop-units");
      await renderNative(<NativeTerminalPane sessionId="term-session-drop-units" session={session} />);
      await waitFor(() => {
        expect(tauriWindowMocks.onDragDropEvent).toHaveBeenCalled();
      });
      tauriCoreMocks.invoke.mockClear();

      // Each point is inside the pane (left 10, width 800) in one unit only.
      const drops = [
        { path: "/tmp/logical.txt", position: { x: 19, y: 100 } },
        { path: "/tmp/physical.txt", position: { x: 1000, y: 200 } },
      ];
      act(() => {
        for (const { path, position } of drops) {
          tauriWindowMocks.getDragDropListener()?.({ payload: { type: "drop", paths: [path], position } });
        }
      });

      await waitFor(() => {
        const pasted = tauriCoreMocks.invoke.mock.calls
          .filter(([command]) => command === "cmd_native_terminal_paste")
          .map(([, args]) => args);
        expect(pasted).toEqual([{ sessionId: "term-session-drop-units", text: expected }]);
      });
    } finally {
      Object.defineProperty(process, "platform", { configurable: true, value: originalPlatform });
      Object.defineProperty(window, "devicePixelRatio", { configurable: true, value: originalDpr });
    }
  });

  it("handles Cmd+click to resolve line text and open URLs", () =>
    withMacHost(async () => {
      const session = createSession("term-session-cmd-click");
      let openedUrl: string | null = null;
      saveBrowserSettings({ showTerminalLinkActions: false, openLinksInBuiltInBrowser: true });
      const unregister = registerBuiltInBrowserLinkOpener((url) => {
        openedUrl = url;
      });

      try {
        tauriCoreMocks.invoke.mockImplementation(async (command, args: any) => {
          if (command === "cmd_native_terminal_attach") {
            return {
              cellWidthPx: 10,
              cellHeightPx: 20,
              cursorCol: 0,
              cursorRow: 0,
              cols: 80,
              rows: 24,
            };
          }
          if (command === "cmd_native_terminal_line_at") {
            return {
              text: "See https://ferryx.dev/guide for details",
              col: args.col,
              row: args.row,
            };
          }
          return undefined;
        });

        const { getByTestId } = await renderNative(<NativeTerminalPane sessionId="term-session-cmd-click" session={session} />);
        const pane = getByTestId("native-terminal-pane");
        const viewport = getByTestId("native-terminal-viewport");

        // Mock bounding client rects
        vi.spyOn(viewport, "getBoundingClientRect").mockReturnValue({
          left: 0,
          top: 0,
          right: 800,
          bottom: 480,
          width: 800,
          height: 480,
          x: 0,
          y: 0,
          toJSON: () => ({}),
        });

        // Simulate Cmd+click on the URL (col ~10)
        act(() => {
          fireEvent.pointerDown(pane, {
            button: 0,
            clientX: 100,
            clientY: 20,
            metaKey: true,
          });
          window.dispatchEvent(
            new PointerEvent("pointerup", {
              clientX: 100,
              clientY: 20,
              bubbles: true,
            }),
          );
        });

        // Assert that the real browser opener was invoked with the exact target URL
        await waitFor(() => {
          expect(openedUrl).toBe("https://ferryx.dev/guide");
        });
      } finally {
        unregister();
      }
    }));

  it("handles Cmd+click to resolve line text and open file paths with line/column", () =>
    withMacHost(async () => {
      const session = {
        ...createSession("term-session-file-click", "daemon-file-click"),
        cwd: "/Users/indo/code/project",
      };
      tauriCoreMocks.invoke.mockImplementation(async (command, args: any) => {
        if (command === "cmd_native_terminal_attach") {
          return {
            cellWidthPx: 10,
            cellHeightPx: 20,
            cursorCol: 0,
            cursorRow: 0,
            cols: 80,
            rows: 24,
          };
        }
        if (command === "cmd_native_terminal_line_at") {
          return {
            text: "ERROR at src/components/App.tsx:42:10 in test",
            col: args.col,
            row: args.row,
          };
        }
        if (command === "cmd_open_file_path") {
          return true;
        }
        return undefined;
      });

      const { getByTestId } = await renderNative(<NativeTerminalPane sessionId="term-session-file-click" session={session} />);
      const pane = getByTestId("native-terminal-pane");
      const viewport = getByTestId("native-terminal-viewport");

      vi.spyOn(viewport, "getBoundingClientRect").mockReturnValue({
        left: 0,
        top: 0,
        right: 800,
        bottom: 480,
        width: 800,
        height: 480,
        x: 0,
        y: 0,
        toJSON: () => ({}),
      });

      // Simulate Shift+Cmd+click on the file path
      act(() => {
        fireEvent.pointerDown(pane, {
          button: 0,
          clientX: 120,
          clientY: 20,
          metaKey: true,
          shiftKey: true,
        });
        window.dispatchEvent(
          new PointerEvent("pointerup", {
            clientX: 120,
            clientY: 20,
            shiftKey: true,
            bubbles: true,
          }),
        );
      });

      await waitFor(() => {
        const openCalls = tauriCoreMocks.invoke.mock.calls.filter(
          ([command]) => command === "cmd_open_file_path",
        );
        expect(openCalls.length).toBeGreaterThanOrEqual(1);
        expect(openCalls[0]?.[1]).toEqual({
          path: "src/components/App.tsx",
          cwd: "/Users/indo/code/project",
          sessionId: "daemon-file-click",
          workspaceId: "ws-main",
          editor: "system",
          line: 42,
          col: 10,
        });
      });
    }));

  it("handles Cmd+click without Shift by opening a file tab instead of the preview modal", () =>
    withMacHost(async () => {
      const openSpy = vi.spyOn(filePreviewController, "open").mockResolvedValue(undefined);
      const events: Array<CustomEvent> = [];
      const onOpen = (event: Event) => events.push(event as CustomEvent);
      window.addEventListener("ferryx:open-file-preview", onOpen);
      const session = {
        ...createSession("term-session-preview-click", "daemon-preview-click"),
        cwd: "/Users/indo/code/project",
      };
      tauriCoreMocks.invoke.mockImplementation(async (command, args: any) => {
        if (command === "cmd_native_terminal_attach") {
          return {
            cellWidthPx: 10,
            cellHeightPx: 20,
            cursorCol: 0,
            cursorRow: 0,
            cols: 80,
            rows: 24,
          };
        }
        if (command === "cmd_native_terminal_line_at") {
          return {
            text: "ERROR at src/components/App.tsx:42:10 in test",
            col: args.col,
            row: args.row,
          };
        }
        return undefined;
      });

      const { getByTestId } = await renderNative(<NativeTerminalPane sessionId="term-session-preview-click" session={session} />);
      const pane = getByTestId("native-terminal-pane");
      const viewport = getByTestId("native-terminal-viewport");

      vi.spyOn(viewport, "getBoundingClientRect").mockReturnValue({
        left: 0,
        top: 0,
        right: 800,
        bottom: 480,
        width: 800,
        height: 480,
        x: 0,
        y: 0,
        toJSON: () => ({}),
      });

      act(() => {
        fireEvent.pointerDown(pane, {
          button: 0,
          clientX: 120,
          clientY: 20,
          metaKey: true,
          shiftKey: false,
        });
        window.dispatchEvent(
          new PointerEvent("pointerup", {
            clientX: 120,
            clientY: 20,
            shiftKey: false,
            bubbles: true,
          }),
        );
      });

      await waitFor(() => {
        expect(events).toHaveLength(1);
      });
      expect(openSpy).not.toHaveBeenCalled();
      expect(events[0]?.detail).toEqual({
        source: expect.objectContaining({
          sessionId: "term-session-preview-click",
          backendSessionId: "daemon-preview-click",
        }),
        request: expect.objectContaining({
          path: "src/components/App.tsx",
          backendSessionId: "daemon-preview-click",
          line: 42,
          col: 10,
        }),
      });
      window.removeEventListener("ferryx:open-file-preview", onOpen);
      openSpy.mockRestore();
    }));

  it("shows a link underline only while hovering a token with the modifier", () =>
    withMacHost(async () => {
      const session = createSession("hover-file", "hover-backend");
      tauriCoreMocks.invoke.mockImplementation(async (command) => {
        if (command === "cmd_native_terminal_line_at") return { text: "src/a.ts plain", col: 2, row: 0 };
        if (command === "cmd_file_preview_resolve") return { resolvedPath: "/workspace/src/a.ts", exists: true, isDirectory: false };
        return undefined;
      });
      const view = await renderNative(<NativeTerminalPane session={session} />);
      const pane = view.getByTestId("native-terminal-pane");
      vi.spyOn(view.getByTestId("native-terminal-viewport"), "getBoundingClientRect")
        .mockReturnValue(new DOMRect(0, 0, 800, 480));
      await act(async () => {
        fireEvent.pointerMove(pane, { pointerId: 1, clientX: 16, clientY: 5, metaKey: true, buttons: 0 });
      });
      expect(view.getByTestId("terminal-link-underline")).toBeTruthy();
      expect(pane.classList.contains("cursor-pointer")).toBe(true);
      act(() => { fireEvent.pointerLeave(pane); });
      expect(view.queryByTestId("terminal-link-underline")).toBeNull();
      expect(pane.classList.contains("cursor-pointer")).toBe(false);
    }));

  it("underlines both rows of a path a TUI wrapped across two lines", () =>
    withMacHost(async () => {
      const session = createSession("hover-wrapped", "hover-wrapped-backend");
      const rows = [
        "/Users/indo/.aside/u/1/sessions/2026-11-02_sIAW3lPLLPzn4OMC/",
        "qr-fresh.png",
      ];
      const joined = `${rows[0]}${rows[1]}`;
      tauriCoreMocks.invoke.mockImplementation(async (command, args: any) => {
        if (command === "cmd_native_terminal_hyperlink_at") return null;
        if (command === "cmd_native_terminal_line_at") {
          return { text: rows[args.row] ?? "", col: args.col, row: args.row, wrapped: false, wrapContinuation: false };
        }
        if (command === "cmd_file_preview_resolve") {
          return args.path === joined
            ? { resolvedPath: joined, exists: true, isDirectory: false }
            : { resolvedPath: `/x/${args.path}`, exists: false, isDirectory: false };
        }
        return undefined;
      });
      const view = await renderNative(<NativeTerminalPane session={session} />);
      const pane = view.getByTestId("native-terminal-pane");
      vi.spyOn(view.getByTestId("native-terminal-viewport"), "getBoundingClientRect")
        .mockReturnValue(new DOMRect(0, 0, 600, 480));
      await act(async () => {
        fireEvent.pointerMove(pane, { pointerId: 1, clientX: 20, clientY: 24, metaKey: true, buttons: 0 });
      });
      await waitFor(() => expect(view.getAllByTestId("terminal-link-underline")).toHaveLength(2));
      view.unmount();
    }));

  it("handles Cmd+click on indented lines without coordinate drift", () =>
    withMacHost(async () => {
      const session = {
        ...createSession("term-session-indented-click", "daemon-indented-click"),
        cwd: "/Users/indo/code/project",
      };
      tauriCoreMocks.invoke.mockImplementation(async (command, args: any) => {
        if (command === "cmd_native_terminal_attach") {
          return {
            cellWidthPx: 10,
            cellHeightPx: 20,
            cursorCol: 0,
            cursorRow: 0,
            cols: 80,
            rows: 24,
          };
        }
        if (command === "cmd_native_terminal_line_at") {
          return {
            text: "        alpha/one.ts:1:1 and beta/two.ts:2:2",
            col: args.col,
            row: args.row,
          };
        }
        if (command === "cmd_open_file_path") {
          return true;
        }
        return undefined;
      });

      const { getByTestId } = await renderNative(<NativeTerminalPane sessionId="term-session-indented-click" session={session} />);
      const pane = getByTestId("native-terminal-pane");
      const viewport = getByTestId("native-terminal-viewport");

      vi.spyOn(viewport, "getBoundingClientRect").mockReturnValue({
        left: 0,
        top: 0,
        right: 800,
        bottom: 480,
        width: 800,
        height: 480,
        x: 0,
        y: 0,
        toJSON: () => ({}),
      });

      // Grid col 8 corresponds to x=80 (cellWidth=10) -> start of alpha/one.ts
      act(() => {
        fireEvent.pointerDown(pane, {
          button: 0,
          clientX: 80,
          clientY: 20,
          metaKey: true,
          shiftKey: true,
        });
        window.dispatchEvent(
          new PointerEvent("pointerup", {
            clientX: 80,
            clientY: 20,
            shiftKey: true,
            bubbles: true,
          }),
        );
      });

      await waitFor(() => {
        const openCalls = tauriCoreMocks.invoke.mock.calls.filter(
          ([command]) => command === "cmd_open_file_path",
        );
        expect(openCalls.length).toBeGreaterThanOrEqual(1);
        expect(openCalls[0]?.[1]).toEqual({
          path: "alpha/one.ts",
          cwd: "/Users/indo/code/project",
          sessionId: "daemon-indented-click",
          workspaceId: "ws-main",
          editor: "system",
          line: 1,
          col: 1,
        });
      });
    }));

  it("handles onWheel scrolling by issuing native scroll IPC command", async () => {
    const session = createSession("term-session-1");
    const { getByTestId } = await renderNative(<NativeTerminalPane sessionId="term-session-1" session={session} />);
    const pane = getByTestId("native-terminal-pane");
    tauriCoreMocks.invoke.mockClear();

    await act(async () => {
      pane.dispatchEvent(new WheelEvent("wheel", { deltaY: 60, bubbles: true }));
    });

    expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_native_terminal_scroll", {
      sessionId: "term-session-1",
      behavior: { type: "delta", rows: 3 },
      wheel: { position: { x: -10, y: -20 }, modifiers: { shift: false, ctrl: false, alt: false, superKey: false, capsLock: false, numLock: false } },
    });

    tauriCoreMocks.invoke.mockClear();
    await act(async () => {
      pane.dispatchEvent(new WheelEvent("wheel", { deltaY: -60, bubbles: true }));
    });

    expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_native_terminal_scroll", {
      sessionId: "term-session-1",
      behavior: { type: "delta", rows: -3 },
      wheel: { position: { x: -10, y: -20 }, modifiers: { shift: false, ctrl: false, alt: false, superKey: false, capsLock: false, numLock: false } },
    });
  });

  it("jumps between shell prompts only in the pane the event names", async () => {
    const session = createSession("term-session-prompts");
    await renderNative(<NativeTerminalPane sessionId="term-session-prompts" session={session} />);
    const jump = (sessionId: string, delta: number) => act(async () => {
      window.dispatchEvent(new CustomEvent(TERMINAL_PROMPT_JUMP_EVENT, { detail: { sessionId, delta } }));
    });
    const scrollCalls = () => tauriCoreMocks.invoke.mock.calls
      .filter(([command]) => command === "cmd_native_terminal_scroll")
      .map(([, args]) => args);
    tauriCoreMocks.invoke.mockClear();

    await jump("another-session", -1);
    expect(scrollCalls()).toEqual([]);

    await jump("term-session-prompts", -1);
    await jump("term-session-prompts", 1);
    expect(scrollCalls()).toEqual([
      { sessionId: "term-session-prompts", behavior: { type: "prompt", delta: -1 } },
      { sessionId: "term-session-prompts", behavior: { type: "prompt", delta: 1 } },
    ]);
  });

  it("shows, repositions, and drags the native scrollback thumb", async () => {
    const session = createSession("term-session-scrollbar");
    tauriCoreMocks.invoke.mockImplementation(async (command) => {
      if (command === "cmd_native_terminal_scrollbar") {
        return { total: 200, offset: 0, len: 20 };
      }
      return undefined;
    });
    const { getByRole, getByTestId } = await renderNative(<NativeTerminalPane sessionId="term-session-scrollbar" session={session} />);

    const track = await waitFor(() => getByRole("scrollbar", { name: "Terminal scrollback" }));
    const thumb = getByTestId("native-terminal-scrollbar-thumb");
    expect(track).toHaveAttribute("aria-valuemin", "0");
    expect(track).toHaveAttribute("aria-valuemax", "180");
    expect(track).toHaveAttribute("aria-valuenow", "0");
    expect(thumb).toHaveStyle({ top: "0%", height: "10%" });

    act(() => {
      nativeTerminalEventMocks.scrollbarListener?.({
        sessionId: "term-session-scrollbar",
        total: 200,
        offset: 90,
        len: 20,
      });
    });
    // A hidden track keeps metrics out of React state; revealing it shows the latest.
    expect(track).toHaveAttribute("aria-valuenow", "0");
    fireEvent.pointerEnter(track);
    expect(track).toHaveAttribute("aria-valuenow", "90");
    expect(thumb).toHaveStyle({ top: "50%" });

    tauriCoreMocks.invoke.mockClear();
    fireEvent.pointerDown(track, { clientY: 620, pointerId: 7 });
    expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_native_terminal_scroll", {
      sessionId: "term-session-scrollbar",
      behavior: { type: "row", offset: 180 },
    });

    tauriCoreMocks.invoke.mockClear();
    fireEvent.pointerDown(thumb, { clientY: 290, pointerId: 8 });
    // Drag moves are coalesced to one scroll per animation frame carrying the latest offset.
    const dragFrames: FrameRequestCallback[] = [];
    const rafSpy = vi.spyOn(window, "requestAnimationFrame").mockImplementation((callback) => {
      dragFrames.push(callback);
      return dragFrames.length;
    });
    try {
      fireEvent.pointerMove(window, { clientY: 400, pointerId: 8 });
      fireEvent.pointerMove(window, { clientY: 500, pointerId: 8 });
      fireEvent.pointerMove(window, { clientY: 620, pointerId: 8 });
      const scrollCalls = () => tauriCoreMocks.invoke.mock.calls.filter(([cmd]) => cmd === "cmd_native_terminal_scroll");
      expect(scrollCalls()).toHaveLength(0);
      expect(dragFrames).toHaveLength(1);
      act(() => { dragFrames[0]!(16); });
      expect(scrollCalls()).toEqual([["cmd_native_terminal_scroll", {
        sessionId: "term-session-scrollbar",
        behavior: { type: "row", offset: 180 },
      }]]);
    } finally {
      rafSpy.mockRestore();
    }
    fireEvent.pointerUp(window, { clientY: 620, pointerId: 8 });
  });

  it("keeps hidden-scrollbar metrics out of React until the track is revealed", async () => {
    const session = createSession("term-session-hidden-metrics");
    tauriCoreMocks.invoke.mockImplementation(async (command) =>
      command === "cmd_native_terminal_scrollbar" ? { total: 200, offset: 0, len: 20 } : undefined,
    );
    let commits = 0;
    const { getByRole, getByTestId } = await renderNative(
      <Profiler id="native-pane" onRender={() => { commits += 1; }}>
        <NativeTerminalPane sessionId="term-session-hidden-metrics" session={session} />
      </Profiler>,
    );
    const track = await waitFor(() => getByRole("scrollbar", { name: "Terminal scrollback" }));
    await act(async () => undefined);
    const committed = commits;
    const addListener = vi.spyOn(window, "addEventListener");

    // When: output grows the scrollback batch by batch while the track is hidden.
    act(() => {
      for (let batch = 1; batch <= 20; batch += 1) {
        nativeTerminalEventMocks.scrollbarListener?.({
          sessionId: "term-session-hidden-metrics",
          total: 200 + batch,
          offset: batch,
          len: 20,
        });
      }
    });

    // Then: the pane neither re-renders nor re-subscribes its document pointer listeners.
    expect(commits).toBe(committed);
    expect(addListener.mock.calls.filter(([type]) => type === "pointermove")).toHaveLength(0);
    expect(track).toHaveAttribute("aria-valuenow", "0");

    // And: revealing the track commits the latest metrics.
    fireEvent.wheel(getByTestId("native-terminal-pane"), { deltaY: -20 });
    expect(track).toHaveAttribute("aria-valuemax", "200");
    expect(track).toHaveAttribute("aria-valuenow", "20");
  });

  it("hides native scrollbar track by default, reveals on wheel, and fades out after hide timer", async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true });
    try {
      const session = createSession("term-session-wheel-reveal");
      tauriCoreMocks.invoke.mockImplementation(async (command) => {
        if (command === "cmd_native_terminal_scrollbar") {
          return { total: 200, offset: 0, len: 20 };
        }
        return undefined;
      });

      const { getByTestId } = await renderNative(<NativeTerminalPane sessionId="term-session-wheel-reveal" session={session} />);

      const track = await waitFor(() => getByTestId("native-terminal-scrollbar-track"));
      const pane = getByTestId("native-terminal-pane");

      expect(track.className).toContain("opacity-0");
      expect(track.className).toContain("pointer-events-none");

      act(() => {
        fireEvent.wheel(pane, { deltaY: -20 });
      });

      expect(track.className).toContain("opacity-100");
      expect(track.className).toContain("pointer-events-auto");
      expect(nativeTerminalEventMocks.setNativeTerminalScrollbarOverlay).toHaveBeenCalledWith(
        "term-session-wheel-reveal",
        true,
      );

      await act(async () => {
        await vi.advanceTimersByTimeAsync(800);
      });

      expect(track.className).toContain("opacity-0");
      expect(track.className).toContain("pointer-events-none");
      expect(nativeTerminalEventMocks.setNativeTerminalScrollbarOverlay).toHaveBeenLastCalledWith(
        "term-session-wheel-reveal",
        false,
      );
    } finally {
      vi.useRealTimers();
    }
  });

  it("reveals the native scrollbar on pointer down on the container", async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true });
    try {
      const session = createSession("term-session-pointerdown-reveal");
      tauriCoreMocks.invoke.mockImplementation(async (command) => {
        if (command === "cmd_native_terminal_scrollbar") {
          return { total: 200, offset: 0, len: 20 };
        }
        return undefined;
      });

      const { getByTestId } = await renderNative(<NativeTerminalPane sessionId="term-session-pointerdown-reveal" session={session} />);

      const track = await waitFor(() => getByTestId("native-terminal-scrollbar-track"));
      const pane = getByTestId("native-terminal-pane");

      expect(track.className).toContain("opacity-0");

      act(() => {
        fireEvent.pointerDown(pane, { clientX: 50, clientY: 50, button: 0 });
      });

      expect(track.className).toContain("opacity-100");
      expect(track.className).toContain("pointer-events-auto");

      await act(async () => {
        await vi.advanceTimersByTimeAsync(800);
      });

      expect(track.className).toContain("opacity-0");
      expect(track.className).toContain("pointer-events-none");
    } finally {
      vi.useRealTimers();
    }
  });

  it("does not hide native scrollbar while dragging the thumb", async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true });
    try {
      const session = createSession("term-session-drag-no-hide");
      tauriCoreMocks.invoke.mockImplementation(async (command) => {
        if (command === "cmd_native_terminal_scrollbar") {
          return { total: 200, offset: 0, len: 20 };
        }
        return undefined;
      });

      const { getByTestId } = await renderNative(<NativeTerminalPane sessionId="term-session-drag-no-hide" session={session} />);

      const track = await waitFor(() => getByTestId("native-terminal-scrollbar-track"));
      const thumb = getByTestId("native-terminal-scrollbar-thumb");

      act(() => {
        fireEvent.pointerDown(thumb, { clientY: 50, pointerId: 10 });
      });

      expect(track.className).toContain("opacity-100");

      await act(async () => {
        await vi.advanceTimersByTimeAsync(1200);
      });

      expect(track.className).toContain("opacity-100");
      expect(track.className).toContain("pointer-events-auto");

      act(() => {
        fireEvent.pointerUp(window, { clientY: 50, pointerId: 10 });
      });

      await act(async () => {
        await vi.advanceTimersByTimeAsync(800);
      });

      expect(track.className).toContain("opacity-0");
      expect(track.className).toContain("pointer-events-none");
    } finally {
      vi.useRealTimers();
    }
  });

  it("keeps native scrollbar visible while hovered on track", async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true });
    try {
      const session = createSession("term-session-hover-track");
      tauriCoreMocks.invoke.mockImplementation(async (command) => {
        if (command === "cmd_native_terminal_scrollbar") {
          return { total: 200, offset: 0, len: 20 };
        }
        return undefined;
      });

      const { getByTestId } = await renderNative(<NativeTerminalPane sessionId="term-session-hover-track" session={session} />);

      const track = await waitFor(() => getByTestId("native-terminal-scrollbar-track"));

      act(() => {
        fireEvent.pointerEnter(track);
      });

      expect(track.className).toContain("opacity-100");

      await act(async () => {
        await vi.advanceTimersByTimeAsync(1200);
      });

      expect(track.className).toContain("opacity-100");

      act(() => {
        fireEvent.pointerLeave(track);
      });

      await act(async () => {
        await vi.advanceTimersByTimeAsync(800);
      });

      expect(track.className).toContain("opacity-0");
    } finally {
      vi.useRealTimers();
    }
  });

  it("copies native selection to navigator.clipboard on platform copy shortcut", async () => {
    useNonMacShortcutPlatform();
    const originalPlatform = navigator.platform;
    const originalUserAgent = navigator.userAgent;
    const originalProcessPlatform = process.platform;
    try {
      Object.defineProperty(process, "platform", {
        value: "linux",
        configurable: true,
      });
      Object.defineProperty(navigator, "platform", {
        value: "Linux x86_64",
        configurable: true,
      });
      Object.defineProperty(navigator, "userAgent", {
        value: "Mozilla/5.0 (X11; Linux x86_64)",
        configurable: true,
      });

      const session = createSession("term-session-1");
      const writeTextSpy = vi.fn().mockResolvedValue(undefined);
      Object.defineProperty(navigator, "clipboard", {
        configurable: true,
        value: { readText: vi.fn(), writeText: writeTextSpy },
      });

      let resolveCopySelection: ((value: string) => void) | undefined;
      const copyPromise = new Promise<string>((resolve) => {
        resolveCopySelection = resolve;
      });

      tauriCoreMocks.invoke.mockImplementation(async (cmd) => {
        if (cmd === "cmd_native_terminal_copy_selection") {
          return copyPromise;
        }
        return undefined;
      });

      const { getByTestId } = await renderNative(<NativeTerminalPane sessionId="term-session-1" session={session} />);
      const textarea = getByTestId("native-terminal-focus-sink");

      const copyShortcut = new KeyboardEvent("keydown", {
        key: "C",
        code: "KeyC",
        ctrlKey: true,
        shiftKey: true,
        bubbles: true,
        cancelable: true,
      });
      act(() => {
        textarea.dispatchEvent(copyShortcut);
      });

      expect(copyShortcut.defaultPrevented).toBe(true);
      expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_native_terminal_copy_selection", {
        sessionId: "term-session-1",
      });

      await act(async () => {
        resolveCopySelection!("selected native text");
        await copyPromise;
        await Promise.resolve();
      });

      expect(writeTextSpy).toHaveBeenCalledWith("selected native text");
    } finally {
      Object.defineProperty(process, "platform", {
        value: originalProcessPlatform,
        configurable: true,
      });
      Object.defineProperty(navigator, "platform", {
        value: originalPlatform,
        configurable: true,
      });
      Object.defineProperty(navigator, "userAgent", {
        value: originalUserAgent,
        configurable: true,
      });
    }
  });

  it("copies native selection on macOS Korean layout Cmd+C (ㅊ and Process)", () =>
    withMacHost(async () => {
      const session = createSession("term-session-korean-copy");
      const writeTextSpy = vi.fn().mockResolvedValue(undefined);
      Object.defineProperty(navigator, "clipboard", {
        configurable: true,
        value: { readText: vi.fn(), writeText: writeTextSpy },
      });

      let resolveCopySelection: ((value: string) => void) | undefined;
      const copyPromise = new Promise<string>((resolve) => {
        resolveCopySelection = resolve;
      });

      tauriCoreMocks.invoke.mockImplementation(async (cmd) => {
        if (cmd === "cmd_native_terminal_copy_selection") {
          return copyPromise;
        }
        return undefined;
      });

      const { getByTestId } = await renderNative(<NativeTerminalPane sessionId="term-session-korean-copy" session={session} />);
      const textarea = getByTestId("native-terminal-focus-sink");

      const copyShortcut = new KeyboardEvent("keydown", {
        key: "ㅊ",
        code: "KeyC",
        metaKey: true,
        bubbles: true,
        cancelable: true,
      });
      act(() => {
        textarea.dispatchEvent(copyShortcut);
      });

      expect(copyShortcut.defaultPrevented).toBe(true);
      expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_native_terminal_copy_selection", {
        sessionId: "term-session-korean-copy",
      });

      await act(async () => {
        resolveCopySelection!("selected korean copy text");
        await copyPromise;
      });

      // On macOS, native copy writes to NSPasteboard directly; browser write is skipped
      expect(writeTextSpy).not.toHaveBeenCalled();
    }));

  it("copy-or-interrupt event with empty selection does not send input to PTY", async () => {
    const session = createSession("term-session-copy-interrupt-empty");
    const writeTextSpy = vi.fn().mockResolvedValue(undefined);
    Object.defineProperty(navigator, "clipboard", {
      configurable: true,
      value: { readText: vi.fn(), writeText: writeTextSpy },
    });

    let resolveCopySelection: ((value: string | null) => void) | undefined;
    const copyPromise = new Promise<string | null>((resolve) => {
      resolveCopySelection = resolve;
    });

    tauriCoreMocks.invoke.mockImplementation(async (cmd) => {
      if (cmd === "cmd_native_terminal_copy_selection") {
        return copyPromise;
      }
      return undefined;
    });

    await renderNative(<NativeTerminalPane sessionId="term-session-copy-interrupt-empty" session={session} />);
    tauriCoreMocks.invoke.mockClear();

    act(() => {
      for (const listener of nativeTerminalEventMocks.copyOrInterruptListeners) {
        listener();
      }
    });

    expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_native_terminal_copy_selection", {
      sessionId: "term-session-copy-interrupt-empty",
    });

    await act(async () => {
      resolveCopySelection!(null);
      await copyPromise;
    });

    const sendInputCalls = tauriCoreMocks.invoke.mock.calls.filter(
      ([cmd]) => cmd === "cmd_native_terminal_send_input",
    );
    expect(sendInputCalls).toHaveLength(0);
    expect(writeTextSpy).not.toHaveBeenCalled();
  });

  it("copy-or-interrupt event with selection copies", () =>
    withMacHost(async () => {
      const session = createSession("term-session-copy-interrupt-with-text");
      const writeTextSpy = vi.fn().mockResolvedValue(undefined);
      Object.defineProperty(navigator, "clipboard", {
        configurable: true,
        value: { readText: vi.fn(), writeText: writeTextSpy },
      });

      let resolveCopySelection: ((value: string) => void) | undefined;
      const copyPromise = new Promise<string>((resolve) => {
        resolveCopySelection = resolve;
      });

      tauriCoreMocks.invoke.mockImplementation(async (cmd) => {
        if (cmd === "cmd_native_terminal_copy_selection") {
          return copyPromise;
        }
        return undefined;
      });

      await renderNative(<NativeTerminalPane sessionId="term-session-copy-interrupt-with-text" session={session} />);
      tauriCoreMocks.invoke.mockClear();

      act(() => {
        for (const listener of nativeTerminalEventMocks.copyOrInterruptListeners) {
          listener();
        }
      });

      expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_native_terminal_copy_selection", {
        sessionId: "term-session-copy-interrupt-with-text",
      });

      await act(async () => {
        resolveCopySelection!("some selection");
        await copyPromise;
      });

      // On macOS, native copy writes to NSPasteboard directly; browser write is skipped
      expect(writeTextSpy).not.toHaveBeenCalled();

      const sendInputCallsWithC = tauriCoreMocks.invoke.mock.calls.filter(
        ([cmd, args]) =>
          cmd === "cmd_native_terminal_send_input" &&
          (args as { input?: { keyEvent?: { key?: string } } })?.input?.keyEvent?.key === "c",
      );
      expect(sendInputCallsWithC).toHaveLength(0);
    }));

  it("delivers copy request on first native copy event without depending on browser clipboard user activation on macOS", async () => {
    const originalPlatform = navigator.platform;
    const originalUserAgent = navigator.userAgent;
    try {
      Object.defineProperty(navigator, "platform", {
        value: "MacIntel",
        configurable: true,
      });
      Object.defineProperty(navigator, "userAgent", {
        value: "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15",
        configurable: true,
      });

      const session = createSession("term-session-mac-copy-denied");
      const writeTextSpy = vi.fn().mockRejectedValue(
        new DOMException("Must be handling a user gesture to write to clipboard", "NotAllowedError"),
      );
      Object.defineProperty(navigator, "clipboard", {
        configurable: true,
        value: { readText: vi.fn(), writeText: writeTextSpy },
      });

      let resolveCopy: ((value: string) => void) | undefined;
      const copyPromise = new Promise<string>((resolve) => {
        resolveCopy = resolve;
      });

      tauriCoreMocks.invoke.mockImplementation(async (cmd) => {
        if (cmd === "cmd_native_terminal_copy_selection") {
          return copyPromise;
        }
        return undefined;
      });

      await renderNative(<NativeTerminalPane sessionId="term-session-mac-copy-denied" session={session} />);
      tauriCoreMocks.invoke.mockClear();

      act(() => {
        for (const listener of nativeTerminalEventMocks.copyOrInterruptListeners) {
          listener();
        }
      });

      expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_native_terminal_copy_selection", {
        sessionId: "term-session-mac-copy-denied",
      });

      await act(async () => {
        resolveCopy!("selected text on first copy");
        await copyPromise;
      });

      // On macOS, native copy writes to NSPasteboard directly; browser writeText must NOT be called,
      // making copying completely immune to WebKit browser clipboard user-activation restrictions.
      expect(writeTextSpy).not.toHaveBeenCalled();
    } finally {
      Object.defineProperty(navigator, "platform", {
        value: originalPlatform,
        configurable: true,
      });
      Object.defineProperty(navigator, "userAgent", {
        value: originalUserAgent,
        configurable: true,
      });
    }
  });

  it("surfaces browser clipboard write rejection on non-macOS platforms", async () => {
    useNonMacShortcutPlatform();
    const originalPlatform = navigator.platform;
    const originalUserAgent = navigator.userAgent;
    const originalProcessPlatform = process.platform;
    const consoleErrorSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    try {
      Object.defineProperty(process, "platform", {
        value: "linux",
        configurable: true,
      });
      Object.defineProperty(navigator, "platform", {
        value: "Linux x86_64",
        configurable: true,
      });
      Object.defineProperty(navigator, "userAgent", {
        value: "Mozilla/5.0 (X11; Linux x86_64)",
        configurable: true,
      });

      const session = createSession("term-session-linux-copy-fail");
      const writeError = new Error("Clipboard write permission denied");
      const writeTextSpy = vi.fn().mockRejectedValue(writeError);
      Object.defineProperty(navigator, "clipboard", {
        configurable: true,
        value: { readText: vi.fn(), writeText: writeTextSpy },
      });

      let resolveCopy: ((value: string) => void) | undefined;
      const copyPromise = new Promise<string>((resolve) => {
        resolveCopy = resolve;
      });

      tauriCoreMocks.invoke.mockImplementation(async (cmd) => {
        if (cmd === "cmd_native_terminal_copy_selection") {
          return copyPromise;
        }
        return undefined;
      });

      await renderNative(<NativeTerminalPane sessionId="term-session-linux-copy-fail" session={session} />);
      tauriCoreMocks.invoke.mockClear();

      act(() => {
        for (const listener of nativeTerminalEventMocks.copyOrInterruptListeners) {
          listener();
        }
      });

      expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_native_terminal_copy_selection", {
        sessionId: "term-session-linux-copy-fail",
      });

      await act(async () => {
        resolveCopy!("linux selection text");
        await copyPromise;
        await Promise.resolve();
        await Promise.resolve();
      });

      expect(writeTextSpy).toHaveBeenCalledWith("linux selection text");
      expect(consoleErrorSpy).toHaveBeenCalledWith(
        "Native terminal browser clipboard write failed",
        writeError,
      );
    } finally {
      consoleErrorSpy.mockRestore();
      Object.defineProperty(process, "platform", {
        value: originalProcessPlatform,
        configurable: true,
      });
      Object.defineProperty(navigator, "platform", {
        value: originalPlatform,
        configurable: true,
      });
      Object.defineProperty(navigator, "userAgent", {
        value: originalUserAgent,
        configurable: true,
      });
    }
  });

  it("does not send standalone modifier and lock keys through IPC", () => {
    const session = createSession("term-session-1");
    const { getByTestId } = render(<NativeTerminalPane sessionId="term-session-1" session={session} />);
    const textarea = getByTestId("native-terminal-focus-sink");
    tauriCoreMocks.invoke.mockClear();

    for (const key of ["Shift", "Control", "Alt", "Meta", "CapsLock", "NumLock"]) {
      act(() => {
        textarea.dispatchEvent(
          new KeyboardEvent("keydown", {
            key,
            bubbles: true,
            cancelable: true,
          }),
        );
      });
    }

    expect(tauriCoreMocks.invoke).not.toHaveBeenCalled();
  });

  it("renders composition updates as native terminal preedit", () => {
    const session = createSession("term-session-1");
    const { getByTestId } = render(<NativeTerminalPane sessionId="term-session-1" session={session} />);
    const textarea = getByTestId("native-terminal-focus-sink") as HTMLTextAreaElement;
    tauriCoreMocks.invoke.mockClear();

    act(() => {
      textarea.dispatchEvent(new CompositionEvent("compositionstart", { bubbles: true, data: "" }));
      textarea.value = "하";
      textarea.dispatchEvent(new CompositionEvent("compositionupdate", { bubbles: true, data: "하" }));
      textarea.dispatchEvent(new Event("input", { bubbles: true }));
    });

    expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_native_terminal_set_preedit", {
      sessionId: "term-session-1",
      preedit: "하",
    });
    expect(tauriCoreMocks.invoke).not.toHaveBeenCalledWith(
      "cmd_native_terminal_send_input",
      expect.anything(),
    );
  });

  it("clears native preedit before committing composition text", async () => {
    const session = createSession("term-session-1");
    const { getByTestId } = await renderNative(<NativeTerminalPane sessionId="term-session-1" session={session} />);
    const textarea = getByTestId("native-terminal-focus-sink") as HTMLTextAreaElement;
    tauriCoreMocks.invoke.mockClear();

    act(() => {
      textarea.dispatchEvent(new CompositionEvent("compositionstart", { bubbles: true, data: "" }));
      textarea.value = "한글";
      textarea.dispatchEvent(new CompositionEvent("compositionend", { bubbles: true, data: "한글" }));
    });

    await waitFor(() => {
      expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_native_terminal_set_preedit", {
        sessionId: "term-session-1",
        preedit: null,
      });
      expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_native_terminal_send_input", {
        requestId: expect.stringMatching(/^req-/),
        sessionId: "term-session-1",
        input: { text: "한글" },
      });
    });
    expect(textarea.value).toBe("");
  });

  it("clears a cancelled composition when focus leaves the input sink", async () => {
    const session = createSession("term-session-1");
    const { getByTestId } = await renderNative(<NativeTerminalPane sessionId="term-session-1" session={session} />);
    const textarea = getByTestId("native-terminal-focus-sink") as HTMLTextAreaElement;
    tauriCoreMocks.invoke.mockClear();

    act(() => {
      textarea.dispatchEvent(new CompositionEvent("compositionstart", { bubbles: true }));
      textarea.value = "안";
      textarea.dispatchEvent(new FocusEvent("focusout", { bubbles: true }));
    });

    expect(textarea.value).toBe("");
    await waitFor(() => {
      expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_native_terminal_set_preedit", {
        sessionId: "term-session-1",
        preedit: null,
      });
    });

    act(() => {
      textarea.value = "a";
      textarea.dispatchEvent(new Event("input", { bubbles: true }));
    });

    await waitFor(() => {
      expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_native_terminal_send_input", {
        requestId: expect.stringMatching(/^req-/),
        sessionId: "term-session-1",
        input: { text: "a" },
      });
    });
  });

  it("forwards ordinary non-composed printable text on input event and clears the sink", () => {
    const session = createSession("term-session-1");
    const { getByTestId } = render(<NativeTerminalPane sessionId="term-session-1" session={session} />);

    const textarea = getByTestId("native-terminal-focus-sink") as HTMLTextAreaElement;

    act(() => {
      textarea.value = "a";
      textarea.dispatchEvent(new Event("input", { bubbles: true }));
    });

    expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_native_terminal_send_input", {
      requestId: expect.stringMatching(/^req-/),
      sessionId: "term-session-1",
      input: {
        text: "a",
      },
    });
    expect(textarea.value).toBe("");
  });

  it("forwards printable character keydown directly and prevents default without firing input event", () => {
    const session = createSession("term-session-1");
    const { getByTestId } = render(<NativeTerminalPane sessionId="term-session-1" session={session} />);
    const textarea = getByTestId("native-terminal-focus-sink");
    tauriCoreMocks.invoke.mockClear();

    const keyEvent = new KeyboardEvent("keydown", {
      key: "a",
      code: "KeyA",
      bubbles: true,
      cancelable: true,
    });

    act(() => {
      textarea.dispatchEvent(keyEvent);
    });

    expect(keyEvent.defaultPrevented).toBe(true);
    expect(tauriCoreMocks.invoke).toHaveBeenCalledTimes(1);
    expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_native_terminal_send_input", {
      requestId: expect.stringMatching(/^req-/),
      sessionId: "term-session-1",
      input: {
        text: "a",
      },
    });
  });

  const textSendsOf = () =>
    tauriCoreMocks.invoke.mock.calls
      .filter(([cmd]) => cmd === "cmd_native_terminal_send_input")
      .map(([, args]) => (args as { input?: { text?: unknown } })?.input?.text)
      .filter((text): text is string => typeof text === "string");

  const keyEventSendsOf = () =>
    tauriCoreMocks.invoke.mock.calls.filter(
      ([cmd, args]) =>
        cmd === "cmd_native_terminal_send_input" &&
        Boolean((args as { input?: { keyEvent?: unknown } })?.input?.keyEvent),
    );

  it("leaves IME-owned keydowns on the focused sink to the IME and commits the composition text once", async () => {
    const session = createSession("term-session-ime-keydown-sink");
    const { getByTestId } = await renderNative(<NativeTerminalPane sessionId="term-session-ime-keydown-sink" session={session} />);
    const textarea = getByTestId("native-terminal-focus-sink") as HTMLTextAreaElement;
    textarea.focus();
    tauriCoreMocks.invoke.mockClear();

    // Composition is active: WebKit re-delivers the composition's own keydowns with
    // isComposing === false while the IME still owns the event. None may reach the PTY or be
    // preventDefault'd, whether they look printable or like a control key.
    act(() => {
      textarea.dispatchEvent(
        new CompositionEvent("compositionstart", { bubbles: true, data: "" }),
      );
    });

    const enter = new KeyboardEvent("keydown", {
      key: "Enter",
      code: "Enter",
      bubbles: true,
      cancelable: true,
    });
    const printable = new KeyboardEvent("keydown", {
      key: "k",
      code: "KeyK",
      bubbles: true,
      cancelable: true,
    });

    act(() => {
      textarea.dispatchEvent(enter);
      textarea.dispatchEvent(printable);
    });

    expect(enter.defaultPrevented).toBe(false);
    expect(printable.defaultPrevented).toBe(false);
    expect(tauriCoreMocks.invoke).not.toHaveBeenCalledWith(
      "cmd_native_terminal_send_input",
      expect.anything(),
    );

    // The committed composition text is delivered exactly once by compositionend.
    act(() => {
      textarea.value = "안";
      textarea.dispatchEvent(
        new CompositionEvent("compositionend", { bubbles: true, data: "안" }),
      );
    });

    await waitFor(() => {
      expect(textSendsOf()).toEqual(["안"]);
    });
  });

  it("leaves a legacy keyCode 229 keydown on the focused sink to the IME", () => {
    const session = createSession("term-session-ime-legacy-sink");
    const { getByTestId } = render(
      <NativeTerminalPane sessionId="term-session-ime-legacy-sink" session={session} />,
    );
    const textarea = getByTestId("native-terminal-focus-sink") as HTMLTextAreaElement;
    textarea.focus();
    tauriCoreMocks.invoke.mockClear();

    // No composition tracked yet; legacy IME bridges signal the in-flight preedit with the
    // historical keyCode === 229 and isComposing === false.
    const legacyEnter = new KeyboardEvent("keydown", {
      key: "Enter",
      code: "Enter",
      keyCode: 229,
      bubbles: true,
      cancelable: true,
    });
    const legacyPrintable = new KeyboardEvent("keydown", {
      key: "a",
      code: "KeyA",
      keyCode: 229,
      bubbles: true,
      cancelable: true,
    });

    act(() => {
      textarea.dispatchEvent(legacyEnter);
      textarea.dispatchEvent(legacyPrintable);
    });

    expect(legacyEnter.defaultPrevented).toBe(false);
    expect(legacyPrintable.defaultPrevented).toBe(false);
    expect(tauriCoreMocks.invoke).not.toHaveBeenCalledWith(
      "cmd_native_terminal_send_input",
      expect.anything(),
    );
  });

  it("leaves IME-owned keydowns in the document fallback to the IME", () => {
    const session = createSession("term-session-ime-fallback");
    const { getByTestId } = render(
      <NativeTerminalPane sessionId="term-session-ime-fallback" session={session} />,
    );
    const textarea = getByTestId("native-terminal-focus-sink") as HTMLTextAreaElement;
    textarea.focus();
    (document.activeElement as HTMLElement)?.blur?.();
    expect(document.activeElement).toBe(document.body);
    tauriCoreMocks.invoke.mockClear();

    const legacyEnter = new KeyboardEvent("keydown", {
      key: "Enter",
      code: "Enter",
      keyCode: 229,
      bubbles: true,
      cancelable: true,
    });
    const composingPrintable = new KeyboardEvent("keydown", {
      key: "a",
      code: "KeyA",
      isComposing: true,
      bubbles: true,
      cancelable: true,
    });

    act(() => {
      document.dispatchEvent(legacyEnter);
      document.dispatchEvent(composingPrintable);
    });

    expect(legacyEnter.defaultPrevented).toBe(false);
    expect(composingPrintable.defaultPrevented).toBe(false);
    expect(tauriCoreMocks.invoke).not.toHaveBeenCalledWith(
      "cmd_native_terminal_send_input",
      expect.anything(),
    );
  });

  it("focuses the owning sink on a composition-starting IME keydown in the document fallback", async () => {
    const session = createSession("term-session-ime-fallback-focus");
    const { getByTestId } = await renderNative(<NativeTerminalPane sessionId="term-session-ime-fallback-focus" session={session} />);
    const textarea = getByTestId("native-terminal-focus-sink") as HTMLTextAreaElement;
    textarea.focus();
    (document.activeElement as HTMLElement)?.blur?.();
    expect(document.activeElement).toBe(document.body);
    tauriCoreMocks.invoke.mockClear();

    // keyCode 229 marks the IME grabbing the first keystroke before compositionstart fires; the
    // owning sink must receive focus so the composition lands there, without being forwarded.
    const start = new KeyboardEvent("keydown", {
      key: "a",
      code: "KeyA",
      keyCode: 229,
      bubbles: true,
      cancelable: true,
    });

    act(() => {
      document.dispatchEvent(start);
    });

    expect(start.defaultPrevented).toBe(false);
    expect(document.activeElement).toBe(textarea);
    expect(tauriCoreMocks.invoke).not.toHaveBeenCalledWith(
      "cmd_native_terminal_send_input",
      expect.anything(),
    );

    // The composition now runs on the focused sink and commits its syllable exactly once.
    act(() => {
      textarea.dispatchEvent(
        new CompositionEvent("compositionstart", { bubbles: true, data: "" }),
      );
      textarea.value = "가";
      textarea.dispatchEvent(
        new CompositionEvent("compositionend", { bubbles: true, data: "가" }),
      );
    });

    await waitFor(() => {
      expect(textSendsOf()).toEqual(["가"]);
    });
  });

  it("treats an AltGr text key with only the AltGraph modifier set as text input", () => {
    const session = createSession("term-session-altgraph-only");
    const { getByTestId } = render(
      <NativeTerminalPane sessionId="term-session-altgraph-only" session={session} />,
    );
    const textarea = getByTestId("native-terminal-focus-sink") as HTMLTextAreaElement;
    textarea.focus();
    tauriCoreMocks.invoke.mockClear();

    // AltGraph state is authoritative even when the platform reports altKey only (no ctrlKey).
    const altGr = new KeyboardEvent("keydown", {
      key: "@",
      code: "KeyQ",
      altKey: true,
      modifierAltGraph: true,
      bubbles: true,
      cancelable: true,
    } as KeyboardEventInit);

    act(() => {
      textarea.dispatchEvent(altGr);
    });

    expect(altGr.defaultPrevented).toBe(false);
    expect(keyEventSendsOf()).toHaveLength(0);

    act(() => {
      textarea.value = "@";
      textarea.dispatchEvent(new Event("input", { bubbles: true }));
    });

    expect(textSendsOf()).toEqual(["@"]);
  });

  it("treats an AltGr chord on the focused sink as text input, not a Ctrl+Alt shortcut", () => {
    const session = createSession("term-session-altgraph-sink");
    const { getByTestId } = render(
      <NativeTerminalPane sessionId="term-session-altgraph-sink" session={session} />,
    );
    const textarea = getByTestId("native-terminal-focus-sink") as HTMLTextAreaElement;
    textarea.focus();
    tauriCoreMocks.invoke.mockClear();

    // AltGr+Q => "@": ctrlKey and altKey are both set, but the real AltGraph modifier means this
    // is text, not a Ctrl+Alt chord. It must not be preventDefault'd or encoded as a key event.
    const altGr = new KeyboardEvent("keydown", {
      key: "@",
      code: "KeyQ",
      ctrlKey: true,
      altKey: true,
      modifierAltGraph: true,
      bubbles: true,
      cancelable: true,
    } as KeyboardEventInit);

    act(() => {
      textarea.dispatchEvent(altGr);
    });

    expect(altGr.defaultPrevented).toBe(false);
    expect(keyEventSendsOf()).toHaveLength(0);

    // The browser text-input path delivers "@" through the input event exactly once.
    act(() => {
      textarea.value = "@";
      textarea.dispatchEvent(new Event("input", { bubbles: true }));
    });

    expect(textSendsOf()).toEqual(["@"]);
  });

  it("treats an AltGr chord in the document fallback as text input and focuses the sink", async () => {
    const session = createSession("term-session-altgraph-fallback");
    const { getByTestId } = await renderNative(<NativeTerminalPane sessionId="term-session-altgraph-fallback" session={session} />);
    const textarea = getByTestId("native-terminal-focus-sink") as HTMLTextAreaElement;
    textarea.focus();
    (document.activeElement as HTMLElement)?.blur?.();
    expect(document.activeElement).toBe(document.body);
    tauriCoreMocks.invoke.mockClear();

    const altGr = new KeyboardEvent("keydown", {
      key: "@",
      code: "KeyQ",
      ctrlKey: true,
      altKey: true,
      modifierAltGraph: true,
      bubbles: true,
      cancelable: true,
    } as KeyboardEventInit);

    act(() => {
      document.dispatchEvent(altGr);
    });

    expect(altGr.defaultPrevented).toBe(false);
    expect(document.activeElement).toBe(textarea);
    expect(keyEventSendsOf()).toHaveLength(0);

    act(() => {
      textarea.value = "@";
      textarea.dispatchEvent(new Event("input", { bubbles: true }));
    });

    await waitFor(() => {
      expect(textSendsOf()).toEqual(["@"]);
    });
  });

  it("still forwards a genuine Ctrl+Alt chord when AltGraph is not active", () => {
    const session = createSession("term-session-plain-ctrlalt");
    const { getByTestId } = render(
      <NativeTerminalPane sessionId="term-session-plain-ctrlalt" session={session} />,
    );
    const textarea = getByTestId("native-terminal-focus-sink") as HTMLTextAreaElement;
    textarea.focus();
    tauriCoreMocks.invoke.mockClear();

    const chord = new KeyboardEvent("keydown", {
      key: "q",
      code: "KeyQ",
      ctrlKey: true,
      altKey: true,
      bubbles: true,
      cancelable: true,
    });

    act(() => {
      textarea.dispatchEvent(chord);
    });

    expect(chord.defaultPrevented).toBe(true);
    expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_native_terminal_send_input", {
      requestId: expect.stringMatching(/^req-/),
      sessionId: "term-session-plain-ctrlalt",
      input: {
        keyEvent: {
          key: "q",
          action: "Press",
          modifiers: {
            shift: false,
            ctrl: true,
            alt: true,
            superKey: false,
            capsLock: false,
            numLock: false,
          },
          utf8: null,
        },
      },
    });
  });

  it("includes terminal-host class name on container to allow global shortcut handlers to target terminal", () => {
    const session = createSession("term-session-1");
    const { getByTestId, rerender } = render(
      <NativeTerminalPane sessionId="term-session-1" session={session} />,
    );

    const container = getByTestId("native-terminal-pane");
    expect(container.classList.contains("terminal-host")).toBe(true);

    rerender(
      <NativeTerminalPane
        sessionId="term-session-1"
        session={session}
        className="custom-terminal-pane"
      />,
    );
    expect(container.classList.contains("terminal-host")).toBe(true);
    expect(container.classList.contains("custom-terminal-pane")).toBe(true);
  });

  it("does not forward keyboard events when default has already been prevented by global shortcuts", () => {
    const session = createSession("term-session-1");
    const { getByTestId } = render(<NativeTerminalPane sessionId="term-session-1" session={session} />);
    const textarea = getByTestId("native-terminal-focus-sink");
    tauriCoreMocks.invoke.mockClear();

    const shortcutEvent = new KeyboardEvent("keydown", {
      key: "t",
      metaKey: true,
      bubbles: true,
      cancelable: true,
    });
    shortcutEvent.preventDefault();

    act(() => {
      textarea.dispatchEvent(shortcutEvent);
    });

    expect(tauriCoreMocks.invoke).not.toHaveBeenCalledWith(
      "cmd_native_terminal_send_input",
      expect.anything(),
    );
  });

  it("does not forward split-pane shortcut key when default has been prevented", () => {
    const session = createSession("term-session-1");
    const { getByTestId } = render(<NativeTerminalPane sessionId="term-session-1" session={session} />);
    const textarea = getByTestId("native-terminal-focus-sink");
    tauriCoreMocks.invoke.mockClear();

    const splitEvent = new KeyboardEvent("keydown", {
      key: "d",
      metaKey: true,
      bubbles: true,
      cancelable: true,
    });
    splitEvent.preventDefault();

    act(() => {
      textarea.dispatchEvent(splitEvent);
    });

    expect(tauriCoreMocks.invoke).not.toHaveBeenCalledWith(
      "cmd_native_terminal_send_input",
      expect.anything(),
    );
  });

  it("integrates with useShortcuts: New Tab and Split shortcuts trigger app handlers without leaking to native input", () => {
    const onNewTerminal = vi.fn();
    const onSplitRight = vi.fn();

    function TestAppWithShortcuts() {
      useShortcuts(
        {
          "tab.newTerminal": onNewTerminal,
          "terminal.splitRight": onSplitRight,
        },
        { isMac: true },
      );

      return <NativeTerminalPane sessionId="term-session-1" session={createSession("term-session-1")} />;
    }

    const { getByTestId } = render(<TestAppWithShortcuts />);
    const textarea = getByTestId("native-terminal-focus-sink");
    tauriCoreMocks.invoke.mockClear();

    // Trigger Cmd+T (New Tab shortcut)
    act(() => {
      textarea.dispatchEvent(
        new KeyboardEvent("keydown", {
          key: "t",
          code: "KeyT",
          metaKey: true,
          bubbles: true,
          cancelable: true,
        }),
      );
    });

    expect(onNewTerminal).toHaveBeenCalledTimes(1);
    expect(tauriCoreMocks.invoke).not.toHaveBeenCalledWith(
      "cmd_native_terminal_send_input",
      expect.anything(),
    );

    // Trigger Cmd+D (Split right shortcut)
    act(() => {
      textarea.dispatchEvent(
        new KeyboardEvent("keydown", {
          key: "d",
          code: "KeyD",
          metaKey: true,
          bubbles: true,
          cancelable: true,
        }),
      );
    });

    expect(onSplitRight).toHaveBeenCalledTimes(1);
    expect(tauriCoreMocks.invoke).not.toHaveBeenCalledWith(
      "cmd_native_terminal_send_input",
      expect.anything(),
    );
  });

  it("yields document keystrokes and paste to a surface that owns input", async () => {
    const session = createSession("term-session-rd-owner", "daemon-rd-owner");
    const { getByTestId } = await renderNative(
      <NativeTerminalPane sessionId="term-session-rd-owner" session={session} />,
    );
    const sink = getByTestId("native-terminal-focus-sink");
    act(() => {
      sink.focus();
      sink.blur();
    });
    expect(document.activeElement).toBe(document.body);
    // The Remote Desktop canvas marks itself here while it is on screen: the key the user
    // typed belongs to the remote host and must never also reach this pane's local PTY.
    const inputOwner = document.createElement("div");
    inputOwner.dataset.nativeTerminalInputOwner = "true";
    onTestFinished(() => inputOwner.remove());
    await act(async () => {
      document.body.appendChild(inputOwner);
    });
    expect(nativeTerminalEventMocks.pasteListeners).toHaveLength(0);
    expect(nativeTerminalEventMocks.copyOrInterruptListeners).toHaveLength(0);
    tauriCoreMocks.invoke.mockClear();

    const keyDown = new KeyboardEvent("keydown", {
      key: "x",
      code: "KeyX",
      bubbles: true,
      cancelable: true,
    });
    const pasteEvent = new Event("paste", { bubbles: true, cancelable: true });
    Object.defineProperty(pasteEvent, "clipboardData", {
      value: { getData: () => "remote paste" },
    });
    act(() => {
      document.body.dispatchEvent(keyDown);
      document.body.dispatchEvent(pasteEvent);
    });

    expect(keyDown.defaultPrevented).toBe(false);
    expect(pasteEvent.defaultPrevented).toBe(false);
    expect(document.activeElement).toBe(document.body);
    expect(tauriCoreMocks.invoke).not.toHaveBeenCalledWith(
      "cmd_native_terminal_send_input",
      expect.anything(),
    );
    expect(tauriCoreMocks.invoke).not.toHaveBeenCalledWith(
      "cmd_native_terminal_paste",
      expect.anything(),
    );
  });

  it("resumes document keystroke routing once the owning surface releases input", async () => {
    const session = createSession("term-session-rd-release", "daemon-rd-release");
    await renderNative(
      <NativeTerminalPane sessionId="term-session-rd-release" session={session} />,
    );
    const inputOwner = document.createElement("div");
    inputOwner.dataset.nativeTerminalInputOwner = "true";
    onTestFinished(() => inputOwner.remove());
    await act(async () => {
      document.body.appendChild(inputOwner);
    });
    tauriCoreMocks.invoke.mockClear();

    act(() => {
      document.body.dispatchEvent(
        new KeyboardEvent("keydown", { key: "x", code: "KeyX", bubbles: true, cancelable: true }),
      );
    });
    expect(tauriCoreMocks.invoke).not.toHaveBeenCalledWith(
      "cmd_native_terminal_send_input",
      expect.anything(),
    );

    await act(async () => {
      inputOwner.remove();
    });
    await waitFor(() => expect(nativeTerminalEventMocks.pasteListeners).toHaveLength(1));

    act(() => {
      document.body.dispatchEvent(
        new KeyboardEvent("keydown", { key: "y", code: "KeyY", bubbles: true, cancelable: true }),
      );
    });
    await waitFor(() => {
      const sends = tauriCoreMocks.invoke.mock.calls.filter(
        ([command]) => command === "cmd_native_terminal_send_input",
      );
      expect(sends).toHaveLength(1);
      expect(sends[0]?.[1]).toMatchObject({
        sessionId: "daemon-rd-release",
        input: { text: "y" },
      });
    });
  });

  it("keeps focus on the surface that owns input instead of reclaiming it", async () => {
    const session = createSession("term-session-rd-hold", "daemon-rd-hold");
    const { getByTestId } = await renderNative(
      <NativeTerminalPane sessionId="term-session-rd-hold" session={session} active />,
    );
    const sink = getByTestId("native-terminal-focus-sink");
    expect(document.activeElement).toBe(sink);

    // The Remote Desktop canvas marks itself while it owns the keys.
    const inputOwner = document.createElement("div");
    inputOwner.dataset.nativeTerminalInputOwner = "true";
    onTestFinished(() => inputOwner.remove());
    await act(async () => { document.body.appendChild(inputOwner); });
    inputOwner.tabIndex = -1;
    act(() => { inputOwner.focus(); });
    expect(document.activeElement).toBe(inputOwner);

    // A window focus bounce is the classic focus thief: it must leave the owner alone.
    act(() => {
      window.dispatchEvent(new Event("focus"));
      window.dispatchEvent(new Event("ferryx:window-focused"));
    });
    await waitFor(() => expect(document.activeElement).toBe(inputOwner));

    // Typing into the surface must not reach this pane's PTY through the sink handlers.
    tauriCoreMocks.invoke.mockClear();
    act(() => {
      sink.dispatchEvent(new CompositionEvent("compositionend", { bubbles: true, data: "leak" }));
    });
    expect(tauriCoreMocks.invoke).not.toHaveBeenCalledWith(
      "cmd_native_terminal_send_input",
      expect.anything(),
    );

    // Releasing ownership lets the pane reclaim its own focus.
    await act(async () => { inputOwner.remove(); });
    await waitFor(() => expect(document.activeElement).toBe(sink));
  });
});

describe("active prop and pane focus event dispatch", () => {
  let restorePaneRect: () => void;

  beforeEach(() => {
    resetNativeTerminalPaneForTest();
    resetNativeTerminalLifecycleForTest();
    restorePaneRect = stubPaneRect();
    tauriCoreMocks.invoke.mockReset();
    tauriCoreMocks.invoke.mockResolvedValue(undefined);
    tauriCoreMocks.isTauri.mockReset();
    tauriCoreMocks.isTauri.mockReturnValue(true);
    resizeRecords.length = 0;
    vi.stubGlobal("ResizeObserver", MockResizeObserver);
  });

  afterEach(() => {
    restorePaneRect();
    cleanup();
    vi.unstubAllGlobals();
    resetNativeTerminalPaneForTest();
    resetNativeTerminalLifecycleForTest();
  });

  it("focuses the input sink and sends focus when active becomes true", async () => {
    const session = createSession("session-active-test", "backend-active-test");
    const { getByTestId, rerender } = await renderNative(<NativeTerminalPane sessionId="session-active-test" session={session} active={false} />);

    const sink = getByTestId("native-terminal-focus-sink");
    expect(document.activeElement).not.toBe(sink);

    rerender(
      <NativeTerminalPane sessionId="session-active-test" session={session} active={true} />,
    );

    expect(document.activeElement).toBe(sink);
    expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_native_terminal_set_focus", {
      sessionId: "backend-active-test",
      focused: true,
    });
  });

  it("sends focus false when active transitions to false", async () => {
    const session = createSession("session-active-false-test", "backend-active-false-test");
    const { rerender } = await renderNative(<NativeTerminalPane sessionId="session-active-false-test" session={session} active={true} />);

    tauriCoreMocks.invoke.mockClear();

    rerender(
      <NativeTerminalPane sessionId="session-active-false-test" session={session} active={false} />,
    );

    expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_native_terminal_set_focus", {
      sessionId: "backend-active-false-test",
      focused: false,
    });
  });

  it("claims window keydown and forwards input to the active pane when document.activeElement is document.body", async () => {
    const session = createSession("session-claim-test", "backend-claim-test");
    await renderNative(<NativeTerminalPane sessionId="session-claim-test" session={session} active={true} />);

    tauriCoreMocks.invoke.mockClear();
    tauriCoreMocks.invoke.mockResolvedValue(undefined);

    (document.activeElement as HTMLElement)?.blur?.();
    expect(document.activeElement).toBe(document.body);

    act(() => {
      document.dispatchEvent(
        new KeyboardEvent("keydown", {
          key: "a",
          bubbles: true,
          cancelable: true,
        }),
      );
    });

    await waitFor(() => {
      expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_native_terminal_send_input", {
        requestId: expect.stringMatching(/^req-/),
        sessionId: "backend-claim-test",
        input: { text: "a" },
      });
    });
  });

  it("does not claim fallback keydown when active is false even if hovered", async () => {
    const session = createSession("session-inactive-test", "backend-inactive-test");
    await renderNative(<NativeTerminalPane sessionId="session-inactive-test" session={session} active={false} />);

    tauriCoreMocks.invoke.mockClear();
    tauriCoreMocks.invoke.mockResolvedValue(undefined);

    (document.activeElement as HTMLElement)?.blur?.();
    expect(document.activeElement).toBe(document.body);

    act(() => {
      document.dispatchEvent(
        new KeyboardEvent("keydown", {
          key: "z",
          bubbles: true,
          cancelable: true,
        }),
      );
    });

    expect(tauriCoreMocks.invoke).not.toHaveBeenCalledWith("cmd_native_terminal_send_input", {
      requestId: expect.stringMatching(/^req-/),
      sessionId: "backend-inactive-test",
      input: { text: "z" },
    });
  });
});

describe("NativeTerminalPane daemon and session identity mapping", () => {
  let restorePaneRect: () => void;
  beforeEach(() => {
    resetNativeTerminalPaneForTest();
    resetNativeTerminalLifecycleForTest();
    restorePaneRect = stubPaneRect();
    tauriCoreMocks.invoke.mockReset();
    tauriCoreMocks.invoke.mockResolvedValue(undefined);
    tauriCoreMocks.isTauri.mockReset();
    tauriCoreMocks.isTauri.mockReturnValue(true);
    resizeRecords.length = 0;
    vi.stubGlobal("ResizeObserver", MockResizeObserver);
  });

  afterEach(() => {
    restorePaneRect();
    cleanup();
    vi.unstubAllGlobals();
  });

  afterEach(() => {
    resetNativeTerminalPaneForTest();
    resetNativeTerminalLifecycleForTest();
  });

  async function withMacHost<T>(fn: () => T | Promise<T>): Promise<T> {
    const originalPlatform = navigator.platform;
    const originalUserAgent = navigator.userAgent;
    const originalProcessPlatform = process.platform;
    try {
      Object.defineProperty(process, "platform", {
        value: "darwin",
        configurable: true,
      });
      Object.defineProperty(navigator, "platform", {
        value: "MacIntel",
        configurable: true,
      });
      Object.defineProperty(navigator, "userAgent", {
        value: "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15",
        configurable: true,
      });
      return await fn();
    } finally {
      Object.defineProperty(process, "platform", {
        value: originalProcessPlatform,
        configurable: true,
      });
      Object.defineProperty(navigator, "platform", {
        value: originalPlatform,
        configurable: true,
      });
      Object.defineProperty(navigator, "userAgent", {
        value: originalUserAgent,
        configurable: true,
      });
    }
  }

  it("routes attach, bounds, focus, input, and detach to backendSessionId when id and backendSessionId intentionally differ", async () => {
    const frontendId = "frontend-pane-leaf-abc";
    const daemonSessionId = "daemon-pty-xyz-999";
    const session = createSession(frontendId, daemonSessionId);

    const { getByTestId, unmount } = await renderNative(<NativeTerminalPane sessionId={frontendId} session={session} />);

    // 1. Native attach must use backendSessionId
    expect(tauriCoreMocks.invoke).toHaveBeenCalledWith(
      "cmd_native_terminal_attach",
      expect.objectContaining({
        sessionId: daemonSessionId,
      }),
    );
    expect(tauriCoreMocks.invoke).not.toHaveBeenCalledWith(
      "cmd_native_terminal_attach",
      expect.objectContaining({
        sessionId: frontendId,
      }),
    );

    // 2. Native bounds must use backendSessionId
    await waitFor(() => {
      expect(tauriCoreMocks.invoke).toHaveBeenCalledWith(
        "cmd_native_terminal_set_bounds",
        expect.objectContaining({
          sessionId: daemonSessionId,
        }),
      );
    });
    expect(tauriCoreMocks.invoke).not.toHaveBeenCalledWith(
      "cmd_native_terminal_set_bounds",
      expect.objectContaining({
        sessionId: frontendId,
      }),
    );

    // 3. Native focus must use backendSessionId
    const textarea = getByTestId("native-terminal-focus-sink") as HTMLTextAreaElement;
    act(() => {
      textarea.dispatchEvent(new FocusEvent("focusin", { bubbles: true }));
    });
    expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_native_terminal_set_focus", {
      sessionId: daemonSessionId,
      focused: true,
    });
    expect(tauriCoreMocks.invoke).not.toHaveBeenCalledWith("cmd_native_terminal_set_focus", {
      sessionId: frontendId,
      focused: true,
    });

    // 4. Native input must use backendSessionId
    act(() => {
      textarea.value = "echo hi\n";
      textarea.dispatchEvent(new Event("input", { bubbles: true }));
    });
    expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_native_terminal_send_input", {
      requestId: expect.stringMatching(/^req-/),
      sessionId: daemonSessionId,
      input: { text: "echo hi\n" },
    });
    expect(tauriCoreMocks.invoke).not.toHaveBeenCalledWith(
      "cmd_native_terminal_send_input",
      expect.objectContaining({
        sessionId: frontendId,
      }),
    );

    // 5. Native detach must use backendSessionId
    unmount();
    await waitFor(() => {
      expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_native_terminal_detach", {
        attachTuple: expectedNativeBinding(daemonSessionId),
        sessionId: daemonSessionId,
      });
    });
    expect(tauriCoreMocks.invoke).not.toHaveBeenCalledWith("cmd_native_terminal_detach", {
        attachTuple: expectedNativeBinding(daemonSessionId),
      sessionId: frontendId,
    });
  });

  // 29e60760 requires a persisted session identity before a native surface may attach.
  it("refuses attachment when callers supply no durable session identity", async () => {
    const error = vi.spyOn(console, "error").mockImplementation(() => undefined);
    vi.useFakeTimers();
    try {
      const view = await renderNative(<NativeTerminalPane sessionId="legacy-caller-supplied-id" />);
      await act(async () => { await vi.advanceTimersByTimeAsync(750); });
      expect(view.getByRole("alert")).toHaveTextContent("Failed to attach native terminal");
      expect(tauriCoreMocks.invoke.mock.calls.filter(([command]) => command === "cmd_native_terminal_attach")).toHaveLength(0);
      expect(error).toHaveBeenCalled();
    } finally {
      vi.useRealTimers();
      error.mockRestore();
    }
  });

  it("makes no attach, focus, or input IPC calls when session has null backendSessionId, then attaches once upon receiving backendSessionId", async () => {
    const frontendId = "frontend-pane-1";
    const sessionWithoutBackend = createSession(frontendId, null);

    const { getByTestId, rerender } = await renderNative(<NativeTerminalPane sessionId={frontendId} session={sessionWithoutBackend} />);

    // 1. Native attach and bounds must NOT be called when backendSessionId is null
    expect(tauriCoreMocks.invoke).not.toHaveBeenCalledWith("cmd_native_terminal_attach", expect.anything());
    expect(tauriCoreMocks.invoke).not.toHaveBeenCalledWith("cmd_native_terminal_set_bounds", expect.anything());

    // 2. Native focus must NOT be sent when backendSessionId is null
    const textarea = getByTestId("native-terminal-focus-sink") as HTMLTextAreaElement;
    act(() => {
      textarea.focus();
    });
    expect(tauriCoreMocks.invoke).not.toHaveBeenCalledWith("cmd_native_terminal_set_focus", expect.anything());

    // 3. Native input must NOT be sent when backendSessionId is null
    act(() => {
      textarea.value = "echo hi\n";
      textarea.dispatchEvent(new Event("input", { bubbles: true }));
    });
    expect(tauriCoreMocks.invoke).not.toHaveBeenCalledWith("cmd_native_terminal_send_input", expect.anything());

    expect(tauriCoreMocks.invoke).not.toHaveBeenCalled();

    // 4. Rerender with rebound backendSessionId from daemon recovery
    const reboundSession = { ...sessionWithoutBackend, backendSessionId: "daemon-pty-fresh-123" };
    await act(async () => { rerender(<NativeTerminalPane sessionId={frontendId} session={reboundSession} />); });

    // Now it attaches exactly once with the rebound daemon ID, never with frontendId
    expect(tauriCoreMocks.invoke).toHaveBeenCalledWith(
      "cmd_native_terminal_attach",
      expect.objectContaining({
        sessionId: "daemon-pty-fresh-123",
      }),
    );
    const attachCalls = tauriCoreMocks.invoke.mock.calls.filter(
      ([cmd]) => cmd === "cmd_native_terminal_attach",
    );
    expect(attachCalls).toHaveLength(1);
    expect(tauriCoreMocks.invoke).not.toHaveBeenCalledWith(
      "cmd_native_terminal_attach",
      expect.objectContaining({
        sessionId: frontendId,
      }),
    );

    act(() => {
      textarea.focus();
    });

    await waitFor(() => {
      expect(document.activeElement).toBe(textarea);
      expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_native_terminal_set_focus", {
        sessionId: "daemon-pty-fresh-123",
        focused: true,
      });
    });

    tauriCoreMocks.invoke.mockClear();
    act(() => {
      textarea.value = "resumed input";
      textarea.dispatchEvent(new Event("input", { bubbles: true }));
    });
    expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_native_terminal_send_input", {
      requestId: expect.stringMatching(/^req-/),
      sessionId: "daemon-pty-fresh-123",
      input: { text: "resumed input" },
    });
  });

  it("focuses and routes input only to the pane receiving a reconnect binding", async () => {
    const leftCold = createSession("frontend-left", null);
    const rightLive = createSession("frontend-right", "backend-right");
    const { getAllByTestId, rerender } = await renderNative(<div>
        <NativeTerminalPane sessionId={leftCold.id} session={leftCold} />
        <NativeTerminalPane sessionId={rightLive.id} session={rightLive} />
      </div>);
    const [leftInput, rightInput] = getAllByTestId("native-terminal-focus-sink") as HTMLTextAreaElement[];
    rightInput.focus();
    tauriCoreMocks.invoke.mockClear();

    let resolveAttach: () => void = () => {};
    const attachDeferred = new Promise<void>((resolve) => {
      resolveAttach = resolve;
    });
    tauriCoreMocks.invoke.mockImplementation(async (command, args) => {
      if (command === "cmd_native_terminal_attach" && args?.sessionId === "backend-resumed-left") {
        await attachDeferred;
      }
      return undefined;
    });

    rerender(
      <div>
        <NativeTerminalPane
          sessionId={leftCold.id}
          session={{ ...leftCold, backendSessionId: "backend-resumed-left" }}
        />
        <NativeTerminalPane sessionId={rightLive.id} session={rightLive} />
      </div>,
    );

    // Release deferred attach and wait for exact attach completion (signaled by set_bounds)
    await act(async () => {
      resolveAttach();
    });
    await waitFor(() => {
      expect(tauriCoreMocks.invoke).toHaveBeenCalledWith(
        "cmd_native_terminal_set_bounds",
        expect.objectContaining({ sessionId: "backend-resumed-left" }),
      );
    });

    // Rebind must not steal focus from the user's currently focused element
    expect(document.activeElement).toBe(rightInput);
    expect(tauriCoreMocks.invoke.mock.calls.filter(
      ([command, args]) => command === "cmd_native_terminal_attach" && args?.sessionId === "backend-resumed-left",
    )).toHaveLength(1);
    expect(tauriCoreMocks.invoke).not.toHaveBeenCalledWith("cmd_native_terminal_detach", {
        attachTuple: expectedNativeBinding("backend-right"),
      sessionId: "backend-right",
    });

    leftInput.focus();
    tauriCoreMocks.invoke.mockClear();
    tauriCoreMocks.invoke.mockImplementation(async () => undefined);
    act(() => {
      leftInput.value = "left only";
      leftInput.dispatchEvent(new Event("input", { bubbles: true }));
    });
    expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_native_terminal_send_input", {
      requestId: expect.stringMatching(/^req-/),
      sessionId: "backend-resumed-left",
      input: { text: "left only" },
    });
    expect(tauriCoreMocks.invoke).not.toHaveBeenCalledWith(
      "cmd_native_terminal_send_input",
      expect.objectContaining({ sessionId: "backend-right" }),
    );
  });

  it("preserves non-terminal button focus when a background pane receives a reconnect binding", async () => {
    const leftCold = createSession("frontend-left-btn", null);
    const rightLive = createSession("frontend-right-btn", "backend-right-btn");

    const toolbarButton = document.createElement("button");
    document.body.appendChild(toolbarButton);
    toolbarButton.focus();
    expect(document.activeElement).toBe(toolbarButton);

    const { rerender } = await renderNative(<div>
        <NativeTerminalPane sessionId={leftCold.id} session={leftCold} />
        <NativeTerminalPane sessionId={rightLive.id} session={rightLive} />
      </div>);

    toolbarButton.focus();
    tauriCoreMocks.invoke.mockClear();

    let resolveAttach: () => void = () => {};
    const attachDeferred = new Promise<void>((resolve) => {
      resolveAttach = resolve;
    });
    tauriCoreMocks.invoke.mockImplementation(async (command, args) => {
      if (command === "cmd_native_terminal_attach" && args?.sessionId === "backend-resumed-left-btn") {
        await attachDeferred;
      }
      return undefined;
    });

    rerender(
      <div>
        <NativeTerminalPane
          sessionId={leftCold.id}
          session={{ ...leftCold, backendSessionId: "backend-resumed-left-btn" }}
        />
        <NativeTerminalPane sessionId={rightLive.id} session={rightLive} />
      </div>,
    );

    // Release deferred attach and wait for exact attach completion (signaled by set_bounds)
    await act(async () => {
      resolveAttach();
    });
    await waitFor(() => {
      expect(tauriCoreMocks.invoke).toHaveBeenCalledWith(
        "cmd_native_terminal_set_bounds",
        expect.objectContaining({ sessionId: "backend-resumed-left-btn" }),
      );
    });

    // Toolbar button stays in the DOM through attach completion and its focus is preserved
    expect(document.activeElement).toBe(toolbarButton);
    toolbarButton.remove();
    tauriCoreMocks.invoke.mockImplementation(async () => undefined);
  });

  it("resets daemon replay before a reconnect result is bound", async () => {
    const coldSession = {
      ...createSession("frontend-replay-reset", null),
      daemonEpoch: "epoch-old",
      lastOutputSequence: "901",
    };
    tauriCoreMocks.invoke.mockResolvedValue({
      sessionId: "backend-resumed-1",
      daemonEpoch: "epoch-new",
      history: "",
      historyStartSequence: null,
      historyEndSequence: null,
      gap: false,
    });

    const ensureStarted = vi.spyOn(terminalEventBus, "ensureStarted").mockResolvedValue();
    try {
      await attachNativeTerminalRebind(
        {
          sessionId: "backend-resumed-1",
          daemonEpoch: "epoch-new",
          session: {
            sessionId: "backend-resumed-1",
            workspaceId: "ws-main",
            worktree: coldSession.worktree,
            cwd: coldSession.cwd,
            cols: 80,
            rows: 24,
            running: true,
            incarnation: "incarnation-new",
          },
        },
        coldSession,
      );
    } finally {
      ensureStarted.mockRestore();
    }

    // `cmd_terminal_attach` refuses a tuple-less attach with UNSUPPORTED_CAPABILITY for a backend the
    // native host has not bound yet, so the rebind must carry the new backend's seven-field binding.
    expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_terminal_attach", {
      sessionId: "backend-resumed-1",
      afterSequence: null,
      attachTuple: {
        backendSessionId: "backend-resumed-1",
        incarnation: "incarnation-new",
        daemonEpoch: "epoch-new",
        frontendSessionId: coldSession.id,
        paneIdentity: coldSession.id,
        bindingKey: "backend-resumed-1:epoch-new:0::incarnation-new",
        attemptGeneration: 1,
      },
    });
  });

  it("does not detach a replacement owner when the rebound pane reparents in the same turn", async () => {
    const rebound = createSession("frontend-reparent", "backend-resumed-reparent");
    const first = await renderNative(<NativeTerminalPane sessionId={rebound.id} session={rebound} />);
    await waitFor(() => {
      expect(tauriCoreMocks.invoke).toHaveBeenCalledWith(
        "cmd_native_terminal_attach",
        expect.objectContaining({ sessionId: rebound.backendSessionId }),
      );
    });
    tauriCoreMocks.invoke.mockClear();

    act(() => {
      first.unmount();
      render(<NativeTerminalPane sessionId={rebound.id} session={rebound} />);
    });
    await act(async () => {
      await Promise.resolve();
    });

    expect(tauriCoreMocks.invoke).not.toHaveBeenCalledWith("cmd_native_terminal_detach", {
        attachTuple: expectedNativeBinding(rebound.backendSessionId),
      sessionId: rebound.backendSessionId,
    });
  });

  it("retries mount attach on rejection with exponential backoff and attaches on eventual success", async () => {
    vi.useFakeTimers();
    try {
      const session = createSession("retry-mount-session");
      let attachCount = 0;
      tauriCoreMocks.invoke.mockImplementation(async (cmd: string) => {
        if (cmd === "cmd_native_terminal_attach") {
          attachCount++;
          if (attachCount < 3) {
            throw new Error("mount attach failed");
          }
          return undefined;
        }
        return undefined;
      });

      const { queryByRole } = await renderNative(<NativeTerminalPane sessionId="retry-mount-session" session={session} />);

      // Initial attempt (attempt 1)
      await act(async () => {
        await Promise.resolve();
      });
      expect(attachCount).toBe(1);

      // Backoff 1: 250ms -> attempt 2
      await act(async () => {
        await vi.advanceTimersByTimeAsync(250);
      });
      expect(attachCount).toBe(2);

      // Backoff 2: 500ms -> attempt 3 (succeeds)
      await act(async () => {
        await vi.advanceTimersByTimeAsync(500);
      });
      expect(attachCount).toBe(3);

      // Verify no further retries once attached
      await act(async () => {
        await vi.advanceTimersByTimeAsync(5000);
      });
      expect(attachCount).toBe(3);
      expect(queryByRole("alert")).not.toBeInTheDocument();
    } finally {
      vi.useRealTimers();
    }
  });

  it.each(["Previous match", "Next match", "Close search"])(
    "leaves docked search %s keyboard events with the DOM without releasing the surface",
    async (label) => {
      vi.spyOn(shortcutsModule, "isMacShortcutPlatform").mockReturnValue(false);
      const session = createSession("term-search-button");
      const onClose = vi.fn();
      const onFocusTerminal = vi.fn();
      const { getByRole, getByTestId, rerender } = await renderNative(
        <><NativeTerminalPane sessionId={session.id} session={session} active />
          <TerminalSearchOverlay docked sessionId={session.id} onClose={onClose}
            onFocusTerminal={onFocusTerminal} /></>,
      );
      tauriCoreMocks.invoke.mockImplementation(async (command) => command === "cmd_native_terminal_search"
        ? { matches: [{ row: 2, startCol: 0, endCol: 1 }, { row: 4, startCol: 0, endCol: 1 }], totalMatches: 2 }
        : undefined);
      fireEvent.change(getByTestId("terminal-search-input"), { target: { value: "needle" } });
      await waitFor(() => expect(getByRole("search")).toHaveTextContent("1/2"));
      fireEvent.click(getByRole("button", { name: "Next match" }));
      expect(getByRole("search")).toHaveTextContent("2/2");
      fireEvent.click(getByRole("button", { name: "Previous match" }));
      expect(getByRole("search")).toHaveTextContent("1/2");
      const button = getByRole("button", { name: label });
      tauriCoreMocks.invoke.mockClear();
      for (const [key, shiftKey] of [["Enter", false], [" ", false], ["Tab", false], ["Tab", true]] as const) {
        act(() => button.focus());
        const event = new KeyboardEvent("keydown", { key, shiftKey, bubbles: true, cancelable: true });
        await act(async () => { button.dispatchEvent(event); });
        expect(event.defaultPrevented).toBe(false);
        expect(button).toHaveFocus();
      }
      expect(tauriCoreMocks.invoke.mock.calls.filter(([cmd]) =>
        cmd === "cmd_native_terminal_send_input" ||
        cmd === "cmd_native_terminal_detach")).toEqual([]);
      await act(async () => { fireEvent.keyDown(button, { key: "Escape" }); });
      expect(onClose).toHaveBeenCalledTimes(1);
      expect(onFocusTerminal).toHaveBeenCalledTimes(1);
      await act(async () => { fireEvent.click(getByRole("button", { name: "Close search" })); });
      expect(onClose).toHaveBeenCalledTimes(2);
      expect(onFocusTerminal).toHaveBeenCalledTimes(2);
      expect(tauriCoreMocks.invoke.mock.calls.filter(([cmd]) => cmd === "cmd_native_terminal_send_input")).toEqual([]);
      await act(async () => rerender(<NativeTerminalPane sessionId={session.id} session={session} active />));
      const input = getByTestId("native-terminal-focus-sink");
      act(() => input.focus());
      fireEvent.keyDown(input, { key: "x" });
      await waitFor(() => expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_native_terminal_send_input", {
        requestId: expect.any(String), sessionId: session.id, input: { text: "x" },
      }));
      expect(tauriCoreMocks.invoke.mock.calls.filter(([cmd]) =>
        cmd === "cmd_native_terminal_detach" || cmd === "cmd_native_terminal_attach")).toEqual([]);
    },
  );

  it("redirects printable keydown fallback when activeElement is document.body", async () => {
    const session = createSession("term-session-capture-fallback");
    await renderNative(<NativeTerminalPane sessionId="term-session-capture-fallback" session={session} />);

    tauriCoreMocks.invoke.mockClear();
    tauriCoreMocks.invoke.mockResolvedValue(undefined);

    (document.activeElement as HTMLElement)?.blur?.();
    expect(document.activeElement).toBe(document.body);

    act(() => {
      document.dispatchEvent(
        new KeyboardEvent("keydown", {
          key: "a",
          bubbles: true,
          cancelable: true,
        }),
      );
    });

    await waitFor(() => {
      expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_native_terminal_send_input", {
        requestId: expect.stringMatching(/^req-/),
        sessionId: "term-session-capture-fallback",
        input: { text: "a" },
      });
    });
  });

  it("does not let an inactive last-focused pane steal body keydowns", async () => {
    resetNativeTerminalPaneForTest();
    const sessionId = "term-session-last-focused";
    const backendSessionId = "backend-last-focused";
    const session = createSession(sessionId, backendSessionId);
    await renderNative(<NativeTerminalPane sessionId={sessionId} session={session} active={false} />);

    await waitFor(() => {
      expect(nativeTerminalEventMocks.focusListeners.length).toBeGreaterThan(0);
    });

    tauriCoreMocks.invoke.mockClear();
    tauriCoreMocks.invoke.mockResolvedValue(undefined);

    act(() => {
      for (const listener of nativeTerminalEventMocks.focusListeners) {
        listener(backendSessionId);
      }
    });

    (document.activeElement as HTMLElement)?.blur?.();
    expect(document.activeElement).toBe(document.body);

    act(() => {
      document.body.dispatchEvent(
        new globalThis.KeyboardEvent("keydown", {
          key: "a",
          bubbles: true,
          cancelable: true,
        }),
      );
    });

    // The store-derived `active` prop must keep deciding body-targeted keydowns even when this
    // pane was the last natively focused terminal (mixed terminal+browser splits).
    expect(tauriCoreMocks.invoke).not.toHaveBeenCalledWith("cmd_native_terminal_send_input", {
      requestId: expect.stringMatching(/^req-/),
      sessionId: backendSessionId,
      input: { text: "a" },
    });
  });

  it("forwards Enter through the keydown fallback when activeElement is document.body", async () => {
    const session = createSession("term-session-fallback-enter");
    await renderNative(<NativeTerminalPane sessionId="term-session-fallback-enter" session={session} />);

    tauriCoreMocks.invoke.mockClear();
    tauriCoreMocks.invoke.mockResolvedValue(undefined);

    (document.activeElement as HTMLElement)?.blur?.();
    expect(document.activeElement).toBe(document.body);

    act(() => {
      document.dispatchEvent(
        new KeyboardEvent("keydown", { key: "Enter", bubbles: true, cancelable: true }),
      );
    });

    await waitFor(() => {
      const sent = tauriCoreMocks.invoke.mock.calls.some(
        ([cmd, args]) =>
          cmd === "cmd_native_terminal_send_input" &&
          (args as { input?: { keyEvent?: { key?: string } } })?.input?.keyEvent?.key === "Enter",
      );
      expect(sent).toBe(true);
    });
  });

  it("forwards Ctrl+C through the keydown fallback when activeElement is document.body", async () => {
    const session = createSession("term-session-fallback-ctrlc");
    await renderNative(<NativeTerminalPane sessionId="term-session-fallback-ctrlc" session={session} />);

    tauriCoreMocks.invoke.mockClear();
    tauriCoreMocks.invoke.mockResolvedValue(undefined);

    (document.activeElement as HTMLElement)?.blur?.();
    expect(document.activeElement).toBe(document.body);

    act(() => {
      document.dispatchEvent(
        new KeyboardEvent("keydown", {
          key: "c",
          ctrlKey: true,
          bubbles: true,
          cancelable: true,
        }),
      );
    });

    await waitFor(() => {
      const sent = tauriCoreMocks.invoke.mock.calls.some(([cmd, args]) => {
        const keyEvent = (args as { input?: { keyEvent?: { key?: string; modifiers?: { ctrl?: boolean } } } })
          ?.input?.keyEvent;
        return (
          cmd === "cmd_native_terminal_send_input" &&
          keyEvent?.key === "c" &&
          keyEvent?.modifiers?.ctrl === true
        );
      });
      expect(sent).toBe(true);
    });
  });

  it("delivers a fallback Enter to exactly one pane when two split panes are mounted", async () => {
    const left = createSession("split-pane-left");
    const right = createSession("split-pane-right");
    await renderNative(<>
        <NativeTerminalPane sessionId="split-pane-left" session={left} />
        <NativeTerminalPane sessionId="split-pane-right" session={right} />
      </>);

    tauriCoreMocks.invoke.mockClear();
    tauriCoreMocks.invoke.mockResolvedValue(undefined);

    (document.activeElement as HTMLElement)?.blur?.();
    expect(document.activeElement).toBe(document.body);

    act(() => {
      document.dispatchEvent(
        new KeyboardEvent("keydown", { key: "Enter", bubbles: true, cancelable: true }),
      );
    });

    await waitFor(() => {
      const sends = tauriCoreMocks.invoke.mock.calls.filter(
        ([cmd]) => cmd === "cmd_native_terminal_send_input",
      );
      expect(sends.length).toBeGreaterThan(0);
    });

    // preventDefault() by the first capture listener must suppress every sibling pane, otherwise
    // one Enter would be delivered to every visible split pane at once.
    const sends = tauriCoreMocks.invoke.mock.calls.filter(
      ([cmd]) => cmd === "cmd_native_terminal_send_input",
    );
    expect(sends).toHaveLength(1);
  });

  it("routes a keystroke to the swapped-in session after a workspace switch, never the outgoing one", async () => {
    const outgoing = createSession("switch-session-outgoing");
    const { rerender } = await renderNative(<NativeTerminalPane sessionId="switch-session-outgoing" session={outgoing} />);
    await waitFor(() => {
      const attached = tauriCoreMocks.invoke.mock.calls.some(
        ([cmd, args]) =>
          cmd === "cmd_native_terminal_attach" &&
          JSON.stringify(args ?? {}).includes("switch-session-outgoing"),
      );
      expect(attached).toBe(true);
    });

    const incoming = createSession("switch-session-incoming");
    rerender(<NativeTerminalPane sessionId="switch-session-incoming" session={incoming} />);
    await waitFor(() => {
      const attached = tauriCoreMocks.invoke.mock.calls.some(
        ([cmd, args]) =>
          cmd === "cmd_native_terminal_attach" &&
          JSON.stringify(args ?? {}).includes("switch-session-incoming"),
      );
      expect(attached).toBe(true);
    });

    tauriCoreMocks.invoke.mockClear();
    (document.activeElement as HTMLElement)?.blur?.();

    act(() => {
      document.dispatchEvent(
        new KeyboardEvent("keydown", { key: "x", bubbles: true, cancelable: true }),
      );
    });

    await waitFor(() => {
      expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_native_terminal_send_input", {
        requestId: expect.stringMatching(/^req-/),
        sessionId: "switch-session-incoming",
        input: { text: "x" },
      });
    });

    expect(tauriCoreMocks.invoke).not.toHaveBeenCalledWith(
      "cmd_native_terminal_send_input",
      expect.objectContaining({ sessionId: "switch-session-outgoing" }),
    );
  });

  it("preserves native mouse-up focus after WebKit mouse-down handling moves focus to BODY", async () => {
    let deferredFocus: FrameRequestCallback | undefined;
    const requestFrame = vi
      .spyOn(window, "requestAnimationFrame")
      .mockImplementation((callback) => {
        deferredFocus = callback;
        return 1;
      });
    const cancelFrame = vi.spyOn(window, "cancelAnimationFrame").mockImplementation(() => undefined);
    const leftSession = createSession("native-focus-left", "daemon-native-focus-left");
    const rightSession = createSession("native-focus-right", "daemon-native-focus-right");
    const { getAllByTestId } = await renderNative(<>
        <NativeTerminalPane sessionId="native-focus-left" session={leftSession} />
        <NativeTerminalPane sessionId="native-focus-right" session={rightSession} />
      </>);
    const [leftSink, rightSink] = getAllByTestId("native-terminal-focus-sink");

    await waitFor(() => {
      expect(nativeTerminalEventMocks.focusListeners).toHaveLength(2);
    });
    leftSink.focus();
    expect(document.activeElement).toBe(leftSink);

    act(() => {
      leftSink.blur();
    });
    expect(document.activeElement).toBe(document.body);

    act(() => {
      for (const listener of nativeTerminalEventMocks.focusListeners) {
        listener("daemon-native-focus-right");
      }
    });
    expect(document.activeElement).toBe(rightSink);

    act(() => {
      deferredFocus?.(performance.now());
    });
    expect(document.activeElement).toBe(rightSink);
    requestFrame.mockRestore();
    cancelFrame.mockRestore();
  });

  it("lets immediate Hangul input start composition after a native pane switch", async () => {
    const session = createSession("native-ime-switch", "daemon-native-ime-switch");
    const { getByTestId } = await renderNative(<NativeTerminalPane sessionId="native-ime-switch" session={session} />);
    const sink = getByTestId("native-terminal-focus-sink") as HTMLTextAreaElement;
    await waitFor(() => {
      expect(nativeTerminalEventMocks.focusListeners).toHaveLength(1);
    });

    act(() => {
      sink.blur();
      for (const listener of nativeTerminalEventMocks.focusListeners) {
        listener("daemon-native-ime-switch");
      }
    });
    tauriCoreMocks.invoke.mockClear();

    act(() => {
      document.dispatchEvent(
        new KeyboardEvent("keydown", {
          key: "ㄱ",
          code: "KeyR",
          bubbles: true,
          cancelable: true,
        }),
      );
    });

    expect(document.activeElement).toBe(sink);
    expect(tauriCoreMocks.invoke).not.toHaveBeenCalledWith(
      "cmd_native_terminal_send_input",
      expect.anything(),
    );

    act(() => {
      fireEvent.compositionStart(sink);
      sink.value = "가";
      fireEvent.compositionEnd(sink, { data: "가" });
    });

    await waitFor(() => {
      expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_native_terminal_send_input", {
        requestId: expect.stringMatching(/^req-/),
        sessionId: "daemon-native-ime-switch",
        input: { text: "가" },
      });
    });
  });

  it("forwards plain Ctrl+C with no activity prop as key 'c' with ctrl true", async () => {
    const session = createSession("term-session-plain-ctrlc");
    const { getByTestId } = await renderNative(<NativeTerminalPane sessionId="term-session-plain-ctrlc" session={session} />);
    const textarea = getByTestId("native-terminal-focus-sink");
    tauriCoreMocks.invoke.mockClear();

    const ctrlCEvent = new KeyboardEvent("keydown", {
      key: "c",
      code: "KeyC",
      ctrlKey: true,
      bubbles: true,
      cancelable: true,
    });
    act(() => {
      textarea.dispatchEvent(ctrlCEvent);
    });

    expect(ctrlCEvent.defaultPrevented).toBe(true);
    await waitFor(() => {
      expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_native_terminal_send_input", {
        requestId: expect.stringMatching(/^req-/),
        sessionId: "term-session-plain-ctrlc",
        input: {
          keyEvent: {
            key: "c",
            action: "Press",
            modifiers: {
              shift: false,
              ctrl: true,
              alt: false,
              superKey: false,
              capsLock: false,
              numLock: false,
            },
            utf8: null,
          },
        },
      });
    });
  });

  it.each(["waiting", "working", "done"] as const)("forwards Ctrl+C unchanged when agent state is %s", async (state) => {
    const session = createSession("term-session-agent-waiting-ctrlc");
    const activity: TerminalActivity = {
      isAgent: true,
      state,
      title: "Agent Waiting",
    };
    const { getByTestId } = await renderNative(<NativeTerminalPane
        sessionId="term-session-agent-waiting-ctrlc"
        session={session}
        activity={activity}
      />);
    const textarea = getByTestId("native-terminal-focus-sink");
    tauriCoreMocks.invoke.mockClear();

    const ctrlCEvent = new KeyboardEvent("keydown", {
      key: "c",
      code: "KeyC",
      ctrlKey: true,
      bubbles: true,
      cancelable: true,
    });
    act(() => {
      textarea.dispatchEvent(ctrlCEvent);
    });

    expect(ctrlCEvent.defaultPrevented).toBe(true);
    await act(async () => {
      expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_native_terminal_send_input", {
        requestId: expect.stringMatching(/^req-/),
        sessionId: "term-session-agent-waiting-ctrlc",
        input: {
          keyEvent: {
            key: "c",
            action: "Press",
            modifiers: {
              shift: false,
              ctrl: true,
              alt: false,
              superKey: false,
              capsLock: false,
              numLock: false,
            },
            utf8: null,
          },
        },
      });
    });
  });

  it("forwards two quick Ctrl+C presses without scheduling an extra interrupt when agent is waiting", async () => {
    vi.useFakeTimers();
    try {
      const session = createSession("term-session-agent-double-ctrlc");
      const activity: TerminalActivity = {
        isAgent: true,
        state: "waiting",
        title: "Agent Waiting",
      };
      const { getByTestId } = await renderNative(<NativeTerminalPane
          sessionId="term-session-agent-double-ctrlc"
          session={session}
          activity={activity}
        />);
      const textarea = getByTestId("native-terminal-focus-sink");
      tauriCoreMocks.invoke.mockClear();

      // First physical press sends one interrupt.
      act(() => {
        textarea.dispatchEvent(
          new KeyboardEvent("keydown", {
            key: "c",
            code: "KeyC",
            ctrlKey: true,
            bubbles: true,
            cancelable: true,
          }),
        );
      });

      await vi.advanceTimersByTimeAsync(10);

      // The second physical press sends one more interrupt.
      act(() => {
        textarea.dispatchEvent(
          new KeyboardEvent("keydown", {
            key: "c",
            code: "KeyC",
            ctrlKey: true,
            bubbles: true,
            cancelable: true,
          }),
        );
      });

      // Both interrupts arrive immediately.
      let sendCalls = tauriCoreMocks.invoke.mock.calls
        .filter(([cmd]) => cmd === "cmd_native_terminal_send_input")
        .map(([, args]) => (args as { input?: { keyEvent?: { key?: string } } })?.input?.keyEvent?.key);
      expect(sendCalls).toEqual(["c", "c"]);

      // No additional interrupt is scheduled.
      await act(async () => {
        await vi.advanceTimersByTimeAsync(150);
      });

      sendCalls = tauriCoreMocks.invoke.mock.calls
        .filter(([cmd]) => cmd === "cmd_native_terminal_send_input")
        .map(([, args]) => (args as { input?: { keyEvent?: { key?: string } } })?.input?.keyEvent?.key);
      expect(sendCalls).toEqual(["c", "c"]);
    } finally {
      vi.useRealTimers();
    }
  });

  it("forwards two spaced Ctrl+C presses unchanged when agent is waiting", async () => {
    vi.useFakeTimers();
    try {
      const session = createSession("term-session-agent-spaced-ctrlc");
      const activity: TerminalActivity = {
        isAgent: true,
        state: "waiting",
        title: "Agent Waiting",
      };
      const { getByTestId } = await renderNative(<NativeTerminalPane
          sessionId="term-session-agent-spaced-ctrlc"
          session={session}
          activity={activity}
        />);
      const textarea = getByTestId("native-terminal-focus-sink");
      tauriCoreMocks.invoke.mockClear();

      // First press
      act(() => {
        textarea.dispatchEvent(
          new KeyboardEvent("keydown", {
            key: "c",
            code: "KeyC",
            ctrlKey: true,
            bubbles: true,
            cancelable: true,
          }),
        );
      });

      // Advance 800ms (> 700ms threshold)
      await act(async () => {
        await vi.advanceTimersByTimeAsync(800);
      });

      // Second press
      act(() => {
        textarea.dispatchEvent(
          new KeyboardEvent("keydown", {
            key: "c",
            code: "KeyC",
            ctrlKey: true,
            bubbles: true,
            cancelable: true,
          }),
        );
      });

      await act(async () => {
        await vi.advanceTimersByTimeAsync(200);
      });

      const sendCalls = tauriCoreMocks.invoke.mock.calls
        .filter(([cmd]) => cmd === "cmd_native_terminal_send_input")
        .map(([, args]) => (args as { input?: { keyEvent?: { key?: string } } })?.input?.keyEvent?.key);
      expect(sendCalls).toEqual(["c", "c"]);
    } finally {
      vi.useRealTimers();
    }
  });

  it("sends key 'c' twice immediately with no delayed third send for quick plain Ctrl+C in a plain shell", async () => {
    vi.useFakeTimers();
    try {
      const session = createSession("term-session-plain-shell-double-ctrlc");
      const { getByTestId } = await renderNative(<NativeTerminalPane
          sessionId="term-session-plain-shell-double-ctrlc"
          session={session}
        />);
      const textarea = getByTestId("native-terminal-focus-sink");
      tauriCoreMocks.invoke.mockClear();

      act(() => {
        textarea.dispatchEvent(
          new KeyboardEvent("keydown", {
            key: "c",
            code: "KeyC",
            ctrlKey: true,
            bubbles: true,
            cancelable: true,
          }),
        );
      });

      await vi.advanceTimersByTimeAsync(10);

      act(() => {
        textarea.dispatchEvent(
          new KeyboardEvent("keydown", {
            key: "c",
            code: "KeyC",
            ctrlKey: true,
            bubbles: true,
            cancelable: true,
          }),
        );
      });

      await act(async () => {
        await vi.advanceTimersByTimeAsync(300);
      });

      const sendCalls = tauriCoreMocks.invoke.mock.calls
        .filter(([cmd]) => cmd === "cmd_native_terminal_send_input")
        .map(([, args]) => (args as { input?: { keyEvent?: { key?: string } } })?.input?.keyEvent?.key);
      expect(sendCalls).toEqual(["c", "c"]);
    } finally {
      vi.useRealTimers();
    }
  });

  it("sends key 'c' twice immediately with no delayed third send for quick Ctrl+C when agent is working", async () => {
    vi.useFakeTimers();
    try {
      const session = createSession("term-session-agent-working-double-ctrlc");
      const activity: TerminalActivity = {
        isAgent: true,
        state: "working",
        title: "Agent Working",
      };
      const { getByTestId } = await renderNative(<NativeTerminalPane
          sessionId="term-session-agent-working-double-ctrlc"
          session={session}
          activity={activity}
        />);
      const textarea = getByTestId("native-terminal-focus-sink");
      tauriCoreMocks.invoke.mockClear();

      act(() => {
        textarea.dispatchEvent(
          new KeyboardEvent("keydown", {
            key: "c",
            code: "KeyC",
            ctrlKey: true,
            bubbles: true,
            cancelable: true,
          }),
        );
      });

      await vi.advanceTimersByTimeAsync(10);

      act(() => {
        textarea.dispatchEvent(
          new KeyboardEvent("keydown", {
            key: "c",
            code: "KeyC",
            ctrlKey: true,
            bubbles: true,
            cancelable: true,
          }),
        );
      });

      await act(async () => {
        await vi.advanceTimersByTimeAsync(300);
      });

      const sendCalls = tauriCoreMocks.invoke.mock.calls
        .filter(([cmd]) => cmd === "cmd_native_terminal_send_input")
        .map(([, args]) => (args as { input?: { keyEvent?: { key?: string } } })?.input?.keyEvent?.key);
      expect(sendCalls).toEqual(["c", "c"]);
    } finally {
      vi.useRealTimers();
    }
  });

  it("forwards fallback document.body Ctrl+C presses without synthetic interrupts when agent is waiting", async () => {
    vi.useFakeTimers();
    try {
      const session = createSession("term-session-agent-fallback-double-ctrlc");
      const activity: TerminalActivity = {
        isAgent: true,
        state: "waiting",
        title: "Agent Waiting",
      };
      await renderNative(<NativeTerminalPane
          sessionId="term-session-agent-fallback-double-ctrlc"
          session={session}
          activity={activity}
        />);

      tauriCoreMocks.invoke.mockClear();
      (document.activeElement as HTMLElement)?.blur?.();
      expect(document.activeElement).toBe(document.body);

      act(() => {
        document.dispatchEvent(
          new KeyboardEvent("keydown", {
            key: "c",
            code: "KeyC",
            ctrlKey: true,
            bubbles: true,
            cancelable: true,
          }),
        );
      });

      await vi.advanceTimersByTimeAsync(10);

      act(() => {
        (document.activeElement ?? document).dispatchEvent(
          new KeyboardEvent("keydown", {
            key: "c",
            code: "KeyC",
            ctrlKey: true,
            bubbles: true,
            cancelable: true,
          }),
        );
      });

      await act(async () => {
        await vi.advanceTimersByTimeAsync(150);
      });

      const sendCalls = tauriCoreMocks.invoke.mock.calls
        .filter(([cmd]) => cmd === "cmd_native_terminal_send_input")
        .map(([, args]) => (args as { input?: { keyEvent?: { key?: string } } })?.input?.keyEvent?.key);
      expect(sendCalls).toEqual(["c", "c"]);
    } finally {
      vi.useRealTimers();
    }
  });

  it("keeps interrupt key 'c' on plain Ctrl+C when activity indicates agent is working", async () => {
    const session = createSession("term-session-agent-working-ctrlc");
    const activity: TerminalActivity = {
      isAgent: true,
      state: "working",
      title: "Agent Working",
    };
    const { getByTestId } = await renderNative(<NativeTerminalPane
        sessionId="term-session-agent-working-ctrlc"
        session={session}
        activity={activity}
      />);
    const textarea = getByTestId("native-terminal-focus-sink");
    tauriCoreMocks.invoke.mockClear();

    const ctrlCEvent = new KeyboardEvent("keydown", {
      key: "c",
      code: "KeyC",
      ctrlKey: true,
      bubbles: true,
      cancelable: true,
    });
    act(() => {
      textarea.dispatchEvent(ctrlCEvent);
    });

    expect(ctrlCEvent.defaultPrevented).toBe(true);
    await waitFor(() => {
      expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_native_terminal_send_input", {
        requestId: expect.stringMatching(/^req-/),
        sessionId: "term-session-agent-working-ctrlc",
        input: {
          keyEvent: {
            key: "c",
            action: "Press",
            modifiers: {
              shift: false,
              ctrl: true,
              alt: false,
              superKey: false,
              capsLock: false,
              numLock: false,
            },
            utf8: null,
          },
        },
      });
    });
  });

  it("normalizes Korean layout Ctrl+C (key ㅊ and code KeyC) to key 'c' instead of 'ㅊ'", async () => {
    const session = createSession("term-session-korean-ctrlc");
    const { getByTestId } = await renderNative(<NativeTerminalPane sessionId="term-session-korean-ctrlc" session={session} />);
    const textarea = getByTestId("native-terminal-focus-sink");
    tauriCoreMocks.invoke.mockClear();

    const koreanCtrlC = new KeyboardEvent("keydown", {
      key: "ㅊ",
      code: "KeyC",
      ctrlKey: true,
      bubbles: true,
      cancelable: true,
    });
    act(() => {
      textarea.dispatchEvent(koreanCtrlC);
    });

    expect(koreanCtrlC.defaultPrevented).toBe(true);
    await waitFor(() => {
      expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_native_terminal_send_input", {
        requestId: expect.stringMatching(/^req-/),
        sessionId: "term-session-korean-ctrlc",
        input: {
          keyEvent: {
            key: "c",
            action: "Press",
            modifiers: {
              shift: false,
              ctrl: true,
              alt: false,
              superKey: false,
              capsLock: false,
              numLock: false,
            },
            utf8: null,
          },
        },
      });
    });

    const sentWithHangul = tauriCoreMocks.invoke.mock.calls.some(
      ([cmd, args]) =>
        cmd === "cmd_native_terminal_send_input" &&
        (args as { input?: { keyEvent?: { key?: string } } })?.input?.keyEvent?.key === "ㅊ",
    );
    expect(sentWithHangul).toBe(false);
  });

  it("normalizes Korean layout Ctrl+L (key ㅣ and code KeyL) to key 'l' instead of 'ㅣ'", async () => {
    const session = createSession("term-session-korean-ctrll");
    const { getByTestId } = await renderNative(<NativeTerminalPane sessionId="term-session-korean-ctrll" session={session} />);
    const textarea = getByTestId("native-terminal-focus-sink");
    tauriCoreMocks.invoke.mockClear();

    const koreanCtrlL = new KeyboardEvent("keydown", {
      key: "ㅣ",
      code: "KeyL",
      ctrlKey: true,
      bubbles: true,
      cancelable: true,
    });
    act(() => {
      textarea.dispatchEvent(koreanCtrlL);
    });

    expect(koreanCtrlL.defaultPrevented).toBe(true);
    await waitFor(() => {
      expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_native_terminal_send_input", {
        requestId: expect.stringMatching(/^req-/),
        sessionId: "term-session-korean-ctrll",
        input: {
          keyEvent: {
            key: "l",
            action: "Press",
            modifiers: {
              shift: false,
              ctrl: true,
              alt: false,
              superKey: false,
              capsLock: false,
              numLock: false,
            },
            utf8: null,
          },
        },
      });
    });
  });

  it("forwards Ctrl+C unchanged when session has agentType and no activity prop", async () => {
    const session = {
      ...createSession("term-session-agent-no-activity-ctrlc"),
      agentType: "claude",
    };
    const { getByTestId } = await renderNative(<NativeTerminalPane
        sessionId="term-session-agent-no-activity-ctrlc"
        session={session}
      />);
    const textarea = getByTestId("native-terminal-focus-sink");
    tauriCoreMocks.invoke.mockClear();

    const ctrlCEvent = new KeyboardEvent("keydown", {
      key: "c",
      code: "KeyC",
      ctrlKey: true,
      bubbles: true,
      cancelable: true,
    });
    act(() => {
      textarea.dispatchEvent(ctrlCEvent);
    });

    expect(ctrlCEvent.defaultPrevented).toBe(true);
    await act(async () => {
      expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_native_terminal_send_input", {
        requestId: expect.stringMatching(/^req-/),
        sessionId: "term-session-agent-no-activity-ctrlc",
        input: {
          keyEvent: {
            key: "c",
            action: "Press",
            modifiers: {
              shift: false,
              ctrl: true,
              alt: false,
              superKey: false,
              capsLock: false,
              numLock: false,
            },
            utf8: null,
          },
        },
      });
    });
  });

  it("keeps interrupt key 'c' on plain Ctrl+C when session has agentType and activity indicates agent is working", async () => {
    const session = {
      ...createSession("term-session-agent-working-override-ctrlc"),
      agentType: "claude",
    };
    const activity: TerminalActivity = {
      isAgent: true,
      state: "working",
      title: "Agent Working",
    };
    const { getByTestId } = await renderNative(<NativeTerminalPane
        sessionId="term-session-agent-working-override-ctrlc"
        session={session}
        activity={activity}
      />);
    const textarea = getByTestId("native-terminal-focus-sink");
    tauriCoreMocks.invoke.mockClear();

    const ctrlCEvent = new KeyboardEvent("keydown", {
      key: "c",
      code: "KeyC",
      ctrlKey: true,
      bubbles: true,
      cancelable: true,
    });
    act(() => {
      textarea.dispatchEvent(ctrlCEvent);
    });

    expect(ctrlCEvent.defaultPrevented).toBe(true);
    await waitFor(() => {
      expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_native_terminal_send_input", {
        requestId: expect.stringMatching(/^req-/),
        sessionId: "term-session-agent-working-override-ctrlc",
        input: {
          keyEvent: {
            key: "c",
            action: "Press",
            modifiers: {
              shift: false,
              ctrl: true,
              alt: false,
              superKey: false,
              capsLock: false,
              numLock: false,
            },
            utf8: null,
          },
        },
      });
    });
  });

  it("does not send input or write clipboard on Cmd+C with empty selection when activity indicates agent is waiting", async () => {
    const session = createSession("term-session-cmdc-empty-waiting");
    const activity: TerminalActivity = {
      isAgent: true,
      state: "waiting",
      title: "Agent Waiting",
    };
    const writeTextSpy = vi.fn().mockResolvedValue(undefined);
    Object.defineProperty(navigator, "clipboard", {
      configurable: true,
      value: { readText: vi.fn(), writeText: writeTextSpy },
    });

    tauriCoreMocks.invoke.mockImplementation(async (cmd) => {
      if (cmd === "cmd_native_terminal_copy_selection") {
        return null;
      }
      return undefined;
    });

    const { getByTestId } = await renderNative(<NativeTerminalPane
        sessionId="term-session-cmdc-empty-waiting"
        session={session}
        activity={activity}
      />);
    const textarea = getByTestId("native-terminal-focus-sink");
    tauriCoreMocks.invoke.mockClear();

    const copyShortcut = new KeyboardEvent("keydown", {
      key: "c",
      metaKey: true,
      bubbles: true,
      cancelable: true,
    });
    act(() => {
      textarea.dispatchEvent(copyShortcut);
    });

    expect(copyShortcut.defaultPrevented).toBe(true);
    await waitFor(() => {
      expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_native_terminal_copy_selection", {
        sessionId: "term-session-cmdc-empty-waiting",
      });
      const sendInputCalls = tauriCoreMocks.invoke.mock.calls.filter(
        ([cmd]) => cmd === "cmd_native_terminal_send_input",
      );
      expect(sendInputCalls).toHaveLength(0);
      expect(writeTextSpy).not.toHaveBeenCalled();
    });
  });

  it("copies selection to clipboard on Cmd+C with non-empty selection without sending input when agent is waiting", () =>
    withMacHost(async () => {
      const session = {
        ...createSession("term-session-cmdc-selection-agent"),
        agentType: "claude",
      };
      const activity: TerminalActivity = {
        isAgent: true,
        state: "waiting",
        title: "Agent Waiting",
      };
      const writeTextSpy = vi.fn().mockResolvedValue(undefined);
      Object.defineProperty(navigator, "clipboard", {
        configurable: true,
        value: { readText: vi.fn(), writeText: writeTextSpy },
      });

      let resolveCopySelection: ((value: string) => void) | undefined;
      const copyPromise = new Promise<string>((resolve) => {
        resolveCopySelection = resolve;
      });

      tauriCoreMocks.invoke.mockImplementation(async (cmd) => {
        if (cmd === "cmd_native_terminal_copy_selection") {
          return copyPromise;
        }
        return undefined;
      });

      const { getByTestId } = await renderNative(<NativeTerminalPane
          sessionId="term-session-cmdc-selection-agent"
          session={session}
          activity={activity}
        />);
      const textarea = getByTestId("native-terminal-focus-sink");
      tauriCoreMocks.invoke.mockClear();

      const copyShortcut = new KeyboardEvent("keydown", {
        key: "c",
        metaKey: true,
        bubbles: true,
        cancelable: true,
      });
      act(() => {
        textarea.dispatchEvent(copyShortcut);
      });

      expect(copyShortcut.defaultPrevented).toBe(true);
      expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_native_terminal_copy_selection", {
        sessionId: "term-session-cmdc-selection-agent",
      });

      await act(async () => {
        resolveCopySelection!("copied selection text");
        await copyPromise;
      });

      // On macOS, native copy writes to NSPasteboard directly; browser write is skipped
      expect(writeTextSpy).not.toHaveBeenCalled();
      const sendInputCalls = tauriCoreMocks.invoke.mock.calls.filter(
        ([cmd]) => cmd === "cmd_native_terminal_send_input",
      );
      expect(sendInputCalls).toHaveLength(0);
    }));

  it("copies selection to clipboard on Ctrl+Shift+C without sending input", async () => {
    const originalPlatform = navigator.platform;
    const originalUserAgent = navigator.userAgent;
    const originalProcessPlatform = process.platform;
    try {
      Object.defineProperty(process, "platform", {
        value: "linux",
        configurable: true,
      });
      Object.defineProperty(navigator, "platform", {
        value: "Linux x86_64",
        configurable: true,
      });
      Object.defineProperty(navigator, "userAgent", {
        value: "Mozilla/5.0 (X11; Linux x86_64)",
        configurable: true,
      });

      const session = createSession("term-session-ctrl-shift-c-copy");
      const writeTextSpy = vi.fn().mockResolvedValue(undefined);
      Object.defineProperty(navigator, "clipboard", {
        configurable: true,
        value: { readText: vi.fn(), writeText: writeTextSpy },
      });

      let resolveCopySelection: ((value: string) => void) | undefined;
      const copyPromise = new Promise<string>((resolve) => {
        resolveCopySelection = resolve;
      });

      tauriCoreMocks.invoke.mockImplementation(async (cmd) => {
        if (cmd === "cmd_native_terminal_copy_selection") {
          return copyPromise;
        }
        return undefined;
      });

      const { getByTestId } = await renderNative(<NativeTerminalPane sessionId="term-session-ctrl-shift-c-copy" session={session} />);
      const textarea = getByTestId("native-terminal-focus-sink");
      tauriCoreMocks.invoke.mockClear();

      const ctrlShiftC = new KeyboardEvent("keydown", {
        key: "C",
        code: "KeyC",
        ctrlKey: true,
        shiftKey: true,
        bubbles: true,
        cancelable: true,
      });
      act(() => {
        textarea.dispatchEvent(ctrlShiftC);
      });

      expect(ctrlShiftC.defaultPrevented).toBe(true);
      expect(tauriCoreMocks.invoke).toHaveBeenCalledWith("cmd_native_terminal_copy_selection", {
        sessionId: "term-session-ctrl-shift-c-copy",
      });

      await act(async () => {
        resolveCopySelection!("copied text from ctrl shift c");
        await copyPromise;
        await Promise.resolve();
      });

      expect(writeTextSpy).toHaveBeenCalledWith("copied text from ctrl shift c");

      const sendInputCalls = tauriCoreMocks.invoke.mock.calls.filter(
        ([cmd]) => cmd === "cmd_native_terminal_send_input",
      );
      expect(sendInputCalls).toHaveLength(0);
    } finally {
      Object.defineProperty(process, "platform", {
        value: originalProcessPlatform,
        configurable: true,
      });
      Object.defineProperty(navigator, "platform", {
        value: originalPlatform,
        configurable: true,
      });
      Object.defineProperty(navigator, "userAgent", {
        value: originalUserAgent,
        configurable: true,
      });
    }
  });

  it("syncs attention frame state to backend when needsAttention changes or component unmounts", async () => {
    const session = createSession("term-session-attention");

    const { rerender, unmount } = await renderNative(<NativeTerminalPane sessionId="term-session-attention" session={session} needsAttention={true} />);

    await waitFor(() => {
      expect(nativeTerminalEventMocks.setNativeTerminalAttentionFrame).toHaveBeenCalledWith(
        "term-session-attention",
        true,
      );
    });

    rerender(
      <NativeTerminalPane sessionId="term-session-attention" session={session} needsAttention={false} />,
    );

    await waitFor(() => {
      expect(nativeTerminalEventMocks.setNativeTerminalAttentionFrame).toHaveBeenCalledWith(
        "term-session-attention",
        false,
      );
    });

    nativeTerminalEventMocks.setNativeTerminalAttentionFrame.mockClear();

    rerender(
      <NativeTerminalPane sessionId="term-session-attention" session={session} needsAttention={true} />,
    );

    await waitFor(() => {
      expect(nativeTerminalEventMocks.setNativeTerminalAttentionFrame).toHaveBeenCalledWith(
        "term-session-attention",
        true,
      );
    });

    unmount();

    await waitFor(() => {
      expect(nativeTerminalEventMocks.setNativeTerminalAttentionFrame).toHaveBeenCalledWith(
        "term-session-attention",
        false,
      );
    });
  });

  it("swallows the keydown that terminates an IME composition", async () => {
    const session = createSession("term-session-ime-swallow");
    const { getByTestId } = await renderNative(<NativeTerminalPane sessionId="term-session-ime-swallow" session={session} />);
    const sink = getByTestId("native-terminal-focus-sink");
    sink.focus();
    tauriCoreMocks.invoke.mockClear();

    act(() => {
      fireEvent.compositionEnd(sink, { data: "안 " });
      fireEvent.keyDown(sink, { key: " " });
    });

    await waitFor(() => {
      const textSends = tauriCoreMocks.invoke.mock.calls
        .filter(([cmd]) => cmd === "cmd_native_terminal_send_input")
        .map(([, args]) => args?.input?.text)
        .filter((text): text is string => typeof text === "string");
      expect(textSends).toEqual(["안 "]);
    });
  });

  it("still sends standalone spaces after a committed composition", async () => {
    const session = createSession("term-session-ime-standalone-space");
    const { getByTestId } = await renderNative(<NativeTerminalPane sessionId="term-session-ime-standalone-space" session={session} />);
    const sink = getByTestId("native-terminal-focus-sink");
    sink.focus();
    tauriCoreMocks.invoke.mockClear();

    act(() => {
      fireEvent.compositionEnd(sink, { data: "안 " });
      fireEvent.keyDown(sink, { key: " " });
      fireEvent.keyDown(sink, { key: " " });
    });

    await waitFor(() => {
      const textSends = tauriCoreMocks.invoke.mock.calls
        .filter(([cmd]) => cmd === "cmd_native_terminal_send_input")
        .map(([, args]) => args?.input?.text)
        .filter((text): text is string => typeof text === "string");
      // Keys typed before the first send dispatches coalesce with it; bytes and order are what matter.
      expect(textSends.join("")).toBe("안  ");
    });
  });

  it("disarms the tail suppression when a different key arrives", async () => {
    const session = createSession("term-session-ime-disarm");
    const { getByTestId } = await renderNative(<NativeTerminalPane sessionId="term-session-ime-disarm" session={session} />);
    const sink = getByTestId("native-terminal-focus-sink");
    sink.focus();
    tauriCoreMocks.invoke.mockClear();

    act(() => {
      fireEvent.compositionEnd(sink, { data: "안" });
      fireEvent.keyDown(sink, { key: "x" });
      fireEvent.keyDown(sink, { key: " " });
    });

    await waitFor(() => {
      const textSends = tauriCoreMocks.invoke.mock.calls
        .filter(([cmd]) => cmd === "cmd_native_terminal_send_input")
        .map(([, args]) => args?.input?.text)
        .filter((text): text is string => typeof text === "string");
      expect(textSends.join("")).toBe("안x ");
    });
  });

  it("sends plain space without any composition", async () => {
    const session = createSession("term-session-ime-plain-space");
    const { getByTestId } = await renderNative(<NativeTerminalPane sessionId="term-session-ime-plain-space" session={session} />);
    const sink = getByTestId("native-terminal-focus-sink");
    sink.focus();
    tauriCoreMocks.invoke.mockClear();

    act(() => {
      fireEvent.keyDown(sink, { key: " " });
    });

    await waitFor(() => {
      const textSends = tauriCoreMocks.invoke.mock.calls
        .filter(([cmd]) => cmd === "cmd_native_terminal_send_input")
        .map(([, args]) => args?.input?.text)
        .filter((text): text is string => typeof text === "string");
      expect(textSends).toEqual([" "]);
    });
  });

  it("does not swallow the first jamo of a new composition after a jamo-tailed commit", async () => {
    const session = createSession("term-session-ime-jamo-tail");
    const { getByTestId } = await renderNative(<NativeTerminalPane sessionId="term-session-ime-jamo-tail" session={session} />);
    const sink = getByTestId("native-terminal-focus-sink");
    sink.focus();
    tauriCoreMocks.invoke.mockClear();

    act(() => {
      fireEvent.compositionEnd(sink, { data: "ㅇ" });
      fireEvent.keyDown(sink, { key: "ㅇ", isComposing: true });
    });

    await waitFor(() => {
      const textSendsAfterJamo = tauriCoreMocks.invoke.mock.calls
        .filter(([cmd]) => cmd === "cmd_native_terminal_send_input")
        .map(([, args]) => args?.input?.text)
        .filter((text): text is string => typeof text === "string");
      expect(textSendsAfterJamo).toEqual(["ㅇ"]);
    });

    act(() => {
      fireEvent.keyDown(sink, { key: " " });
    });

    await waitFor(() => {
      const textSendsAfterSpace = tauriCoreMocks.invoke.mock.calls
        .filter(([cmd]) => cmd === "cmd_native_terminal_send_input")
        .map(([, args]) => args?.input?.text)
        .filter((text): text is string => typeof text === "string");
      expect(textSendsAfterSpace).toEqual(["ㅇ", " "]);
    });
  });

  it.each([
    { code: "INTERNAL_ERROR", kind: "busy" },
    { code: "LIMIT_EXCEEDED", kind: "error" },
    { code: "INVALID_ARGUMENT", kind: "error" },
    { code: "INTERNAL_ERROR", kind: "error" },
    { code: "INTERNAL_ERROR", kind: "staleGeneration" },
    { code: "PTY_IO_ERROR", kind: "error" },
  ])("does not reattach for rejected input $code/$kind", async ({ code, kind }) => {
    const session = createSession("term-session-busy-no-attach");
    const { getByTestId } = await renderNative(<NativeTerminalPane sessionId="term-session-busy-no-attach" session={session} />);
    const sink = getByTestId("native-terminal-focus-sink");
    sink.focus();

    tauriCoreMocks.invoke.mockImplementation(async (cmd) => {
      if (cmd === "cmd_native_terminal_send_input") {
        const error = new Error("Remote control is busy; input was not queued");
        Object.assign(error, {
          code,
          details: { kind, inputWritten: false },
        });
        throw error;
      }
      return undefined;
    });

    tauriCoreMocks.invoke.mockClear();

    await act(async () => {
      fireEvent.keyDown(sink, { key: "a" });
      await Promise.resolve();
    });

    const attachCalls = tauriCoreMocks.invoke.mock.calls.filter(
      ([cmd]) => cmd === "cmd_native_terminal_attach",
    );
    expect(attachCalls).toHaveLength(0);
    expect(tauriCoreMocks.invoke.mock.calls.filter(
      ([cmd]) => cmd === "cmd_native_terminal_send_input",
    )).toHaveLength(1);
  });

  it("delivers preedit update enqueued while input send is in flight strictly after input in NativeTerminalPane", async () => {
    resetNativeTerminalPaneForTest();
    const session = createSession("term-session-order");
    let resolveInput!: (value: unknown) => void;
    const inputPromise = new Promise((resolve) => {
      resolveInput = resolve;
    });
    const invocations: string[] = [];

    tauriCoreMocks.invoke.mockImplementation(async (cmd, args) => {
      if (cmd === "cmd_native_terminal_send_input") {
        invocations.push("send_input");
        return inputPromise;
      }
      if (cmd === "cmd_native_terminal_set_preedit") {
        invocations.push(`preedit:${args?.preedit}`);
        return undefined;
      }
      return undefined;
    });

    const { getByTestId } = await renderNative(<NativeTerminalPane sessionId="term-session-order" session={session} />);
    const sink = getByTestId("native-terminal-focus-sink");

    act(() => {
      fireEvent.keyDown(sink, { key: "x" });
    });

    expect(invocations).toEqual(["send_input"]);

    act(() => {
      fireEvent.compositionUpdate(sink, { data: "한" });
    });

    expect(invocations).toEqual(["send_input"]);

    await act(async () => {
      resolveInput({
        presented: true,
        cursorCol: 0,
        cursorRow: 0,
        cellWidthPx: 8,
        cellHeightPx: 16,
      });
      await Promise.resolve();
    });

    await waitFor(() => {
      expect(invocations).toEqual(["send_input", "preedit:한"]);
    });
  });

  it("coalesces consecutive preedit updates into one delivered call while input is in flight in NativeTerminalPane", async () => {
    resetNativeTerminalPaneForTest();
    const session = createSession("term-session-coalesce");
    let resolveInput!: (value: unknown) => void;
    const inputPromise = new Promise((resolve) => {
      resolveInput = resolve;
    });
    const preeditCalls: string[] = [];

    tauriCoreMocks.invoke.mockImplementation(async (cmd, args) => {
      if (cmd === "cmd_native_terminal_send_input") {
        return inputPromise;
      }
      if (cmd === "cmd_native_terminal_set_preedit") {
        preeditCalls.push(args?.preedit);
        return undefined;
      }
      return undefined;
    });

    const { getByTestId } = await renderNative(<NativeTerminalPane sessionId="term-session-coalesce" session={session} />);
    const sink = getByTestId("native-terminal-focus-sink");

    act(() => {
      fireEvent.keyDown(sink, { key: "x" });
    });

    act(() => {
      fireEvent.compositionUpdate(sink, { data: "ㅎ" });
      fireEvent.compositionUpdate(sink, { data: "하" });
      fireEvent.compositionUpdate(sink, { data: "한" });
    });

    expect(preeditCalls).toHaveLength(0);

    await act(async () => {
      resolveInput({
        presented: true,
        cursorCol: 0,
        cursorRow: 0,
        cellWidthPx: 8,
        cellHeightPx: 16,
      });
      await Promise.resolve();
    });

    await waitFor(() => {
      expect(preeditCalls).toEqual(["한"]);
    });
  });

  it("increments each drop reason counter exactly once for its scenario in NativeTerminalPane", async () => {
    resetNativeTerminalPaneForTest();
    resetTerminalInputDropCountsForTest();
    expect(getTerminalInputDropCount()).toBe(0);

    // Scenario 1: dropped (visible running pane whose session has no backend id yet)
    const unboundSession = createSession("term-session-drop-unbound", null);
    const view1 = await renderNative(<NativeTerminalPane sessionId="term-session-drop-unbound" session={unboundSession} />);
    act(() => {
      fireEvent.keyDown(view1.getByTestId("native-terminal-focus-sink"), { key: "a" });
    });
    expect(getTerminalInputDropCount("dropped")).toBe(1);
    view1.unmount();

    // Scenario 2: outage (remote workspace in disconnected state)
    const outageSession = {
      ...createSession("term-session-drop-outage"),
      workspaceId: "ssh:ws-outage",
      remoteConnectionState: "disconnected" as const,
    };
    const view2 = await renderNative(<NativeTerminalPane sessionId="term-session-drop-outage" session={outageSession} />);
    act(() => {
      fireEvent.keyDown(view2.getByTestId("native-terminal-focus-sink"), { key: "b" });
    });
    expect(getTerminalInputDropCount("outage")).toBe(1);
    expect(view2.getByRole("alert")).toBeVisible();
    view2.unmount();

    // Scenario 3: quarantined (input failure; the recovery reattach finds the session missing)
    const quarantineSession = {
      ...createSession("term-session-drop-quarantine"),
      daemonEpoch: "epoch-quarantine",
      incarnation: "inc-quarantine",
    };
    let quarantineAttachCalls = 0;
    tauriCoreMocks.invoke.mockImplementation(async (cmd) => {
      if (cmd === "cmd_native_terminal_send_input") {
        const err = new Error("input failed");
        Object.assign(err, {
          code: "SESSION_NOT_FOUND",
          details: { inputWritten: false, kind: "error" },
        });
        throw err;
      }
      if (cmd === "cmd_native_terminal_attach") {
        // The initial attach succeeds so only the input-recovery path can report the loss.
        quarantineAttachCalls += 1;
        if (quarantineAttachCalls === 1) {
          return { cellWidthPx: 8, cellHeightPx: 16, cursorCol: 0, cursorRow: 0, cols: 80, rows: 24 };
        }
        const err = new Error("session missing");
        Object.assign(err, {
          code: "SESSION_NOT_FOUND",
          details: {
            sessionId: "term-session-drop-quarantine",
            source: "daemon_attach",
            kind: "session_not_found",
            affirmativeExit: true,
            daemonEpoch: "epoch-quarantine",
            incarnation: "inc-quarantine",
          },
        });
        throw err;
      }
      return undefined;
    });
    const onUnavailable = vi.fn();
    const view3 = await renderNative(<NativeTerminalPane
        sessionId="term-session-drop-quarantine"
        session={quarantineSession}
        onBackendSessionUnavailable={onUnavailable}
      />);
    const qSink = view3.getByTestId("native-terminal-focus-sink");
    await act(async () => {
      fireEvent.keyDown(qSink, { key: "c" });
      await Promise.resolve();
    });
    await waitFor(() => {
      expect(onUnavailable).toHaveBeenCalled();
    });
    // The recovery report must carry the binding it observed, so the store can drop it
    // when the session was rebound (e.g. a new SSH generation) while recovery was in flight.
    expect(onUnavailable.mock.calls.length).toBeGreaterThan(0);
    for (const call of onUnavailable.mock.calls) {
      expect(call[2]).toEqual(expect.stringContaining("term-session-drop-quarantine:"));
    }
    // Classification records the blocked input once; a further blocked key would
    // legitimately add another, so this scenario drives exactly one key.
    await waitFor(() => {
      expect(getTerminalInputDropCount("quarantined")).toBe(1);
    });
    view3.unmount();

    // Overflow and stale-generation drops are decided inside
    // ui/src/lib/nativeTerminalInputQueue.ts and are covered by that module's own
    // counter test; this component-level test covers the reasons the pane itself decides.

    // The pane itself decides dropped/outage/quarantined; the recovery retry path can
    // additionally register queue-level reasons, so match the component-owned set.
    expect(getTerminalInputDropTotals()).toMatchObject({
      dropped: 1,
      outage: 1,
      quarantined: 1,
    });
  });
});

describe("terminal link UX (U1-U3)", () => {
  it("opens file preview on Cmd+click for OSC 8 file hyperlink", async () => {
    const events: Array<CustomEvent> = [];
    const onOpen = (event: Event) => events.push(event as CustomEvent);
    window.addEventListener("ferryx:open-file-preview", onOpen);

    const session = createSession("term-session-osc8", "daemon-osc8");
    tauriCoreMocks.invoke.mockImplementation(async (command, _args: any) => {
      if (command === "cmd_native_terminal_attach") {
        return { cellWidthPx: 10, cellHeightPx: 20, cursorCol: 0, cursorRow: 0, cols: 80, rows: 24 };
      }
      if (command === "cmd_native_terminal_hyperlink_at") {
        return "file:///tmp/osc.txt";
      }
      if (command === "cmd_native_terminal_line_at") {
        return { text: "plain text", col: 2, row: 0 };
      }
      if (command === "cmd_file_preview_resolve") {
        return { resolvedPath: "/tmp/osc.txt", exists: true, isDirectory: false };
      }
      return undefined;
    });

    const { getByTestId, unmount } = await renderNative(<NativeTerminalPane session={session} />);
    const pane = getByTestId("native-terminal-pane");
    const viewport = getByTestId("native-terminal-viewport");
    vi.spyOn(viewport, "getBoundingClientRect").mockReturnValue(new DOMRect(0, 0, 800, 480));

    act(() => {
      fireEvent.pointerDown(pane, {
        button: 0,
        clientX: 20,
        clientY: 20,
        metaKey: true,
        ctrlKey: true,
        shiftKey: false,
      });
      window.dispatchEvent(
        new PointerEvent("pointerup", {
          button: 0,
          clientX: 20,
          clientY: 20,
          metaKey: true,
          ctrlKey: true,
          shiftKey: false,
          bubbles: true,
        }),
      );
    });

    await waitFor(() => {
      expect(events).toHaveLength(1);
    });
    expect(events[0]?.detail).toMatchObject({
      request: expect.objectContaining({ path: "/tmp/osc.txt" }),
    });

    window.removeEventListener("ferryx:open-file-preview", onOpen);
    unmount();
  });

  it("ignores OSC 8 hyperlinks with a foreign host and does not open file or resolve", async () => {
    const events: Array<CustomEvent> = [];
    const onOpen = (event: Event) => events.push(event as CustomEvent);
    window.addEventListener("ferryx:open-file-preview", onOpen);

    const session = createSession("term-session-foreign", "daemon-foreign");
    tauriCoreMocks.invoke.mockImplementation(async (command, _args: any) => {
      if (command === "cmd_native_terminal_attach") {
        return { cellWidthPx: 10, cellHeightPx: 20, cursorCol: 0, cursorRow: 0, cols: 80, rows: 24 };
      }
      if (command === "cmd_native_terminal_hyperlink_at") {
        return "file://otherhost/etc/passwd";
      }
      if (command === "cmd_native_terminal_line_at") {
        return { text: "plain", col: 0, row: 0 };
      }
      return undefined;
    });

    const { getByTestId, unmount } = await renderNative(<NativeTerminalPane session={session} />);
    const pane = getByTestId("native-terminal-pane");
    const viewport = getByTestId("native-terminal-viewport");
    vi.spyOn(viewport, "getBoundingClientRect").mockReturnValue(new DOMRect(0, 0, 800, 480));

    act(() => {
      fireEvent.pointerDown(pane, {
        button: 0,
        clientX: 20,
        clientY: 20,
        metaKey: true,
        ctrlKey: true,
        shiftKey: false,
      });
      window.dispatchEvent(
        new PointerEvent("pointerup", {
          button: 0,
          clientX: 20,
          clientY: 20,
          metaKey: true,
          ctrlKey: true,
          shiftKey: false,
          bubbles: true,
        }),
      );
    });

    await Promise.resolve();

    expect(events).toHaveLength(0);
    const resolveCalls = tauriCoreMocks.invoke.mock.calls.filter(
      ([cmd, args]) => cmd === "cmd_file_preview_resolve" && args?.path === "/etc/passwd",
    );
    expect(resolveCalls).toHaveLength(0);

    window.removeEventListener("ferryx:open-file-preview", onOpen);
    unmount();
  });

  it("fetches remote file in ssh workspace on Cmd+click without showing failure toast", async () => {
    toastMocks.error.mockClear();
    const session = {
      ...createSession("term-session-ssh", "daemon-ssh"),
      workspaceId: "ssh:abc",
      cwd: "/remote/cwd",
    };

    tauriCoreMocks.invoke.mockImplementation(async (command, _args: any) => {
      if (command === "cmd_native_terminal_attach") {
        return { cellWidthPx: 10, cellHeightPx: 20, cursorCol: 0, cursorRow: 0, cols: 80, rows: 24 };
      }
      if (command === "cmd_native_terminal_hyperlink_at") {
        return null;
      }
      if (command === "cmd_native_terminal_line_at") {
        return { text: "src/a.ts", col: 0, row: 0 };
      }
      if (command === "cmd_remote_file_fetch") {
        return { localPath: "/cache/a.ts", remotePath: "/r/src/a.ts", byteLength: 3 };
      }
      if (command === "cmd_file_preview_resolve") {
        return { resolvedPath: "/cache/a.ts", exists: true, isDirectory: false };
      }
      return undefined;
    });

    const { getByTestId, unmount } = await renderNative(<NativeTerminalPane session={session} />);
    const pane = getByTestId("native-terminal-pane");
    const viewport = getByTestId("native-terminal-viewport");
    vi.spyOn(viewport, "getBoundingClientRect").mockReturnValue(new DOMRect(0, 0, 800, 480));

    act(() => {
      fireEvent.pointerDown(pane, {
        button: 0,
        clientX: 20,
        clientY: 20,
        metaKey: true,
        ctrlKey: true,
        shiftKey: false,
      });
      window.dispatchEvent(
        new PointerEvent("pointerup", {
          button: 0,
          clientX: 20,
          clientY: 20,
          metaKey: true,
          ctrlKey: true,
          shiftKey: false,
          bubbles: true,
        }),
      );
    });

    await waitFor(() => {
      const fetchCalls = tauriCoreMocks.invoke.mock.calls.filter(
        ([command]) => command === "cmd_remote_file_fetch",
      );
      expect(fetchCalls.length).toBeGreaterThanOrEqual(1);
      expect(fetchCalls[0]?.[1]).toEqual({
        workspaceId: "ssh:abc",
        path: "src/a.ts",
        cwd: "/remote/cwd",
      });
    });

    expect(toastMocks.error).not.toHaveBeenCalledWith("Remote files cannot be opened on this machine.");
    unmount();
  });

  it("opens an SSH-fetched image from the local cache while the backend refuses remote-printed paths", async () => {
    toastMocks.error.mockClear();
    const events: Array<CustomEvent> = [];
    const previewOpens: Array<Promise<unknown>> = [];
    // Stand-in for App's preview tab: it opens the request through cmd_file_preview_open.
    const onOpen = (event: Event) => {
      events.push(event as CustomEvent);
      const { request } = (event as CustomEvent).detail;
      previewOpens.push(tauriCoreMocks.invoke("cmd_file_preview_open", { ...request, ownerId: "tab" }));
    };
    window.addEventListener("ferryx:open-file-preview", onOpen);
    const cachePath = "/Users/me/Library/Caches/ferryx/remote-files/0123abcd/run.png";
    const session = {
      ...createSession("term-session-ssh-png", "daemon-ssh-png"),
      workspaceId: "ssh:png",
      cwd: "/srv/app",
    };
    // Real backend policy: an SSH session's id is refused for every path except a
    // file fetched into the remote-files cache.
    const sshRefusal = { code: "Unsupported", message: "session belongs to an SSH workspace", details: { kind: "ssh" } };
    const refusesRemote = (args: any) =>
      (args?.backendSessionId ?? args?.sessionId) === "daemon-ssh-png" && !String(args?.path).includes("/remote-files/");
    // The open-with-default-app outcome, settled by the mock itself so the test awaits
    // the real result instead of sleeping.
    let resolveExternalOpen!: (outcome: unknown) => void;
    const externalOpen = new Promise((resolve) => { resolveExternalOpen = resolve; });
    tauriCoreMocks.invoke.mockImplementation(async (command, args: any) => {
      if (command === "cmd_native_terminal_attach") {
        return { cellWidthPx: 10, cellHeightPx: 20, cursorCol: 0, cursorRow: 0, cols: 80, rows: 24 };
      }
      if (command === "cmd_native_terminal_hyperlink_at") return null;
      if (command === "cmd_native_terminal_line_at") return { text: "out/run.png", col: 0, row: 0 };
      if (command === "cmd_remote_file_fetch") {
        return { localPath: cachePath, remotePath: "/srv/app/out/run.png", byteLength: 3 };
      }
      if (command === "cmd_file_preview_resolve" || command === "cmd_file_preview_open" || command === "cmd_open_file_path") {
        if (refusesRemote(args)) {
          if (command === "cmd_open_file_path") resolveExternalOpen({ refused: true });
          throw sshRefusal;
        }
        if (command === "cmd_file_preview_resolve") return { resolvedPath: args.path, exists: true, isDirectory: false };
        if (command === "cmd_open_file_path") resolveExternalOpen({ opened: args.path });
        return true;
      }
      return undefined;
    });

    const { getByTestId, unmount } = await renderNative(<NativeTerminalPane session={session} />);
    const pane = getByTestId("native-terminal-pane");
    vi.spyOn(getByTestId("native-terminal-viewport"), "getBoundingClientRect").mockReturnValue(new DOMRect(0, 0, 800, 480));
    act(() => {
      fireEvent.pointerDown(pane, { button: 0, clientX: 20, clientY: 20, metaKey: true, ctrlKey: true, shiftKey: false });
      window.dispatchEvent(new PointerEvent("pointerup", { button: 0, clientX: 20, clientY: 20, metaKey: true, ctrlKey: true, shiftKey: false, bubbles: true }));
    });

    await waitFor(() => expect(events).toHaveLength(1));
    expect(events[0]?.detail).toMatchObject({
      request: expect.objectContaining({ path: cachePath, backendSessionId: "daemon-ssh-png" }),
    });
    await expect(previewOpens[0]).resolves.toBe(true);

    // Shift+click opens the cached file with the default app through cmd_open_file_path.
    act(() => {
      fireEvent.pointerDown(pane, { button: 0, clientX: 20, clientY: 20, metaKey: true, ctrlKey: true, shiftKey: true });
      window.dispatchEvent(new PointerEvent("pointerup", { button: 0, clientX: 20, clientY: 20, metaKey: true, ctrlKey: true, shiftKey: true, bubbles: true }));
    });
    await expect(externalOpen).resolves.toEqual({ opened: cachePath });

    const opened = tauriCoreMocks.invoke.mock.calls.filter(([command]) =>
      command === "cmd_file_preview_resolve" || command === "cmd_file_preview_open" || command === "cmd_open_file_path");
    expect(opened.length).toBeGreaterThan(0);
    for (const [, args] of opened) expect((args as any)?.path).toBe(cachePath);
    expect(toastMocks.error).not.toHaveBeenCalled();

    window.removeEventListener("ferryx:open-file-preview", onOpen);
    unmount();
  });

  it("fetches a paired-host file through cmd_paired_file_fetch on Cmd+click and opens the cache copy", async () => {
    toastMocks.error.mockClear();
    const events: Array<CustomEvent> = [];
    const onOpen = (event: Event) => events.push(event as CustomEvent);
    window.addEventListener("ferryx:open-file-preview", onOpen);
    const cachePath = "/Users/me/Library/Caches/ferryx/paired-files/0123abcd/main.rs";
    const session = {
      ...createSession("term-session-paired", "daemon-paired"),
      workspaceId: "daemon:host-1:proj",
      cwd: "/home/u/proj",
    };
    tauriCoreMocks.invoke.mockImplementation(async (command, args: any) => {
      if (command === "cmd_native_terminal_attach") {
        return { cellWidthPx: 10, cellHeightPx: 20, cursorCol: 0, cursorRow: 0, cols: 80, rows: 24 };
      }
      if (command === "cmd_native_terminal_hyperlink_at") return null;
      if (command === "cmd_native_terminal_line_at") return { text: "src/main.rs", col: 0, row: 0 };
      if (command === "cmd_paired_file_fetch") {
        return { localPath: cachePath, remotePath: "/home/u/proj/src/main.rs", byteLength: 3 };
      }
      if (command === "cmd_file_preview_resolve") return { resolvedPath: args.path, exists: true, isDirectory: false };
      return undefined;
    });

    const { getByTestId, unmount } = await renderNative(<NativeTerminalPane session={session} />);
    try {
      const pane = getByTestId("native-terminal-pane");
      vi.spyOn(getByTestId("native-terminal-viewport"), "getBoundingClientRect").mockReturnValue(new DOMRect(0, 0, 800, 480));
      act(() => {
        fireEvent.pointerDown(pane, { button: 0, clientX: 20, clientY: 20, metaKey: true, ctrlKey: true, shiftKey: false });
        window.dispatchEvent(new PointerEvent("pointerup", { button: 0, clientX: 20, clientY: 20, metaKey: true, ctrlKey: true, shiftKey: false, bubbles: true }));
      });

      await waitFor(() => expect(events).toHaveLength(1));
      const fetchCalls = tauriCoreMocks.invoke.mock.calls.filter(([command]) => command === "cmd_paired_file_fetch");
      expect(fetchCalls).toHaveLength(1);
      expect(fetchCalls[0]?.[1]).toEqual({
        workspaceId: "daemon:host-1:proj",
        path: "src/main.rs",
        cwd: "/home/u/proj",
        sessionId: "daemon-paired",
      });
      expect(tauriCoreMocks.invoke.mock.calls.some(([command]) => command === "cmd_remote_file_fetch")).toBe(false);
      expect(events[0]?.detail).toMatchObject({ request: expect.objectContaining({ path: cachePath }) });
      expect(toastMocks.error).not.toHaveBeenCalled();

    } finally {
      window.removeEventListener("ferryx:open-file-preview", onOpen);
      unmount();
    }
  });

  it("offers remote Open/Copy actions (no local-disk actions) for a path printed by a paired-host shell", async () => {
    saveBrowserSettings({ showTerminalLinkActions: true });
    const actionEvents: Array<CustomEvent<TerminalFileLinkActionDetail>> = [];
    const onAction = (e: Event) => actionEvents.push(e as CustomEvent<TerminalFileLinkActionDetail>);
    window.addEventListener("ferryx:terminal-file-link-actions", onAction);
    const cachePath = "/Users/me/Library/Caches/ferryx/paired-files/0123abcd/main.rs";
    const session = { ...createSession("session-paired-actions", "daemon-paired-actions"), workspaceId: "daemon:host-1:proj", cwd: "/home/u/proj" };
    setSessionMouseTracking("daemon-paired-actions", false);
    tauriCoreMocks.invoke.mockImplementation(async (command, args: any) => {
      if (command === "cmd_native_terminal_attach") {
        return { cellWidthPx: 10, cellHeightPx: 20, cursorCol: 0, cursorRow: 0, cols: 80, rows: 24 };
      }
      if (command === "cmd_native_terminal_hyperlink_at") return null;
      if (command === "cmd_native_terminal_line_at") return { text: "/home/u/proj/src/main.rs", col: 2, row: 0 };
      if (command === "cmd_paired_file_fetch") {
        return { localPath: cachePath, remotePath: "/home/u/proj/src/main.rs", byteLength: 3 };
      }
      if (command === "cmd_file_preview_resolve") return { resolvedPath: args.path, exists: true, isDirectory: false };
      return undefined;
    });

    const { getByTestId, unmount } = await renderNative(<NativeTerminalPane session={session} />);
    try {
      const pane = getByTestId("native-terminal-pane");
      vi.spyOn(getByTestId("native-terminal-viewport"), "getBoundingClientRect").mockReturnValue(new DOMRect(0, 0, 800, 480));
      act(() => {
        fireEvent.pointerDown(pane, { button: 0, clientX: 20, clientY: 20, metaKey: false, ctrlKey: false, altKey: false, shiftKey: false });
        window.dispatchEvent(new PointerEvent("pointerup", { button: 0, clientX: 20, clientY: 20, metaKey: false, ctrlKey: false, altKey: false, shiftKey: false, bubbles: true }));
      });

      await waitFor(() => expect(actionEvents).toHaveLength(1));
      const detail = actionEvents[0]!.detail;
      expect(detail.remote).toBe(true);
      expect(detail.token).toMatchObject({ type: "file", path: "/home/u/proj/src/main.rs" });
      expect((detail.token as any).absolutePath).toBeUndefined();
      // No local-disk resolution and no fetch until the user picks Open.
      expect(tauriCoreMocks.invoke.mock.calls.some(([command]) => command === "cmd_file_preview_resolve")).toBe(false);
      expect(tauriCoreMocks.invoke.mock.calls.some(([command]) => command === "cmd_paired_file_fetch")).toBe(false);

      await act(async () => { await detail.open(false); });
      const fetchCalls = tauriCoreMocks.invoke.mock.calls.filter(([command]) => command === "cmd_paired_file_fetch");
      expect(fetchCalls).toHaveLength(1);
      expect(fetchCalls[0]?.[1]).toMatchObject({ workspaceId: "daemon:host-1:proj", path: "/home/u/proj/src/main.rs" });
    } finally {
      window.removeEventListener("ferryx:terminal-file-link-actions", onAction);
      unmount();
    }
  });

  it("offers remote Open/Copy actions (no local-disk actions) for a path printed by an SSH shell", async () => {
    saveBrowserSettings({ showTerminalLinkActions: true });
    const actionEvents: Array<CustomEvent<TerminalFileLinkActionDetail>> = [];
    const onAction = (e: Event) => actionEvents.push(e as CustomEvent<TerminalFileLinkActionDetail>);
    window.addEventListener("ferryx:terminal-file-link-actions", onAction);
    const cachePath = "/Users/me/Library/Caches/ferryx/remote-files/0123abcd/run.png";
    const session = { ...createSession("session-ssh-actions", "daemon-ssh-actions"), workspaceId: "ssh:act", cwd: "/srv/app" };
    setSessionMouseTracking("daemon-ssh-actions", false);
    tauriCoreMocks.invoke.mockImplementation(async (command, args: any) => {
      if (command === "cmd_native_terminal_attach") {
        return { cellWidthPx: 10, cellHeightPx: 20, cursorCol: 0, cursorRow: 0, cols: 80, rows: 24 };
      }
      if (command === "cmd_native_terminal_hyperlink_at") return null;
      if (command === "cmd_native_terminal_line_at") return { text: "/srv/app/out/run.png", col: 2, row: 0 };
      if (command === "cmd_remote_file_fetch") {
        return { localPath: cachePath, remotePath: "/srv/app/out/run.png", byteLength: 3 };
      }
      if (command === "cmd_file_preview_resolve") return { resolvedPath: args.path, exists: true, isDirectory: false };
      return undefined;
    });

    const { getByTestId, unmount } = await renderNative(<NativeTerminalPane session={session} />);
    try {
      const pane = getByTestId("native-terminal-pane");
      vi.spyOn(getByTestId("native-terminal-viewport"), "getBoundingClientRect").mockReturnValue(new DOMRect(0, 0, 800, 480));
      act(() => {
        fireEvent.pointerDown(pane, { button: 0, clientX: 20, clientY: 20, metaKey: false, ctrlKey: false, altKey: false, shiftKey: false });
        window.dispatchEvent(new PointerEvent("pointerup", { button: 0, clientX: 20, clientY: 20, metaKey: false, ctrlKey: false, altKey: false, shiftKey: false, bubbles: true }));
      });

      await waitFor(() => expect(actionEvents).toHaveLength(1));
      const detail = actionEvents[0]!.detail;
      expect(detail.remote).toBe(true);
      expect((detail.token as any).absolutePath).toBeUndefined();
      expect(tauriCoreMocks.invoke.mock.calls.some(([command]) => command === "cmd_remote_file_fetch")).toBe(false);

      await act(async () => { await detail.open(false); });
      const fetchCalls = tauriCoreMocks.invoke.mock.calls.filter(([command]) => command === "cmd_remote_file_fetch");
      expect(fetchCalls).toHaveLength(1);
      expect(fetchCalls[0]?.[1]).toEqual({ workspaceId: "ssh:act", path: "/srv/app/out/run.png", cwd: "/srv/app" });
    } finally {
      window.removeEventListener("ferryx:terminal-file-link-actions", onAction);
      unmount();
    }
  });

  it("fetches an OSC 8 file://<remote-host>/abs hyperlink in an SSH session by its absolute path", async () => {
    toastMocks.error.mockClear();
    const session = { ...createSession("term-session-ssh-osc8", "daemon-ssh-osc8"), workspaceId: "ssh:osc", cwd: "/srv/app" };
    tauriCoreMocks.invoke.mockImplementation(async (command, args: any) => {
      if (command === "cmd_native_terminal_attach") {
        return { cellWidthPx: 10, cellHeightPx: 20, cursorCol: 0, cursorRow: 0, cols: 80, rows: 24 };
      }
      if (command === "cmd_native_terminal_hyperlink_at") return "file://remote-box/srv/app/out/run.png";
      if (command === "cmd_native_terminal_line_at") return { text: "plain", col: 0, row: 0 };
      if (command === "cmd_remote_file_fetch") {
        return { localPath: "/cache/remote-files/x/run.png", remotePath: "/srv/app/out/run.png", byteLength: 3 };
      }
      if (command === "cmd_file_preview_resolve") return { resolvedPath: args.path, exists: true, isDirectory: false };
      return undefined;
    });

    const { getByTestId, unmount } = await renderNative(<NativeTerminalPane session={session} />);
    try {
      const pane = getByTestId("native-terminal-pane");
      vi.spyOn(getByTestId("native-terminal-viewport"), "getBoundingClientRect").mockReturnValue(new DOMRect(0, 0, 800, 480));
      act(() => {
        fireEvent.pointerDown(pane, { button: 0, clientX: 20, clientY: 20, metaKey: true, ctrlKey: true, shiftKey: false });
        window.dispatchEvent(new PointerEvent("pointerup", { button: 0, clientX: 20, clientY: 20, metaKey: true, ctrlKey: true, shiftKey: false, bubbles: true }));
      });

      await waitFor(() => {
        const fetchCalls = tauriCoreMocks.invoke.mock.calls.filter(([command]) => command === "cmd_remote_file_fetch");
        expect(fetchCalls).toHaveLength(1);
        expect(fetchCalls[0]?.[1]).toMatchObject({ workspaceId: "ssh:osc", path: "/srv/app/out/run.png" });
      });
    } finally {
      unmount();
    }
  });

  it("lets the actions popover override the configured editor with the system app", async () => {
    saveBrowserSettings({ showTerminalLinkActions: true });
    window.localStorage.setItem("ferryx.terminal.fileLinkEditor", "vscode");
    const actionEvents: Array<CustomEvent<TerminalFileLinkActionDetail>> = [];
    const onAction = (e: Event) => actionEvents.push(e as CustomEvent<TerminalFileLinkActionDetail>);
    window.addEventListener("ferryx:terminal-file-link-actions", onAction);
    const session = createSession("session-editor-override", "daemon-editor-override");
    setSessionMouseTracking("daemon-editor-override", false);
    tauriCoreMocks.invoke.mockImplementation(async (command) => {
      if (command === "cmd_native_terminal_attach") {
        return { cellWidthPx: 10, cellHeightPx: 20, cursorCol: 0, cursorRow: 0, cols: 80, rows: 24 };
      }
      if (command === "cmd_native_terminal_hyperlink_at") return null;
      if (command === "cmd_native_terminal_line_at") return { text: "src/a.ts", col: 0, row: 0 };
      if (command === "cmd_file_preview_resolve") throw new Error("unresolvable");
      if (command === "cmd_open_file_path") return true;
      return undefined;
    });

    const { getByTestId, unmount } = await renderNative(<NativeTerminalPane session={session} />);
    try {
      const pane = getByTestId("native-terminal-pane");
      vi.spyOn(getByTestId("native-terminal-viewport"), "getBoundingClientRect").mockReturnValue(new DOMRect(0, 0, 800, 480));
      act(() => {
        fireEvent.pointerDown(pane, { button: 0, clientX: 20, clientY: 20, metaKey: false, ctrlKey: false, altKey: false, shiftKey: false });
        window.dispatchEvent(new PointerEvent("pointerup", { button: 0, clientX: 20, clientY: 20, metaKey: false, ctrlKey: false, altKey: false, shiftKey: false, bubbles: true }));
      });
      await waitFor(() => expect(actionEvents).toHaveLength(1));
      expect((actionEvents[0]!.detail.token as any).absolutePath).toBeUndefined();

      await act(async () => { await actionEvents[0]!.detail.open(true, { editor: "system" }); });
      const openCalls = tauriCoreMocks.invoke.mock.calls.filter(([command]) => command === "cmd_open_file_path");
      expect(openCalls).toHaveLength(1);
      expect(openCalls[0]?.[1]).toMatchObject({ path: "src/a.ts", editor: "system" });

      await act(async () => { await actionEvents[0]!.detail.open(true); });
      const after = tauriCoreMocks.invoke.mock.calls.filter(([command]) => command === "cmd_open_file_path");
      expect(after[1]?.[1]).toMatchObject({ editor: "vscode" });
    } finally {
      window.localStorage.removeItem("ferryx.terminal.fileLinkEditor");
      window.removeEventListener("ferryx:terminal-file-link-actions", onAction);
      unmount();
    }
  });

  it("dispatches terminal link actions on plain click unless mouse tracking is enabled", async () => {
    saveBrowserSettings({ showTerminalLinkActions: true });
    const actionEvents: Array<CustomEvent<TerminalFileLinkActionDetail>> = [];
    const onAction = (e: Event) => actionEvents.push(e as CustomEvent<TerminalFileLinkActionDetail>);
    window.addEventListener("ferryx:terminal-file-link-actions", onAction);

    const session = createSession("session-test-d", "session-test-d");
    setSessionMouseTracking("session-test-d", false);

    tauriCoreMocks.invoke.mockImplementation(async (command, _args: any) => {
      if (command === "cmd_native_terminal_attach") {
        return { cellWidthPx: 10, cellHeightPx: 20, cursorCol: 0, cursorRow: 0, cols: 80, rows: 24 };
      }
      if (command === "cmd_native_terminal_hyperlink_at") {
        return null;
      }
      if (command === "cmd_native_terminal_line_at") {
        return { text: "src/a.ts", col: 0, row: 0 };
      }
      if (command === "cmd_file_preview_resolve") {
        return { resolvedPath: "/workspace/src/a.ts", exists: true, isDirectory: false };
      }
      return undefined;
    });

    const { getByTestId, unmount } = await renderNative(<NativeTerminalPane session={session} />);
    const pane = getByTestId("native-terminal-pane");
    const viewport = getByTestId("native-terminal-viewport");
    vi.spyOn(viewport, "getBoundingClientRect").mockReturnValue(new DOMRect(0, 0, 800, 480));

    // First plain click (mouse tracking disabled)
    act(() => {
      fireEvent.pointerDown(pane, {
        button: 0,
        clientX: 20,
        clientY: 20,
        metaKey: false,
        ctrlKey: false,
        altKey: false,
        shiftKey: false,
      });
      window.dispatchEvent(
        new PointerEvent("pointerup", {
          button: 0,
          clientX: 20,
          clientY: 20,
          metaKey: false,
          ctrlKey: false,
          altKey: false,
          shiftKey: false,
          bubbles: true,
        }),
      );
    });

    await waitFor(() => {
      expect(actionEvents).toHaveLength(1);
    });
    expect((actionEvents[0]?.detail?.token as any)?.path).toBe("src/a.ts");
    expect((actionEvents[0]?.detail?.token as any)?.absolutePath).toBe("/workspace/src/a.ts");

    // Enable mouse tracking for that session
    setSessionMouseTracking("session-test-d", true);

    // Second plain click (mouse tracking enabled -> dispatches nothing)
    act(() => {
      fireEvent.pointerDown(pane, {
        button: 0,
        clientX: 20,
        clientY: 20,
        metaKey: false,
        ctrlKey: false,
        altKey: false,
        shiftKey: false,
      });
      window.dispatchEvent(
        new PointerEvent("pointerup", {
          button: 0,
          clientX: 20,
          clientY: 20,
          metaKey: false,
          ctrlKey: false,
          altKey: false,
          shiftKey: false,
          bubbles: true,
        }),
      );
    });

    // Disable mouse tracking again
    setSessionMouseTracking("session-test-d", false);

    // Third plain click (mouse tracking disabled again -> dispatches second action)
    act(() => {
      fireEvent.pointerDown(pane, {
        button: 0,
        clientX: 20,
        clientY: 20,
        metaKey: false,
        ctrlKey: false,
        altKey: false,
        shiftKey: false,
      });
      window.dispatchEvent(
        new PointerEvent("pointerup", {
          button: 0,
          clientX: 20,
          clientY: 20,
          metaKey: false,
          ctrlKey: false,
          altKey: false,
          shiftKey: false,
          bubbles: true,
        }),
      );
    });

    await waitFor(() => {
      expect(actionEvents.length).toBeGreaterThanOrEqual(2);
    });

    await waitFor(() => {
      expect(
        tauriCoreMocks.invoke.mock.calls.filter((c) => c[0] === "cmd_file_preview_resolve").length,
      ).toBe(2);
    });

    expect(actionEvents).toHaveLength(2);
    expect(
      tauriCoreMocks.invoke.mock.calls.filter((c) => c[0] === "cmd_file_preview_resolve").length,
    ).toBe(2);

    window.removeEventListener("ferryx:terminal-file-link-actions", onAction);
    setSessionMouseTracking("session-test-d", false);
    unmount();
  });

  it("shows no link hint for prose like I/O in an SSH pane but still hints a real remote path", async () => {
    // One pane, one line: "I/O" at cols 0-2, "out/run.png" at cols 4-14. Hover the prose
    // first, then the path; the path's hint proves the hover pipeline ran end to end, and
    // the recorded hint history proves the prose token never produced one.
    const session = { ...createSession("ssh-hint", "ssh-hint-backend"), workspaceId: "ssh:hint", cwd: "/srv/app" };
    const line = "I/O out/run.png";
    tauriCoreMocks.invoke.mockImplementation(async (command, args: any) => {
      if (command === "cmd_native_terminal_attach") {
        return { cellWidthPx: 10, cellHeightPx: 20, cursorCol: 0, cursorRow: 0, cols: 80, rows: 24 };
      }
      if (command === "cmd_native_terminal_hyperlink_at") return null;
      if (command === "cmd_native_terminal_line_at") return { text: line, col: args.col, row: 0 };
      return undefined;
    });
    const view = await renderNative(<NativeTerminalPane session={session} />);
    vi.spyOn(view.getByTestId("native-terminal-viewport"), "getBoundingClientRect").mockReturnValue(new DOMRect(0, 0, 800, 480));
    const pane = view.getByTestId("native-terminal-pane");
    const hints: string[] = [];
    const observer = new MutationObserver(() => {
      const hint = view.queryByTestId("terminal-link-hint");
      if (hint) hints.push(hint.getAttribute("style") ?? "");
    });
    observer.observe(pane, { childList: true, subtree: true, attributes: true });

    await act(async () => {
      fireEvent.pointerMove(pane, { pointerId: 1, clientX: 5, clientY: 10, metaKey: true, ctrlKey: true, buttons: 0 });
    });
    await act(async () => {
      fireEvent.pointerMove(pane, { pointerId: 1, clientX: 85, clientY: 10, metaKey: true, ctrlKey: true, buttons: 0 });
    });
    await waitFor(() => expect(view.getByTestId("terminal-link-hint").textContent).toMatch(/click to open file/));
    observer.disconnect();

    // Every hint ever rendered started at the path's column (col 4), never at "I/O" (col 0).
    expect(hints.length).toBeGreaterThan(0);
    const lefts = hints.map((style) => Number(/left:\s*(-?\d+(?:\.\d+)?)px/.exec(style)?.[1] ?? NaN));
    expect(lefts.every((left) => Number.isFinite(left) && left > 0)).toBe(true);
    view.unmount();
  });

  it("shows hover hint when resolve exists:true and hides underline when exists:false", async () => {
    const session1 = createSession("hover-hint-session-1", "hover-hint-backend-1");
    tauriCoreMocks.invoke.mockImplementation(async (command, _args: any) => {
      if (command === "cmd_native_terminal_attach") {
        return { cellWidthPx: 10, cellHeightPx: 20, cursorCol: 0, cursorRow: 0, cols: 80, rows: 24 };
      }
      if (command === "cmd_native_terminal_line_at") {
        return { text: "src/a.ts plain", col: 0, row: 0 };
      }
      if (command === "cmd_file_preview_resolve") {
        return { resolvedPath: "/abs/src/a.ts", exists: true, isDirectory: false };
      }
      return undefined;
    });

    const view1 = await renderNative(<NativeTerminalPane session={session1} />);
    const pane1 = view1.getByTestId("native-terminal-pane");
    vi.spyOn(view1.getByTestId("native-terminal-viewport"), "getBoundingClientRect")
      .mockReturnValue(new DOMRect(0, 0, 800, 480));

    await act(async () => {
      fireEvent.pointerMove(pane1, {
        pointerId: 1,
        clientX: 20,
        clientY: 10,
        metaKey: true,
        ctrlKey: true,
        buttons: 0,
      });
    });

    await waitFor(() => {
      const hint = view1.getByTestId("terminal-link-hint");
      expect(hint.textContent).toMatch(/click to open file/);
    });
    view1.unmount();

    // Now test with exists: false
    const session2 = createSession("hover-hint-session-2", "hover-hint-backend-2");
    tauriCoreMocks.invoke.mockImplementation(async (command, _args: any) => {
      if (command === "cmd_native_terminal_attach") {
        return { cellWidthPx: 10, cellHeightPx: 20, cursorCol: 0, cursorRow: 0, cols: 80, rows: 24 };
      }
      if (command === "cmd_native_terminal_line_at") {
        return { text: "src/missing.ts plain", col: 0, row: 0 };
      }
      if (command === "cmd_file_preview_resolve") {
        return { resolvedPath: "/abs/src/missing.ts", exists: false, isDirectory: false };
      }
      return undefined;
    });

    const view2 = await renderNative(<NativeTerminalPane session={session2} />);
    const pane2 = view2.getByTestId("native-terminal-pane");
    vi.spyOn(view2.getByTestId("native-terminal-viewport"), "getBoundingClientRect")
      .mockReturnValue(new DOMRect(0, 0, 800, 480));

    await act(async () => {
      fireEvent.pointerMove(pane2, {
        pointerId: 1,
        clientX: 20,
        clientY: 10,
        metaKey: true,
        ctrlKey: true,
        buttons: 0,
      });
    });

    await waitFor(() => {
      const calls = tauriCoreMocks.invoke.mock.calls.filter(
        ([c, a]) => c === "cmd_file_preview_resolve" && a?.path === "src/missing.ts",
      );
      expect(calls.length).toBeGreaterThanOrEqual(1);
    });

    expect(view2.queryByTestId("terminal-link-underline")).toBeNull();
    view2.unmount();
  });

  describe("session interaction event dispatch", () => {
    let interacted: string[] = [];
    const listener = (event: Event) => {
      const detail = (event as CustomEvent<{ sessionId?: string }>).detail;
      if (detail?.sessionId) interacted.push(detail.sessionId);
    };

    beforeEach(() => {
      interacted = [];
      window.addEventListener("ferryx:session-interacted", listener);
    });

    afterEach(() => {
      cleanup();
      window.removeEventListener("ferryx:session-interacted", listener);
    });

    it("dispatches ferryx:session-interacted on user input", async () => {
      const session = createSession("session-interact-input");
      const { getByTestId } = await renderNative(<NativeTerminalPane sessionId="session-interact-input" session={session} />);
      const textarea = getByTestId("native-terminal-focus-sink");
      act(() => {
        fireEvent.input(textarea, { target: { value: "a" } });
      });
      expect(interacted).toContain("session-interact-input");
    });

    it("dispatches ferryx:session-interacted on paste", async () => {
      const session = createSession("session-interact-paste");
      const { getByTestId } = await renderNative(<NativeTerminalPane sessionId="session-interact-paste" session={session} />);
      const textarea = getByTestId("native-terminal-focus-sink");
      act(() => {
        fireEvent.paste(textarea, { clipboardData: { getData: () => "text" } });
      });
      expect(interacted).toContain("session-interact-paste");
    });

    it("dispatches ferryx:session-interacted on pointer down", async () => {
      const session = createSession("session-interact-pointer");
      const { getByTestId } = await renderNative(<NativeTerminalPane sessionId="session-interact-pointer" session={session} />);
      const pane = getByTestId("native-terminal-pane");
      act(() => {
        fireEvent.pointerDown(pane);
      });
      expect(interacted).toContain("session-interact-pointer");
    });

    it("dispatches ferryx:session-interacted on native terminal focus", async () => {
      const session = createSession("frontend-focus-session", "backend-focus-session");
      await renderNative(<NativeTerminalPane sessionId="frontend-focus-session" session={session} />);
      act(() => {
        nativeTerminalEventMocks.focusListeners.forEach((fn) => fn("backend-focus-session"));
      });
      expect(interacted).toContain("frontend-focus-session");
    });
  });
});


describe("NativeTerminalPane keyboard copy mode", () => {
  let restorePaneRect: () => void;
  beforeEach(() => {
    resetNativeTerminalPaneForTest();
    resetNativeTerminalLifecycleForTest();
    restorePaneRect = stubPaneRect();
    tauriCoreMocks.invoke.mockReset();
    tauriCoreMocks.invoke.mockImplementation(async (cmd) => {
      if (cmd === "cmd_native_terminal_cursor") {
        return { col: 0, row: 3, screenRow: 3, viewportTopRow: 0, scrollbackPrunedRows: 0 };
      }
      return undefined;
    });
    tauriCoreMocks.isTauri.mockReset();
    tauriCoreMocks.isTauri.mockReturnValue(true);
    tauriWindowMocks.reset();
    vi.stubGlobal("ResizeObserver", MockResizeObserver);
  });

  afterEach(() => {
    restorePaneRect();
    cleanup();
    resetNativeTerminalPaneForTest();
    resetNativeTerminalLifecycleForTest();
    vi.unstubAllGlobals();
  });

  const commandCalls = (cmd: string) => tauriCoreMocks.invoke.mock.calls.filter(([name]) => name === cmd);

  async function renderInCopyMode(id: string) {
    const session = createSession(id);
    const view = await renderNative(<NativeTerminalPane sessionId={id} session={session} />);
    const sink = view.getByTestId("native-terminal-focus-sink");
    sink.focus();
    act(() => {
      window.dispatchEvent(new CustomEvent("ferryx:terminal-copy-mode", { detail: { sessionId: id } }));
    });
    await waitFor(() => expect(commandCalls("cmd_native_terminal_select")).toHaveLength(1));
    expect(view.getByTestId("terminal-copy-mode-badge").textContent).toBe("COPY");
    tauriCoreMocks.invoke.mockClear();
    return { ...view, sink };
  }

  it("entering copy mode stops PTY forwarding", async () => {
    const { sink } = await renderInCopyMode("term-session-copy-mode-forwarding");

    act(() => {
      fireEvent.keyDown(sink, { key: "j" });
      fireEvent.keyDown(sink, { key: "Enter" });
      fireEvent.keyDown(sink, { key: "c", ctrlKey: true });
      document.dispatchEvent(new KeyboardEvent("keydown", { key: "x", bubbles: true, cancelable: true }));
      fireEvent.input(sink, { target: { value: "z" } });
    });

    // "j" is a motion: it moves the selection instead of reaching the PTY.
    await waitFor(() => expect(commandCalls("cmd_native_terminal_select").length).toBeGreaterThanOrEqual(1));
    expect(commandCalls("cmd_native_terminal_send_input")).toEqual([]);
  });

  it("IME composition keys never act as motions", async () => {
    const { sink } = await renderInCopyMode("term-session-copy-mode-ime");

    act(() => {
      fireEvent.compositionStart(sink);
      fireEvent.keyDown(sink, { key: "j", isComposing: true });
      fireEvent.keyDown(sink, { key: "k", keyCode: 229 });
      fireEvent.compositionEnd(sink, { data: "ㅓ" });
    });
    await act(async () => undefined);

    expect(commandCalls("cmd_native_terminal_cursor")).toEqual([]);
    expect(commandCalls("cmd_native_terminal_select")).toEqual([]);
    // The committed text is not PTY input either while copy mode owns the keyboard.
    expect(commandCalls("cmd_native_terminal_send_input")).toEqual([]);
  });
});

