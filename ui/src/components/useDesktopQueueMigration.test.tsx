import { renderHook, waitFor } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import type { TerminalSession } from "../lib/types";
import { useDesktopQueueMigration } from "./useDesktopQueueMigration";

const sent: { session: string; requestId: string }[] = [];
vi.mock("../lib/desktopChatIpc", () => ({
  desktopChatIdentity: async () => ({ hostId: "local", ownerId: "owner-1", epoch: "1" }),
  desktopChatIpcTransport: async (request: { requestId: string; target: { target: { backendSessionId: string } } }) => {
    sent.push({ session: request.target.target.backendSessionId, requestId: request.requestId });
    return { ok: true, data: { rows: [] } };
  },
}));

const key = "ferryx.referenceChat.followUp:local|sess-unopened";

describe("useDesktopQueueMigration", () => {
  beforeEach(() => {
    sent.length = 0;
    localStorage.clear();
  });

  it("moves the queue of a pane whose chat was never opened", async () => {
    localStorage.setItem(key, JSON.stringify({
      version: 1,
      messages: [{ id: "q1", text: "later", ownerId: "owner-1", epoch: "1", phase: "queued" }],
    }));
    const sessions: Record<string, TerminalSession> = {
      pane: { id: "pane", backendSessionId: "sess-unopened" } as TerminalSession,
    };

    renderHook(() => useDesktopQueueMigration(sessions));

    await waitFor(() => expect(localStorage.getItem(key)).toBeNull());
    expect(sent).toEqual([{ session: "sess-unopened", requestId: "q1" }]);
  });
});
