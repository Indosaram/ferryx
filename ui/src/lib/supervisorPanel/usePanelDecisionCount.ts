// How many decisions the Supervisor panel holds for the owner, read from the same snapshot and
// `panel.*` events the panel renders, so a surface outside the panel (the collapsed sidebar's
// badge) counts exactly the cards the panel shows.
import { useSessionStatusSnapshot } from "../sessionStatusStore";
import type { PanelEvent, PanelSnapshot } from "./contract";
import { validateEscalation } from "./model";

export type PanelDecisionSource = {
  load?: () => Promise<PanelSnapshot>;
  subscribe?: (handler: (event: PanelEvent) => void) => Promise<() => void>;
};

/**
 * Decision cards the panel would render for this snapshot: one per session, invalid escalations
 * are not cards (the same rule as `buildPanelView`), and the setup state shows none.
 */
export function panelDecisionCount(snapshot: PanelSnapshot): number {
  if (snapshot.setupRequired || !Array.isArray(snapshot.decisions)) return 0;
  const refs = new Set<string>();
  for (const decision of snapshot.decisions) {
    if (validateEscalation(decision) === null) refs.add(decision.sessionRef);
  }
  return refs.size;
}

export function usePanelDecisionCount(source: PanelDecisionSource = {}): number {
  return panelDecisionCount(useSessionStatusSnapshot(source));
}
