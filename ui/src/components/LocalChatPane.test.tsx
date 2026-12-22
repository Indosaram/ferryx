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
  expect(await screen.findByText("daemon busy")).toBeInTheDocument();
  fireEvent.click(screen.getByRole("button", { name: "View terminal" }));
  expect(onShowTerminal).toHaveBeenCalledTimes(1);
  fireEvent.click(screen.getByRole("button", { name: "Retry" }));
  expect(await screen.findByText("claude")).toBeInTheDocument();
  expect(screen.queryByTestId("local-chat-structured-toggle")).toBeNull();
});
