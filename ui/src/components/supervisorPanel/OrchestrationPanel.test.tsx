// The parts tree and owner settings, driven by what the hub answers.
import { cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import type { SupervisorCallResult, SupervisorEnvelope, UnifiedGoal, UnifiedSupervisorClient } from "../../lib/unifiedSupervisor";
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

  it("sends a stop line's action as the goal command at the snapshot's revision", async () => {
    const blocks = [{ kind: "unknown_send", releaser: "owner", sinceMs: 1, actions: ["delivered"] }];
    const { client, request } = clientAnswering(() => ok({ ...VIEW, parents: [{ ...VIEW.parents[0], blocks }] }));
    const goals = [{ goalId: "p", projectId: "proj", revision: 7 }] as unknown as UnifiedGoal[];
    render(<OrchestrationPanel client={client} changed={0} surface="desktop" goals={goals} />);

    fireEvent.click(await screen.findByTestId("stop-reason-action-delivered"));
    await waitFor(() => expect(client.refresh).toHaveBeenCalled());
    expect(request.mock.calls.at(-1)?.[0]).toMatchObject({
      action: "resolve_delivery",
      goalId: "p",
      expectedRevision: 7,
      payload: { outcome: "delivered" },
    });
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

    expect((await screen.findByRole("alert")).textContent).toContain("Couldn't load agents.");
    expect(screen.getByTestId("error-detail").textContent).toContain("database is locked");
    fail = false;
    fireEvent.click(screen.getByRole("button", { name: "Try again" }));
    expect(await screen.findByTestId("orchestration-goal")).toBeTruthy();
  });
});

describe("OrchestrationPanel backlog", () => {
  const item = (itemId: string, title: string, over: Record<string, unknown> = {}) => ({
    itemId,
    title,
    projectId: "project-id",
    projectName: "repo",
    priority: 2,
    state: "queued",
    attempts: 0,
    reason: null,
    goalId: null,
    ...over,
  });
  const asking = item("q", "Pick a port", { state: "question", reason: "Which port?", priority: 0 });
  const running = item("s", "Build it", { state: "started", goalId: "goal-id" });
  const waiting = item("w", "Write docs", { priority: 3 });
  const backlog = { items: [asking, running, waiting], settings: { maxOpen: 2, paused: false }, blockedReason: null };
  const withBacklog = (over: Record<string, unknown> = {}) => ({ ...VIEW, backlog: { ...backlog, ...over } });

  const entry = async (title: string) => {
    const rows = await screen.findAllByTestId("backlog-item");
    const found = rows.find((row) => row.textContent?.includes(title));
    if (!found) throw new Error(`no backlog item ${title}`);
    return within(found);
  };
  const sent = (request: ReturnType<typeof clientAnswering>["request"]) =>
    request.mock.calls.map((call) => call[0].payload).filter((payload) => payload.op !== "view");

  it("lists items in the hub's order with plain priority and state, and no ids", async () => {
    const { client } = clientAnswering(() => ok(withBacklog({ blockedReason: "limit" })));
    render(<OrchestrationPanel client={client} changed={0} surface="desktop" />);

    const rows = await screen.findAllByTestId("backlog-item");
    expect(rows.map((row) => row.querySelector("p")?.textContent)).toEqual(["Pick a port", "Build it", "Write docs"]);
    expect(rows[0]?.textContent).toContain("Which port?");
    expect(rows[2]?.textContent).toContain("repo");
    const priority = screen.getByLabelText("Priority of Write docs") as HTMLSelectElement;
    expect(priority.selectedOptions[0]?.textContent).toBe("Low");
    const section = screen.getByTestId("orchestration-backlog");
    expect(section.textContent).not.toMatch(/project-id|goal-id|queued|started/);
    expect(screen.getByTestId("backlog-blocked").textContent).toBe("limit");
    expect(screen.queryByLabelText("Your answer for Write docs")).toBeNull();
  });

  it.each([
    [
      "priority",
      () => fireEvent.change(screen.getByLabelText("Priority of Write docs"), { target: { value: "1" } }),
      { op: "setBacklogPriority", itemId: "w", priority: 1 },
    ],
    [
      "cancel of a waiting item",
      () => fireEvent.click(screen.getByRole("button", { name: "Cancel Write docs" })),
      { op: "cancelBacklogItem", itemId: "w" },
    ],
    [
      "answer",
      () => {
        fireEvent.change(screen.getByLabelText("Your answer for Pick a port"), { target: { value: " 8080 " } });
        fireEvent.click(screen.getByRole("button", { name: "Send answer for Pick a port" }));
      },
      { op: "answerBacklogItem", itemId: "q", text: "8080" },
    ],
    [
      "pause",
      () => fireEvent.click(screen.getByRole("button", { name: "Pause the backlog" })),
      { op: "setBacklogPaused", paused: true },
    ],
    [
      "limit",
      () => {
        fireEvent.change(screen.getByLabelText("Backlog work at once"), { target: { value: "4" } });
        fireEvent.click(screen.getByRole("button", { name: "Save Backlog work at once" }));
      },
      { op: "setBacklogLimit", maxOpen: 4 },
    ],
  ])("sends the %s change", async (_name, act, payload) => {
    const { client, request } = clientAnswering(() => ok(withBacklog()));
    render(<OrchestrationPanel client={client} changed={0} surface="phone" />);

    await screen.findAllByTestId("backlog-item");
    act();
    await waitFor(() => expect(sent(request)).toEqual([payload]));
  });

  it("resumes a paused backlog and refuses an empty limit", async () => {
    const { client, request } = clientAnswering(() => ok(withBacklog({ settings: { maxOpen: 2, paused: true } })));
    render(<OrchestrationPanel client={client} changed={0} surface="desktop" />);

    fireEvent.change(await screen.findByLabelText("Backlog work at once"), { target: { value: "" } });
    expect((screen.getByRole("button", { name: "Save Backlog work at once" }) as HTMLButtonElement).disabled).toBe(true);
    fireEvent.click(screen.getByRole("button", { name: "Resume the backlog" }));
    await waitFor(() => expect(sent(request)).toEqual([{ op: "setBacklogPaused", paused: false }]));
  });

  it("asks before cancelling running work", async () => {
    const { client, request } = clientAnswering(() => ok(withBacklog()));
    render(<OrchestrationPanel client={client} changed={0} surface="desktop" />);

    const row = await entry("Build it");
    fireEvent.click(row.getByRole("button", { name: "Cancel Build it" }));
    fireEvent.click(row.getByRole("button", { name: "Keep it" }));
    expect(row.queryByRole("button", { name: "Stop and cancel" })).toBeNull();
    expect(sent(request)).toEqual([]);
    fireEvent.click(row.getByRole("button", { name: "Cancel Build it" }));
    fireEvent.click(row.getByRole("button", { name: "Stop and cancel" }));
    await waitFor(() => expect(sent(request)).toEqual([{ op: "cancelBacklogItem", itemId: "s" }]));
  });

  it("disables controls in flight and shows a refusal next to its item", async () => {
    let refuse: (result: SupervisorCallResult) => void = () => {};
    const request = vi.fn((envelope: SupervisorEnvelope) =>
      envelope.payload.op === "view"
        ? Promise.resolve(ok(withBacklog()))
        : new Promise<SupervisorCallResult>((resolve) => {
            refuse = resolve;
          }),
    );
    const client = { request, refresh: vi.fn() } as unknown as UnifiedSupervisorClient;
    render(<OrchestrationPanel client={client} changed={0} surface="desktop" />);

    const row = await entry("Pick a port");
    const answer = row.getByLabelText("Your answer for Pick a port") as HTMLInputElement;
    fireEvent.change(answer, { target: { value: "8080" } });
    const send = row.getByRole("button", { name: "Send answer for Pick a port" }) as HTMLButtonElement;
    fireEvent.click(send);
    expect(send.disabled).toBe(true);
    expect((screen.getByRole("button", { name: "Pause the backlog" }) as HTMLButtonElement).disabled).toBe(true);
    expect((screen.getByLabelText("Priority of Write docs") as HTMLSelectElement).disabled).toBe(true);
    refuse({ kind: "error", code: "INVALID", message: "The item changed.", status: 400 });

    expect((await row.findByRole("alert")).textContent).toContain("Couldn't update that item.");
    expect(screen.getAllByRole("alert")).toHaveLength(1);
    expect(answer.value).toBe("8080");
    expect(send.disabled).toBe(false);
  });

  it("keeps a typed answer across a refreshed view", async () => {
    let view = withBacklog();
    const { client } = clientAnswering(() => ok(view));
    const panel = render(<OrchestrationPanel client={client} changed={0} surface="phone" />);

    fireEvent.change(await screen.findByLabelText("Your answer for Pick a port"), { target: { value: "half typed" } });
    view = withBacklog({ items: [item("n", "New work", { priority: 0 }), asking] });
    panel.rerender(<OrchestrationPanel client={client} changed={1} surface="phone" />);

    await screen.findByText("New work");
    expect((screen.getByLabelText("Your answer for Pick a port") as HTMLInputElement).value).toBe("half typed");
  });

  it("says how to add work when the backlog is empty", async () => {
    const { client } = clientAnswering(() => ok(withBacklog({ items: [] })));
    render(<OrchestrationPanel client={client} changed={0} surface="desktop" />);

    expect((await screen.findByTestId("orchestration-backlog")).textContent).toContain("later");
    expect(screen.queryByTestId("backlog-item")).toBeNull();
  });

  it("hides the section for an older hub", async () => {
    const { client } = clientAnswering(() => ok(VIEW));
    render(<OrchestrationPanel client={client} changed={0} surface="desktop" />);

    await screen.findByTestId("orchestration-goal");
    expect(screen.queryByTestId("orchestration-backlog")).toBeNull();
  });

  it.each([["a string"], [{ items: "none" }]])("keeps the rest of the panel when the backlog is %j", async (bad) => {
    const { client } = clientAnswering(() => ok({ ...VIEW, backlog: bad }));
    render(<OrchestrationPanel client={client} changed={0} surface="desktop" />);

    await screen.findByTestId("orchestration-goal");
    expect(screen.queryByTestId("orchestration-backlog")).toBeNull();
  });

  it("skips unreadable items and tolerates missing settings", async () => {
    const items = [null, 7, { title: "no id" }, item("x", "Unknown state", { state: "odd" }), item("y", "Readable", { priority: 9 })];
    const { client } = clientAnswering(() => ok({ ...VIEW, backlog: { items } }));
    render(<OrchestrationPanel client={client} changed={0} surface="desktop" />);

    expect(await screen.findAllByTestId("backlog-item")).toHaveLength(1);
    expect((screen.getByLabelText("Priority of Readable") as HTMLSelectElement).value).toBe("2");
    expect((screen.getByLabelText("Backlog work at once") as HTMLInputElement).value).toBe("");
  });
});

describe("OrchestrationPanel delivery", () => {
  const delivery = (goalId: string, title: string, over: Record<string, unknown> = {}) => ({
    goalId,
    projectId: "project-id",
    title,
    mode: "pr",
    state: "checking",
    reasonCode: null,
    reason: null,
    target: "main",
    mergedCommit: null,
    prUrl: null,
    canAnswer: false,
    canRetry: false,
    ...over,
  });
  const running = delivery("r", "Running one");
  const asking = delivery("a", "Asking one", { state: "asking", reasonCode: "awaiting_merge_approval", reason: "may it merge", canAnswer: true });
  const stuck = delivery("n", "Stuck one", { state: "needs_owner", reasonCode: "no_checks", reason: "no CI", canRetry: true });
  const done = delivery("d", "Done one", { state: "delivered", mergedCommit: "0123456789abcdef0123" });
  const withDelivery = (deliveries: unknown = [running, asking, stuck, done]) => ({
    ...VIEW,
    projects: [
      { projectId: "project-id", name: "repo", deliveryMode: "local_push", deliveryModeSet: null },
      { projectId: "other", name: "site", deliveryMode: "pr", deliveryModeSet: "pr" },
    ],
    deliveryModes: [
      { projectId: "", mode: "local_push" },
      { projectId: "other", mode: "pr" },
    ],
    deliveries,
  });
  const sent = (request: ReturnType<typeof clientAnswering>["request"]) =>
    request.mock.calls.map((call) => call[0].payload).filter((payload) => payload.op !== "view");

  it.each([
    ["All projects", "pr", { op: "setDelivery", projectId: "", mode: "pr" }],
    ["repo", "local", { op: "setDelivery", projectId: "project-id", mode: "local" }],
    ["site", "", { op: "setDelivery", projectId: "other", mode: null }],
  ])("sends the delivery choice of %s", async (name, value, payload) => {
    const { client, request } = clientAnswering(() => ok(withDelivery()));
    render(<OrchestrationPanel client={client} changed={0} surface="desktop" />);

    fireEvent.change(await screen.findByLabelText(name), { target: { value } });
    await waitFor(() => expect(sent(request)).toEqual([payload]));
  });

  it.each([
    ["yes", ["Yes, deliver Asking one"], { op: "answerDelivery", goalId: "a", approve: true }],
    ["no", ["No, do not deliver Asking one", "Do not deliver"], { op: "answerDelivery", goalId: "a", approve: false }],
    ["retry", ["Try delivering again: Stuck one"], { op: "retryDelivery", goalId: "n" }],
  ])("sends %s", async (_name, clicks, payload) => {
    const { client, request } = clientAnswering(() => ok(withDelivery()));
    render(<OrchestrationPanel client={client} changed={0} surface="phone" />);

    await screen.findByTestId("orchestration-deliveries");
    for (const name of clicks) fireEvent.click(screen.getByRole("button", { name }));
    await waitFor(() => expect(sent(request)).toEqual([payload]));
  });

  it("puts what waits for the owner first and folds finished ones, without ids or codes", async () => {
    const { client } = clientAnswering(() => ok(withDelivery()));
    render(<OrchestrationPanel client={client} changed={0} surface="desktop" />);

    const rows = await screen.findAllByTestId("delivery-item");
    expect(rows.map((row) => row.querySelector("p")?.textContent)).toEqual(["Asking one", "Stuck one", "Running one", "Done one"]);
    expect(rows.map((row) => row.getAttribute("data-waiting"))).toEqual(["true", "true", "false", "false"]);
    expect(rows[3]?.closest("details")?.open).toBe(false);
    expect(rows[3]?.textContent).toContain("main · 0123456789ab");
    expect(rows[3]?.textContent).not.toContain("0123456789abc");
    const section = screen.getByTestId("orchestration-deliveries");
    expect(section.textContent).not.toMatch(/project-id|awaiting_merge|needs_owner|no_checks|asking|checking/);
  });

  it.each([
    ["https://github.com/o/r/pull/5", true],
    ["http://github.com/o/r/pull/5", false],
    ["javascript:alert(1)", false],
    ["mailto:a@b.c", false],
    ["not a url", false],
  ])("links the pull request %s only when safe", async (prUrl, linked) => {
    const { client } = clientAnswering(() => ok(withDelivery([delivery("r", "Running one", { prUrl })])));
    render(<OrchestrationPanel client={client} changed={0} surface="desktop" />);

    const row = await screen.findByTestId("delivery-item");
    expect(row.querySelector("a")?.getAttribute("href") ?? null).toBe(linked ? prUrl : null);
  });

  it("disables controls in flight and shows a refusal next to its delivery", async () => {
    let refuse: (result: SupervisorCallResult) => void = () => {};
    const request = vi.fn((envelope: SupervisorEnvelope) =>
      envelope.payload.op === "view"
        ? Promise.resolve(ok(withDelivery()))
        : new Promise<SupervisorCallResult>((resolve) => {
            refuse = resolve;
          }),
    );
    const client = { request, refresh: vi.fn() } as unknown as UnifiedSupervisorClient;
    render(<OrchestrationPanel client={client} changed={0} surface="desktop" />);

    const retry = (await screen.findByRole("button", { name: "Try delivering again: Stuck one" })) as HTMLButtonElement;
    fireEvent.click(retry);
    expect(retry.disabled).toBe(true);
    expect((screen.getByRole("button", { name: "Yes, deliver Asking one" }) as HTMLButtonElement).disabled).toBe(true);
    refuse({ kind: "error", code: "INVALID", message: "Already delivered.", status: 400 });

    const row = retry.closest("li") as HTMLElement;
    expect((await within(row).findByRole("alert")).textContent).toContain("Couldn't update that item.");
    expect(screen.getAllByRole("alert")).toHaveLength(1);
  });

  it("hides both for an older hub and shows no list when there are none", async () => {
    const { client } = clientAnswering(() => ok(VIEW));
    const panel = render(<OrchestrationPanel client={client} changed={0} surface="desktop" />);
    await screen.findByTestId("orchestration-goal");
    expect(screen.queryByTestId("orchestration-deliveries")).toBeNull();
    expect(screen.queryByText("How finished work is delivered")).toBeNull();
    panel.unmount();

    const empty = clientAnswering(() => ok(withDelivery([])));
    render(<OrchestrationPanel client={empty.client} changed={0} surface="desktop" />);
    await screen.findByText("How finished work is delivered");
    expect(screen.queryByTestId("orchestration-deliveries")).toBeNull();
  });

  it("survives malformed data and states it does not know", async () => {
    const list = [null, 4, { title: "no id" }, delivery("f", "Future one", { state: "teleporting", reason: 9, prUrl: {} })];
    const { client } = clientAnswering(() => ok({ ...withDelivery(list), deliveryModes: "bad" }));
    render(<OrchestrationPanel client={client} changed={0} surface="desktop" />);

    const row = await screen.findByTestId("delivery-item");
    expect(row.textContent).toContain("Future one");
    expect(row.textContent).not.toContain("teleporting");
    expect(screen.queryByText("How finished work is delivered")).toBeNull();
    expect(screen.getByTestId("orchestration-goal")).toBeTruthy();
  });
});
