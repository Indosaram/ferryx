import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { createPortal } from "react-dom";
import { X, Ellipsis } from "lucide-react";

import { cn } from "../../lib/cn";
import { floatingSurface } from "../../lib/surface";
import type { PanelActions } from "../../lib/supervisorPanel/actions";
import type { PanelEvent, PanelSnapshot } from "../../lib/supervisorPanel/contract";
import { desktopPanelActions } from "../../lib/supervisorPanel/desktopActions";
import { desktopSessionTriagePort } from "../../lib/supervisorPanel/desktopTriagePort";
import { useSessionTriage, type SessionTriagePort } from "../../lib/supervisorPanel/usePanelAttention";
import { selectUnifiedInboxItems, type UnifiedAttentionKind, type UnifiedInboxItem } from "../../lib/attentionProjection";
import { isEpisodeOptimisticallyAcked, recordOptimisticAck, refreshSessionStatusStore, useSessionStatusSnapshot } from "../../lib/sessionStatusStore";
import { formatAttentionTime } from "../../features/ferryx/attention/attentionModel";
import { usePageHidden } from "../../lib/pageVisibility";
import { IconButton } from "../ui/IconButton";
import { SuccessCheck } from "../ui/sonner";
import { useModalDialog } from "../useModalDialog";
import { LiveDecision } from "../supervisorPanel/LiveDecision";
import { OverflowMenu } from "../supervisorPanel/controls";
import { useDesktopSecretRequest } from "../supervisorPanel/DesktopSecretRequest";
import { triageControlsFor, triageMenuItems } from "../supervisorPanel/Rows";

const KIND_LABEL: Record<UnifiedAttentionKind, string> = {
  approval: "Approval",
  question: "Question",
  failed: "Failed",
  completed: "Done",
  bell: "Bell",
};

const KIND_STYLE: Record<UnifiedAttentionKind, string> = {
  approval: "bg-status-warning/15 text-status-warning",
  question: "bg-status-warning/15 text-status-warning",
  failed: "bg-destructive/15 text-destructive",
  completed: "bg-status-success/15 text-status-success",
  bell: "bg-status-working/15 text-status-working",
};

type InboxGroup = "needs-you" | "done";
const groupOfKind = (kind: UnifiedAttentionKind): InboxGroup => (kind === "completed" || kind === "bell" ? "done" : "needs-you");
const GROUPS: readonly { id: InboxGroup; label: string; marker: string }[] = [
  { id: "needs-you", label: "Needs you", marker: "bg-status-warning" },
  { id: "done", label: "Done", marker: "bg-status-success" },
];

export type InboxPopoverProps = {
  onClose: () => void;
  onFocusSession: (sessionRef: string) => void;
  load?: () => Promise<PanelSnapshot>;
  subscribe?: (handler: (event: PanelEvent) => void) => Promise<() => void>;
  actionsFor?: (input: { openSession: (sessionRef: string) => void; onChanged: () => void }) => PanelActions;
  /** Session Done / Snooze / Undo and inbox answers; the default is this daemon's agent control. */
  triagePortFor?: (input: { onChanged: () => void }) => SessionTriagePort | null;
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
  triagePortFor = desktopSessionTriagePort,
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
  const pageHidden = usePageHidden();
  const loadRef = useRef(load);
  loadRef.current = load;
  const snapshotRef = useRef(snapshot);
  snapshotRef.current = snapshot;
  const reloadSeq = useRef(0);

  const { dialogRef } = useModalDialog({ onEscape: onClose });
  const onCloseRef = useRef(onClose);
  onCloseRef.current = onClose;

  // A press anywhere outside the popup closes it. The Inbox button is excluded so its own click
  // toggles instead of closing and reopening, and so is any other dialog stacked above it.
  useEffect(() => {
    const handlePointerDown = (event: PointerEvent) => {
      const target = event.target;
      if (!(target instanceof Element)) return;
      if (target.closest('[data-testid="inbox-popover"], [data-testid="inbox-open-button"], [role="dialog"]')) return;
      onCloseRef.current();
    };
    document.addEventListener("pointerdown", handlePointerDown, true);
    return () => document.removeEventListener("pointerdown", handlePointerDown, true);
  }, []);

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


  // Ages ("waiting 23 min") move without an event; one slow tick keeps them honest while the
  // window is shown, and a reveal catches them up at once.
  useEffect(() => {
    if (pageHidden) return;
    setTick(now());
    const timer = window.setInterval(() => setTick(now()), 30_000);
    return () => window.clearInterval(timer);
  }, [now, pageHidden]);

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
  const triagePort = useMemo(() => triagePortFor({ onChanged: reload }), [triagePortFor, reload]);
  const triage = useSessionTriage(triagePort, snapshot.sessions);
  const source = refreshed?.baseline === snapshot ? refreshed.next : snapshot;
  const { apply: applyTriage } = triage;
  const shown = useMemo(() => applyTriage(source), [applyTriage, source]);
  const secretRequestFor = useDesktopSecretRequest(shown, triagePort);
  const triageItemsFor = (sessionRef: string | null | undefined) => {
    const session = sessionRef ? shown.sessions.find((candidate) => candidate.sessionRef === sessionRef) : undefined;
    return session ? triageMenuItems(triageControlsFor(triage, session)) : [];
  };

  const occurrence = (item: UnifiedInboxItem) => JSON.stringify([item.key, item.promptId ?? item.episodeId]);
  const items = (providedItems ?? selectUnifiedInboxItems({ snapshot: shown, nowMs: tick }))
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
  // Clearing the last item while the popup is open earns the one-shot check; opening an
  // already-empty inbox shows the plain empty state.
  const [caughtUp, setCaughtUp] = useState(false);
  const hadItemsRef = useRef(false);
  useLayoutEffect(() => {
    if (items.length > 0) {
      hadItemsRef.current = true;
      setCaughtUp(false);
    } else if (hadItemsRef.current) {
      hadItemsRef.current = false;
      setCaughtUp(true);
    }
  }, [items.length]);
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
        {items.length > 0 ? (
          <button
            type="button"
            className="h-6 rounded-md px-2 text-[11px] text-muted-foreground transition-colors hover:bg-accent hover:text-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
            onClick={acknowledgeAll}
          >
            Mark all read
          </button>
        ) : null}
        <IconButton label="Close inbox" size="sm" onClick={onClose}>
          <X className="size-3.5" />
        </IconButton>
      </div>
      <div className="min-h-0 flex-1 overflow-y-auto px-2.5 pb-3 pt-2 text-xs scrollbar-sleek">
        {items.length === 0 ? (
          <div data-testid="inbox-empty" className="flex flex-col items-center px-4 py-6 text-center">
            {caughtUp ? <SuccessCheck animate className="mb-2 size-6 text-status-success" /> : null}
            <p className="text-[12px] font-semibold text-foreground">Nothing is waiting on you.</p>
            <p className="mt-1.5 max-w-[260px] leading-relaxed text-muted-foreground">
              Agents show up here when they need your input or finish their work.
            </p>
          </div>
        ) : (
          GROUPS.map((group) => {
            const rows = items.filter((item) => groupOfKind(item.kind) === group.id);
            if (rows.length === 0) return null;
            return (
              <section key={group.id} aria-label={group.label} className="[&+&]:mt-3.5">
                <h3 className="flex items-center gap-1.5 px-0.5 pb-1.5 text-[11px] font-semibold text-foreground/80">
                  <span aria-hidden="true" className={cn("size-1.5 shrink-0 rounded-full", group.marker)} />
                  {group.label}
                  <span className="ml-auto font-normal tabular-nums text-muted-foreground">{rows.length}</span>
                </h3>
                <ul className="flex flex-col gap-1.5">
                  {rows.map((item) => (
                    <li key={occurrence(item)}>
                      <section aria-label={`Inbox item for ${item.title}`} className="group relative rounded-lg border border-border/60 bg-muted/30">
                        <button
                          type="button"
                          aria-label={[item.title, KIND_LABEL[item.kind], item.locationLabel].filter(Boolean).join(", ")}
                          className="flex w-full min-w-0 flex-col rounded-lg py-2 pl-2.5 pr-8 text-left transition-colors hover:bg-accent/50 focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
                          onClick={() => focus(item)}
                        >
                          <span className="flex min-w-0 items-center gap-1.5">
                            <span className={cn("shrink-0 rounded px-1.5 py-px text-[10px] font-semibold", KIND_STYLE[item.kind])}>
                              {KIND_LABEL[item.kind]}
                            </span>
                            {!item.decision ? <span className="min-w-0 truncate text-[12px] font-semibold text-foreground">{item.title}</span> : null}
                            {!item.decision && item.hostLabel ? <span className="shrink-0 rounded bg-muted px-1 text-[10px] text-muted-foreground">{item.hostLabel}</span> : null}
                            <time className="ml-auto shrink-0 text-[10px] tabular-nums text-muted-foreground">{formatAttentionTime(item.returnAtMs, tick)}</time>
                          </span>
                          {item.locationLabel ? <span className="mt-0.5 min-w-0 truncate text-[11px] text-muted-foreground">{item.locationLabel}</span> : null}
                          {!item.decision && item.reason ? (
                            <span title={item.reason} className="mt-1 line-clamp-2 min-w-0 break-words rounded border border-border/60 bg-background/40 px-1.5 py-0.5 font-mono text-[10px] leading-snug text-foreground/85">
                              {item.reason}
                            </span>
                          ) : null}
                        </button>
                        <IconButton
                          label={`Dismiss ${item.title}`}
                          size="sm"
                          onClick={() => acknowledge(item)}
                          className="absolute right-1 top-1.5 opacity-0 focus-visible:opacity-100 group-hover:opacity-100"
                        >
                          <X className="size-3" />
                        </IconButton>
                        {item.decision ? (
                          <div className="px-1 pb-1">
                            <LiveDecision decision={item.decision} actions={actions} renderSecretRequest={secretRequestFor(item.decision)} />
                          </div>
                        ) : null}
                        {triageItemsFor(item.sessionRef).length > 0 ? (
                          <div className="flex justify-end px-1 pb-1">
                            <OverflowMenu
                              label={`Triage ${item.title}`}
                              trigger={<Ellipsis aria-hidden className="size-3.5" />}
                              triggerClassName="min-h-6 min-w-6 rounded-md px-1"
                              items={triageItemsFor(item.sessionRef)}
                            />
                          </div>
                        ) : null}
                      </section>
                    </li>
                  ))}
                </ul>
              </section>
            );
          })
        )}
      </div>
      <div className="shrink-0 border-t border-border px-3 py-2 text-[10px] text-muted-foreground">
        The Supervisor panel in the sidebar has the rest.
      </div>
    </div>,
    host,
  );
}
