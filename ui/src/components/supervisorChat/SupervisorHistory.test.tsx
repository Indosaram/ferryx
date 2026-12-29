import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it } from "vitest";

import { createSupervisorChatClient } from "../../lib/supervisorChat";
import type { ChatOp, SupervisorChatTransport, SupervisorThread, ThreadDetail } from "../../lib/supervisorChatTypes";
import { SupervisorHistory, threadMatches } from "./SupervisorHistory";

const thread = { threadId: "t1", title: "Release notes", createdAt: "2026-12-01T00:00:00Z" } as SupervisorThread;
const detail = {
  thread,
  turns: [{ turnId: "a", role: "user", content: "ship the installer", status: "done", createdAt: thread.createdAt }],
  children: [],
} as unknown as ThreadDetail;

afterEach(cleanup);

function clientFor(ops: ChatOp[]) {
  const transport = {
    kind: "desktop",
    async run(op: ChatOp) {
      ops.push(op);
      const value = op.op === "listThreads" ? { threads: [thread] } : detail;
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
});
