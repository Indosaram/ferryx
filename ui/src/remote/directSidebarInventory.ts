// A direct pairing has no machine session inventory; its gateway state declares activity per
// worktree option and per pane instead. This shapes those declarations as inventory rows so the
// sidebar derives live state through the same shared path as an account machine.
import type { RemoteContextOption, RemoteWorkspaceModel } from "./RemoteSessionList";
import type { RemoteSessionInventory, RemoteSessionInventoryEntry } from "./remoteSessionInventory";

function entry(fields: {
  workspaceId: string;
  worktreeSlug: string | null;
  sessionId: string;
  title: string | null;
  agentType: string | null;
  activityState: "working" | "waiting" | "done";
}): RemoteSessionInventoryEntry {
  return {
    machineId: "direct",
    worktreeLabel: null,
    daemonEpoch: null,
    running: true,
    providerSessionId: null,
    ...fields,
  };
}

function optionActivity(option: RemoteContextOption) {
  return option.attention ?? option.activityState ?? null;
}

/**
 * The sidebar rows of a direct connection. The host's own session rows are the list when held
 * (idle, restoring and ended panes included) and the declared activity is laid over them; a
 * mirror grant or an older host gets only the declared rows.
 */
export function directSidebarInventory(
  model: RemoteWorkspaceModel,
  hostRows: RemoteSessionInventory | null = null,
): RemoteSessionInventory {
  const entries: RemoteSessionInventoryEntry[] = [];
  model.options.forEach((option, index) => {
    const activityState = optionActivity(option);
    if (!activityState) return;
    entries.push(entry({
      workspaceId: option.workspaceId,
      worktreeSlug: option.worktreeSlug,
      sessionId: option.sessionId ?? `option-${index}`,
      title: option.sessionLabel ?? null,
      ...(option.givenName ? { givenName: option.givenName } : {}),
      agentType: option.agentType ?? null,
      activityState,
    }));
  });
  for (const tab of model.context.terminalTabs ?? []) {
    const workspaceId = tab.workspaceId ?? model.context.workspaceId;
    if (!tab.activityState || !workspaceId) continue;
    entries.push(entry({
      workspaceId,
      worktreeSlug: tab.worktreeSlug !== undefined ? tab.worktreeSlug : model.context.worktreeSlug,
      sessionId: tab.sessionId ?? `tab-${tab.id}`,
      title: tab.label,
      ...(tab.givenName ? { givenName: tab.givenName } : {}),
      agentType: tab.agentType ?? null,
      activityState: tab.activityState,
    }));
  }
  // The revision names the declared activity so the sidebar recomputes exactly when it changes.
  const revision = entries.map((e) => `${e.workspaceId}\u0000${e.worktreeSlug ?? ""}\u0000${e.sessionId}\u0000${e.activityState}`).join("\u0001");
  const declared: RemoteSessionInventory = { machineId: "direct", revision, completeness: "complete", entries, unavailableWorkspaceIds: [], fetchedAt: 0 };
  return hostRows ? overlayActivity(hostRows, declared) : declared;
}

function overlayActivity(hostRows: RemoteSessionInventory, declared: RemoteSessionInventory): RemoteSessionInventory {
  // A pane tab and its worktree option may both name one session; the later (the tab) wins.
  const unlisted = new Map(declared.entries.map((row) => [row.sessionId, row]));
  const rows = hostRows.entries.map((row) => {
    const ids = [row.sessionId, ...(row.continuity?.recoveredFrom ? [row.continuity.recoveredFrom] : []),
      ...(row.replacedIds ?? [])];
    // Newest id first: a mark still under an older hop only fills in for a missing newer one.
    const mark = ids.map((id) => unlisted.get(id)).find((candidate) => candidate !== undefined);
    for (const id of ids) unlisted.delete(id);
    return {
      ...row,
      machineId: declared.machineId,
      ...(mark ? { activityState: mark.activityState, agentType: row.agentType ?? mark.agentType, title: row.title ?? mark.title } : {}),
    };
  });
  return {
    ...declared,
    revision: `${hostRows.revision}\u0001${declared.revision}`,
    fetchedAt: hostRows.fetchedAt,
    entries: [...rows, ...unlisted.values()],
  };
}
