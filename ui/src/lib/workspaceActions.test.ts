import { describe, expect, it } from "vitest";

import type { WorkspaceAction, WorkspaceActionsManifest } from "./tauri";
import {
  actionCategoryLabel,
  formatWorkspaceActionCommand,
  isWorkspaceActionRepoTrusted,
  requiresWorkspaceActionConfirmation,
  resolveWorkspaceActionCwd,
  revokeWorkspaceActionRepoTrust,
  trustWorkspaceActionRepo,
  workspaceActionStartup,
} from "./workspaceActions";

function createMemoryStorage() {
  const map = new Map<string, string>();
  return {
    getItem: (key: string) => map.get(key) ?? null,
    setItem: (key: string, value: string) => {
      map.set(key, value);
    },
    removeItem: (key: string) => {
      map.delete(key);
    },
  };
}

const sampleAction = (overrides: Partial<WorkspaceAction> = {}): WorkspaceAction => ({
  id: "test-unit",
  label: "Run Unit Tests",
  command: "cargo",
  args: ["test", "--lib"],
  confirm: true,
  category: "test",
  ...overrides,
});

describe("workspaceActions helpers", () => {
  it("always requires confirmation on untrusted repos even when action.confirm is false", () => {
    const storage = createMemoryStorage();
    const manifest: WorkspaceActionsManifest = {
      version: 1,
      actions: [],
      rootPath: "/repo/demo",
      digest: "abc123",
    };

    expect(requiresWorkspaceActionConfirmation(sampleAction({ confirm: false }), manifest, storage)).toBe(true);
    expect(isWorkspaceActionRepoTrusted("/repo/demo", "abc123", storage)).toBe(false);

    trustWorkspaceActionRepo("/repo/demo", "abc123", storage);
    expect(isWorkspaceActionRepoTrusted("/repo/demo", "abc123", storage)).toBe(true);
    expect(requiresWorkspaceActionConfirmation(sampleAction({ confirm: false }), manifest, storage)).toBe(false);
    // Actions with confirm: true STILL prompt even after the repo is trusted.
    expect(requiresWorkspaceActionConfirmation(sampleAction({ confirm: true }), manifest, storage)).toBe(true);

    // Editing .ferryx/actions.json changes the digest and immediately revokes trust.
    expect(
      requiresWorkspaceActionConfirmation(
        sampleAction({ confirm: false }),
        { ...manifest, digest: "def456" },
        storage,
      ),
    ).toBe(true);

    revokeWorkspaceActionRepoTrust("/repo/demo", storage);
    expect(isWorkspaceActionRepoTrusted("/repo/demo", "abc123", storage)).toBe(false);
  });

  it("formats exact command + args transparently and builds explicit argv startup without shell interpolation", () => {
    const action = sampleAction({
      command: "bun",
      args: ["test", "--test-name-pattern", "hello world; rm -rf /"],
    });
    expect(formatWorkspaceActionCommand(action.command, action.args)).toBe(
      'bun test --test-name-pattern "hello world; rm -rf /"',
    );
    expect(workspaceActionStartup(action)).toEqual({
      kind: "agentLaunch",
      command: "bun",
      args: ["test", "--test-name-pattern", "hello world; rm -rf /"],
    });
  });

  it("resolves cwdRelative across POSIX and Windows roots and rejects escapes", () => {
    expect(resolveWorkspaceActionCwd("/code/app", null)).toBe("/code/app");
    expect(resolveWorkspaceActionCwd("/code/app", "packages/ui")).toBe("/code/app/packages/ui");
    expect(resolveWorkspaceActionCwd("C:\\code\\app", "packages/ui")).toBe("C:\\code\\app\\packages\\ui");

    expect(() => resolveWorkspaceActionCwd("/code/app", "../secret")).toThrow();
    expect(() => resolveWorkspaceActionCwd("/code/app", "/etc")).toThrow();
    expect(() => resolveWorkspaceActionCwd("/code/app", "C:\\Windows")).toThrow();
  });

  it("maps every category to a human-readable label", () => {
    expect(actionCategoryLabel("setup")).toBe("Setup");
    expect(actionCategoryLabel("dev")).toBe("Dev");
    expect(actionCategoryLabel("test")).toBe("Test");
    expect(actionCategoryLabel("lint")).toBe("Lint");
    expect(actionCategoryLabel("custom")).toBe("Custom");
  });
});
