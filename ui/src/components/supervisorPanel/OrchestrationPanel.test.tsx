// The parts tree and owner settings, driven by what the hub answers.
import { cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import type { SupervisorCallResult, SupervisorEnvelope, UnifiedSupervisorClient } from "../../lib/unifiedSupervisor";
import { OrchestrationPanel } from "./OrchestrationPanel";

afterEach(cleanup);

const VIEW = {
  parents: [
    {
      goalId: "p",
      title: "Ship the feature",
      runState: "waiting_children",
      reason: null,
      waitingOn: ["api"],
      tokens: 0,
      run: null,
      parts: [
        {
          goalId: "c",
          key: "api",
          role: "work",
          title: "Write the API",
          runState: "ready",
          reason: "limit reached",
          waitingOn: [],
          tokens: 3,
          writeScope: ["src"],
          run: { attempt: 2, harnessId: "h1", accountId: "", state: "queued" },
        },
      ],
    },
  ],
  harnesses: [
    { id: "h1", label: "Alpha", available: true, models: [] },
    { id: "h2", label: "Beta", available: false, unavailableReason: "not signed in", models: [] },
  ],
  harnessError: null,
  core: { core: null, coreModel: null, fallback: null, fallbackModel: null, state: "none", reason: null },
  limits: [],
  projects: [],
  ruleActions: ["merge"],
  rules: [],
  usage: { goalLimit: null, dayLimit: null, tokensToday: 3 },
  stoppedAt: null,
};

function clientAnswering(answer: (envelope: SupervisorEnvelope) => SupervisorCallResult) {
  const request = vi.fn(async (envelope: SupervisorEnvelope) => answer(envelope));
  const client = { request, refresh: vi.fn() } as unknown as UnifiedSupervisorClient;
  return { client, request };
}

const ok = (view: unknown): SupervisorCallResult => ({ kind: "ok", value: { view } });

describe("OrchestrationPanel", () => {
  it("shows each part under its parent with harness, attempt and reason", async () => {
    const { client } = clientAnswering(() => ok(VIEW));
    render(<OrchestrationPanel client={client} changed={0} surface="desktop" />);

    const part = await screen.findByTestId("orchestration-part");
    expect(within(screen.getByTestId("orchestration-goal")).getByTestId("orchestration-part")).toBe(part);
    expect(part.textContent).toContain("Alpha");
    expect(part.textContent).toContain("attempt 2");
    expect(part.textContent).toContain("limit reached");
  });

  it("offers only reported harnesses as core and disables an unavailable one", async () => {
    const { client, request } = clientAnswering(() => ok(VIEW));
    render(<OrchestrationPanel client={client} changed={0} surface="phone" />);

    const core = (await screen.findByLabelText("Core")) as HTMLSelectElement;
    expect(Array.from(core.options, (option) => [option.value, option.disabled])).toEqual([
      ["", false],
      ["h1", false],
      ["h2", true],
    ]);
    fireEvent.change(core, { target: { value: "h1" } });
    await waitFor(() =>
      expect(request.mock.calls.at(-1)?.[0].payload).toEqual({ op: "setCore", core: "h1", coreModel: null, fallback: null, fallbackModel: null }),
    );
  });

  const chosen = { ...VIEW.core, core: "h1", coreModel: "m1", state: "running" };
  const withModels = { ...VIEW, harnesses: [{ ...VIEW.harnesses[0], models: ["m1", "m2"] }, VIEW.harnesses[1]], core: chosen };

  it("offers the chosen harness's models and clears the model with the harness", async () => {
    const { client, request } = clientAnswering(() => ok(withModels));
    render(<OrchestrationPanel client={client} changed={0} surface="desktop" />);

    const model = (await screen.findByLabelText("Core model")) as HTMLSelectElement;
    expect(Array.from(model.options, (option) => option.value)).toEqual(["", "m1", "m2"]);
    fireEvent.change(model, { target: { value: "m2" } });
    await waitFor(() => expect(request.mock.calls.at(-1)?.[0].payload).toMatchObject({ core: "h1", coreModel: "m2" }));
    await waitFor(() => expect((screen.getByLabelText("Core") as HTMLSelectElement).disabled).toBe(false));
    fireEvent.change(screen.getByLabelText("Core"), { target: { value: "h2" } });
    await waitFor(() => expect(request.mock.calls.at(-1)?.[0].payload).toMatchObject({ core: "h2", coreModel: null }));
  });

  it("takes a typed model id when the harness reports none", async () => {
    const { client, request } = clientAnswering(() => ok({ ...VIEW, core: { ...chosen, coreModel: null } }));
    render(<OrchestrationPanel client={client} changed={0} surface="phone" />);

    fireEvent.change(await screen.findByLabelText("Core model"), { target: { value: " custom " } });
    fireEvent.click(screen.getByRole("button", { name: "Save Core model" }));
    await waitFor(() => expect(request.mock.calls.at(-1)?.[0].payload).toMatchObject({ core: "h1", coreModel: "custom" }));
  });

  it("sets and clears where a harness's program is", async () => {
    const { client, request } = clientAnswering(() => ok({ ...VIEW, bins: [{ harnessId: "h1", path: "/opt/alpha" }] }));
    render(<OrchestrationPanel client={client} changed={0} surface="desktop" />);

    const own = (await screen.findByLabelText("Alpha program")) as HTMLInputElement;
    expect(own.value).toBe("/opt/alpha");
    fireEvent.change(own, { target: { value: "" } });
    fireEvent.click(screen.getByRole("button", { name: "Save Alpha program" }));
    await waitFor(() => expect(request.mock.calls.at(-1)?.[0].payload).toEqual({ op: "setBin", harnessId: "h1", path: null }));
    const missing = screen.getByLabelText("Beta program") as HTMLInputElement;
    await waitFor(() => expect((screen.getByLabelText("Core") as HTMLSelectElement).disabled).toBe(false));
    fireEvent.change(missing, { target: { value: "/opt/beta" } });
    fireEvent.click(screen.getByRole("button", { name: "Save Beta program" }));
    await waitFor(() => expect(request.mock.calls.at(-1)?.[0].payload).toEqual({ op: "setBin", harnessId: "h2", path: "/opt/beta" }));
  });

  it.each(["none", "running", "fallback", "stopped"])("shows the %s core state", async (state) => {
    const reason = state === "fallback" || state === "stopped" ? "quota exhausted" : null;
    const { client } = clientAnswering(() => ok({ ...VIEW, core: { ...chosen, fallback: "h2", state, reason } }));
    render(<OrchestrationPanel client={client} changed={0} surface="desktop" />);

    const line = await screen.findByTestId("orchestration-core");
    expect(line.getAttribute("data-state")).toBe(state);
    if (reason) expect(line.textContent).toContain(reason);
  });

  it("lists only the messengers the hub reports, and none for an older hub", async () => {
    const { client } = clientAnswering(() => ok(VIEW));
    const messengers = [{ id: "m-one", buttons: true, maxText: 3900 }];
    const panel = render(<OrchestrationPanel client={client} changed={0} surface="desktop" messengers={messengers} />);

    expect((await screen.findAllByTestId("orchestration-messenger")).map((row) => row.querySelector("p")?.textContent)).toEqual(["m-one"]);
    panel.rerender(<OrchestrationPanel client={client} changed={0} surface="desktop" />);
    expect(screen.queryByText("Messengers")).toBeNull();
  });

  it("stops everything and offers resume from the hub's answer", async () => {
    const { client, request } = clientAnswering((envelope) =>
      ok(envelope.payload.op === "stop" ? { ...VIEW, stoppedAt: "2026-01-01T00:00:00Z" } : VIEW),
    );
    render(<OrchestrationPanel client={client} changed={0} surface="desktop" />);

    fireEvent.click(await screen.findByRole("button", { name: "Stop everything" }));
    fireEvent.click(await screen.findByRole("button", { name: "Resume" }));
    await waitFor(() => expect(request.mock.calls.at(-1)?.[0].payload).toEqual({ op: "resume" }));
  });

  it("names the jobs on other computers only while everything is stopped", async () => {
    const jobsElsewhere = ["nightly-backup"];
    const { client } = clientAnswering((envelope) =>
      ok({ ...VIEW, jobsElsewhere, stoppedAt: envelope.payload.op === "stop" ? "2026-01-01T00:00:00Z" : null }),
    );
    render(<OrchestrationPanel client={client} changed={0} surface="desktop" />);

    const stop = await screen.findByRole("button", { name: "Stop everything" });
    expect(screen.queryByText(/nightly-backup/)).toBeNull();
    fireEvent.click(stop);
    expect(await screen.findByText(/nightly-backup/)).toBeTruthy();
  });

  it("shows the hub's refusal and retries", async () => {
    let fail = true;
    const { client } = clientAnswering(() =>
      fail ? { kind: "error", code: "INTERNAL", message: "database is locked", status: 500 } : ok(VIEW),
    );
    render(<OrchestrationPanel client={client} changed={0} surface="desktop" />);

    expect((await screen.findByRole("alert")).textContent).toContain("database is locked");
    fail = false;
    fireEvent.click(screen.getByRole("button", { name: "Try again" }));
    expect(await screen.findByTestId("orchestration-goal")).toBeTruthy();
  });
});
