import { act, renderHook } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";

import { createSupervisorChatClient } from "./supervisorChat";
import type { ChatOp, SupervisorChatTransport, SupervisorMessageRecord } from "./supervisorChatTypes";
import { revokeDrafts } from "../remote/chat/composer/draftStorage";
import { writeMailLanguageOverride } from "../mail/app/i18n/language";
import {
  cancelHeldMessage,
  carryOldDrafts,
  flushHeldMessages,
  heldMessageCount,
  originLabel,
  recordsByRow,
  supervisorMessageNote,
  supervisorPaneIdentity,
  supervisorPaneTransport,
  useHeldMessageCount,
  useHeldMessageDelivery,
  useSentDespiteCancel,
} from "./supervisorPaneChat";

const record = (requestId: string, text: string, surface: string): SupervisorMessageRecord => ({
  requestId,
  text,
  origin: { surface },
  state: "finished",
  detail: null,
});

describe("supervisor pane chat", () => {
  it("says stopping from the holder's typed field until the stop is confirmed", () => {
    const typed = { ...record("1", "long job", "phone"), state: "typed" as const };
    expect(supervisorMessageNote({ ...typed, stopping: true }, "en")).toBe("Stopping");
    expect(supervisorMessageNote({ ...typed, stopping: true }, "ko")).toBe("멈추는 중");
    // A note's free text never makes a row say stopping, and an older holder sends no field.
    expect(supervisorMessageNote({ ...typed, detail: "Stopping…" }, "en")).toBeNull();
    expect(supervisorMessageNote({ ...typed, state: "cancelled", stopping: false }, "en")).toBeNull();
  });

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

  it("a retry of a held message is the same request; the same text sent again is a new one", async () => {
    window.localStorage.clear();
    let away = true;
    const sent: { readonly request: { readonly requestId: string } }[] = [];
    const client = createSupervisorChatClient({
      kind: "desktop",
      async run(op: ChatOp) {
        if (away) return { ok: false, error: { code: "AWAY", message: "away", status: null } };
        sent.push(op as never);
        return { ok: true, value: { status: 200, body: { ok: true, data: null } } };
      },
    } as unknown as SupervisorChatTransport);
    const submit = (requestId: string) =>
      ({ kind: "submit", requestId, target: {} as never, registryId: null, params: { text: "ship it" } as never }) as const;
    const transport = supervisorPaneTransport(client, "default");
    await transport(submit("r1"), new AbortController().signal);
    await transport(submit("r1"), new AbortController().signal);
    expect(heldMessageCount("default")).toBe(1);
    await transport(submit("r2"), new AbortController().signal);
    expect(heldMessageCount("default")).toBe(2);
    away = false;
    await flushHeldMessages(client);
    expect(sent.map((op) => op.request.requestId).sort()).toEqual(["r1", "r2"]);
  });

  it("a cancel during the hand-over stays cancelled when refused and is listed as sent when taken", async () => {
    window.localStorage.clear();
    let away = true;
    const answers: ((value: unknown) => void)[] = [];
    const client = createSupervisorChatClient({
      kind: "desktop",
      run(op: ChatOp) {
        if (away) return Promise.resolve({ ok: false, error: { code: "AWAY", message: "away", status: null } });
        void op;
        return new Promise((resolve) => answers.push(resolve));
      },
    } as unknown as SupervisorChatTransport);
    const submit = (requestId: string) =>
      supervisorPaneTransport(client, "default")(
        { kind: "submit", requestId, target: {} as never, registryId: null, params: { text: requestId } as never },
        new AbortController().signal,
      );
    const outbox = () => JSON.parse(window.localStorage.getItem("ferryx.supervisorPane.outbox.default") ?? "[]") as unknown[];
    const { result } = renderHook(() => useSentDespiteCancel());
    await submit("hand-refused");
    await submit("hand-taken");
    away = false;

    const flush = flushHeldMessages(client);
    await vi.waitFor(() => expect(answers).toHaveLength(1));
    cancelHeldMessage(client, "hand-refused");
    answers[0]!({ ok: true, value: { status: 409, body: { error: { code: "NO", message: "no" } } } });
    await vi.waitFor(() => expect(answers).toHaveLength(2));
    // Refused after the cancel: it does not come back as a failed row.
    expect(outbox()).toHaveLength(1);
    cancelHeldMessage(client, "hand-taken");
    await act(async () => {
      answers[1]!({ ok: true, value: { status: 200, body: { ok: true, data: null } } });
      await flush;
    });
    expect(outbox()).toEqual([]);
    expect(result.current.has("hand-taken")).toBe(true);
    expect(result.current.has("hand-refused")).toBe(false);
  });

  // sps b-m3: the hand-over of a message cancelled meanwhile got no answer, so the holder may run
  // it. On 44433dd01 the flush returned before looking at the cancel, and the bubble read
  // cancelled.
  it("lists a message cancelled during a hand-over that got no answer as possibly sent", async () => {
    window.localStorage.clear();
    let away = true;
    const answers: ((value: unknown) => void)[] = [];
    const client = createSupervisorChatClient({
      kind: "desktop",
      run() {
        if (away) return Promise.resolve({ ok: false, error: { code: "AWAY", message: "away", status: null } });
        return new Promise((resolve) => answers.push(resolve));
      },
    } as unknown as SupervisorChatTransport);
    const { result } = renderHook(() => useSentDespiteCancel());
    await supervisorPaneTransport(client, "default")(
      { kind: "submit", requestId: "hand-lost", target: {} as never, registryId: null, params: { text: "x" } as never },
      new AbortController().signal,
    );
    away = false;
    const flush = flushHeldMessages(client);
    await vi.waitFor(() => expect(answers).toHaveLength(1));
    cancelHeldMessage(client, "hand-lost");
    await act(async () => {
      answers[0]!({ ok: false, error: { code: "AWAY", message: "away", status: null } });
      await flush;
    });
    expect(result.current.has("hand-lost")).toBe(true);
  });

  // sps b-m2: the holder kept the message; only its reply wait ended in a daemon update. It is
  // sent, not failed or held, so nothing offers to send it again.
  it("takes a message whose reply wait ended in an update as sent", async () => {
    window.localStorage.clear();
    const client = createSupervisorChatClient({
      kind: "desktop",
      async run() {
        return { ok: true, value: { status: 503, body: { error: { code: "SUPERVISOR_REPLY_HANDED_OVER", message: "raw" } } } };
      },
    } as unknown as SupervisorChatTransport);
    const sent = await supervisorPaneTransport(client, "default")(
      { kind: "submit", requestId: "kept", target: {} as never, registryId: null, params: { text: "x" } as never },
      new AbortController().signal,
    );
    expect(sent.ok).toBe(true);
    expect(heldMessageCount("default")).toBe(0);
  });

  it("names the app and phone origins in Korean and keeps product names", () => {
    writeMailLanguageOverride("ko");
    try {
      expect([originLabel("desktop"), originLabel("phone"), originLabel("slack")]).toEqual(["앱", "휴대폰", "Slack"]);
    } finally {
      writeMailLanguageOverride(null);
    }
    expect(originLabel("desktop")).toBe("App");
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

  it("offers held messages to the holder again on a timer, with no chat open", async () => {
    window.localStorage.clear();
    vi.useFakeTimers();
    try {
      let away = true;
      const sent: ChatOp[] = [];
      const client = {
        ...createSupervisorChatClient({
          kind: "desktop",
          async run(op: ChatOp) {
            if (away) return { ok: false, error: { code: "AWAY", message: "away", status: null } };
            sent.push(op);
            return { ok: true, value: { status: 200, body: { ok: true, data: null } } };
          },
        } as unknown as SupervisorChatTransport),
        botId: "timer",
      };
      await supervisorPaneTransport(client, "default")(
        { kind: "submit", requestId: "t1", target: {} as never, registryId: null, params: { text: "later" } as never },
        new AbortController().signal,
      );
      const { result } = renderHook(() => useHeldMessageDelivery(client, "en"));
      expect(result.current).toBe(1);
      away = false;
      await act(async () => {
        await vi.advanceTimersByTimeAsync(15_000);
      });
      expect(sent).toHaveLength(1);
      expect(result.current).toBe(0);
    } finally {
      vi.useRealTimers();
    }
  });

  it("says a holder without pane sessions needs an update instead of a retry", async () => {
    window.localStorage.clear();
    const client = createSupervisorChatClient({
      kind: "desktop",
      async run(op: ChatOp) {
        // The phone's device route names a bare 404 HTTP_404; the desktop relay hands it back as is.
        if ((op as { request?: { requestId?: string } }).request?.requestId === "o1") {
          return { ok: false, error: { code: "HTTP_404", message: "missing", status: 404 } };
        }
        return { ok: true, value: { status: 404, body: null } };
      },
    } as unknown as SupervisorChatTransport);
    for (const requestId of ["o1", "o2"]) {
      const answer = await supervisorPaneTransport(client, "default", "ko")(
        { kind: "submit", requestId, target: {} as never, registryId: null, params: { text: "hi" } as never },
        new AbortController().signal,
      );
      expect(answer).toMatchObject({ ok: false, code: "SUPERVISOR_HOLDER_OUTDATED" });
      expect(JSON.stringify(answer)).toContain("업데이트");
    }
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
