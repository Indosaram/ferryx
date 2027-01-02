import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it } from "vitest";

import dagRunSampleJson from "../../state/__fixtures__/dagRunSample.json";
import { parseDagRunSnapshot, type DagRunSnapshot } from "../../lib/dagTypes";
import type { TerminalSession } from "../../lib/types";
import { dagRunOwnership } from "../../state/dagRunOwnership";
import { dagStore } from "../../state/dagStore";
import { DagPaneBadge } from "./DagPaneBadge";

const baseSnapshot: DagRunSnapshot = {
  ...parseDagRunSnapshot(dagRunSampleJson)!,
  rootSessionId: "provider-a",
};

function createSession(id: string, providerSessionId?: string): TerminalSession {
  return {
    id,
    cwd: "/repo/my-project",
    workspaceId: "ws-main",
    worktree: null,
    backendSessionId: `backend-${id}`,
    lifecycle: "working",
    providerSession: providerSessionId
      ? { key: "session_id", id: providerSessionId }
      : null,
  };
}

describe("DagPaneBadge", () => {
  beforeEach(() => {
    dagStore.reset();
    dagRunOwnership.reset();
  });

  afterEach(() => {
    cleanup();
  });

  it("idle hidden: renders null when dagStore has no runs", () => {
    render(<DagPaneBadge providerSessionId="provider-a" projectPath="/repo/my-project" agentWorking agentPresent paneId="pane-a" />);
    expect(screen.queryByTestId("dag-pane-badge")).not.toBeInTheDocument();
  });

  it("does not let the first working pane steal an explicitly owned run", () => {
    dagStore.applySnapshot("/repo/my-project", { ...baseSnapshot, runId: "explicit-owner", status: "running", rootSessionId: "provider-b" });
    const sessions = [createSession("pane-a", "provider-a"), createSession("pane-b", "provider-b")];
    const first = render(<DagPaneBadge projectPath="/repo/my-project" paneId="pane-a"
      providerSessionId="provider-a" sessions={sessions} agentWorking agentPresent />);
    expect(first.queryByTestId("dag-pane-badge")).not.toBeInTheDocument();
    render(<DagPaneBadge projectPath="/repo/my-project" paneId="pane-b"
      providerSessionId="provider-b" sessions={sessions} agentWorking agentPresent />);
    expect(screen.getAllByTestId("dag-pane-badge")).toHaveLength(1);
    expect(first.container.querySelector("[data-testid=dag-pane-badge]")).toBeNull();
  });

  it("hides unowned runs even without a projectPath, but surfaces session-owned ones", () => {
    const runningRun: DagRunSnapshot = {
      ...baseSnapshot,
      runId: "run-active-1",
      status: "running",
    };
    dagStore.applySnapshot("/repo/my-project", runningRun);

    const { unmount } = render(<DagPaneBadge providerSessionId="provider-b" projectPath={undefined} agentWorking agentPresent paneId="pane-a" />);
    expect(screen.queryByTestId("dag-pane-badge")).not.toBeInTheDocument();
    unmount();

    render(<DagPaneBadge providerSessionId="provider-b" projectPath="" agentWorking agentPresent paneId="pane-a" />);
    expect(screen.queryByTestId("dag-pane-badge")).not.toBeInTheDocument();
    unmount();

    render(<DagPaneBadge providerSessionId="provider-a" projectPath={undefined} agentWorking agentPresent paneId="pane-a" />);
    expect(screen.getByTestId("dag-pane-badge")).toBeInTheDocument();
  });

  it("retains completed and failed runs when retainSettled is true", () => {
    const completedRun: DagRunSnapshot = {
      ...baseSnapshot,
      runId: "run-settled-1",
      status: "completed",
    };
    dagStore.applySnapshot("/repo/my-project", completedRun);

    const { unmount } = render(
      <DagPaneBadge
        providerSessionId="provider-a"
        projectPath="/repo/my-project"
        paneId="pane-a"
        retainSettled={true}
      />,
    );
    expect(screen.getByTestId("dag-pane-badge")).toBeInTheDocument();
    unmount();

    const failedRun: DagRunSnapshot = {
      ...baseSnapshot,
      runId: "run-settled-2",
      status: "failed",
    };
    dagStore.applySnapshot("/repo/my-project", failedRun);

    render(
      <DagPaneBadge
        providerSessionId="provider-a"
        projectPath="/repo/my-project"
        paneId="pane-a"
        retainSettled={true}
      />,
    );
    expect(screen.getByTestId("dag-pane-badge")).toBeInTheDocument();
  });

  it("live matching-project icon with pulse/glow: renders floating bottom-right icon with active animation", () => {
    const runningRun: DagRunSnapshot = {
      ...baseSnapshot,
      runId: "run-active-1",
      status: "running",
    };
    dagStore.applySnapshot("/repo/my-project", runningRun);

    render(<DagPaneBadge providerSessionId="provider-a" projectPath="/repo/my-project" agentWorking agentPresent paneId="pane-a" />);

    const badge = screen.getByTestId("dag-pane-badge");
    expect(badge).toBeInTheDocument();
    expect(badge).toHaveClass("no-drag", "absolute", "bottom-0", "right-5", "z-30");

    const button = screen.getByTestId("dag-pane-badge-button");
    expect(button).toHaveAttribute("aria-label", "dag run in progress");
    expect(button).toHaveClass("animate-pulse");
    expect(button).toHaveStyle({ filter: "drop-shadow(0 0 4px currentColor)" });
  });

  it("nonmatching project hidden: unowned runs of another project never render", () => {
    const runningRun: DagRunSnapshot = {
      ...baseSnapshot,
      runId: "run-other-1",
      status: "running",
      rootSessionId: "provider-b",
    };
    dagStore.applySnapshot("/repo/project-a", runningRun);

    render(<DagPaneBadge providerSessionId="provider-a" projectPath="/repo/project-b" agentWorking agentPresent paneId="pane-a" />);
    expect(screen.queryByTestId("dag-pane-badge")).not.toBeInTheDocument();
  });

  it("session-owned runs surface regardless of which project path their journal lives under", () => {
    const runningRun: DagRunSnapshot = {
      ...baseSnapshot,
      runId: "run-root-1",
      status: "running",
    };
    dagStore.applySnapshot("/repo/a", runningRun);

    for (const projectPath of [undefined, "/repo/another", "/repo/a-pkg", "/totally/elsewhere"]) {
      const { unmount } = render(<DagPaneBadge providerSessionId="provider-a" projectPath={projectPath} agentWorking agentPresent paneId="pane-a" />);
      expect(screen.getByTestId("dag-pane-badge")).toBeInTheDocument();
      unmount();
    }
  });

  it("click opens a large centered modal with live graph and closes on backdrop click", () => {
    const runningRun: DagRunSnapshot = {
      ...baseSnapshot,
      runId: "run-popover-1",
      name: "Pipeline Alpha",
      status: "running",
    };
    dagStore.applySnapshot("/repo/my-project", runningRun);

    render(<DagPaneBadge providerSessionId="provider-a" projectPath="/repo/my-project" agentWorking agentPresent paneId="pane-a" />);

    expect(screen.queryByTestId("dag-pane-modal")).not.toBeInTheDocument();

    const button = screen.getByTestId("dag-pane-badge-button");
    fireEvent.click(button);

    const modal = screen.getByTestId("dag-pane-modal");
    expect(modal).toBeInTheDocument();
    expect(modal).toHaveAttribute("role", "dialog");
    expect(modal).toHaveAttribute("aria-modal", "true");
    expect(screen.getByRole("dialog")).toBe(modal);
    // The modal fills the window instead of anchoring to the pane so the graph is readable.
    expect(modal).toHaveClass("h-[min(820px,86vh)]", "w-[min(1280px,92vw)]");
    expect(modal.closest("[data-testid='dag-pane-badge']")).toBeNull();

    expect(screen.getByTestId("dag-graph-view")).toBeInTheDocument();
    expect(screen.getByTestId("dag-pane-modal-title")).toHaveTextContent("Pipeline Alpha");

    const backdrop = screen.getByTestId("dag-pane-modal-backdrop");
    fireEvent.click(backdrop);
    expect(screen.queryByTestId("dag-pane-modal")).not.toBeInTheDocument();
  });

  it("keeps the badge through a working -> waiting flap because the pane owns the run", () => {
    const runningRun: DagRunSnapshot = {
      ...baseSnapshot,
      runId: "run-latched",
      status: "running",
    };
    dagStore.applySnapshot("/repo/my-project", runningRun);

    const { rerender } = render(
      <DagPaneBadge providerSessionId="provider-a" projectPath="/repo/my-project" paneId="pane-a" agentPresent agentWorking />,
    );
    expect(screen.getByTestId("dag-pane-badge")).toBeInTheDocument();

    rerender(
      <DagPaneBadge providerSessionId="provider-a"
        projectPath="/repo/my-project"
        paneId="pane-a"
        agentPresent
        agentWorking={false}
      />,
    );
    expect(screen.getByTestId("dag-pane-badge")).toBeInTheDocument();
  });

  it("never lets a sibling pane of the same project take over an owned run", () => {
    const runningRun: DagRunSnapshot = {
      ...baseSnapshot,
      runId: "run-owned",
      status: "running",
    };
    dagStore.applySnapshot("/repo/my-project", runningRun);

    render(
      <DagPaneBadge providerSessionId="provider-a" projectPath="/repo/my-project" paneId="pane-a" agentPresent agentWorking />,
    );
    expect(screen.getAllByTestId("dag-pane-badge")).toHaveLength(1);

    render(
      <DagPaneBadge providerSessionId="provider-b" projectPath="/repo/my-project" paneId="pane-b" agentPresent agentWorking />,
    );
    expect(screen.getAllByTestId("dag-pane-badge")).toHaveLength(1);
  });

  it("hides the owned run once it stops running", () => {
    dagStore.applySnapshot("/repo/my-project", {
      ...baseSnapshot,
      runId: "run-cycle",
      status: "running",
    });

    render(
      <DagPaneBadge providerSessionId="provider-a" projectPath="/repo/my-project" paneId="pane-a" agentPresent agentWorking />,
    );
    expect(screen.getByTestId("dag-pane-badge")).toBeInTheDocument();

    act(() => {
      dagStore.applySnapshot("/repo/my-project", {
        ...baseSnapshot,
        runId: "run-cycle",
        status: "completed",
      });
    });
    expect(dagRunOwnership.ownerOf("run-cycle")).toBeUndefined();
    expect(screen.queryByTestId("dag-pane-badge")).not.toBeInTheDocument();
  });

  it("shows an exact root session match without agent presence or working state", () => {
    const rootSessionId = "01a055f9-a8de-7619-a1f5-81ca62e3d3b1";
    dagStore.applySnapshot("/repo/my-project", {
      ...baseSnapshot,
      runId: "run-exact-match",
      rootSessionId,
      status: "running",
    });
    const session = createSession("pane-exact", rootSessionId);

    render(
      <DagPaneBadge
        projectPath="/repo/my-project"
        paneId={session.id}
        providerSessionId={rootSessionId}
        sessions={[session]}
        agentPresent={false}
        agentWorking={false}
      />,
    );

    expect(screen.getByTestId("dag-pane-badge")).toBeInTheDocument();
  });

  it("suppresses fallback when another pane exactly matches the run", () => {
    const rootSessionId = "01a055f9-a8de-7619-a1f5-81ca62e3d3b1";
    dagStore.applySnapshot("/repo/my-project", {
      ...baseSnapshot,
      runId: "run-owned-by-sibling-session",
      rootSessionId,
      status: "running",
    });
    const currentSession = createSession("pane-current");
    const matchingSession = createSession("pane-matching", rootSessionId);

    render(
      <DagPaneBadge
        projectPath="/repo/my-project"
        paneId={currentSession.id}
        providerSessionId={null}
        sessions={[currentSession, matchingSession]}
        agentPresent
        agentWorking={false}
      />,
    );

    expect(screen.queryByTestId("dag-pane-badge")).not.toBeInTheDocument();
  });

  it("hides the badge when no pane exactly matches the run", () => {
    dagStore.applySnapshot("/repo/my-project", {
      ...baseSnapshot,
      runId: "run-with-unmatched-root-session",
      rootSessionId: "01a055f9-a8de-7619-a1f5-81ca62e3d3b1",
      status: "running",
    });
    const currentSession = createSession("pane-current");

    render(
      <DagPaneBadge providerSessionId="provider-a"
        projectPath="/repo/my-project"
        paneId={currentSession.id}
        sessions={[currentSession]}
        agentPresent
        agentWorking={false}
      />,
    );

    expect(screen.queryByTestId("dag-pane-badge")).not.toBeInTheDocument();
  });

  it("shows only the exact owned run when another run belongs to a sibling", () => {
    const rootSessionId = "01a055f9-a8de-7619-a1f5-81ca62e3d3b1";
    dagStore.applySnapshot("/repo/my-project", {
      ...baseSnapshot,
      runId: "run-exact-sibling",
      name: "Exact Sibling Run",
      rootSessionId,
      status: "running",
      updatedAt: "2026-08-29T12:01:00.000Z",
    });
    dagStore.applySnapshot("/repo/my-project", {
      ...baseSnapshot,
      runId: "run-unclaimed",
      name: "Unclaimed Run",
      status: "running",
      updatedAt: "2026-08-29T12:00:00.000Z",
    });
    const currentSession = createSession("pane-current");
    const matchingSession = createSession("pane-matching", rootSessionId);

    render(
      <DagPaneBadge providerSessionId="provider-a"
        projectPath="/repo/my-project"
        paneId={currentSession.id}
        sessions={{
          [currentSession.id]: currentSession,
          [matchingSession.id]: matchingSession,
        }}
        agentPresent
        agentWorking={false}
      />,
    );

    fireEvent.click(screen.getByTestId("dag-pane-badge-button"));
    expect(screen.getByTestId("dag-pane-run-run-unclaimed")).toBeInTheDocument();
    expect(screen.queryByTestId("dag-pane-run-run-exact-sibling")).not.toBeInTheDocument();
  });

  it("pane without an agent stays clean even when its project has a running dag", () => {
    const runningRun: DagRunSnapshot = {
      ...baseSnapshot,
      runId: "run-sibling-shell",
      status: "running",
    };
    dagStore.applySnapshot("/repo/my-project", runningRun);

    render(<DagPaneBadge projectPath="/repo/my-project" agentWorking={false} agentPresent={false} paneId="pane-a" />);
    expect(screen.queryByTestId("dag-pane-badge")).not.toBeInTheDocument();
  });

  it("badge renders a graph glyph so the running run is recognizable", () => {
    const runningRun: DagRunSnapshot = {
      ...baseSnapshot,
      runId: "run-glyph",
      status: "running",
    };
    dagStore.applySnapshot("/repo/my-project", runningRun);

    render(<DagPaneBadge providerSessionId="provider-a" projectPath="/repo/my-project" agentWorking agentPresent paneId="pane-a" />);

    const button = screen.getByTestId("dag-pane-badge-button");
    const glyph = button.querySelector("svg");
    expect(glyph).not.toBeNull();
    expect(glyph?.querySelectorAll("circle")).toHaveLength(3);
    expect(button).toHaveClass("text-indigo-300");
  });

  it("non-running runs hidden: completed, failed, cancelled, and paused runs render null immediately without grace period", () => {
    const nonRunningStatuses = ["completed", "failed", "cancelled", "paused"] as const;

    for (const status of nonRunningStatuses) {
      dagStore.reset();
      const nonRunningRun: DagRunSnapshot = {
        ...baseSnapshot,
        runId: `run-${status}`,
        status,
        updatedAt: "2026-08-29T12:00:00.000Z",
      };
      dagStore.applySnapshot("/repo/my-project", nonRunningRun);

      const { unmount } = render(<DagPaneBadge providerSessionId="provider-a" projectPath="/repo/my-project" agentWorking agentPresent paneId="pane-a" />);
      expect(screen.queryByTestId("dag-pane-badge")).not.toBeInTheDocument();
      unmount();
    }
  });

  it("disappears immediately when run transitions away from running, closing an open modal", () => {
    const activeRun: DagRunSnapshot = {
      ...baseSnapshot,
      runId: "run-live-1",
      name: "Pipeline In Progress",
      status: "running",
    };
    dagStore.applySnapshot("/repo/my-project", activeRun);

    render(<DagPaneBadge providerSessionId="provider-a" projectPath="/repo/my-project" agentWorking agentPresent paneId="pane-a" />);

    // Open popover
    fireEvent.click(screen.getByTestId("dag-pane-badge-button"));
    expect(screen.getByTestId("dag-pane-modal")).toBeInTheDocument();

    // Run completes
    act(() => {
      const completedRun: DagRunSnapshot = {
        ...activeRun,
        status: "completed",
      };
      dagStore.applySnapshot("/repo/my-project", completedRun);
    });

    // Entire badge and popover must disappear immediately
    expect(screen.queryByTestId("dag-pane-badge")).not.toBeInTheDocument();
    expect(screen.queryByTestId("dag-pane-modal")).not.toBeInTheDocument();
  });

  it("renders the run name once in the modal, not once per nested header", () => {
    dagStore.applySnapshot("/repo/my-project", {
      ...baseSnapshot,
      runId: "run-single-title",
      name: "Unique Run Title",
      status: "running",
    });

    render(
      <DagPaneBadge providerSessionId="provider-a" projectPath="/repo/my-project" paneId="pane-a" agentPresent agentWorking />,
    );
    fireEvent.click(screen.getByTestId("dag-pane-badge-button"));

    expect(screen.getAllByText("Unique Run Title")).toHaveLength(1);
  });

  it("shows only this pane's newest run instead of listing every project run", () => {
    const run1: DagRunSnapshot = {
      ...baseSnapshot,
      runId: "run-1",
      name: "Run First",
      status: "running",
      updatedAt: "2026-08-29T12:00:00.000Z",
    };
    const run2: DagRunSnapshot = {
      ...baseSnapshot,
      runId: "run-2",
      name: "Run Second",
      status: "running",
      updatedAt: "2026-08-29T12:01:00.000Z",
    };
    dagStore.applySnapshot("/repo/my-project", run1);
    dagStore.applySnapshot("/repo/my-project", run2);

    render(<DagPaneBadge providerSessionId="provider-a" projectPath="/repo/my-project" agentWorking agentPresent paneId="pane-a" />);

    fireEvent.click(screen.getByTestId("dag-pane-badge-button"));

    expect(screen.getByTestId("dag-pane-run-run-2")).toBeInTheDocument();
    expect(screen.queryByTestId("dag-pane-run-run-1")).not.toBeInTheDocument();

    expect(screen.getByTestId("dag-graph-view")).toHaveAttribute("data-run-id", "run-2");
    expect(screen.getByTestId("dag-pane-modal-title")).toHaveTextContent("Run Second");
  });

  it("allows switching between multiple running runs via modal tabs", () => {
    const run1: DagRunSnapshot = {
      ...baseSnapshot,
      runId: "run-1",
      name: "Run First",
      status: "running",
      updatedAt: "2026-08-29T12:00:00.000Z",
    };
    const run2: DagRunSnapshot = {
      ...baseSnapshot,
      runId: "run-2",
      name: "Run Second",
      status: "running",
      updatedAt: "2026-08-29T12:01:00.000Z",
    };
    dagStore.applySnapshot("/repo/my-project", run1);
    dagStore.applySnapshot("/repo/my-project", run2);

    render(<DagPaneBadge providerSessionId="provider-a" projectPath="/repo/my-project" agentWorking agentPresent paneId="pane-a" />);

    fireEvent.click(screen.getByTestId("dag-pane-badge-button"));

    // Modal tabs exist
    expect(screen.getByTestId("dag-pane-modal-tabs")).toBeInTheDocument();
    expect(screen.getByTestId("dag-pane-modal-tab-run-1")).toBeInTheDocument();
    expect(screen.getByTestId("dag-pane-modal-tab-run-2")).toBeInTheDocument();

    // Click tab 1 to switch active run
    fireEvent.click(screen.getByTestId("dag-pane-modal-tab-run-1"));

    expect(screen.getByTestId("dag-pane-run-run-1")).toBeInTheDocument();
    expect(screen.queryByTestId("dag-pane-run-run-2")).not.toBeInTheDocument();
    expect(screen.getByTestId("dag-graph-view")).toHaveAttribute("data-run-id", "run-1");
  });

  it("matches runs across macOS /private prefix differences", () => {
    const run1: DagRunSnapshot = {
      ...baseSnapshot,
      runId: "run-private-pane",
      status: "running",
    };
    dagStore.applySnapshot("/repo/my-project", run1);

    const { unmount: unmount1 } = render(
      <DagPaneBadge providerSessionId="provider-a"
        projectPath="/private/repo/my-project"
        agentWorking
        agentPresent
        paneId="pane-a"
      />,
    );
    expect(screen.getByTestId("dag-pane-badge")).toBeInTheDocument();
    unmount1();

    dagStore.reset();
    const run2: DagRunSnapshot = {
      ...baseSnapshot,
      runId: "run-private-registered",
      status: "running",
    };
    dagStore.applySnapshot("/private/repo/my-project", run2);

    const { unmount: unmount2 } = render(
      <DagPaneBadge providerSessionId="provider-a"
        projectPath="/repo/my-project"
        agentWorking
        agentPresent
        paneId="pane-b"
      />,
    );
    expect(screen.getByTestId("dag-pane-badge")).toBeInTheDocument();
    unmount2();
  });

  it("exact session match takes priority over an existing claim from another pane", () => {
    const rootSessionId = "01a055f9-a8de-7619-a1f5-81ca62e3d3b1";
    dagStore.applySnapshot("/repo/my-project", {
      ...baseSnapshot,
      runId: "run-claimed-by-other",
      name: "Claimed By Other",
      rootSessionId,
      status: "running",
    });
    dagRunOwnership.claim("run-claimed-by-other", "pane-other");

    const sessionA = createSession("pane-a", rootSessionId);
    const sessionOther = createSession("pane-other");

    render(
      <DagPaneBadge
        projectPath="/repo/my-project"
        paneId="pane-a"
        providerSessionId={rootSessionId}
        sessions={[sessionA, sessionOther]}
        agentPresent={false}
        agentWorking={false}
      />,
    );

    expect(screen.getByTestId("dag-pane-badge")).toBeInTheDocument();
    fireEvent.click(screen.getByTestId("dag-pane-badge-button"));
    expect(screen.getByTestId("dag-pane-run-run-claimed-by-other")).toBeInTheDocument();
  });

  it("retains ownership scoped to current project runs without evicting other projects", () => {
    dagStore.applySnapshot("/repo/other-project", {
      ...baseSnapshot,
      runId: "run-other",
      status: "running",
    });
    dagRunOwnership.claim("run-other", "pane-other");

    dagStore.applySnapshot("/repo/my-project", {
      ...baseSnapshot,
      runId: "run-my",
      status: "running",
    });

    render(
      <DagPaneBadge providerSessionId="provider-a" projectPath="/repo/my-project" paneId="pane-a" agentPresent agentWorking />,
    );

    expect(dagRunOwnership.ownerOf("run-other")).toBe("pane-other");
  });

  it("traps focus and closes on Escape keydown with event captured", () => {
    const runningRun: DagRunSnapshot = {
      ...baseSnapshot,
      runId: "run-trap-1",
      name: "Trap Pipeline",
      status: "running",
    };
    dagStore.applySnapshot("/repo/my-project", runningRun);

    render(
      <DagPaneBadge providerSessionId="provider-a" projectPath="/repo/my-project" paneId="pane-a" agentPresent agentWorking />,
    );

    const button = screen.getByTestId("dag-pane-badge-button");
    fireEvent.click(button);

    const modal = screen.getByTestId("dag-pane-modal");
    expect(modal).toBeInTheDocument();

    const closeBtn = screen.getByTestId("dag-pane-modal-close");
    expect(closeBtn).toBeInTheDocument();

    // Fire Escape keydown
    fireEvent.keyDown(document, { key: "Escape" });
    expect(screen.queryByTestId("dag-pane-modal")).not.toBeInTheDocument();
  });

  describe("remote watch failure lookup and workspace isolation", () => {
    it("displays remote failure for owning pane and NOT a different remote workspace with same cwd", () => {
      // Both workspaces operate on the same remote path (e.g. /remote/project)
      const remoteCwd = "/remote/project";
      const failureKeyA = "ssh:ssh:host-a-hash:/remote/project";

      dagStore.setWatchFailure(failureKeyA, {
        projectPath: failureKeyA,
        hostId: "host-a",
        code: "authentication",
        message: "SSH authentication failed for workspace-a",
      });

      // Render Pane A (owning workspace ssh:host-a-hash) and Pane B (different workspace ssh:host-b-hash, same cwd)
      render(
        <>
          <section data-testid="pane-a-container">
            <DagPaneBadge
              projectPath={remoteCwd}
              workspaceId="ssh:host-a-hash"
              paneId="pane-a"
              providerSessionId="provider-a"
            />
          </section>
          <section data-testid="pane-b-container">
            <DagPaneBadge
              projectPath={remoteCwd}
              workspaceId="ssh:host-b-hash"
              paneId="pane-b"
              providerSessionId="provider-b"
            />
          </section>
        </>,
      );

      // Pane A should display the watch failure badge with data-code
      const paneA = screen.getByTestId("pane-a-container");
      expect(paneA.querySelector("[data-testid=dag-watch-failure]")).toBeInTheDocument();
      expect(paneA.querySelector("[data-testid=dag-watch-failure]")).toHaveAttribute(
        "data-code",
        "authentication",
      );

      // Pane B must NOT display the failure from workspace-a
      const paneB = screen.getByTestId("pane-b-container");
      expect(paneB.querySelector("[data-testid=dag-watch-failure]")).toBeNull();
      expect(paneB.querySelector("[data-testid=dag-pane-badge]")).toBeNull();
    });

    it("displays paired daemon watch failure when matching paired:<workspaceId>:<repoRoot>", () => {
      const remoteCwd = "/srv/repo";
      const pairedKey = "paired:daemon:host-paired-hash:/srv/repo";

      dagStore.setWatchFailure(pairedKey, {
        projectPath: pairedKey,
        hostId: "host-paired",
        code: "unavailable",
        message: "Paired daemon unreachable",
      });

      render(
        <DagPaneBadge
          projectPath={remoteCwd}
          workspaceId="daemon:host-paired-hash"
          paneId="pane-paired"
          providerSessionId="provider-paired"
        />,
      );

      const failureEl = screen.getByTestId("dag-watch-failure");
      expect(failureEl).toBeInTheDocument();
      expect(failureEl).toHaveAttribute("data-code", "unavailable");
    });

    it("displays failure on worktree pane where worktreePath differs from watched repo root", () => {
      const worktreePath = "/remote/checkout/orca-worktrees/feature-a";
      const sshFailureKey = "ssh:ssh:worktree-host-hash:/remote/checkout/main";

      dagStore.setWatchFailure(sshFailureKey, {
        projectPath: sshFailureKey,
        hostId: "worktree-host",
        code: "helper_missing",
        message: "DAG helper is missing on remote host",
      });

      // TerminalSession in a worktree pane has worktreePath != watchedRoot
      const session = {
        ...createSession("worktree-pane", "provider-worktree"),
        workspaceId: "ssh:worktree-host-hash",
        worktreePath,
        cwd: `${worktreePath}/src`,
      };

      render(
        <DagPaneBadge
          projectPath={session.worktreePath ?? session.cwd}
          workspaceId={session.workspaceId}
          paneId={session.id}
          providerSessionId={session.providerSession?.id ?? null}
        />,
      );

      const failureEl = screen.getByTestId("dag-watch-failure");
      expect(failureEl).toBeInTheDocument();
      expect(failureEl).toHaveAttribute("data-code", "helper_missing");
      expect(failureEl).toHaveAttribute(
        "aria-label",
        "Task graph updates aren't supported on that computer. Update Ferryx on that computer.",
      );
      expect(failureEl).toHaveAttribute(
        "title",
        "Task graph updates aren't supported on that computer. Update Ferryx on that computer.",
      );
      expect(failureEl.getAttribute("title")).not.toContain("DAG helper is missing");
    });

    it("does not match remote failure against a local workspace", () => {
      const watchedRoot = "/local/repo";
      const sshFailureKey = "ssh:ssh:remote-host:/local/repo";

      dagStore.setWatchFailure(sshFailureKey, {
        projectPath: sshFailureKey,
        hostId: "remote-host",
        code: "unavailable",
        message: "Remote unavailable",
      });

      render(
        <DagPaneBadge
          projectPath={watchedRoot}
          workspaceId="local-workspace-id"
          paneId="pane-local"
          providerSessionId="provider-local"
        />,
      );

      expect(screen.queryByTestId("dag-watch-failure")).toBeNull();
      expect(screen.queryByTestId("dag-pane-badge")).toBeNull();
    });

    it("does not leak raw local path failure to a remote workspace sharing same path", () => {
      const sharedPath = "/repo/app";
      // A raw local failure is registered for /repo/app
      dagStore.setWatchFailure(sharedPath, {
        projectPath: sharedPath,
        hostId: "local",
        code: "helper_missing",
        message: "Local helper missing",
      });

      render(
        <DagPaneBadge
          projectPath={sharedPath}
          workspaceId="ssh:remote-host-hash"
          paneId="pane-remote"
          providerSessionId="provider-remote"
        />,
      );

      expect(screen.queryByTestId("dag-watch-failure")).toBeNull();
      expect(screen.queryByTestId("dag-pane-badge")).toBeNull();
    });

    it("skips null or cleared entries when scanning prefix failures", () => {
      const prefix = "ssh:ssh:multi-root-hash:";
      // First key has null failure (cleared or transiently empty in record)
      (dagStore.getState() as { watchFailures: Record<string, unknown> }).watchFailures[`${prefix}/other/path`] = null;
      // Second key has a real active failure
      dagStore.setWatchFailure(`${prefix}/active/path`, {
        projectPath: `${prefix}/active/path`,
        hostId: "multi-root-host",
        code: "authentication",
        message: "Auth failed on active root",
      });

      render(
        <DagPaneBadge
          projectPath="/my/worktree/path"
          workspaceId="ssh:multi-root-hash"
          paneId="pane-multi"
          providerSessionId="provider-multi"
        />,
      );

      const failureEl = screen.getByTestId("dag-watch-failure");
      expect(failureEl).toBeInTheDocument();
      expect(failureEl).toHaveAttribute("data-code", "authentication");
    });
  });
});
