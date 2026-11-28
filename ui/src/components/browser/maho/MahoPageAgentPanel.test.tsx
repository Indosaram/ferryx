import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import type { BrowserStoreTab } from "../../../state/browserStore";
import type { BrowserAgentActivity } from "./MahoAgentControl";
import { buildBrowserPageAgentInstruction, MahoPageAgentPanel, type PageAgentConverseFn } from "./MahoPageAgentPanel";

afterEach(() => {
  cleanup();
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
});
