import { invoke } from "@tauri-apps/api/core";
import { forEachSharedLeaf, wireWorktreeKey, type SharedLayout } from "../state/layoutSync";
import { remoteHostStore } from "../state/remoteHostStore";
import { listWorkspaceSnapshots } from "../state/workspaceSnapshotCache";
import { findListedProject } from "./effectiveProjects";
import { createPairedDaemonProjectAdapter, PairedOperationError } from "./pairedDaemonProject";
import { switchDebug } from "./switchDebug";
import { layoutGetCurrent } from "./tauri";
import type { TerminalSession } from "./types";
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

async function readSharedLayouts(backendSessionId: string, place: SessionPlace): Promise<boolean> {
  const project = findListedProject(place.workspaceId);
  const key = wireWorktreeKey(
    { path: place.worktreePath ?? "", ...(place.worktree ? { identity: place.worktree } : {}) },
    project?.repoRoot,
  );
  // An older client publishes the workspace-level document only.
  const keys = [...new Set([key ?? "main", undefined])];
  if (project?.target?.kind !== "pairedDaemon") {
    const documents = await Promise.all(keys.map((worktreeKey) => layoutGetCurrent(place.workspaceId, worktreeKey)));
    return documents.some((document) => document !== null && namesSession(document, backendSessionId));
  }
  const { hostId } = project.target;
  const generation = remoteHostStore.getState().hosts[hostId]?.generation;
  const { remoteWorkspaceId } = project;
  if (!generation || !remoteWorkspaceId) throw new Error("The paired computer is not available");
  const adapter = createPairedDaemonProjectAdapter({ hostId, generation });
  await adapter.capabilities();
  // The owner's document names its own session, never this computer's proxy id for it.
  const owner = await invoke<string | null>("cmd_paired_session_owner", { sessionId: backendSessionId });
  if (!owner) throw new Error("The owner's session id is not known");
  try {
    const answers = await Promise.all(keys.map((worktreeKey) => adapter.layoutGet(remoteWorkspaceId, undefined, worktreeKey)));
    return answers.some(({ layout }) => namesSession(layout, owner));
  } catch (error) {
    // A computer without shared layouts has no document that could name the session.
    if (error instanceof PairedOperationError && error.code === "UNSUPPORTED_CAPABILITY") return false;
    throw error;
  }
}

function namesSession(document: SharedLayout, backendSessionId: string): boolean {
  let named = false;
  for (const tab of document.tabs) {
    if (tab.paneTree) forEachSharedLeaf(tab.paneTree, (leaf) => { named ||= leaf.backendSessionId === backendSessionId; });
  }
  return named;
}
