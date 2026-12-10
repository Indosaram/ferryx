import { cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import type { BrowserPageContext } from "../../../lib/browserAgent";
import { browserAgentAttachments, type AttachAgentRequest, type AttachAgentResult } from "../../../lib/browserAgentAttach";
import type { BrowserStoreTab } from "../../../state/browserStore";
import type { BrowserAgentActivity } from "./MahoAgentControl";
import { buildBrowserPageAgentInstruction, MahoPageAgentPanel, type PageAgentConverseFn } from "./MahoPageAgentPanel";

afterEach(() => {
  cleanup();
  browserAgentAttachments.reset();
});

const sampleTab: BrowserStoreTab = {
  browserId: "tab-pr-1",
  spaceId: "space-1",
  url: "https://github.com/Indosaram/ferryx/pull/51",
  title: "Fix claim lease release",
  section: "today",
  order: 0,
  lastActiveAt: 1000,
};

function makeActivity(overrides: Partial<BrowserAgentActivity> = {}): BrowserAgentActivity {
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
    ...overrides,
  };
}

describe("MahoPageAgentPanel", () => {
  it("embeds the active tab browserId, url, title, and CLI targeting syntax into the instruction", () => {
    const instruction = buildBrowserPageAgentInstruction(sampleTab, "Click Merge");
    expect(instruction).toContain("browserId=tab-pr-1");
    expect(instruction).toContain("url=https://github.com/Indosaram/ferryx/pull/51");
    expect(instruction).toContain("title=Fix claim lease release");
    expect(instruction).toContain("--browser-id tab-pr-1");
    expect(instruction).toContain("Click Merge");
  });

  it("converses with the app-channel supervisor without requiring a projectId and renders the reply", async () => {
    const converse = vi.fn<PageAgentConverseFn>(async () => ({
      reply: { id: "reply-1", text: "Two checks passed; clicking Merge on PR #51 now.", createdAt: 1000 },
    }));
    render(
      <MahoPageAgentPanel
        tab={sampleTab}
        activity={makeActivity()}
        onClose={vi.fn()}
        converse={converse}
      />,
    );

    const textarea = screen.getByLabelText("Ask agent on this page");
    fireEvent.change(textarea, { target: { value: "Summarize the checks and click Merge" } });
    fireEvent.click(screen.getByRole("button", { name: "Send to page agent" }));

    await waitFor(() => expect(converse).toHaveBeenCalledTimes(1));
    const [arg] = converse.mock.calls[0]!;
    expect(arg.mentions).toEqual([]);
    expect(arg.text).toContain("browserId=tab-pr-1");
    expect(arg.text).toContain("Summarize the checks and click Merge");
    expect(await screen.findByText("Two checks passed; clicking Merge on PR #51 now.")).toBeInTheDocument();
  });

  it("auto-submits a pendingPrompt and offers one-click supervisor enable + retry when offline", async () => {
    const converse = vi
      .fn<PageAgentConverseFn>()
      .mockRejectedValueOnce({ code: "SUPERVISOR_OFFLINE", message: "Daemon hub is stopped" })
      .mockResolvedValueOnce({
        reply: { id: "reply-2", text: "Filled the checkout form.", createdAt: 2000 },
      });
    const enableSupervisor = vi.fn(async () => {});
    const onHandled = vi.fn();
    render(
      <MahoPageAgentPanel
        tab={sampleTab}
        activity={makeActivity()}
        pendingPrompt={{ id: 7, text: "Fill the checkout form" }}
        onPendingPromptHandled={onHandled}
        onClose={vi.fn()}
        converse={converse}
        enableSupervisor={enableSupervisor}
      />,
    );

    await waitFor(() => expect(converse).toHaveBeenCalledTimes(1));
    expect(onHandled).toHaveBeenCalledTimes(1);
    expect(await screen.findByRole("alert")).toHaveTextContent("SUPERVISOR_OFFLINE: Daemon hub is stopped");

    fireEvent.click(screen.getByRole("button", { name: "Turn on Supervisor & retry" }));
    await waitFor(() => expect(enableSupervisor).toHaveBeenCalledTimes(1));
    await waitFor(() => expect(converse).toHaveBeenCalledTimes(2));
    expect(await screen.findByText("Filled the checkout form.")).toBeInTheDocument();
  });

  it("shows a Stop button calling takeOver while an agent controls the page", () => {
    const takeOver = vi.fn(async () => {});
    render(
      <MahoPageAgentPanel
        tab={sampleTab}
        activity={makeActivity({
          controlledBrowserIds: ["tab-pr-1"],
          controllerLabelFor: () => "Claude",
          takeOver,
        })}
        onClose={vi.fn()}
        converse={vi.fn(async () => ({}))}
      />,
    );

    expect(screen.getByText("Claude is operating on this page")).toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "Stop" }));
    expect(takeOver).toHaveBeenCalledWith("tab-pr-1");
  });

  const docsTab: BrowserStoreTab = {
    browserId: "tab-docs",
    spaceId: "space-1",
    url: "https://docs.example.com/api",
    title: "API docs",
    section: "today",
    order: 1,
    lastActiveAt: 900,
  };

  function pageContext(browserId: string, overrides: Partial<BrowserPageContext> = {}): BrowserPageContext {
    return { browserId, url: `https://${browserId}.test/`, title: browserId, selection: null, text: `body of ${browserId}`, truncated: false, ...overrides };
  }

  it("sends the page context and the @-mentioned tabs with the prompt", async () => {
    const converse = vi.fn<PageAgentConverseFn>(async () => ({ reply: { id: "r", text: "done", createdAt: 1 } }));
    const readContext = vi.fn(async (browserId: string) => pageContext(browserId));
    render(
      <MahoPageAgentPanel
        tab={sampleTab}
        activity={makeActivity()}
        onClose={vi.fn()}
        converse={converse}
        tabs={[sampleTab, docsTab]}
        readContext={readContext}
        defaultAgentId={null}
      />,
    );
    const textarea = screen.getByLabelText("Ask agent on this page");
    fireEvent.change(textarea, { target: { value: "Compare with @ap" } });
    const listbox = screen.getByRole("listbox", { name: "Mention a tab" });
    const options = within(listbox).getAllByRole("option");
    expect(options).toHaveLength(1);
    expect(listbox).toHaveTextContent("API docs");
    fireEvent.keyDown(textarea, { key: "Enter" });
    expect((textarea as HTMLTextAreaElement).value).toBe("Compare with @API-docs ");
    expect(screen.queryByRole("listbox")).toBeNull();
    fireEvent.keyDown(textarea, { key: "Enter" });

    await waitFor(() => expect(converse).toHaveBeenCalledTimes(1));
    const [arg] = converse.mock.calls[0]!;
    expect(arg.mentions).toEqual([]);
    expect(arg.tabMentions).toEqual(["tab-docs"]);
    expect(arg.text).toContain('<page browser-id="tab-pr-1">');
    expect(arg.text).toContain("body of tab-pr-1");
    expect(arg.text).toContain("- browserId=tab-docs");
    expect(arg.text).toContain("body of tab-docs");
    expect(readContext).toHaveBeenCalledWith("tab-pr-1", false);
    expect(readContext).toHaveBeenCalledWith("tab-docs", false);
    expect(await screen.findByTestId("maho-page-agent-entry-mentions")).toHaveTextContent("With @API-docs");
  });

  it("forwards command bar mentions of a pending prompt", async () => {
    const converse = vi.fn<PageAgentConverseFn>(async () => ({}));
    render(
      <MahoPageAgentPanel
        tab={sampleTab}
        activity={makeActivity()}
        pendingPrompt={{ id: 1, text: "Compare", mentions: ["tab-docs", "gone"] }}
        onClose={vi.fn()}
        converse={converse}
        tabs={[sampleTab, docsTab]}
        readContext={async (browserId) => pageContext(browserId)}
      />,
    );
    await waitFor(() => expect(converse).toHaveBeenCalledTimes(1));
    expect(converse.mock.calls[0]![0].tabMentions).toEqual(["tab-docs"]);
  });

  it("does not read a private page until the user ticks it", async () => {
    const converse = vi.fn<PageAgentConverseFn>(async () => ({}));
    const readContext = vi.fn(async (browserId: string) => pageContext(browserId));
    const privateTab = { ...sampleTab, private: true };
    render(
      <MahoPageAgentPanel tab={privateTab} activity={makeActivity()} onClose={vi.fn()} converse={converse} readContext={readContext} />,
    );
    const textarea = screen.getByLabelText("Ask agent on this page");
    fireEvent.change(textarea, { target: { value: "first" } });
    fireEvent.keyDown(textarea, { key: "Enter" });
    await waitFor(() => expect(converse).toHaveBeenCalledTimes(1));
    expect(readContext).not.toHaveBeenCalled();
    expect(converse.mock.calls[0]![0].text).not.toContain("<page");

    fireEvent.click(screen.getByLabelText("Include this private page's text"));
    fireEvent.change(textarea, { target: { value: "second" } });
    fireEvent.keyDown(textarea, { key: "Enter" });
    await waitFor(() => expect(converse).toHaveBeenCalledTimes(2));
    expect(readContext).toHaveBeenCalledWith("tab-pr-1", true);
  });

  it("offers to spawn a new agent instead of a dead end when the supervisor is off", async () => {
    const converse = vi.fn<PageAgentConverseFn>().mockRejectedValue({ code: "SUPERVISOR_OFFLINE", message: "off" });
    const attach = vi.fn(async (request: AttachAgentRequest): Promise<AttachAgentResult> => ({
      ok: true,
      origin: "https://github.com:443",
      placed: true,
      attachment: {
        browserId: request.tab.browserId,
        controllerId: "c1",
        agent: request.agent,
        label: "Codex",
        backendSessionId: "b1",
        attachedAt: 1,
      },
    }));
    render(
      <MahoPageAgentPanel
        tab={sampleTab}
        activity={makeActivity()}
        pendingPrompt={{ id: 3, text: "Merge it" }}
        onClose={vi.fn()}
        converse={converse}
        attach={attach}
        readContext={async (browserId) => pageContext(browserId)}
        defaultAgentId="codex"
      />,
    );
    fireEvent.click(await screen.findByRole("button", { name: "Spawn a new agent" }));
    await waitFor(() => expect(attach).toHaveBeenCalledTimes(1));
    expect(attach.mock.calls[0]![0]).toMatchObject({ agent: "codex", request: "Merge it", tab: { browserId: "tab-pr-1" } });
    expect(await screen.findByText(/Codex is attached to this tab\. Approve its access to https:\/\/github\.com:443/)).toBeInTheDocument();
  });

  it("attaches the picked agent with the draft and shows a refusal's code", async () => {
    const attach = vi.fn(async (): Promise<AttachAgentResult> => ({ ok: false, code: "AGENT_NOT_INSTALLED", message: "not installed" }));
    render(
      <MahoPageAgentPanel tab={sampleTab} activity={makeActivity()} onClose={vi.fn()} converse={vi.fn(async () => ({}))} attach={attach} defaultAgentId={null} />,
    );
    fireEvent.change(screen.getByLabelText("Agent to attach"), { target: { value: "opencode" } });
    fireEvent.change(screen.getByLabelText("Ask agent on this page"), { target: { value: "Review this PR" } });
    fireEvent.click(screen.getByRole("button", { name: "Attach agent to this tab" }));
    await waitFor(() => expect(attach).toHaveBeenCalledWith(expect.objectContaining({ agent: "opencode", request: "Review this PR" })));
    expect(await screen.findByRole("alert")).toHaveTextContent("AGENT_NOT_INSTALLED: not installed");
  });

  it("shows the attached agent and detaches it without stopping it", async () => {
    browserAgentAttachments.set({ browserId: "tab-pr-1", controllerId: "c9", agent: "claude", label: "Claude Code", backendSessionId: "b", attachedAt: 1 });
    const detach = vi.fn(async () => ({ ok: true }));
    render(
      <MahoPageAgentPanel tab={sampleTab} activity={makeActivity()} onClose={vi.fn()} converse={vi.fn(async () => ({}))} detach={detach} />,
    );
    expect(screen.getByTestId("maho-page-agent-attached")).toHaveTextContent("Claude Code attached");
    fireEvent.click(screen.getByRole("button", { name: "Detach" }));
    await waitFor(() => expect(detach).toHaveBeenCalledWith("tab-pr-1"));
  });

  it("prefills the composer with a selection without sending it", () => {
    const converse = vi.fn<PageAgentConverseFn>(async () => ({}));
    const onPrefillHandled = vi.fn();
    render(
      <MahoPageAgentPanel
        tab={sampleTab}
        activity={makeActivity()}
        prefill={{ id: 1, text: "About this selection on the page:\n> chosen\n\n" }}
        onPrefillHandled={onPrefillHandled}
        onClose={vi.fn()}
        converse={converse}
      />,
    );
    expect((screen.getByLabelText("Ask agent on this page") as HTMLTextAreaElement).value).toContain("> chosen");
    expect(onPrefillHandled).toHaveBeenCalledTimes(1);
    expect(converse).not.toHaveBeenCalled();
  });
});
