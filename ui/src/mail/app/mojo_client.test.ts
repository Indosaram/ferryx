import { beforeEach, describe, expect, it, vi } from "vitest";

type Handler = (event: { payload: unknown }) => void;
const mocks = vi.hoisted(() => ({
  invoke: vi.fn(),
  listen: vi.fn(),
  openUrl: vi.fn(),
  handlers: new Map<string, Handler>(),
}));
vi.mock("@tauri-apps/api/core", () => ({ invoke: (...args: unknown[]) => mocks.invoke(...args) }));
vi.mock("@tauri-apps/api/event", () => ({ listen: (...args: unknown[]) => mocks.listen(...args) }));
vi.mock("@tauri-apps/plugin-opener", () => ({ openUrl: (...args: unknown[]) => mocks.openUrl(...args) }));

async function load() {
  vi.resetModules();
  return import("./mojo_client");
}

function fire(payload: unknown) {
  const handler = mocks.handlers.get("mail://event");
  if (!handler) throw new Error("mail://event listener not registered");
  handler({ payload });
}

beforeEach(() => {
  mocks.handlers.clear();
  mocks.invoke.mockReset().mockResolvedValue(null);
  mocks.openUrl.mockReset().mockResolvedValue(undefined);
  mocks.listen.mockReset().mockImplementation(async (name: string, handler: Handler) => {
    mocks.handlers.set(name, handler);
    return () => mocks.handlers.delete(name);
  });
});

describe("mail transport", () => {
  it("sends a UI method to the daemon with its positional arguments, BigInt as text", async () => {
    mocks.invoke.mockResolvedValueOnce([{ id: "e1" }]);
    const { handler } = await load();
    const result = await handler.listEmails("acc", "inbox", 50n, 0n);
    expect(mocks.invoke).toHaveBeenCalledWith("cmd_mail_call", { method: "ListEmails", args: ["acc", "inbox", "50", "0"] });
    expect(result).toEqual({ ok: true, resultJson: '[{"id":"e1"}]' });
  });

  it("answers values the UI parses back, including no value and a bare string", async () => {
    const { handler } = await load();
    mocks.invoke.mockResolvedValueOnce(null);
    const moved = await handler.moveEmail("e1", "spam");
    expect(JSON.parse(moved.resultJson)).toBeNull();
    mocks.invoke.mockResolvedValueOnce("compact");
    const setting = await handler.getAppSetting("mail.density");
    expect(JSON.parse(setting.resultJson)).toBe("compact");
  });

  it("answers a backend refusal as the not-ok result the UI already handles", async () => {
    mocks.invoke.mockRejectedValueOnce({ code: "MAIL_FAILED", message: "no such email" });
    const { handler } = await load();
    expect(await handler.getEmail("missing")).toEqual({
      ok: false,
      resultJson: "no such email",
      error: { code: "MAIL_FAILED", message: "no such email", details: {} },
    });
  });

  it("keeps the structured error code and details of a refusal", async () => {
    mocks.invoke.mockRejectedValueOnce({ code: "MAIL_NO_TRASH", message: "no trash", details: { account_id: "a" } });
    const { callMail } = await load();
    const result = await callMail("DeleteEmail", ["e1"]);
    expect(result.error).toEqual({ code: "MAIL_NO_TRASH", message: "no trash", details: { account_id: "a" } });
  });

  it("maps scheduler, sync and mutationFailed events to the router callbacks events.ts reads", async () => {
    const { callbackRouter } = await load();
    const scheduler: unknown[][] = [];
    const sync: unknown[][] = [];
    const mutation: unknown[][] = [];
    callbackRouter.onScheduler.addListener((...args: unknown[]) => scheduler.push(args));
    callbackRouter.onSyncEvent.addListener((...args: unknown[]) => sync.push(args));
    callbackRouter.onMutation.addListener((...args: unknown[]) => mutation.push(args));
    await vi.waitFor(() => expect(mocks.handlers.has("mail://event")).toBe(true));

    fire({ kind: "scheduler", event: "sendLaterSent", itemId: "s1", accountId: "a" });
    fire({ kind: "scheduler", event: "sendLaterFailed", itemId: "s2", accountId: "a", error: "boom" });
    fire({ kind: "scheduler", event: "snoozeTriggered", itemId: "x", emailId: "e9", accountId: "a" });
    fire({ kind: "scheduler", event: "someFutureEvent", itemId: "z" });
    fire({ kind: "sync", accountId: "a", state: "started" });
    fire({ kind: "sync", accountId: "a", state: "error", error: "net" });
    fire({ kind: "mutationFailed", accountId: "a", emailIds: ["e1"], op: "move", error: "gone" });
    fire({ kind: "somethingNew" });

    expect(scheduler.map(([account, json]) => [account, JSON.parse(json as string)])).toEqual([
      ["a", { event: "send-later-sent", data: "s1" }],
      ["a", { event: "send-later-failed", data: { id: "s2", account_id: "a", email_id: null, error: "boom" } }],
      ["a", { event: "snooze-triggered", data: ["e9"] }],
    ]);
    expect(sync.map(([name, json]) => [name, JSON.parse(json as string)])).toEqual([
      ["sync-started", { account_id: "a" }],
      ["sync-error", { account_id: "a", error: "net", error_type: "other" }],
    ]);
    expect(JSON.parse(mutation[0][1] as string)).toEqual({
      event: "mutation-failed",
      data: { account_id: "a", email_ids: ["e1"], op: "move", error: "gone" },
    });
  });

  it("maps connection, offline-queue and calendar notices to the router callbacks events.ts reads", async () => {
    const { callbackRouter } = await load();
    const status: unknown[][] = [];
    const mutation: unknown[][] = [];
    const calendar: unknown[][] = [];
    callbackRouter.onStatusChanged.addListener((...args: unknown[]) => status.push(args));
    callbackRouter.onMutation.addListener((...args: unknown[]) => mutation.push(args));
    callbackRouter.onCalendar.addListener((...args: unknown[]) => calendar.push(args));
    await vi.waitFor(() => expect(mocks.handlers.has("mail://event")).toBe(true));

    fire({ kind: "connection", accountId: "a", connected: false });
    fire({ kind: "connection", accountId: "a", connected: true });
    fire({ kind: "pendingMutations", accountId: "a", state: "queued" });
    fire({ kind: "pendingMutations", accountId: "a", state: "flushed" });
    fire({ kind: "calendarAutoDeclined", accountId: "a", count: 2 });
    fire({ kind: "rsvpReply", accountId: "a", state: "failed", eventId: "ev1", summary: "Review", error: "rejected" });
    fire({ kind: "rsvpReply", accountId: "a", state: "drained", eventId: "ev1", summary: "Review", error: null });

    expect(status).toEqual([["a", false], ["a", true]]);
    expect(mutation.map(([account, json]) => [account, JSON.parse(json as string)])).toEqual([
      ["a", { event: "mutation-queued", data: { account_id: "a" } }],
      ["a", { event: "mutations-flushed", data: { account_id: "a" } }],
    ]);
    expect(calendar.map(([account, json]) => [account, JSON.parse(json as string)])).toEqual([
      ["a", { event: "calendar-auto-declined", data: 2 }],
      ["a", { event: "calendar-rsvp-reply-failed", data: { event_id: "ev1", summary: "Review", error: "rejected" } }],
      ["a", { event: "calendar-rsvp-reply-drained", data: { event_id: "ev1", summary: "Review", error: "" } }],
    ]);
  });

  it("retries a failed mail://event subscription instead of staying unsubscribed", async () => {
    vi.useFakeTimers();
    try {
      mocks.listen.mockRejectedValueOnce(new Error("not ready"));
      const { onMailEvent } = await load();
      const seen: unknown[] = [];
      onMailEvent((event) => seen.push(event));
      await vi.advanceTimersByTimeAsync(1_100);
      expect(mocks.listen).toHaveBeenCalledTimes(2);
      fire({ kind: "accountsChanged", accountId: "a" });
      expect(seen).toHaveLength(1);
    } finally {
      vi.useRealTimers();
    }
  });

  it("re-arms the daemon forwarder while listeners exist, so events resume after a reconnect", async () => {
    vi.useFakeTimers();
    try {
      const { onMailEvent } = await load();
      const off = onMailEvent(() => undefined);
      const watches = () => mocks.invoke.mock.calls.filter(([name]) => name === "cmd_mail_watch").length;
      expect(watches()).toBe(1);
      await vi.advanceTimersByTimeAsync(15_000);
      expect(watches()).toBe(2);
      off();
      await vi.advanceTimersByTimeAsync(30_000);
      expect(watches()).toBe(2);
    } finally {
      vi.useRealTimers();
    }
  });

  it("routes backend events to the callback router listeners and stops after removal", async () => {
    const { callbackRouter } = await load();
    const arrivals: unknown[][] = [];
    const id = callbackRouter.onNewMail.addListener((...args: unknown[]) => arrivals.push(args));
    let accountsChanged = 0;
    callbackRouter.onAccountsChanged.addListener(() => accountsChanged++);
    await vi.waitFor(() => expect(mocks.handlers.has("mail://event")).toBe(true));
    expect(mocks.invoke).toHaveBeenCalledWith("cmd_mail_watch");

    fire({ kind: "newMail", accountId: "a", emailId: "e", messageId: "m", sender: "s", subject: "t", cursor: 1, epoch: 2 });
    fire({ kind: "accountsChanged", accountId: "a" });
    expect(arrivals).toEqual([["a", "e", "m"]]);
    expect(accountsChanged).toBe(1);

    callbackRouter.removeListener(id);
    fire({ kind: "newMail", accountId: "a", emailId: "e2", messageId: "m2", sender: "s", subject: "t", cursor: 2, epoch: 2 });
    expect(arrivals).toHaveLength(1);
  });

  it("opens the OAuth consent page in the system browser and returns its state", async () => {
    mocks.invoke.mockResolvedValueOnce({ state: "st", auth_url: "https://accounts.example/consent" });
    const { handler } = await load();
    const started = await handler.beginOAuth("gmail", "");
    expect(mocks.invoke).toHaveBeenCalledWith("cmd_mail_call", { method: "OAuthLoopbackSignIn", args: ["gmail", "{}"] });
    expect(mocks.openUrl).toHaveBeenCalledWith("https://accounts.example/consent");
    expect(started).toEqual({ ok: true, errorJson: "", state: "st" });
  });
});
