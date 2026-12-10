import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { TerminalSession } from "../lib/types";
import { TerminalPane } from "./TerminalPane";

vi.mock("./NativeTerminalPane", () => ({ NativeTerminalPane: () => <div data-testid="native-terminal" /> }));
vi.mock("./dag/DagPaneBadge", () => ({ DagPaneBadge: () => null }));

function session(overrides: Partial<TerminalSession> = {}): TerminalSession {
  return {
    id: "pane",
    workspaceId: "app",
    cwd: "/repos/app/.ferryx-worktrees/app/feat",
    worktree: { wsId: "app", slug: "feat" },
    backendSessionId: "pty-1",
    lifecycle: "working",
    ...overrides,
  } as TerminalSession;
}

afterEach(cleanup);

describe("TerminalPane worktree setup note", () => {
  it("shows the setup command on the pane that runs it until dismissed", () => {
    render(<TerminalPane session={session({ setupCommand: "bun install" })} active />);
    const note = screen.getByTestId("worktree-setup-note");
    expect(note.textContent).toContain("bun install");
    fireEvent.click(screen.getByRole("button", { name: "Dismiss" }));
    expect(screen.queryByTestId("worktree-setup-note")).toBeNull();
  });

  it("shows no note on a pane without a setup command", () => {
    render(<TerminalPane session={session()} active />);
    expect(screen.queryByTestId("worktree-setup-note")).toBeNull();
  });
});
