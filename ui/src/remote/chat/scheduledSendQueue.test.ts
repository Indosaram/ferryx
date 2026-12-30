import { renderHook, waitFor } from "@testing-library/react";
import { describe, expect, it } from "vitest";
import { referenceDraftKey, type ReferenceTargetRef } from "./referenceTypes";
import {
  LEGACY_FOLLOW_UP_STORAGE_PREFIX,
  migrateLegacyFollowUpQueue,
  legacyFollowUpTargets,
  pendingEnqueue,
  queuedNothing,
  useSendQueue,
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

  // The host answers a repeat of a request id with what it holds, so a lost answer is asked for
  // again as it was: the row is not stranded as one the person has to send.
  for (const code of ["OPERATION_OUTCOME_UNKNOWN", "INVENTORY_INCOMPLETE", "TIMEOUT"]) {
    it(`asks again for a row whose answer was ${code}, under its own id and as it was`, async () => {
      const storage = legacy([row("a"), row("b")]);
      const first = recorder((id) => (id === "a" ? { ok: false, code, message: "lost" } : ok));
      expect(await migrateLegacyFollowUpQueue(target, first.call, storage)).toBe("lost");
      expect(JSON.parse(storage.getItem(key)!).messages).toEqual([row("a")]);

      const second = recorder();
      await migrateLegacyFollowUpQueue(target, second.call, storage);
      expect(second.sent).toEqual([{ id: "a", unconfirmed: false, conversation: "conv-1" }]);
      expect(storage.getItem(key)).toBeNull();
    });
  }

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

describe("pendingEnqueue", () => {
  it("keeps each unconfirmed message's id, whatever else is queued meanwhile", () => {
    const pending = new Map<string, string>();
    const first = pendingEnqueue(pending, "pane", "one");
    const second = pendingEnqueue(pending, "pane", "two");
    expect(second.id).not.toBe(first.id);
    // Queuing the first again before the host confirmed it reuses its id.
    expect(pendingEnqueue(pending, "pane", "one").id).toBe(first.id);
    expect(pendingEnqueue(pending, "other pane", "one").id).not.toBe(first.id);
    first.settle();
    expect(pendingEnqueue(pending, "pane", "one").id).not.toBe(first.id);
    expect(pendingEnqueue(pending, "pane", "two").id).toBe(second.id);
  });
});

describe("legacyFollowUpTargets", () => {
  it("finds every stored pane of the host, shown or not, as a target of the connected daemon", () => {
    const names = [
      `${LEGACY_FOLLOW_UP_STORAGE_PREFIX}local|sess-1`,
      `${LEGACY_FOLLOW_UP_STORAGE_PREFIX}local|sess-hidden`,
      `${LEGACY_FOLLOW_UP_STORAGE_PREFIX}other|sess-2`,
      "ferryx.unrelated",
    ];
    const storage = { length: names.length, key: (index: number) => names[index] ?? null };
    const host = { hostId: "local", ownerId: "owner-2", epoch: "7" };
    expect(legacyFollowUpTargets(host, storage).map((at) => at.target)).toEqual([
      { ...host, backendSessionId: "sess-1" },
      { ...host, backendSessionId: "sess-hidden" },
    ]);
  });
});

describe("queuedNothing", () => {
  it("is true only for a refusal that proves nothing was queued", () => {
    expect(queuedNothing({ ok: false, code: "UNSUPPORTED", message: "no queue" })).toBe(true);
    // A launch prompt whose outcome is unknown is not put back, so it is not sent twice.
    expect(queuedNothing({ ok: false, code: "OPERATION_OUTCOME_UNKNOWN", message: "lost" })).toBe(false);
    expect(queuedNothing({ ok: false, code: "TIMEOUT", message: "slow" })).toBe(false);
    expect(queuedNothing({ ok: true, data: { rows: [] } })).toBe(false);
  });
});

describe("useSendQueue", () => {
  it("shows no row of the previous host after the pane's host changes", async () => {
    const other: ReferenceTargetRef = {
      target: { hostId: "paired-2", ownerId: "owner-2", epoch: "7", backendSessionId: "sess-1" },
      providerSessionId: "conv-1",
    };
    const listed = { id: "r-1", text: "held", state: "unknown", createdAtMs: 1 };
    // The first host answers with its row; the new host (an older build, say) never answers.
    const call: SendQueueCall = (at) =>
      at.target.hostId === "local" ? Promise.resolve({ ok: true, data: { rows: [listed] } }) : new Promise(() => {});
    const { result, rerender } = renderHook(
      ({ at }: { at: ReferenceTargetRef }) =>
        useSendQueue({ target: at, call, enabled: true, pollMs: 0, onMigrationRefused: () => {} }),
      { initialProps: { at: target } },
    );
    await waitFor(() => expect(result.current.rows.map((shown) => shown.id)).toEqual(["r-1"]));
    rerender({ at: other });
    expect(result.current.rows).toEqual([]);
  });
});
