import { act, cleanup, fireEvent, render, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { setEffectiveProjects } from "../lib/effectiveProjects";
import { resetNativeTerminalLifecycleForTest } from "../lib/nativeTerminalLifecycle";
import {
  getAutoForwardLocalhost,
  OPEN_VIA_LOCAL_PORT_FORWARD_LABEL,
  registerSplitBrowserForwardOpener,
  remoteLocalhostForwardStore,
  setAutoForwardLocalhost,
} from "../lib/remoteLocalhostForward";
import { setSessionMouseTracking } from "../lib/terminalLinkTarget";
import type { TerminalSession } from "../lib/types";
import {
  NativeTerminalPane,
  resetNativeTerminalPaneForTest,
} from "./NativeTerminalPane";

const mocks = vi.hoisted(() => ({
  invoke: vi.fn<(cmd: string, args?: any) => Promise<any>>(async () => undefined),
  openContextMenu: vi.fn<typeof import("../lib/contextMenu").openContextMenu>(async () => () => undefined),
  probeHyperlink: "http://localhost:3000/app" as string | null,
}));

vi.mock("@tauri-apps/api/core", () => ({
  invoke: (cmd: string, args?: any) => mocks.invoke(cmd, args),
  isTauri: () => true,
}));

vi.mock("@tauri-apps/api/event", () => ({
  listen: vi.fn(async () => () => undefined),
}));

vi.mock("@tauri-apps/api/window", () => ({
  getCurrentWindow: () => ({
    onDragDropEvent: vi.fn(async () => () => undefined),
  }),
}));

vi.mock("sonner", () => ({
  toast: { error: vi.fn(), info: vi.fn(), loading: vi.fn(), success: vi.fn(), dismiss: vi.fn() },
}));

vi.mock("../lib/contextMenu", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../lib/contextMenu")>();
  return {
    ...actual,
    openContextMenu: (...args: Parameters<typeof actual.openContextMenu>) => mocks.openContextMenu(...args),
  };
});

vi.mock("../lib/tauri", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../lib/tauri")>();
  return {
    ...actual,
    onNativeTerminalScrollbar: vi.fn(async () => () => undefined),
    onNativeTerminalInputReceipt: vi.fn(async () => () => undefined),
    onNativeTerminalFocus: vi.fn(async () => () => undefined),
    onNativeTerminalPaste: vi.fn(async () => () => undefined),
    onNativeTerminalCopyOrInterrupt: vi.fn(async () => () => undefined),
    setNativeTerminalScrollbarOverlay: vi.fn(async () => undefined),
    setNativeTerminalAttentionFrame: vi.fn(async () => undefined),
  };
});

function makeSession(workspaceId: string, id = "sess-remote", backendSessionId = "backend-remote"): TerminalSession {
  return {
    id,
    backendSessionId,
    cwd: "/srv/app",
    workspaceId,
    worktreePath: "/srv/app",
    worktree: { wsId: workspaceId, slug: "main" },
    lifecycle: "running",
  };
}

function attachRect(surface: HTMLElement): void {
  surface.getBoundingClientRect = () => ({
    left: 0,
    top: 0,
    right: 640,
    bottom: 384,
    width: 640,
    height: 384,
    x: 0,
    y: 0,
    toJSON: () => ({}),
  });
}

describe("NativeTerminalPane remote localhost link forwarding", () => {
  beforeEach(() => {
    localStorage.clear();
    remoteLocalhostForwardStore.resetForTest();
    setEffectiveProjects([
      {
        workspaceId: "ssh:box-1",
        repoRoot: "/srv/app",
        gitRoot: "/srv/app",
        target: { kind: "ssh", hostId: "ssh-host-1" },
      },
      {
        workspaceId: "daemon:box-2",
        remoteWorkspaceId: "remote-box-2",
        repoRoot: "/home/dev/app",
        gitRoot: "/home/dev/app",
        target: { kind: "pairedDaemon", hostId: "paired-host-2" },
      },
    ]);
    mocks.invoke.mockReset();
    mocks.openContextMenu.mockReset();
    mocks.openContextMenu.mockResolvedValue(() => undefined);
    mocks.probeHyperlink = "http://localhost:3000/app";
    resetNativeTerminalLifecycleForTest();
    resetNativeTerminalPaneForTest();
    setSessionMouseTracking("backend-remote", false);

    mocks.invoke.mockImplementation(async (cmd: string, args?: any) => {
      if (cmd === "cmd_native_terminal_attach") {
        return { attached: true, cols: 80, rows: 24, cellWidthPx: 8, cellHeightPx: 16 };
      }
      if (cmd === "cmd_native_terminal_set_bounds") {
        return { cols: 80, rows: 24, cellWidthPx: 8, cellHeightPx: 16 };
      }
      if (cmd === "cmd_native_terminal_context_probe") {
        return {
          hasSelection: false,
          mouseTrackingEnabled: false,
          hyperlink: mocks.probeHyperlink,
        };
      }
      if (cmd === "cmd_native_terminal_hyperlink_at") {
        return mocks.probeHyperlink;
      }
      if (cmd === "cmd_remote_localhost_forward_open") {
        const req = args?.request ?? {};
        return {
          forwardId: `${req.hostKind}:fwd-1`,
          hostKind: req.hostKind,
          hostId: req.hostId,
          remoteHost: "127.0.0.1",
          remotePort: 3000,
          localHost: "127.0.0.1",
          localPort: 54123,
          localUrl: "http://127.0.0.1:54123/app",
          originalUrl: req.url,
          state: "listening",
          ephemeral: true,
          ownerSessionIds: [req.sessionId],
          reused: false,
        };
      }
      return undefined;
    });
  });

  afterEach(() => {
    cleanup();
    setEffectiveProjects(null);
    remoteLocalhostForwardStore.resetForTest();
    setSessionMouseTracking("backend-remote", false);
  });

  it("shows Open via local port forward (CEF tab) on SSH remote pane and opens rewritten URL in split CEF tab", async () => {
    const splitOpener = vi.fn(async () => undefined);
    const unregister = registerSplitBrowserForwardOpener(splitOpener);
    try {
      const { container } = render(
        <div data-tab-id="tab-ssh" data-leaf-id="leaf-ssh">
          <NativeTerminalPane
            sessionId="sess-remote"
            session={makeSession("ssh:box-1")}
            active
          />
        </div>,
      );
      const surface = container.querySelector('[data-testid="native-terminal-surface"]') as HTMLElement
        ?? (container.firstElementChild?.firstElementChild as HTMLElement);
      attachRect(surface);

      await act(async () => {
        fireEvent.contextMenu(surface, { clientX: 40, clientY: 20 });
      });

      await waitFor(() => expect(mocks.openContextMenu).toHaveBeenCalledTimes(1));
      const [, entries, , onAction] = mocks.openContextMenu.mock.calls[0];
      const items = entries.filter((entry) => entry.kind === "item");
      expect(items.find((i) => i.id === "link-open-local-forward")?.label).toBe(
        OPEN_VIA_LOCAL_PORT_FORWARD_LABEL,
      );

      await act(async () => {
        onAction("link-open-local-forward");
      });

      await waitFor(() => expect(splitOpener).toHaveBeenCalledTimes(1));
      expect(splitOpener).toHaveBeenCalledWith({
        url: "http://127.0.0.1:54123/app",
        tabId: "tab-ssh",
        leafId: "leaf-ssh",
      });
      expect(remoteLocalhostForwardStore.getVisibleForPane("leaf-ssh", ["backend-remote"])).toHaveLength(1);

      // Toggle per-host auto-forward preference from context menu.
      expect(getAutoForwardLocalhost("ssh-host-1")).toBe(false);
      await act(async () => {
        onAction("link-toggle-auto-forward");
      });
      expect(getAutoForwardLocalhost("ssh-host-1")).toBe(true);
    } finally {
      unregister();
    }
  });

  it("hides port-forward action for local panes and SSRF-spoofed hosts on remote panes", async () => {
    // 1. Local pane with localhost URL -> no remote port forward menu item.
    const localRender = render(
      <NativeTerminalPane
        sessionId="sess-remote"
        session={makeSession("local-ws")}
        active
      />,
    );
    const localSurface = localRender.container.firstElementChild as HTMLElement;
    attachRect(localSurface);
    await act(async () => {
      fireEvent.contextMenu(localSurface, { clientX: 40, clientY: 20 });
    });
    await waitFor(() => expect(mocks.openContextMenu).toHaveBeenCalledTimes(1));
    let items = mocks.openContextMenu.mock.calls[0][1].filter((entry) => entry.kind === "item");
    expect(items.find((i) => i.id === "link-open-local-forward")).toBeUndefined();
    localRender.unmount();

    // 2. Remote paired-host pane with SSRF URL -> no remote port forward menu item.
    mocks.openContextMenu.mockClear();
    mocks.probeHyperlink = "http://localhost.evil.com:3000/phish";
    const remoteRender = render(
      <NativeTerminalPane
        sessionId="sess-remote"
        session={makeSession("daemon:box-2")}
        active
      />,
    );
    const remoteSurface = remoteRender.container.firstElementChild as HTMLElement;
    attachRect(remoteSurface);
    await act(async () => {
      fireEvent.contextMenu(remoteSurface, { clientX: 40, clientY: 20 });
    });
    await waitFor(() => expect(mocks.openContextMenu).toHaveBeenCalledTimes(1));
    items = mocks.openContextMenu.mock.calls[0][1].filter((entry) => entry.kind === "item");
    expect(items.find((i) => i.id === "link-open-local-forward")).toBeUndefined();
  });

  it("auto-forwards on Cmd/Ctrl+click when ferryx.remote.autoForwardLocalhost is enabled for a paired host", async () => {
    setAutoForwardLocalhost("paired-host-2", true);
    const splitOpener = vi.fn(async () => undefined);
    const unregister = registerSplitBrowserForwardOpener(splitOpener);
    try {
      const { container } = render(
        <div data-tab-id="tab-paired" data-leaf-id="leaf-paired">
          <NativeTerminalPane
            sessionId="sess-remote"
            session={makeSession("daemon:box-2")}
            active
          />
        </div>,
      );
      const surface = container.querySelector('[data-testid="native-terminal-surface"]') as HTMLElement
        ?? (container.firstElementChild?.firstElementChild as HTMLElement);
      attachRect(surface);

      // Cmd/Ctrl+click triggers handleTerminalClick in direct mode.
      await act(async () => {
        fireEvent.pointerDown(surface, { button: 0, clientX: 40, clientY: 20, metaKey: true, ctrlKey: true });
        fireEvent.pointerUp(surface, { button: 0, clientX: 40, clientY: 20, metaKey: true, ctrlKey: true });
        fireEvent.click(surface, { button: 0, clientX: 40, clientY: 20, metaKey: true, ctrlKey: true });
      });

      await waitFor(() => expect(splitOpener).toHaveBeenCalledTimes(1));
      expect(splitOpener).toHaveBeenCalledWith({
        url: "http://127.0.0.1:54123/app",
        tabId: "tab-paired",
        leafId: "leaf-paired",
      });
    } finally {
      unregister();
    }
  });
});
