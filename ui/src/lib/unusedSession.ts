import { reachesBySsh } from "./sshReach";
import { invoke } from "@tauri-apps/api/core";
import { forEachSharedLeaf, ownerLayoutSessions, ownerWorkspaceId, withUnplacedSessions, wireWorktreeKey, type SharedLayout } from "../state/layoutSync";
import { remoteHostStore } from "../state/remoteHostStore";
import { listWorkspaceSnapshots } from "../state/workspaceSnapshotCache";
import { findListedProject, listedProjects } from "./effectiveProjects";
import { createPairedDaemonProjectAdapter, PairedOperationError, type PairedDaemonProjectAdapter } from "./pairedDaemonProject";
import { nativePairedHostCommands, pairedHostInventory } from "./pairedHostInventory";
import { paneContinuityNotice, paneContinuitySupport, paneRetryRefusal } from "./paneContinuity";
import { isPairedProxySessionId, isPendingSshSessionId } from "./remoteProject";
import { switchDebug } from "./switchDebug";
import { describeTerminal, layoutGetCurrent, pairedTerminalReattach, toIpcError, type SpawnTerminalResult } from "./tauri";
import type { PaneContinuity, RegisteredProject, TerminalSession, Worktree } from "./types";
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

function shownInPanes(sessions: Readonly<Record<string, TerminalSession>>): (string | null)[] {
  return [sessions, ...listWorkspaceSnapshots().map(([, state]) => state.sessions)]
    .flatMap((candidates) => Object.values(candidates).map((session) => session.backendSessionId));
}

function isShownInPane(backendSessionId: string, sessions: Readonly<Record<string, TerminalSession>>): boolean {
  return shownInPanes(sessions).includes(backendSessionId);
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

/** The document of the worktree a pane is in. A branch of another project id names that id beside the slug. */
function placeKey({ workspaceId, worktree, worktreePath }: SessionPlace, project: RegisteredProject | undefined): string {
  const ownerId = ownerWorkspaceId(project) ?? workspaceId;
  const identity = worktree?.wsId === ownerId ? worktree : null;
  return wireWorktreeKey({ identity, path: worktreePath ?? "" }, project?.repoRoot, ownerId) ?? "main";
}

async function readSharedLayouts(backendSessionId: string, place: SessionPlace): Promise<boolean> {
  const project = findListedProject(place.workspaceId);
  // An older client publishes the workspace-level document only.
  const keys = [...new Set([placeKey(place, project), undefined])];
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
  const project = findListedProject(workspaceId);
  const worktreeKey = wireWorktreeKey(worktree, project?.repoRoot, ownerWorkspaceId(project) ?? workspaceId) ?? "main";
  try {
    const reading = read(workspaceId, { worktreeKey, worktreePath: worktree.path, worktreePaths });
    const layout = await withTimeout(reading, WORKTREE_PANES_TIMEOUT_MS, "Shared layout read");
    return layout !== null && hasTerminals(layout);
  } catch (error) {
    refuseUnlessOlderDaemon(error);
    return false;
  }
}

/** The refusal to replace the pane's own terminal, which stopped and which its server could not start again. */
export const TERMINAL_HELD = "TERMINAL_HELD";

/** Why a terminal is still stopped after the server was asked to start it again. */
function heldTerminalCopy(continuity: PaneContinuity | null | undefined, refusal: unknown): string {
  const { code, details } = toIpcError(refusal);
  if (code === "UNSUPPORTED_CAPABILITY") {
    return "This pane's terminal stopped, and the Ferryx on the server is too old to start it again. Update Ferryx there, or start a new shell in this pane.";
  }
  const reason = paneContinuityNotice({ lifecycle: "exited", continuity: continuity ?? undefined }) ?? "This pane's terminal stopped.";
  // An agent that still runs is named, with what to do about it.
  if (details?.survivorPid !== undefined || details?.survivorCommand !== undefined) return paneRetryRefusal(code, details, reason);
  return `${reason} The server was asked to start it again, but it is still stopped. Retry, or start a new shell in this pane.`;
}

const TERMINAL_STILL_STARTING_COPY =
  "A terminal in this worktree is still starting on the server, so Ferryx didn't start another one. Try again in a few seconds.";

function refuseUnlessOlderDaemon(error: unknown): void {
  const { code, message } = toIpcError(error);
  // An older local daemon never says it, so waiting for its answer would keep the worktree shut.
  if (code === "DAEMON_UPGRADE_REQUIRED") return;
  throw { code: WORKTREE_PANES_UNKNOWN, message: WORKTREE_PANES_UNKNOWN_COPY, details: { cause: code, reason: message } };
}

/** The Ferryx on an SSH machine; null when the machine has none. Ask for its current layout first: that links it. */
async function linkedOwner(sshHostId: string): Promise<PairedDaemonProjectAdapter | null> {
  const linked = (await nativePairedHostCommands.list()).find((host) => reachesBySsh(host, sshHostId));
  if (!linked) return null;
  const { hostId, generation } = linked;
  if (remoteHostStore.getState().hosts[hostId]?.generation !== generation) await pairedHostInventory.refresh();
  return createPairedDaemonProjectAdapter({ hostId, generation });
}

/** The owner's id of the terminal behind `id`; null when the local service no longer knows it. */
async function ownerSessionIdOf(id: string): Promise<string | null> {
  return invoke<string | null>("cmd_paired_session_owner", { sessionId: id }).catch((error: unknown) => {
    if (toIpcError(error).details?.reason === "pairedSessionUnavailable") return null;
    throw error;
  });
}

type UnboundPane = SessionPlace & Partial<Pick<TerminalSession, "id" | "lastBackendSessionId">>;

/**
 * The terminal an SSH pane without one attaches to instead of starting a shell, in this order: the
 * one it had last, the one the shared layout shows in its place, and one that nobody shows. Null
 * when none of them runs or the machine has no Ferryx: a shell may start.
 *
 * A terminal that a document names, that another pane here shows or had last, or that a supervisor
 * runs for itself is left alone. When the pane's own terminal stopped and the owner keeps it, the
 * owner is asked once to start it again: {@link TERMINAL_HELD} says why it is still stopped. Rejects with TERMINAL_STILL_STARTING while the owner restores one or
 * gives the desktop that opened it time to name it, which the owner ends by itself, and with
 * {@link WORKTREE_PANES_UNKNOWN} when the machine does not say what runs there.
 */
export async function adoptUnshownTerminal(pane: UnboundPane, options: {
  worktreePaths: readonly string[];
  /** Where the pane is in the layout. */
  at?: { tabId: string; leafId: string };
  getSessions: () => Readonly<Record<string, TerminalSession>>;
  /** Reserves the terminal, named by its machine and owner id, for the caller; false when another has it. */
  claim: (terminal: string) => boolean;
}, asked: { sessionId: string; refusal: unknown } | null = null): Promise<SpawnTerminalResult | null> {
  const project = findListedProject(pane.workspaceId);
  if (project?.target?.kind !== "ssh") return null;
  const { hostId } = project.target;
  const worktreePath = pane.worktreePath || undefined;
  const worktreeKey = placeKey({ ...pane, worktreePath: worktreePath ?? project.repoRoot }, project);
  const lastId = pane.lastBackendSessionId ?? null;
  const ask = async () => {
    await layoutGetCurrent(pane.workspaceId, worktreeKey);
    const owner = await linkedOwner(hostId);
    if (!owner) return null;
    const listed = await owner.sessions();
    // Read after the list: a terminal that no longer waited for its tab there is named by now.
    // An older client publishes the workspace-level document only.
    const [documents, lastOwnerId] = await Promise.all([
      Promise.all([worktreeKey, undefined].map((key) => layoutGetCurrent(pane.workspaceId, key))),
      lastId === null ? null : ownerSessionIdOf(lastId),
    ]);
    // Rows carry the owner's ids, so the proxies named here are translated to those. Asking for a
    // row's own proxy would install one, which can take control of a terminal no pane here shows.
    const named = new Set([
      ...documents.flatMap((document) => (document ? namedSessions(document) : [])),
      ...shownInPanes(options.getSessions()),
      ...Object.values(options.getSessions()).map((session) => session.lastBackendSessionId),
    ]);
    const proxyOwners = new Map(await Promise.all([...named].filter(isPairedProxySessionId)
      .map(async (id) => [id!, await ownerSessionIdOf(id!)] as const)));
    return { owner, listed, documents, lastOwnerId, proxyOwners };
  };
  let isStarting = false;
  let held: { owner: PairedDaemonProjectAdapter; sessionId: string; continuity: PaneContinuity | null | undefined } | null = null;
  try {
    const answer = await withTimeout(ask(), WORKTREE_PANES_TIMEOUT_MS, "Terminal list read");
    if (!answer) return null;
    const { owner, listed: { sessions, completeness }, documents, lastOwnerId, proxyOwners } = answer;
    const leafHere = documents.flatMap((document) => document?.tabs ?? [])
      .find((tab) => tab.paneTree && tab.id === options.at?.tabId)?.paneTree ?? null;
    const candidates: { running: boolean; index: number; isLast: boolean; isHere: boolean; isFree: boolean; isYoung: boolean }[] = [];
    const rows = ownerLayoutSessions(sessions, worktreeKey, project.repoRoot, worktreePath, options.worktreePaths);
    for (const [index, row] of rows.entries()) {
      const { continuity } = sessions[index];
      if (!row.running && !row.held) continue;
      const ownerIds = [row.sessionId, row.recoveredFrom].filter((id): id is string => Boolean(id));
      const isPending = (id: string) => isPendingSshSessionId(id) && ownerIds.some((ownerId) => id.endsWith(ownerId));
      const showsAt = (isThis: (id: string) => boolean) => {
        let shows = false;
        if (leafHere) forEachSharedLeaf(leafHere, (leaf) => { shows ||= leaf.leafId === options.at?.leafId && isThis(leaf.backendSessionId); });
        return shows;
      };
      const wasShownHere = (asked !== null && ownerIds.includes(asked.sessionId))
        || (lastId !== null && (isPending(lastId) || (lastOwnerId !== null && ownerIds.includes(lastOwnerId))));
      // A stopped one is this pane's own or nobody's here; the document may know it under a newer id.
      if (!wasShownHere && (row.running ? !row.inWorktree || row.background : !showsAt(isPending))) continue;
      const isProxy = (id: string) => row.running && proxyOwners.get(id) === row.sessionId;
      if (shownInPanes(options.getSessions()).some((id) => id !== null && isProxy(id))) continue;
      const isThis = (id: string) => isProxy(id) || isPending(id);
      const isNamed = documents.some((document) => document !== null && namesSession(document, isThis));
      // That pane attaches to it on its own Retry.
      const isLastOfAnother = Object.values(options.getSessions()).some((session) =>
        session.id !== pane.id && !session.backendSessionId && Boolean(session.lastBackendSessionId && isThis(session.lastBackendSessionId)));
      candidates.push({
        running: row.running, index, isLast: wasShownHere, isHere: showsAt(isThis),
        // One that waits for no tab was named by some desktop, or its owner cannot tell.
        isFree: Boolean(continuity?.awaitsTabIn) && !isNamed && !isLastOfAnother,
        isYoung: !continuity?.unclaimed,
      });
    }
    const own = candidates.find(({ isLast }) => isLast) ?? candidates.find(({ isHere }) => isHere);
    if (!own && completeness !== "complete") throw new Error("The machine could not list all its terminals");
    const free = candidates.filter(({ isFree }) => isFree);
    const taken = (own ? [own] : free.filter(({ isYoung }) => !isYoung))
      .find(({ running, index }) => running && options.claim(`${hostId}:${sessions[index].target.sessionId}`));
    if (taken) {
      const { target, cwd, cols, rows: lines } = sessions[taken.index];
      const sessionId = await pairedTerminalReattach({ ...owner.context, target }, pane.workspaceId);
      const incarnation = (await describeTerminal(sessionId))?.incarnation ?? null;
      if (isShownInPane(sessionId, options.getSessions())) throw new Error("Another pane showed the terminal meanwhile");
      return {
        sessionId, daemonEpoch: target.daemonEpoch,
        session: { sessionId, cwd: cwd.startsWith("/") ? cwd : null, cols, rows: lines, running: true, incarnation },
      };
    }
    if (own && !own.running && sessions[own.index].continuity?.state !== "restoring") {
      held = { owner, sessionId: rows[own.index].sessionId, continuity: sessions[own.index].continuity };
    }
    isStarting = own ? !own.running : free.some(({ isYoung }) => isYoung);
  } catch (error) {
    refuseUnlessOlderDaemon(error);
    return null;
  }
  if (held) {
    const { owner, sessionId, continuity } = held;
    if (asked) throw { code: TERMINAL_HELD, message: heldTerminalCopy(continuity, asked.refusal) };
    const refusal = await owner.restorePane(sessionId).then(() => null, (error: unknown) => error);
    // What the machine lists now decides: a lost answer may hide a restore that worked.
    return adoptUnshownTerminal(pane, options, { sessionId, refusal });
  }
  if (isStarting) throw { code: "TERMINAL_STILL_STARTING", message: TERMINAL_STILL_STARTING_COPY };
  return null;
}

/**
 * Closes the terminal an SSH pane had last when its owner holds it stopped, so that the owner cannot
 * start it again beside the one that replaced it. One that runs is left alone: another desktop may
 * show it. The owner ends an agent that outlived the pane as part of the close.
 */
export async function closeHeldTerminal(
  pane: UnboundPane, getSessions: UnusedSessionOptions["getSessions"], close: UnusedSessionOptions["close"],
): Promise<void> {
  const target = findListedProject(pane.workspaceId)?.target;
  const lastId = pane.lastBackendSessionId;
  if (target?.kind !== "ssh" || !lastId || isShownInPane(lastId, getSessions())) return;
  const isHeld = async () => {
    const owner = await linkedOwner(target.hostId);
    if (!owner) return false;
    const [{ sessions }, ownerId] = await Promise.all([owner.sessions(), ownerSessionIdOf(lastId)]);
    return sessions.some(({ target: { sessionId }, running, continuity }) =>
      !running && (continuity?.state === "interrupted" || continuity?.state === "failed") &&
      [sessionId, continuity.recoveredFrom].some((id) =>
        Boolean(id) && (id === ownerId || (isPendingSshSessionId(lastId) && lastId.endsWith(id!)))));
  };
  if (await withTimeout(isHeld(), WORKTREE_PANES_TIMEOUT_MS, "Terminal list read")) await close(lastId);
}

function namedSessions(document: SharedLayout): string[] {
  const named: string[] = [];
  for (const tab of document.tabs) {
    if (tab.paneTree) forEachSharedLeaf(tab.paneTree, (leaf) => { named.push(leaf.backendSessionId); });
  }
  return named;
}

function namesSession(document: SharedLayout, isSession: (backendSessionId: string) => boolean): boolean {
  return namedSessions(document).some(isSession);
}
