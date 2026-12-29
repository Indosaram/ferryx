import { isAccountPlaceholderWorkspaceId } from "../lib/effectiveProjects";
import { hasLiveWorkspaceSessions } from "../lib/projectPromotion";
import { isStandbyBackendSessionId } from "../lib/sessionLifecycle";
import type { PersistedWorkspaceSession, RegisteredProject, TerminalSession, TerminalSessionList, Worktree } from "../lib/types";
import { withTimeout } from "../lib/withTimeout";
import { createLayoutState } from "./layout";
import { isRecordedEnded, ownerHeldSessions } from "./ownerHeldSessions";
import { canonicalPath, shownPanes, type ShownPane } from "./shownPanes";
import { isWorkspaceUnread, OWNER_ANSWER_TIMEOUT_MS, prepareDiskRestoredState, readSavedWorkspace } from "./workspaceRestore";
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

export type MoveOptions = {
  /** The list as it is now; a project removed from it keeps none of its panes. */
  projects: readonly RegisteredProject[];
  /** The project this window shows; asked again after every wait, because the user may switch. */
  openWorkspaceId: () => string;
  /** The paired twin an SSH project was folded into: folding took it off the list, nobody removed it. */
  duplicateOf?: (project: RegisteredProject) => string | undefined;
  /** Set for every look at a file but the first after its close: asks which of its sessions are still there. */
  listTerminalSessions?: () => Promise<TerminalSessionList>;
  /**
   * With `listTerminalSessions`: keep panes that sleep without a session, which no owner can look
   * up. Only for a project that was not settled yet, where nobody can have closed them since.
   */
  keepAsleep?: boolean;
};

/**
 * Moves the terminal panes of a deliberately closed window into this one, each as a background tab
 * of its own worktree: running, restoring, asleep or unlisted alike, so that this window settles
 * them as it settles its own. Only a pane recorded as ended, or one shown here already, stays out.
 * Returns the workspaces to save and every session the closed window's file named.
 *
 * With `listTerminalSessions` only panes their owner lists as running, restoring or resumable move;
 * one closed since the file was written stays closed.
 * `unknown` means an owner could not say: nothing moved, and the file must stay. With `unread` it is
 * the open project, whose own tabs have to be restored first.
 */
export async function moveClosedWindowPanes(
  closed: PersistedWorkspaceSession,
  /** This window's own saved session, for a project it has not read yet. */
  loadOwn: () => Promise<PersistedWorkspaceSession | null>,
  dispatch: (workspaceId: string, action: WorkspaceAction) => void,
  { projects, openWorkspaceId, duplicateOf, listTerminalSessions, keepAsleep }: MoveOptions,
): Promise<{ changed: string[]; named: Set<string>; unknown: boolean; unread?: string; folded: RegisteredProject[] }> {
  /** Folded projects whose panes move here; the caller lists them again. */
  const folded: RegisteredProject[] = [];
  const project = (workspaceId: string) => projects.find((candidate) => candidate.workspaceId === workspaceId);
  /**
   * An account entry this desktop cannot open now is listed under its key (`<machine>/<id there>`)
   * instead of the project's own id, until the key leaves the document.
   */
  const mayBeUnavailable = (workspaceId: string) => {
    const ownerId = closed.workspaces[workspaceId]?.remoteWorkspaceId ?? workspaceId;
    return projects.some(({ workspaceId: id }) =>
      isAccountPlaceholderWorkspaceId(id) && id.slice(id.indexOf("/") + 1) === ownerId);
  };
  const changed: string[] = [];
  const named = new Set<string>();
  const found: Array<{ workspaceId: string; saved: WorkspaceState; open: ShownPane[]; before: Set<string> }> = [];
  // Every owner answers before the first pane moves.
  for (const workspaceId of Object.keys(closed.workspaces)) {
    const saved = await readSavedWorkspace(workspaceId, closed);
    if (!saved) continue;
    const all = shownPanes(saved);
    for (const { session } of all) if (session.backendSessionId) named.add(session.backendSessionId);
    let open = all.filter(({ session }) => !isRecordedEnded(session, workspaceId));
    // Shown here already: it still has to be saved, whatever its owner says, and is never added again.
    const snapshot = getWorkspaceSnapshot(workspaceId);
    const shownNow = snapshot ? shownPanes(snapshot) : [];
    const before = new Set(open.filter(({ session }) => shownNow.some((pane) => isSamePane(pane.session, session)))
      .map(({ session }) => session.id));
    let owner = project(workspaceId);
    if (!owner) {
      const { repoRoot, gitRoot, gitRemote, gitCommonDir, target } = closed.workspaces[workspaceId]!;
      // The git identity groups it under its twin's heading before it is ever opened.
      const ssh = target?.kind === "ssh" && repoRoot
        ? { workspaceId, repoRoot, gitRoot, gitRemote, gitCommonDir, target } : undefined;
      if (open.length === 0) continue;
      if (ssh && duplicateOf?.(ssh) !== undefined) {
        // Without a live pane it would fold again at once and take the moved tabs with it.
        if (!hasLiveWorkspaceSessions(Object.fromEntries(open.map(({ session }) => [session.id, session])))) {
          return { changed, named, unknown: true, folded };
        }
        folded.push(owner = ssh);
      } else if (mayBeUnavailable(workspaceId)) {
        return { changed, named, unknown: true, folded };
      } else {
        continue;
      }
    }
    if (listTerminalSessions && open.length > 0) {
      let unlookable = false;
      const held = await withTimeout(
        ownerHeldSessions(workspaceId, owner, listTerminalSessions, () => { unlookable = true; }),
        OWNER_ANSWER_TIMEOUT_MS, "closed window's sessions",
      ).catch((error: unknown) => {
        console.warn("The owner of a closed window's panes did not answer:", workspaceId, error);
        return null;
      });
      const asleep = (session: TerminalSession) => !hasBackend(session) && !session.ownerSessionId;
      open = held ? open.filter(({ session }) =>
        before.has(session.id) || (keepAsleep && asleep(session)) || held(session, false)) : [];
      if (!held || unlookable) return { changed, named, unknown: true, folded };
    }
    if (open.length > 0) found.push({ workspaceId, saved, open, before });
  }
  // The mounted store ignores a snapshot written here, so panes added to the open project before its
  // own tabs are restored would be saved over them.
  const unreadOpen = () => {
    const open = openWorkspaceId();
    return found.some(({ workspaceId }) => workspaceId === open) && isWorkspaceUnread(open) ? open : undefined;
  };
  let unread = unreadOpen();
  if (unread) return { changed, named, unknown: true, unread, folded };
  const needsOwn = (workspaceId: string) => !getWorkspaceSnapshot(workspaceId) || isWorkspaceUnread(workspaceId);
  const ownStates = new Map<string, WorkspaceState | null>();
  for (const { workspaceId } of found) {
    if (!needsOwn(workspaceId)) continue;
    const own = await loadOwn();
    ownStates.set(workspaceId, own ? await readSavedWorkspace(workspaceId, own) : null);
  }
  // That was the last wait: from here on nothing else can change a workspace or the open project.
  unread = unreadOpen();
  if (unread || found.some(({ workspaceId }) => needsOwn(workspaceId) && !ownStates.has(workspaceId))) {
    return { changed, named, unknown: true, unread, folded };
  }
  for (const { workspaceId, saved, open, before } of found) {
    const ownState = ownStates.get(workspaceId);
    if (!getWorkspaceSnapshot(workspaceId) || (ownState && isWorkspaceUnread(workspaceId))) {
      setWorkspaceSnapshot(workspaceId, ownState ? prepareDiskRestoredState(workspaceId, ownState)
        : { ...saved, workspaceId, sessions: {}, layout: createLayoutState(), worktreeLayouts: {}, activityBySessionId: {} });
    }
    const here = getWorkspaceSnapshot(workspaceId)!;
    const shownHere = shownPanes(here);
    const moving: ShownPane[] = open
      .filter(({ session }) => !before.has(session.id) && !shownHere.some((pane) => isSamePane(pane.session, session)))
      .map((pane) => ({ ...pane, session: withFreeId(pane.session, here.sessions) }));
    // Shown already, perhaps by an attempt whose save failed: it still has to be saved.
    if (moving.length === 0) {
      changed.push(workspaceId);
      continue;
    }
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
  return { changed, named, unknown: false, folded };
}
