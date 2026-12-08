import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { BrowserAgentApprovalCard } from "./BrowserAgentApprovalCard";
import type { BrowserAgentApproval, BrowserAgentOverview } from "../lib/browserAgent";
import { useNativeTerminalVisibility } from "../lib/nativeTerminalVisibility";
import { isBrowserModeBlockedByModal } from "../lib/shortcuts";

function NativeSurfaceProbe() {
  return <span data-testid="native-surface-probe">{String(useNativeTerminalVisibility())}</span>;
}

const agent = vi.hoisted(() => ({
  getBrowserAgentOverview: vi.fn(),
  resolveBrowserAgentApproval: vi.fn(),
  onBrowserAgentApprovals: vi.fn(),
  listener: null as null | ((pending: unknown) => void),
}));

vi.mock("../lib/browserAgent", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../lib/browserAgent")>()),
  getBrowserAgentOverview: agent.getBrowserAgentOverview,
  resolveBrowserAgentApproval: agent.resolveBrowserAgentApproval,
  onBrowserAgentApprovals: agent.onBrowserAgentApprovals,
}));

const controllerId = "0f8fad5b-d9cb-469f-a165-70867728950e";
const pairing: BrowserAgentApproval = { id: "a1", kind: "pairController", controller: controllerId, label: "qa-a", expiresInMs: 60_000 };
const grant: BrowserAgentApproval = {
  id: "a2",
  kind: "originGrant",
  controller: controllerId,
  origin: "http://127.0.0.1:18761",
  scopes: ["read", "interact"],
  expiresInMs: 60_000,
};

function overview(pending: BrowserAgentApproval[]): BrowserAgentOverview {
  return {
    settings: { requirePairing: true },
    pending,
    controllers: [{ id: controllerId, label: "qa-a", revoked: false, grants: [] }],
  };
}

function backend(pending: BrowserAgentApproval[]) {
  agent.getBrowserAgentOverview.mockImplementation(async () => overview(pending));
  agent.resolveBrowserAgentApproval.mockImplementation(async () => undefined);
  agent.onBrowserAgentApprovals.mockImplementation(async (listener: (pending: unknown) => void) => {
    agent.listener = listener;
    return () => {
      agent.listener = null;
    };
  });
}

describe("BrowserAgentApprovalCard", () => {
  beforeEach(() => {
    vi.resetAllMocks();
    agent.listener = null;
  });
  afterEach(cleanup);

  it("renders nothing while no request is pending", async () => {
    backend([]);
    const { container } = render(<BrowserAgentApprovalCard />);
    await vi.waitFor(() => expect(agent.getBrowserAgentOverview).toHaveBeenCalled());
    expect(container).toBeEmptyDOMElement();
  });

  it("allows a pairing once", async () => {
    backend([pairing]);
    render(<BrowserAgentApprovalCard />);
    expect(await screen.findByText(/Allow "qa-a" to control the browser\?/)).toBeInTheDocument();
    expect(screen.queryByTestId("browser-agent-approval-remember")).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "Allow" }));
    await vi.waitFor(() => expect(agent.resolveBrowserAgentApproval).toHaveBeenCalledWith("a1", "approveOnce"));
    await vi.waitFor(() => expect(screen.queryByTestId("browser-agent-approval")).toBeNull());
  });

  it("keeps a site grant only when the persistence box is ticked", async () => {
    backend([grant]);
    render(<BrowserAgentApprovalCard />);
    expect(await screen.findByText("Let qa-a use http://127.0.0.1:18761?")).toBeInTheDocument();
    fireEvent.click(screen.getByTestId("browser-agent-approval-remember"));
    fireEvent.click(screen.getByRole("button", { name: "Approve" }));
    await vi.waitFor(() => expect(agent.resolveBrowserAgentApproval).toHaveBeenCalledWith("a2", "approvePersistent"));
  });

  it("denies the request", async () => {
    backend([grant]);
    render(<BrowserAgentApprovalCard />);
    fireEvent.click(await screen.findByRole("button", { name: "Deny" }));
    await vi.waitFor(() => expect(agent.resolveBrowserAgentApproval).toHaveBeenCalledWith("a2", "deny"));
  });

  it("allows a native capability for the session", async () => {
    backend([{ id: "a4", kind: "nativeCapability", controller: controllerId, tool: "browser.focus", expiresInMs: 60_000 }]);
    render(<BrowserAgentApprovalCard />);
    fireEvent.click(await screen.findByRole("button", { name: "Allow for this session" }));
    await vi.waitFor(() => expect(agent.resolveBrowserAgentApproval).toHaveBeenCalledWith("a4", "approveForSession"));
  });

  it("offers the session approval only for native capabilities", async () => {
    backend([grant]);
    render(<BrowserAgentApprovalCard />);
    await screen.findByRole("button", { name: "Approve" });
    expect(screen.queryByRole("button", { name: "Allow for this session" })).toBeNull();
  });

  it("names the one file a file capability may use", async () => {
    const capability: BrowserAgentApproval = {
      id: "a3",
      kind: "fileCapability",
      controller: controllerId,
      tool: "browser.screenshot",
      path: "/tmp/shot.png",
      expiresInMs: 60_000,
    };
    backend([capability]);
    render(<BrowserAgentApprovalCard />);
    expect(await screen.findByText("Let qa-a run browser.screenshot once?")).toBeInTheDocument();
    expect(screen.getByText(/\/tmp\/shot\.png/)).toBeInTheDocument();
  });

  it("follows the backend's change event and shows the next request", async () => {
    backend([]);
    render(<BrowserAgentApprovalCard />);
    await vi.waitFor(() => expect(agent.listener).not.toBeNull());
    act(() => agent.listener?.([pairing, grant]));
    expect(await screen.findByText(/Allow "qa-a"/)).toBeInTheDocument();
    expect(screen.getByText("1 more waiting")).toBeInTheDocument();
    act(() => agent.listener?.([]));
    await vi.waitFor(() => expect(screen.queryByTestId("browser-agent-approval")).toBeNull());
  });

  it("keeps the card and shows the code when resolving fails", async () => {
    backend([grant]);
    agent.resolveBrowserAgentApproval.mockRejectedValue({ code: "BROWSER_APPROVAL_NOT_FOUND", message: "expired" });
    render(<BrowserAgentApprovalCard />);
    fireEvent.click(await screen.findByRole("button", { name: "Approve" }));
    expect(await screen.findByRole("alert")).toHaveTextContent("BROWSER_APPROVAL_NOT_FOUND");
    expect(screen.getByTestId("browser-agent-approval")).toBeInTheDocument();
  });

  it("makes native page views yield while a request is pending so they cannot paint over the card", async () => {
    backend([grant]);
    render(
      <>
        <NativeSurfaceProbe />
        <BrowserAgentApprovalCard />
      </>,
    );
    expect(screen.getByTestId("native-surface-probe")).toHaveTextContent("true");
    await screen.findByTestId("browser-agent-approval");
    await vi.waitFor(() => expect(screen.getByTestId("native-surface-probe")).toHaveTextContent("false"));
  });

  // F_theme r10: the card is not a modal, so the Browser-mode tab chords stay live while it shows.
  it("does not block the Browser-mode tab chords while pending", async () => {
    backend([grant]);
    render(<BrowserAgentApprovalCard />);
    await screen.findByTestId("browser-agent-approval");
    expect(isBrowserModeBlockedByModal()).toBe(false);
  });
});
