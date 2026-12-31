import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { toast } from "sonner";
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

  it("shows a request the change event never delivered", async () => {
    // F3 r3b todo 76: the mounted card read an empty overview, the grant request was added
    // afterwards and its change event never reached the listener (a webview (re)load raced
    // the emit). The card must not stay blind until the next event it happens to hear: any
    // later wake-up re-reads the authoritative overview, so a request the event stream
    // missed still renders. A surface that trusts the event payload instead leaves the card
    // hidden here, because this wake-up carries an empty list while the backend holds the
    // request.
    backend([]);
    render(<BrowserAgentApprovalCard />);
    await vi.waitFor(() => expect(agent.onBrowserAgentApprovals).toHaveBeenCalled());
    expect(screen.queryByTestId("browser-agent-approval")).toBeNull();

    backend([grant]);
    await act(async () => {
      agent.listener?.([]);
    });
    expect(await screen.findByText("Let qa-a use http://127.0.0.1:18761?")).toBeInTheDocument();
  });

  it("drops a card whose request the backend no longer holds", async () => {
    // The same re-read keeps the list honest the other way: a card whose request expired or
    // was answered elsewhere disappears on the next wake-up even when its removal event was
    // the one that got lost. A surface that trusts the event payload keeps the stale request
    // on screen, because this wake-up still carries it.
    backend([grant]);
    render(<BrowserAgentApprovalCard />);
    expect(await screen.findByText("Let qa-a use http://127.0.0.1:18761?")).toBeInTheDocument();

    backend([]);
    await act(async () => {
      agent.listener?.([grant]);
    });
    await vi.waitFor(() => expect(screen.queryByTestId("browser-agent-approval")).toBeNull());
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
    backend([pairing, grant]);
    await act(async () => {
      agent.listener?.([]);
    });
    expect(await screen.findByText(/Allow "qa-a"/)).toBeInTheDocument();
    expect(screen.getByText("1 more waiting")).toBeInTheDocument();
    backend([]);
    await act(async () => {
      agent.listener?.([grant]);
    });
    await vi.waitFor(() => expect(screen.queryByTestId("browser-agent-approval")).toBeNull());
  });

  it("keeps the card and shows readable text with Dismiss when resolving fails", async () => {
    backend([grant]);
    agent.resolveBrowserAgentApproval.mockRejectedValue({ code: "BROWSER_APPROVAL_NOT_FOUND", message: "expired" });
    render(<BrowserAgentApprovalCard />);
    fireEvent.click(await screen.findByRole("button", { name: "Approve" }));
    const alert = await screen.findByRole("alert");
    expect(alert.querySelector(":scope > span")).toHaveTextContent("That approval request is no longer active.");
    expect(alert.querySelector(":scope > span")).not.toHaveTextContent("BROWSER_APPROVAL_NOT_FOUND");
    expect(screen.getByTestId("error-detail")).toHaveTextContent("BROWSER_APPROVAL_NOT_FOUND: expired");
    expect(screen.getByTestId("browser-agent-approval")).toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "Dismiss" }));
    expect(screen.queryByRole("alert")).toBeNull();
  });

  it("reports a failed answer even when another request refreshed the list meanwhile", async () => {
    backend([pairing]);
    let fail!: (error: unknown) => void;
    agent.resolveBrowserAgentApproval.mockImplementation(() => new Promise((_resolve, reject) => { fail = reject; }));
    render(<BrowserAgentApprovalCard />);
    fireEvent.click(await screen.findByRole("button", { name: "Deny" }));
    await act(async () => agent.listener?.([pairing, grant]));
    await act(async () => fail({ code: "INTERNAL_ERROR", message: "boom" }));
    expect(screen.getByRole("button", { name: "Dismiss" })).toBeInTheDocument();
  });

  it("tells a failed answer in a toast, not on the next request's card, once its card is gone", async () => {
    const toastError = vi.spyOn(toast, "error").mockReturnValue("toast");
    backend([pairing, grant]);
    let fail!: (error: unknown) => void;
    agent.resolveBrowserAgentApproval.mockImplementation(() => new Promise((_resolve, reject) => { fail = reject; }));
    render(<BrowserAgentApprovalCard />);
    fireEvent.click(await screen.findByRole("button", { name: "Deny" }));
    agent.getBrowserAgentOverview.mockImplementation(async () => overview([grant]));
    await act(async () => agent.listener?.([grant]));
    await act(async () => fail({ code: "BROWSER_APPROVAL_NOT_FOUND", message: "expired" }));
    expect(screen.queryByRole("alert")).toBeNull();
    expect(toastError).toHaveBeenCalledExactlyOnceWith(
      "That approval request is no longer active.",
      expect.objectContaining({
        action: expect.objectContaining({ label: "Copy details" }),
      }),
    );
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

  it("names a domain grant with its subdomains and cautions that it is broad", async () => {
    backend([
      {
        id: "d1",
        kind: "originGrant",
        controller: controllerId,
        origin: "https://*.example.com:443",
        breadth: "domain",
        scopes: ["read"],
        expiresInMs: 60_000,
      },
    ]);
    render(<BrowserAgentApprovalCard />);
    expect(await screen.findByText("Let qa-a use example.com and all its subdomains?")).toBeInTheDocument();
    expect(screen.getByTestId("browser-agent-approval")).toHaveAttribute("data-risk", "broad");
    expect(screen.getByTestId("browser-agent-approval-broad")).toHaveTextContent(/whole domain/);
    expect(screen.queryByTestId("browser-agent-approval-eval-all")).toBeNull();
    fireEvent.click(screen.getByTestId("browser-agent-approval-remember"));
    fireEvent.click(screen.getByRole("button", { name: "Approve" }));
    await vi.waitFor(() => expect(agent.resolveBrowserAgentApproval).toHaveBeenCalledWith("d1", "approvePersistent"));
  });

  it("cautions about an all-sites grant without scripts", async () => {
    backend([
      { id: "s1", kind: "originGrant", controller: controllerId, origin: "*", breadth: "allSites", scopes: ["read", "interact"], expiresInMs: 60_000 },
    ]);
    render(<BrowserAgentApprovalCard />);
    expect(await screen.findByText("Let qa-a use every website?")).toBeInTheDocument();
    expect(screen.getByText(/click and type on every website/)).toBeInTheDocument();
    expect(screen.getByTestId("browser-agent-approval-broad")).toHaveTextContent(/every website you open/);
    expect(screen.getByRole("button", { name: "Approve" })).toBeEnabled();
  });

  it("holds Approve for scripts on every website until the warning is acknowledged", async () => {
    backend([
      { id: "e1", kind: "originGrant", controller: controllerId, origin: "*", breadth: "allSites", scopes: ["eval"], expiresInMs: 60_000 },
    ]);
    render(<BrowserAgentApprovalCard />);
    const warning = await screen.findByTestId("browser-agent-approval-eval-all");
    expect(warning).toHaveTextContent(/Scripts on every website/);
    expect(warning).toHaveTextContent(/Saved passwords stay blocked/);
    expect(screen.getByTestId("browser-agent-approval")).toHaveAttribute("data-risk", "evalAll");
    const approve = screen.getByRole("button", { name: "Approve" });
    expect(approve).toBeDisabled();
    fireEvent.click(approve);
    expect(agent.resolveBrowserAgentApproval).not.toHaveBeenCalled();
    fireEvent.click(screen.getByTestId("browser-agent-approval-eval-all-ack"));
    expect(approve).toBeEnabled();
    fireEvent.click(approve);
    await vi.waitFor(() => expect(agent.resolveBrowserAgentApproval).toHaveBeenCalledWith("e1", "approveOnce"));
  });

  it("lets the user deny scripts on every website without acknowledging", async () => {
    backend([
      { id: "e2", kind: "originGrant", controller: controllerId, origin: "*", breadth: "allSites", scopes: ["eval"], expiresInMs: 60_000 },
    ]);
    render(<BrowserAgentApprovalCard />);
    fireEvent.click(await screen.findByRole("button", { name: "Deny" }));
    await vi.waitFor(() => expect(agent.resolveBrowserAgentApproval).toHaveBeenCalledWith("e2", "deny"));
  });

  // F_theme r10: the card is not a modal, so the Browser-mode tab chords stay live while it shows.
  it("does not block the Browser-mode tab chords while pending", async () => {
    backend([grant]);
    render(<BrowserAgentApprovalCard />);
    await screen.findByTestId("browser-agent-approval");
    expect(isBrowserModeBlockedByModal()).toBe(false);
  });
});
