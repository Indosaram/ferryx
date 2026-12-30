import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import { RemoteWorktreeDeleteSheet, type WorktreeDeleteTarget } from "./RemoteWorktreeDeleteSheet";

const TARGET: WorktreeDeleteTarget = {
  machineId: "m1",
  workspaceId: "ws-1",
  wsId: "ws-1",
  slug: "feat-x",
  label: "feat-x",
};

describe("RemoteWorktreeDeleteSheet", () => {
  afterEach(cleanup);

  it("requires explicit archive confirmation for dirty worktree when retireCapable is true", async () => {
    const calls: Array<{ path: string; method: string; body?: string }> = [];
    const send = vi.fn(async (_machineId: string | null, path: string, init: { method: "GET" | "DELETE"; body?: string }) => {
      calls.push({ path, method: init.method, body: init.body });
      if (init.method === "GET") {
        return {
          status: 200,
          body: JSON.stringify({
            revision: 7,
            dirtyCount: 2,
            liveSessionIds: [],
            branchDeletion: { merged: true },
          }),
        };
      }
      return {
        status: 200,
        body: JSON.stringify({
          receipt: { id: "rcpt-1", tier: "Archive", autoPurgeAtMs: null },
        }),
      };
    });
    const onDeleted = vi.fn();

    render(
      <RemoteWorktreeDeleteSheet
        target={TARGET}
        send={send}
        retireCapable={true}
        onClose={vi.fn()}
        onDeleted={onDeleted}
      />,
    );

    const confirmBtn = await screen.findByTestId("delete-worktree-confirm");
    await waitFor(() => expect((confirmBtn as HTMLButtonElement).disabled).toBe(false));

    // First click opens explicit archive confirmation without sending DELETE.
    fireEvent.click(confirmBtn);
    expect(await screen.findByTestId("delete-worktree-archive-confirm")).toBeTruthy();
    expect(calls.filter((c) => c.method === "DELETE")).toHaveLength(0);

    // Second click sends DELETE with destructive: true and deleteBranch: true.
    fireEvent.click(confirmBtn);
    await waitFor(() => expect(onDeleted).toHaveBeenCalledTimes(1));
    const deleteCall = calls.find((c) => c.method === "DELETE");
    expect(deleteCall).toBeTruthy();
    const payload = JSON.parse(deleteCall!.body!) as { deleteBranch: boolean; destructive?: boolean };
    expect(payload.deleteBranch).toBe(true);
    expect(payload.destructive).toBe(true);
    expect(onDeleted).toHaveBeenCalledWith(TARGET, null, { id: "rcpt-1", tier: "Archive", autoPurgeAtMs: null });
  });

  it("blocks dirty worktree on old hosts when retireCapable is false", async () => {
    const send = vi.fn(async () => ({
      status: 200,
      body: JSON.stringify({
        revision: 3,
        dirtyCount: 1,
        liveSessionIds: [],
        branchDeletion: { merged: true },
      }),
    }));

    render(
      <RemoteWorktreeDeleteSheet
        target={TARGET}
        send={send}
        retireCapable={false}
        onClose={vi.fn()}
        onDeleted={vi.fn()}
      />,
    );

    await screen.findByTestId("delete-worktree-dirty");
    const confirmBtn = screen.getByTestId("delete-worktree-confirm") as HTMLButtonElement;
    expect(confirmBtn.disabled).toBe(true);
  });
});

describe("RemoteWorktreeDeleteSheet for an SSH worktree", () => {
  afterEach(cleanup);

  it("discards a dirty checkout only after a second confirmation, naming no path", async () => {
    const calls: Array<{ path: string; method: string; body?: string }> = [];
    const send = vi.fn(async (_machineId: string | null, path: string, init: { method: "GET" | "DELETE"; body?: string }) => {
      calls.push({ path, method: init.method, body: init.body });
      return init.method === "GET"
        ? { status: 200, body: JSON.stringify({ dirtyCount: 1, liveSessionIds: ["pane-1", "pane-2"], branchDeletion: { merged: true } }) }
        : { status: 204, body: "" };
    });
    const onDeleted = vi.fn();
    const target = { ...TARGET, workspaceId: "ssh:abc", wsId: "ssh-abc" };

    render(<RemoteWorktreeDeleteSheet target={target} send={send} sshPanesCapable onClose={vi.fn()} onDeleted={onDeleted} />);

    const confirm = await screen.findByTestId("delete-worktree-confirm");
    await waitFor(() => expect((confirm as HTMLButtonElement).disabled).toBe(false));
    expect(calls[0].path.startsWith("/api/v1/workspace/ssh-worktrees/status?")).toBe(true);
    fireEvent.click(confirm);
    expect(calls.filter((call) => call.method === "DELETE")).toHaveLength(0);
    fireEvent.click(confirm);
    await waitFor(() => expect(onDeleted).toHaveBeenCalledTimes(1));
    const removal = calls.find((call) => call.method === "DELETE");
    expect(removal?.path).toBe("/api/v1/workspace/ssh-worktrees");
    expect(JSON.parse(removal?.body ?? "null")).toEqual({ workspaceId: "ssh:abc", wsId: "ssh-abc", slug: "feat-x", destructive: true, sessionIds: ["pane-1", "pane-2"] });
  });

  it("sends an older computer only the SSH delete fields it accepts", async () => {
    const bodies: string[] = [];
    // What v2026.1229.1 answers: it names no terminals and ends none.
    const send = vi.fn(async (_machineId: string | null, _path: string, init: { method: "GET" | "DELETE"; body?: string }) => {
      if (init.body) bodies.push(init.body);
      return init.method === "GET"
        ? { status: 200, body: JSON.stringify({ dirtyCount: 0, liveSessionIds: [], branchDeletion: { merged: true } }) }
        : { status: 204, body: "" };
    });
    const onDeleted = vi.fn();
    render(<RemoteWorktreeDeleteSheet target={{ ...TARGET, workspaceId: "ssh:abc", wsId: "ssh-abc" }} send={send} onClose={vi.fn()} onDeleted={onDeleted} />);

    const confirm = await screen.findByTestId("delete-worktree-confirm");
    await waitFor(() => expect((confirm as HTMLButtonElement).disabled).toBe(false));
    expect(screen.queryByTestId("delete-worktree-live")).toBeNull();
    fireEvent.click(confirm);

    await waitFor(() => expect(onDeleted).toHaveBeenCalledTimes(1));
    expect(bodies.map((body) => JSON.parse(body) as unknown)).toEqual([
      { workspaceId: "ssh:abc", wsId: "ssh-abc", slug: "feat-x", destructive: false },
    ]);
  });

  it("names the terminals a delete ends and a lock held elsewhere", async () => {
    const send = vi.fn(async (_machineId: string | null, _path: string, init: { method: "GET" | "DELETE"; body?: string }) => init.method === "GET"
      ? { status: 200, body: JSON.stringify({ dirtyCount: 0, liveSessionIds: ["pane-1"], branchDeletion: { merged: true } }) }
      : { status: 409, body: JSON.stringify({ error: { code: "WORKTREE_BUSY" } }) });
    const onDeleted = vi.fn();
    render(<RemoteWorktreeDeleteSheet target={{ ...TARGET, workspaceId: "ssh:abc", wsId: "ssh-abc" }} send={send} onClose={vi.fn()} onDeleted={onDeleted} />);

    expect((await screen.findByTestId("delete-worktree-live")).textContent).toContain("Deleting it ends them");
    fireEvent.click(screen.getByTestId("delete-worktree-confirm"));
    expect((await screen.findByRole("alert")).textContent).toContain("another computer or window");
    expect(onDeleted).not.toHaveBeenCalled();
  });

  it.each([
    [["pane-2"], "1 of them is in use on another device."],
    [undefined, null],
  ])("names the terminals another device uses only when the computer says so (%j)", async (elsewhereSessionIds, notice) => {
    const send = vi.fn(async () => ({
      status: 200, body: JSON.stringify({ dirtyCount: 0, liveSessionIds: ["pane-1", "pane-2"], elsewhereSessionIds, branchDeletion: { merged: true } }) }));
    render(<RemoteWorktreeDeleteSheet target={{ ...TARGET, workspaceId: "ssh:abc", wsId: "ssh-abc" }} send={send} onClose={vi.fn()} onDeleted={vi.fn()} />);

    const text = (await screen.findByTestId("delete-worktree-live")).textContent;
    expect(text).toContain("2 terminals are still open");
    if (notice) expect(text).toContain(notice);
    else expect(text).not.toContain("another device");
  });

  it("says why it cannot delete when a terminal's folder is unknown", async () => {
    const send = vi.fn(async (_machineId: string | null, _path: string, _init: { method: "GET" | "DELETE" }) => (
      { status: 409, body: JSON.stringify({ error: { code: "WORKTREE_PANES_UNKNOWN" } }) }));
    render(<RemoteWorktreeDeleteSheet target={{ ...TARGET, workspaceId: "ssh:abc", wsId: "ssh-abc" }} send={send} onClose={vi.fn()} onDeleted={vi.fn()} />);

    expect((await screen.findByRole("alert")).textContent).toContain("nothing was closed or deleted");
    expect((screen.getByTestId("delete-worktree-confirm") as HTMLButtonElement).disabled).toBe(true);
  });

  it("says the supervisor's work runs there and never sends the delete", async () => {
    const send = vi.fn(async (_machineId: string | null, _path: string, init: { method: "GET" | "DELETE"; body?: string }) => (
      init.method === "GET"
        ? { status: 200, body: JSON.stringify({ revision: 1, dirtyCount: 0, liveSessionIds: [], supervisorWork: true, branchDeletion: { merged: true } }) }
        : { status: 200, body: "{}" }
    ));
    render(
      <RemoteWorktreeDeleteSheet
        target={TARGET}
        send={send}
        retireCapable={true}
        onClose={vi.fn()}
        onDeleted={vi.fn()}
      />,
    );

    expect(await screen.findByTestId("delete-worktree-supervisor-work")).toBeInTheDocument();
    const confirm = screen.getByTestId("delete-worktree-confirm") as HTMLButtonElement;
    await waitFor(() => expect(send).toHaveBeenCalled());
    expect(confirm.disabled).toBe(true);
    fireEvent.click(confirm);
    expect(send.mock.calls.some(([, , init]) => init.method === "DELETE")).toBe(false);
  });
});
