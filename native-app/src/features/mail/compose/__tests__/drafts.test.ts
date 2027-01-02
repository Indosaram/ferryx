import { MailError } from "../../data/errors";
import { createDraftCoordinator, DRAFT_AUTOSAVE_DEBOUNCE_MS, OFFLINE_RETRY_BASE_MS } from "../drafts";
import type { DraftTransport, IdGenerator, SendPayload } from "../ports";
import { FakeClock, flushMicrotasks } from "./testClock";

function makeIds(): IdGenerator {
  let seq = 0;
  return { nextId: (prefix) => `${prefix}-${++seq}` };
}

describe("DraftCoordinator", () => {
  it("debounces autosave, flushes editor on saveNow, and prevents double-tap sends with one clientSendId", async () => {
    const clock = new FakeClock();
    let editorHtml = "<p>Initial</p>";
    let resolveSend!: (val: unknown) => void;

    const saveDraft = jest.fn(async () => ({ draft_id: "d-1", updated_at_ms: clock.now() }));
    const sendMail = jest.fn(
      () =>
        new Promise((resolve) => {
          resolveSend = resolve;
        }),
    );

    const transport: DraftTransport = {
      saveDraft,
      deleteDraft: jest.fn(async () => ({ ok: true })),
      sendMail,
    };

    const coord = createDraftCoordinator({
      localKey: "local-1",
      accountId: "acc-1",
      clock,
      transport,
      ids: makeIds(),
      flushEditor: () => ({ html: editorHtml, text: "Initial" }),
    });

    coord.updateFields({ to: ["alice@example.com"], subject: "Hello" });
    expect(coord.getState().status).toBe("dirty");

    clock.advance(DRAFT_AUTOSAVE_DEBOUNCE_MS);
    await flushMicrotasks();
    expect(saveDraft).toHaveBeenCalledTimes(1);
    expect(coord.getState().draftId).toBe("d-1");
    expect(coord.getState().status).toBe("saved");

    editorHtml = "<p>Final body</p>";
    const s1 = coord.send();
    const s2 = coord.send(); // Double-tap must be ignored.
    expect(sendMail).toHaveBeenCalledTimes(1);
    expect(await s2).toBe(false);
    expect(sendMail).toHaveBeenCalledWith(
      expect.objectContaining({
        draftId: "d-1",
        bodyHtml: "<p>Final body</p>",
        clientSendId: "send-1",
      }),
    );

    resolveSend({ message_id: "msg-99", already_sent: false });
    expect(await s1).toBe(true);
    expect(coord.getState().status).toBe("sent");
    expect(coord.getState().sentMessageId).toBe("msg-99");
    coord.dispose();
  });

  it("coalesces offline draft saves and drains queued idempotent send on reconnect with the same clientSendId", async () => {
    const clock = new FakeClock();
    const saveDraft = jest.fn(async () => ({ draft_id: "d-2" }));
    const sendMail = jest.fn(async () => ({ message_id: "msg-2" }));
    const transport: DraftTransport = {
      saveDraft,
      deleteDraft: jest.fn(async () => ({ ok: true })),
      sendMail,
    };

    const coord = createDraftCoordinator({
      localKey: "local-2",
      accountId: "acc-1",
      initialOnline: false,
      clock,
      transport,
      ids: makeIds(),
    });

    coord.updateFields({ to: ["bob@example.com"], subject: "v1" });
    await coord.saveNow();
    coord.updateFields({ subject: "v2" });
    await coord.saveNow();

    // Only one coalesced save in queue with latest subject "v2".
    expect(coord.getState().queue.items).toHaveLength(1);
    expect(coord.getState().queue.items[0]?.payload.subject).toBe("v2");

    // Queuing a send supersedes the pending draft save and locks in clientSendId.
    await coord.send();
    expect(coord.getState().status).toBe("queued_send");
    expect(coord.getState().queue.items).toHaveLength(1);
    expect(coord.getState().queue.items[0]?.kind).toBe("sendMail");
    const lockedSendId = coord.getState().clientSendId;
    expect(lockedSendId).toBe("send-1");

    // Reconnect drains the queue.
    coord.setOnline(true);
    await flushMicrotasks();
    expect(saveDraft).not.toHaveBeenCalled();
    expect(sendMail).toHaveBeenCalledTimes(1);
    expect(sendMail).toHaveBeenCalledWith(expect.objectContaining({ clientSendId: lockedSendId }));
    expect(coord.getState().status).toBe("sent");
    expect(coord.getState().queue.items).toHaveLength(0);
    coord.dispose();
  });

  it("retries transient send failures with exponential backoff while preserving clientSendId", async () => {
    const clock = new FakeClock();
    let attempts = 0;
    const sendMail = jest.fn(async (_payload: SendPayload) => {
      attempts += 1;
      if (attempts < 3) {
        throw new MailError("MAIL_UNAVAILABLE", "Temporary outage");
      }
      return { message_id: "msg-retry-ok", already_sent: false };
    });

    const coord = createDraftCoordinator({
      localKey: "local-3",
      accountId: "acc-1",
      clock,
      transport: {
        saveDraft: jest.fn(async () => ({ draft_id: "d-3" })),
        deleteDraft: jest.fn(async () => ({ ok: true })),
        sendMail,
      },
      ids: makeIds(),
    });

    coord.updateFields({ to: ["carol@example.com"], subject: "Retry me" });
    expect(await coord.send()).toBe(false);
    expect(coord.getState().status).toBe("queued_send");
    expect(attempts).toBe(1);

    clock.advance(OFFLINE_RETRY_BASE_MS);
    await flushMicrotasks();
    expect(attempts).toBe(2);
    expect(coord.getState().status).toBe("queued_send");

    clock.advance(OFFLINE_RETRY_BASE_MS * 2);
    await flushMicrotasks();
    expect(attempts).toBe(3);
    expect(coord.getState().status).toBe("sent");
    expect(sendMail.mock.calls[0]?.[0]).toMatchObject({ clientSendId: "send-1" });
    expect(sendMail.mock.calls[1]?.[0]).toMatchObject({ clientSendId: "send-1" });
    expect(sendMail.mock.calls[2]?.[0]).toMatchObject({ clientSendId: "send-1" });
    coord.dispose();
  });

  it("ignores a late saveDraft resolution or rejection after send() locks the draft", async () => {
    const clock = new FakeClock();
    let resolveSave!: (val: unknown) => void;
    let rejectSave!: (err: unknown) => void;

    const coordResolve = createDraftCoordinator({
      localKey: "local-race-1",
      accountId: "acc-1",
      clock,
      transport: {
        saveDraft: jest.fn(
          () =>
            new Promise((resolve) => {
              resolveSave = resolve;
            }),
        ),
        deleteDraft: jest.fn(async () => ({ ok: true })),
        sendMail: jest.fn(async () => ({ message_id: "msg-race-1", already_sent: false })),
      },
      ids: makeIds(),
    });

    coordResolve.updateFields({ to: ["dave@example.com"], subject: "Race" });
    const pendingSave = coordResolve.saveNow();
    expect(coordResolve.getState().status).toBe("saving");

    expect(await coordResolve.send()).toBe(true);
    expect(coordResolve.getState().status).toBe("sent");

    resolveSave({ draft_id: "d-late", updated_at_ms: clock.now() });
    expect(await pendingSave).toBe(false);
    expect(coordResolve.getState().status).toBe("sent");
    coordResolve.dispose();

    const coordReject = createDraftCoordinator({
      localKey: "local-race-2",
      accountId: "acc-1",
      clock,
      transport: {
        saveDraft: jest.fn(
          () =>
            new Promise((_resolve, reject) => {
              rejectSave = reject;
            }),
        ),
        deleteDraft: jest.fn(async () => ({ ok: true })),
        sendMail: jest.fn(async () => ({ message_id: "msg-race-2", already_sent: false })),
      },
      ids: makeIds(),
    });

    coordReject.updateFields({ to: ["dave@example.com"], subject: "Race reject" });
    const pendingFailedSave = coordReject.saveNow();
    expect(await coordReject.send()).toBe(true);
    expect(coordReject.getState().status).toBe("sent");

    rejectSave(new MailError("MAIL_UNAVAILABLE", "Late network error"));
    expect(await pendingFailedSave).toBe(false);
    expect(coordReject.getState().status).toBe("sent");
    expect(coordReject.getState().error).toBeNull();
    coordReject.dispose();
  });

  it("rejects send when recipients are missing or invalid without calling transport", async () => {
    const clock = new FakeClock();
    const sendMail = jest.fn();
    const coord = createDraftCoordinator({
      localKey: "local-4",
      accountId: "acc-1",
      clock,
      transport: {
        saveDraft: jest.fn(async () => ({ draft_id: "d-4" })),
        deleteDraft: jest.fn(async () => ({ ok: true })),
        sendMail,
      },
      ids: makeIds(),
    });

    expect(await coord.send()).toBe(false);
    expect(coord.getState().error?.code).toBe("NO_RECIPIENTS");

    coord.updateFields({ to: ["not-valid"] });
    expect(await coord.send()).toBe(false);
    expect(coord.getState().error?.code).toBe("INVALID_RECIPIENTS");
    expect(sendMail).not.toHaveBeenCalled();
    coord.dispose();
  });
});
