import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import { ContextMenuHost } from "../components/ui/ContextMenuHost";
import { RemoteSidebar } from "./RemoteSidebar";
import { sidebarModelFixture } from "./remoteSidebarTestUtils";
import type { RemoteSidebarSection } from "./useRemoteSidebarModel";
import { useRemoteWorktreeActions, type RemoteWorktreeSend } from "./useRemoteWorktreeActions";

const SECTION: RemoteSidebarSection = {
  machineId: "m1",
  platform: "unknown",
  label: "m1",
  state: "ok",
  model: sidebarModelFixture([{ workspaceId: "ws-ferryx", slug: null, label: "ferryx", projectLabel: "ferryx" }]),
  signals: {},
  error: null,
};

function mount(layout: "phone" | "wide") {
  const calls: Array<{ method: string; path: string; body?: string }> = [];
  const send: RemoteWorktreeSend = async (_machineId, path, init) => {
    calls.push({ method: init.method, path, body: init.body });
    if (path === "/api/v1/capabilities") return { status: 200, body: JSON.stringify({ capabilities: ["machineWorkspaceV1"] }) };
    if (init.method === "GET") return { status: 200, body: JSON.stringify({ revision: "3" }) };
    return { status: 204, body: "" };
  };
  const onChanged = vi.fn();
  function Screen() {
    const parity = useRemoteWorktreeActions({ sections: [SECTION], send, onChanged, onAddWorktree: vi.fn() });
    return (
      <>
        <RemoteSidebar
          sections={parity.sections}
          density={layout === "phone" ? "touch" : "compact"}
          groupedTouch={layout === "phone"}
          pending={null}
          onSelect={() => undefined}
          view="worktrees"
          worktreeActions={parity.actions}
        />
        {parity.element}
        <ContextMenuHost />
      </>
    );
  }
  render(<Screen />);
  return { calls, onChanged };
}

describe.each(["phone", "wide"] as const)("project menu in the %s layout", (layout) => {
  afterEach(() => {
    cleanup();
    sessionStorage.clear();
  });

  it("removes the project only after confirmation and never asks to delete files", async () => {
    const { calls, onChanged } = mount(layout);
    await waitFor(() => expect(calls.some((call) => call.path === "/api/v1/capabilities")).toBe(true));
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: /^(Project|More) actions for ferryx$/ }));
    });
    if (layout === "phone") {
      const sheet = await screen.findByTestId("remote-project-actions-sheet");
      fireEvent.click(within(sheet).getByTestId("remote-project-action-remove"));
    } else {
      fireEvent.click(await screen.findByRole("menuitem", { name: "Remove Project" }));
    }
    const confirm = await screen.findByTestId("remove-project-confirm");
    expect(calls.filter((call) => call.method === "DELETE")).toHaveLength(0);

    await act(async () => {
      fireEvent.click(confirm);
    });

    await waitFor(() => expect(onChanged).toHaveBeenCalledWith("m1"));
    const removals = calls.filter((call) => call.method === "DELETE");
    expect(removals.map((call) => call.path)).toEqual(["/api/v1/workspace/projects/ws-ferryx"]);
    expect(Object.keys(JSON.parse(removals[0].body ?? "null") as object).sort()).toEqual(["expectedRevision", "requestId"]);
    expect(calls.some((call) => call.path.includes("worktrees"))).toBe(false);
  });
});
