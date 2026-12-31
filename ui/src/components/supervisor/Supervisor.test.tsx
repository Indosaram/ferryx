import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import {
  adoptArchivedGoals,
  desktopUnifiedClient,
  setSupervisorSnapshotForTest,
  useSupervisor,
  type SupervisorSnapshot,
} from "../../lib/supervisor";
import { emptyPanelSnapshot } from "../../lib/supervisorPanel/emptySnapshot";
import { SupervisorPanelHost } from "../supervisorPanel/SupervisorPanelHost";
import { AdoptableGoalsCard } from "../supervisorPanel/LeaseStatus";

const ipc = vi.hoisted(() => ({ invoke: vi.fn() }));
vi.mock("@tauri-apps/api/core", () => ({ isTauri: () => false, invoke: ipc.invoke }));

const lane = { key: "ledger", title: "Ledger", status: "working", sessionId: "s1", cwd: "/repo/main", goal: "Get tests green", paused: false, lastActivityAt: "" };

afterEach(cleanup);
beforeEach(() => {
  ipc.invoke.mockReset();
  ipc.invoke.mockResolvedValue(undefined);
});

describe("useSupervisor", () => {
  it("settles after a snapshot instead of re-rendering itself", () => {
    let renders = 0;
    function Probe() {
      renders += 1;
      useSupervisor();
      return null;
    }
    render(<Probe />);
    act(() => {
      setSupervisorSnapshotForTest({
        hub: { available: true, running: true },
        lanes: [lane],
        watched: [],
        actions: [{ deviceId: "owner", op: "send", sessionId: "s1", requestId: "r", code: "OK", atMs: Date.now(), text: "x" }],
      });
    });
    expect(renders).toBeLessThanOrEqual(4);
  });
});

describe("desktopUnifiedClient", () => {
  it("sends envelopes and reads through the typed IPC commands and keeps refusal codes", async () => {
    ipc.invoke.mockImplementation(async (command: string) => {
      if (command === "cmd_supervisor_request") throw { code: "REVISION_CONFLICT", message: "goal g changed", details: { code: "REVISION_CONFLICT", status: 409 } };
      if (command === "cmd_supervisor_read") return { projectId: "p", messages: [], next: 0 };
      return undefined;
    });
    const envelope = { requestId: "r", goalId: "g", expectedRevision: 1, action: "pause", payload: {} };
    await expect(desktopUnifiedClient.request(envelope)).resolves.toEqual({ kind: "error", code: "REVISION_CONFLICT", message: "goal g changed", status: 409 });
    expect(ipc.invoke).toHaveBeenCalledWith("cmd_supervisor_request", { envelope });
    await expect(desktopUnifiedClient.conversation("p", 2)).resolves.toMatchObject({ kind: "ok" });
    expect(ipc.invoke).toHaveBeenCalledWith("cmd_supervisor_read", { request: { view: "conversation", projectId: "p", after: 2 } });
    await desktopUnifiedClient.memory();
    expect(ipc.invoke).toHaveBeenCalledWith("cmd_supervisor_read", { request: { view: "memory" } });
  });
});

const standbyHub = (over: Partial<SupervisorSnapshot["hub"]> = {}): SupervisorSnapshot["hub"] => ({
  available: true,
  running: false,
  role: "standby",
  holderMachineId: "studio",
  holderLabel: "Studio",
  ...over,
});

// The removed manual move, built by concatenation so a search for it finds only real code.
const MOVE_COMMAND = ["cmd", "supervisor", "move", "here"].join("_");
const MOVE_LABEL = ["Move", "supervisor", "here"].join(" ");
const MOVE_TEST_ID = ["supervisor", "move", "here"].join("-");

describe("supervisor lease IPC", () => {
  it("adopts through the typed IPC command", async () => {
    ipc.invoke.mockImplementation(async (command: string) => {
      if (command === "cmd_supervisor_adopt_archived") return { adopted: 1 };
      return undefined;
    });
    await expect(adoptArchivedGoals(["old-1"])).resolves.toEqual({ kind: "ok", value: { adopted: 1 } });
    expect(ipc.invoke).toHaveBeenCalledWith("cmd_supervisor_adopt_archived", { goalIds: ["old-1"] });
  });

  it("keeps a structured or plain refusal of the adopt command an error result, never a throw", async () => {
    ipc.invoke.mockImplementation(async (command: string) => {
      if (command === "cmd_supervisor_adopt_archived") {
        throw { code: "SUPERVISOR_GOAL_NOT_ADOPTABLE", message: "goal old-1 is already adopted", details: { status: 409 } };
      }
      return undefined;
    });
    await expect(adoptArchivedGoals(["old-1"])).resolves.toEqual({
      kind: "error", code: "SUPERVISOR_GOAL_NOT_ADOPTABLE", message: "goal old-1 is already adopted", status: 409,
    });
    // A daemon without the command yet rejects with a bare string.
    ipc.invoke.mockImplementation(async (command: string) => {
      if (command === "cmd_supervisor_adopt_archived") throw "command cmd_supervisor_adopt_archived not found";
      return undefined;
    });
    await expect(adoptArchivedGoals(["old-1"])).resolves.toEqual({
      kind: "error", code: "INTERNAL_ERROR", message: "command cmd_supervisor_adopt_archived not found", status: null,
    });
  });
});

describe("AdoptableGoalsCard", () => {
  it("shows nothing for a standby without archived goals, whatever it says about the holder", () => {
    const { container } = render(
      <AdoptableGoalsCard
        hub={standbyHub({
          holderPaired: false,
          unmappedHosts: ["host-9"],
          holderView: { reachedAtMs: null, error: { code: "HOST_UNAVAILABLE", message: "offline" } },
          promotionBlockReason: "this machine has no checkpoint; the lease records cp-9",
        })}
        here="This computer"
      />,
    );
    expect(container).toBeEmptyDOMElement();
  });

  it("lists archived goals with Adopt", async () => {
    const adoptArchived = vi.fn(async () => ({ kind: "ok" as const }));
    const hub = standbyHub({
      adoptable: [{ goalId: "old-1", title: "Fix the flaky test", supervisorId: "s-old", fromMachine: "Laptop" }],
    });
    render(<AdoptableGoalsCard hub={hub} here="This computer" adoptArchived={adoptArchived} />);
    expect(screen.getByTestId("supervisor-adoptable-goal").textContent).toContain("Adoptable from Laptop");
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Adopt Fix the flaky test" }));
    });
    expect(adoptArchived).toHaveBeenCalledWith(["old-1"]);
  });

  it("shows a refused adopt where the owner acted and re-enables Adopt", async () => {
    const adoptArchived = vi.fn(async () => ({ kind: "error" as const, message: "goal old-1 is already adopted" }));
    const hub = standbyHub({ adoptable: [{ goalId: "old-1", title: "Fix the flaky test", supervisorId: "s-old", fromMachine: "Laptop" }] });
    render(<AdoptableGoalsCard hub={hub} here="This computer" adoptArchived={adoptArchived} />);
    const adopt = screen.getByRole("button", { name: "Adopt Fix the flaky test" }) as HTMLButtonElement;
    await act(async () => {
      fireEvent.click(adopt);
    });
    expect(screen.getByTestId("supervisor-standby-error").textContent).toBe("Could not adopt the goal: goal old-1 is already adopted");
    expect(adopt.disabled).toBe(false);
  });

});

describe("SupervisorPanelHost supervisor lease", () => {
  const host = (extra: Partial<Parameters<typeof SupervisorPanelHost>[0]> = {}) =>
    render(
      <SupervisorPanelHost
        onFocusSession={vi.fn()}
        load={() => Promise.resolve(emptyPanelSnapshot())}
        subscribe={() => Promise.resolve(() => undefined)}
        loadTranscript={async (cursor) => ({ messages: [], nextCursor: cursor, hasMore: false })}
        {...extra}
      />,
    );

  it("shows only a spinner instead of the setup card on a computer without the lease", async () => {
    act(() => {
      setSupervisorSnapshotForTest({ hub: standbyHub(), lanes: [], watched: [], actions: [] });
    });
    host();
    expect(await screen.findByTestId("supervisor-reconnecting")).toBeInTheDocument();
    expect(document.body.textContent).not.toContain("Studio");
    expect(screen.queryByRole("region", { name: "Supervisor setup" })).toBeNull();
  });

  it("says nothing on the holder about hosts it cannot reach and keeps the panel", async () => {
    act(() => {
      setSupervisorSnapshotForTest({
        hub: { available: true, running: true, role: "holder", holderMachineId: "studio", holderLabel: "Studio", unreachableHosts: ["Laptop", "Desk"] },
        lanes: [lane],
        watched: [],
        actions: [],
      });
    });
    host();
    expect(await screen.findByRole("region", { name: "Supervisor setup" })).toBeTruthy();
    expect(screen.queryByTestId("supervisor-lease-notice")).toBeNull();
    expect(screen.queryByTestId("supervisor-standby")).toBeNull();
  });
});
