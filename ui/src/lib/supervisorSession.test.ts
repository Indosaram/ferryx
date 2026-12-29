import { describe, expect, it, vi } from "vitest";

import { confirmStopSupervisor, phoneSupervisorSession, STOP_SUPERVISOR_CONFIRM } from "./supervisorSession";

describe("phoneSupervisorSession", () => {
  it("posts the owner's stop to the hosting computer's bot", async () => {
    const fetchLike = vi.fn(async () => ({ status: 200, body: "{}" }));
    await expect(phoneSupervisorSession(fetchLike as never, "bot/1", "stop")).resolves.toEqual({ ok: true });
    expect(fetchLike).toHaveBeenCalledExactlyOnceWith("/api/v1/supervisor/bots/bot%2F1/stop-session", { method: "POST" });
  });

  it("reports a refusal with the hub's code", async () => {
    const fetchLike = vi.fn(async () => ({ status: 409, body: JSON.stringify({ error: { code: "SUPERVISOR_UNAVAILABLE", message: "Not running" } }) }));
    const outcome = await phoneSupervisorSession(fetchLike as never, "b", "start");
    expect(outcome.ok).toBe(false);
    if (!outcome.ok) expect(outcome.error.code).toBe("SUPERVISOR_UNAVAILABLE");
  });

  it("says the outcome is unknown when the computer does not answer", async () => {
    const fetchLike = vi.fn(async () => { throw new Error("gone"); });
    const outcome = await phoneSupervisorSession(fetchLike as never, "b", "stop");
    expect(outcome).toMatchObject({ ok: false, error: { code: "OPERATION_OUTCOME_UNKNOWN" } });
  });
});

describe("confirmStopSupervisor", () => {
  it("asks once and stops nothing when the owner declines", async () => {
    const ask = vi.fn(async () => false);
    await expect(confirmStopSupervisor(ask, "en")).resolves.toBe(false);
    expect(ask).toHaveBeenCalledExactlyOnceWith(STOP_SUPERVISOR_CONFIRM.en);
  });

  it("asks in the app's language", async () => {
    const ask = vi.fn(async () => true);
    await expect(confirmStopSupervisor(ask, "ko")).resolves.toBe(true);
    expect(ask).toHaveBeenCalledExactlyOnceWith(STOP_SUPERVISOR_CONFIRM.ko);
  });
});
