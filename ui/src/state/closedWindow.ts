import { isStandbyBackendSessionId } from "../lib/sessionLifecycle";
import type { PersistedWorkspaceSession, TerminalSession, Worktree } from "../lib/types";
import { createLayoutState } from "./layout";
import { isRecordedEnded } from "./ownerHeldSessions";
import { canonicalPath, shownPanes, type ShownPane } from "./shownPanes";
import { prepareDiskRestoredState, readSavedWorkspace } from "./workspaceRestore";
import { getWorkspaceSnapshot, setWorkspaceSnapshot } from "./workspaceSnapshotCache";
import { wakeLocalSessionRecovery, type WorkspaceAction, type WorkspaceState } from "./workspaceStore";

const hasBackend = (session: TerminalSession) =>
  Boolean(session.backendSessionId) && !isStandbyBackendSessionId(session.backendSessionId);

/** Whether `shown` is already the pane `moving` would become. A copied window shares its pane ids. */
const isSamePane = (shown: TerminalSession, moving: TerminalSession): boolean =>
  (hasBackend(moving) && shown.backendSessionId === moving.backendSessionId) ||
  (Boolean(moving.ownerSessionId) && shown.ownerSessionId === moving.ownerSessionId) ||
  (shown.id === moving.id && !hasBackend(moving));

/** Under a new pane id when another pane here has it; an attach keeps its generation as a floor. */
function withFreeId(session: TerminalSession, taken: WorkspaceState["sessions"]): TerminalSession {
  if (!taken[session.id]) return session;
  const id = `session:${crypto.randomUUID()}`;
  return { ...session, id, ...(session.attachTuple
    ? { attachTuple: { ...session.attachTuple, frontendSessionId: id, paneIdentity: id, bindingKey: "" } } : {}) };
}

/**
 * Moves the terminal panes of a deliberately closed window into this one, each as a background tab
 * of its own worktree: running, restoring, asleep or unlisted alike, so that this window settles
 * them as it settles its own. Only a pane recorded as ended, or one shown here already, stays out.
 * Returns the workspaces that changed and every session the closed window's file named.
 */
export async function moveClosedWindowPanes(
  closed: PersistedWorkspaceSession,
  /** This window's own saved session, for a project it has not read yet. */
  loadOwn: () => Promise<PersistedWorkspaceSession | null>,
  dispatch: (workspaceId: string, action: WorkspaceAction) => void,
): Promise<{ changed: string[]; named: Set<string> }> {
  const changed: string[] = [];
  const named = new Set<string>();
  for (const workspaceId of Object.keys(closed.workspaces)) {
    const saved = await readSavedWorkspace(workspaceId, closed);
    if (!saved) continue;
    const all = shownPanes(saved);
    for (const { session } of all) if (session.backendSessionId) named.add(session.backendSessionId);
    const open = all.filter(({ session }) => !isRecordedEnded(session, workspaceId));
    if (open.length === 0) continue;

    if (!getWorkspaceSnapshot(workspaceId)) {
      const own = await loadOwn();
      const ownState = own ? await readSavedWorkspace(workspaceId, own) : null;
      if (!getWorkspaceSnapshot(workspaceId)) {
        setWorkspaceSnapshot(workspaceId, ownState ? prepareDiskRestoredState(workspaceId, ownState)
          : { ...saved, workspaceId, sessions: {}, layout: createLayoutState(), worktreeLayouts: {}, activityBySessionId: {} });
      }
    }
    // Read once, after the last wait: nothing else can change the workspace until the loop is done.
    const here = getWorkspaceSnapshot(workspaceId)!;
    const shownHere = shownPanes(here);
    const moving: ShownPane[] = open
      .filter(({ session }) => !shownHere.some((pane) => isSamePane(pane.session, session)))
      .map((pane) => ({ ...pane, session: withFreeId(pane.session, here.sessions) }));
    if (moving.length === 0) continue;
    // A background tab wakes when it is opened, whatever the restore policy says about visible ones.
    const { sessions } = prepareDiskRestoredState(workspaceId,
      { ...saved, sessions: Object.fromEntries(moving.map(({ session }) => [session.id, session])) }, "lazy");
    for (const { tab, session, worktreePath } of moving) {
      const key = canonicalPath(worktreePath);
      const findRow = (rows: readonly Worktree[] | undefined) => rows?.find((row) => canonicalPath(row.path) === key);
      let row = findRow(getWorkspaceSnapshot(workspaceId)?.worktrees);
      if (!row) {
        row = findRow(saved.worktrees) ?? { path: worktreePath, head: "", branch: null, bare: false, detached: false, locked: null, prunable: null };
        dispatch(workspaceId, { type: "ADD_WORKTREES", worktrees: [row] });
      }
      dispatch(workspaceId, {
        type: "ADD_TAB_WITH_SESSION",
        tab: { id: `tab:${crypto.randomUUID()}`, label: tab.label, ...(tab.customLabel ? { customLabel: tab.customLabel } : {}), sessionId: session.id },
        session: sessions[session.id],
        targetWorktreePath: row.path,
        activate: false,
      });
    }
    wakeLocalSessionRecovery(workspaceId);
    changed.push(workspaceId);
  }
  return { changed, named };
}
