// How many decisions the Supervisor panel holds for the owner, read from the same snapshot and
// `panel.*` events the panel renders, so a surface outside the panel (the collapsed sidebar's
// badge) counts exactly the cards the panel shows.
import { useSessionStatusSnapshot } from "../sessionStatusStore";
import type { PanelEvent, PanelSnapshot } from "./contract";
import { buildPanelView } from "./model";

export type PanelDecisionSource = {
  load?: () => Promise<PanelSnapshot>;
  subscribe?: (handler: (event: PanelEvent) => void) => Promise<() => void>;
};

/** Decision cards the panel renders for this snapshot (`buildPanelView`); the setup state shows none. */
export function panelDecisionCount(snapshot: PanelSnapshot, nowMs = Date.now()): number {
  if (snapshot.setupRequired || !Array.isArray(snapshot.decisions)) return 0;
  return buildPanelView(snapshot, { nowMs }).decisions.length;
}

export function usePanelDecisionCount(source: PanelDecisionSource = {}): number {
  return panelDecisionCount(useSessionStatusSnapshot(source));
}
