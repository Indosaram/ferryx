import { cleanup, fireEvent, render, screen, within } from "@testing-library/react";
import { afterEach, describe, expect, it } from "vitest";

import { onOpenPaneRequest, type OpenPaneRequest } from "../../lib/openPaneRequest";

import { createSupervisorChatClient } from "../../lib/supervisorChat";
import type { ChatOp, ChatResult, ContinuedPane, SupervisorChatTransport, SupervisorThread, ThreadDetail } from "../../lib/supervisorChatTypes";
import { SupervisorHistory, threadMatches } from "./SupervisorHistory";

const thread = { threadId: "t1", title: "Release notes", createdAt: "2026-12-01T00:00:00Z" } as SupervisorThread;
const detail = {
  thread,
  turns: [{ turnId: "a", role: "user", content: "ship the installer", status: "done", createdAt: thread.createdAt }],
  children: [],
} as unknown as ThreadDetail;

afterEach(cleanup);

const pane: ContinuedPane = {
  sessionId: "pane-7", agent: "claude", cwd: "/work/app", opened: true, leftOut: 3, cut: 0, images: [], missingImages: ["/tmp/a.png"],
};

function clientFor(ops: ChatOp[], listed: SupervisorThread = thread, continued: ChatResult<ContinuedPane> = { ok: true, value: pane }) {
  const transport = {
    kind: "desktop",
    async run(op: ChatOp) {
      ops.push(op);
      if (op.op === "continueThread") return continued;
      const value = op.op === "listThreads" ? { threads: [listed] } : detail;
      return { ok: true, value };
    },
    subscribe: () => () => {},
    watchThread: () => () => {},
  } as unknown as SupervisorChatTransport;
  return createSupervisorChatClient(transport);
}

describe("supervisor history", () => {
  it("matches a title or a message", () => {
    expect(threadMatches(thread, undefined, "release")).toBe(true);
    expect(threadMatches(thread, undefined, "installer")).toBe(false);
    expect(threadMatches(thread, detail, "installer")).toBe(true);
  });

  it("reads an old chat without a composer and only with read operations", async () => {
    const ops: ChatOp[] = [];
    render(<SupervisorHistory client={clientFor(ops)} variant="desktop" onClose={() => {}} />);
    fireEvent.click(await screen.findByTestId("chat-history-row"));
    expect(await screen.findByText("ship the installer")).toBeTruthy();
    expect(screen.getByTestId("supervisor-history").querySelector("footer")?.hidden).toBe(true);
    expect(ops.every((op) => op.op === "listThreads" || op.op === "threadDetail")).toBe(true);
  });

  it("continues the owner's own chat in a pane and asks the app to show it", async () => {
    const ops: ChatOp[] = [];
    const opened: OpenPaneRequest[] = [];
    const stop = onOpenPaneRequest((request) => opened.push(request));
    render(<SupervisorHistory client={clientFor(ops, { ...thread, continuable: true })} variant="desktop" onClose={() => {}} />);
    fireEvent.click(await screen.findByTestId("chat-history-row"));
    fireEvent.click(await screen.findByTestId("chat-history-continue"));
    const note = await screen.findByTestId("chat-history-continued");
    stop();
    expect(ops.filter((op) => op.op === "continueThread")).toEqual([{ op: "continueThread", threadId: "t1" }]);
    expect(opened).toEqual([{ sessionId: "pane-7", cwd: "/work/app" }]);
    expect(note.textContent).toContain("claude");
    expect(note.textContent).toContain("3");
    expect(note.textContent).not.toContain("cut short");
  });

  it("says how many long messages the pane was given only in part", async () => {
    render(
      <SupervisorHistory
        client={clientFor([], { ...thread, continuable: true }, { ok: true, value: { ...pane, cut: 2 } })}
        variant="desktop"
        onClose={() => {}}
      />,
    );
    fireEvent.click(await screen.findByTestId("chat-history-row"));
    fireEvent.click(await screen.findByTestId("chat-history-continue"));
    expect((await screen.findByTestId("chat-history-continued")).textContent).toContain("2 long messages were cut short.");
  });

  it("shows a refusal in place and opens nothing", async () => {
    const opened: OpenPaneRequest[] = [];
    const stop = onOpenPaneRequest((request) => opened.push(request));
    const refused: ChatResult<ContinuedPane> = {
      ok: false,
      error: { code: "PANE_AGENT_NOT_INSTALLED", message: "Claude Code is not installed on this computer", status: 409, holderMachineId: null, holderLabel: null },
    };
    render(<SupervisorHistory client={clientFor([], { ...thread, continuable: true }, refused)} variant="mobile" onClose={() => {}} />);
    fireEvent.click(await screen.findByTestId("chat-history-row"));
    fireEvent.click(await screen.findByTestId("chat-history-continue"));
    const refusedNote = await screen.findByTestId("chat-history-continue-refused");
    expect(refusedNote).toHaveTextContent("That agent isn't installed on this computer.");
    expect(within(refusedNote).getByTestId("error-detail")).toHaveTextContent("Claude Code is not installed on this computer");
    stop();
    expect(opened).toEqual([]);
  });

  it("offers no continue for a chat that is not the owner's own", async () => {
    render(<SupervisorHistory client={clientFor([], { ...thread, continuable: false })} variant="desktop" onClose={() => {}} />);
    fireEvent.click(await screen.findByTestId("chat-history-row"));
    await screen.findByText("ship the installer");
    expect(screen.queryByTestId("chat-history-continue")).toBeNull();
  });
});
