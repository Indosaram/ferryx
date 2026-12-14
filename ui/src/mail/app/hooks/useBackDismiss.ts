import { useEffect, useRef } from "react";

import { useMailHost, useMailPaneVisible } from "../pane_scope";
import { isMobile } from "../utils/platform";

/**
 * One history entry per open mail layer (the open message, the folder drawer, settings), so the
 * phone's back gesture closes the topmost layer instead of leaving Mail.
 *
 * Entries are kept in push order. A popstate dismisses every live layer above the entry it landed
 * on, whatever order the listeners run in. A layer closed by its own button pops its entry; one
 * closed while a newer layer still sits above it is left as a dead entry that is skipped as soon
 * as history reaches it.
 *
 * `history.go` is asynchronous: until the popstate of a pop this module started arrives, history
 * still sits above where it is heading. A layer opened in that gap is written only after that
 * popstate, and the popstate itself dismisses nothing.
 */
interface LayerEntry {
  readonly id: number;
  /** Null once the layer closed without popping its own entry. */
  dismiss: (() => void) | null;
}

const entries: LayerEntry[] = [];
/** Layers opened while a pop of ours was in flight; their history entries are not written yet. */
const deferred: LayerEntry[] = [];
let pendingPops = 0;
let nextLayerId = 1;
let listening = false;

function currentLayerId(): number | undefined {
  const state = window.history.state as { mailLayerId?: unknown } | null;
  return typeof state?.mailLayerId === "number" ? state.mailLayerId : undefined;
}

function popHistory(steps: number) {
  pendingPops += 1;
  window.history.go(-steps);
}

function writeEntry(entry: LayerEntry) {
  const base = window.history.state && typeof window.history.state === "object" ? window.history.state : {};
  window.history.pushState({ ...base, mailLayer: true, mailLayerId: entry.id }, "");
}

/** Landed on a layer that already closed: step over it. */
function stepOverDeadEntry(): boolean {
  const currentId = currentLayerId();
  const index = entries.findIndex((entry) => entry.id === currentId);
  if (index < 0 || entries[index].dismiss !== null) return false;
  entries.splice(index, 1);
  popHistory(1);
  return true;
}

function handlePopState() {
  if (pendingPops > 0) {
    pendingPops -= 1;
    if (stepOverDeadEntry() || pendingPops > 0) return;
    for (const entry of deferred.splice(0)) writeEntry(entry);
    return;
  }
  // Ids grow in push order, so every entry newer than the one history landed on sits above it
  // (an entry this module no longer tracks is placed by its id all the same).
  const currentId = currentLayerId();
  let index = -1;
  if (currentId !== undefined) {
    for (let i = entries.length - 1; i >= 0; i -= 1) {
      if (entries[i].id <= currentId) {
        index = i;
        break;
      }
    }
  }
  const popped = entries.splice(index + 1);
  for (const entry of popped.reverse()) entry.dismiss?.();
  stepOverDeadEntry();
}

function pushLayer(dismiss: () => void): LayerEntry {
  if (!listening) {
    listening = true;
    window.addEventListener("popstate", handlePopState);
  }
  const entry: LayerEntry = { id: nextLayerId++, dismiss };
  entries.push(entry);
  if (pendingPops > 0) deferred.push(entry);
  else writeEntry(entry);
  return entry;
}

/** Drops a layer whose history entry was never written. */
function dropDeferred(entry: LayerEntry): boolean {
  const index = deferred.indexOf(entry);
  if (index < 0) return false;
  deferred.splice(index, 1);
  entries.splice(entries.indexOf(entry), 1);
  return true;
}

function releaseLayer(entry: LayerEntry) {
  if (dropDeferred(entry)) return;
  entry.dismiss = null;
  // Pop this entry together with any dead ones above it, but only while history still sits on
  // them; anything another surface pushed on top stays, and the dead entries are skipped later.
  let trailingDead = 0;
  for (let i = entries.length - 1; i >= 0 && entries[i].dismiss === null; i -= 1) trailingDead += 1;
  if (trailingDead === 0 || currentLayerId() !== entries[entries.length - 1].id) return;
  entries.splice(entries.length - trailingDead);
  popHistory(trailingDead);
}

/**
 * The layer stays open but its pane was hidden (the phone switched away from Mail): stop owning
 * the entry without moving history, so back neither returns to Mail nor closes what it hides.
 */
function abandonLayer(entry: LayerEntry) {
  if (dropDeferred(entry)) return;
  const index = entries.indexOf(entry);
  if (index >= 0) entries.splice(index, 1);
  if (currentLayerId() !== entry.id) return;
  const state: Record<string, unknown> = { ...(window.history.state as Record<string, unknown>) };
  delete state.mailLayer;
  delete state.mailLayerId;
  window.history.replaceState(state, "");
}

/** Back closes mail layers only on phone hosts, where back is a gesture users expect to do that. */
export function useBackDismissEnabled(): boolean {
  return useMailHost() === "remote-phone" || isMobile();
}

/**
 * While `enabled && open` (and the mail pane is on show), holds one history entry; back calls
 * `onDismiss`. When `open` turns false any other way (or the caller unmounts), the entry is popped
 * once without calling `onDismiss`. When the pane is hidden, the entry is let go without a pop.
 */
export function useBackDismiss(open: boolean, onDismiss: () => void, enabled: boolean): void {
  const dismissRef = useRef(onDismiss);
  dismissRef.current = onDismiss;
  const visible = useMailPaneVisible();
  const visibleRef = useRef(visible);
  visibleRef.current = visible;
  const entryRef = useRef<LayerEntry | null>(null);

  useEffect(() => {
    if (!enabled || !open || !visible || typeof window === "undefined") return undefined;
    const entry = pushLayer(() => {
      entryRef.current = null;
      dismissRef.current();
    });
    entryRef.current = entry;
    return () => {
      if (entryRef.current !== entry) return;
      entryRef.current = null;
      if (visibleRef.current) releaseLayer(entry);
      else abandonLayer(entry);
    };
  }, [open, enabled, visible]);
}
