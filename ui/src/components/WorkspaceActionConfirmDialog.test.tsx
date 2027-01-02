import "@testing-library/jest-dom/vitest";
import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import type { WorkspaceAction, WorkspaceActionsManifest } from "../lib/tauri";
import { WorkspaceActionConfirmDialog } from "./WorkspaceActionConfirmDialog";

afterEach(() => {
  cleanup();
});

const action: WorkspaceAction = {
  id: "test-ui",
  label: "Run UI Tests",
  description: "Executes Vitest unit suite in ui/",
  command: "bun",
  args: ["run", "test", "--", "workspaceActions"],
  cwdRelative: "ui",
  confirm: true,
  category: "test",
};

const manifest: WorkspaceActionsManifest = {
  version: 1,
  actions: [action],
  rootPath: "/code/ferryx",
  sourcePath: "/code/ferryx/.ferryx/actions.json",
  digest: "deadbeef",
};

describe("WorkspaceActionConfirmDialog", () => {
  it("displays exact command, explicit args, cwd, and untrusted notice before running", () => {
    const onConfirm = vi.fn();
    const onCancel = vi.fn();

    render(
      <WorkspaceActionConfirmDialog
        action={action}
        manifest={manifest}
        projectLabel="ferryx"
        repoTrusted={false}
        onCancel={onCancel}
        onConfirm={onConfirm}
      />,
    );

    expect(screen.getByTestId("workspace-action-confirm-dialog")).toBeInTheDocument();
    expect(screen.getByTestId("workspace-action-untrusted-notice")).toBeInTheDocument();
    expect(screen.getByTestId("workspace-action-command-preview")).toHaveTextContent(
      "bun run test -- workspaceActions",
    );
    expect(screen.getByTestId("workspace-action-arg-0")).toHaveTextContent("run");
    expect(screen.getByTestId("workspace-action-cwd")).toHaveTextContent("/code/ferryx/ui");

    fireEvent.click(screen.getByTestId("workspace-action-trust-checkbox"));
    fireEvent.click(screen.getByTestId("workspace-action-confirm-run"));

    expect(onConfirm).toHaveBeenCalledTimes(1);
    expect(onConfirm).toHaveBeenCalledWith({ trustManifest: true });
    expect(onCancel).not.toHaveBeenCalled();
  });

  it("cancels cleanly on Escape and Cancel button without running", () => {
    const onConfirm = vi.fn();
    const onCancel = vi.fn();

    render(
      <WorkspaceActionConfirmDialog
        action={action}
        manifest={manifest}
        projectLabel="ferryx"
        repoTrusted={true}
        onCancel={onCancel}
        onConfirm={onConfirm}
      />,
    );

    expect(screen.queryByTestId("workspace-action-untrusted-notice")).not.toBeInTheDocument();
    expect(screen.queryByTestId("workspace-action-trust-checkbox")).not.toBeInTheDocument();

    fireEvent.keyDown(window, { key: "Escape" });
    expect(onCancel).toHaveBeenCalledTimes(1);
    expect(onConfirm).not.toHaveBeenCalled();

    fireEvent.click(screen.getByTestId("workspace-action-confirm-cancel"));
    expect(onCancel).toHaveBeenCalledTimes(2);
    expect(onConfirm).not.toHaveBeenCalled();
  });
});
