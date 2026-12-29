import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import { StopSupervisorDialog } from "../components/StopSupervisorDialog";
import { confirmStopSupervisor, phoneSupervisorSession, STOP_SUPERVISOR_CONFIRM } from "./supervisorSession";

afterEach(cleanup);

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

describe("the stop question in the app's own dialog (D-04)", () => {
  it("asks in the app's dialog, never the browser's, and stops only on its stop button", async () => {
    const browserConfirm = vi.spyOn(window, "confirm");
    render(<StopSupervisorDialog language="en" />);
    let answer!: Promise<boolean>;
    act(() => {
      answer = confirmStopSupervisor(undefined, "en");
    });
    expect(screen.getByRole("dialog", { name: "Stop supervisor" }).textContent).toContain(STOP_SUPERVISOR_CONFIRM.en);
    // The question opens on Cancel, never on the destructive button.
    expect(document.activeElement).toBe(screen.getByRole("button", { name: "Cancel" }));
    fireEvent.click(screen.getByRole("button", { name: "Stop supervisor" }));
    await expect(answer).resolves.toBe(true);
    expect(screen.queryByRole("dialog")).toBeNull();
    expect(browserConfirm).not.toHaveBeenCalled();
  });

  it("stops nothing on cancel or Escape", async () => {
    render(<StopSupervisorDialog language="ko" />);
    let first!: Promise<boolean>;
    act(() => {
      first = confirmStopSupervisor(undefined, "ko");
    });
    fireEvent.click(screen.getByRole("button", { name: "취소" }));
    await expect(first).resolves.toBe(false);
    let second!: Promise<boolean>;
    act(() => {
      second = confirmStopSupervisor(undefined, "ko");
    });
    // A real Escape goes to the focused control, which the dialog has moved inside itself.
    const focused = document.activeElement as HTMLElement;
    expect(screen.getByRole("dialog").contains(focused)).toBe(true);
    fireEvent.keyDown(focused, { key: "Escape" });
    await expect(second).resolves.toBe(false);
  });

  it("gives focus back to the control that opened it, after Escape and after Cancel", async () => {
    render(
      <>
        <button type="button">Stop the supervisor</button>
        <StopSupervisorDialog language="en" />
      </>,
    );
    const opener = screen.getByRole("button", { name: "Stop the supervisor" });
    for (const close of ["escape", "cancel"] as const) {
      opener.focus();
      let answer!: Promise<boolean>;
      act(() => {
        answer = confirmStopSupervisor(undefined, "en");
      });
      expect(document.activeElement).toBe(screen.getByRole("button", { name: "Cancel" }));
      if (close === "escape") fireEvent.keyDown(document.activeElement as HTMLElement, { key: "Escape" });
      else fireEvent.click(screen.getByRole("button", { name: "Cancel" }));
      await expect(answer).resolves.toBe(false);
      await waitFor(() => expect(document.activeElement).toBe(opener));
    }
  });
});
