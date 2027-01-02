// The phone's wiring to the paired computer: the panel's session triage port, and the Fleet
// destination's resource reads and account switches.
import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import type { FleetSession, PanelSnapshot } from "../lib/supervisorPanel/contract";
import { panelSnapshotFixture } from "../lib/supervisorPanel/fixtures";
import { useSessionTriage, type SessionTriagePort } from "../lib/supervisorPanel/usePanelAttention";
import { createSupervisorFrameBus } from "./home/machineSupervisorSources";
import { PhoneFleetView } from "./home/PhoneFleetView";
import {
  ACCOUNT_TOGGLE_PATH,
  createSessionTriagePort,
  phoneAccountToggle,
  phoneFleetInvoke,
  RESOURCES_PATH,
} from "./phoneMachineTools";
import type { SupervisorFetch, SupervisorHttpResponse } from "./remoteSupervisor";

const toastMock = vi.hoisted(() => Object.assign(vi.fn(), { error: vi.fn(), info: vi.fn() }));
vi.mock("sonner", async (importOriginal) => ({ ...(await importOriginal<typeof import("sonner")>()), toast: toastMock }));

afterEach(() => {
  cleanup();
  toastMock.mockClear();
  toastMock.error.mockClear();
  toastMock.info.mockClear();
});

const NOW = new Date(2026, 11, 10, 14, 0).getTime();

function reply(status: number, body: unknown): SupervisorHttpResponse {
  return { status, body: JSON.stringify(body) };
}

async function flushMicrotasks() {
  for (let turn = 0; turn < 20; turn += 1) await Promise.resolve();
}

function TriageHarness({ port, snapshot }: { port: SessionTriagePort; snapshot: PanelSnapshot }) {
  const triage = useSessionTriage(port, snapshot.sessions);
  const shown = triage.apply(snapshot).sessions[0];
  return (
    <div>
      <span data-testid="triage-state">{`${shown.settledAtMs ?? "open"}|${shown.snoozeUntilMs ?? "awake"}`}</span>
      <button type="button" onClick={() => void triage.mark(snapshot.sessions[0], "done")}>done</button>
    </div>
  );
}

describe("phone session triage port", () => {
  const session: FleetSession = { ...panelSnapshotFixture.sessions[0], sessionRef: "mac:one", title: "One", episodeId: "ep-1", triageRevision: 1 };
  const snapshot: PanelSnapshot = { ...panelSnapshotFixture, sessions: [session] };

  it("posts the mark to the pinned host's team route and rolls it back on that host's mutation.failed", async () => {
    const bus = createSupervisorFrameBus();
    const calls: Array<{ path: string; method?: string; body: Record<string, unknown> }> = [];
    const fetchLike = vi.fn<SupervisorFetch>(async (path, init) => {
      calls.push({ path, method: init?.method, body: JSON.parse(init?.body ?? "{}") });
      return reply(200, { session: { sessionId: "one", triage: { episode: "ep-1", triageRevision: 2 } } });
    });
    const port = { ...createSessionTriagePort("mach-1", () => fetchLike, bus), now: () => new Date(NOW) };
    render(<TriageHarness port={port} snapshot={snapshot} />);

    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "done" }));
      await flushMicrotasks();
    });
    expect(calls).toHaveLength(1);
    expect(calls[0]).toMatchObject({ path: "/api/v1/agent-control/team/triage", method: "POST", body: { sessionId: "one", state: "done" } });
    expect(screen.getByTestId("triage-state")).toHaveTextContent(`${NOW}|awake`);

    // A frame from another machine is not this panel's.
    act(() => bus.emit("mach-2", { type: "mutation.failed", requestId: calls[0].body.requestId, kind: "triage", code: "SESSION_EXITED", message: "gone" }));
    expect(screen.getByTestId("triage-state")).toHaveTextContent(`${NOW}|awake`);

    act(() => bus.emit("mach-1", { type: "mutation.failed", requestId: calls[0].body.requestId, kind: "triage", code: "SESSION_EXITED", message: "gone" }));
    expect(screen.getByTestId("triage-state")).toHaveTextContent("open|awake");
    expect(toastMock.error).toHaveBeenCalledTimes(1);
  });

  it("refuses with UNAVAILABLE and keeps the row when the host has no fetch", async () => {
    const port = { ...createSessionTriagePort("mach-1", () => null, createSupervisorFrameBus()), now: () => new Date(NOW) };
    render(<TriageHarness port={port} snapshot={snapshot} />);
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "done" }));
      await flushMicrotasks();
    });
    expect(screen.getByTestId("triage-state")).toHaveTextContent("open|awake");
    expect(toastMock.error).toHaveBeenCalledWith(
      "The session triage did not go through. Something went wrong. Try again.",
      { action: { label: "Copy details", onClick: expect.any(Function) } },
    );
  });
});

describe("phone fleet", () => {
  it("reads each machine's resources over its own fetch and wraps them as the paired envelope", async () => {
    const fetchLike = vi.fn<SupervisorFetch>(async () => reply(200, { sampledAtMs: 1 }));
    const call = phoneFleetInvoke((machineId) => (machineId === "mach-1" ? fetchLike : null));
    await expect(call("paired_host_operation", { request: { hostId: "mach-1", operation: { kind: "resources" } } })).resolves.toEqual({
      hostId: "mach-1",
      result: { kind: "resources", data: { sampledAtMs: 1 } },
    });
    expect(fetchLike).toHaveBeenCalledWith(RESOURCES_PATH);
    await expect(call("paired_host_operation", { request: { hostId: "mach-2" } })).rejects.toMatchObject({ code: "UNREACHABLE" });
  });

  it("shows a machine without the resources route as needing an update, never idle", async () => {
    const call = phoneFleetInvoke(() => async () => reply(404, { code: "NOT_FOUND" }));
    render(<PhoneFleetView hosts={[{ hostId: "mach-1", name: "Studio", displayName: "Studio" }]} call={call} />);
    await waitFor(() => expect(screen.getByTestId("phone-fleet-host")).toHaveAttribute("data-host-state", "update-required"));
  });

  it("switches an account on one machine and keeps the machine's refusal code", async () => {
    const fetchLike = vi.fn<SupervisorFetch>(async () => reply(200, {}));
    await phoneAccountToggle(() => fetchLike)("mach-1", "codex", "work", false);
    expect(fetchLike).toHaveBeenCalledWith(ACCOUNT_TOGGLE_PATH, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ accountId: "work", enabled: false }),
    });
    const refused = phoneAccountToggle(() => async () => reply(403, { error: { code: "MACHINE_ACCESS_REQUIRED" } }));
    await expect(refused("mach-1", "codex", "work", true)).rejects.toMatchObject({ code: "MACHINE_ACCESS_REQUIRED" });
  });
});
