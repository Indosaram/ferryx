import { act, cleanup, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import type { ChangesPanelProps, TurnDiffSource } from "./ChangesPanel";

vi.mock("./ChangesPanel", async (importOriginal) => ({
  ...(await importOriginal<typeof import("./ChangesPanel")>()),
  ChangesPanel: (props: ChangesPanelProps) => (
    <output data-testid="changes-panel" data-active={String(props.active)} data-turns={JSON.stringify(props.turnSources ?? null)} />
  ),
}));

const { ChangesPaneContent } = await import("./TerminalSplitView");

afterEach(cleanup);

const SOURCES: TurnDiffSource[] = [
  { label: "Terminal", availability: { state: "available", turns: [{ turnId: "t1", beforeTreeOid: "a", afterTreeOid: "b", capturedAtMs: 1 }] } },
];

async function flushMicrotasks() {
  for (let turn = 0; turn < 10; turn += 1) await Promise.resolve();
}

describe("ChangesPaneContent", () => {
  it("reads the worktree's turn sources and hands them to the Changes panel", async () => {
    const load = vi.fn(async () => SOURCES);
    await act(async () => {
      render(<ChangesPaneContent workspaceId="ws" worktree={null} worktreePath="/repo/wt" active loadTurnSources={load} />);
      await flushMicrotasks();
    });

    expect(load).toHaveBeenCalledWith("/repo/wt", null);
    expect(screen.getByTestId("changes-panel").dataset.turns).toBe(JSON.stringify(SOURCES));
  });

  it("falls back to no sources when the read fails and does not read while hidden", async () => {
    const failing = vi.fn(async () => {
      throw new Error("command cmd_worktree_turn_sources not found");
    });
    const { rerender } = render(
      <ChangesPaneContent workspaceId="ws" worktree={null} worktreePath="/repo/wt" active={false} loadTurnSources={failing} />,
    );
    expect(failing).not.toHaveBeenCalled();

    await act(async () => {
      rerender(<ChangesPaneContent workspaceId="ws" worktree={null} worktreePath="/repo/wt" active loadTurnSources={failing} />);
      await flushMicrotasks();
    });
    expect(failing).toHaveBeenCalledTimes(1);
    expect(screen.getByTestId("changes-panel").dataset.turns).toBe("[]");
  });
});
