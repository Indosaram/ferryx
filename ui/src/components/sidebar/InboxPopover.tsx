import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { createPortal } from "react-dom";
import { ChevronDown, ChevronRight, Ellipsis, X } from "lucide-react";

import { cn } from "../../lib/cn";
import { floatingSurface } from "../../lib/surface";
import type { PanelActions } from "../../lib/supervisorPanel/actions";
import type { PanelEvent, PanelSnapshot } from "../../lib/supervisorPanel/contract";
import { desktopPanelActions } from "../../lib/supervisorPanel/desktopActions";
import { desktopSessionTriagePort } from "../../lib/supervisorPanel/desktopTriagePort";
import { useSessionTriage, type SessionTriagePort } from "../../lib/supervisorPanel/usePanelAttention";
import {
  partitionAttentionShelves,
  selectUnifiedInboxItems,
  type ChattyPrompt,
  type RespondPromptAction,
  type UnifiedAttentionKind,
  type UnifiedInboxItem,
} from "../../lib/attentionProjection";
import { isEpisodeOptimisticallyAcked, recordOptimisticAck, refreshSessionStatusStore, useSessionStatusSnapshot } from "../../lib/sessionStatusStore";
import { formatAttentionTime } from "../../features/ferryx/attention/attentionModel";
import { PromptActionControls, type PromptActionRespondResult } from "../notification/AttentionAskPanel";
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
  /** Signal emitted when a background session reaches CHATTY_THRESHOLD (10) alerts. */
  chattyPrompt?: ChattyPrompt | null;
  /** Callback wired to backend `mute_session_notifications(session_id, muted)`. */
  onMuteSessionNotifications?: (sessionId: string, muted: boolean) => Promise<void> | void;
  /** Optional externally managed set of muted session IDs. */
  mutedSessionIds?: ReadonlySet<string>;
  /** Callback wired to backend `respond_prompt_action(session_id, request)`. */
  onRespondPromptAction?: (
    request: RespondPromptAction,
    context: { sessionId: string | null; item: UnifiedInboxItem },
  ) => Promise<PromptActionRespondResult> | PromptActionRespondResult;
  /** Optional jump handler when clicking Review plan on a PlanReview PromptAction. */
  onReviewPlan?: (item: UnifiedInboxItem) => void;
};

/**
 * One unread queue for local, fleet and peer-window attention, split into an action-first Stage
 * shelf and a collapsible secondary Center shelf. Escalations use the same guarded answer
 * controls as the Supervisor panel, inline with the session that needs the owner.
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
  chattyPrompt = null,
  onMuteSessionNotifications,
  mutedSessionIds,
  onRespondPromptAction,
  onReviewPlan,
}: InboxPopoverProps) {
  const snapshot = useSessionStatusSnapshot({ load, subscribe });
  const [refreshed, setRefreshed] = useState<{ baseline: PanelSnapshot; next: PanelSnapshot } | null>(null);
  const [dismissed, setDismissed] = useState<ReadonlySet<string>>(() => new Set());
  const [localMutedOverrides, setLocalMutedOverrides] = useState<ReadonlyMap<string, boolean>>(() => new Map());
  const [centerOpen, setCenterOpen] = useState(true);
  const [reconcileNotice, setReconcileNotice] = useState<string | null>(null);
  const [host, setHost] = useState<HTMLElement | null>(null);
  const [position, setPosition] = useState<{ left: number; top: number } | null>(null);
  const [tick, setTick] = useState(() => now());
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
  const effectiveMutedSessions = useMemo(() => {
    const next = new Set<string>(mutedSessionIds ?? []);
    if (chattyPrompt?.muted) next.add(chattyPrompt.sessionId);
    for (const [sessionId, muted] of localMutedOverrides) {
      if (muted) next.add(sessionId);
      else next.delete(sessionId);
    }
    return next;
  }, [chattyPrompt, localMutedOverrides, mutedSessionIds]);

  const isChattyMuted = chattyPrompt
    ? localMutedOverrides.get(chattyPrompt.sessionId) ?? (mutedSessionIds?.has(chattyPrompt.sessionId) || chattyPrompt.muted)
    : false;

  const toggleChattyMute = async () => {
    if (!chattyPrompt) return;
    const nextMuted = !isChattyMuted;
    setLocalMutedOverrides((current) => {
      const next = new Map(current);
      next.set(chattyPrompt.sessionId, nextMuted);
      return next;
    });
    try {
      await onMuteSessionNotifications?.(chattyPrompt.sessionId, nextMuted);
    } catch (error) {
      console.warn("mute session notifications failed", error);
    }
  };

  const items = (providedItems ?? selectUnifiedInboxItems({ snapshot: shown, nowMs: tick }))
    .filter((item) => !dismissed.has(occurrence(item))
      && !isEpisodeOptimisticallyAcked(item.sessionRef ?? item.key, item.promptId ? undefined : item.episodeId, item.promptId));
  const shelves = useMemo(
    () => partitionAttentionShelves(items, { nowMs: tick, mutedSessionIds: effectiveMutedSessions }),
    [items, tick, effectiveMutedSessions],
  );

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

  const handlePromptActionSettled = (item: UnifiedInboxItem) => {
    setReconcileNotice(`"${item.title}" was already settled. Shelf state refreshed.`);
    setDismissed((current) => new Set([...current, occurrence(item)]));
    reload();
  };

  const renderItem = (item: UnifiedInboxItem) => (
    <li key={occurrence(item)}>
      <section aria-label={`Inbox item for ${item.title}`} className="group relative rounded-lg border border-border bg-card">
        <button
          type="button"
          aria-label={[item.title, KIND_LABEL[item.kind], item.locationLabel].filter(Boolean).join(", ")}
          className="flex w-full min-w-0 flex-col rounded-lg py-2 pl-2.5 pr-8 text-left transition-colors hover:bg-accent/50 focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
          onClick={() => focus(item)}
        >
          <span className="flex min-w-0 items-center gap-1.5">
            <span className={cn("shrink-0 rounded px-1.5 py-px text-[11px] font-semibold", KIND_STYLE[item.kind])}>
              {KIND_LABEL[item.kind]}
            </span>
            {!item.decision ? <span className="min-w-0 truncate text-[12px] font-semibold text-foreground">{item.title}</span> : null}
            {!item.decision && item.hostLabel ? <span className="shrink-0 rounded bg-muted px-1 text-[11px] text-muted-foreground">{item.hostLabel}</span> : null}
            {item.triageState === "snoozed" ? (
              <span className="shrink-0 rounded bg-muted px-1 text-[11px] text-muted-foreground">Snoozed</span>
            ) : null}
            <time className="ml-auto shrink-0 text-[11px] tabular-nums text-muted-foreground">{formatAttentionTime(item.returnAtMs, tick)}</time>
          </span>
          {item.locationLabel ? <span className="mt-0.5 min-w-0 truncate text-[11px] text-muted-foreground">{item.locationLabel}</span> : null}
          {!item.decision && !item.promptAction && item.reason ? (
            <span title={item.reason} className="mt-1 line-clamp-2 min-w-0 break-words rounded border border-border bg-background/40 px-1.5 py-0.5 font-mono text-[11px] leading-snug text-foreground/85">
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
        {item.promptAction ? (
          <div className="px-2 pb-2">
            <PromptActionControls
              action={item.promptAction}
              episodeId={item.episodeId ?? item.promptId ?? item.key}
              sessionId={item.sessionId ?? item.backendSessionId ?? item.sessionRef}
              onRespond={onRespondPromptAction
                ? (request, ctx) => onRespondPromptAction(request, { sessionId: ctx.sessionId, item })
                : undefined}
              onReviewPlan={onReviewPlan ? () => onReviewPlan(item) : undefined}
              onSettled={() => handlePromptActionSettled(item)}
            />
          </div>
        ) : null}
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
  );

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
        <h2 className="text-[12px] font-semibold text-foreground">Inbox</h2>
        <span className="text-[11px] text-muted-foreground tabular-nums">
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
      <div className="min-h-0 flex-1 overflow-y-auto px-2.5 pb-3 pt-2 text-[12px] scrollbar-sleek">
        {chattyPrompt ? (
          <div
            role="status"
            data-testid="chatty-mute-banner"
            className="mb-2 flex items-center justify-between gap-2 rounded-lg border border-border bg-card px-2.5 py-2 text-[11px] text-foreground"
          >
            <span className="min-w-0 leading-snug text-status-warning">
              {isChattyMuted
                ? `Background alerts muted for ${chattyPrompt.sessionId}.`
                : "This session sent 10+ background alerts — Mute?"}
            </span>
            <button
              type="button"
              data-testid="chatty-mute-toggle"
              aria-pressed={isChattyMuted}
              onClick={() => void toggleChattyMute()}
              className="shrink-0 rounded border border-border bg-muted px-2 py-0.5 text-[11px] font-medium text-foreground transition-colors hover:bg-accent focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
            >
              {isChattyMuted ? "Unmute" : "Mute"}
            </button>
          </div>
        ) : null}
        {reconcileNotice ? (
          <p
            role="status"
            data-testid="inbox-reconcile-notice"
            className="mb-2 rounded-lg border border-border bg-card px-2.5 py-1.5 text-[11px] text-status-warning"
          >
            {reconcileNotice}
          </p>
        ) : null}
        {items.length === 0 ? (
          <div data-testid="inbox-empty" className="flex flex-col items-center px-4 py-6 text-center">
            {caughtUp ? <SuccessCheck animate className="mb-2 size-6 text-status-success" /> : null}
            <p className="text-[12px] font-semibold text-foreground">Nothing is waiting on you.</p>
            <p className="mt-1.5 max-w-[260px] text-[11px] leading-relaxed text-muted-foreground">
              Agents show up here when they need your input or finish their work.
            </p>
          </div>
        ) : (
          <>
            {shelves.stage.length > 0 ? (
              <section aria-label="Stage" data-testid="attention-shelf-stage">
                <h3 className="flex items-center gap-1.5 px-0.5 pb-1.5 text-[11px] font-semibold text-status-warning">
                  <span aria-hidden="true" className="size-1.5 shrink-0 rounded-full bg-status-warning" />
                  Stage
                  <span className="ml-auto font-normal tabular-nums text-muted-foreground">{shelves.stage.length}</span>
                </h3>
                <ul className="flex flex-col gap-1.5">
                  {shelves.stage.map(renderItem)}
                </ul>
              </section>
            ) : null}
            {shelves.center.length > 0 ? (
              <section
                aria-label="Center"
                data-testid="attention-shelf-center"
                className={shelves.stage.length > 0 ? "mt-3.5" : undefined}
              >
                <button
                  type="button"
                  aria-expanded={centerOpen}
                  onClick={() => setCenterOpen((open) => !open)}
                  className="flex w-full items-center gap-1.5 rounded px-0.5 pb-1.5 text-[11px] font-semibold text-status-success transition-colors hover:text-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
                >
                  {centerOpen ? <ChevronDown className="size-3 shrink-0" /> : <ChevronRight className="size-3 shrink-0" />}
                  <span aria-hidden="true" className="size-1.5 shrink-0 rounded-full bg-status-success" />
                  Center
                  <span className="ml-auto font-normal tabular-nums text-muted-foreground">{shelves.center.length}</span>
                </button>
                {centerOpen ? (
                  <ul className="flex flex-col gap-1.5">
                    {shelves.center.map(renderItem)}
                  </ul>
                ) : null}
              </section>
            ) : null}
          </>
        )}
      </div>
      <div className="shrink-0 border-t border-border px-3 py-2 text-[11px] text-muted-foreground">
        The Supervisor panel in the sidebar has the rest.
      </div>
    </div>,
    host,
  );
}
