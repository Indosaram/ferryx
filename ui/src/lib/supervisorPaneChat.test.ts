import { describe, expect, it } from "vitest";

import { createSupervisorChatClient } from "./supervisorChat";
import type { ChatOp, SupervisorChatTransport, SupervisorMessageRecord } from "./supervisorChatTypes";
import { carryOldDrafts, flushHeldMessages, recordsByRow, supervisorPaneIdentity, supervisorPaneTransport } from "./supervisorPaneChat";

const record = (requestId: string, text: string, surface: string): SupervisorMessageRecord => ({
  requestId,
  text,
  origin: { surface },
  state: "finished",
  detail: null,
});

describe("supervisor pane chat", () => {
  it("labels rows by request id only", () => {
    const rows = [{ id: "a", requestIds: ["1", "2"] }, { id: "b" }];
    const found = recordsByRow(rows, [record("1", "status?", "slack"), record("2", "and?", "phone")]);
    expect(found.get("a")?.map((item) => item.origin.surface)).toEqual(["slack", "phone"]);
    expect(found.has("b")).toBe(false);
  });

  it("holds a message while the holder is away and sends it once", async () => {
    window.localStorage.clear();
    let away = true;
    const sent: unknown[] = [];
    const client = createSupervisorChatClient({
      kind: "desktop",
      async run(op: ChatOp) {
        if (away) return { ok: false, error: { code: "AWAY", message: "away", status: null } };
        sent.push(op);
        return { ok: true, value: { status: 200, body: { ok: true, data: null } } };
      },
    } as unknown as SupervisorChatTransport);
    const request = { kind: "submit", requestId: "r9", target: {} as never, registryId: null, params: { text: "hi" } as never } as const;
    await supervisorPaneTransport(client, "default")(request, new AbortController().signal);
    away = false;
    await flushHeldMessages(client);
    await flushHeldMessages(client);
    expect(sent).toHaveLength(1);
  });

  it("carries an old thread draft once, filed by bot so a move keeps it", () => {
    window.localStorage.clear();
    const key = `ferryx.chatDraft.${encodeURIComponent(JSON.stringify(["mac-a", "supervisor:work", "t1"]))}`;
    window.localStorage.setItem(key, JSON.stringify({ text: "half", attachments: [] }));
    carryOldDrafts(window.localStorage, "work");
    expect(window.localStorage.getItem(key)).toBeNull();
    expect(supervisorPaneIdentity("work")).toEqual(supervisorPaneIdentity("work"));
    expect(supervisorPaneIdentity("work").hostId).not.toBe(supervisorPaneIdentity(undefined).hostId);
  });

  it("sends a pane request to its session and keeps the refusal code", async () => {
    const ops: ChatOp[] = [];
    const client = createSupervisorChatClient({
      kind: "desktop",
      async run(op: ChatOp) {
        ops.push(op);
        return { ok: true, value: { status: 409, body: { error: { code: "SUPERVISOR_STOP_NOT_ALLOWED", message: "no" } } } };
      },
    } as unknown as SupervisorChatTransport);
    const transport = supervisorPaneTransport(client, "default");
    const result = await transport(
      { kind: "stop", requestId: "r1", target: {} as never, registryId: null, params: {} as never },
      new AbortController().signal,
    );
    expect(ops[0]).toMatchObject({ op: "supervisorPane", session: "default" });
    expect(result).toMatchObject({ ok: false, code: "SUPERVISOR_STOP_NOT_ALLOWED" });
  });
});
