import { describe, expect, it } from "vitest";
import { referenceDraftKey, type ReferenceTargetRef } from "./referenceTypes";
import {
  LEGACY_FOLLOW_UP_STORAGE_PREFIX,
  migrateLegacyFollowUpQueue,
  type SendQueueCall,
  type SendQueueReply,
} from "./scheduledSendQueue";

const target: ReferenceTargetRef = {
  target: { hostId: "local", ownerId: "owner-1", epoch: "1", backendSessionId: "sess-1" },
  providerSessionId: "conv-1",
};
const key = LEGACY_FOLLOW_UP_STORAGE_PREFIX + referenceDraftKey(target);
const ok: SendQueueReply = { ok: true, data: { rows: [] } };

function legacy(rows: readonly Record<string, unknown>[]) {
  const map = new Map([[key, JSON.stringify({ version: 1, messages: rows })]]);
  return {
    getItem: (name: string) => map.get(name) ?? null,
    setItem: (name: string, value: string) => void map.set(name, value),
    removeItem: (name: string) => void map.delete(name),
  };
}

const row = (id: string, over: Record<string, unknown> = {}) => ({
  id,
  text: `text ${id}`,
  ownerId: "owner-1",
  epoch: "1",
  phase: "queued",
  requestId: null,
  ...over,
});

function recorder(answer: (requestId: string) => SendQueueReply = () => ok) {
  const sent: { id: string; unconfirmed: boolean | undefined; conversation: unknown }[] = [];
  const call: SendQueueCall = async (at, params, requestId) => {
    if (params.action === "enqueue") {
      sent.push({ id: requestId, unconfirmed: params.unconfirmed, conversation: at.providerSessionId });
    }
    return answer(requestId);
  };
  return { sent, call };
}

describe("migrateLegacyFollowUpQueue", () => {
  it("moves rows once, in order, under their request ids", async () => {
    const storage = legacy([row("a", { requestId: "req-a", phase: "delivering" }), row("b")]);
    const { sent, call } = recorder();

    await migrateLegacyFollowUpQueue(target, call, storage);
    await migrateLegacyFollowUpQueue(target, call, storage);

    expect(sent).toEqual([
      { id: "req-a", unconfirmed: true, conversation: "conv-1" },
      { id: "b", unconfirmed: false, conversation: "conv-1" },
    ]);
    expect(storage.getItem(key)).toBeNull();
  });

  it("sends a row whose answer was lost again only as unconfirmed", async () => {
    const storage = legacy([row("a"), row("b")]);
    const first = recorder((id) => (id === "a" ? { ok: false, code: "OPERATION_OUTCOME_UNKNOWN", message: "lost" } : ok));
    expect(await migrateLegacyFollowUpQueue(target, first.call, storage)).toBe("lost");

    const second = recorder();
    await migrateLegacyFollowUpQueue(target, second.call, storage);
    expect(second.sent).toEqual([{ id: "a", unconfirmed: true, conversation: "conv-1" }]);
    expect(storage.getItem(key)).toBeNull();
  });

  it("marks a row before asking the host, so a crash mid-request cannot send it twice", async () => {
    const storage = legacy([row("a")]);
    const marked: unknown[] = [];
    await migrateLegacyFollowUpQueue(target, async () => {
      marked.push(JSON.parse(storage.getItem(key)!).messages[0].phase);
      return ok;
    }, storage);
    expect(marked).toEqual(["unknown"]);
  });

  it("keeps a refused row without blocking the rows behind it", async () => {
    const storage = legacy([row("a"), row("b")]);
    const { sent, call } = recorder((id) => (id === "a" ? { ok: false, code: "NOT_FOUND", message: "gone" } : ok));
    expect(await migrateLegacyFollowUpQueue(target, call, storage)).toBe("gone");
    expect(sent.map((item) => item.id)).toEqual(["a", "b"]);
    expect(JSON.parse(storage.getItem(key)!).messages).toEqual([row("a")]);
  });

  it("moves a row a pane without an agent refuses as one the person has to send", async () => {
    const storage = legacy([row("a")]);
    const answers: SendQueueReply[] = [{ ok: false, code: "UNSUPPORTED", message: "plain shell" }, ok];
    const { sent, call } = recorder(() => answers.shift()!);
    expect(await migrateLegacyFollowUpQueue(target, call, storage)).toBe("plain shell");
    expect(sent.map((item) => item.unconfirmed)).toEqual([false, true]);
    expect(storage.getItem(key)).toBeNull();
  });

  it("does not let an unconfirmed or foreign row send by itself", async () => {
    const storage = legacy([row("a", { phase: "unknown" }), row("b", { ownerId: "someone-else" }), row("c", { epoch: "0" })]);
    const { sent, call } = recorder();
    await migrateLegacyFollowUpQueue(target, call, storage);
    expect(sent.map((item) => item.unconfirmed)).toEqual([true, true, true]);
  });
});
