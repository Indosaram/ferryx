import { act, cleanup, fireEvent, render, screen, within } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const { invoke } = vi.hoisted(() => ({ invoke: vi.fn() }));
vi.mock("@tauri-apps/api/core", () => ({ invoke, isTauri: () => true }));

import type { SshHost } from "../../../lib/sshHosts";
import type { TunnelListResponse, TunnelView } from "../../../lib/sshTunnels";
import { SshTunnelsPanel } from "./SshTunnelsPanel";
import { TUNNEL_STALE_AFTER_MS, TUNNEL_FAILURE_PIECE_TOKENS, missingFailureReasonCodes } from "./tunnelPresentation";

const hosts: SshHost[] = [
  { id: "h1", label: "Prod box", hostname: "prod.example.net", source: "manual", authMethod: "agent" },
];

function view(overrides: Partial<TunnelView> = {}): TunnelView {
  return {
    specId: "spec-1",
    runtimeId: "rt-1",
    label: "database",
    hostId: "h1",
    localPort: 5432,
    remoteHost: "127.0.0.1",
    remotePort: 5432,
    state: "listening",
    since: 1_700_000_000_000,
    attempt: 0,
    failure: null,
    failurePiece: null,
    ...overrides,
  };
}

function list(views: TunnelView[], options: { saved?: string[] } = {}): TunnelListResponse {
  const specs = (options.saved ?? []).map((id) => ({
    id, label: "database", localPort: 5432, remoteHost: "127.0.0.1", remotePort: 5432, enabled: true,
  }));
  return {
    views,
    definitions: [{ hostId: "h1", specs }],
    hostRevisions: [{ hostId: "h1", revision: 7 }],
    definitionsRevision: 3,
    storeStatus: { kind: "ok", path: "/tmp/tunnels.json", invalidHosts: [], quarantinedPath: null },
  };
}

type ListAnswer = TunnelListResponse | (() => Promise<TunnelListResponse>);

/** Only `list` is scripted; every other command resolves so a mutation can complete. */
function answerList(responses: ListAnswer[]) {
  let index = 0;
  invoke.mockImplementation(async (command: string) => {
    if (command !== "cmd_ssh_tunnel_list") return { view: null, acceptedRevision: 0, stopped: true };
    const next = responses[Math.min(index, responses.length - 1)];
    index += 1;
    return typeof next === "function" ? next() : next;
  });
}

function listCalls(): number {
  return invoke.mock.calls.filter(([command]) => command === "cmd_ssh_tunnel_list").length;
}

function startPayloads(): Array<Record<string, unknown>> {
  return invoke.mock.calls
    .filter(([command]) => command === "cmd_ssh_tunnel_start")
    .map(([, args]) => args as Record<string, unknown>);
}

/** The badge's machine value, read from inside its row. */
function stateOf(row: HTMLElement): string | null {
  return within(row).getByTestId("tunnel-state").getAttribute("data-state");
}

/**
 * Drains the settled promise chain of one mutation (start, then the re-read it triggers).
 *
 * The panel polls on a wall-clock interval, so a test must never depend on wall-clock time to
 * see a mutation land: every step of the chain is a microtask, and awaiting them explicitly
 * keeps the assertions independent of how long the machine takes.
 */
async function settle() {
  for (let turn = 0; turn < 20; turn += 1) {
    await Promise.resolve();
  }
}

beforeEach(() => {
  invoke.mockReset();
});

afterEach(() => {
  cleanup();
  vi.useRealTimers();
});

describe("SshTunnelsPanel gate", () => {
  it("renders nothing and invokes nothing without the sshTunnelV1 capability", async () => {
    answerList([list([view()])]);
    await act(async () => { render(<SshTunnelsPanel hosts={hosts} capabilities={["someOtherV1"]} />); });

    expect(screen.queryByTestId("ssh-tunnels-panel")).toBeNull();
    expect(invoke).not.toHaveBeenCalled();
  });
});

describe("SshTunnelsPanel rendering", () => {
  it("shows a failed row's typed reason and exactly one Restore action", async () => {
    answerList([list([view({ state: "failed", failure: "host_key_rejected", attempt: 3 })], { saved: ["spec-1"] })]);
    await act(async () => { render(<SshTunnelsPanel hosts={hosts} />); });

    const reason = screen.getByTestId("tunnel-failure-reason");
    expect(reason.getAttribute("data-failure")).toBe("host_key_rejected");
    expect(reason.textContent).toContain("host key");
    expect(screen.getAllByRole("button", { name: /Restore/ })).toHaveLength(1);
  });

  it("narrows an unsupported_config failure with its closed-vocabulary piece", async () => {
    answerList([list([view({ state: "failed", failure: "unsupported_config", failurePiece: "unsupported_directive" })])]);
    await act(async () => { render(<SshTunnelsPanel hosts={hosts} />); });

    const reason = screen.getByTestId("tunnel-failure-reason");
    expect(reason.getAttribute("data-failure")).toBe("unsupported_config");
    expect(reason.textContent).toContain("unsupported directive");
    // Every token in the table is one Todo 1 minted, and every MH-4 code has copy.
    expect(TUNNEL_FAILURE_PIECE_TOKENS).toContain("identity_file_token");
    expect(missingFailureReasonCodes()).toEqual([]);
  });

  it("offers no Restore on a listening row and shows the attempt count while reconnecting", async () => {
    answerList([
      list(
        [view(), view({ specId: "spec-2", runtimeId: "rt-2", label: "cache", state: "reconnecting", attempt: 4 })],
        { saved: ["spec-1", "spec-2"] },
      ),
    ]);
    await act(async () => { render(<SshTunnelsPanel hosts={hosts} />); });

    expect(screen.getByText("cache")).toBeTruthy();
    expect(screen.queryByRole("button", { name: /Restore/ })).toBeNull();
    expect(screen.getByTestId("tunnel-attempt").textContent).toContain("4");
    const states = screen.getAllByTestId("tunnel-row").map((row) => row.getAttribute("data-state"));
    expect(states).toEqual(["listening", "reconnecting"]);
  });

  it("marks a snapshot older than the stale threshold instead of painting it listening", async () => {
    let now = 1_000;
    answerList([list([view()]), () => Promise.reject(new Error("daemon unavailable"))]);
    vi.useFakeTimers({ shouldAdvanceTime: false });
    await act(async () => { render(<SshTunnelsPanel hosts={hosts} clock={() => now} />); });

    const row = screen.getByTestId("tunnel-row");
    expect(stateOf(row)).toBe("listening");

    // The refresh at the 5 s tick fails, and the clock is past the stale threshold.
    now += TUNNEL_STALE_AFTER_MS + 1_000;
    await act(async () => { vi.advanceTimersByTime(5_000); });

    expect(stateOf(screen.getByTestId("tunnel-row"))).toBe("stale");
    expect(screen.getByTestId("ssh-tunnels-error")).toBeTruthy();
  });

  it("drops a runtime that disappears from a later response to stopped", async () => {
    answerList([list([view()])]);
    await act(async () => { render(<SshTunnelsPanel hosts={hosts} />); });
    expect(stateOf(screen.getByTestId("tunnel-row"))).toBe("listening");

    answerList([list([])]);
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Refresh SSH tunnels" }));
    });

    const row = screen.getByTestId("tunnel-row");
    expect(row.getAttribute("data-state")).toBe("stopped");
    expect(stateOf(row)).toBe("stopped");
    expect(screen.queryByRole("button", { name: /Restore/ })).toBeNull();
  });
});

describe("SshTunnelsPanel actions", () => {
  it("restores a saved tunnel with hostId, specId and the listed hostRevision", async () => {
    answerList([list([view({ state: "failed", failure: "auth_failed" })], { saved: ["spec-1"] })]);
    await act(async () => { render(<SshTunnelsPanel hosts={hosts} />); });

    await act(async () => { fireEvent.click(screen.getByRole("button", { name: /Restore/ })); });

    const [payload] = startPayloads();
    expect(payload).toEqual({ hostId: "h1", specId: "spec-1", hostRevision: 7 });
  });

  it("restores an ad-hoc tunnel by its spec, never by a specId, with the listed hostRevision", async () => {
    // A minted spec id absent from `definitions` is an ad-hoc runtime.
    answerList([list([view({ state: "failed", failure: "port_in_use", specId: "minted-1" })])]);
    await act(async () => { render(<SshTunnelsPanel hosts={hosts} />); });

    expect(screen.getByTestId("tunnel-row").getAttribute("data-saved")).toBe("false");
    await act(async () => { fireEvent.click(screen.getByRole("button", { name: /Restore/ })); });

    const [payload] = startPayloads();
    expect(payload.hostId).toBe("h1");
    expect(payload).not.toHaveProperty("specId");
    expect(payload.hostRevision).toBe(7);
    expect(payload.spec).toMatchObject({ label: "database", remoteHost: "127.0.0.1", remotePort: 5432 });
    expect((payload.spec as Record<string, unknown>).id).toBeUndefined();
  });

  it("forwards an ad-hoc port now without inventing a spec id", async () => {
    answerList([list([])]);
    await act(async () => { render(<SshTunnelsPanel hosts={hosts} />); });
    expect(screen.queryByTestId("ssh-tunnel-adhoc-form")).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "Forward a port" }));

    fireEvent.change(screen.getByLabelText("Tunnel label"), { target: { value: "grafana" } });
    fireEvent.change(screen.getByLabelText("Local port"), { target: { value: "3000" } });
    fireEvent.change(screen.getByLabelText("Remote host"), { target: { value: "10.0.0.5" } });
    fireEvent.change(screen.getByLabelText("Remote port"), { target: { value: "3000" } });
    await act(async () => { fireEvent.click(screen.getByRole("button", { name: "Forward port" })); });

    const [payload] = startPayloads();
    expect(payload).toMatchObject({ hostId: "h1", hostRevision: 7 });
    expect(payload).not.toHaveProperty("specId");
    expect(payload.spec).toMatchObject({
      label: "grafana", localPort: 3000, remoteHost: "10.0.0.5", remotePort: 3000, enabled: true,
    });
  });

  it("rejects an out-of-range local port inline and sends nothing", async () => {
    answerList([list([])]);
    await act(async () => { render(<SshTunnelsPanel hosts={hosts} />); });
    fireEvent.click(screen.getByRole("button", { name: "Forward a port" }));

    fireEvent.change(screen.getByLabelText("Remote host"), { target: { value: "10.0.0.5" } });
    fireEvent.change(screen.getByLabelText("Remote port"), { target: { value: "3000" } });
    fireEvent.change(screen.getByLabelText("Local port"), { target: { value: "99999" } });
    await act(async () => { fireEvent.click(screen.getByRole("button", { name: "Forward port" })); });

    expect(screen.getByTestId("ssh-tunnel-form-error").textContent).toContain("65535");
    // No start request reached the bridge for the invalid port.
    expect(startPayloads()).toEqual([]);
  });
});

describe("SshTunnelsPanel host selection", () => {
  const disabledHost: SshHost = {
    id: "h0",
    label: "Retired box",
    hostname: "retired.example.net",
    source: "manual",
    authMethod: "agent",
    disabled: true,
  };

  function fillForwardForm() {
    fireEvent.change(screen.getByLabelText("Remote host"), { target: { value: "10.0.0.5" } });
    fireEvent.change(screen.getByLabelText("Remote port"), { target: { value: "3000" } });
  }

  it("selects the first machine that is not disabled, never hosts[0]", async () => {
    answerList([list([])]);
    await act(async () => { render(<SshTunnelsPanel hosts={[disabledHost, ...hosts]} />); });
    fireEvent.click(screen.getByRole("button", { name: "Forward a port" }));

    // `SshHost` carries `disabled`, not `enabled`: the trigger must hold a usable machine, so
    // it is out of its placeholder state and the submission names that machine.
    expect(screen.getByLabelText("Machine")).not.toHaveAttribute("data-placeholder");

    fillForwardForm();
    await act(async () => { fireEvent.click(screen.getByRole("button", { name: "Forward port" })); });

    expect(startPayloads()[0].hostId).toBe("h1");
  });

  it("updates the selection when the inventory arrives after mount", async () => {
    answerList([list([])]);
    let rendered!: ReturnType<typeof render>;
    await act(async () => { rendered = render(<SshTunnelsPanel hosts={[]} />); });
    fireEvent.click(screen.getByRole("button", { name: "Forward a port" }));
    expect(screen.getByLabelText("Machine")).toHaveAttribute("data-placeholder");

    await act(async () => { rendered.rerender(<SshTunnelsPanel hosts={hosts} />); });
    expect(screen.getByLabelText("Machine")).not.toHaveAttribute("data-placeholder");

    fillForwardForm();
    await act(async () => { fireEvent.click(screen.getByRole("button", { name: "Forward port" })); });
    expect(startPayloads()[0].hostId).toBe("h1");
  });

  it("clears a selected machine that becomes disabled and blocks submission", async () => {
    answerList([list([])]);
    let rendered!: ReturnType<typeof render>;
    await act(async () => { rendered = render(<SshTunnelsPanel hosts={hosts} />); });
    fireEvent.click(screen.getByRole("button", { name: "Forward a port" }));

    await act(async () => {
      rendered.rerender(<SshTunnelsPanel hosts={[{ ...hosts[0], disabled: true }]} />);
    });
    fillForwardForm();
    await act(async () => { fireEvent.click(screen.getByRole("button", { name: "Forward port" })); });

    const formError = screen.getByTestId("ssh-tunnel-form-error");
    expect(formError).toHaveAttribute("data-error-kind", "no-enabled-host");
    expect(startPayloads()).toEqual([]);
  });

  it("blocks submission with validation feedback when every machine is disabled", async () => {
    answerList([list([])]);
    await act(async () => { render(<SshTunnelsPanel hosts={[{ ...hosts[0], disabled: true }]} />); });
    fireEvent.click(screen.getByRole("button", { name: "Forward a port" }));

    fillForwardForm();
    await act(async () => { fireEvent.click(screen.getByRole("button", { name: "Forward port" })); });

    expect(screen.getByTestId("ssh-tunnel-form-error")).toBeTruthy();
    expect(startPayloads()).toEqual([]);
  });
});

describe("SshTunnelsPanel stopped rows", () => {
  /** Mounts a listening ad-hoc tunnel, then refreshes once to retire it as stopped. */
  async function mountStoppedAdHoc(responses: TunnelListResponse[]) {
    answerList(responses);
    await act(async () => { render(<SshTunnelsPanel hosts={hosts} />); });
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Refresh SSH tunnels" }));
      await settle();
    });
    expect(screen.getByTestId("tunnel-row").getAttribute("data-state")).toBe("stopped");
  }

  it("starts a stopped ad-hoc tunnel and leaves exactly one running row", async () => {
    const running = view({ specId: "minted-2", runtimeId: "rt-2", label: "forward", state: "listening" });
    answerList([list([view({ specId: "minted-1", label: "forward" })]), list([]), list([running])]);
    await act(async () => { render(<SshTunnelsPanel hosts={hosts} />); });
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Refresh SSH tunnels" }));
      await settle();
    });

    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Start forward" }));
      await settle();
    });

    // The restart is an ad-hoc start by spec, and the retired row never comes back beside it:
    // the daemon minted a new spec id, so the old one could only linger as a stopped row.
    const [payload] = startPayloads();
    expect(payload).not.toHaveProperty("specId");
    expect((payload.spec as Record<string, unknown>).id).toBeUndefined();
    const rows = screen.getAllByTestId("tunnel-row");
    expect(rows).toHaveLength(1);
    expect(rows[0].getAttribute("data-state")).toBe("listening");
  });

  it("restarts a stopped ad-hoc tunnel on its explicit port", async () => {
    const adHoc = view({ specId: "minted-1", label: "forward", localPort: 8080, remotePort: 80, state: "listening" });
    answerList([list([adHoc]), list([]), list([adHoc])]);
    await act(async () => { render(<SshTunnelsPanel hosts={hosts} />); });
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Refresh SSH tunnels" }));
      await settle();
    });
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Start forward" }));
      await settle();
    });

    expect((startPayloads()[0].spec as Record<string, unknown>).localPort).toBe(8080);
  });

  it("dismisses a stopped ad-hoc row for good, across later refreshes", async () => {
    const adHoc = view({ specId: "minted-1", runtimeId: "rt-1", label: "forward" });
    // The view comes back in a later response, which is what would resurrect the retired row:
    // the daemon answers it live again, then reports it gone a second time.
    await mountStoppedAdHoc([list([adHoc]), list([]), list([adHoc]), list([])]);

    await act(async () => { fireEvent.click(screen.getByRole("button", { name: "Dismiss forward" })); });
    expect(screen.queryAllByTestId("tunnel-row")).toHaveLength(0);

    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Refresh SSH tunnels" }));
      await settle();
    });
    expect(screen.getByTestId("tunnel-row").getAttribute("data-state")).toBe("listening");

    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Refresh SSH tunnels" }));
      await settle();
    });
    // Stopping a second time must not bring the dismissed row back.
    expect(screen.queryAllByTestId("tunnel-row")).toHaveLength(0);
    expect(screen.getByTestId("ssh-tunnels-empty")).toBeTruthy();
  });

  it("offers no Dismiss on a saved definition's stopped row", async () => {
    answerList([list([view({ state: "stopped", runtimeId: null })], { saved: ["spec-1"] })]);
    await act(async () => { render(<SshTunnelsPanel hosts={hosts} />); });

    expect(screen.getByRole("button", { name: "Start database" })).toBeTruthy();
    expect(screen.queryByRole("button", { name: /Dismiss/ })).toBeNull();
  });

  it("offers no Dismiss on a stopped row the daemon reported itself", async () => {
    // A stopped ad-hoc view is in the response, not in the local history: dismissing it would
    // be a silent no-op, so the control is not offered at all.
    answerList([list([view({ specId: "minted-1", state: "stopped", runtimeId: null })])]);
    await act(async () => { render(<SshTunnelsPanel hosts={hosts} />); });

    expect(screen.getByTestId("tunnel-row").getAttribute("data-saved")).toBe("false");
    expect(screen.getByRole("button", { name: "Start database" })).toBeTruthy();
    expect(screen.queryByRole("button", { name: /Dismiss/ })).toBeNull();
  });

  it("sends one start request for a double click on Start", async () => {
    const resolvers: Array<() => void> = [];
    let listAnswer = list([view({ specId: "minted-1", runtimeId: "rt-1", label: "forward" })]);
    invoke.mockImplementation(async (command: string) => {
      if (command === "cmd_ssh_tunnel_list") return listAnswer;
      if (command === "cmd_ssh_tunnel_start") {
        await new Promise<void>((resolve) => { resolvers.push(resolve); });
        return { view: null, acceptedRevision: 0 };
      }
      return { view: null, acceptedRevision: 0, stopped: true };
    });

    await act(async () => { render(<SshTunnelsPanel hosts={hosts} />); });
    // Retire the runtime: the next read reports no views, so the row renders stopped.
    listAnswer = list([]);
    await act(async () => { fireEvent.click(screen.getByRole("button", { name: "Refresh SSH tunnels" })); });
    expect(screen.getByTestId("tunnel-row").getAttribute("data-state")).toBe("stopped");

    const start = screen.getByRole("button", { name: "Start forward" });
    await act(async () => {
      fireEvent.click(start);
      fireEvent.click(start);
    });

    expect(startPayloads()).toHaveLength(1);
    await act(async () => { for (const resolve of resolvers) resolve(); });
  });
});

describe("SshTunnelsPanel refresh contract", () => {
  it("refresh never overlaps itself, and keeps ticking after the first response lands", async () => {
    let release: (value: TunnelListResponse) => void = () => undefined;
    answerList([() => new Promise<TunnelListResponse>((resolve) => { release = resolve; })]);
    vi.useFakeTimers({ shouldAdvanceTime: false });
    await act(async () => { render(<SshTunnelsPanel hosts={hosts} />); });

    expect(listCalls()).toBe(1);
    // Two ticks while the first request is unanswered must not stack another request.
    await act(async () => { vi.advanceTimersByTime(10_000); });
    expect(listCalls()).toBe(1);

    await act(async () => { release(list([view()])); });
    await act(async () => { vi.advanceTimersByTime(5_000); });
    expect(listCalls()).toBe(2);
  });

  it("stops refreshing entirely after unmount", async () => {
    answerList([list([view()])]);
    vi.useFakeTimers({ shouldAdvanceTime: false });
    let unmount: () => void = () => undefined;
    await act(async () => { unmount = render(<SshTunnelsPanel hosts={hosts} />).unmount; });
    expect(listCalls()).toBe(1);

    await act(async () => { unmount(); });
    await act(async () => { vi.advanceTimersByTime(30_000); });
    expect(listCalls()).toBe(1);
  });

  it("keeps the last good snapshot rendered and marks it stale through three failed refreshes", async () => {
    let now = 0;
    const fail = () => Promise.reject(new Error("boom"));
    answerList([list([view()]), fail, fail, fail]);
    vi.useFakeTimers({ shouldAdvanceTime: false });
    await act(async () => { render(<SshTunnelsPanel hosts={hosts} clock={() => now} />); });
    expect(stateOf(screen.getByTestId("tunnel-row"))).toBe("listening");

    for (let tick = 0; tick < 3; tick += 1) {
      now += 6_000;
      await act(async () => { vi.advanceTimersByTime(6_000); });
    }

    // Never blanked, never silently greener: one row, still rendered, now marked stale.
    const rows = screen.getAllByTestId("tunnel-row");
    expect(rows).toHaveLength(1);
    expect(stateOf(rows[0])).toBe("stale");
    const errNode = screen.getByTestId("ssh-tunnels-error");
    expect(errNode).toHaveTextContent("Couldn't read SSH tunnels.");
    expect(within(errNode).getByTestId("error-detail")).toHaveTextContent("boom");
  });

  it("shows the reconnecting spinner instead of an error alert when the background service is unreachable", async () => {
    answerList([() => Promise.reject({ code: "DAEMON_UNAVAILABLE", message: "socket closed" })]);
    await act(async () => { render(<SshTunnelsPanel hosts={hosts} />); });

    expect(screen.getByTestId("supervisor-reconnecting")).toBeTruthy();
    expect(screen.queryByTestId("ssh-tunnels-error")).toBeNull();
  });
});
