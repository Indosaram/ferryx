import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const tauriMocks = vi.hoisted(() => ({
  invoke: vi.fn(),
  isTauri: vi.fn(() => false),
}));

vi.mock("@tauri-apps/api/core", () => ({
  invoke: tauriMocks.invoke,
  isTauri: tauriMocks.isTauri,
}));

import {
  BROWSER_PARITY_COMMANDS,
  createBrowserRoutine,
  deleteBrowserRoutine,
  listBrowserRoutines,
  toggleBrowserRoutine,
  type BrowserRoutine,
} from "../../../lib/browserParityIpc";
import { BROWSER_ROUTINES_FALLBACK_STORAGE_KEY } from "../../../lib/storageKeys";
import { createBrowserStore } from "../../../state/browserStore";
import { BROWSER_SESSION_WORKSPACE_ID, type TerminalSessionSummary } from "../../../lib/tauri";
import type { DesktopChatIdentity } from "../../../lib/desktopChat";
import type { TerminalSession } from "../../../lib/types";
import type { BrowserAgentActivity } from "./MahoAgentControl";
import { MahoBrowserChatPanel } from "./MahoBrowserChatPanel";
import { MahoBrowserSidebar } from "./MahoBrowserSidebar";
import { MahoRoutinesPanel } from "./MahoRoutinesPanel";

vi.mock("../../TerminalPane", () => ({
  TerminalPane: () => <div data-testid="mock-terminal-pane" />,
}));

vi.mock("sonner", () => ({
  toast: { success: vi.fn(), error: vi.fn(), info: vi.fn(), message: vi.fn() },
  Toaster: () => null,
}));

const sampleRoutine: BrowserRoutine = {
  id: "browser-routine:morning-pr",
  name: "Morning PR triage",
  schedule: "0 9 * * *",
  prompt: "Summarize open pull requests and flag failing checks.",
  profileId: "default",
  paused: false,
  lastRunStatus: "succeeded",
  lastRunAt: "2027-01-01T09:00:00Z",
  nextRunAt: "2027-01-02T09:00:00Z",
  lastError: null,
  source: "hub",
};

beforeEach(() => {
  window.localStorage.clear();
  tauriMocks.invoke.mockReset();
  tauriMocks.isTauri.mockReturnValue(false);
});

afterEach(() => {
  cleanup();
});

describe("MahoRoutinesPanel", () => {
  it("lists routines, creates a custom-cron routine inline, pauses, runs now, and deletes", async () => {
    const items: BrowserRoutine[] = [sampleRoutine];
    const listRoutines = vi.fn(async () => [...items]);
    const createRoutine = vi.fn(async (input) => ({
      id: "browser-routine:docs-check",
      name: input.name,
      schedule: input.schedule,
      prompt: input.prompt,
      profileId: input.profileId ?? "default",
      paused: false,
      lastRunStatus: "idle" as const,
      lastRunAt: null,
      nextRunAt: null,
      lastError: null,
      source: "local" as const,
    }));
    const toggleRoutine = vi.fn(async (id: string, paused: boolean) => ({
      ...sampleRoutine,
      id,
      paused,
    }));
    const deleteRoutine = vi.fn(async () => {});
    const onRunRoutine = vi.fn();

    render(
      <MahoRoutinesPanel
        profileId="work"
        onRunRoutine={onRunRoutine}
        listRoutines={listRoutines}
        createRoutine={createRoutine}
        toggleRoutine={toggleRoutine}
        deleteRoutine={deleteRoutine}
      />,
    );

    expect(await screen.findByText("Morning PR triage")).toBeInTheDocument();
    expect(screen.getByTestId("maho-routine-state-browser-routine:morning-pr")).toHaveTextContent("Active");
    expect(screen.getByTestId("maho-routine-last-status-browser-routine:morning-pr")).toHaveTextContent("Succeeded");

    // Run now forwards the routine to MahoBrowserChatPanel callback.
    fireEvent.click(screen.getByTestId("maho-routine-run-browser-routine:morning-pr"));
    expect(onRunRoutine).toHaveBeenCalledWith(sampleRoutine);

    // Pause routine.
    fireEvent.click(screen.getByTestId("maho-routine-toggle-browser-routine:morning-pr"));
    await waitFor(() =>
      expect(toggleRoutine).toHaveBeenCalledWith("browser-routine:morning-pr", true),
    );
    expect(screen.getByTestId("maho-routine-state-browser-routine:morning-pr")).toHaveTextContent("Paused");

    // Create a new routine with custom cron expression.
    fireEvent.click(screen.getByTestId("maho-routines-new-toggle"));
    fireEvent.change(screen.getByRole("textbox", { name: "Routine name" }), {
      target: { value: "Docs check" },
    });
    fireEvent.change(screen.getByRole("combobox", { name: "Routine schedule preset" }), {
      target: { value: "custom" },
    });
    fireEvent.change(screen.getByRole("textbox", { name: "Custom cron expression" }), {
      target: { value: "*/15 * * * *" },
    });
    fireEvent.change(screen.getByRole("textbox", { name: "Routine prompt" }), {
      target: { value: "Check changelog updates on docs site." },
    });
    fireEvent.click(screen.getByTestId("maho-routines-create-submit"));

    await waitFor(() =>
      expect(createRoutine).toHaveBeenCalledWith({
        name: "Docs check",
        schedule: "*/15 * * * *",
        prompt: "Check changelog updates on docs site.",
        profileId: "work",
      }),
    );
    expect(await screen.findByText("Docs check")).toBeInTheDocument();

    // Delete original routine.
    fireEvent.click(screen.getByTestId("maho-routine-delete-browser-routine:morning-pr"));
    await waitFor(() =>
      expect(deleteRoutine).toHaveBeenCalledWith("browser-routine:morning-pr"),
    );
    expect(screen.queryByText("Morning PR triage")).toBeNull();
  });

  it("renders structured errors cleanly when loading fails", async () => {
    const listRoutines = vi.fn(async () => {
      throw { code: "HUB_CRON_ERROR", message: "Hub scheduler rejected request.", details: null };
    });

    render(<MahoRoutinesPanel listRoutines={listRoutines} />);

    expect(await screen.findByTestId("maho-routines-error")).toHaveTextContent(
      "Hub scheduler rejected request.",
    );
  });

  it("mounts cleanly inside MahoBrowserSidebar when activeDrawerPanel is routines", async () => {
    const store = createBrowserStore({ storage: null, now: () => 100 });
    render(
      <MahoBrowserSidebar
        store={store}
        activeDrawerPanel="routines"
        routinesContent={<MahoRoutinesPanel listRoutines={async () => [sampleRoutine]} />}
      />,
    );

    expect(screen.getByTestId("maho-sidebar-routines-slot")).toBeInTheDocument();
    expect(await screen.findByText("Morning PR triage")).toBeInTheDocument();
  });
});

describe("browserParityIpc routines bridge", () => {
  it("persists routines locally under ferryx.* key outside Tauri", async () => {
    const created = await createBrowserRoutine({
      name: "Daily briefing",
      schedule: "0 9 * * *",
      prompt: "Check release notes.",
      profileId: "default",
    });
    expect(created.source).toBe("local");
    expect(window.localStorage.getItem(BROWSER_ROUTINES_FALLBACK_STORAGE_KEY)).toContain("Daily briefing");

    const listed = await listBrowserRoutines();
    expect(listed).toHaveLength(1);
    expect(listed[0]?.name).toBe("Daily briefing");

    const paused = await toggleBrowserRoutine(created.id, true);
    expect(paused.paused).toBe(true);

    await deleteBrowserRoutine(created.id);
    expect(await listBrowserRoutines()).toHaveLength(0);
  });

  it("bridges to cmd_hub_cron inside Tauri and falls back locally when Hub is parked", async () => {
    tauriMocks.isTauri.mockReturnValue(true);
    tauriMocks.invoke.mockResolvedValueOnce({
      status: 200,
      value: {
        jobs: [
          {
            id: "browser-routine:pr-watch",
            expression: "0 * * * *",
            enabled: true,
            next_run_at: "2027-01-02T05:00:00Z",
            payload: {
              kind: "browser_routine",
              name: "PR Watch",
              prompt: "Inspect CI checks.",
              profile_id: "default",
              last_status: "succeeded",
            },
          },
          {
            id: "non-browser-job",
            expression: "0 0 * * *",
            enabled: true,
            payload: { prompt: "Ignore me" },
          },
        ],
      },
    });

    const routines = await listBrowserRoutines();
    expect(tauriMocks.invoke).toHaveBeenCalledWith(BROWSER_PARITY_COMMANDS.hubCron, {
      method: "GET",
      path: "/api/cron/jobs",
    });
    expect(routines).toHaveLength(1);
    expect(routines[0]).toMatchObject({
      id: "browser-routine:pr-watch",
      name: "PR Watch",
      schedule: "0 * * * *",
      paused: false,
      source: "hub",
    });

    // When Hub is parked (structured HUB_STOPPED) or unhosted (SUPERVISOR_NOT_HOSTED),
    // routines fall back locally instead of crashing.
    tauriMocks.invoke.mockRejectedValueOnce({ code: "HUB_STOPPED", message: "Hub is parked" });
    const localRoutine = await createBrowserRoutine({
      name: "Offline check",
      schedule: "0 9 * * *",
      prompt: "Check status page.",
    });
    expect(localRoutine.source).toBe("local");

    tauriMocks.invoke.mockRejectedValueOnce({
      code: "SUPERVISOR_NOT_HOSTED",
      message: "Hub is hosted elsewhere",
    });
    const fallbackList = await listBrowserRoutines();
    expect(fallbackList.some((item) => item.name === "Offline check")).toBe(true);
  });

  it("delivers routine pendingPrompt to MahoBrowserChatPanel without requiring page context scrape", async () => {
    const readContext = vi.fn();
    const submitChatMessage = vi.fn<
      (session: TerminalSession, identity: DesktopChatIdentity, text: string) => Promise<void>
    >(async () => {});
    const onHandled = vi.fn();
    const activity: BrowserAgentActivity = {
      activeTasks: [],
      pendingApprovals: [],
      controlledBrowserIds: [],
      handoffRequests: [],
      badgeCount: 0,
      errorCode: null,
      busy: false,
      controllers: [],
      controllerLabelFor: () => null,
      controllerIdFor: () => null,
      taskStatusFor: () => "running",
      planeFor: () => "cli",
      receiptFor: () => null,
      stateFor: () => "disconnected",
      takeOver: async () => {},
      doneHandoff: async () => {},
      respondToHelp: async () => {},
      revokeController: async () => {},
      resolveApproval: async () => {},
    };

    render(
      <MahoBrowserChatPanel
        tab={null}
        activity={activity}
        pendingPrompt={{
          id: 77,
          text: "[Browser routine: Morning PR triage]\nSummarize open pull requests.",
          source: "routine",
          includePageContext: false,
        }}
        onPendingPromptHandled={onHandled}
        onClose={vi.fn()}
        ensureWorkspace={async () => ({
          workspaceId: BROWSER_SESSION_WORKSPACE_ID,
          cwd: "/app-data/browser-workspace",
        })}
        listSessions={async (): Promise<TerminalSessionSummary[]> => [
          {
            sessionId: "be-routine-1",
            worktreePath: "/app-data/browser-workspace",
            daemonEpoch: "1",
            running: true,
          },
        ]}
        readContext={readContext}
        resolveIdentity={async () => ({ hostId: "local", ownerId: "owner", epoch: "1" })}
        submitChatMessage={submitChatMessage}
        renderChatPane={() => <div data-testid="routine-chat-pane" />}
      />,
    );

    await waitFor(() => expect(submitChatMessage).toHaveBeenCalledTimes(1));
    expect(readContext).not.toHaveBeenCalled();
    expect(submitChatMessage.mock.calls[0]?.[2]).toContain("Morning PR triage");
    expect(onHandled).toHaveBeenCalledTimes(1);
  });
});
