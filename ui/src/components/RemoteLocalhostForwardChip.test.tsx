import { act, cleanup, fireEvent, render, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import { remoteLocalhostForwardStore } from "../lib/remoteLocalhostForward";
import type { RemoteForwardHostKind, RemoteLocalhostForwardInfo } from "../lib/tauri";
import type { LayoutState, TerminalSession } from "../lib/types";

const tauriMocks = vi.hoisted(() => ({
  stopRemoteLocalhostForward: vi.fn<
    (forwardId: string, hostKind?: RemoteForwardHostKind | null) => Promise<boolean>
  >(async () => true),
}));

vi.mock("../lib/tauri", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../lib/tauri")>();
  return {
    ...actual,
    stopRemoteLocalhostForward: (...args: Parameters<typeof actual.stopRemoteLocalhostForward>) =>
      tauriMocks.stopRemoteLocalhostForward(...args),
  };
});

vi.mock("../lib/browserTauri", () => ({
  BROWSER_SHORTCUT_EVENT: "ferryx:browser-shortcut",
  setBrowserBounds: vi.fn(async () => undefined),
  setBrowserVisible: vi.fn(async () => undefined),
  onBrowserShortcutRequested: vi.fn(async () => () => undefined),
  onBrowserDownloadRequested: vi.fn(async () => () => undefined),
  onBrowserDownloadUpdated: vi.fn(async () => () => undefined),
  extractBrowserErrorCode: vi.fn((err: unknown) => String((err as { code?: unknown })?.code ?? "UNKNOWN_ERROR")),
}));

vi.mock("./TerminalPane", () => ({
  TerminalPane: ({ session }: { session: TerminalSession }) => (
    <div data-testid="terminal-pane" data-session-id={session.id} />
  ),
}));

vi.mock("./BrowserPane", () => ({
  BrowserPane: () => <div data-testid="browser-pane" />,
}));

vi.mock("./FilePreviewPane", () => ({
  FilePreviewPane: () => <div data-testid="file-preview-pane" />,
}));

vi.mock("./MailPane", () => ({
  MailPane: () => <div data-testid="mail-pane" />,
}));

vi.mock("./RemoteDesktopPane", () => ({
  RemoteDesktopPane: () => <div data-testid="remote-desktop-pane" />,
}));

import { RemoteLocalhostForwardChips } from "./RemoteLocalhostForwardChip";
import { TerminalSplitView } from "./TerminalSplitView";

function makeForward(overrides: Partial<RemoteLocalhostForwardInfo> = {}): RemoteLocalhostForwardInfo {
  return {
    forwardId: "ssh:rt-1",
    hostKind: "ssh",
    hostId: "ssh-host-1",
    remoteHost: "127.0.0.1",
    remotePort: 3000,
    localHost: "127.0.0.1",
    localPort: 54321,
    localUrl: "http://127.0.0.1:54321/",
    originalUrl: "http://localhost:3000/",
    state: "listening",
    ephemeral: true,
    ownerSessionIds: ["sess-1"],
    reused: false,
    ...overrides,
  };
}

describe("RemoteLocalhostForwardChips", () => {
  afterEach(() => {
    cleanup();
    remoteLocalhostForwardStore.resetForTest();
    tauriMocks.stopRemoteLocalhostForward.mockClear();
  });

  it("renders nothing when there are no active forwards", () => {
    const { container } = render(
      <RemoteLocalhostForwardChips forwards={[]} onStop={vi.fn()} onDismiss={vi.fn()} />,
    );
    expect(container.firstChild).toBeNull();
  });

  it("renders remote:<port> -> 127.0.0.1:<local_port> with one-click stop, dismiss, and open controls", async () => {
    const onStop = vi.fn(async () => undefined);
    const onDismiss = vi.fn();
    const onOpenUrl = vi.fn();
    const forward = makeForward({ remotePort: 5173, localPort: 49888 });

    const { getByTestId, getByText } = render(
      <RemoteLocalhostForwardChips
        forwards={[forward]}
        onOpenUrl={onOpenUrl}
        onStop={onStop}
        onDismiss={onDismiss}
      />,
    );

    const labelBtn = getByText("remote:5173 -> 127.0.0.1:49888");
    fireEvent.click(labelBtn);
    expect(onOpenUrl).toHaveBeenCalledWith(forward);

    const dismissBtn = getByTestId("remote-localhost-forward-dismiss");
    fireEvent.click(dismissBtn);
    expect(onDismiss).toHaveBeenCalledWith("ssh:rt-1");

    const stopBtn = getByTestId("remote-localhost-forward-stop");
    fireEvent.click(stopBtn);
    await waitFor(() => expect(onStop).toHaveBeenCalledWith(forward));
  });

  it("surfaces active forward chip in TerminalSplitView pane header, reserves toolbar inset, and clears on stop", async () => {
    const session: TerminalSession = {
      id: "sess-1",
      backendSessionId: "backend-1",
      cwd: "/srv/app",
      workspaceId: "ssh:box-1",
      worktreePath: "/srv/app",
      worktree: { wsId: "ssh:box-1", slug: "main" },
      lifecycle: "running",
    };
    const tab = {
      id: "tab-1",
      label: "Remote",
      sessionId: "sess-1",
    };
    const layout: LayoutState = {
      tabs: [tab],
      activeTabId: tab.id,
      tabGroups: { g1: { id: "g1", tabIds: [tab.id], activeTabId: tab.id } },
      tabGroupLayout: { type: "group", groupId: "g1" },
      focusedGroupId: "g1",
      layoutsByTabId: {
        [tab.id]: {
          root: { type: "leaf", leafId: "leaf-1" },
          activeLeafId: "leaf-1",
          expandedLeafId: null,
          sessionIdsByLeafId: { "leaf-1": "sess-1" },
          contentsByLeafId: { "leaf-1": { kind: "terminal", sessionId: "sess-1" } },
        },
      },
    };

    const { getByTestId, queryByTestId, getByText } = render(
      <TerminalSplitView layout={layout} sessions={{ "sess-1": session }} />,
    );

    // Without active forwards, terminal toolbar stays overlay (inset = 0).
    expect(getByTestId("pane-content").getAttribute("data-pane-toolbar-inset")).toBe("0");
    expect(queryByTestId("remote-localhost-forward-chip")).toBeNull();

    // Recording an active forward makes the chip appear and reserves the 20px pane header inset.
    act(() => {
      remoteLocalhostForwardStore.record(
        makeForward({
          forwardId: "ssh:rt-42",
          remotePort: 3000,
          localPort: 54321,
          ownerSessionIds: ["backend-1"],
        }),
        ["sess-1", "backend-1"],
      );
    });

    expect(getByTestId("pane-content").getAttribute("data-pane-toolbar-inset")).toBe("20");
    expect(getByText("remote:3000 -> 127.0.0.1:54321")).toBeTruthy();

    // One-click Stop stops via IPC, removes chip, and restores overlay toolbar inset.
    fireEvent.click(getByTestId("remote-localhost-forward-stop"));
    await waitFor(() =>
      expect(tauriMocks.stopRemoteLocalhostForward).toHaveBeenCalledWith("ssh:rt-42", "ssh"),
    );
    await waitFor(() => expect(queryByTestId("remote-localhost-forward-chip")).toBeNull());
    expect(getByTestId("pane-content").getAttribute("data-pane-toolbar-inset")).toBe("0");
  });
});
