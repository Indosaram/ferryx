import { isListedAsUnavailable } from "../lib/effectiveProjects";
import { hasLiveWorkspaceSessions } from "../lib/projectPromotion";
import { isStandbyBackendSessionId } from "../lib/sessionLifecycle";
import type { LayoutState, PersistedWorkspaceSession, RegisteredProject, TerminalSession, TerminalSessionList, Worktree } from "../lib/types";
import { withTimeout } from "../lib/withTimeout";
import { createLayoutState, pruneTabWithoutSessions } from "./layout";
import { announceLayoutEdits, hasSavedUnsentEdit, mergeClosedWindowEdits, recallLayoutMemories, recallLayoutRecords } from "./layoutMemories";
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

/** `saved` without the terminal panes of `left`, for a window that shows nothing else of the workspace. */
function withoutPanes(saved: WorkspaceState, left: ReadonlySet<string>): WorkspaceState {
  const isKept = (sessionId: string) => !left.has(sessionId);
  const prune = (layout: LayoutState) => layout.tabs.reduce((next, tab) => pruneTabWithoutSessions(next, tab, isKept), layout);
  return {
    ...saved,
    sessions: Object.fromEntries(Object.entries(saved.sessions).filter(([id]) => isKept(id))),
    layout: prune(saved.layout),
    worktreeLayouts: Object.fromEntries(Object.entries(saved.worktreeLayouts ?? {}).map(([path, layout]) => [path, prune(layout)])),
    activityBySessionId: {},
  };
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
  /** Projects already merged/moved in an earlier attempt whose save failed: repeats only the save. */
  taken?: Map<string, MovedProject>;
  /** Key in `taken` for this closed window and project (`${label}/${workspaceId}`). */
  takenKey?: string;
};

/** What became of one project of a closed window's file. */
export type MovedProject = {
  /** Its panes are shown here now and have to be saved. */
  changed: boolean;
  /** Every session the file named in it. */
  named: Set<string>;
  /** Its owner could not say: nothing moved, and it must stay in the file. */
  unknown: boolean;
  /** With `unknown`: it is the open project, whose own tabs have to be restored first. */
  unread?: boolean;
  /** With `unknown`: its layout sync loop has not read the document yet. */
  awaitingRead?: boolean;
  /** Set when the list has only the twin it was folded into; the caller lists it again. */
  folded?: RegisteredProject;
};

/**
 * Moves the terminal panes of one project of a deliberately closed window into this one, each as a
 * background tab of its own worktree: running, restoring, asleep or unlisted alike, so that this
 * window settles them as it settles its own. Only a pane recorded as ended, or one shown here
 * already, stays out.
 *
 * A project with unsent layout edits that this window has no layout of keeps the closed window's layout
 * as it is, because the edits were made to that one. Beside a layout of its own, unsent edits from the
 * closed window are merged into this window's layout and memory via `mergeClosedWindowEdits`.
 *
 * With `listTerminalSessions` only panes their owner lists as running, restoring or resumable move;
 * one closed since the file was written stays closed.
 */
export async function moveClosedWindowPanes(
  closed: PersistedWorkspaceSession,
  workspaceId: string,
  /** This window's own saved session, for a project it has not read yet. */
  loadOwn: () => Promise<PersistedWorkspaceSession | null>,
  dispatch: (workspaceId: string, action: WorkspaceAction) => void,
  { projects, openWorkspaceId, duplicateOf, listTerminalSessions, keepAsleep, taken, takenKey }: MoveOptions,
): Promise<MovedProject> {
  const already = takenKey ? taken?.get(takenKey) : undefined;
  if (already) return already;
  const settle = (result: MovedProject): MovedProject => {
    if (takenKey && !result.unknown) taken?.set(takenKey, result);
    return result;
  };
  const named = new Set<string>();
  const saved = await readSavedWorkspace(workspaceId, closed);
  if (!saved) return { changed: false, named, unknown: false };
  const all = shownPanes(saved);
  for (const { session } of all) if (session.backendSessionId) named.add(session.backendSessionId);
  let open = all.filter(({ session }) => !isRecordedEnded(session, workspaceId));
  const hasUnsent = hasSavedUnsentEdit(closed, workspaceId);
  if (open.length === 0 && !hasUnsent) return { changed: false, named, unknown: false };
  // Shown here already: it still has to be saved, whatever its owner says, and is never added again.
  const snapshot = getWorkspaceSnapshot(workspaceId);
  const shownNow = snapshot ? shownPanes(snapshot) : [];
  const before = new Set(open.filter(({ session }) => shownNow.some((pane) => isSamePane(pane.session, session)))
    .map(({ session }) => session.id));
  let owner = projects.find((candidate) => candidate.workspaceId === workspaceId);
  let folded: RegisteredProject | undefined;
  if (!owner) {
    const { repoRoot, gitRoot, gitRemote, gitCommonDir, target, remoteWorkspaceId } = closed.workspaces[workspaceId]!;
    // The git identity groups it under its twin's heading before it is ever opened.
    const ssh = target?.kind === "ssh" && repoRoot
      ? { workspaceId, repoRoot, gitRoot, gitRemote, gitCommonDir, target } : undefined;
    if (ssh && duplicateOf?.(ssh) !== undefined) {
      // Without a pane there is nothing to list it for; without a live one it would fold again at once
      // and take the moved tabs with it.
      if (open.length === 0) return { changed: false, named, unknown: false };
      if (!hasLiveWorkspaceSessions(Object.fromEntries(open.map(({ session }) => [session.id, session])))) {
        return { changed: false, named, unknown: true };
      }
      owner = folded = ssh;
    } else {
      // An account entry this desktop cannot open now is listed under its key (`<machine>/<id there>`)
      // instead of the project's own id, until the key leaves the document.
      return { changed: false, named, unknown: isListedAsUnavailable(projects, { workspaceId, remoteWorkspaceId, target }) };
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
    if (!held) return { changed: false, named, unknown: true };
    const asleep = (session: TerminalSession) => !hasBackend(session) && !session.ownerSessionId;
    open = open.filter(({ session }) =>
      before.has(session.id) || (keepAsleep && asleep(session)) || held(session, false));
    if (unlookable) return { changed: false, named, unknown: true };
    if (open.length === 0 && !hasUnsent) return { changed: false, named, unknown: false };
  }
  // The mounted store ignores a snapshot written here, so panes added to the open project before its
  // own tabs are restored would be saved over them.
  const isUnreadOpen = () => openWorkspaceId() === workspaceId && isWorkspaceUnread(workspaceId);
  if (isUnreadOpen()) return { changed: false, named, unknown: true, unread: true };
  const needsOwn = () => !getWorkspaceSnapshot(workspaceId) || isWorkspaceUnread(workspaceId);
  /** Undefined while this window's own saved tabs were not needed. */
  let ownState: WorkspaceState | null | undefined;
  if (needsOwn()) {
    const own = await loadOwn();
    if (own) recallLayoutRecords(own);
    ownState = own ? await readSavedWorkspace(workspaceId, own) : null;
  }
  // That was the last wait: from here on nothing else can change the workspace or the open project.
  if (isUnreadOpen()) return { changed: false, named, unknown: true, unread: true };
  const left = new Set(all.map(({ session }) => session.id));
  for (const { session } of open) left.delete(session.id);
  const isWhole = hasUnsent && ownState === null && needsOwn();
  if (isWhole) {
    recallLayoutMemories(closed, workspaceId);
    // Every pane wakes when it is opened, as a moved one does.
    setWorkspaceSnapshot(workspaceId, prepareDiskRestoredState(workspaceId, withoutPanes(saved, left), "lazy"));
    announceLayoutEdits(workspaceId);
    wakeLocalSessionRecovery(workspaceId);
  } else if (!getWorkspaceSnapshot(workspaceId) || (ownState && isWorkspaceUnread(workspaceId))) {
    setWorkspaceSnapshot(workspaceId, ownState ? prepareDiskRestoredState(workspaceId, ownState)
      : { ...saved, workspaceId, sessions: {}, layout: createLayoutState(), worktreeLayouts: {}, activityBySessionId: {} });
  }
  let here = getWorkspaceSnapshot(workspaceId)!;
  if (hasUnsent && !isWhole) {
    const closedPlain = withoutPanes(saved, left);
    const merged = mergeClosedWindowEdits(closed, workspaceId, here, {
      closedState: closedPlain,
      closedSessions: closedPlain.sessions,
      closedActivity: saved.activityBySessionId,
    });
    if (merged?.waiting) return { changed: false, named, unknown: true, awaitingRead: true };
    if (merged) {
      const endedBackends = new Set(
        [...left]
          .flatMap((id) => [saved.sessions[id]?.backendSessionId, saved.sessions[id]?.ownerSessionId])
          .filter((id): id is string => Boolean(id)),
      );
      const endedMinted = new Set(
        merged.mintedSessionIds.filter((id) => {
          const session = merged.state.sessions[id];
          return Boolean(
            (session?.backendSessionId && endedBackends.has(session.backendSessionId))
            || (session?.ownerSessionId && endedBackends.has(session.ownerSessionId)),
          );
        }),
      );
      let finalState = endedMinted.size > 0
        ? { ...withoutPanes(merged.state, endedMinted), activityBySessionId: merged.state.activityBySessionId }
        : merged.state;
      const keptMintedIds = merged.mintedSessionIds.filter((id) => !endedMinted.has(id) && Boolean(finalState.sessions[id]));
      if (keptMintedIds.length > 0) {
        const prepared = prepareDiskRestoredState(
          workspaceId,
          {
            ...finalState,
            sessions: Object.fromEntries(keptMintedIds.map((id) => [id, finalState.sessions[id]])),
          },
          "lazy",
        ).sessions;
        finalState = { ...finalState, sessions: { ...finalState.sessions, ...prepared } };
      }
      if (openWorkspaceId() === workspaceId) {
        dispatch(workspaceId, { type: "RESTORE_WORKSPACE", state: finalState });
      } else {
        setWorkspaceSnapshot(workspaceId, finalState);
      }
      merged.notifyLoops();
      announceLayoutEdits(workspaceId);
      wakeLocalSessionRecovery(workspaceId);
      here = getWorkspaceSnapshot(workspaceId) ?? finalState;
    }
  }
  const shownHere = shownPanes(here);
  const moving: ShownPane[] = open
    .filter(({ session }) => !before.has(session.id) && !shownHere.some((pane) => isSamePane(pane.session, session)))
    .map((pane) => ({ ...pane, session: withFreeId(pane.session, here.sessions) }));
  // Shown already, perhaps by an attempt whose save failed: it still has to be saved.
  if (moving.length === 0) return settle({ changed: true, named, unknown: false, folded });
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
  return settle({ changed: true, named, unknown: false, folded });
}
