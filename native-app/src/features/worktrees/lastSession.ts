// The session that was open last, on this phone or on another device of the account.
import type { LastTarget } from "../../../modules/ferryx-migration";
import { createPointerReader, createPublisher, type Inventory, type PointerState, resolveRestore } from "../../connection/continuity";
import type { ContinuityPointer, NetworkPort } from "../../connection/types";
import type { ContinuityPorts } from "../../connection/continuity";
import { strings } from "../../strings";
import type { FleetState, Section } from "./fleet";
import { findSession, placesOf } from "./places";
import { type SessionTarget, targetOf } from "./target";

export type LastSessionPorts = {
  readonly continuity: ContinuityPorts;
  readonly network: NetworkPort;
  readonly stored: { lastTarget(): LastTarget | null; setLastTarget(target: LastTarget): void };
  readonly say: (message: string) => void;
};
export type Opened = { readonly target: SessionTarget; readonly machineId: string; readonly worktreeLabel: string | null };
export type LastSession = ReturnType<typeof createLastSession>;

const same = (a: LastTarget | null, b: LastTarget | null) => a?.machineId === b?.machineId && a?.workspaceId === b?.workspaceId && a?.worktreeSlug === b?.worktreeSlug && a?.sessionId === b?.sessionId;
const fromPointer = (pointer: ContinuityPointer | null): LastTarget | null =>
  pointer?.machineId && pointer.workspaceId ? { machineId: pointer.machineId, workspaceId: pointer.workspaceId, worktreeSlug: pointer.worktreeSlug, worktreeLabel: null, sessionId: pointer.sessionId } : null;

export function createLastSession({ continuity, network, stored, say }: LastSessionPorts) {
  const listeners = new Set<() => void>();
  const publisher = createPublisher(continuity);
  /** What this phone knows without asking; the account's answer takes over once it is there. */
  let last = stored.lastTarget();
  let chosenHere = false;
  const reader = createPointerReader({ ...continuity, network }, (state: PointerState) => {
    // An answer that was asked for before the person chose a session here is out of date.
    if (state.kind !== "known" || chosenHere) return;
    const known = fromPointer(state.pointer);
    if (!known || same(known, last)) return;
    last = known;
    stored.setLastTarget(known);
    for (const listener of [...listeners]) listener();
  });
  void reader.read();

  return {
    target: () => last,
    subscribe(listener: () => void) {
      listeners.add(listener);
      return () => void listeners.delete(listener);
    },
    /** The person opened a session. Their other devices are told. */
    opened({ target: { workspaceId, worktreeSlug, sessionId }, machineId, worktreeLabel }: Opened): void {
      const chosen: LastTarget = { machineId, workspaceId, worktreeSlug, worktreeLabel, sessionId };
      chosenHere = true;
      if (same(chosen, last)) return;
      last = chosen;
      stored.setLastTarget(chosen);
      for (const listener of [...listeners]) listener();
      void publisher.begin().publish({ machineId, workspaceId, worktreeSlug, sessionId }).then((result) => {
        if (result === "newer-elsewhere") say(strings.lastSession.newerElsewhere);
        if (result === "failed") say(strings.lastSession.notSaved);
      });
    },
    dispose() {
      publisher.invalidate();
      reader.dispose();
    },
  };
}

export type Resume = {
  readonly title: string;
  /** Why it cannot be opened now; null when it can. */
  readonly obstacle: string | null;
  readonly target: SessionTarget | null;
};

function inventoryOf({ sections, reading }: FleetState): Inventory {
  return {
    loaded: reading !== "first" && reading !== "slow",
    failed: false,
    computer(machineId) {
      const section = sections.find((one) => one.machineId === machineId);
      if (!section) return null;
      const places = [...placesOf(section).values()];
      const { sessions } = section;
      return {
        online: section.state !== "away",
        state: section.model ? "ready" : section.state === "failed" ? "failed" : "loading",
        hasWorktree: (workspaceId, slug) => places.some(({ node }) => node.workspaceId === workspaceId && node.worktreeSlug === slug),
        ...(sessions && { sessions: {
          complete: sessions.completeness === "complete",
          running: ({ sessionId }) => {
            const found = findSession(section, { sessionId, daemonEpoch: null });
            return found ? { daemonEpoch: found.session.daemonEpoch ?? "" } : null;
          },
        } }),
      };
    },
  };
}

/** What home offers to continue; null while there is nothing to offer. */
export function resumeOf(last: LastTarget | null, fleet: FleetState): Resume | null {
  if (!last?.sessionId) return null;
  const pointer = { machineId: last.machineId, workspaceId: last.workspaceId, worktreeSlug: last.worktreeSlug, sessionId: last.sessionId, revision: 0 };
  const section: Section | undefined = fleet.sections.find((one) => one.machineId === last.machineId);
  const found = findSession(section, { sessionId: last.sessionId, daemonEpoch: null });
  const title = found?.place.label ?? last.worktreeLabel ?? last.worktreeSlug ?? section?.name ?? last.machineId;
  const restore = resolveRestore({ kind: "known", pointer }, inventoryOf(fleet));
  switch (restore.kind) {
    case "session-alive":
      return found && { title: found.session.threadTitle ?? found.session.title ?? title, obstacle: null, target: targetOf(found.place, found.session) };
    // A session that ended or a computer that was removed leaves nothing to continue.
    case "absent":
    case "session-gone":
    case "worktree-gone":
    case "machine-unknown":
      return null;
    case "loading":
    case "grant-missing":
    case "machine-offline":
    case "inventory-incomplete":
    case "network-error":
      return { title, obstacle: strings.lastSession[restore.kind], target: null };
  }
}
