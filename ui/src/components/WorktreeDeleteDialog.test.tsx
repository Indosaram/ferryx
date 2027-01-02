import "./worktree-disk-test-dom";
import "@testing-library/jest-dom/vitest";
import { clearMocks, mockIPC } from "@tauri-apps/api/mocks";
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import type { BranchDeletionPreview, Worktree } from "../lib/types";
import { createRemoteWorktreeDeleteServices } from "../lib/remoteProject";
import { WorktreeDeleteDialog, type WorktreeDeleteServices } from "./WorktreeDeleteDialog";

const native = {
  previewWorktreeDelete: vi.fn(),
  previewRemoteWorktreeDelete: vi.fn(),
  deleteWorktree: vi.fn(),
  deleteWorktreeDestructive: vi.fn(),
  deleteRemoteWorktree: vi.fn(),
};

const worktree: Worktree = {
  path: "/repo/feature",
  head: "abc123",
  branch: "refs/heads/orca/ws-main/feature",
  bare: false,
  detached: false,
  locked: null,
  prunable: null,
};

const sshWorktree: Worktree = {
  path: "/srv/repo/.orca-worktrees/wt-feat-remote",
  head: "abc1234",
  branch: "refs/heads/orca/ssh-123456/feat-remote",
  bare: false,
  detached: false,
  locked: null,
  prunable: null,
  workspaceId: "ssh:host-1",
};

const preview: BranchDeletionPreview = {
  branch: "orca/ws-main/feature",
  head: "abc123def456",
  upstream: "origin/orca/ws-main/feature",
  merged: false,
  ahead: 2,
  behind: 1,
  dirtyState: { isDirty: false, files: [] },
  missing: false,
};

function createServices(overrides: Partial<WorktreeDeleteServices> = {}): WorktreeDeleteServices {
  return {
    previewDelete: vi.fn(async () => preview),
    deleteSafe: vi.fn(async () => undefined),
    deleteDestructive: vi.fn(async () => undefined),
    ...overrides,
  };
}

beforeEach(() => {
  (window as any).isTauri = true;
  native.previewWorktreeDelete.mockReset();
  native.previewRemoteWorktreeDelete.mockReset();
  native.deleteWorktree.mockReset();
  native.deleteWorktreeDestructive.mockReset();
  native.deleteRemoteWorktree.mockReset();
  native.previewWorktreeDelete.mockResolvedValue(preview);
  native.previewRemoteWorktreeDelete.mockResolvedValue({ ...preview, branch: "orca/ssh-123456/feat-remote" });
  native.deleteWorktree.mockResolvedValue(undefined);
  native.deleteWorktreeDestructive.mockResolvedValue(undefined);
  native.deleteRemoteWorktree.mockResolvedValue(undefined);
  // Intercept only IPC: default services and native request routing stay real,
  // with no module mocks that could leak into the disk/lifecycle suites in Bun.
  mockIPC((command, args) => {
    if (command === "cmd_ssh_preview_remote_worktree_delete") {
      return native.previewRemoteWorktreeDelete(args);
    }
    if (command === "cmd_ssh_delete_remote_worktree") {
      return native.deleteRemoteWorktree(args);
    }
    if (!args || !("request" in args)) throw new Error(`Missing IPC request: ${command}`);
    switch (command) {
      case "cmd_worktree_delete_preview": return native.previewWorktreeDelete(args?.request);
      case "cmd_worktree_delete": return native.deleteWorktree(args?.request);
      case "cmd_worktree_delete_destructive": return native.deleteWorktreeDestructive(args?.request);
      default: throw new Error(`Unexpected IPC command: ${command}`);
    }
  });
});
afterEach(() => {
  vi.useRealTimers();
  delete (window as any).isTauri;
  cleanup();
  clearMocks();
});

describe("WorktreeDeleteDialog", () => {
  it("restores the exact retirement receipt returned by the service", async () => {
    const restoreRetired = vi.fn(async () => undefined);
    const services = {
      ...createServices(),
      deleteSafe: vi.fn(async () => ({ id: "retired-1", tier: "Trash" as const, autoPurgeAtMs: 100 })),
      restoreRetired,
    };
    const onClose = vi.fn();
    await act(async () => { render(<WorktreeDeleteDialog worktree={worktree} services={services} onClose={onClose} onDeleted={vi.fn()} />); });
    await act(async () => { fireEvent.click(screen.getByRole("button", { name: "Delete worktree and branch" })); });
    expect(onClose).not.toHaveBeenCalled();
    await act(async () => { fireEvent.click(screen.getByRole("button", { name: "Restore worktree" })); });
    expect(restoreRetired).toHaveBeenCalledWith("retired-1");
    expect(onClose).toHaveBeenCalledOnce();
  });

  it("gates destructive deletion after preview rejection", async () => {
    const services = createServices({ previewDelete: vi.fn(async () => { throw { code: "GIT_ERROR", message: "preview unavailable" }; }) });
    await act(async () => {
    await act(async () => {
      render(<WorktreeDeleteDialog worktree={worktree} services={services} initialDirty onClose={vi.fn()} onDeleted={vi.fn()} />);
    });
    });
    for (const button of screen.getAllByRole("button").filter((b) => /^(Delete|Archive)/.test(b.textContent ?? ""))) {
      expect(button).toBeDisabled();
    await act(async () => { fireEvent.click(button); });
    }
    expect(services.deleteDestructive).not.toHaveBeenCalled();
  });

  it("uses fresh dirty and unmerged preview instead of cached clean props", async () => {
    const services = createServices({ previewDelete: vi.fn(async () => ({ ...preview, dirtyState: { isDirty: true, files: [{ statusCode: "??", path: "fresh.txt" }] } })) });
    await act(async () => { render(<WorktreeDeleteDialog worktree={worktree} services={services} dirtyFiles={[{ statusCode: " M", path: "stale.txt" }]} onClose={vi.fn()} onDeleted={vi.fn()} />); });
    expect(screen.getByTestId("dirty-file-preview")).toHaveTextContent("fresh.txt");
    expect(screen.getByTestId("dirty-file-preview")).not.toHaveTextContent("stale.txt");
    expect(screen.getByRole("button", { name: "Archive worktree and changes" })).toBeEnabled();
  });

  it("invalidates preview and refreshes current losses when safe deletion discovers new changes", async () => {
    let resolveRefresh!: (value: typeof preview) => void;
    const refreshed = new Promise<typeof preview>((resolve) => { resolveRefresh = resolve; });
    const services = createServices({
      previewDelete: vi.fn().mockResolvedValueOnce(preview).mockReturnValueOnce(refreshed),
      deleteSafe: vi.fn(async () => { throw { code: "UNMERGED_BRANCH", message: "changed" }; }),
    });
    await act(async () => { render(<WorktreeDeleteDialog worktree={worktree} services={services} onClose={vi.fn()} onDeleted={vi.fn()} />); });
    await act(async () => { fireEvent.click(screen.getByRole("button", { name: "Delete worktree and branch" })); });
    expect(services.previewDelete).toHaveBeenCalledTimes(2);
    expect(screen.getByRole("button", { name: "Archive unmerged worktree" })).toBeDisabled();
    await act(async () => { resolveRefresh({ ...preview, dirtyState: { isDirty: true, files: [{ statusCode: "??", path: "new-loss.txt" }] } } as typeof preview); await refreshed; });
    expect(screen.getByTestId("dirty-file-preview")).toHaveTextContent("new-loss.txt");
  });
  it("says the supervisor's work still runs there when the daemon refuses the delete for it", async () => {
    const services = createServices({
      deleteSafe: vi.fn(async () => { throw { code: "WORKTREE_SUPERVISOR_WORK", message: "busy" }; }),
    });
    const onDeleted = vi.fn();
    await act(async () => { render(<WorktreeDeleteDialog worktree={worktree} services={services} onClose={vi.fn()} onDeleted={onDeleted} />); });
    await act(async () => { fireEvent.click(screen.getByRole("button", { name: "Delete worktree and branch" })); });
    expect(screen.getByTestId("worktree-delete-supervisor-work")).toBeInTheDocument();
    expect(onDeleted).not.toHaveBeenCalled();
  });

  it("shows branch safety metadata before safe deletion", async () => {
    const services = createServices();
    const onDeleted = vi.fn();
    await act(async () => {
    render(<WorktreeDeleteDialog worktree={worktree} services={services} onClose={vi.fn()} onDeleted={onDeleted} />);
    });

    expect(screen.getByText("orca/ws-main/feature")).toBeInTheDocument();
    expect(screen.getByText("abc123def456")).toBeInTheDocument();
    expect(screen.getByText("origin/orca/ws-main/feature")).toBeInTheDocument();
    expect(screen.getByText(/not merged/i)).toBeInTheDocument();
    expect(screen.getByText(/2 ahead/i)).toBeInTheDocument();
    expect(screen.getByText(/1 behind/i)).toBeInTheDocument();
    expect(screen.getByTestId("worktree-delete-divergence")).toHaveAttribute("data-state", "upstream");

    await act(async () => { fireEvent.click(screen.getByRole("button", { name: "Delete worktree and branch" })); });
    expect(services.deleteSafe).toHaveBeenCalledWith(worktree);
    expect(onDeleted).toHaveBeenCalledOnce();
  });

  it("contains an absolute hyphenated path and shows an explicit no-upstream divergence state", async () => {
    const selectedWorktree = { ...worktree, path: "/repo/worktrees/orca-ws-main/task-ipc-branch" };
    const services = createServices({
      previewDelete: vi.fn(async () => ({ ...preview, upstream: null, ahead: null, behind: null })),
    });
    await act(async () => {
    render(<WorktreeDeleteDialog worktree={selectedWorktree} services={services} onClose={vi.fn()} onDeleted={vi.fn()} />);
    });

    const path = screen.getByTestId("worktree-delete-path");
    expect(path).toHaveTextContent(selectedWorktree.path);
    expect(path).toHaveClass("break-all");
    expect(screen.queryByText(/\? ahead · \? behind/)).not.toBeInTheDocument();
    const divergence = screen.getByTestId("worktree-delete-divergence");
    expect(divergence).toHaveAttribute("data-state", "no-upstream");
    expect(divergence).toHaveTextContent("No upstream");
  });

  it("scopes native preview and safe deletion to the selected registered workspace", async () => {
    await act(async () => {
    render(
      <WorktreeDeleteDialog
        {...({ workspaceId: "project-a", worktree, onClose: vi.fn(), onDeleted: vi.fn() } as any)}
      />,
    );
    });

    screen.getByText("orca/ws-main/feature");
    expect(native.previewWorktreeDelete).toHaveBeenCalledWith({
      workspaceId: "project-a",
      worktree: { wsId: "ws-main", slug: "feature" },
    });
    // A local workspace must never route its preview through the SSH command.
    expect(native.previewRemoteWorktreeDelete).not.toHaveBeenCalled();

    await act(async () => { fireEvent.click(screen.getByRole("button", { name: "Delete worktree and branch" })); });
    expect(native.deleteWorktree).toHaveBeenCalledWith({
      workspaceId: "project-a",
      worktree: { wsId: "ws-main", slug: "feature" },
      deleteBranch: true,
    });
  });

  it("offers destructive deletion only for the UNMERGED_BRANCH error code", async () => {
    const services = createServices({
      deleteSafe: vi.fn(async () => {
        throw { code: "UNMERGED_BRANCH", message: "opaque backend wording", details: {} };
      }),
    });
    await act(async () => {
    render(<WorktreeDeleteDialog worktree={worktree} services={services} onClose={vi.fn()} onDeleted={vi.fn()} />);
    });

    screen.getByText("orca/ws-main/feature");
    await act(async () => { fireEvent.click(screen.getByRole("button", { name: "Delete worktree and branch" })); });
    expect(screen.getByRole("button", { name: "Archive unmerged worktree" })).toBeInTheDocument();

    await act(async () => { fireEvent.click(screen.getByRole("button", { name: "Archive unmerged worktree" })); });
    expect(services.deleteDestructive).toHaveBeenCalledWith(worktree);
  });

  it("offers destructive deletion for the DIRTY_WORKTREE error code", async () => {
    const services = createServices({
      deleteSafe: vi.fn(async () => {
        throw { code: "DIRTY_WORKTREE", message: "uncommitted changes", details: {} };
      }),
    });
    await act(async () => {
    render(<WorktreeDeleteDialog worktree={worktree} services={services} onClose={vi.fn()} onDeleted={vi.fn()} />);
    });

    screen.getByText("orca/ws-main/feature");
    await act(async () => { fireEvent.click(screen.getByRole("button", { name: "Delete worktree and branch" })); });
    expect(screen.getByRole("button", { name: "Archive worktree and changes" })).toBeInTheDocument();

    await act(async () => { fireEvent.click(screen.getByRole("button", { name: "Archive worktree and changes" })); });
    expect(services.deleteDestructive).toHaveBeenCalledWith(worktree);
  });

  it("names the files a destructive deletion will discard, with a count and a truncated remainder", async () => {
    // The scope document requires the preview to show the file list AND the count before an
    // irreversible delete: showing only "has uncommitted changes" does not tell the user what
    // they are about to lose.
    const dirtyFiles = [
      { statusCode: " M", path: "src/main.rs" },
      { statusCode: "??", path: "notes/scratch.md" },
      ...Array.from({ length: 9 }, (_, i) => ({ statusCode: " M", path: `src/generated/file-${i}.ts` })),
    ];
    const services = createServices({
      previewDelete: vi.fn().mockResolvedValueOnce(preview).mockResolvedValueOnce({ ...preview, dirtyState: { isDirty: true, files: dirtyFiles } }),
      deleteSafe: vi.fn(async () => {
        throw { code: "DIRTY_WORKTREE", message: "uncommitted changes", details: {} };
      }),
    });
    await act(async () => {
    render(
      <WorktreeDeleteDialog
        worktree={worktree}
        services={services}
        dirtyFiles={dirtyFiles}
        onClose={vi.fn()}
        onDeleted={vi.fn()}
      />,
    );
    });

    screen.getByText("orca/ws-main/feature");
    await act(async () => { fireEvent.click(screen.getByRole("button", { name: "Delete worktree and branch" })); });

    const listing = screen.getByTestId("dirty-file-preview");
    expect(listing).toHaveTextContent("11 files will be archived");
    // Specific paths, not a generic phrase.
    expect(listing).toHaveTextContent("src/main.rs");
    expect(listing).toHaveTextContent("notes/scratch.md");
    // Bounded so a large dirty worktree cannot push the confirm button off-screen.
    expect(listing).toHaveTextContent("and 3 more");
    expect(listing.querySelectorAll("li")).toHaveLength(8);
  });

  it("omits the file listing when no dirty files were supplied", async () => {
    const services = createServices({
      deleteSafe: vi.fn(async () => {
        throw { code: "DIRTY_WORKTREE", message: "uncommitted changes", details: {} };
      }),
    });
    await act(async () => {
    render(<WorktreeDeleteDialog worktree={worktree} services={services} onClose={vi.fn()} onDeleted={vi.fn()} />);
    });

    screen.getByText("orca/ws-main/feature");
    await act(async () => { fireEvent.click(screen.getByRole("button", { name: "Delete worktree and branch" })); });

    // The destructive path must still be offered; only the listing is absent.
    expect(
      screen.getByRole("button", { name: "Archive worktree and changes" }),
    ).toBeInTheDocument();
    expect(screen.queryByTestId("dirty-file-preview")).not.toBeInTheDocument();
  });

  it("does not infer destructive deletion from an error message", async () => {
    const services = createServices({
      deleteSafe: vi.fn(async () => {
        throw { code: "GIT_ERROR", message: "unmerged branch text must not drive UI", details: {} };
      }),
    });
    await act(async () => {
    render(<WorktreeDeleteDialog worktree={worktree} services={services} onClose={vi.fn()} onDeleted={vi.fn()} />);
    });

    screen.getByText("orca/ws-main/feature");
    await act(async () => { fireEvent.click(screen.getByRole("button", { name: "Delete worktree and branch" })); });
    expect(screen.getByRole("alert")).toHaveTextContent("Couldn't delete this worktree.");
    expect(screen.getByTestId("error-detail")).toHaveTextContent("GIT_ERROR");
    expect(screen.queryByRole("button", { name: "Archive unmerged worktree" })).not.toBeInTheDocument();
  });

  it.each([
    ["ends its panes and deletes", true, false, 1, 2],
    ["keeps the panes under a user's lock", false, false, 0, 1],
    ["keeps the panes of a dirty checkout", true, true, 0, 1],
  ])("SSH worktree lock: %s", async (_name, sessionHeld, isDirty, ended, attempts) => {
    native.deleteRemoteWorktree.mockRejectedValueOnce({ code: "WORKTREE_LOCKED", message: "locked", details: { sessionHeld } });
    native.previewRemoteWorktreeDelete.mockResolvedValue({ ...preview, dirtyState: { ...preview.dirtyState, isDirty } });
    const endPanes = vi.fn(async () => true);
    const removal = createRemoteWorktreeDeleteServices("ssh:host-1", endPanes).deleteSafe(worktree);
    if (ended) await removal;
    else await expect(removal).rejects.toMatchObject({ code: isDirty ? "DIRTY_WORKTREE" : "WORKTREE_LOCKED" });
    expect(endPanes).toHaveBeenCalledTimes(ended);
    expect(native.deleteRemoteWorktree).toHaveBeenCalledTimes(attempts);
  });

  it("says before the confirmation what deleting an SSH worktree may end here", async () => {
    await act(async () => {
      render(
        <WorktreeDeleteDialog
          workspaceId="ssh:host-1"
          worktree={worktree}
          endPanes={vi.fn(async () => true)}
          openPanes={{ terminals: 2, agents: 1, elsewhere: 0 }}
          onClose={vi.fn()}
          onDeleted={vi.fn()}
        />,
      );
    });
    expect(screen.getByText("2 running sessions may be terminated if the worktree is still in use.")).toBeInTheDocument();
    expect(screen.getByText("1 running agent may be terminated if the worktree is still in use.")).toBeInTheDocument();
    expect(native.deleteRemoteWorktree).not.toHaveBeenCalled();
  });

  it.each([
    [4, 2, "4 running sessions may be terminated if the worktree is still in use. 2 of them are in use on another device."],
    [1, 1, "1 running session may be terminated if the worktree is still in use. It is in use on another device."],
  ])("names, of %i sessions, the %i in use on another device", async (terminals, elsewhere, text) => {
    await act(async () => {
      render(
        <WorktreeDeleteDialog
          workspaceId="ssh:host-1"
          worktree={worktree}
          endPanes={vi.fn(async () => true)}
          openPanes={{ terminals, agents: 0, elsewhere }}
          onClose={vi.fn()}
          onDeleted={vi.fn()}
        />,
      );
    });
    expect(screen.getByText(text)).toBeInTheDocument();
  });

  it("says another desktop uses an SSH worktree whose lock this one cannot end", async () => {
    native.deleteRemoteWorktree.mockRejectedValueOnce({ code: "WORKTREE_LOCKED", message: "locked", details: { sessionHeld: true, lockHolder: "owner-other" } });
    const endPanes = vi.fn(async () => false);
    const removal = createRemoteWorktreeDeleteServices("ssh:host-1", endPanes).deleteSafe(worktree);
    await expect(removal).rejects.toMatchObject({
      code: "WORKTREE_LOCKED",
      message: expect.stringContaining("Another desktop"),
    });
    expect(endPanes).toHaveBeenCalledWith(worktree, "owner-other");
    expect(native.deleteRemoteWorktree).toHaveBeenCalledTimes(1);
  });

  it("tries again until the owner released the lock of the ended panes", async () => {
    vi.useFakeTimers();
    const locked = { code: "WORKTREE_LOCKED", message: "locked", details: { sessionHeld: true } };
    for (let refusal = 0; refusal < 3; refusal += 1) native.deleteRemoteWorktree.mockRejectedValueOnce(locked);
    const endPanes = vi.fn(async () => true);
    const removal = createRemoteWorktreeDeleteServices("ssh:host-1", endPanes).deleteDestructive(worktree);
    await vi.advanceTimersByTimeAsync(999);
    expect(native.deleteRemoteWorktree).toHaveBeenCalledTimes(3);
    await vi.advanceTimersByTimeAsync(1);
    await removal;
    expect(native.deleteRemoteWorktree).toHaveBeenCalledTimes(4);
    expect(endPanes).toHaveBeenCalledTimes(1);
  });

  it("stops trying when the lock outlives the ended panes", async () => {
    vi.useFakeTimers();
    native.deleteRemoteWorktree.mockRejectedValue({ code: "WORKTREE_LOCKED", message: "locked", details: { sessionHeld: true } });
    const settled = vi.fn();
    void createRemoteWorktreeDeleteServices("ssh:host-1", async () => true).deleteDestructive(worktree).catch(settled);
    await vi.advanceTimersByTimeAsync(4_499);
    expect(settled).not.toHaveBeenCalled();
    await vi.advanceTimersByTimeAsync(1);
    expect(settled).toHaveBeenCalledWith(expect.objectContaining({
      code: "WORKTREE_LOCKED",
      message: expect.stringContaining("Another desktop"),
    }));
    await vi.advanceTimersByTimeAsync(60_000);
    expect(native.deleteRemoteWorktree).toHaveBeenCalledTimes(11);
  });

  it("deletes a remote SSH worktree using cmd_ssh_delete_remote_worktree", async () => {
    const remoteWorktree: Worktree = {
      path: "/srv/repo/.orca-worktrees/wt-feat-remote",
      head: "abc1234",
      branch: "refs/heads/orca/ssh-123456/feat-remote",
      bare: false,
      detached: false,
      locked: null,
      prunable: null,
      workspaceId: "ssh:host-1",
    };
    const onDeleted = vi.fn();
    const onClose = vi.fn();

    await act(async () => {
      render(
        <WorktreeDeleteDialog
          workspaceId="ssh:host-1"
          worktree={remoteWorktree}
          onClose={onClose}
          onDeleted={onDeleted}
        />,
      );
    });

    expect(screen.getByText("orca/ssh-123456/feat-remote")).toBeInTheDocument();
    const deleteBtn = screen.getByRole("button", { name: "Delete remote worktree" });
    expect(deleteBtn).toBeInTheDocument();

    await act(async () => {
      fireEvent.click(deleteBtn);
    });

    expect(native.deleteRemoteWorktree).toHaveBeenCalledWith({
      workspaceId: "ssh:host-1",
      path: "/srv/repo/.orca-worktrees/wt-feat-remote",
      force: false,
    });
    expect(onDeleted).toHaveBeenCalledOnce();
    expect(onClose).toHaveBeenCalledOnce();
  });

  it("offers destructive deletion for remote SSH worktree with force: true", async () => {
    native.deleteRemoteWorktree
      .mockRejectedValueOnce({
        code: "DIRTY_WORKTREE",
        message: "Worktree contains modified or untracked files",
        details: {},
      })
      .mockResolvedValueOnce(undefined);

    const remoteWorktree: Worktree = {
      path: "/srv/repo/.orca-worktrees/wt-feat-remote",
      head: "abc1234",
      branch: "refs/heads/orca/ssh-123456/feat-remote",
      bare: false,
      detached: false,
      locked: null,
      prunable: null,
      workspaceId: "ssh:host-1",
    };
    const onDeleted = vi.fn();
    const onClose = vi.fn();

    await act(async () => {
      render(
        <WorktreeDeleteDialog
          workspaceId="ssh:host-1"
          worktree={remoteWorktree}
          onClose={onClose}
          onDeleted={onDeleted}
        />,
      );
    });

    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Delete remote worktree" }));
    });

    const destructiveBtn = screen.getByRole("button", {
      name: "Delete worktree and discard changes permanently",
    });
    expect(destructiveBtn).toBeInTheDocument();

    await act(async () => {
      fireEvent.click(destructiveBtn);
    });

    expect(native.deleteRemoteWorktree).toHaveBeenLastCalledWith({
      workspaceId: "ssh:host-1",
      path: "/srv/repo/.orca-worktrees/wt-feat-remote",
      force: true,
    });
    expect(onDeleted).toHaveBeenCalledOnce();
  });

  it("fires the delete IPC once for a rapid double-click while the delete is pending", async () => {
    // All three clicks are dispatched inside one act scope while the delete IPC is unresolved.
    // Whatever reaches the handler must collapse to exactly one backend call and one report;
    // the handler's `busy || deletingRef.current` guard is what enforces that when a click
    // arrives before React commits the disabled re-render.
    const pendingDeletes: Array<{ resolve: () => void; reject: (cause: unknown) => void }> = [];
    native.deleteWorktree.mockImplementation(() => new Promise<void>((resolve, reject) => {
      pendingDeletes.push({ resolve, reject });
    }));
    const onDeleted = vi.fn();
    await act(async () => {
      render(<WorktreeDeleteDialog worktree={worktree} onClose={vi.fn()} onDeleted={onDeleted} />);
    });

    const deleteButton = screen.getByRole("button", { name: "Delete worktree and branch" });
    await act(async () => {
      for (let click = 0; click < 3; click++) {
        deleteButton.dispatchEvent(new MouseEvent("click", { bubbles: true }));
      }
    });
    expect(native.deleteWorktree).toHaveBeenCalledTimes(1);
    expect(pendingDeletes).toHaveLength(1);
    expect(onDeleted).not.toHaveBeenCalled();
    expect(deleteButton).toBeDisabled();

    // Settle with a failure so the dialog stays mounted, then prove the guard released: a later
    // deliberate click must reach the backend again rather than staying latched forever.
    await act(async () => {
      pendingDeletes[0]!.reject({ code: "GIT_ERROR", message: "delete failed", details: {} });
    });
    expect(screen.getByRole("alert")).toHaveTextContent("Couldn't delete this worktree.");
    expect(screen.getByTestId("error-detail")).toHaveTextContent("GIT_ERROR");

    await act(async () => { fireEvent.click(deleteButton); });
    expect(native.deleteWorktree).toHaveBeenCalledTimes(2);
    expect(onDeleted).not.toHaveBeenCalled();

    await act(async () => { pendingDeletes[1]!.resolve(); });
    expect(onDeleted).toHaveBeenCalledOnce();
  });

  it("blocks Close, Cancel, backdrop and Escape while deleting and re-enables them once it settles", async () => {
    let failDelete!: (cause: unknown) => void;
    const pendingDelete = new Promise<void>((_resolve, reject) => { failDelete = reject; });
    // Keep the rejection observed so the pending promise never counts as unhandled.
    void pendingDelete.catch(() => undefined);
    const onClose = vi.fn();
    const onDeleted = vi.fn();
    await act(async () => {
      render(<WorktreeDeleteDialog worktree={worktree} onClose={onClose} onDeleted={onDeleted} />);
    });
    native.deleteWorktree.mockReturnValueOnce(pendingDelete);

    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Delete worktree and branch" }));
    });

    // Close and Cancel are disabled outright, so no activation can reach onClose.
    expect(screen.getByRole("button", { name: "Close delete dialog" })).toBeDisabled();
    expect(screen.getByRole("button", { name: "Cancel" })).toBeDisabled();

    // Backdrop click and Escape are refused by the dialog's own guards.
    const backdrop = screen.getByRole("dialog", { name: "Delete worktree" }).parentElement as HTMLElement;
    await act(async () => {
      fireEvent.mouseDown(backdrop);
      fireEvent.keyDown(document.body, { key: "Escape" });
    });
    expect(onClose).not.toHaveBeenCalled();

    // Settle the delete with a failure so the dialog stays mounted for the re-enable check.
    await act(async () => {
      failDelete({ code: "GIT_ERROR", message: "delete failed", details: {} });
      await pendingDelete.catch(() => undefined);
    });
    expect(screen.getByRole("alert")).toHaveTextContent("Couldn't delete this worktree.");
    expect(screen.getByTestId("error-detail")).toHaveTextContent("GIT_ERROR");
    expect(onDeleted).not.toHaveBeenCalled();
    expect(screen.getByRole("button", { name: "Close delete dialog" })).toBeEnabled();
    expect(screen.getByRole("button", { name: "Cancel" })).toBeEnabled();

    await act(async () => { fireEvent.click(screen.getByRole("button", { name: "Close delete dialog" })); });
    expect(onClose).toHaveBeenCalledOnce();
    await act(async () => { fireEvent.mouseDown(backdrop); });
    expect(onClose).toHaveBeenCalledTimes(2);
    await act(async () => { fireEvent.keyDown(document.body, { key: "Escape" }); });
    expect(onClose).toHaveBeenCalledTimes(3);
  });

  it("tells the user how to remove a worktree Ferryx did not create", async () => {
    const unmanaged: Worktree = {
      path: "/repo/feature-x",
      head: "abc123",
      branch: "refs/heads/feature/x",
      bare: false,
      detached: false,
      locked: null,
      prunable: null,
    };

    await act(async () => {
      render(
        <WorktreeDeleteDialog
          worktree={unmanaged}
          onClose={vi.fn()}
          onDeleted={vi.fn()}
        />,
      );
    });

    expect(
      await screen.findByText(/git worktree remove "\/repo\/feature-x"/),
    ).toBeInTheDocument();
    expect(native.previewWorktreeDelete).not.toHaveBeenCalled();
  });

  it("previews an SSH worktree through cmd_ssh_preview_remote_worktree_delete with real dirty and unmerged state", async () => {
    native.previewRemoteWorktreeDelete.mockResolvedValue({
      ...preview,
      branch: "orca/ssh-123456/feat-remote",
      merged: false,
      dirtyState: { isDirty: true, files: [{ statusCode: " M", path: "src/remote.rs" }] },
    });

    await act(async () => {
      render(
        <WorktreeDeleteDialog
          workspaceId="ssh:host-1"
          worktree={sshWorktree}
          onClose={vi.fn()}
          onDeleted={vi.fn()}
        />,
      );
    });

    // The remote host answers, so the dialog never asks the local Git command.
    expect(native.previewRemoteWorktreeDelete).toHaveBeenCalledWith({
      workspaceId: "ssh:host-1",
      path: sshWorktree.path,
    });
    expect(native.previewWorktreeDelete).not.toHaveBeenCalled();
    expect(await screen.findByTestId("dirty-file-preview")).toHaveTextContent("src/remote.rs");
    expect(screen.getByTestId("worktree-delete-merge")).toHaveAttribute("data-merged", "false");
  });

  it("reports unknown remote Git status instead of fabricating a merged preview", async () => {
    native.previewRemoteWorktreeDelete.mockRejectedValue({
      code: "SSH_UNAVAILABLE",
      message: "host is offline",
      details: {},
    });

    await act(async () => {
      render(
        <WorktreeDeleteDialog
          workspaceId="ssh:host-1"
          worktree={sshWorktree}
          onClose={vi.fn()}
          onDeleted={vi.fn()}
        />,
      );
    });

    const notice = await screen.findByTestId("worktree-delete-preview-error");
    expect(notice).toHaveAttribute("data-error-kind", "remote-git-status");
    expect(notice).toHaveTextContent("Couldn't reach the remote computer over SSH.");
    expect(screen.getByTestId("error-detail")).toHaveTextContent("SSH_UNAVAILABLE");
    // No merge row at all: unknown state must not read as clean, let alone merged.
    expect(screen.queryByText("Merge state")).not.toBeInTheDocument();
    expect(screen.queryByText("Merged")).not.toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Delete remote worktree" })).toBeDisabled();
  });

  it("keeps the known dirty warning and refuses an unguarded delete when the remote preview fails", async () => {
    native.previewRemoteWorktreeDelete.mockRejectedValue({
      code: "SSH_UNAVAILABLE",
      message: "host is offline",
      details: {},
    });

    await act(async () => {
      render(
        <WorktreeDeleteDialog
          workspaceId="ssh:host-1"
          worktree={sshWorktree}
          initialDirty
          dirtyFiles={[{ statusCode: " M", path: "known-loss.rs" }]}
          onClose={vi.fn()}
          onDeleted={vi.fn()}
        />,
      );
    });

    expect(await screen.findByTestId("worktree-delete-preview-error")).toBeInTheDocument();
    // The known dirty state survives the failed preview and still names the loss.
    expect(screen.getByTestId("worktree-delete-refusal")).toHaveAttribute("data-dirty", "true");
    expect(screen.getByTestId("dirty-file-preview")).toHaveTextContent("known-loss.rs");
    const deleteButtons = screen.getAllByRole("button").filter((b) => b.textContent?.startsWith("Delete"));
    expect(deleteButtons.length).toBeGreaterThan(0);
    for (const button of deleteButtons) expect(button).toBeDisabled();
    expect(native.deleteRemoteWorktree).not.toHaveBeenCalled();
  });

  it("preserves the DIRTY_WORKTREE refusal when the refresh preview fails", async () => {
    native.previewRemoteWorktreeDelete
      .mockResolvedValueOnce({ ...preview, branch: "orca/ssh-123456/feat-remote", dirtyState: { isDirty: false, files: [] } })
      .mockRejectedValueOnce({ code: "SSH_UNAVAILABLE", message: "host went offline", details: {} });
    native.deleteRemoteWorktree.mockRejectedValueOnce({
      code: "DIRTY_WORKTREE",
      message: "Worktree contains modified or untracked files",
      details: { files: ["src/kept.rs"] },
    });

    await act(async () => {
      render(
        <WorktreeDeleteDialog
          workspaceId="ssh:host-1"
          worktree={sshWorktree}
          onClose={vi.fn()}
          onDeleted={vi.fn()}
        />,
      );
    });

    await act(async () => {
      fireEvent.click(await screen.findByRole("button", { name: "Delete remote worktree" }));
    });

    // Both signals coexist: the refusal that explains the block, and the preview failure.
    expect(screen.getByTestId("worktree-delete-refusal")).toHaveAttribute("data-dirty", "true");
    expect(screen.getByTestId("worktree-delete-preview-error")).toBeInTheDocument();
    expect(screen.getByTestId("dirty-file-preview")).toHaveTextContent("src/kept.rs");
    // An SSH worktree has no archive tier: the refused delete stays the permanent one.
    expect(
      screen.getByRole("button", { name: "Delete worktree and discard changes permanently" }),
    ).toBeDisabled();
  });

  it("ignores a preview response that arrives after the worktree changed", async () => {
    let resolveStale!: (value: BranchDeletionPreview) => void;
    const stale = new Promise<BranchDeletionPreview>((resolve) => { resolveStale = resolve; });
    const nextWorktree: Worktree = { ...worktree, path: "/repo/other", branch: "refs/heads/orca/ws-main/other" };
    const services = createServices({
      previewDelete: vi.fn().mockReturnValueOnce(stale).mockResolvedValueOnce({
        ...preview,
        branch: "orca/ws-main/other",
        head: "def456",
      }),
    });
    const view = render(
      <WorktreeDeleteDialog worktree={worktree} services={services} onClose={vi.fn()} onDeleted={vi.fn()} />,
    );
    await act(async () => {
      view.rerender(
        <WorktreeDeleteDialog worktree={nextWorktree} services={services} onClose={vi.fn()} onDeleted={vi.fn()} />,
      );
    });
    expect(await screen.findByText("orca/ws-main/other")).toBeInTheDocument();

    await act(async () => { resolveStale(preview); await stale; });
    // The late answer for the previous worktree must not overwrite the current one.
    expect(screen.getByText("orca/ws-main/other")).toBeInTheDocument();
    expect(screen.queryByText("orca/ws-main/feature")).not.toBeInTheDocument();
  });
});
