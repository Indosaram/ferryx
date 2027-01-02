import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState, useSyncExternalStore } from "react";
import { createPortal } from "react-dom";
import { ChevronDown, ChevronRight, Ellipsis, X } from "lucide-react";

import { dismissChattyPrompt, isChattyPromptDismissed, useAttentionStore } from "../../lib/attentionStore";
import {
  attentionKeyString,
  attentionLocationLabel,
  sessionRefOfKey,
  type AttentionAction,
  type AttentionItem,
  type AttentionKind,
  type ChattyPrompt,
  type RespondPromptAction,
} from "../../lib/attentionTypes";
import { cn } from "../../lib/cn";
import { formatAttentionTime } from "../../lib/formatAttentionTime";
import {
  isOpaqueMachineId,
  relayHostMachineId,
  resolveHostDisplayLabel,
  type HostLabelSources,
} from "../../lib/machineLabel";
import { useSessionStatusSnapshot, refreshSessionStatusStore } from "../../lib/sessionStatusStore";
import { getCachedSshHosts, subscribeSshHosts, type SshHost } from "../../lib/sshHosts";
import { floatingSurface } from "../../lib/surface";
import type { PanelActions } from "../../lib/supervisorPanel/actions";
import type { PanelEvent, PanelSnapshot } from "../../lib/supervisorPanel/contract";
import { desktopPanelActions } from "../../lib/supervisorPanel/desktopActions";
import { desktopSessionTriagePort } from "../../lib/supervisorPanel/desktopTriagePort";
import { buildPanelView } from "../../lib/supervisorPanel/model";
import { backendSessionIdOf, hostIdOf } from "../../lib/supervisorPanel/sessionAttention";
import { type SessionTriagePort } from "../../lib/supervisorPanel/usePanelAttention";
import { dispatchAttentionAction } from "../../lib/tauri";
import { userFacingError } from "../../lib/userFacingError";
import { requestOpenMailEmail } from "../../mail/shellTransport";
import { remoteHostStore } from "../../state/remoteHostStore";
import { PromptActionControls, type PromptActionRespondResult } from "../notification/PromptActionControls";
import { LiveDecision } from "../supervisorPanel/LiveDecision";
import { useDesktopSecretRequest } from "../supervisorPanel/DesktopSecretRequest";
import { OverflowMenu } from "../supervisorPanel/controls";
import { triageMenuItems } from "../supervisorPanel/Rows";
import { useModalDialog } from "../useModalDialog";
import { IconButton } from "../ui/IconButton";
import { SuccessCheck } from "../ui/sonner";

const KIND_LABEL: Record<AttentionKind, string> = {
  approval: "Approval",
  question: "Question",
  failed: "Failed",
  completed: "Done",
  bell: "Bell",
  mail: "Mail",
  system: "Notice",
};

const KIND_STYLE: Record<AttentionKind, string> = {
  approval: "bg-status-warning/15 text-status-warning",
  question: "bg-status-warning/15 text-status-warning",
  failed: "bg-destructive/15 text-destructive",
  completed: "bg-status-success/15 text-status-success",
  bell: "bg-status-working/15 text-status-working",
  mail: "bg-primary/15 text-primary",
  system: "bg-muted text-muted-foreground",
};

const EMPTY_SSH_HOSTS: readonly SshHost[] = [];
const getSshHostsSnapshot = (): readonly SshHost[] => getCachedSshHosts() ?? EMPTY_SSH_HOSTS;

function splitSessionRefForDisplay(sessionRef: string): { hostId: string | null; backendId: string } {
  const trimmed = sessionRef.trim();
  const relayPrefix = /^(?:unmapped:)?[a-z][a-z0-9+.-]*:\/\/[^/]+(?:\/[^?#]*)?\/host\/[^/?#:]+/i.exec(trimmed);
  if (relayPrefix) {
    const hostId = relayPrefix[0];
    const rest = trimmed.slice(hostId.length);
    return rest.startsWith(":") ? { hostId, backendId: rest.slice(1) } : { hostId, backendId: "" };
  }
  return {
    hostId: hostIdOf(trimmed),
    backendId: backendSessionIdOf(trimmed),
  };
}

function formatChattySessionLabel(sessionRef: string, sources: HostLabelSources): string {
  const trimmed = sessionRef.trim();
  if (!trimmed) return "";
  const { hostId, backendId } = splitSessionRefForDisplay(trimmed);
  if (!hostId || hostId === "local") return backendId || trimmed;
  const lower = hostId.toLowerCase();
  if (lower === "http" || lower === "https" || lower === "unmapped") {
    return relayHostMachineId(trimmed) !== null || isOpaqueMachineId(trimmed)
      ? resolveHostDisplayLabel(trimmed, sources)
      : trimmed;
  }
  const hostLabel = resolveHostDisplayLabel(hostId, sources);
  if (!hostLabel) return trimmed;
  return backendId ? `${hostLabel}:${backendId}` : hostLabel;
}

function nextMorning0900Ms(nowMs: number): number {
  const date = new Date(nowMs);
  date.setHours(9, 0, 0, 0);
  if (date.getTime() <= nowMs) {
    date.setDate(date.getDate() + 1);
  }
  return date.getTime();
}

function toPromptActionRespondError(
  error: unknown,
): Extract<PromptActionRespondResult, { readonly ok: false }> {
  return {
    ok: false,
    error: {
      reason: "ipcError",
      message: userFacingError(error, { lead: "Couldn't send that response." }),
    },
  };
}

export type InboxPopoverProps = {
  onClose: () => void;
  onFocusSession: (sessionRef: string) => void;
  load?: () => Promise<PanelSnapshot>;
  subscribe?: (handler: (event: PanelEvent) => void) => Promise<() => void>;
  actionsFor?: (input: { openSession: (sessionRef: string) => void; onChanged: () => void }) => PanelActions;
  triagePortFor?: (input: { onChanged: () => void }) => SessionTriagePort | null;
  now?: () => number;
  items?: readonly AttentionItem[];
  onFocusItem?: (item: AttentionItem) => void;
  onAcknowledgeItem?: (item: AttentionItem) => void;
  onAcknowledgeAll?: () => void;
  chattyPrompt?: ChattyPrompt | null;
  onMuteSessionNotifications?: (sessionRef: string, muted: boolean) => Promise<void> | void;
  mutedSessionIds?: ReadonlySet<string>;
  onRespondPromptAction?: (
    request: RespondPromptAction,
    context: { sessionRef: string | null; item: AttentionItem },
  ) => Promise<PromptActionRespondResult> | PromptActionRespondResult;
  onReviewPlan?: (item: AttentionItem) => void;
};

/**
 * Stateless Attention Inbox rendered from `useAttentionStore()` (`stage`, `center`,
 * `chattyPrompt`, `mutedSessions`) with actions routed straight to Rust via
 * `dispatchAttentionAction`.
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
  chattyPrompt: providedChattyPrompt,
  onMuteSessionNotifications,
  mutedSessionIds,
  onRespondPromptAction,
  onReviewPlan,
}: InboxPopoverProps) {
  const attention = useAttentionStore();
  const snapshot = useSessionStatusSnapshot({ load, subscribe });
  const remoteState = useSyncExternalStore(
    remoteHostStore.subscribe,
    remoteHostStore.getState,
    remoteHostStore.getState,
  );
  const sshHosts = useSyncExternalStore(
    subscribeSshHosts,
    getSshHostsSnapshot,
    getSshHostsSnapshot,
  );
  const [refreshed, setRefreshed] = useState<{ baseline: PanelSnapshot; next: PanelSnapshot } | null>(null);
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

  useLayoutEffect(() => {
    const element = document.createElement("div");
    element.setAttribute("data-testid", "inbox-popover-host");
    document.body.appendChild(element);
    setHost(element);
    return () => {
      element.remove();
    };
  }, []);

  useLayoutEffect(() => {
    const computePosition = () => {
      const trigger = document.querySelector<HTMLElement>('[data-testid="inbox-open-button"]');
      if (!trigger) return;
      const rect = trigger.getBoundingClientRect();
      const margin = 8;
      const width = Math.min(380, window.innerWidth - margin * 2);
      const right = rect.right + margin;
      const left = right + width <= window.innerWidth - margin ? right : Math.max(margin, rect.left - width - margin);
      setPosition({ left, top: Math.min(rect.bottom + 6, Math.max(margin, window.innerHeight - 120)) });
    };
    computePosition();
    window.addEventListener("resize", computePosition);
    return () => window.removeEventListener("resize", computePosition);
  }, []);

  useEffect(() => {
    const timer = window.setInterval(() => setTick(now()), 30_000);
    return () => window.clearInterval(timer);
  }, [now]);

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
  const shown = refreshed?.baseline === snapshot ? refreshed.next : snapshot;
  const secretRequestFor = useDesktopSecretRequest(shown, triagePort);
  const decisionsByRef = useMemo(() => {
    const decisions = buildPanelView(shown, { nowMs: tick }).decisions;
    return new Map(decisions.map((decision) => [decision.sessionRef, decision]));
  }, [shown, tick]);

  const liveChattyPrompt = attention.chattyPrompt ?? null;
  const chattyPrompt = (providedChattyPrompt !== undefined ? providedChattyPrompt : liveChattyPrompt) ?? null;
  const hideChattyBanner = chattyPrompt !== null && chattyPrompt === liveChattyPrompt && isChattyPromptDismissed(chattyPrompt.sessionRef);
  const effectiveMutedSessions = useMemo(() => {
    const next = new Set<string>(attention.mutedSessions);
    if (mutedSessionIds) {
      for (const id of mutedSessionIds) next.add(id);
    }
    if (chattyPrompt?.muted) next.add(chattyPrompt.sessionRef);
    return next;
  }, [attention.mutedSessions, chattyPrompt, mutedSessionIds]);

  const isChattyMuted = chattyPrompt
    ? chattyPrompt.muted || effectiveMutedSessions.has(chattyPrompt.sessionRef)
    : false;
  const chattySessionLabel = useMemo(() => {
    if (!chattyPrompt) return "";
    return formatChattySessionLabel(chattyPrompt.sessionRef, {
      sessions: shown.sessions,
      remoteHosts: remoteState.hosts,
      sshHosts,
    });
  }, [chattyPrompt, remoteState.hosts, shown.sessions, sshHosts]);

  const toggleChattyMute = async () => {
    if (!chattyPrompt) return;
    const nextMuted = !isChattyMuted;
    try {
      if (onMuteSessionNotifications) {
        await onMuteSessionNotifications(chattyPrompt.sessionRef, nextMuted);
      } else {
        await dispatchAttentionAction({
          type: "muteSession",
          sessionRef: chattyPrompt.sessionRef,
          muted: nextMuted,
        });
      }
    } catch (error) {
      console.warn("mute session notifications failed", error);
    }
  };

  const stageItems = useMemo(() => {
    if (providedItems !== undefined) {
      return providedItems.filter((item) => item.status.type === "active" && item.shelf === "stage");
    }
    return attention.stage;
  }, [attention.stage, providedItems]);

  const centerItems = useMemo(() => {
    if (providedItems !== undefined) {
      return providedItems.filter((item) => item.status.type === "active" && item.shelf === "center");
    }
    return attention.center;
  }, [attention.center, providedItems]);

  const totalCount = stageItems.length + centerItems.length;

  const runAttentionAction = (action: AttentionAction, label: string) => {
    void dispatchAttentionAction(action).catch((error: unknown) => {
      console.warn(`inbox ${label} failed`, error);
    });
  };

  const acknowledge = (item: AttentionItem) => {
    if (onAcknowledgeItem) {
      onAcknowledgeItem(item);
    } else {
      runAttentionAction({ type: "acknowledge", key: item.key }, "acknowledge");
    }
  };

  const acknowledgeAll = () => {
    if (onAcknowledgeAll) {
      onAcknowledgeAll();
    } else {
      runAttentionAction({ type: "acknowledgeAll" }, "acknowledgeAll");
    }
  };

  const [caughtUp, setCaughtUp] = useState(false);
  const hadItemsRef = useRef(false);
  useLayoutEffect(() => {
    if (totalCount > 0) {
      hadItemsRef.current = true;
      setCaughtUp(false);
    } else if (hadItemsRef.current) {
      hadItemsRef.current = false;
      setCaughtUp(true);
    }
  }, [totalCount]);

  const focus = (item: AttentionItem) => {
    if (onFocusItem) {
      onFocusItem(item);
      return;
    }
    acknowledge(item);
    if (item.target?.type === "session") {
      onFocusSession(`${item.target.hostId}:${item.target.backendSessionId}`);
      return;
    }
    if (item.target?.type === "supervisorDecision") {
      onFocusSession(item.target.sessionRef);
      return;
    }
    if (item.target?.type === "mail") {
      requestOpenMailEmail({ accountId: item.target.accountId, emailId: item.target.emailId });
      onClose();
      return;
    }
    if (item.key.type === "mail") {
      requestOpenMailEmail({ accountId: item.key.accountId, emailId: item.key.emailId });
      onClose();
      return;
    }
    const ref = sessionRefOfKey(item.key);
    if (ref) {
      onFocusSession(ref);
      return;
    }
    onClose();
  };

  const handlePromptActionSettled = (item: AttentionItem) => {
    setReconcileNotice(`"${item.title}" was already settled. Shelf state refreshed.`);
    runAttentionAction({ type: "settle", key: item.key }, "settle");
    reload();
  };

  const triageItemsFor = (item: AttentionItem) => {
    if (item.key.type !== "session") return [];
    return triageMenuItems({
      pending: false,
      onDone: () => runAttentionAction({ type: "settle", key: item.key }, "settle"),
      onSnooze1h: () =>
        runAttentionAction({ type: "snooze", key: item.key, untilMs: now() + 3_600_000 }, "snooze"),
      onSnoozeUntil0900: () =>
        runAttentionAction({ type: "snooze", key: item.key, untilMs: nextMorning0900Ms(now()) }, "snooze"),
    });
  };

  const renderItem = (item: AttentionItem) => {
    const itemKey = attentionKeyString(item.key);
    const sessionRef = sessionRefOfKey(item.key);
    const location = attentionLocationLabel(item);
    const decision = sessionRef ? decisionsByRef.get(sessionRef) ?? null : null;
    // A prompt whose options or revision the daemon did not send can only be answered in its pane.
    const card =
      decision && (!item.promptAction || (decision.screenRevision && decision.options.length > 0))
        ? decision
        : null;
    const isSnoozed = item.status.type === "snoozed";
    const rawHostId = item.key.type === "session" && item.key.hostId !== "local" ? item.key.hostId : null;
    const hostLabel = rawHostId
      ? resolveHostDisplayLabel(rawHostId, {
          sessions: shown.sessions,
          remoteHosts: remoteState.hosts,
          sshHosts,
        })
      : null;
    const resolvedCard = card && hostLabel ? { ...card, hostLabel } : card;
    const triageItems = triageItemsFor(item);
    const showMetaRow = Boolean(location || (!card && hostLabel));

    return (
      <li key={itemKey}>
        <section aria-label={`Inbox item for ${item.title}`} className="group relative rounded-lg border border-border bg-card">
          <div className="flex items-start">
            <button
              type="button"
              aria-label={[item.title, KIND_LABEL[item.kind], location, !card ? hostLabel : null].filter(Boolean).join(", ")}
              className="flex min-w-0 flex-1 flex-col overflow-hidden rounded-lg py-2 pl-2.5 pr-1.5 text-left transition-colors hover:bg-accent/50 focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
              onClick={() => focus(item)}
            >
              <span className="flex w-full min-w-0 items-center gap-1.5">
                <span className={cn("shrink-0 rounded px-1.5 py-px text-[11px] font-semibold", KIND_STYLE[item.kind])}>
                  {KIND_LABEL[item.kind]}
                </span>
                {!card ? (
                  <span title={item.title} className="min-w-0 flex-1 truncate text-[12px] font-semibold text-foreground">
                    {item.title}
                  </span>
                ) : null}
                {isSnoozed ? (
                  <span className="shrink-0 rounded bg-muted px-1 text-[11px] text-muted-foreground">Snoozed</span>
                ) : null}
                <time className="ml-auto shrink-0 text-[11px] tabular-nums text-muted-foreground">{formatAttentionTime(item.updatedAtMs, tick)}</time>
              </span>
              {showMetaRow ? (
                <span className="mt-1 flex w-full min-w-0 items-center gap-1.5">
                  {location ? (
                    <span title={location} className="min-w-0 truncate text-[11px] text-muted-foreground">
                      {location}
                    </span>
                  ) : null}
                  {!card && hostLabel ? (
                    <span
                      data-testid="inbox-item-host-label"
                      title={hostLabel}
                      className="max-w-[140px] shrink-0 truncate rounded bg-muted px-1.5 py-px text-[10px] font-medium text-muted-foreground"
                    >
                      {hostLabel}
                    </span>
                  ) : null}
                </span>
              ) : null}
              {!card && !item.promptAction && item.body && item.body !== location ? (
                <span title={item.body} className="mt-1 line-clamp-2 w-full min-w-0 break-words rounded border border-border bg-background/40 px-1.5 py-0.5 font-mono text-[11px] leading-snug text-foreground/85">
                  {item.body}
                </span>
              ) : null}
            </button>
            <div className="flex shrink-0 items-center gap-0.5 pr-1 pt-1.5">
              {triageItems.length > 0 ? (
                <OverflowMenu
                  label={`Triage ${item.title}`}
                  trigger={<Ellipsis aria-hidden className="size-3.5" />}
                  triggerClassName="size-6 rounded-md hover:bg-accent"
                  items={triageItems}
                />
              ) : null}
              <IconButton
                label={`Dismiss ${item.title}`}
                size="sm"
                onClick={() => acknowledge(item)}
                className="opacity-50 focus-visible:opacity-100 group-hover:opacity-100 group-focus-within:opacity-100"
              >
                <X className="size-3" />
              </IconButton>
            </div>
          </div>
          {item.promptAction && !card ? (
            <div className="px-2 pb-2">
              <PromptActionControls
                key={item.episodeId ?? itemKey}
                action={item.promptAction}
                episodeId={item.episodeId ?? itemKey}
                sessionId={sessionRef}
                onRespond={
                  onRespondPromptAction
                    ? (request, ctx) => onRespondPromptAction(request, { sessionRef: ctx.sessionId, item })
                    : sessionRef
                      ? async (request) => {
                          try {
                            await dispatchAttentionAction({
                              type: "respondPromptAction",
                              sessionRef,
                              episodeId: request.episodeId,
                              choice: request.actionChoice,
                            });
                            return { ok: true as const };
                          } catch (error) {
                            console.warn("respond prompt action failed", error);
                            return toPromptActionRespondError(error);
                          }
                        }
                      : undefined
                }
                onReviewPlan={onReviewPlan ? () => onReviewPlan(item) : undefined}
                onSettled={() => handlePromptActionSettled(item)}
                onOpenPane={() => focus(item)}
              />
            </div>
          ) : null}
          {resolvedCard ? (
            <div className="px-1 pb-1">
              <LiveDecision decision={resolvedCard} actions={actions} renderSecretRequest={secretRequestFor(resolvedCard)} />
            </div>
          ) : null}
        </section>
      </li>
    );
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
        <h2 className="text-[12px] font-semibold text-foreground">Inbox</h2>
        <span className="text-[11px] text-muted-foreground tabular-nums">
          {totalCount > 0 ? `${totalCount} unread` : "All caught up"}
        </span>
        <span className="flex-1" />
        {totalCount > 0 ? (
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
      <div className="min-h-0 flex-1 overflow-y-auto overflow-x-hidden px-2.5 pb-3 pt-2 text-[12px] scrollbar-sleek">
        {chattyPrompt && !hideChattyBanner ? (
          <div
            role="status"
            data-testid="chatty-mute-banner"
            className="mb-2 flex items-center justify-between gap-2 rounded-lg border border-border bg-card px-2.5 py-2 text-[11px] text-foreground"
          >
            <button
              type="button"
              data-testid="chatty-mute-focus"
              onClick={() => onFocusSession(chattyPrompt.sessionRef)}
              className="min-w-0 flex-1 break-words rounded text-left leading-snug text-status-warning hover:underline focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
            >
              {isChattyMuted
                ? `Background alerts muted for ${chattySessionLabel}.`
                : `${chattySessionLabel} sent ${chattyPrompt.count} background alerts — Mute?`}
            </button>
            <button
              type="button"
              data-testid="chatty-mute-toggle"
              aria-pressed={isChattyMuted}
              onClick={() => void toggleChattyMute()}
              className="shrink-0 rounded border border-border bg-muted px-2 py-0.5 text-[11px] font-medium text-foreground transition-colors hover:bg-accent focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
            >
              {isChattyMuted ? "Unmute" : "Mute"}
            </button>
            <IconButton
              label="Dismiss chatty alert banner"
              size="sm"
              onClick={() => dismissChattyPrompt(chattyPrompt.sessionRef)}
            >
              <X className="size-3.5" />
            </IconButton>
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
        {totalCount === 0 ? (
          <div data-testid="inbox-empty" className="flex flex-col items-center px-4 py-6 text-center">
            {caughtUp ? <SuccessCheck animate className="mb-2 size-6 text-status-success" /> : null}
            <p className="text-[12px] font-semibold text-foreground">Nothing is waiting on you.</p>
            <p className="mt-1.5 max-w-[260px] text-[11px] leading-relaxed text-muted-foreground">
              Agents show up here when they need your input or finish their work.
            </p>
          </div>
        ) : (
          <>
            {stageItems.length > 0 ? (
              <section aria-label="Stage" data-testid="attention-shelf-stage">
                <h3 className="flex items-center gap-1.5 px-0.5 pb-1.5 text-[11px] font-semibold text-status-warning">
                  <span aria-hidden="true" className="size-1.5 shrink-0 rounded-full bg-status-warning" />
                  Stage
                  <span className="ml-auto font-normal tabular-nums text-muted-foreground">{stageItems.length}</span>
                </h3>
                <ul className="flex flex-col gap-1.5">
                  {stageItems.map(renderItem)}
                </ul>
              </section>
            ) : null}
            {centerItems.length > 0 ? (
              <section
                aria-label="Center"
                data-testid="attention-shelf-center"
                className={stageItems.length > 0 ? "mt-3.5" : undefined}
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
                  <span className="ml-auto font-normal tabular-nums text-muted-foreground">{centerItems.length}</span>
                </button>
                {centerOpen ? (
                  <ul className="flex flex-col gap-1.5">
                    {centerItems.map(renderItem)}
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
