import type { ReactNode } from "react";
import { fireEvent, render, screen } from "@testing-library/react";
import { beforeEach, expect, it, vi } from "vitest";
import { LocalChatPane, STRUCTURED_CHAT_PROVIDERS } from "./LocalChatPane";
import type { StructuredChatTransport } from "../lib/structuredChatTransport";

const api = vi.hoisted(() => ({
  identity: vi.fn(),
  pane: vi.fn(),
  stagingTransport: vi.fn(),
  structuredTransport: vi.fn(),
  structuredPane: vi.fn(),
  invoke: vi.fn(),
}));
vi.mock("@tauri-apps/api/core", async (importOriginal) => ({
  ...(await importOriginal<typeof import("@tauri-apps/api/core")>()),
  invoke: api.invoke,
}));
vi.mock("../lib/desktopChatIpc", () => ({
  desktopChatIdentity: api.identity,
  desktopChatIpcTransport: vi.fn(),
  desktopChatFileStagingTransport: api.stagingTransport,
}));
// The paired path runs the real adapter over a mocked `invoke`, so the test sees the exact
// command and route each op leaves with; the local path keeps its transport-level mock.
vi.mock("../lib/structuredChatIpc", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../lib/structuredChatIpc")>()),
  desktopStructuredChat: api.structuredTransport,
}));
vi.mock("../remote/chat/structured/StructuredChatPane", () => ({
  StructuredChatPane: (props: { sessionId: string; headerTitle?: string; headerAccessories?: ReactNode }) => {
    api.structuredPane(props);
    return (
      <div>
        {props.headerAccessories}
        <div data-testid="mock-structured-chat-pane">{props.sessionId}</div>
      </div>
    );
  },
}));
vi.mock("./DesktopChatPane", () => ({ DesktopChatPane: (props: { session: { agentType?: string }; headerActions?: ReactNode }) => {
  api.pane(props);
  return (
    <div>
      {props.headerActions}
      <div>{props.session.agentType}</div>
    </div>
  );
} }));

beforeEach(() => {
  api.pane.mockClear();
  api.structuredPane.mockClear();
  api.structuredTransport.mockReset();
  api.invoke.mockReset();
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

it("opens StructuredChatPane for supported providers and falls back cleanly on error", async () => {
  expect(STRUCTURED_CHAT_PROVIDERS.has("maho")).toBe(true);
  expect(STRUCTURED_CHAT_PROVIDERS.has("antigravity")).toBe(true);
  expect(STRUCTURED_CHAT_PROVIDERS.has("opencode")).toBe(true);
  expect(STRUCTURED_CHAT_PROVIDERS.has("cline")).toBe(true);

  api.structuredTransport
    .mockResolvedValueOnce({ ok: true, data: [] })
    .mockResolvedValueOnce({ ok: true, data: { sessionId: "sc-maho-1" } });

  render(
    <LocalChatPane
      tabId="tab"
      leafId="leaf"
      active
      visible
      agentType="maho"
      onShowTerminal={vi.fn()}
      session={paneSession}
    />,
  );
  await screen.findByText("maho");
  fireEvent.click(screen.getByTestId("local-chat-structured-toggle"));
  expect(await screen.findByTestId("mock-structured-chat-pane")).toHaveTextContent("sc-maho-1");

  fireEvent.click(screen.getByTestId("local-chat-structured-toggle"));
  expect(await screen.findByText("maho")).toBeInTheDocument();
  expect(api.invoke).not.toHaveBeenCalled();
});

const pairedPane = { ...paneSession, backendSessionId: "daemon-session:abc" };

it("opens a paired pane's structured chat on its owning host and drives it there", async () => {
  api.invoke.mockImplementation(async (command: string, args: { request: { op: string } }) => {
    if (command !== "cmd_paired_structured_chat") throw new Error(`unexpected ${command}`);
    if (args.request.op === "openForPane") {
      return { hostId: "host-9", hostLabel: "studio", sessionId: "sc-remote-1", cwdLabel: "src/app" };
    }
    return { parts: [] };
  });
  render(<LocalChatPane tabId="tab" leafId="leaf" active visible agentType="codex" onShowTerminal={vi.fn()}
    session={pairedPane} />);
  await screen.findByText("codex");
  fireEvent.click(screen.getByTestId("local-chat-structured-toggle"));
  expect(await screen.findByTestId("mock-structured-chat-pane")).toHaveTextContent("sc-remote-1");
  expect(api.invoke).toHaveBeenCalledWith("cmd_paired_structured_chat", {
    route: { pane: { backendSessionId: "daemon-session:abc" } },
    request: { op: "openForPane", body: { provider: "codex" } },
  });
  const props = api.structuredPane.mock.lastCall?.[0] as {
    transport: StructuredChatTransport;
    headerSubtitle?: string;
  };
  expect(props.headerSubtitle).toBe("studio: src/app");
  await expect(
    props.transport({ op: "history", sessionId: "sc-remote-1", body: { after: 0 } }, new AbortController().signal),
  ).resolves.toMatchObject({ ok: true });
  expect(api.invoke).toHaveBeenLastCalledWith("cmd_paired_structured_chat", {
    route: { host: { hostId: "host-9" } },
    request: { op: "history", sessionId: "sc-remote-1", body: { after: 0 } },
  });
  // Nothing ran on this computer: neither the local list/create nor the local command.
  expect(api.structuredTransport).not.toHaveBeenCalled();
  expect(api.invoke).not.toHaveBeenCalledWith("cmd_structured_chat", expect.anything());
});

it("names the owning host when a paired pane cannot open structured chat, and stays on PTY chat", async () => {
  api.invoke.mockRejectedValue({
    code: "UNSUPPORTED",
    message: "the pane's owning host runs a Ferryx that cannot open structured chat for a paired pane; update it",
    details: { cause: "ownerTooOld", hostId: "host-9", hostLabel: "studio" },
  });
  const onShowTerminal = vi.fn();
  render(<LocalChatPane tabId="tab" leafId="leaf" active visible agentType="codex" onShowTerminal={onShowTerminal}
    session={pairedPane} />);
  await screen.findByText("codex");
  fireEvent.click(screen.getByTestId("local-chat-structured-toggle"));
  expect(await screen.findByTestId("chat-host-refusal")).toHaveTextContent("Update Ferryx on studio to use chat there.");
  expect(screen.queryByText(/Structured unavailable/)).toBeNull();
  // An older Ferryx answers the same way again, so no Retry is offered.
  expect(screen.queryByTestId("chat-host-refusal-retry")).toBeNull();
  fireEvent.click(screen.getByTestId("chat-host-refusal-terminal"));
  expect(onShowTerminal).toHaveBeenCalledTimes(1);
  expect(screen.queryByTestId("mock-structured-chat-pane")).toBeNull();
  expect(api.structuredTransport).not.toHaveBeenCalled();
});

it("retries opening a paired pane's structured chat after its owner was unreachable", async () => {
  api.invoke
    .mockRejectedValueOnce({
      code: "HOST_UNAVAILABLE",
      message: "no route",
      details: { cause: "unreachable", hostId: "host-9", hostLabel: "studio" },
    })
    .mockResolvedValueOnce({ hostId: "host-9", hostLabel: "studio", sessionId: "sc-remote-2", cwdLabel: "src" })
    .mockResolvedValue({ parts: [] });
  render(<LocalChatPane tabId="tab" leafId="leaf" active visible agentType="codex" onShowTerminal={vi.fn()}
    session={pairedPane} />);
  await screen.findByText("codex");
  fireEvent.click(screen.getByTestId("local-chat-structured-toggle"));
  expect(await screen.findByTestId("chat-host-refusal")).toHaveTextContent("studio is not reachable right now.");
  fireEvent.click(screen.getByTestId("chat-host-refusal-retry"));
  expect(await screen.findByTestId("mock-structured-chat-pane")).toHaveTextContent("sc-remote-2");
  const props = api.structuredPane.mock.lastCall?.[0] as { onShowTerminal?: unknown };
  expect(props.onShowTerminal).toBeTypeOf("function");
});

it("keeps today's text for a paired refusal that names no cause", async () => {
  api.invoke.mockRejectedValue({ code: "INTERNAL", message: "daemon said no", details: {} });
  render(<LocalChatPane tabId="tab" leafId="leaf" active visible agentType="codex" onShowTerminal={vi.fn()}
    session={pairedPane} />);
  await screen.findByText("codex");
  fireEvent.click(screen.getByTestId("local-chat-structured-toggle"));
  expect(await screen.findByText("Structured unavailable: daemon said no")).toBeInTheDocument();
  expect(screen.queryByTestId("chat-host-refusal")).toBeNull();
});
