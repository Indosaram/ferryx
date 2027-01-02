import { useMemo } from "react";

import { hostOf } from "../../worktrees/opener";
import { placeOf, placesOf } from "../../worktrees/places";
import { type Place, type SessionTarget, targetOf } from "../../worktrees/target";
import { useFleetState, useWorktrees } from "../../worktrees/WorktreesProvider";
import type { Launched, Where } from "./launch";

export type At = {
  readonly place: Place;
  /** Where its sessions start: the computer that hosts it. Null while that one is away. */
  readonly where: Where | null;
  target(started: Extract<Launched, { state: "started" }>): SessionTarget;
};

/** The worktree with this key, or the one that holds the session. */
export function useWhere(machine: string, { worktree, session }: { readonly worktree?: string; readonly session?: string }): At | null {
  const fleetState = useFleetState();
  const { fleet } = useWorktrees();
  return useMemo(() => {
    const section = fleetState.sections.find(({ key }) => key === machine);
    const place = worktree !== undefined ? placeOf(section, worktree) : section ? ([...placesOf(section).values()].find(({ sessions }) => sessions.some(({ sessionId }) => sessionId === session)) ?? null) : null;
    if (!place) return null;
    const host = hostOf(place, fleetState);
    const computer = fleet.computer(host.section.key);
    return { place, where: computer && !host.locked ? { computer, name: host.section.name, node: host.node } : null, target: ({ session: started }) => targetOf(host, started) };
  }, [fleetState, fleet, machine, worktree, session]);
}
