// Supervisor chat on the phone and the wide remote: the shared chat surface over a client routed
// to the lease holder (or, with the holder unreachable, to the first reachable standby that
// queues sends), and sheets for the read-only harness list, the synced memory and a thread's
// folded children. The wide remote names where chat runs in a passive pill with the latest
// runtime stamp; the phone screen is only the chat, so there that news is a supervisor message.
// There is no control here that moves the supervisor; `ferryx hub move-here` stays the only way.
import { Brain, Cpu, GitBranch } from "lucide-react";
import { useEffect, useState, type ReactNode } from "react";

import type { SupervisorBotSummary } from "../../components/supervisorChat/BotRosterRail";
import { FoldedChildrenSection } from "../../components/supervisorChat/FoldedChildrenSection";
import { RuntimeStampPill } from "../../components/supervisorChat/RuntimeStampPill";
import { SupervisorChatSurface, type ChatFeedEntry } from "../../components/supervisorChat/SupervisorChatSurface";
import { SyncedMemoryDrawer } from "../../components/supervisorChat/SyncedMemoryDrawer";
import { SupervisorEvent } from "../../components/supervisorPanel/SupervisorEvent";
import { cn } from "../../lib/cn";
import { encodeTurnAttachment, type SupervisorChatClient } from "../../lib/supervisorChat";
import type { FoldedChildSummary, HarnessView, RuntimeStamp, SupervisorTurn } from "../../lib/supervisorChatTypes";
import type { DecisionShelfItem } from "../chat/DockedDecisionShelf";
import { MobileSheet } from "../chat/MobileSheet";
import type { SupervisorFrameBus } from "../home/machineSupervisorSources";
import type { SupervisorMachineView } from "../home/phoneHomeModel";
import type { SupervisorFetch } from "../remoteSupervisor";
import { publishPhoneChatPresence } from "./phoneChatPresence";
import { userFacingError } from "../userFacingError";
import { usePhoneChatTransport, type PhoneChatRoute, type PhoneChatRouting } from "./usePhoneChatTransport";

/** What the phone needs to reach supervisor chat on the account's machines. */
export type PhoneChatInputs = {
  readonly machines: readonly SupervisorMachineView[];
  /** The machine holding the supervisor lease, live or last seen; null before any names one. */
  readonly holderMachineId: string | null;
  readonly fetchFor: (machineId: string) => SupervisorFetch | null;
  readonly bus: Pick<SupervisorFrameBus, "subscribe">;
};

/** A chat client already routed to the holder (the QA harness), named by the holder's label. */
export type PhoneChatDirect = { readonly direct: { readonly client: SupervisorChatClient; readonly holderLabel: string } };

export type PhoneChatSource = PhoneChatInputs | PhoneChatDirect;

export type PhoneChatPanelProps = {
  readonly chat: PhoneChatSource;
  /** A chat deep link's thread: opened when set. */
  readonly threadId?: string | null;
  readonly variant: "phone" | "wide";
  /** Supervisor events drawn in the conversation (questions, live handling, automatic actions). */
  readonly feed?: readonly ChatFeedEntry[];
  /** Extra composer controls beside Send (the voice button). */
  readonly composerActions?: ReactNode;
  /** Multi-bot roster entries for switching between supervisor bots. */
  readonly bots?: readonly SupervisorBotSummary[];
  /** Currently active supervisor bot id. */
  readonly activeBotId?: string | null;
  /** Called when the user selects another supervisor bot in the roster rail. */
  readonly onSelectBot?: (supervisorId: string) => void;
  /** Pending decisions (approvals, questions, goal contracts) pinned above the composer. */
  readonly decisionItems?: readonly DecisionShelfItem[];
  /** True when device access is revoked; wipes persisted drafts immediately. */
  readonly revoked?: boolean;
  /** The panel is the whole screen: it fills the height it is given instead of sitting in a list. */
  readonly fill?: boolean;
  readonly nowMs?: number;
};

type Sheet = "harnesses" | "memory" | "children";

const SHEET_BUTTON =
  "inline-flex min-h-11 min-w-11 items-center justify-center gap-1.5 rounded-lg bg-chat-surface-raised px-3 text-sm font-medium text-chat-foreground transition-colors hover:bg-chat-surface-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:opacity-50";

/** The pill's sentence: where chat runs, or where sends wait while the holder is unreachable. */
export function chatRouteText(route: PhoneChatRoute): string {
  const holder = route.holder?.label ?? "Your supervisor's computer";
  if (route.holderReachable && route.holder) return `Running on ${holder}`;
  if (route.queueMachine) return `${holder} unreachable · ${route.queued} queued on ${route.queueMachine.label}`;
  return `${holder} unreachable`;
}

function latestStamp(turns: readonly SupervisorTurn[]): { stamp: RuntimeStamp; durationMs: number | null } | null {
  for (let index = turns.length - 1; index >= 0; index -= 1) {
    const turn = turns[index];
    if (turn.role === "assistant" && turn.stamp) return { stamp: turn.stamp, durationMs: turn.durationMs };
  }
  return null;
}

export function PhoneChatPanel(props: PhoneChatPanelProps) {
  const { chat } = props;
  if ("direct" in chat) {
    const routing: PhoneChatRouting = {
      client: chat.direct.client,
      holder: { machineId: "direct", label: chat.direct.holderLabel },
      holderReachable: true,
      queueMachine: null,
      queued: 0,
    };
    return <PhoneChatView {...props} routing={routing} />;
  }
  return <RoutedPhoneChat {...props} chat={chat} />;
}

function RoutedPhoneChat(props: PhoneChatPanelProps & { readonly chat: PhoneChatInputs }) {
  const routing = usePhoneChatTransport(props.chat);
  return <PhoneChatView {...props} routing={routing} />;
}

function PhoneChatView({
  threadId,
  variant,
  feed,
  composerActions,
  bots,
  activeBotId,
  onSelectBot,
  decisionItems,
  revoked = false,
  fill = false,
  nowMs,
  routing,
}: PhoneChatPanelProps & { readonly routing: PhoneChatRouting }) {
  const { client } = routing;
  const [activeThreadId, setActiveThreadId] = useState<string | null>(threadId ?? null);
  const [sheet, setSheet] = useState<Sheet | null>(null);
  const [stamp, setStamp] = useState<{ stamp: RuntimeStamp; durationMs: number | null } | null>(null);
  const [children, setChildren] = useState<readonly FoldedChildSummary[]>([]);
  const [threadTitle, setThreadTitle] = useState<string | null>(null);
  const [harnesses, setHarnesses] = useState<{ list: readonly HarnessView[]; error: string | null } | null>(null);

  useEffect(() => {
    if (threadId) setActiveThreadId(threadId);
  }, [threadId]);

  // The thread's latest stamp and folded children, re-read whenever the thread may have changed.
  useEffect(() => {
    setStamp(null);
    setChildren([]);
    setThreadTitle(null);
    if (!activeThreadId) return;
    let cancelled = false;
    const read = () => {
      void client.threadDetail(activeThreadId).then((detail) => {
        if (cancelled || !detail.ok) return;
        setStamp(latestStamp(detail.value.turns));
        setChildren(detail.value.children);
        setThreadTitle(detail.value.thread.title);
      });
    };
    read();
    const stop = client.watchThread(activeThreadId, read);
    return () => {
      cancelled = true;
      stop();
    };
  }, [client, activeThreadId, routing.holder?.machineId]);

  // The Session screen's strip names this thread and the queue after the panel is gone.
  const queueMachineLabel = routing.queueMachine?.label ?? null;
  useEffect(() => {
    publishPhoneChatPresence({ threadTitle, queued: routing.queued, queueMachineLabel });
  }, [threadTitle, routing.queued, queueMachineLabel]);

  useEffect(() => {
    if (sheet !== "harnesses") return;
    let cancelled = false;
    setHarnesses(null);
    void client.listHarnesses().then((result) => {
      if (cancelled) return;
      if (!result.ok) console.warn("supervisor chat: the harness list could not be read", result.error);
      setHarnesses(
        result.ok
          ? { list: result.value.harnesses, error: null }
          : { list: [], error: userFacingError(result.error, { action: "load the harnesses" }) },
      );
    });
    return () => {
      cancelled = true;
    };
  }, [client, sheet]);

  const closeSheet = (open: boolean) => {
    if (!open) setSheet(null);
  };
  const holderLabel = routing.holder?.label ?? "your supervisor's computer";
  const harnessButton = (
    <button type="button" data-testid="phone-chat-open-harnesses" aria-label="Harnesses" onClick={() => setSheet("harnesses")} className={cn(SHEET_BUTTON, fill && "bg-transparent px-2 text-chat-foreground-secondary")}>
      <Cpu aria-hidden className="size-4" />
    </button>
  );
  // The phone screen is only the chat: where sends wait while the holder is away is a message.
  const routeText = chatRouteText(routing);
  const routeMessage = routing.queueMachine
    ? `I can't reach ${holderLabel} right now. Messages you send wait on ${routing.queueMachine.label}${routing.queued > 0 ? ` (${routing.queued} queued)` : ""} and reach me when it's back.`
    : `I can't reach ${holderLabel} right now. New chats wait until it's back.`;
  const [routeSeen, setRouteSeen] = useState<{ text: string; atMs: number } | null>(() =>
    fill && !routing.holderReachable ? { text: routeMessage, atMs: nowMs ?? Date.now() } : null,
  );
  useEffect(() => {
    if (!fill || routing.holderReachable) return;
    setRouteSeen((current) =>
      current?.text === routeMessage ? current : { text: routeMessage, atMs: nowMs ?? Date.now() },
    );
  }, [fill, nowMs, routeMessage, routing.holderReachable]);
  const routeNoticeAtMs = routeSeen?.text === routeMessage ? routeSeen.atMs : (nowMs ?? Date.now());
  const routeNotice: ChatFeedEntry | null =
    fill && !routing.holderReachable
      ? {
          key: "route",
          atMs: routeNoticeAtMs,
          open: true,
          node: (
            <SupervisorEvent touch label="heads up" tone="warning" atMs={routeNoticeAtMs}>
              <p role="status" data-testid="phone-chat-route" data-reachable="false" className="text-phone-body text-chat-foreground">
                {routeMessage}
              </p>
            </SupervisorEvent>
          ),
        }
      : null;

  const memoryButton = (
    <button
      type="button"
      data-testid="phone-chat-open-memory"
      aria-label="Memory"
      onClick={() => setSheet("memory")}
      className={cn(SHEET_BUTTON, fill && "min-w-11 bg-transparent px-2 text-chat-foreground-secondary")}
    >
      <Brain aria-hidden className="size-4" />
    </button>
  );
  const childrenButton = activeThreadId && children.length > 0 ? (
    <button
      type="button"
      data-testid="phone-chat-open-children"
      aria-label={`Sub-threads (${children.length})`}
      onClick={() => setSheet("children")}
      className={cn(SHEET_BUTTON, fill && "min-w-11 bg-transparent px-2 text-chat-foreground-secondary")}
    >
      <GitBranch aria-hidden className="size-4" />
      <span className="tabular-nums">{children.length}</span>
    </button>
  ) : null;

  return (
    <section
      aria-label="Supervisor chat"
      data-testid="phone-chat-panel"
      data-variant={variant}
      className={cn("flex min-w-0 flex-col gap-2", variant === "wide" ? "mt-3" : null, fill && "min-h-0 flex-1 gap-0")}
    >
      <div className={cn("flex min-w-0 flex-wrap items-center gap-2", fill && "hidden")}>
        <h2 className="min-w-0 flex-1 truncate px-1 text-phone-title font-semibold text-chat-foreground">Chat</h2>
        {fill ? null : harnessButton}
        {fill ? null : memoryButton}
        {fill ? null : childrenButton}
      </div>
      {fill ? null : (
        <div className="flex min-w-0 flex-wrap items-center gap-2 px-1">
          <span
            role="status"
            data-testid="phone-chat-route"
            data-reachable={routing.holderReachable ? "true" : "false"}
            className="inline-flex min-h-7 max-w-full items-center truncate rounded-full bg-chat-surface-raised px-2.5 text-phone-label text-chat-foreground-secondary"
          >
            {routeText}
          </span>
          {stamp ? (
            <span data-testid="phone-chat-stamp" className="min-w-0 max-w-full">
              <RuntimeStampPill stamp={stamp.stamp} durationMs={stamp.durationMs} compact />
            </span>
          ) : null}
        </div>
      )}
      <SupervisorChatSurface
        client={client}
        variant="mobile"
        threadId={activeThreadId ?? undefined}
        onThreadChange={setActiveThreadId}
        holderUnavailableReason={routing.holderReachable ? null : `${holderLabel} is unreachable. New threads wait until it's back.`}
        queueMachineLabel={routing.queueMachine?.label ?? null}
        feed={routeNotice ? [...(feed ?? []), routeNotice] : feed}
        headerActions={fill ? (
          <>
            {harnessButton}
            {childrenButton}
          </>
        ) : undefined}
        composerActions={composerActions}
        bots={bots}
        activeBotId={activeBotId}
        onSelectBot={onSelectBot}
        decisionItems={decisionItems}
        hostId={routing.holder?.machineId ?? "direct"}
        offline={!routing.holderReachable}
        revoked={revoked}
        onStageAttachment={async (file, signal) => {
          if (signal.aborted) throw new Error("Attachment upload cancelled");
          const encoded = await encodeTurnAttachment(file);
          if (signal.aborted) throw new Error("Attachment upload cancelled");
          const res = await client.stageAttachment({
            name: encoded.name,
            mediaType: file.type || encoded.mime,
            data: encoded.data,
          });
          if (!res.ok) throw new Error(res.error.message);
          return res.value;
        }}
        nowMs={nowMs}
        className={fill ? "min-h-0 flex-1" : undefined}
      />

      <MobileSheet open={sheet === "harnesses"} onOpenChange={closeSheet} title="Harnesses" ariaLabel="Harnesses" testId="phone-chat-harness-sheet">
        <div className="flex flex-col gap-1 px-2 pb-3">
          <p className="px-1 text-sm text-chat-foreground-secondary">Set up on {holderLabel}. Change them on that computer.</p>
          {harnesses === null ? (
            <p role="status" className="px-1 text-sm text-chat-foreground-secondary">Loading…</p>
          ) : harnesses.error ? (
            <p role="alert" className="px-1 text-sm text-chat-foreground">{harnesses.error}</p>
          ) : harnesses.list.length === 0 ? (
            <p className="px-1 text-sm text-chat-foreground-secondary">No harnesses yet.</p>
          ) : (
            <ul className="flex flex-col">
              {harnesses.list.map((harness) => (
                <li key={harness.id} data-testid="phone-chat-harness" className="flex min-h-11 items-center gap-3 px-1 py-2">
                  <span className="min-w-0 flex-1">
                    <span className="block truncate text-phone-input text-chat-foreground">{harness.name}</span>
                    <span className="block truncate text-phone-label text-chat-foreground-secondary">
                      {[harness.kind, harness.defaultModel, harness.byok.envVar ? `${harness.byok.envVar} ${harness.byok.configured ? "set" : "not set"}` : null]
                        .filter(Boolean)
                        .join(" · ")}
                    </span>
                  </span>
                  <span className="shrink-0 text-phone-label text-chat-foreground-secondary">
                    {!harness.enabled ? "Off" : harness.available ? "Ready" : "Not installed"}
                  </span>
                </li>
              ))}
            </ul>
          )}
        </div>
      </MobileSheet>

      <SyncedMemoryDrawer client={client} computer={routing.holder?.label} open={sheet === "memory"} onOpenChange={closeSheet} threadId={activeThreadId} variant="mobile" />

      <MobileSheet open={sheet === "children"} onOpenChange={closeSheet} title="Sub-threads" ariaLabel="Sub-threads" testId="phone-chat-children-sheet">
        <FoldedChildrenSection
          items={children}
          defaultOpen
          variant="mobile"
          onOpenChild={(childThreadId) => {
            setSheet(null);
            setActiveThreadId(childThreadId);
          }}
        />
      </MobileSheet>
    </section>
  );
}
