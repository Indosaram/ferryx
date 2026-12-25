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
  core: { core: null, fallback: null },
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
      expect(request.mock.calls.at(-1)?.[0].payload).toEqual({ op: "setCore", core: "h1", fallback: null }),
    );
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
