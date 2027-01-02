import { beforeEach, describe, expect, it, vi } from "vitest";

const mocks = vi.hoisted(() => ({ answer: vi.fn(), converse: vi.fn(), enable: vi.fn(), start: vi.fn(), pause: vi.fn() }));

vi.mock("../tauri", async (importOriginal) => ({
  converseSupervisor: mocks.converse,
  enableAgentControlOwner: mocks.enable,
  // The real check: a refusal's code is carried only when the daemon sent a structured error.
  isStructuredIpcError: (await importOriginal<typeof import("../tauri")>()).isStructuredIpcError,
  setSupervisorPanelPaused: mocks.pause,
  startSupervisor: mocks.start,
  stopSupervisedSession: vi.fn(),
  supervisorAnswer: mocks.answer,
  undoSupervisorAction: vi.fn(),
}));

vi.mock("../supervisor", () => ({ setSupervisorLanePaused: vi.fn() }));

import { desktopPanelActions } from "./desktopActions";
import { supervisorErrorMessage } from "../ipcErrors";
import type { PanelDecisionTarget } from "./actions";

function actions() {
  return desktopPanelActions({ openSession: vi.fn(), onChanged: vi.fn() });
}

describe("desktop supervisor panel IPC", () => {
  beforeEach(() => vi.clearAllMocks());

  it("answers through the host-qualified supervisor route", async () => {
    mocks.answer.mockResolvedValue({ status: "sent" });
    const decision: PanelDecisionTarget = { sessionRef: "omarchy:s-1", promptId: "p-1", screenRevision: "r-7" };
    await expect(actions().answer(decision, 2)).resolves.toEqual({ ok: true });
    // Without a bot the daemon answers for the one it hosts.
    expect(mocks.answer).toHaveBeenCalledWith(
      {
        sessionRef: "omarchy:s-1",
        promptId: "p-1",
        screenRevision: "r-7",
        optionIndex: 2,
      },
      undefined,
    );
  });

  it("sends a typed answer with the same prompt and screen fence", async () => {
    mocks.answer.mockResolvedValue({ status: "sent" });
    const decision: PanelDecisionTarget = { sessionRef: "omarchy:s-1", promptId: "p-1", screenRevision: "r-7" };
    await expect(actions().reply!(decision, "use postgres")).resolves.toEqual({ ok: true });
    expect(mocks.answer).toHaveBeenCalledWith(
      { sessionRef: "omarchy:s-1", promptId: "p-1", screenRevision: "r-7", customText: "use postgres" },
      undefined,
    );
    await expect(actions().reply!({ ...decision, screenRevision: null }, "x")).resolves.toMatchObject({ ok: false, stale: true });
    expect(mocks.answer).toHaveBeenCalledTimes(1);
  });

  it("enables only the owner before starting the hub", async () => {
    mocks.enable.mockResolvedValue({ enabled: true, excludedDeviceIds: [], audit: [] });
    mocks.start.mockResolvedValue(true);
    await expect(actions().turnOn()).resolves.toEqual({ ok: true });
    expect(mocks.enable).toHaveBeenCalledOnce();
    expect(mocks.start).toHaveBeenCalledOnce();
    expect(mocks.enable.mock.invocationCallOrder[0]).toBeLessThan(mocks.start.mock.invocationCallOrder[0]);
  });

  it("turns a FORBIDDEN refusal into a plain sentence and starts nothing when this connection is not the owner", async () => {
    const why = "process 4242 runs inside a Ferryx pane (pane job); a pane process may not change the supervisor";
    mocks.enable.mockRejectedValue({ code: "FORBIDDEN", message: why, details: {} });
    await expect(actions().turnOn()).resolves.toEqual({
      ok: false,
      stale: false,
      message: supervisorErrorMessage({ code: "FORBIDDEN", message: why }),
      code: "FORBIDDEN",
    });
    expect(mocks.start).not.toHaveBeenCalled();
  });

  it("keeps the refusal code of a write the holder could not be reached for", async () => {
    mocks.pause.mockRejectedValue({ code: "SUPERVISOR_UNAVAILABLE", message: "the holder did not answer", details: {} });
    const result = await actions().setPaused(true);
    expect(result).toMatchObject({ ok: false, stale: false, code: "SUPERVISOR_UNAVAILABLE" });
  });

  it("says what a holder refusal forwarded to a standby means by its code, not the generic phrase", async () => {
    const generic = "The paired host could not complete the request.";
    mocks.pause.mockRejectedValue({ code: "SUPERVISOR_PROJECT_UNKNOWN", message: generic, details: { status: 409 } });
    await expect(actions().setPaused(true)).resolves.toEqual({
      ok: false,
      stale: false,
      message: supervisorErrorMessage({ code: "SUPERVISOR_PROJECT_UNKNOWN", message: generic }),
      code: "SUPERVISOR_PROJECT_UNKNOWN",
    });
    mocks.pause.mockRejectedValue({ code: "INVALID_STATE", message: generic, details: { status: 409 } });
    const invalid = await actions().setPaused(true);
    expect(invalid).toMatchObject({ ok: false, code: "INVALID_STATE" });
    expect(invalid.ok ? "" : invalid.message).not.toBe(generic);
  });

  // sps b-m2: the holder kept the message and only the reply waits across an update ran out. On
  // 44433dd01 the panel showed the backend's "ask again with the same requestId" as a failure,
  // and sending again made a new request id: a second turn.
  it("reports a message the holder kept as sent when its reply waits ran out", async () => {
    mocks.converse.mockRejectedValue({
      code: "SUPERVISOR_REPLY_HANDED_OVER",
      message: "the reply wait ended; ask again with the same requestId",
      details: {},
    });
    await expect(actions().converse("still there?", [])).resolves.toEqual({ ok: true });
    mocks.converse.mockRejectedValue({ code: "MHC_NOT_RUNNING", message: "raw", details: {} });
    await expect(actions().converse("still there?", [])).resolves.toMatchObject({ ok: false, code: "MHC_NOT_RUNNING" });
  });
});
