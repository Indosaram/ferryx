import { useEffect, useRef, useState, useSyncExternalStore } from "react";

import { useEngine } from "../../connection/ConnectionProvider";
import { useRosterState } from "../machines/MachinesProvider";
import { SLOW_MS } from "./fleet";
import { type Found, findSession } from "./places";
import { createReadMarks } from "./readMarks";
import { type SessionTarget, targetOf } from "./target";
import { useFleetState, useWorktrees } from "./WorktreesProvider";

export type OpenSession =
  | ({ readonly kind: "open" } & Found)
  /** The computer has not listed it yet; `slow` once that takes long. */
  | { readonly kind: "opening"; readonly slow: boolean }
  /** The computer listed all its sessions, and this one is not among them. */
  | { readonly kind: "gone" };

/** The session that a screen is for, followed from the list of its computer. */
export function useSession(target: SessionTarget): OpenSession {
  const { clock } = useWorktrees();
  const { sections } = useFleetState();
  const { read } = useRosterState();
  const section = sections.find(({ key }) => key === target.machine);
  const found = findSession(section, target);
  // While its computer is read again or drops out, what was seen last stays on the screen.
  const last = useRef<Found | null>(null);
  const ended = section ? section.state === "ok" && section.sessions?.completeness === "complete" : read === "done";
  if (found) last.current = found;
  else if (ended || last.current?.place.section.key !== target.machine || last.current?.session.sessionId !== target.sessionId) last.current = null;
  const [slow, setSlow] = useState(false);
  const waiting = !found && !ended;
  useEffect(() => {
    setSlow(false);
    return waiting ? clock.after(SLOW_MS, () => setSlow(true)) : undefined;
  }, [clock, waiting, target.machine, target.sessionId]);
  if (found) return { kind: "open", ...found };
  if (ended) return { kind: "gone" };
  const seen = last.current;
  return seen && section ? { kind: "open", session: seen.session, place: { ...seen.place, section } } : { kind: "opening", slow };
}

/** While the person looks at a session its result counts as read, here and on the computer. */
export function useViewed(open: OpenSession, focused: boolean): void {
  const { fleet } = useWorktrees();
  const { app } = useEngine();
  const visible = useSyncExternalStore(app.subscribe, app.visible);
  const viewing = open.kind === "open" && focused && visible && open.place.section.state !== "away";
  const machine = open.kind === "open" ? open.place.section.key : null;
  const sessionId = open.kind === "open" ? open.session.sessionId : null;
  const workspaceId = open.kind === "open" ? open.place.node.workspaceId : null;
  const worktreeSlug = open.kind === "open" ? open.place.node.worktreeSlug : null;
  const worktreePath = open.kind === "open" ? open.place.node.path : null;
  const marks = open.kind === "open" && open.place.section.capabilities.includes("workspaceViewV1");
  const done = open.kind === "open" && open.session.activityState === "done";
  const computer = machine === null ? null : fleet.computer(machine);
  useEffect(() => {
    if (viewing && done && sessionId !== null) computer?.seen(sessionId);
  }, [computer, viewing, done, sessionId]);
  useEffect(() => {
    if (!viewing || !marks || !computer || sessionId === null || workspaceId === null) return;
    return createReadMarks(computer, { workspaceId, worktreeSlug, worktreePath, sessionId });
  }, [computer, viewing, marks, sessionId, workspaceId, worktreeSlug, worktreePath]);
}

/** Remembers the session that is open, for the next start and for the other devices of the account. */
export function useRemembered(open: OpenSession): void {
  const { last } = useWorktrees();
  const found = open.kind === "open" ? open : null;
  const key = found && `${found.place.section.key}/${found.session.sessionId}`;
  const newest = useRef(found);
  newest.current = found;
  useEffect(() => {
    const { current } = newest;
    if (current) last.opened({ target: targetOf(current.place, current.session), machineId: current.place.section.machineId, worktreeLabel: current.place.label });
  }, [last, key]);
}
