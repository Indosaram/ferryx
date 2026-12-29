// The phone's own record of the role panes it hid, and the supervisor's session while it has no pane.
import { act, renderHook } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";

import type { SupervisorSession } from "../lib/supervisorChatTypes";
import { REMOTE_ROLE_PANES_HIDDEN_STORAGE_KEY } from "../lib/storageKeys";
import { phoneRolePaneKey, readStoppedSupervisor, stoppedSupervisor, usePhoneHiddenRolePanes } from "./phoneRolePanes";

function own(state: SupervisorSession["state"], lastError: string | null = null, session = "default"): SupervisorSession {
  const choice = { agent: "claude", model: null, effort: null };
  return {
    session, kind: "owner", address: null, title: "Supervisor", current: choice, wanted: choice,
    state, lastError, activity: null, waitingOnOwner: false, terminalSession: null,
  };
}

beforeEach(() => window.localStorage.clear());

describe("phoneRolePaneKey", () => {
  it("keeps the same pane on two computers apart", () => {
    expect(phoneRolePaneKey("a", { role: "supervisor" })).not.toBe(phoneRolePaneKey("b", { role: "supervisor" }));
    expect(phoneRolePaneKey("a", { role: "worker", name: "x" })).not.toBe(phoneRolePaneKey("a", { role: "worker", name: "y" }));
  });
});

describe("usePhoneHiddenRolePanes", () => {
  it("hides and shows a pane, and the choice outlives a reload", () => {
    const key = phoneRolePaneKey("hub", { role: "channel", name: "slack:#ops" });
    const first = renderHook(() => usePhoneHiddenRolePanes());
    act(() => first.result.current.hide(key));
    expect(first.result.current.hidden.has(key)).toBe(true);
    expect(JSON.parse(window.localStorage.getItem(REMOTE_ROLE_PANES_HIDDEN_STORAGE_KEY)!)).toEqual([key]);
    first.unmount();

    const again = renderHook(() => usePhoneHiddenRolePanes());
    expect(again.result.current.hidden.has(key)).toBe(true);
    act(() => again.result.current.show(key));
    expect(again.result.current.hidden.size).toBe(0);
  });
});

describe("stoppedSupervisor", () => {
  it("is nothing while the supervisor's own session runs", () => {
    expect(stoppedSupervisor([own("live")])).toBeNull();
    expect(stoppedSupervisor([own("stopped", null, "slack:#ops")])).toBeNull();
  });

  it("gives why it is not running: stopped by the owner, or failing with its error", () => {
    expect(stoppedSupervisor([own("stopped")])?.reason).toBeTruthy();
    expect(stoppedSupervisor([own("failing", "claude exited 1")])?.reason).toContain("claude exited 1");
  });

  it("words it in the app's language and keeps the full error and the next try", () => {
    expect(stoppedSupervisor([own("stopped")], "ko")?.reason).toBe("중지됨");
    const failing = stoppedSupervisor([{ ...own("failing", "maho exited with status 1: a long reason"), retryAt: "2026-12-29T10:00:00Z" }], "en");
    expect(failing).toMatchObject({ detail: "maho exited with status 1: a long reason", retryAt: "2026-12-29T10:00:00Z" });
    expect(stoppedSupervisor([own("stopped", "old error")], "en")).toMatchObject({ detail: null, retryAt: null });
  });
});

describe("readStoppedSupervisor", () => {
  it("asks the hosting computer's hub for its sessions, for the bot it hosts", async () => {
    const fetchLike = vi.fn(async () => ({ status: 200, body: JSON.stringify({ sessions: [own("stopped")] }) }));
    const read = await readStoppedSupervisor(fetchLike, "work bot");
    expect(read).not.toBe("unknown");
    expect(read).not.toBeNull();
    expect(fetchLike).toHaveBeenCalledExactlyOnceWith("/api/v1/supervisor/chat/pane?supervisorId=work%20bot", expect.objectContaining({
      method: "POST", body: JSON.stringify({ op: "supervisorSessions" }),
    }));
  });

  it("cannot tell from a refusal, a broken answer or no answer", async () => {
    expect(await readStoppedSupervisor(async () => ({ status: 503, body: "" }), null)).toBe("unknown");
    expect(await readStoppedSupervisor(async () => ({ status: 200, body: "not json" }), null)).toBe("unknown");
    expect(await readStoppedSupervisor(async () => { throw new Error("offline"); }, null)).toBe("unknown");
  });
});
