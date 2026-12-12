import { afterEach, describe, expect, it, vi } from "vitest";
import { queueUndoableSend, undoQueuedSend, undoSendRequest, type UndoSendApi } from "../undo_send";
import { deleteOrConfirmPermanent, discardDraft, type DeleteFlowApi } from "../delete_flow";
import { MailCallError, isMailAuthError, isMailNoTrash, mailErrorInfo } from "../mail_errors";
import { createArrivalBatcher } from "../hooks/arrivalBatcher";
import { applyUnreadDeltas, unreadDeltas } from "../hooks/useMailClient";
import { parseAgentSendDelay } from "../../settings/mail_agent_send_delay";
import type { AccountFolders, ComposeEmailRequest } from "../types";

const request: ComposeEmailRequest = { account_id: "a", to: ["x@example.com"], subject: "Hi", body_text: "b" };

function undoApi(cancelAnswer: unknown): UndoSendApi & { scheduleSend: ReturnType<typeof vi.fn> } {
  return {
    scheduleSend: vi.fn(async () => ({ id: "row-1" }) as never),
    cancelScheduledSend: vi.fn(async () => cancelAnswer),
    listScheduledSends: vi.fn(async () => []),
  };
}

describe("undo send through the backend scheduler (F2, C5)", () => {
  it("schedules the send at now + delay and answers the row id", async () => {
    const api = undoApi({});
    expect(await queueUndoableSend(api, request, 10, Date.UTC(2026, 0, 1))).toBe("row-1");
    expect(api.scheduleSend).toHaveBeenCalledWith({ ...request, scheduled_at: "2026-01-01T00:00:10.000Z" });
    expect(undoSendRequest(request, 0, 0).scheduled_at).toBe("1970-01-01T00:00:01.000Z");
  });

  it("reports too late when the backend says the row is already being sent", async () => {
    expect(await undoQueuedSend(undoApi({ changed: false, cancelled: false, status: "sending" }), "row-1")).toBe("tooLate");
    expect(await undoQueuedSend(undoApi({ changed: true, cancelled: true, status: "cancelled" }), "row-1")).toBe("cancelled");
  });
});

describe("delete without a Trash folder (B10)", () => {
  const noTrash = new MailCallError({ code: "MAIL_NO_TRASH", message: "no trash", details: {} });
  function deleteApi(): DeleteFlowApi & Record<string, ReturnType<typeof vi.fn>> {
    return {
      deleteEmail: vi.fn(async () => Promise.reject(noTrash)),
      batchDelete: vi.fn(async () => Promise.reject(noTrash)),
      permanentDeleteEmail: vi.fn(async () => undefined),
      batchPermanentDelete: vi.fn(async () => undefined),
    };
  }

  it("deletes permanently only after the user confirms", async () => {
    const api = deleteApi();
    expect(await deleteOrConfirmPermanent(api, ["e1"], async () => true)).toBe("deletedPermanently");
    expect(api.permanentDeleteEmail).toHaveBeenCalledWith("e1");
    expect(await deleteOrConfirmPermanent(api, ["e1", "e2"], async () => true)).toBe("deletedPermanently");
    expect(api.batchPermanentDelete).toHaveBeenCalledWith(["e1", "e2"]);
  });

  it("keeps the mail and rethrows the refusal when the user declines", async () => {
    const api = deleteApi();
    await expect(deleteOrConfirmPermanent(api, ["e1"], async () => false)).rejects.toBe(noTrash);
    expect(api.permanentDeleteEmail).not.toHaveBeenCalled();
  });

  it("expunges a sent or discarded draft without asking, and only on MAIL_NO_TRASH", async () => {
    const api = deleteApi();
    await discardDraft(api, "d1");
    expect(api.permanentDeleteEmail).toHaveBeenCalledWith("d1");

    const trashed = { ...deleteApi(), deleteEmail: vi.fn(async () => undefined) };
    await discardDraft(trashed, "d2");
    expect(trashed.permanentDeleteEmail).not.toHaveBeenCalled();

    const offline = new MailCallError({ code: "MAIL_FAILED", message: "offline", details: {} });
    const failing = { ...deleteApi(), deleteEmail: vi.fn(async () => Promise.reject(offline)) };
    await expect(discardDraft(failing, "d3")).rejects.toBe(offline);
    expect(failing.permanentDeleteEmail).not.toHaveBeenCalled();
  });
});

describe("structured mail errors (F11)", () => {
  it("branches on code, never on message text", () => {
    expect(isMailNoTrash({ code: "MAIL_NO_TRASH", message: "x" })).toBe(true);
    expect(isMailAuthError(new Error("Auth error: AUTHENTICATIONFAILED"))).toBe(false);
    expect(isMailAuthError(new MailCallError({ code: "MAIL_FAILED", message: "", details: { kind: "auth" } }))).toBe(true);
    expect(mailErrorInfo("plain").code).toBe("UNKNOWN");
  });
});

describe("new-mail batching (F8)", () => {
  afterEach(() => vi.useRealTimers());

  it("handles a burst of arrivals as one batch", async () => {
    vi.useFakeTimers();
    const flush = vi.fn();
    const batcher = createArrivalBatcher(flush, 100);
    const done = Promise.all([batcher.add("a", ["<1>"]), batcher.add("a", ["<2>"]), batcher.add("b", [])]);
    await vi.advanceTimersByTimeAsync(150);
    await done;
    expect(flush).toHaveBeenCalledTimes(1);
    const batch = flush.mock.calls[0][0];
    expect(batch.byAccount.get("a")).toEqual(["<1>", "<2>"]);
    expect(batch.hasUnmatchable).toBe(true);
  });
});

describe("unread count follows local read changes (F7)", () => {
  it("moves the folder count by the emails whose state actually changes", () => {
    const emails = [
      { id: "1", folder_id: "inbox", is_read: false },
      { id: "2", folder_id: "inbox", is_read: true },
    ];
    const deltas = unreadDeltas(emails, ["1", "2"], true);
    expect([...deltas]).toEqual([["inbox", -1]]);
    const folders = [{ account: { id: "a" }, folders: [{ id: "inbox", unread_count: 3 }] }] as unknown as AccountFolders[];
    expect(applyUnreadDeltas(folders, deltas)[0].folders[0].unread_count).toBe(2);
  });
});

describe("agent send delay setting (A2)", () => {
  it("accepts only the backend's allowed delays and defaults to 30 s", () => {
    expect(parseAgentSendDelay("60")).toBe(60);
    expect(parseAgentSendDelay("0")).toBe(30);
    expect(parseAgentSendDelay(null)).toBe(30);
  });
});
