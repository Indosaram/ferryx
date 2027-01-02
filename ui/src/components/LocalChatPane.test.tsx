import { fireEvent, render, screen } from "@testing-library/react";
import { beforeEach, expect, it, vi } from "vitest";
import { LocalChatPane } from "./LocalChatPane";

const api = vi.hoisted(() => ({
  identity: vi.fn(),
  pane: vi.fn(),
  stagingTransport: vi.fn(),
}));
vi.mock("../lib/desktopChatIpc", () => ({
  desktopChatIdentity: api.identity,
  desktopChatIpcTransport: vi.fn(),
  desktopChatFileStagingTransport: api.stagingTransport,
}));
vi.mock("./DesktopChatPane", () => ({
  DesktopChatPane: (props: { session: { agentType?: string } }) => {
    api.pane(props);
    return <div>{props.session.agentType}</div>;
  },
}));

beforeEach(() => {
  api.pane.mockClear();
  api.stagingTransport.mockClear().mockReturnValue({ stage: vi.fn(), cancel: vi.fn(), remove: vi.fn() });
  api.identity.mockResolvedValue({ hostId: "host", ownerId: "owner", epoch: "2" });
});

const paneSession = { id: "session", cwd: "/repo", workspaceId: "local", worktree: null, lifecycle: "working" as const,
  backendSessionId: "backend", daemonEpoch: "1", ownerId: "original-owner" };

it("uses the activity registry before asynchronous provider discovery fills the session", async () => {
  render(<LocalChatPane tabId="tab" leafId="leaf" active visible agentType="claude" onShowTerminal={vi.fn()}
    session={{ id: "session", cwd: "/repo", workspaceId: "local", worktree: null, lifecycle: "working",
      backendSessionId: "backend", daemonEpoch: "1", ownerId: "original-owner" }} />);
  expect(await screen.findByText("claude")).toBeInTheDocument();
  expect(api.pane).toHaveBeenLastCalledWith(expect.objectContaining({ session: expect.objectContaining({
    backendSessionId: "backend", ownerId: "original-owner", daemonEpoch: "1", agentType: "claude",
  }) }));
});

it("forwards the agent's activity, which the terminal lifecycle does not carry", async () => {
  render(<LocalChatPane tabId="tab" leafId="leaf" active visible agentType="claude" activityState="done"
    onShowTerminal={vi.fn()} session={paneSession} />);
  await screen.findByText("claude");
  expect(api.pane).toHaveBeenLastCalledWith(expect.objectContaining({ activityState: "done" }));
});

it("wires the desktop lane's file staging from the paired-paste capability", async () => {
  render(<LocalChatPane tabId="tab" leafId="leaf" active visible agentType="claude" onShowTerminal={vi.fn()}
    session={paneSession} />);
  await screen.findByText("claude");
  expect(api.pane).toHaveBeenLastCalledWith(expect.objectContaining({
    fileStaging: expect.objectContaining({ capabilities: ["pairedPasteUploadV1"] }),
  }));
});

it("stages files for the pane's backend session, not its provider name", async () => {
  render(<LocalChatPane tabId="tab" leafId="leaf" active visible agentType="codex" onShowTerminal={vi.fn()}
    session={{ ...paneSession, agentType: undefined, backendSessionId: "backend-2" }} />);
  await screen.findByText("codex");
  expect(api.stagingTransport).toHaveBeenCalledWith("backend-2");
});

it("offers no attach control for a pane with no live backend session", async () => {
  render(<LocalChatPane tabId="tab" leafId="leaf" active visible agentType="claude" onShowTerminal={vi.fn()}
    session={{ ...paneSession, backendSessionId: null }} />);
  await screen.findByText("claude");
  expect(api.stagingTransport).not.toHaveBeenCalled();
  const props = api.pane.mock.lastCall?.[0] as { fileStaging?: unknown };
  expect(props.fileStaging).toBeUndefined();
});

it("retries identity loading after a failure and lets the user view the terminal", async () => {
  api.identity
    .mockRejectedValueOnce({ code: "INTERNAL", message: "daemon busy" })
    .mockResolvedValueOnce({ hostId: "host", ownerId: "owner", epoch: "2" });
  const onShowTerminal = vi.fn();
  render(<LocalChatPane tabId="tab" leafId="leaf" active visible agentType="claude" onShowTerminal={onShowTerminal}
    session={paneSession} />);
  expect(await screen.findByRole("alert")).toHaveTextContent("Couldn't connect to this session.");
  expect(screen.getByTestId("error-detail")).toHaveTextContent("daemon busy");
  fireEvent.click(screen.getByRole("button", { name: "View terminal" }));
  expect(onShowTerminal).toHaveBeenCalledTimes(1);
  fireEvent.click(screen.getByRole("button", { name: "Retry" }));
  expect(await screen.findByText("claude")).toBeInTheDocument();
  expect(screen.queryByTestId("local-chat-structured-toggle")).toBeNull();
});

it("forwards workspace/branch/PR metadata and falls back to ferryx:open-file-preview for file links", async () => {
  const events: Array<{ source: { leafId: string; sessionId: string; backendSessionId: string; workspaceId: string | null }; request: { path: string; backendSessionId: string; line: number | null; col: number | null } }> = [];
  const listener = (event: Event) => {
    events.push((event as CustomEvent<(typeof events)[number]>).detail);
  };
  window.addEventListener("ferryx:open-file-preview", listener);
  try {
    render(
      <LocalChatPane
        tabId="tab"
        leafId="leaf"
        active
        visible
        agentType="claude"
        title="Claude Chat"
        workspaceLabel="ferryx"
        branchName="main"
        prBadge={{ number: 7, state: "open" }}
        onShowTerminal={vi.fn()}
        session={paneSession}
      />,
    );
    await screen.findByText("claude");
    expect(api.pane).toHaveBeenLastCalledWith(
      expect.objectContaining({
        title: "Claude Chat",
        workspaceLabel: "ferryx",
        branchName: "main",
        prBadge: { number: 7, state: "open" },
      }),
    );
    const props = api.pane.mock.lastCall?.[0] as { onOpenFile?: (path: string, line?: number) => void };
    expect(props.onOpenFile).toBeTypeOf("function");
    props.onOpenFile!("src/App.tsx", 42);
    expect(events).toEqual([
      {
        source: { leafId: "leaf", sessionId: "session", backendSessionId: "backend", workspaceId: "local" },
        request: { path: "src/App.tsx", backendSessionId: "backend", line: 42, col: null },
      },
    ]);
  } finally {
    window.removeEventListener("ferryx:open-file-preview", listener);
  }
});
