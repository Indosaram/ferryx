import { invoke } from "@tauri-apps/api/core";
import { forEachSharedLeaf, ownerLayoutSessions, withUnplacedSessions, wireWorktreeKey, type SharedLayout } from "../state/layoutSync";
import { remoteHostStore } from "../state/remoteHostStore";
import { listWorkspaceSnapshots } from "../state/workspaceSnapshotCache";
import { findListedProject, listedProjects } from "./effectiveProjects";
import { createPairedDaemonProjectAdapter, PairedOperationError, type PairedDaemonProjectAdapter } from "./pairedDaemonProject";
import { nativePairedHostCommands, pairedHostInventory } from "./pairedHostInventory";
import { paneContinuitySupport } from "./paneContinuity";
import { switchDebug } from "./switchDebug";
import { describeTerminal, layoutGetCurrent, pairedTerminalReattach, toIpcError, type SpawnTerminalResult } from "./tauri";
import type { RegisteredProject, TerminalSession, Worktree } from "./types";
import { withTimeout } from "./withTimeout";

/** The workspace and worktree a session was started for. */
export type SessionPlace = Pick<TerminalSession, "workspaceId" | "worktree" | "worktreePath">;

export type UnusedSessionOptions = {
  place: SessionPlace;
  /** The sessions of the owning workspace; every other loaded workspace is checked as well. */
  getSessions: () => Readonly<Record<string, TerminalSession>>;
  close: (backendSessionId: string) => Promise<void>;
  /** Whether someone who may still bind the session is at work. */
  isClaimed?: () => boolean;
  inSharedLayout?: (backendSessionId: string, place: SessionPlace) => Promise<boolean>;
};

const LAYOUT_READ_TIMEOUT_MS = 5_000;
/** A person waits for this one, and a slow machine still has to get its answer across. */
const WORKTREE_PANES_TIMEOUT_MS = 10_000;

/**
 * Closes a session its caller started and gives up, unless a pane, another attempt or the shared
 * layout uses it: the daemon answers a repeated request with the same session, and a running
 * session can be adopted before a late answer arrives. A layout that cannot be read is not proof
 * that nobody shows the session, so it is kept.
 */
export async function closeUnusedSession(backendSessionId: string, options: UnusedSessionOptions): Promise<void> {
  const inUse = () => options.isClaimed?.() === true || isShownInPane(backendSessionId, options.getSessions());
  if (inUse()) return;
  try {
    if (await (options.inSharedLayout ?? sharedLayoutShows)(backendSessionId, options.place)) return;
  } catch (error) {
    switchDebug("terminal.unused.kept", {
      backendSessionId, reason: error instanceof Error ? error.message : String(error),
    });
    return;
  }
  if (inUse()) return;
  await options.close(backendSessionId).catch(() => undefined);
}

function isShownInPane(backendSessionId: string, sessions: Readonly<Record<string, TerminalSession>>): boolean {
  const shows = (candidates: Readonly<Record<string, TerminalSession>>) =>
    Object.values(candidates).some((session) => session.backendSessionId === backendSessionId);
  return shows(sessions) || listWorkspaceSnapshots().some(([, state]) => shows(state.sessions));
}

/** Whether the document other devices share for this place names the session. */
export async function sharedLayoutShows(backendSessionId: string, place: SessionPlace): Promise<boolean> {
  if (!("__TAURI_INTERNALS__" in window)) return false;
  return withTimeout(readSharedLayouts(backendSessionId, place), LAYOUT_READ_TIMEOUT_MS, "Shared layout read");
}

type PairedOwner = { adapter: PairedDaemonProjectAdapter; hostId: string; remoteWorkspaceId: string };

/** The paired computer that owns the project; null for any other project. */
function pairedOwnerOf(project: RegisteredProject | undefined): PairedOwner | null {
  if (project?.target?.kind !== "pairedDaemon") return null;
  const { hostId } = project.target;
  const generation = remoteHostStore.getState().hosts[hostId]?.generation;
  const { remoteWorkspaceId } = project;
  if (!generation || !remoteWorkspaceId) throw new Error("The paired computer is not available");
  return { adapter: createPairedDaemonProjectAdapter({ hostId, generation }), hostId, remoteWorkspaceId };
}

/** The owner's document; null when that computer has no shared layouts. */
async function pairedLayout({ adapter, remoteWorkspaceId }: PairedOwner, worktreeKey?: string): Promise<SharedLayout | null> {
  try {
    return (await adapter.layoutGet(remoteWorkspaceId, undefined, worktreeKey)).layout;
  } catch (error) {
    if (error instanceof PairedOperationError && error.code === "UNSUPPORTED_CAPABILITY") return null;
    throw error;
  }
}

async function readSharedLayouts(backendSessionId: string, place: SessionPlace): Promise<boolean> {
  const project = findListedProject(place.workspaceId);
  const key = wireWorktreeKey(
    { path: place.worktreePath ?? "", ...(place.worktree ? { identity: place.worktree } : {}) },
    project?.repoRoot,
  );
  // An older client publishes the workspace-level document only.
  const keys = [...new Set([key ?? "main", undefined])];
  const owner = pairedOwnerOf(project);
  if (!owner) {
    const documents = await Promise.all(keys.map((worktreeKey) => layoutGetCurrent(place.workspaceId, worktreeKey)));
    return documents.some((document) => document !== null && namesSession(document, (id) => id === backendSessionId));
  }
  // The owner's document names its own session, never this computer's proxy id for it.
  const ownerSessionId = await invoke<string | null>("cmd_paired_session_owner", { sessionId: backendSessionId });
  if (!ownerSessionId) throw new Error("The owner's session id is not known");
  const documents = await Promise.all(keys.map((worktreeKey) => pairedLayout(owner, worktreeKey)));
  return documents.some((document) => document !== null && namesSession(document, (id) => id === ownerSessionId));
}

/** Where a worktree is, and every worktree of its project. */
export type SharedLayoutPlace = { worktreeKey: string; worktreePath: string; worktreePaths: readonly string[] };

/**
 * The tabs the layout sync will show for a worktree of an SSH or paired project: its document, and
 * the terminals of a paired computer that the sync gives a tab because no document has named them.
 */
export async function readSharedLayout(workspaceId: string, place: SharedLayoutPlace): Promise<SharedLayout | null> {
  const project = findListedProject(workspaceId);
  const owner = pairedOwnerOf(project);
  if (!owner || !project) return layoutGetCurrent(workspaceId, place.worktreeKey);
  const layout = await pairedLayout(owner, place.worktreeKey);
  // Only an owner that restores its panes takes tabs for them from here.
  if (!layout || hasTerminals(layout) || paneContinuitySupport(owner.hostId) !== true) return layout;
  const listed = await owner.adapter.sessions(owner.remoteWorkspaceId);
  const rows = ownerLayoutSessions(listed.sessions, place.worktreeKey, project.repoRoot, place.worktreePath, place.worktreePaths)
    // Once there is a document, a session it lacks had its tab closed, unless it still awaits one.
    .filter((_row, index) => layout.revision === 0 || listed.sessions[index].continuity?.awaitsTabIn === owner.remoteWorkspaceId);
  // The sync waits for a complete list too, so an incomplete one leaves the question open.
  if (listed.completeness !== "complete") throw new Error("The paired computer could not list all its terminals");
  return { ...layout, tabs: withUnplacedSessions(layout.tabs, layout.tabs, { rows, complete: true, ended: new Set() }) };
}

/**
 * After the person reached an SSH machine again: the background service stops asking a machine that
 * refused its login until it is asked for a current layout.
 */
export async function askSshMachineAgain(hostId: string): Promise<void> {
  const project = listedProjects().find(({ target }) => target?.kind === "ssh" && target.hostId === hostId);
  if (!project) return;
  try {
    await layoutGetCurrent(project.workspaceId);
  } catch (error) {
    console.warn("Could not ask an SSH machine for its shared layout:", error);
  }
}

function hasTerminals(layout: SharedLayout): boolean {
  return layout.tabs.some((tab) => tab.paneTree !== null);
}

/** The refusal to open a shell in a worktree while nobody could say which terminals run there. */
export const WORKTREE_PANES_UNKNOWN = "WORKTREE_PANES_UNKNOWN";
const WORKTREE_PANES_UNKNOWN_COPY =
  "Ferryx couldn't check yet which terminals are already open in this worktree, so it didn't start another one. Try again, or open a new terminal yourself.";

/**
 * Whether the desktops of an SSH or paired project already share terminals in `worktree`.
 * Rejects with {@link WORKTREE_PANES_UNKNOWN} when the machine does not say so in time.
 */
export async function hasSharedTerminals(
  workspaceId: string, worktree: Pick<Worktree, "identity" | "path">, worktreePaths: readonly string[], read: typeof readSharedLayout,
): Promise<boolean> {
  const worktreeKey = wireWorktreeKey(worktree, findListedProject(workspaceId)?.repoRoot) ?? "main";
  try {
    const reading = read(workspaceId, { worktreeKey, worktreePath: worktree.path, worktreePaths });
    const layout = await withTimeout(reading, WORKTREE_PANES_TIMEOUT_MS, "Shared layout read");
    return layout !== null && hasTerminals(layout);
  } catch (error) {
    refuseUnlessOlderDaemon(error);
    return false;
  }
}

const TERMINAL_OPENS_FROM_LAYOUT_COPY =
  "This tab's terminal is already running on the server, so Ferryx didn't start another one. It appears here once the tab is up to date.";
/** How the background service names a pane of an SSH document whose session has no process now. */
const PENDING_PANE_PREFIX = "ssh-pending:";

function refuseUnlessOlderDaemon(error: unknown): void {
  const { code, message } = toIpcError(error);
  // An older local daemon never says it, so waiting for its answer would keep the worktree shut.
  if (code === "DAEMON_UPGRADE_REQUIRED") return;
  throw { code: WORKTREE_PANES_UNKNOWN, message: WORKTREE_PANES_UNKNOWN_COPY, details: { cause: code, reason: message } };
}

/** The Ferryx on an SSH machine; null when the machine has none. Ask for its current layout first: that links it. */
async function linkedOwner(sshHostId: string): Promise<PairedDaemonProjectAdapter | null> {
  const linked = (await nativePairedHostCommands.list()).find((host) => host.sshHostId === sshHostId);
  if (!linked) return null;
  const { hostId, generation } = linked;
  if (remoteHostStore.getState().hosts[hostId]?.generation !== generation) await pairedHostInventory.refresh();
  return createPairedDaemonProjectAdapter({ hostId, generation });
}

/**
 * Attaches to a terminal that runs in the worktree of an SSH pane while no pane shows it, such as
 * one whose id was never saved. Null when the machine lists none or has no Ferryx to ask. One that a
 * shared document names, or that still waits for its desktop to name it, belongs to another tab.
 * Rejects with {@link WORKTREE_PANES_UNKNOWN} when the machine does not say so in time, and with
 * TERMINAL_OPENS_FROM_LAYOUT when the document will show such a terminal in the caller's own tab.
 */
export async function adoptUnshownTerminal(place: SessionPlace, options: {
  worktreePaths: readonly string[];
  /** The tab of the pane that asks. */
  tabId?: string;
  getSessions: () => Readonly<Record<string, TerminalSession>>;
  /** Reserves the terminal for the caller; false when another caller has it. */
  claim: (backendSessionId: string) => boolean;
}): Promise<SpawnTerminalResult | null> {
  const project = findListedProject(place.workspaceId);
  if (project?.target?.kind !== "ssh") return null;
  const { hostId } = project.target;
  const worktreePath = place.worktreePath || undefined;
  const worktreeKey = wireWorktreeKey(
    { path: worktreePath ?? project.repoRoot, ...(place.worktree ? { identity: place.worktree } : {}) }, project.repoRoot,
  ) ?? "main";
  const ask = async () => {
    await layoutGetCurrent(place.workspaceId, worktreeKey);
    const owner = await linkedOwner(hostId);
    if (!owner) return null;
    const listed = await owner.sessions();
    // Read after the list: a terminal that no longer waited for its tab there is named by now.
    // An older client publishes the workspace-level document only.
    const [document, workspaceDocument] = await Promise.all(
      [worktreeKey, undefined].map((key) => layoutGetCurrent(place.workspaceId, key)),
    );
    return { owner, listed, document, workspaceDocument };
  };
  let opensInOwnTab = false;
  try {
    const answer = await withTimeout(ask(), WORKTREE_PANES_TIMEOUT_MS, "Terminal list read");
    if (!answer) return null;
    const { owner, listed: { sessions, completeness }, document, workspaceDocument } = answer;
    const ownTab = document && { ...document, tabs: document.tabs.filter((tab) => tab.id === options.tabId) };
    // Nothing is taken before each terminal this tab may be waiting for was looked at.
    const tabWaits = ownTab !== null && namesSession(ownTab, (id) => id !== "" && !isShownInPane(id, options.getSessions()));
    let free: SpawnTerminalResult | null = null;
    const rows = ownerLayoutSessions(sessions, worktreeKey, project.repoRoot, worktreePath, options.worktreePaths);
    for (const [index, row] of rows.entries()) {
      if (!row.inWorktree || !row.running || row.background) continue;
      const { target, cwd, cols, rows: lines, continuity } = sessions[index];
      if (continuity?.awaitsTabIn) continue;
      const sessionId = await pairedTerminalReattach({ ...owner.context, target }, place.workspaceId);
      if (isShownInPane(sessionId, options.getSessions())) continue;
      const names = (shared: SharedLayout | null) => shared !== null && namesSession(shared, (id) => id === sessionId
        || (id.startsWith(PENDING_PANE_PREFIX) && [row.sessionId, row.recoveredFrom].some((pane) => pane && id.endsWith(pane))));
      opensInOwnTab ||= names(ownTab);
      if (names(document) || names(workspaceDocument) || free || !options.claim(sessionId)) continue;
      free = {
        sessionId, daemonEpoch: target.daemonEpoch,
        session: { sessionId, cwd: cwd.startsWith("/") ? cwd : null, cols, rows: lines, running: true, incarnation: null },
      };
      if (!tabWaits) break;
    }
    if (free && !opensInOwnTab) {
      const incarnation = (await describeTerminal(free.sessionId))?.incarnation ?? null;
      return { ...free, session: { ...free.session, incarnation } };
    }
    if (completeness !== "complete") throw new Error("The machine could not list all its terminals");
  } catch (error) {
    refuseUnlessOlderDaemon(error);
    return null;
  }
  if (opensInOwnTab) throw { code: "TERMINAL_OPENS_FROM_LAYOUT", message: TERMINAL_OPENS_FROM_LAYOUT_COPY };
  return null;
}

function namesSession(document: SharedLayout, isSession: (backendSessionId: string) => boolean): boolean {
  let named = false;
  for (const tab of document.tabs) {
    if (tab.paneTree) forEachSharedLeaf(tab.paneTree, (leaf) => { named ||= isSession(leaf.backendSessionId); });
  }
  return named;
}
