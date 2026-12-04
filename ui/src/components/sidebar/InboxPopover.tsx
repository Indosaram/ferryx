import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { createPortal } from "react-dom";
import { X } from "lucide-react";

import { floatingSurface } from "../../lib/surface";
import type { PanelActions } from "../../lib/supervisorPanel/actions";
import type { PanelEvent, PanelSnapshot } from "../../lib/supervisorPanel/contract";
import { desktopPanelActions } from "../../lib/supervisorPanel/desktopActions";
import { selectUnifiedInboxItems, type UnifiedInboxItem } from "../../lib/attentionProjection";
import { isEpisodeOptimisticallyAcked, recordOptimisticAck, refreshSessionStatusStore, useSessionStatusSnapshot } from "../../lib/sessionStatusStore";
import { formatAttentionTime } from "../../features/ferryx/attention/attentionModel";
import { IconButton } from "../ui/IconButton";
import { useModalDialog } from "../useModalDialog";
import { LiveDecision } from "../supervisorPanel/LiveDecision";

export type InboxPopoverProps = {
  onClose: () => void;
  onFocusSession: (sessionRef: string) => void;
  load?: () => Promise<PanelSnapshot>;
  subscribe?: (handler: (event: PanelEvent) => void) => Promise<() => void>;
  actionsFor?: (input: { openSession: (sessionRef: string) => void; onChanged: () => void }) => PanelActions;
  now?: () => number;
  items?: readonly UnifiedInboxItem[];
  onFocusItem?: (item: UnifiedInboxItem) => void;
  onAcknowledgeItem?: (item: UnifiedInboxItem) => void;
  onAcknowledgeAll?: () => void;
};

/**
 * One unread queue for local, fleet and peer-window attention. Escalations use the same guarded
 * answer controls as the Supervisor panel, inline with the session that needs the owner.
 */
export function InboxPopover({
  onClose,
  onFocusSession,
  load,
  subscribe,
  actionsFor = desktopPanelActions,
  now = Date.now,
  items: providedItems,
  onFocusItem,
  onAcknowledgeItem,
  onAcknowledgeAll,
}: InboxPopoverProps) {
  const snapshot = useSessionStatusSnapshot({ load, subscribe });
  const [refreshed, setRefreshed] = useState<{ baseline: PanelSnapshot; next: PanelSnapshot } | null>(null);
  const [dismissed, setDismissed] = useState<ReadonlySet<string>>(() => new Set());
  const [host, setHost] = useState<HTMLElement | null>(null);
  const [position, setPosition] = useState<{ left: number; top: number } | null>(null);
  const [tick, setTick] = useState(() => now());
  const loadRef = useRef(load);
  loadRef.current = load;
  const snapshotRef = useRef(snapshot);
  snapshotRef.current = snapshot;
  const reloadSeq = useRef(0);

  const { dialogRef } = useModalDialog({ onEscape: onClose });

  // Portalled to <body> so the popup sits above the sidebar's scroller; role="dialog" is what
  // makes a native terminal surface yield to it.
  useLayoutEffect(() => {
    const element = document.createElement("div");
    element.setAttribute("data-testid", "inbox-popover-host");
    document.body.appendChild(element);
    setHost(element);
    return () => {
      element.remove();
    };
  }, []);

  // The sidebar clips its own children, so the popup cannot be a child of the button. It opens
  // beside the button it belongs to instead of at the window's right edge, and flips to the
  // button's left when the window has no room on the right.
  useLayoutEffect(() => {
    const trigger = document.querySelector<HTMLElement>('[data-testid="inbox-open-button"]');
    if (!trigger) return;
    const rect = trigger.getBoundingClientRect();
    const margin = 8;
    const width = Math.min(380, window.innerWidth - margin * 2);
    const right = rect.right + margin;
    const left = right + width <= window.innerWidth - margin ? right : Math.max(margin, rect.left - width - margin);
    setPosition({ left, top: Math.min(rect.bottom + 6, Math.max(margin, window.innerHeight - 120)) });
  }, []);


  // Ages ("waiting 23 min") move without an event; one slow tick keeps them honest.
  useEffect(() => {
    const timer = window.setInterval(() => setTick(now()), 30_000);
    return () => window.clearInterval(timer);
  }, [now]);

  // Default live mode refreshes the shared store, never creates a second panel subscription.
  const reload = useCallback(() => {
    const read = loadRef.current;
    if (!read) { void refreshSessionStatusStore(); return; }
    const seq = ++reloadSeq.current;
    const baseline = snapshotRef.current;
    void read().then((next) => {
      if (seq === reloadSeq.current) setRefreshed({ baseline, next });
    }, (error: unknown) => console.warn("inbox refresh failed", error));
  }, []);

  const actions = useMemo(() => actionsFor({ openSession: onFocusSession, onChanged: reload }), [actionsFor, onFocusSession, reload]);

  const occurrence = (item: UnifiedInboxItem) => JSON.stringify([item.key, item.promptId ?? item.episodeId]);
  const items = (providedItems ?? selectUnifiedInboxItems({ snapshot: refreshed?.baseline === snapshot ? refreshed.next : snapshot, nowMs: tick }))
    .filter((item) => !dismissed.has(occurrence(item))
      && !isEpisodeOptimisticallyAcked(item.sessionRef ?? item.key, item.promptId ? undefined : item.episodeId, item.promptId));
  const acknowledge = (item: UnifiedInboxItem) => {
    recordOptimisticAck(item.sessionRef ?? item.key, item.episodeId, item.promptId);
    setDismissed((current) => new Set([...current, occurrence(item)]));
    onAcknowledgeItem?.(item);
  };
  const acknowledgeAll = () => {
    for (const item of items) {
      recordOptimisticAck(item.sessionRef ?? item.key, item.episodeId, item.promptId);
    }
    setDismissed((current) => new Set([...current, ...items.map(occurrence)]));
    if (onAcknowledgeAll) onAcknowledgeAll();
    else for (const item of items) onAcknowledgeItem?.(item);
  };
  const focus = (item: UnifiedInboxItem) => {
    if (onFocusItem) onFocusItem(item);
    else if (item.sessionRef) onFocusSession(item.sessionRef);
  };

  if (!host) return null;
  return createPortal(
    <div
      ref={dialogRef}
      role="dialog"
      aria-modal="true"
      aria-label="Inbox"
      data-testid="inbox-popover"
      style={position ? { left: position.left, top: position.top } : undefined}
      className={floatingSurface(
        "fixed z-50 flex max-h-[70vh] w-[380px] max-w-[calc(100vw-1rem)] flex-col rounded-xl p-0 focus-visible:outline-none",
      )}
    >
      <div className="flex shrink-0 items-center gap-2 border-b border-border px-3 py-2">
        <h2 className="text-[13px] font-semibold text-foreground">Inbox</h2>
        <span className="text-xs text-muted-foreground tabular-nums">
          {items.length > 0 ? `${items.length} unread` : "All caught up"}
        </span>
        <span className="flex-1" />
        {items.length > 0 ? <button type="button" className="text-[10px] text-muted-foreground" onClick={acknowledgeAll}>Mark all read</button> : null}
        <IconButton label="Close inbox" size="sm" onClick={onClose}>
          <X className="size-3.5" />
        </IconButton>
      </div>
      <div className="min-h-0 flex-1 overflow-y-auto p-3 text-xs scrollbar-sleek">
        {items.length === 0 ? (
          <p data-testid="inbox-empty" className="text-muted-foreground">
            Nothing is waiting on you.
          </p>
        ) : (
          <div className="flex flex-col gap-3">
            {items.map((item) => (
              <section key={occurrence(item)} aria-label={`Inbox item for ${item.title}`} className="rounded-lg border border-border p-2">
                <div className="flex items-center gap-2">
                  <span className="text-[10px] text-muted-foreground">{item.kind === "approval" || item.kind === "question" ? "needs input" : item.kind === "completed" ? "done" : item.kind}</span>
                  <span className="flex-1" />
                  <time className="text-[10px] text-muted-foreground">{formatAttentionTime(item.returnAtMs, tick)}</time>
                  <button type="button" aria-label={`Dismiss ${item.title}`} onClick={() => acknowledge(item)}>×</button>
                </div>
                <button
                  type="button"
                  aria-label={item.decision ? (item.locationLabel ? `${item.title} · ${item.locationLabel}` : item.title) : undefined}
                  className="block w-full text-left"
                  onClick={() => focus(item)}
                >
                  {!item.decision ? <span className="block font-medium">{item.title}</span> : null}
                  {item.locationLabel ? <span className="block truncate text-muted-foreground">{item.locationLabel}</span> : null}
                  {!item.decision && item.hostLabel ? <span className="rounded bg-muted px-1 text-[10px]">{item.hostLabel}</span> : null}
                  {!item.decision && item.reason ? <span className="block truncate">{item.reason}</span> : null}
                </button>
                {item.decision ? <LiveDecision decision={item.decision} actions={actions} /> : null}
              </section>
            ))}
          </div>
        )}
      </div>
      <div className="shrink-0 border-t border-border px-3 py-2 text-[10px] text-muted-foreground">
        The Supervisor panel in the sidebar has the rest.
      </div>
    </div>,
    host,
  );
}
