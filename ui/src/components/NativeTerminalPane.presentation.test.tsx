import { act, cleanup, fireEvent, render } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { NativeTerminalPane, resetNativeTerminalPaneForTest } from "./NativeTerminalPane";
import { resetNativeTerminalLifecycleForTest, subscribeNativeTerminalPresentation } from "../lib/nativeTerminalLifecycle";
import type { TerminalSession } from "../lib/types";
import { deserializeWorkspaceState, WORKSPACE_SESSION_VERSION } from "../lib/sessionPersistence";
import * as shortcuts from "../lib/shortcuts";
import * as switchDebugModule from "../lib/switchDebug";

const bridge = vi.hoisted(() => ({
  invoke: vi.fn<(command: string, args?: Record<string, unknown>) => Promise<unknown>>(),
  listeners: new Map<string, Set<(event: { payload: unknown }) => void>>(),
}));

vi.mock("@tauri-apps/api/core", () => ({
  invoke: async (command: string, args?: Record<string, unknown>) => {
    const result = await bridge.invoke(command, args);
    return command === "cmd_native_terminal_set_bounds" && result && typeof result === "object"
      ? { attachTuple: args?.attachTuple, ...result }
      : result;
  },
  isTauri: () => true,
}));
vi.mock("../lib/localSplitLifecycle", async (original) => ({
  ...await original<typeof import("../lib/localSplitLifecycle")>(),
  persistNativeBinding: async (owner: TerminalSession) => {
    await Promise.resolve();
    persistedBindings.set(owner.id, structuredClone(owner));
  },
}));
const persistedBindings = new Map<string, TerminalSession>();
vi.mock("@tauri-apps/api/window", () => ({
  getCurrentWindow: () => ({ onDragDropEvent: async () => () => undefined }),
}));
vi.mock("@tauri-apps/api/event", () => ({
  listen: async (name: string, handler: (event: { payload: unknown }) => void) => {
    const handlers = bridge.listeners.get(name) ?? new Set();
    handlers.add(handler);
    bridge.listeners.set(name, handlers);
    return () => { handlers.delete(handler); };
  },
}));
vi.mock("../lib/tauri", async (original) => ({
  ...await original<typeof import("../lib/tauri")>(),
  onNativeTerminalFocus: async () => () => undefined,
  onNativeTerminalPaste: async () => () => undefined,
  onNativeTerminalCopyOrInterrupt: async () => () => undefined,
  onNativeTerminalScrollbar: async () => () => undefined,
  setNativeTerminalScrollbarOverlay: async () => undefined,
  setNativeTerminalAttentionFrame: async () => undefined,
}));

const PRESENTED = {
  presented: true,
  cursorCol: 0,
  cursorRow: 0,
  cellWidthPx: 8,
  cellHeightPx: 16,
};

function session(backendSessionId: string | null = "backend-a"): TerminalSession {
  return {
    id: "pane-a",
    cwd: "/workspace",
    workspaceId: "ws-main",
    worktree: { wsId: "ws-main", slug: "main" },
    backendSessionId,
    lifecycle: backendSessionId ? "working" : "exited",
  };
}

function commands(name: string) {
  return bridge.invoke.mock.calls.filter(([command]) => command === name);
}

beforeEach(() => {
  persistedBindings.clear();
  bridge.listeners.clear();
  vi.stubGlobal("navigator", { platform: "MacIntel", userAgent: "Macintosh" });
  vi.spyOn(HTMLElement.prototype, "getBoundingClientRect")
    .mockReturnValue(new DOMRect(10, 20, 800, 600));
  resetNativeTerminalLifecycleForTest();
  resetNativeTerminalPaneForTest();
  bridge.invoke.mockReset();
  bridge.invoke.mockImplementation(async (command) =>
    command === "cmd_native_terminal_set_bounds" ? PRESENTED : undefined,
  );
});

afterEach(async () => {
  await act(async () => { cleanup(); });
  document.querySelectorAll('[data-presentation-test-overlay]').forEach((node) => node.remove());
  resetNativeTerminalLifecycleForTest();
  resetNativeTerminalPaneForTest();
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

function dialog() {
  const overlay = document.createElement("div");
  overlay.setAttribute("role", "dialog");
  overlay.setAttribute("data-presentation-test-overlay", "");
  return overlay;
}

describe("native terminal presentation retention", () => {
  it.each(["saved", "completed spawn"])("binds the live backend instead of a stale %s tuple", async (source) => {
    // Given: backend replacement retains the previous completed attachment tuple.
    const oldTuple = {
      backendSessionId: "backend-a", incarnation: "life-a", daemonEpoch: "epoch-a",
      frontendSessionId: "pane-a", paneIdentity: "pane-a", bindingKey: "backend-a:epoch-a:0::life-a", attemptGeneration: 3,
    };
    const owner: TerminalSession = {
      ...session("backend-b"), incarnation: "life-b", daemonEpoch: "epoch-b",
      ...(source === "saved" ? { attachTuple: oldTuple } : { spawnIntent: {
        requestId: "completed", prepared: null, generation: 3, createSent: true,
        cancelRequested: false, ready: true, bindingPersisted: true, attachTuple: oldTuple,
      } }),
    };

    // When: the pane binds the current authoritative backend after replacement.
    const view = render(<NativeTerminalPane session={owner} />);
    await act(async () => {});

    // Then: persistence, dispatch, and presentation use the same fresh seven-field identity.
    const expectedTuple = {
      backendSessionId: "backend-b", incarnation: "life-b", daemonEpoch: "epoch-b",
      frontendSessionId: "pane-a", paneIdentity: "pane-a", bindingKey: "backend-b:epoch-b:0::life-b", attemptGeneration: 4,
    };
    expect(commands("cmd_native_terminal_attach")).toHaveLength(1);
    expect(commands("cmd_native_terminal_attach")[0][1]).toEqual(expect.objectContaining({
      sessionId: "backend-b", attachTuple: expectedTuple,
    }));
    expect(persistedBindings.get(owner.id)?.attachTuple).toEqual(expectedTuple);
    expect(view.getByTestId("native-terminal-pane").getAttribute("data-native-terminal-presented")).toBe("true");
  });

  it.each([false, true])("binds a completed spawn through authoritative handover restoration (retained intent %s)", async (retainIntent) => {
    // Given: a completed split has a persisted tuple from the predecessor epoch.
    const oldTuple = {
      backendSessionId: "backend-a", incarnation: "life-a", daemonEpoch: "epoch-a",
      frontendSessionId: "pane-a", paneIdentity: "pane-a", bindingKey: "backend-a:epoch-a:0::life-a", attemptGeneration: 3,
    };
    const intent = {
      requestId: "completed", prepared: null, generation: 3, createSent: true,
      cancelRequested: false, ready: true, bindingPersisted: true, attachTuple: oldTuple,
    };
    const restored = deserializeWorkspaceState("ws-main", {
      version: WORKSPACE_SESSION_VERSION,
      timestamp: 0, activeWorkspaceId: "ws-main",
      workspaces: {
        "ws-main": {
          workspaceId: "ws-main", repoRoot: "/workspace", worktrees: [], activeWorktreePath: null,
          layout: {
            splitMode: "none", primaryTabId: "tab-a", secondaryTabId: null, activeTabId: "tab-a",
            tabs: [{ id: "tab-a", kind: "terminal", label: "main", terminal: {
              primarySessionId: "pane-a", paneTree: { type: "leaf", leafId: "leaf-a" },
              activeLeafId: "leaf-a", expandedLeafId: null, sessionIdsByLeafId: { "leaf-a": "pane-a" },
            } }],
          },
          terminalSessions: {
            "pane-a": { localSessionId: "pane-a", backendSessionId: "backend-a", cwd: "/workspace", worktreePath: "/workspace", createdAt: 0,
              daemonEpoch: "epoch-a", incarnation: "life-a", attachTuple: oldTuple, spawnIntent: intent },
          },
        },
      },
    }, {
      authoritative: true, daemonEpoch: "epoch-b",
      sessions: [{ sessionId: "backend-a", incarnation: "life-a", daemonEpoch: "epoch-b", running: true }],
    });
    const owner = restored?.sessions["pane-a"];
    if (!owner) throw new Error("Restored pane missing");
    expect(owner.spawnIntent).toBeUndefined();
    expect(owner.daemonEpoch).toBe("epoch-b");
    const paneOwner = retainIntent ? { ...owner, spawnIntent: intent } : owner;

    // When: the restored session reaches the real pane's durable binding path.
    const view = render(<NativeTerminalPane session={paneOwner} />);
    await act(async () => {});

    // Then: only the seven-field replacement tuple is dispatched and persisted.
    const expectedTuple = { ...oldTuple, daemonEpoch: "epoch-b", bindingKey: "backend-a:epoch-b:0::life-a", attemptGeneration: 4 };
    expect(persistedBindings.get(owner.id)?.attachTuple).toEqual(expectedTuple);
    expect(commands("cmd_native_terminal_attach")).toHaveLength(1);
    expect(commands("cmd_native_terminal_attach")[0][1]?.attachTuple).toEqual(expectedTuple);
    expect(view.getByTestId("native-terminal-pane").getAttribute("data-native-terminal-presented")).toBe("true");
  });

  it("refreshes a completed spawn tuple on forced input recovery", async () => {
    // Given: a presented ready spawn needs native reattachment before input can resume.
    vi.spyOn(console, "error").mockImplementation(() => undefined);
    const tuple = {
      backendSessionId: "backend-a", incarnation: "life-a", daemonEpoch: "epoch-a",
      frontendSessionId: "pane-a", paneIdentity: "pane-a", bindingKey: "backend-a:epoch-a:0::life-a", attemptGeneration: 3,
    };
    const owner: TerminalSession = { ...session(), incarnation: "life-a", daemonEpoch: "epoch-a", spawnIntent: {
      requestId: "completed", prepared: null, generation: 3, createSent: true,
      cancelRequested: false, ready: true, bindingPersisted: true, attachTuple: tuple,
    } };
    bridge.invoke.mockImplementation(async (command) => {
      if (command === "cmd_native_terminal_send_input") throw { code: "SESSION_NOT_FOUND", message: "Surface missing", details: { inputWritten: false } };
      return command === "cmd_native_terminal_set_bounds" ? PRESENTED : undefined;
    });
    const view = render(<NativeTerminalPane session={owner} />);
    await act(async () => {});
    expect(commands("cmd_native_terminal_attach")[0][1]?.attachTuple).toEqual({ ...tuple, attemptGeneration: 4 });
    // When: input failure invokes the real pane's forced reattachment path.
    await act(async () => {
      fireEvent.keyDown(view.getByTestId("native-terminal-focus-sink"), { key: "x", code: "KeyX" });
    });

    // Then: the exact identity is retained with a fresh fenced attempt generation.
    const replacement = { ...tuple, attemptGeneration: 5 };
    expect(commands("cmd_native_terminal_attach")).toHaveLength(2);
    expect(commands("cmd_native_terminal_attach")[1][1]?.attachTuple).toEqual(replacement);
    expect(persistedBindings.get(owner.id)?.attachTuple).toEqual(replacement);
    expect(view.getByTestId("native-terminal-pane").getAttribute("data-native-terminal-presented")).toBe("true");
  });

  it("dispatches bounded geometry after a matching presentation outlives startup", async () => {
    // Given: the session and emitted receipt share all seven tuple fields.
    let nowMs = 0;
    vi.spyOn(performance, "now").mockImplementation(() => nowMs);
    const owner: TerminalSession = { ...session(), incarnation: "life-a", daemonEpoch: "epoch-a" };
    let acceptPresentation: () => void = () => undefined;
    const presented = new Promise<void>((resolve) => { acceptPresentation = resolve; });
    const unsubscribe = subscribeNativeTerminalPresentation({
      frontendSessionId: owner.id, paneIdentity: owner.id, backendSessionId: "backend-a",
      incarnation: "life-a", daemonEpoch: "epoch-a",
    }, acceptPresentation);
    const view = render(<NativeTerminalPane session={owner} />);
    await act(async () => { await presented; });
    unsubscribe();
    const tuple = persistedBindings.get(owner.id)?.attachTuple;
    expect(tuple).toBeDefined();
    expect(commands("cmd_native_terminal_set_bounds")).toHaveLength(1);
    expect(view.getByTestId("native-terminal-pane")).toHaveAttribute("data-native-terminal-presented", "true");
    let reportResize: () => void = () => undefined;
    const resized = new Promise<void>((resolve) => { reportResize = resolve; });
    bridge.invoke.mockImplementation(async (command) => {
      if (command === "cmd_native_terminal_set_bounds") {
        reportResize();
        return PRESENTED;
      }
      return undefined;
    });

    // When: geometry changes after the initial 15-second attempt deadline.
    nowMs = 16_000;
    vi.spyOn(HTMLElement.prototype, "getBoundingClientRect")
      .mockReturnValue(new DOMRect(10, 20, 800, 700));
    await act(async () => {
      fireEvent(window, new Event("resize"));
      await resized;
    });

    // Then: the real pane dispatch retains the exact tuple and operation cap.
    expect(commands("cmd_native_terminal_set_bounds")).toHaveLength(2);
    expect(commands("cmd_native_terminal_set_bounds").at(-1)?.[1]).toEqual(expect.objectContaining({
      sessionId: "backend-a", attachTuple: tuple,
      bounds: { x: 10, y: 20, width: 800, height: 700 }, remainingMs: 2_000,
    }));
  });

  it("does not steal dialog focus when an earlier attachment finishes", async () => {
    let finishAttach: () => void = () => undefined;
    const attachment = new Promise<void>((resolve) => { finishAttach = resolve; });
    bridge.invoke.mockImplementation(async (command) => {
      if (command === "cmd_native_terminal_attach") return attachment;
      return command === "cmd_native_terminal_set_bounds" ? PRESENTED : undefined;
    });
    render(<NativeTerminalPane session={session()} />);
    await act(async () => {});
    const overlay = dialog();
    const close = document.createElement("button");
    overlay.appendChild(close);
    await act(async () => {
      document.body.appendChild(overlay);
      close.focus();
    });
    await act(async () => { finishAttach(); });
    expect(document.activeElement).toBe(close);
    expect(commands("cmd_native_terminal_detach")).toHaveLength(0);
  });

  it("keeps a presented macOS surface under a dialog without accepting terminal keys", async () => {
    const view = render(<NativeTerminalPane session={session()} active />);
    await act(async () => {});
    expect(commands("cmd_native_terminal_set_bounds")).toHaveLength(1);
    await act(async () => { document.body.appendChild(dialog()); });
    expect(view.getByTestId("native-terminal-pane")).toHaveAttribute("data-native-terminal-visible", "true");
    expect(commands("cmd_native_terminal_detach")).toHaveLength(0);

    await act(async () => {
      fireEvent.keyDown(view.getByTestId("native-terminal-focus-sink"), { key: "x", code: "KeyX" });
    });
    expect(commands("cmd_native_terminal_send_input")).toHaveLength(0);
  });

  it("does not recover an in-flight input after a dialog takes ownership", async () => {
    let rejectInput: (error: unknown) => void = () => undefined;
    const inputResult = new Promise<never>((_resolve, reject) => { rejectInput = reject; });
    bridge.invoke.mockImplementation(async (command) => {
      if (command === "cmd_native_terminal_send_input") return inputResult;
      return command === "cmd_native_terminal_set_bounds" ? PRESENTED : undefined;
    });
    const view = render(<NativeTerminalPane session={session()} active />);
    await act(async () => {});
    fireEvent.keyDown(view.getByTestId("native-terminal-focus-sink"), { key: "x", code: "KeyX" });
    expect(commands("cmd_native_terminal_send_input")).toHaveLength(1);
    await act(async () => { document.body.appendChild(dialog()); });
    await act(async () => {
      rejectInput({ code: "SESSION_NOT_FOUND", message: "Gone", details: { inputWritten: false } });
    });
    expect(commands("cmd_native_terminal_attach")).toHaveLength(1);
    expect(commands("cmd_native_terminal_send_input")).toHaveLength(1);
  });

  it.each([
    {},
    { daemonEpoch: "epoch-a", remoteGeneration: 7, remoteConnectionState: "connected" as const },
  ])("retains a shown final frame on exit, blocks input, and releases it on unmount (%j)", async (identity) => {
    const view = render(<NativeTerminalPane session={{ ...session(), ...identity }} active />);
    await act(async () => {});
    const durableTuple = structuredClone(persistedBindings.get("pane-a")!.attachTuple!);
    expect(durableTuple.daemonEpoch).toBe(identity.daemonEpoch ?? "");
    expect(durableTuple.incarnation).toBeNull();
    expect(commands("cmd_native_terminal_set_bounds")).toHaveLength(1);
    await act(async () => { view.rerender(<NativeTerminalPane session={session(null)} active />); });

    expect(commands("cmd_native_terminal_detach")).toHaveLength(0);
    expect(commands("cmd_native_terminal_attach")).toHaveLength(1);
    expect(view.getByTestId("native-terminal-pane")).toHaveAttribute("data-native-terminal-presented", "true");
    await act(async () => {
      fireEvent.keyDown(view.getByTestId("native-terminal-focus-sink"), { key: "x", code: "KeyX" });
    });
    expect(commands("cmd_native_terminal_send_input")).toHaveLength(0);
    await act(async () => { view.unmount(); });
    expect(commands("cmd_native_terminal_detach")).toEqual([
      ["cmd_native_terminal_detach", { sessionId: "backend-a", attachTuple: durableTuple }],
    ]);
  });

  it.each([
    { daemonEpoch: "epoch-b", remoteGeneration: 1 },
    { daemonEpoch: "epoch-a", remoteGeneration: 2 },
  ])("rebinds the same backend ID and fences the previous attach completion (%j)", async (identity) => {
    let finishAttach!: () => void;
    const pendingAttach = new Promise<void>((resolve) => { finishAttach = resolve; });
    bridge.invoke.mockImplementation(async (command) => {
      if (command === "cmd_native_terminal_attach" && commands(command).length === 1) return pendingAttach;
      return command === "cmd_native_terminal_set_bounds" ? PRESENTED : undefined;
    });
    const onUnavailable = vi.fn();
    const view = render(<NativeTerminalPane session={{ ...session(), daemonEpoch: "epoch-a", remoteGeneration: 1 }} onBackendSessionUnavailable={onUnavailable} />);
    await act(async () => {});
    expect(commands("cmd_native_terminal_attach")).toHaveLength(1);
    await act(async () => {
      view.rerender(<NativeTerminalPane session={{ ...session(), ...identity }} onBackendSessionUnavailable={onUnavailable} />);
    });
    expect(commands("cmd_native_terminal_set_bounds")).toHaveLength(0);
    await act(async () => { finishAttach(); await pendingAttach; });
    expect(commands("cmd_native_terminal_attach")).toHaveLength(2);
    expect(commands("cmd_native_terminal_set_bounds")).toHaveLength(1);
    expect(commands("cmd_native_terminal_detach")).toHaveLength(0);
    expect(onUnavailable).not.toHaveBeenCalled();
    expect(view.getByTestId("native-terminal-pane")).toHaveAttribute("data-native-terminal-presented", "true");
  });

  it.each([
    { daemonEpoch: "epoch-b", remoteGeneration: 1 },
    { daemonEpoch: "epoch-a", remoteGeneration: 2 },
  ])("fences pending input recovery across a same-ID binding change (%j)", async (identity) => {
    let rejectInput!: (error: unknown) => void;
    const pendingInput = new Promise<never>((_resolve, reject) => { rejectInput = reject; });
    bridge.invoke.mockImplementation(async (command) => {
      if (command === "cmd_native_terminal_send_input") return pendingInput;
      return command === "cmd_native_terminal_set_bounds" ? PRESENTED : undefined;
    });
    const view = render(<NativeTerminalPane session={{ ...session(), daemonEpoch: "epoch-a", remoteGeneration: 1 }} />);
    await act(async () => {});
    fireEvent.keyDown(view.getByTestId("native-terminal-focus-sink"), { key: "x", code: "KeyX" });
    expect(commands("cmd_native_terminal_send_input")).toHaveLength(1);
    await act(async () => {
      view.rerender(<NativeTerminalPane session={{ ...session(), ...identity }} />);
    });
    expect(commands("cmd_native_terminal_attach")).toHaveLength(2);
    await act(async () => {
      rejectInput({ code: "SESSION_NOT_FOUND", message: "Gone", details: { inputWritten: false } });
    });
    expect(commands("cmd_native_terminal_attach")).toHaveLength(2);
    expect(commands("cmd_native_terminal_send_input")).toHaveLength(1);
    // The same session, bound anew: its user is told that the key was lost.
    expect(view.getByRole("alert")).toHaveTextContent("Your last input was not sent. Type it again.");
  });

  it("uncovers a pane whose first frame finishes after set_bounds gave up waiting", async () => {
    // Given: the GPU frame outlives the set_bounds wait, so the receipt is only deferred.
    bridge.invoke.mockImplementation(async (command) =>
      command === "cmd_native_terminal_set_bounds" ? { ...PRESENTED, presented: false, renderDeferred: true } : undefined,
    );
    const view = render(<NativeTerminalPane session={session()} />);
    await act(async () => {});
    const pane = view.getByTestId("native-terminal-pane");
    expect(pane).toHaveAttribute("data-native-terminal-presented", "false");
    const tuple = commands("cmd_native_terminal_set_bounds")[0][1]?.attachTuple as Record<string, unknown>;
    const emit = (attachTuple: Record<string, unknown>) => {
      for (const handler of bridge.listeners.get("pane_presentation_receipt") ?? []) {
        handler({ payload: { attachTuple, presented: true } });
      }
    };

    // When: a receipt for an older attempt arrives, then the frame for the live binding completes.
    await act(async () => { emit({ ...tuple, attemptGeneration: Number(tuple.attemptGeneration) - 1 }); });
    expect(pane).toHaveAttribute("data-native-terminal-presented", "false");
    await act(async () => { emit(tuple); });

    // Then: only the live binding's completion lifts the opaque cover, with no click or resize.
    expect(pane).toHaveAttribute("data-native-terminal-presented", "true");
    expect(commands("cmd_native_terminal_set_bounds")).toHaveLength(1);
  });

  it("does no work for a repeated receipt of a consumed tuple until bounds are re-sent or a waiter needs it", async () => {
    // Given: a pane whose first frame was announced by a receipt after a deferred set_bounds.
    bridge.invoke.mockImplementation(async (command) =>
      command === "cmd_native_terminal_set_bounds" ? { ...PRESENTED, presented: false, renderDeferred: true } : undefined,
    );
    const debug = vi.spyOn(switchDebugModule, "switchDebug");
    const view = render(<NativeTerminalPane session={session()} />);
    await act(async () => {});
    const tuple = commands("cmd_native_terminal_set_bounds")[0][1]?.attachTuple as Record<string, unknown>;
    const emit = () => {
      for (const handler of bridge.listeners.get("pane_presentation_receipt") ?? []) {
        handler({ payload: { attachTuple: tuple, presented: true } });
      }
    };
    const presents = () => debug.mock.calls.filter(([event]) => event === "terminal.lifecycle.present").length;
    await act(async () => { emit(); });
    expect(view.getByTestId("native-terminal-pane")).toHaveAttribute("data-native-terminal-presented", "true");
    const consumed = presents();
    expect(consumed).toBeGreaterThan(0);

    // When: the backend repeats the receipt for the tuple the pane already consumed.
    await act(async () => { emit(); emit(); });

    // Then: nothing is released or emitted again.
    expect(presents()).toBe(consumed);

    // When: a waiter subscribes for that presentation, the next receipt still reaches it.
    const waiter = vi.fn();
    const unsubscribe = subscribeNativeTerminalPresentation({ backendSessionId: "backend-a" }, waiter);
    await act(async () => { emit(); });
    expect(waiter).toHaveBeenCalledTimes(1);
    unsubscribe();

    // When: bounds are sent again and that frame also outlives the set_bounds wait.
    const beforeResize = presents();
    vi.spyOn(HTMLElement.prototype, "getBoundingClientRect").mockReturnValue(new DOMRect(10, 20, 900, 600));
    await act(async () => { window.dispatchEvent(new Event("resize")); });
    expect(commands("cmd_native_terminal_set_bounds")).toHaveLength(2);
    await act(async () => { emit(); });

    // Then: the receipt announcing it is consumed again.
    expect(presents()).toBe(beforeResize + 1);
  });

  it("does not take keyboard focus when a background pane rebinds after resume", async () => {
    // Given: the user types in another element while this inactive pane is suspended.
    const other = document.createElement("button");
    other.setAttribute("data-presentation-test-overlay", "");
    document.body.appendChild(other);
    const view = render(<NativeTerminalPane session={{ ...session(), processState: "suspended" }} active={false} />);
    await act(async () => {});
    other.focus();

    // When: the suspend is lifted and the pane re-attaches its backend.
    await act(async () => {
      view.rerender(<NativeTerminalPane session={{ ...session(), processState: "running" }} active={false} />);
    });

    // Then: the re-attach happened, but focus stays where the user left it.
    expect(commands("cmd_native_terminal_attach")).toHaveLength(1);
    expect(document.activeElement).toBe(other);
  });

  it("does not attach a cold exited pane and leaves an opaque fallback", async () => {
    const view = render(<NativeTerminalPane session={session(null)} />);
    await act(async () => {});
    expect(commands("cmd_native_terminal_attach")).toHaveLength(0);
    expect(view.getByTestId("native-terminal-pane")).toHaveAttribute("data-native-terminal-presented", "false");
  });

  it("retains the exited final frame outside macOS because the status bar docks beside it", async () => {
    vi.spyOn(shortcuts, "isMacShortcutPlatform").mockReturnValue(false);
    const view = render(<NativeTerminalPane session={session()} />);
    await act(async () => {});
    await act(async () => { view.rerender(<NativeTerminalPane session={session(null)} />); });
    expect(commands("cmd_native_terminal_detach")).toHaveLength(0);
    expect(view.getByTestId("native-terminal-pane")).toHaveAttribute("data-native-terminal-presented", "true");
  });

  it("never reattaches a dead PTY when retained-frame geometry recovery is requested", async () => {
    vi.spyOn(console, "error").mockImplementation(() => undefined);
    const view = render(<NativeTerminalPane session={session()} />);
    await act(async () => {});
    await act(async () => { view.rerender(<NativeTerminalPane session={session(null)} />); });
    bridge.invoke.mockImplementation(async (command) => {
      if (command === "cmd_native_terminal_set_bounds") {
        throw { code: "INTERNAL_ERROR", message: "Surface resize failed" };
      }
      return undefined;
    });
    vi.spyOn(HTMLElement.prototype, "getBoundingClientRect")
      .mockReturnValue(new DOMRect(10, 20, 900, 600));
    await act(async () => { window.dispatchEvent(new Event("resize")); });
    await act(async () => { fireEvent.click(view.getByRole("alert")); });
    expect(commands("cmd_native_terminal_attach")).toHaveLength(1);
  });

  it("does not retain a first frame that arrives after the session exited", async () => {
    let finishBounds: (value: typeof PRESENTED) => void = () => undefined;
    const bounds = new Promise<typeof PRESENTED>((resolve) => { finishBounds = resolve; });
    bridge.invoke.mockImplementation(async (command) =>
      command === "cmd_native_terminal_set_bounds" ? bounds : undefined,
    );
    const view = render(<NativeTerminalPane session={session()} />);
    await act(async () => {});
    await act(async () => { view.rerender(<NativeTerminalPane session={session(null)} />); });
    await act(async () => { finishBounds(PRESENTED); });
    expect(view.getByTestId("native-terminal-pane")).toHaveAttribute("data-native-terminal-presented", "false");
    expect(commands("cmd_native_terminal_attach")).toHaveLength(1);
    expect(commands("cmd_native_terminal_detach")).toHaveLength(1);
  });

  it.each([false, true])("detaches only the outgoing SSH surface on a local workspace switch (attach pending %s)", async (attachPending) => {
    // Given: an unrelated pane stays mounted while SSH owns the outgoing surface.
    let finishAttach!: () => void;
    const pendingAttach = new Promise<void>((resolve) => { finishAttach = resolve; });
    let firstDetach!: () => void;
    const detached = new Promise<void>((resolve) => { firstDetach = resolve; });
    let secondDetach!: () => void;
    const detachedAgain = new Promise<void>((resolve) => { secondDetach = resolve; });
    let detaches = 0;
    bridge.invoke.mockImplementation(async (command, args) => {
      if (command === "cmd_native_terminal_attach" && args?.sessionId === "backend-a" && attachPending) return pendingAttach;
      if (command === "cmd_native_terminal_detach") (++detaches === 1 ? firstDetach : secondDetach)();
      return command === "cmd_native_terminal_set_bounds" ? PRESENTED : undefined;
    });
    const outgoing = { ...session(), workspaceId: "remote:ssh", incarnation: "ssh-life", daemonEpoch: "ssh-epoch" };
    const sibling = { ...session("backend-sibling"), id: "pane-sibling" };
    const incoming = { ...session("backend-local"), id: "pane-local", workspaceId: "ws-ferryx", cwd: "/workspace/ferryx" };
    const view = render(<><NativeTerminalPane key="sibling" session={sibling} /><NativeTerminalPane key="ssh" session={outgoing} /></>);
    await act(async () => {});
    const outgoingTuple = structuredClone(persistedBindings.get(outgoing.id)!.attachTuple!);
    expect(commands("cmd_native_terminal_attach").map(([, args]) => args?.sessionId)).toContain("backend-a");

    // When: the actual outgoing component is replaced by a different workspace's pane.
    await act(async () => {
      view.rerender(<><NativeTerminalPane key="sibling" session={sibling} /><NativeTerminalPane key="local" session={incoming} /></>);
    });
    await act(async () => { await detached; });

    // Then: teardown carries the SSH tuple, never the incoming or sibling identity.
    const outgoingDetach = ["cmd_native_terminal_detach", { sessionId: "backend-a", attachTuple: outgoingTuple }];
    expect(commands("cmd_native_terminal_detach")).toEqual([outgoingDetach]);

    // An attach that finishes after its pane left shows the surface again, so only then it is detached once more.
    await act(async () => { finishAttach(); await (attachPending ? detachedAgain : pendingAttach); });
    expect(commands("cmd_native_terminal_detach")).toEqual(attachPending ? [outgoingDetach, outgoingDetach] : [outgoingDetach]);
    expect(view.getAllByTestId("native-terminal-pane").map((pane) => pane.getAttribute("data-native-terminal-presented"))).toEqual(["true", "true"]);
  });

  it("holds the final frame until a reconnected replacement is presented", async () => {
    let presentReplacement: (value: typeof PRESENTED) => void = () => undefined;
    const replacement = new Promise<typeof PRESENTED>((resolve) => { presentReplacement = resolve; });
    bridge.invoke.mockImplementation(async (command, args) => {
      if (command !== "cmd_native_terminal_set_bounds") return undefined;
      return args?.sessionId === "backend-b" ? replacement : PRESENTED;
    });
    const view = render(<NativeTerminalPane session={{ ...session(), daemonEpoch: "epoch-a", incarnation: "pty-a" }} />);
    await act(async () => {});
    const durableTuple = structuredClone(persistedBindings.get("pane-a")!.attachTuple!);
    expect(durableTuple.daemonEpoch).toBe("epoch-a");
    expect(durableTuple.incarnation).toBe("pty-a");
    await act(async () => { view.rerender(<NativeTerminalPane session={session(null)} />); });
    await act(async () => { view.rerender(<NativeTerminalPane session={session("backend-b")} />); });
    expect(commands("cmd_native_terminal_detach")).toHaveLength(0);

    await act(async () => { presentReplacement(PRESENTED); });
    expect(commands("cmd_native_terminal_detach")).toEqual([
      ["cmd_native_terminal_detach", { sessionId: "backend-a", attachTuple: durableTuple }],
    ]);
    expect(view.getByTestId("native-terminal-pane")).toHaveAttribute("data-native-terminal-presented", "true");
  });

  it("keeps a paired pane attached without flicker across direct/relay generation bumps and transient reconnects", async () => {
    const pairedBase: TerminalSession = {
      ...session("daemon-session:pro-1"),
      workspaceId: "daemon:1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef",
      daemonEpoch: "epoch-pro",
      incarnation: "inc-pro",
      remoteConnectionState: "connected",
      remoteGeneration: 1,
    };
    const onRefreshSessionIdentity = vi.fn(() => () => undefined);
    const view = render(
      <NativeTerminalPane session={pairedBase} active onRefreshSessionIdentity={onRefreshSessionIdentity} />,
    );
    await act(async () => {});
    const durableTuple = structuredClone(persistedBindings.get("pane-a")!.attachTuple!);
    expect(commands("cmd_native_terminal_attach")).toHaveLength(1);
    expect(commands("cmd_native_terminal_set_bounds")).toHaveLength(1);
    expect(view.getByTestId("native-terminal-pane")).toHaveAttribute("data-native-terminal-presented", "true");

    // Simulate Direct -> Relay fallback (`reconnecting`, generation 0), brief `disconnected`,
    // recovery (`connected`, generation 2), and make-before-break Relay -> Direct upgrade (generation 3).
    for (const next of [
      { remoteConnectionState: "reconnecting" as const, remoteGeneration: 0 },
      { remoteConnectionState: "disconnected" as const, remoteGeneration: 0 },
      { remoteConnectionState: "connected" as const, remoteGeneration: 2 },
      { remoteConnectionState: "connected" as const, remoteGeneration: 3 },
    ]) {
      await act(async () => {
        view.rerender(
          <NativeTerminalPane
            session={{ ...pairedBase, ...next }}
            active
            onRefreshSessionIdentity={onRefreshSessionIdentity}
          />,
        );
      });
      expect(commands("cmd_native_terminal_detach")).toHaveLength(0);
      expect(commands("cmd_native_terminal_attach")).toHaveLength(1);
      expect(commands("cmd_native_terminal_set_bounds")).toHaveLength(1);
      expect(onRefreshSessionIdentity).not.toHaveBeenCalled();
      expect(view.getByTestId("native-terminal-pane")).toHaveAttribute("data-native-terminal-presented", "true");
    }

    await act(async () => { view.unmount(); });
    expect(commands("cmd_native_terminal_detach")).toEqual([
      ["cmd_native_terminal_detach", { sessionId: "daemon-session:pro-1", attachTuple: durableTuple }],
    ]);
  });

  it("keeps an SSH pane attached and presented while transitioning from connected to reconnecting", async () => {
    const sshBase: TerminalSession = {
      ...session("ssh-backend-1"),
      workspaceId: "ssh:host-one:project",
      daemonEpoch: "epoch-local",
      incarnation: "inc-ssh",
      remoteConnectionState: "connected",
      remoteGeneration: 1,
    };
    const onRefreshSessionIdentity = vi.fn(() => () => undefined);
    const view = render(
      <NativeTerminalPane session={sshBase} active onRefreshSessionIdentity={onRefreshSessionIdentity} />,
    );
    await act(async () => {});
    expect(commands("cmd_native_terminal_attach")).toHaveLength(1);
    expect(view.getByTestId("native-terminal-pane")).toHaveAttribute("data-native-terminal-presented", "true");

    await act(async () => {
      view.rerender(
        <NativeTerminalPane
          session={{ ...sshBase, remoteConnectionState: "reconnecting" }}
          active
          onRefreshSessionIdentity={onRefreshSessionIdentity}
        />,
      );
    });
    expect(commands("cmd_native_terminal_detach")).toHaveLength(0);
    expect(commands("cmd_native_terminal_attach")).toHaveLength(1);
    expect(onRefreshSessionIdentity).not.toHaveBeenCalled();
    expect(view.getByTestId("native-terminal-pane")).toHaveAttribute("data-native-terminal-presented", "true");
  });

  it("wakes an unattached paired pane mounted during reconnecting as soon as it transitions to connected", async () => {
    vi.useFakeTimers();
    try {
      const pairedReconnecting: TerminalSession = {
        ...session("daemon-session:pro-wake"),
        workspaceId: "daemon:1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef",
        daemonEpoch: "epoch-pro",
        incarnation: "inc-pro",
        remoteConnectionState: "reconnecting",
        remoteGeneration: 0,
      };
      const onRefreshSessionIdentity = vi.fn((_id, onResult) => {
        onResult({ kind: "cancelled" });
        return () => undefined;
      });
      const view = render(
        <NativeTerminalPane
          session={pairedReconnecting}
          active
          onRefreshSessionIdentity={onRefreshSessionIdentity}
        />,
      );
      await act(async () => {});
      expect(onRefreshSessionIdentity).toHaveBeenCalledTimes(1);
      expect(commands("cmd_native_terminal_attach")).toHaveLength(0);

      // Transport recovers while the pane is sleeping in retry backoff: wake without waiting for the timer.
      await act(async () => {
        view.rerender(
          <NativeTerminalPane
            session={{ ...pairedReconnecting, remoteConnectionState: "connected", remoteGeneration: 2 }}
            active
            onRefreshSessionIdentity={onRefreshSessionIdentity}
          />,
        );
      });
      expect(commands("cmd_native_terminal_attach")).toHaveLength(1);
      expect(commands("cmd_native_terminal_set_bounds")).toHaveLength(1);
      expect(view.getByTestId("native-terminal-pane")).toHaveAttribute("data-native-terminal-presented", "true");
    } finally {
      vi.useRealTimers();
    }
  });

  it("forces a real reattach and set_bounds when waking after a failed stream-ended recovery", async () => {
    vi.useFakeTimers();
    try {
      const paired: TerminalSession = {
        ...session("daemon-session:pro-stream-end"),
        workspaceId: "daemon:1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef",
        daemonEpoch: "epoch-pro",
        incarnation: "inc-pro",
        remoteConnectionState: "connected",
        remoteGeneration: 1,
      };
      let calls = 0;
      const onRefreshSessionIdentity = vi.fn((_id, onResult) => {
        calls += 1;
        if (calls === 1) {
          onResult({ kind: "cancelled" });
        } else {
          onResult({ kind: "ready", session: { ...paired, remoteConnectionState: "connected", remoteGeneration: 2 } });
        }
        return () => undefined;
      });
      const view = render(
        <NativeTerminalPane session={paired} active onRefreshSessionIdentity={onRefreshSessionIdentity} />,
      );
      await act(async () => {});
      expect(commands("cmd_native_terminal_attach")).toHaveLength(1);
      expect(commands("cmd_native_terminal_set_bounds")).toHaveLength(1);

      // Stream ends while flapping -> first recovery admission cancels before performAttach runs.
      await act(async () => {
        for (const handler of bridge.listeners.get("native_terminal_stream_ended") ?? []) {
          handler({ payload: { sessionId: "daemon-session:pro-stream-end", cause: "daemon_restarted" } });
        }
      });
      expect(onRefreshSessionIdentity).toHaveBeenCalledTimes(1);
      expect(commands("cmd_native_terminal_attach")).toHaveLength(1);

      // Transport recovers to connected -> wake must force a fresh attach AND set_bounds, never short-circuit.
      await act(async () => {
        view.rerender(
          <NativeTerminalPane
            session={{ ...paired, remoteConnectionState: "connected", remoteGeneration: 2 }}
            active
            onRefreshSessionIdentity={onRefreshSessionIdentity}
          />,
        );
      });
      expect(commands("cmd_native_terminal_attach")).toHaveLength(2);
      expect(commands("cmd_native_terminal_set_bounds")).toHaveLength(2);
      expect(view.getByTestId("native-terminal-pane")).toHaveAttribute("data-native-terminal-presented", "true");
    } finally {
      vi.useRealTimers();
    }
  });

  it("attaches a pane of a shared layout only once it has an id of this computer's daemon", async () => {
    const shared: TerminalSession = { ...session("owner-pty"), id: "layout-sync:owner-pty",
      workspaceId: `daemon:${"a".repeat(64)}` };
    const view = render(<NativeTerminalPane session={shared} active />);
    await act(async () => {});
    expect(commands("cmd_native_terminal_attach")).toHaveLength(0);

    view.rerender(<NativeTerminalPane session={{ ...shared, backendSessionId: "daemon-session:proxy" }} active />);
    await act(async () => {});
    expect(commands("cmd_native_terminal_attach").map(([, args]) => (args as { sessionId: string }).sessionId))
      .toEqual(["daemon-session:proxy"]);
  });

  it("clears a blocked admission and attaches when external paired recovery transitions to connected, while keeping exited latched", async () => {
    const pairedBlocked: TerminalSession = {
      ...session("daemon-session:pro-blocked"),
      workspaceId: "daemon:1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef",
      daemonEpoch: "epoch-pro",
      incarnation: "inc-pro",
      remoteConnectionState: "reconnecting",
      remoteGeneration: 0,
      recoveryState: { phase: "blocked", reason: "PAIRED_HOST_UNAUTHORIZED" },
    };
    const onRefreshBlocked = vi.fn((_id, onResult) => {
      onResult({ kind: "blocked", reason: "PAIRED_HOST_UNAUTHORIZED" });
      return () => undefined;
    });
    const view = render(
      <NativeTerminalPane session={pairedBlocked} active onRefreshSessionIdentity={onRefreshBlocked} />,
    );
    await act(async () => {});
    const blockedAlert = view.getByRole("alert");
    expect(blockedAlert.querySelector("span")).toHaveTextContent(
      "That computer refused access. Pair it again to reconnect.",
    );
    expect(blockedAlert.querySelector("span")).not.toHaveTextContent("PAIRED_HOST_UNAUTHORIZED");
    expect(view.getByTestId("error-detail")).toHaveTextContent("PAIRED_HOST_UNAUTHORIZED");
    expect(commands("cmd_native_terminal_attach")).toHaveLength(0);

    await act(async () => {
      view.rerender(
        <NativeTerminalPane
          session={{
            ...pairedBlocked,
            remoteConnectionState: "connected",
            remoteGeneration: 2,
            recoveryState: null,
          }}
          active
          onRefreshSessionIdentity={onRefreshBlocked}
        />,
      );
    });
    expect(view.queryByRole("alert")).toBeNull();
    expect(commands("cmd_native_terminal_attach")).toHaveLength(1);
    expect(commands("cmd_native_terminal_set_bounds")).toHaveLength(1);
    expect(view.getByTestId("native-terminal-pane")).toHaveAttribute("data-native-terminal-presented", "true");
    await act(async () => { view.unmount(); });

    // Negative control: an exited admission stays latched until explicit retry or identity rebind.
    const pairedExited: TerminalSession = {
      ...pairedBlocked,
      id: "pane-exited-latch",
      backendSessionId: "daemon-session:pro-exited-latch",
      recoveryState: null,
    };
    const onRefreshExited = vi.fn((_id, onResult) => {
      onResult({ kind: "exited" });
      return () => undefined;
    });
    const exitedView = render(
      <NativeTerminalPane session={pairedExited} active onRefreshSessionIdentity={onRefreshExited} />,
    );
    await act(async () => {});
    expect(exitedView.getByRole("alert")).toHaveTextContent("Terminal session ended");
    const attachesBefore = commands("cmd_native_terminal_attach").length;
    await act(async () => {
      exitedView.rerender(
        <NativeTerminalPane
          session={{ ...pairedExited, remoteConnectionState: "connected", remoteGeneration: 2 }}
          active
          onRefreshSessionIdentity={onRefreshExited}
        />,
      );
    });
    expect(commands("cmd_native_terminal_attach")).toHaveLength(attachesBefore);
    expect(exitedView.getByRole("alert")).toHaveTextContent("Terminal session ended");
  });

  it("cancels a pending reconnecting admission and attaches immediately when connected arrives while in flight", async () => {
    const unsubscribed = vi.fn();
    const pairedReconnecting: TerminalSession = {
      ...session("daemon-session:pro-inflight-wake"),
      workspaceId: "daemon:1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef",
      daemonEpoch: "epoch-pro",
      incarnation: "inc-pro",
      remoteConnectionState: "reconnecting",
      remoteGeneration: 0,
    };
    // Admission never settles on its own (simulating an in-flight retry waiting on timeout).
    const onRefreshSessionIdentity = vi.fn(() => unsubscribed);
    const view = render(
      <NativeTerminalPane
        session={pairedReconnecting}
        active
        onRefreshSessionIdentity={onRefreshSessionIdentity}
      />,
    );
    await act(async () => {});
    expect(onRefreshSessionIdentity).toHaveBeenCalledTimes(1);
    expect(unsubscribed).not.toHaveBeenCalled();
    expect(commands("cmd_native_terminal_attach")).toHaveLength(0);

    await act(async () => {
      view.rerender(
        <NativeTerminalPane
          session={{ ...pairedReconnecting, remoteConnectionState: "connected", remoteGeneration: 2 }}
          active
          onRefreshSessionIdentity={onRefreshSessionIdentity}
        />,
      );
    });
    expect(unsubscribed).toHaveBeenCalledTimes(1);
    expect(commands("cmd_native_terminal_attach")).toHaveLength(1);
    expect(commands("cmd_native_terminal_set_bounds")).toHaveLength(1);
    expect(view.queryByRole("alert")).toBeNull();
    expect(view.getByTestId("native-terminal-pane")).toHaveAttribute("data-native-terminal-presented", "true");
  });

  it("still rebinds a paired pane when its daemonEpoch or incarnation changes", async () => {
    const pairedBase: TerminalSession = {
      ...session("daemon-session:pro-epoch"),
      workspaceId: "daemon:1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef",
      daemonEpoch: "epoch-1",
      incarnation: "inc-1",
      remoteConnectionState: "connected",
      remoteGeneration: 1,
    };
    const view = render(<NativeTerminalPane session={pairedBase} active />);
    await act(async () => {});
    expect(commands("cmd_native_terminal_attach")).toHaveLength(1);

    await act(async () => {
      view.rerender(<NativeTerminalPane session={{ ...pairedBase, daemonEpoch: "epoch-2" }} active />);
    });
    expect(commands("cmd_native_terminal_attach")).toHaveLength(2);
    expect(commands("cmd_native_terminal_detach")).toHaveLength(0);
    expect(view.getByTestId("native-terminal-pane")).toHaveAttribute("data-native-terminal-presented", "true");
  });
});
