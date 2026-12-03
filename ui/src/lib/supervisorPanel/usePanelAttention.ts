// The daemon's attention group per backend session, read from the same supervisor panel snapshot
// and `panel.session` frames the panel renders, so the sidebar, tabs and panel draw one judgment.
import { useRef } from "react";

import { attentionBySessionIdOf, type AttentionBySessionId } from "../attentionGroup";
import { useSessionStatusSnapshot } from "../sessionStatusStore";
import type { PanelEvent, PanelSnapshot } from "./contract";

export type PanelAttentionSource = {
  load?: () => Promise<PanelSnapshot>;
  subscribe?: (handler: (event: PanelEvent) => void) => Promise<() => void>;
};

const EMPTY: AttentionBySessionId = {};

export function sameAttentionMap(prev: AttentionBySessionId, next: AttentionBySessionId): boolean {
  if (prev === next) return true;
  const prevKeys = Object.keys(prev);
  const nextKeys = Object.keys(next);
  if (prevKeys.length !== nextKeys.length) return false;
  for (const key of prevKeys) {
    if (!Object.prototype.hasOwnProperty.call(next, key)) return false;
    if (prev[key]?.group !== next[key]?.group) return false;
  }
  return true;
}

export function usePanelAttention(source: PanelAttentionSource = {}): AttentionBySessionId {
  const snapshot = useSessionStatusSnapshot(source);
  const previous = useRef<AttentionBySessionId>(EMPTY);
  const next = attentionBySessionIdOf(snapshot.sessions);
  if (!sameAttentionMap(previous.current, next)) previous.current = next;
  return previous.current;
}
