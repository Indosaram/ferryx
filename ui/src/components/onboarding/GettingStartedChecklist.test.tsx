import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import { GettingStartedChecklist } from "./GettingStartedChecklist";

type PermissionsSummary = { granted: number; total: number };

function renderChecklist(permissionsSummary: PermissionsSummary | null = null) {
  const onAddProject = vi.fn();
  const onOpenWelcome = vi.fn();

  render(
    <GettingStartedChecklist
      onAddProject={onAddProject}
      onOpenWelcome={onOpenWelcome}
      permissionsSummary={permissionsSummary}
    />
  );

  return { onAddProject, onOpenWelcome };
}

describe("GettingStartedChecklist", () => {
  afterEach(() => {
    cleanup();
  });

  it("renders the root view, exact title, and subtitle", () => {
    renderChecklist();

    expect(screen.getByTestId("no-projects-view")).toBeDefined();
    expect(screen.getByText("No projects")).toBeDefined();
    expect(screen.getByText("Add a project to open a terminal workspace.")).toBeDefined();
  });

  it("renders the project row and setup row without a machine registration entry", () => {
    renderChecklist();

    expect(screen.getByTestId("checklist-add-project")).toBe(
      screen.getByRole("button", { name: "Add Project" })
    );
    expect(screen.queryByTestId("checklist-connect-machine")).toBeNull();
    expect(screen.queryByRole("button", { name: "Connect machine" })).toBeNull();
    expect(screen.getByTestId("checklist-review-setup").contains(
      screen.getByRole("button", { name: "Open Welcome Setup" })
    )).toBe(true);
  });

  it("calls onAddProject from the primary Add Project button", () => {
    const { onAddProject, onOpenWelcome } = renderChecklist();

    fireEvent.click(screen.getByRole("button", { name: "Add Project" }));

    expect(onAddProject).toHaveBeenCalledTimes(1);
    expect(onOpenWelcome).not.toHaveBeenCalled();
  });

  it("calls onOpenWelcome from the Open Welcome Setup button", () => {
    const { onAddProject, onOpenWelcome } = renderChecklist();

    fireEvent.click(screen.getByRole("button", { name: "Open Welcome Setup" }));

    expect(onOpenWelcome).toHaveBeenCalledTimes(1);
    expect(onAddProject).not.toHaveBeenCalled();
  });

  it("shows the permissions summary and Review Permissions action when one is provided", () => {
    const onOpenPermissions = vi.fn();
    render(
      <GettingStartedChecklist
        onAddProject={vi.fn()}
        onOpenWelcome={vi.fn()}
        onOpenPermissions={onOpenPermissions}
        permissionsSummary={{ granted: 2, total: 3 }}
      />
    );

    expect(screen.getByText("2 of 3 permissions granted")).toBeDefined();
    expect(screen.queryByText("Agents, CLI, and workspace tour")).toBeNull();
    fireEvent.click(screen.getByTestId("checklist-open-permissions"));
    expect(onOpenPermissions).toHaveBeenCalledTimes(1);
  });

  it("falls back to generic setup copy when the summary is null", () => {
    renderChecklist(null);

    expect(screen.getByText("Agents, CLI, and workspace tour")).toBeDefined();
    expect(screen.queryByText(/permissions granted/)).toBeNull();
  });

  it("falls back to generic setup copy when the summary total is zero", () => {
    renderChecklist({ granted: 0, total: 0 });

    expect(screen.getByText("Agents, CLI, and workspace tour")).toBeDefined();
    expect(screen.queryByText(/permissions granted/)).toBeNull();
  });
});
