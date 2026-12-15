import { cleanup, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import type { RegisteredProject } from "../../lib/tauri";
import type { Worktree } from "../../lib/types";
import { WorkspaceContextChip } from "./WorkspaceContextChip";

vi.mock("../../lib/sshHosts", async (importOriginal) => ({
  ...await importOriginal<typeof import("../../lib/sshHosts")>(),
  useSshHosts: () => ({ hosts: [{ id: "host-1", label: "build-box", hostname: "10.0.0.2" }] }),
}));

afterEach(cleanup);

const managed: Worktree = {
  path: "/repos/ferryx/.ferryx-worktrees/ferryx/sidebar-fix",
  head: "abc123",
  branch: "refs/heads/ferryx/ferryx/sidebar-fix",
  bare: false,
  detached: false,
  locked: null,
  prunable: null,
};

describe("WorkspaceContextChip", () => {
  it("names a local project by its workspace id and the worktree by its managed slug", () => {
    const project: RegisteredProject = { workspaceId: "ferryx", repoRoot: "/repos/ferryx" };
    render(<WorkspaceContextChip project={project} worktree={managed} />);

    const chip = screen.getByTestId("workspace-context-chip");
    expect(chip).toHaveTextContent(/^ferryxsidebar-fix$/);
    expect(chip).toHaveAttribute("title", managed.path);
    expect(chip).not.toHaveAttribute("role", "tab");
  });

  it("names the host of a remote project", () => {
    const project: RegisteredProject = {
      workspaceId: "ssh:host-1:/srv/app",
      repoRoot: "/srv/app",
      target: { kind: "ssh", hostId: "host-1" },
    };
    render(<WorkspaceContextChip project={project} worktree={{ ...managed, path: "/srv/app", branch: "refs/heads/main" }} />);

    expect(screen.getByTestId("workspace-context-chip")).toHaveTextContent(/^app \(build-box\)main$/);
  });
});
