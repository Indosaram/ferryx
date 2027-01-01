import { describe, expect, it } from "vitest";
import { directSidebarInventory } from "./directSidebarInventory";
import type { RemoteWorkspaceModel } from "./RemoteSessionList";
import { assignSessionsToWorktrees } from "./RemoteSidebar";
import { sessionLabel } from "./sessionLabel";
import { mergeSessionInventory, parseSessionsPayload } from "./remoteSessionInventory";

const node = { key: "node", workspaceId: "ws", worktreeSlug: null, path: "/repo" } as Parameters<typeof assignSessionsToWorktrees>[1][number];

function hostRows(rows: ReadonlyArray<Record<string, unknown>>) {
  const parsed = parseSessionsPayload("host", { completeness: "complete", revision: "1", sessions: rows.map((row) => ({
    workspaceId: "ws", target: { machineId: "host", sessionId: row.sessionId, daemonEpoch: "7" }, ...row,
  })) });
  if (!parsed.ok) throw new Error(parsed.error);
  return parsed.inventory;
}

const rows = [
  { sessionId: "idle", running: true },
  { sessionId: "restoring", running: false, continuity: { state: "restoring", owned: true } },
  { sessionId: "failed", running: false, continuity: { state: "failed", owned: true } },
  { sessionId: "exited", running: false },
];

function model(tabs: ReadonlyArray<Record<string, unknown>>): RemoteWorkspaceModel {
  return { context: { workspaceId: "ws", worktreeSlug: null, terminalTabs: tabs }, options: [] } as unknown as RemoteWorkspaceModel;
}

const listed = (entries: ReturnType<typeof hostRows>["entries"]) =>
  (assignSessionsToWorktrees(entries, [node]).get("node") ?? []).map((entry) => entry.sessionId).sort();

describe("sidebar panes on both connection kinds", () => {
  it.each([
    ["tunnel", () => hostRows(rows)],
    ["direct", () => directSidebarInventory(model([]), hostRows(rows))],
  ])("lists idle, restoring and failed panes but not exited ones over a %s connection", (_kind, inventory) => {
    expect(listed(inventory().entries)).toEqual(["failed", "idle", "restoring"]);
  });

  it("lays a declared working mark over the host row, following a replaced id, without a duplicate", () => {
    const merged = directSidebarInventory(
      model([
        { id: "a", sessionId: "kept", label: "a", activityState: "working" },
        { id: "b", sessionId: "old", label: "b", activityState: "waiting" },
      ]),
      hostRows([
        { sessionId: "kept", running: true },
        { sessionId: "new", running: true, continuity: { state: "restored", owned: true, recoveredFrom: "old" } },
      ]),
    );

    expect(merged.entries.map((entry) => [entry.sessionId, entry.activityState])).toEqual([["kept", "working"], ["new", "waiting"]]);
  });

  it("shows one row for a pane restored twice, even when a partial answer omits the older row", () => {
    const at = (sessionId: string, from?: string) => ({ sessionId, running: true,
      ...(from ? { continuity: { state: "restored", owned: true, recoveredFrom: from } } : {}) });
    const second = mergeSessionInventory(hostRows([at("first")]), hostRows([at("second", "first")]));
    const third = mergeSessionInventory(second, { ...hostRows([at("third", "second")]), completeness: "partial" });

    const merged = directSidebarInventory(
      model([{ id: "a", sessionId: "first", label: "a", activityState: "working" }]), third);

    expect(merged.entries.map((entry) => [entry.sessionId, entry.activityState])).toEqual([["third", "working"]]);
  });

  it("shows the names people gave where the host serves no session rows", () => {
    const declared = directSidebarInventory({
      ...model([{ id: "a", sessionId: "one", label: "claude", givenName: "Review", activityState: "working" }]),
      options: [{ workspaceId: "ws", worktreeSlug: null, worktreeLabel: null, sessionId: "two", sessionLabel: "claude", givenName: "claude", activityState: "waiting" }],
    }, null);

    expect(declared.entries.map((entry) => sessionLabel(entry))).toEqual(["claude", "Review"]);
  });

  it("keeps the declared list when the host serves no session rows", () => {
    const declared = directSidebarInventory(model([{ id: "a", sessionId: "kept", label: "a", activityState: "working" }]), null);

    expect(declared.entries.map((entry) => entry.sessionId)).toEqual(["kept"]);
  });
});
