import { cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

vi.mock("@tauri-apps/api/core", () => ({
  invoke: vi.fn(),
}));

import { invoke } from "@tauri-apps/api/core";

import { AutomationsPanel } from "./AutomationsPanel";
import {
  createCronClient,
  type CronJob,
  type CronPreset,
  type CronRun,
} from "./cronClient";

const mockedInvoke = vi.mocked(invoke);

const PRESETS: readonly CronPreset[] = [
  {
    id: "nightly-triage",
    name: "Nightly Triage",
    description: "Summarize open blockers and failing CI checks every weekday morning.",
    category: "triage",
    default_schedule: "0 9 * * 1-5",
    prompt_template: "Inspect open pull requests and summarize blockers.",
    one_shot: false,
  },
  {
    id: "pr-sweep",
    name: "PR Sweep",
    description: "Check stale pull requests and highlight review requests.",
    category: "review",
    default_schedule: "0 14 * * 1-5",
    prompt_template: "List stale pull requests waiting on review.",
    one_shot: false,
  },
];

function makeJob(overrides: Partial<CronJob> = {}): CronJob {
  return {
    id: "preset:nightly-triage",
    session_key: "repo-main",
    expression: "0 9 * * 1-5",
    model: null,
    model_override: null,
    payload: {
      prompt: "Inspect open pull requests and summarize blockers.",
      preset_id: "nightly-triage",
      preset_name: "Nightly Triage",
      preset_category: "triage",
    },
    enabled: true,
    next_run_at: "2026-12-20T09:00:00Z",
    created_at: "2026-12-18T09:00:00Z",
    updated_at: "2026-12-18T09:00:00Z",
    error: null,
    ...overrides,
  };
}

function makeRun(overrides: Partial<CronRun> = {}): CronRun {
  return {
    id: "run-1",
    run_id: "run-1",
    job_id: "preset:nightly-triage",
    lease_expires_at: null,
    started_at: "2026-12-19T09:00:00Z",
    completed_at: "2026-12-19T09:01:15Z",
    status: "succeeded",
    attempt: 1,
    error: null,
    owner_pid: 4242,
    ...overrides,
  };
}

function setTauriRuntime(enabled: boolean) {
  const win = window as unknown as Record<string, unknown>;
  if (enabled) {
    win.__TAURI_INTERNALS__ = {};
  } else {
    delete win.__TAURI_INTERNALS__;
  }
}

beforeEach(() => {
  mockedInvoke.mockReset();
  setTauriRuntime(false);
});

afterEach(() => {
  cleanup();
  setTauriRuntime(false);
  vi.unstubAllGlobals();
});

describe("AutomationsPanel", () => {
  it("lists presets and installs one-click via mocked cmd_hub_cron IPC", async () => {
    setTauriRuntime(true);
    const installedJob = makeJob();

    mockedInvoke.mockImplementation(async (command, rawArgs) => {
      expect(command).toBe("cmd_hub_cron");
      const args = rawArgs as { method: string; path: string; body?: unknown };
      if (args.method === "GET" && args.path === "/api/cron/presets") {
        return { status: 200, value: { presets: PRESETS } };
      }
      if (args.method === "GET" && args.path === "/api/cron/jobs") {
        return { status: 200, value: { jobs: [] } };
      }
      if (args.method === "GET" && args.path === "/api/cron/runs?limit=50") {
        return { status: 200, value: { runs: [] } };
      }
      if (args.method === "POST" && args.path === "/api/cron/presets/nightly-triage/install") {
        expect(args.body).toEqual({ dedupe: true });
        return {
          status: 201,
          value: {
            created: true,
            deduped: false,
            preset_id: "nightly-triage",
            job: installedJob,
          },
        };
      }
      throw new Error(`Unexpected IPC request: ${args.method} ${args.path}`);
    });

    render(<AutomationsPanel client={createCronClient()} />);

    const gallery = await screen.findByTestId("cron-preset-gallery");
    expect(within(gallery).getByText("Nightly Triage")).toBeInTheDocument();
    expect(within(gallery).getByText("PR Sweep")).toBeInTheDocument();
    expect(within(gallery).getByText("0 9 * * 1-5")).toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: "Install Nightly Triage" }));

    await waitFor(() => {
      expect(screen.getAllByTestId("cron-job-row")).toHaveLength(1);
    });

    expect(mockedInvoke).toHaveBeenCalledWith("cmd_hub_cron", {
      method: "POST",
      path: "/api/cron/presets/nightly-triage/install",
      body: { dedupe: true },
    });
    const presetCard = screen
      .getAllByTestId("cron-preset-card")
      .find((node) => node.getAttribute("data-preset-id") === "nightly-triage");
    expect(presetCard).toBeDefined();
    expect(within(presetCard!).getByRole("status")).toHaveTextContent("Installed");
  });

  it("falls back to HTTP /api/cron/* when not running inside Tauri desktop", async () => {
    setTauriRuntime(false);
    const installedJob = makeJob({
      id: "preset:pr-sweep",
      expression: "0 14 * * 1-5",
      payload: {
        prompt: "List stale pull requests waiting on review.",
        preset_id: "pr-sweep",
        preset_name: "PR Sweep",
      },
    });

    const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
      const path = String(input);
      const method = init?.method ?? "GET";
      if (method === "GET" && path === "/api/cron/presets") {
        return new Response(JSON.stringify({ presets: PRESETS }), { status: 200 });
      }
      if (method === "GET" && path === "/api/cron/jobs") {
        return new Response(JSON.stringify({ jobs: [] }), { status: 200 });
      }
      if (method === "GET" && path === "/api/cron/runs?limit=50") {
        return new Response(JSON.stringify({ runs: [] }), { status: 200 });
      }
      if (method === "POST" && path === "/api/cron/presets/pr-sweep/install") {
        return new Response(
          JSON.stringify({
            created: true,
            deduped: false,
            preset_id: "pr-sweep",
            job: installedJob,
          }),
          { status: 201 },
        );
      }
      return new Response(JSON.stringify({ error: `Unexpected ${method} ${path}` }), { status: 404 });
    });
    vi.stubGlobal("fetch", fetchMock);

    render(<AutomationsPanel client={createCronClient()} />);

    await screen.findByText("PR Sweep");
    fireEvent.click(screen.getByRole("button", { name: "Install PR Sweep" }));

    await waitFor(() => {
      expect(screen.getAllByTestId("cron-job-row")).toHaveLength(1);
    });

    expect(mockedInvoke).not.toHaveBeenCalled();
    expect(fetchMock).toHaveBeenCalledWith("/api/cron/presets/pr-sweep/install", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ dedupe: true }),
    });
  });

  it("handles pause, resume, trigger, and renders run history", async () => {
    setTauriRuntime(true);
    const activeJob = makeJob();
    const pausedJob = makeJob({ enabled: false });
    const initialRuns: CronRun[] = [
      makeRun({ id: "run-1", run_id: "run-1", status: "succeeded" }),
      makeRun({
        id: "run-2",
        run_id: "run-2",
        status: "failed",
        error: "git fetch timed out",
      }),
    ];
    let currentRuns = initialRuns;

    mockedInvoke.mockImplementation(async (_command, rawArgs) => {
      const args = rawArgs as { method: string; path: string };
      if (args.method === "GET" && args.path === "/api/cron/presets") {
        return { status: 200, value: { presets: PRESETS } };
      }
      if (args.method === "GET" && args.path === "/api/cron/jobs") {
        return { status: 200, value: { jobs: [activeJob] } };
      }
      if (args.method === "GET" && args.path.startsWith("/api/cron/runs")) {
        return { status: 200, value: { runs: currentRuns } };
      }
      if (args.method === "POST" && args.path === "/api/cron/jobs/preset:nightly-triage/pause") {
        return { status: 200, value: pausedJob };
      }
      if (args.method === "POST" && args.path === "/api/cron/jobs/preset:nightly-triage/resume") {
        return { status: 200, value: activeJob };
      }
      if (args.method === "POST" && args.path === "/api/cron/jobs/preset:nightly-triage/trigger") {
        currentRuns = [
          makeRun({
            id: "run-3",
            run_id: "run-3",
            status: "running",
            completed_at: null,
          }),
          ...initialRuns,
        ];
        return {
          status: 200,
          value: {
            id: "preset:nightly-triage",
            next_run_at: "2026-12-19T01:25:00Z",
          },
        };
      }
      throw new Error(`Unexpected IPC request: ${args.method} ${args.path}`);
    });

    render(<AutomationsPanel client={createCronClient()} />);

    const jobRow = await screen.findByTestId("cron-job-row");
    expect(jobRow).toHaveAttribute("data-enabled", "true");

    const history = screen.getByTestId("cron-run-history");
    expect(within(history).getAllByTestId("cron-run-entry")).toHaveLength(2);
    expect(within(history).getByRole("alert")).toHaveTextContent("This run failed.");
    expect(within(history).getByTestId("error-detail")).toHaveTextContent("git fetch timed out");

    fireEvent.click(within(jobRow).getByRole("button", { name: "Pause Nightly Triage" }));
    await waitFor(() => {
      expect(screen.getByTestId("cron-job-row")).toHaveAttribute("data-enabled", "false");
    });
    expect(within(screen.getByTestId("cron-job-row")).getByRole("button", { name: "Resume Nightly Triage" })).toBeInTheDocument();

    fireEvent.click(within(screen.getByTestId("cron-job-row")).getByRole("button", { name: "Resume Nightly Triage" }));
    await waitFor(() => {
      expect(screen.getByTestId("cron-job-row")).toHaveAttribute("data-enabled", "true");
    });

    fireEvent.click(within(screen.getByTestId("cron-job-row")).getByRole("button", { name: "Trigger Nightly Triage" }));
    await waitFor(() => {
      expect(within(screen.getByTestId("cron-job-row")).getByRole("status")).toHaveTextContent("Triggered");
    });
    await waitFor(() => {
      expect(within(screen.getByTestId("cron-run-history")).getAllByTestId("cron-run-entry")).toHaveLength(3);
    });
  });

  it("displays inline error without mutating optimistic state when IPC trigger returns 500", async () => {
    setTauriRuntime(true);
    const activeJob = makeJob({ next_run_at: "2026-12-20T09:00:00Z" });

    mockedInvoke.mockImplementation(async (_command, rawArgs) => {
      const args = rawArgs as { method: string; path: string };
      if (args.method === "GET" && args.path === "/api/cron/presets") {
        return { status: 200, value: { presets: PRESETS } };
      }
      if (args.method === "GET" && args.path === "/api/cron/jobs") {
        return { status: 200, value: { jobs: [activeJob] } };
      }
      if (args.method === "GET" && args.path.startsWith("/api/cron/runs")) {
        return { status: 200, value: { runs: [] } };
      }
      if (args.method === "POST" && args.path === "/api/cron/jobs/preset:nightly-triage/trigger") {
        return { status: 500, value: { error: "hub trigger exploded" } };
      }
      throw new Error(`Unexpected IPC request: ${args.method} ${args.path}`);
    });

    render(<AutomationsPanel client={createCronClient()} />);

    const jobRow = await screen.findByTestId("cron-job-row");
    const nextRunBefore = within(jobRow).getByText(/^Next run:/).textContent;

    fireEvent.click(within(jobRow).getByRole("button", { name: "Trigger Nightly Triage" }));

    await waitFor(() => {
      const alert = within(screen.getByTestId("cron-job-row")).getByRole("alert");
      expect(alert).toHaveTextContent("Couldn't run this job.");
      expect(within(alert).getByTestId("error-detail")).toHaveTextContent("hub trigger exploded");
    });

    const updatedRow = screen.getByTestId("cron-job-row");
    expect(updatedRow).toHaveAttribute("data-enabled", "true");
    expect(within(updatedRow).queryByRole("status")).not.toBeInTheDocument();
    expect(within(updatedRow).getByText(/^Next run:/).textContent).toBe(nextRunBefore);
  });

  it("displays inline error without mutating optimistic state when HTTP fallback trigger returns 500", async () => {
    setTauriRuntime(false);
    const activeJob = makeJob({ next_run_at: "2026-12-20T09:00:00Z" });

    const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
      const path = String(input);
      const method = init?.method ?? "GET";
      if (method === "GET" && path === "/api/cron/presets") {
        return new Response(JSON.stringify({ presets: PRESETS }), { status: 200 });
      }
      if (method === "GET" && path === "/api/cron/jobs") {
        return new Response(JSON.stringify({ jobs: [activeJob] }), { status: 200 });
      }
      if (method === "GET" && path.startsWith("/api/cron/runs")) {
        return new Response(JSON.stringify({ runs: [] }), { status: 200 });
      }
      if (method === "POST" && path === "/api/cron/jobs/preset:nightly-triage/trigger") {
        return new Response(JSON.stringify({ error: "cron runner offline" }), { status: 500 });
      }
      return new Response(JSON.stringify({ error: `Unexpected ${method} ${path}` }), { status: 404 });
    });
    vi.stubGlobal("fetch", fetchMock);

    render(<AutomationsPanel client={createCronClient()} />);

    const jobRow = await screen.findByTestId("cron-job-row");
    fireEvent.click(within(jobRow).getByRole("button", { name: "Trigger Nightly Triage" }));

    await waitFor(() => {
      const alert = within(screen.getByTestId("cron-job-row")).getByRole("alert");
      expect(alert).toHaveTextContent("Couldn't run this job.");
      expect(within(alert).getByTestId("error-detail")).toHaveTextContent("cron runner offline");
    });

    const updatedRow = screen.getByTestId("cron-job-row");
    expect(updatedRow).toHaveAttribute("data-enabled", "true");
    expect(within(updatedRow).queryByRole("status")).not.toBeInTheDocument();
  });
});
