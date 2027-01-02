import { afterEach, describe, expect, it, vi } from "vitest";

import type { NativeMenuEntry } from "../lib/contextMenu";
import type { RegisteredProject, WorkspaceAction } from "../lib/tauri";

const menuMock = vi.hoisted(() => ({
  openContextMenu: vi.fn(
    async (
      _command: string,
      _items: NativeMenuEntry[],
      _position: { x: number; y: number },
      _onSelect: (id: string) => void,
    ) => {},
  ),
}));

vi.mock("../lib/contextMenu", () => menuMock);
vi.mock("../lib/externalWorktrees", () => ({
  isExternalWorktreePromptMuted: vi.fn(() => false),
  setExternalWorktreePromptMuted: vi.fn(),
}));
vi.mock("../lib/clipboard", () => ({
  copyTextToClipboard: vi.fn(async () => true),
}));
vi.mock("../lib/tauri", () => ({
  revealPath: vi.fn(async () => {}),
}));
vi.mock("./WorktreeList", () => ({
  fileManagerActionLabel: () => "Reveal in Finder",
}));

import { openProjectMenu } from "./sidebarProjectMenu";

function sampleProject(overrides: Partial<RegisteredProject> = {}): RegisteredProject {
  return {
    workspaceId: "ws-ferryx",
    repoRoot: "/code/ferryx",
    gitRoot: "/code/ferryx",
    target: { kind: "local" },
    ...overrides,
  } as unknown as RegisteredProject;
}

const sampleActions: WorkspaceAction[] = [
  {
    id: "dev",
    label: "Start Dev",
    command: "bun",
    args: ["run", "dev"],
    confirm: true,
    category: "dev",
  },
  {
    id: "custom-one",
    label: "Custom Task",
    command: "make",
    args: [],
    confirm: true,
    category: "custom",
  },
];

afterEach(() => {
  menuMock.openContextMenu.mockClear();
});

describe("openProjectMenu workspace group handoff entry", () => {
  it("omits Hand Off Workspace Group when no handler is provided", () => {
    const controller = new AbortController();
    openProjectMenu(sampleProject(), { x: 10, y: 20 }, {}, controller.signal);
    expect(menuMock.openContextMenu).toHaveBeenCalledTimes(1);
    const items = menuMock.openContextMenu.mock.calls[0][1];
    expect(items.some((entry) => entry.kind === "item" && entry.id === "handoff-workspace-group")).toBe(false);
  });

  it("includes and dispatches Hand Off Workspace Group for git-backed workspaces", () => {
    const controller = new AbortController();
    const onHandOffWorkspaceGroup = vi.fn();
    openProjectMenu(sampleProject(), { x: 10, y: 20 }, { onHandOffWorkspaceGroup }, controller.signal);
    const [, items, , onSelect] = menuMock.openContextMenu.mock.calls[0];
    const handoffItem = items.find(
      (entry): entry is Extract<NativeMenuEntry, { kind: "item" }> =>
        entry.kind === "item" && entry.id === "handoff-workspace-group",
    );
    expect(handoffItem).toBeDefined();
    expect(handoffItem?.label).toBe("Hand Off Workspace Group…");
    expect(handoffItem?.enabled).toBe(true);

    onSelect("handoff-workspace-group");
    expect(onHandOffWorkspaceGroup).toHaveBeenCalledTimes(1);
  });

  it("disables Hand Off Workspace Group for plain non-git folders", () => {
    const controller = new AbortController();
    openProjectMenu(
      sampleProject({ gitRoot: null }),
      { x: 10, y: 20 },
      { onHandOffWorkspaceGroup: vi.fn() },
      controller.signal,
    );
    const items = menuMock.openContextMenu.mock.calls[0][1];
    const handoffItem = items.find(
      (entry): entry is Extract<NativeMenuEntry, { kind: "item" }> =>
        entry.kind === "item" && entry.id === "handoff-workspace-group",
    );
    expect(handoffItem?.enabled).toBe(false);
  });
});

describe("openProjectMenu workspace actions submenu", () => {
  it("adds a Workspace Actions submenu for local projects and dispatches the chosen action", () => {
    const onRunWorkspaceAction = vi.fn();
    openProjectMenu(
      sampleProject(),
      { x: 10, y: 20 },
      { workspaceActions: sampleActions, onRunWorkspaceAction },
      new AbortController().signal,
    );

    expect(menuMock.openContextMenu).toHaveBeenCalledTimes(1);
    const [, items, , onSelect] = menuMock.openContextMenu.mock.calls[0];

    const submenu = items.find((entry) => entry.kind === "submenu" && entry.label === "Workspace Actions");
    expect(submenu).toBeDefined();
    if (submenu && submenu.kind === "submenu") {
      expect(submenu.items).toEqual([
        { kind: "item", id: "workspace-action:dev", label: "Start Dev (Dev)" },
        { kind: "item", id: "workspace-action:custom-one", label: "Custom Task" },
      ]);
    }

    onSelect("workspace-action:dev");
    expect(onRunWorkspaceAction).toHaveBeenCalledWith(sampleActions[0]);
  });

  it("omits Workspace Actions submenu for remote projects", () => {
    const onRunWorkspaceAction = vi.fn();
    openProjectMenu(
      sampleProject({
        workspaceId: "ssh:host:ws",
        repoRoot: "/srv/ferryx",
        gitRoot: "/srv/ferryx",
        target: { kind: "ssh", hostId: "devbox" },
      }),
      { x: 10, y: 20 },
      { workspaceActions: sampleActions, onRunWorkspaceAction },
      new AbortController().signal,
    );

    const items = menuMock.openContextMenu.mock.calls[0][1];
    expect(items.some((entry) => entry.kind === "submenu" && entry.label === "Workspace Actions")).toBe(false);
  });
});
