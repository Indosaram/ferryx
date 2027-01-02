import { MailError } from "../../data/errors";
import {
  createInitialEngineOfflineState,
  createOfflineQueue,
  engineOfflineReducer,
} from "../offlineQueue";
import { createFakeClock } from "./fakeClock";

describe("engineOfflineReducer", () => {
  test("tracks connection, pendingMutations, outbox, and mutationFailed events", () => {
    let state = createInitialEngineOfflineState();
    state = engineOfflineReducer(state, { kind: "connection", accountId: "acc1", connected: false });
    state = engineOfflineReducer(state, { kind: "pendingMutations", accountId: "acc1", state: "queued" });
    state = engineOfflineReducer(state, { kind: "outbox", accountId: "acc1", state: "queued", count: 2 });
    state = engineOfflineReducer(state, {
      kind: "mutationFailed",
      accountId: "acc1",
      emailIds: ["e1"],
      op: "archive",
      error: "gone",
    });

    expect(state.byAccount.acc1).toEqual({
      connected: false,
      hasPendingMutations: true,
      outboxState: "queued",
      outboxCount: 2,
      outboxError: null,
    });
    expect(state.failedMutations).toHaveLength(1);
  });
});

describe("createOfflineQueue", () => {
  test("deduplicates by idempotencyKey, flushes FIFO on reconnect, and retries with backoff", async () => {
    const clock = createFakeClock(1000);
    const executed: string[] = [];
    let failFirstOnce = true;

    const queue = createOfflineQueue<{ op: string }>({
      clock,
      initialOnline: false,
      baseDelayMs: 1000,
      maxAttempts: 3,
      execute: async (cmd) => {
        if (cmd.op === "first" && failFirstOnce) {
          failFirstOnce = false;
          throw new MailError("MAIL_UNAVAILABLE", "temporary");
        }
        executed.push(cmd.op);
      },
    });

    expect(queue.enqueue("k1", { op: "first" })).toBe(true);
    expect(queue.enqueue("k1", { op: "first" })).toBe(false);
    expect(queue.enqueue("k2", { op: "second" })).toBe(true);
    expect(queue.getState().pending).toHaveLength(2);

    queue.setOnline(true);
    await Promise.resolve();
    await Promise.resolve();

    // First attempt failed -> scheduled with 1000ms backoff.
    expect(executed).toEqual([]);
    expect(queue.getState().pending[0]?.attempts).toBe(1);

    clock.advanceBy(1000);
    await Promise.resolve();
    await Promise.resolve();
    await Promise.resolve();

    expect(executed).toEqual(["first", "second"]);
    expect(queue.getState().pending).toHaveLength(0);
    queue.dispose();
  });

  test("moves permanent auth errors directly to failed without retrying", async () => {
    const clock = createFakeClock(1000);
    let attempts = 0;

    const queue = createOfflineQueue<{ op: string }>({
      clock,
      initialOnline: true,
      execute: async () => {
        attempts += 1;
        throw new MailError("MAIL_AUTH_REQUIRED", "sign in again");
      },
    });

    queue.enqueue("auth-1", { op: "archive" });
    clock.advanceBy(0);
    await Promise.resolve();
    await Promise.resolve();

    expect(attempts).toBe(1);
    expect(queue.getState().pending).toHaveLength(0);
    expect(queue.getState().failed).toHaveLength(1);
    expect(queue.getState().failed[0]?.permanent).toBe(true);
    queue.dispose();
  });
});
