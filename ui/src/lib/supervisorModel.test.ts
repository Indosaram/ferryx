import { describe, expect, it } from "vitest";
import { leaseNotices, normalizeSnapshot, telegramNotices } from "./supervisorModel";

const lane = { key: "k", title: "T", status: "working", sessionId: "s1", cwd: "/r", goal: null, paused: false, lastActivityAt: "" };

describe("normalizeSnapshot lastReason", () => {
  it("keeps a string lastReason from the daemon", () => {
    const snapshot = normalizeSnapshot({ hub: { available: true, running: true }, lanes: [{ ...lane, lastReason: "tests failed" }] });
    expect(snapshot.lanes[0]?.lastReason).toBe("tests failed");
  });
  it("defaults a missing lastReason to null for older daemons", () => {
    const snapshot = normalizeSnapshot({ hub: { available: true, running: true }, lanes: [lane] });
    expect(snapshot.lanes[0]?.lastReason).toBeNull();
  });
});

describe("normalizeSnapshot hub.takeoverProblem", () => {
  it("warns that a holder did not continue from the last state", () => {
    const takeoverProblem = { code: "SUPERVISOR_HUB_NOT_STARTED", message: "the hub did not open" };
    const snapshot = normalizeSnapshot({ hub: { available: true, running: false, role: "holder", takeoverProblem } });
    const notices = leaseNotices(snapshot.hub, "Studio");
    expect(notices.map((notice) => notice.kind)).toEqual(["takeover-problem"]);
    expect(notices[0]?.text).toContain("the hub did not open");
  });
});

describe("normalizeSnapshot hub.jobsStopped", () => {
  it("tells once which computer keeps its jobs stopped and why", () => {
    const hub = { available: true, running: false, role: "standby", jobsStopped: "Update Ferryx on Laptop B" };
    const notices = leaseNotices(normalizeSnapshot({ hub }).hub, "Studio");
    expect(notices.map((notice) => notice.kind)).toEqual(["jobs-stopped"]);
    expect(notices[0]?.text).toContain("Studio");
    expect(notices[0]?.text).toContain("Update Ferryx on Laptop B");
  });
});

describe("normalizeSnapshot hub.telegram", () => {
  const hub = { available: true, running: true };

  it("leaves Telegram out when no token is set or the daemon is older", () => {
    for (const telegram of [undefined, null, { configured: false }, "on"]) {
      const snapshot = normalizeSnapshot({ hub: { ...hub, telegram } });
      expect("telegram" in snapshot.hub).toBe(false);
      expect(leaseNotices(snapshot.hub, "This computer")).toEqual([]);
    }
  });

  it("shows the 409 hint and the held messages", () => {
    const snapshot = normalizeSnapshot({
      hub: {
        ...hub,
        telegram: {
          configured: true,
          owner: true,
          running: true,
          polling: false,
          conflict: "another Telegram poller or a webhook holds this bot's updates: remove it with the Bot API's deleteWebhook method",
          lastError: null,
          uncertainOutbox: 2,
        },
      },
    });
    expect(snapshot.hub.telegram).toEqual({
      owner: true,
      running: true,
      polling: false,
      conflict: "another Telegram poller or a webhook holds this bot's updates: remove it with the Bot API's deleteWebhook method",
      lastError: null,
      uncertainOutbox: 2,
    });
    const notices = leaseNotices(snapshot.hub, "This computer");
    expect(notices.map((notice) => notice.kind)).toEqual(["telegram-conflict", "telegram-held"]);
    expect(notices[0]?.text).toContain("deleteWebhook");
    expect(notices[1]?.text).toBe("2 Telegram messages may not have arrived. Telegram did not confirm them, so they are held and not sent again.");
  });

  it("asks for the owner id when only the token is set", () => {
    const telegram = { configured: true, owner: false, running: false, polling: false, uncertainOutbox: "x" };
    const snapshot = normalizeSnapshot({ hub: { ...hub, telegram } });
    expect(snapshot.hub.telegram?.uncertainOutbox).toBe(0);
    expect(telegramNotices(snapshot.hub.telegram).map((notice) => notice.kind)).toEqual(["telegram-no-owner"]);
  });
});
