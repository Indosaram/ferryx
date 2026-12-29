import { act, renderHook } from "@testing-library/react";
import { describe, expect, it } from "vitest";

import { createSupervisorChatClient } from "./supervisorChat";
import type { ChatOp, SupervisorChatTransport, SupervisorMessageRecord } from "./supervisorChatTypes";
import { revokeDrafts } from "../remote/chat/composer/draftStorage";
import {
  carryOldDrafts,
  flushHeldMessages,
  heldMessageCount,
  recordsByRow,
  supervisorPaneIdentity,
  supervisorPaneTransport,
  useHeldMessageCount,
} from "./supervisorPaneChat";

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

  it("removes an unpaired computer's held messages and drafts", () => {
    window.localStorage.clear();
    const draft = `ferryx.chatDraft.${encodeURIComponent(JSON.stringify(["supervisor:work", "supervisor", "1", "x"]))}`;
    window.localStorage.setItem("ferryx.supervisorPane.servedBy.work", "mac-a");
    window.localStorage.setItem("ferryx.supervisorPane.outbox.work", "[]");
    window.localStorage.setItem(draft, "{}");
    revokeDrafts(window.localStorage, "mac-a");
    expect(window.localStorage.getItem("ferryx.supervisorPane.outbox.work")).toBeNull();
    expect(window.localStorage.getItem(draft)).toBeNull();
  });

  it("counts the messages held for one bot, redrawn as they are held, refused and sent", async () => {
    window.localStorage.clear();
    // Away until the holder returns; then it refuses the first message it is handed and takes the rest.
    let away = true;
    let handed = 0;
    const client = {
      ...createSupervisorChatClient({
        kind: "desktop",
        async run() {
          if (away) return { ok: false, error: { code: "AWAY", message: "away", status: null } };
          handed += 1;
          if (handed === 1) return { ok: true, value: { status: 409, body: { error: { code: "NO", message: "no" } } } };
          return { ok: true, value: { status: 200, body: { ok: true, data: null } } };
        },
      } as unknown as SupervisorChatTransport),
      botId: "work",
    };
    const submit = (requestId: string) =>
      act(async () => {
        await supervisorPaneTransport(client, "default")(
          { kind: "submit", requestId, target: {} as never, registryId: null, params: { text: requestId } as never },
          new AbortController().signal,
        );
      });
    const { result } = renderHook(() => useHeldMessageCount("work"));
    expect(result.current).toBe(0);
    await submit("r1");
    await submit("r2");
    expect(result.current).toBe(2);
    expect(heldMessageCount("default")).toBe(0);

    // The refused one stays on this device as failed, which no longer waits; the taken one is gone.
    away = false;
    await act(async () => flushHeldMessages(client));
    expect(handed).toBe(2);
    expect(result.current).toBe(0);
    expect(JSON.parse(window.localStorage.getItem("ferryx.supervisorPane.outbox.work") ?? "[]")).toHaveLength(1);
  });

  it("edits and removes a held message, which survives a reload", async () => {
    window.localStorage.clear();
    const away = createSupervisorChatClient({
      kind: "desktop",
      async run() {
        return { ok: false, error: { code: "AWAY", message: "away", status: null } };
      },
    } as unknown as SupervisorChatTransport);
    const call = (requestId: string, params: object) =>
      supervisorPaneTransport(away, "default")(
        { kind: "queue", requestId, target: {} as never, registryId: null, params: params as never },
        new AbortController().signal,
      );
    await call("r1", { action: "enqueue", text: "one" });
    await call("e1", { action: "edit", id: "r1", text: "two" });
    // A new transport reads what storage kept, as after a reload.
    expect(await call("l1", { action: "list" })).toMatchObject({ ok: true, data: { rows: [{ id: "r1", text: "two", state: "queued" }] } });
    expect(await call("d1", { action: "remove", id: "r1" })).toMatchObject({ ok: true, data: { rows: [] } });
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
