// Supervisor chat on the phone and the wide remote: the shared chat surface over a client routed
// to the lease holder (or, with the holder unreachable, to the first reachable standby that
// queues sends), and a sheet for the read-only harness list. The wide remote names where chat
// runs in a passive pill; the phone screen is only the chat, so there that news is a supervisor message.
// There is no control here that moves the supervisor; `ferryx hub move-here` stays the only way.
import { Cpu, Ellipsis, PanelRight } from "lucide-react";
import { useCallback, useEffect, useRef, useState, type ReactNode } from "react";

import { SupervisorChatSurface, type ChatFeedEntry } from "../../components/supervisorChat/SupervisorChatSurface";
import { OverflowMenu, type MenuItem } from "../../components/supervisorPanel/controls";
import { SupervisorEvent } from "../../components/supervisorPanel/SupervisorEvent";
import { SupervisorSidePanel, type SupervisorSidePanelTab } from "../../components/supervisorPanel/SupervisorSidePanel";
import { resolveMailLanguage } from "../../mail/app/i18n/language";
import { cn } from "../../lib/cn";
import type { SupervisorChatClient } from "../../lib/supervisorChat";
import { phoneSupervisorSession, type SupervisorSessionOutcome, type SupervisorSessionVerb } from "../../lib/supervisorSession";
import { useHeldMessageDelivery } from "../../lib/supervisorPaneChat";
import type { VoiceCallPort } from "../../lib/voiceCall";
import type { DecisionShelfItem } from "../chat/DockedDecisionShelf";
import type { SupervisorFrameBus } from "../home/machineSupervisorSources";
import type { SupervisorMachineView } from "../home/phoneHomeModel";
import type { SupervisorFetch } from "../remoteSupervisor";
import { publishPhoneChatPresence } from "./phoneChatPresence";
import { usePhoneChatTransport, type PhoneChatRoute, type PhoneChatRouting } from "./usePhoneChatTransport";

/** What the phone needs to reach supervisor chat on the account's machines. */
export type PhoneChatInputs = {
  readonly machines: readonly SupervisorMachineView[];
  /** The machine holding the supervisor lease, live or last seen; null before any names one. */
  readonly holderMachineId: string | null;
  readonly fetchFor: (machineId: string) => SupervisorFetch | null;
  readonly bus: Pick<SupervisorFrameBus, "subscribe">;
  /** The bot the requests of `fetchFor` name; null for the one the holder hosts. */
  readonly botId?: string | null;
};

/** A chat client already routed to the holder (the QA harness), named by the holder's label. */
export type PhoneChatDirect = { readonly direct: { readonly client: SupervisorChatClient; readonly holderLabel: string } };

export type PhoneChatSource = PhoneChatInputs | PhoneChatDirect;

export type PhoneChatPanelProps = {
  readonly chat: PhoneChatSource;
  /** A chat deep link's thread: opened when set. */
  readonly threadId?: string | null;
  /** Reports active thread switches so host chrome (e.g. phone top header) can coordinate cleanly. */
  readonly onThreadChange?: (threadId: string | null) => void;
  readonly variant: "phone" | "wide";
  /** Supervisor events drawn in the conversation (questions, live handling, automatic actions). */
  readonly feed?: readonly ChatFeedEntry[];
  /** The Live conversation port; what it hears is sent like typed text. */
  readonly voicePort?: VoiceCallPort | null;
  /** Pending decisions (approvals, questions, goal contracts) pinned above the composer. */
  readonly decisionItems?: readonly DecisionShelfItem[];
  /** Whether this chat surface is visible/active for Find hotkey scoping. */
  readonly active?: boolean;
  /** The panel is the whole screen: it fills the height it is given instead of sitting in a list. */
  readonly fill?: boolean;
  /** Notices drawn above the conversation. */
  readonly banner?: ReactNode;
  /** More entries for the menu at the end of the chat's header (wide). */
  readonly menuItems?: readonly MenuItem[];
  /** Optional Activity tab content rendered inside the unified SupervisorSidePanel. */
  readonly activityContent?: ReactNode;
  readonly nowMs?: number;
};

type Sheet = "harnesses" | "inspector";

const SHEET_BUTTON =
  "inline-flex min-h-11 min-w-11 items-center justify-center gap-1.5 rounded-lg bg-chat-surface-raised px-3 text-sm font-medium text-chat-foreground transition-colors hover:bg-chat-surface-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:opacity-50";
const WIDE_HEADER_BUTTON =
  "inline-flex h-7 items-center justify-center gap-1.5 rounded-md px-2 text-xs font-medium text-chat-foreground-secondary transition-colors hover:bg-chat-row-hover hover:text-chat-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:opacity-50";

/** The pill's sentence: where chat runs, or that the holder is unreachable and `held` messages wait on this device. */
export function chatRouteText(route: PhoneChatRoute, held = 0): string {
  const ko = resolveMailLanguage() === "ko";
  const holder = route.holder?.label ?? (ko ? "수퍼바이저 컴퓨터" : "Your supervisor's computer");
  if (route.holderReachable && route.holder) return ko ? `${holder}에서 실행 중` : `Running on ${holder}`;
  const away = ko ? `${holder} 연결 안 됨` : `${holder} unreachable`;
  if (held === 0) return away;
  return ko ? `${away} · 이 기기에 ${held}개 대기` : `${away} · ${held} waiting here`;
}

export function PhoneChatPanel(props: PhoneChatPanelProps) {
  const { chat } = props;
  if ("direct" in chat) {
    const routing: PhoneChatRouting = {
      client: chat.direct.client,
      holder: { machineId: "direct", label: chat.direct.holderLabel },
      holderReachable: true,
    };
    return <PhoneChatView {...props} routing={routing} />;
  }
  return <RoutedPhoneChat {...props} chat={chat} />;
}

function RoutedPhoneChat(props: PhoneChatPanelProps & { readonly chat: PhoneChatInputs }) {
  const routing = usePhoneChatTransport(props.chat);
  const { holderMachineId, fetchFor, botId } = props.chat;
  // The owner's Stop and Start go to the computer that holds the supervisor, for its bot.
  const fetchLike = holderMachineId ? fetchFor(holderMachineId) : null;
  const supervisorSession = fetchLike && botId
    ? (verb: SupervisorSessionVerb) => phoneSupervisorSession(fetchLike, botId, verb)
    : undefined;
  return <PhoneChatView {...props} routing={routing} supervisorSession={supervisorSession} />;
}

function PhoneChatView({
  threadId,
  onThreadChange,
  variant,
  feed,
  voicePort = null,
  decisionItems,
  active = true,
  fill = false,
  banner,
  menuItems = [],
  activityContent,
  nowMs,
  routing,
  supervisorSession,
}: Omit<PhoneChatPanelProps, "chat"> & {
  readonly routing: PhoneChatRouting;
  readonly supervisorSession?: (verb: SupervisorSessionVerb) => Promise<SupervisorSessionOutcome>;
}) {
  const { client } = routing;
  // Held messages go out on a timer while any wait, not only when the chat reads the holder.
  const held = useHeldMessageDelivery(client, resolveMailLanguage());
  const wide = variant === "wide";
  const surfaceVariant = wide ? "desktop" : "mobile";
  const [activeThreadId, setActiveThreadId] = useState<string | null>(threadId ?? null);
  const onThreadChangeRef = useRef(onThreadChange);
  onThreadChangeRef.current = onThreadChange;
  const handleThreadChange = useCallback((nextId: string | null) => {
    setActiveThreadId(nextId);
    onThreadChangeRef.current?.(nextId);
  }, []);
  const [sheet, setSheet] = useState<Sheet | null>(null);
  const [inspectorTab, setInspectorTab] = useState<SupervisorSidePanelTab>("harnesses");
  const [sessionTitle, setSessionTitle] = useState<string | null>(null);

  useEffect(() => {
    if (threadId) {
      setActiveThreadId(threadId);
      onThreadChangeRef.current?.(threadId);
    }
  }, [threadId]);

  // The Session screen's strip names this session and the held messages after the panel is gone.
  useEffect(() => {
    publishPhoneChatPresence({ threadTitle: sessionTitle, queued: held });
  }, [sessionTitle, held]);

  const closeSheet = (open: boolean) => {
    if (!open) setSheet(null);
  };
  const holderLabel = routing.holder?.label ?? (resolveMailLanguage() === "ko" ? "수퍼바이저 컴퓨터" : "your supervisor's computer");
  const buttonClass = wide ? WIDE_HEADER_BUTTON : cn(SHEET_BUTTON, fill && "bg-transparent px-2 text-chat-foreground-secondary");
  const openHarnessesSheet = () => {
    setInspectorTab("harnesses");
    setSheet("harnesses");
  };
  const toggleInspector = () => {
    if (sheet === "inspector") {
      setSheet(null);
    } else {
      setInspectorTab("activity");
      setSheet("inspector");
    }
  };
  const harnessButton = (
    <button type="button" data-testid="phone-chat-open-harnesses" aria-label={resolveMailLanguage() === "ko" ? "하네스" : "Harnesses"} onClick={openHarnessesSheet} className={buttonClass}>
      <Cpu aria-hidden className="size-4" />
    </button>
  );
  const inspectorButton = activityContent ? (
    <button
      type="button"
      data-testid="supervisor-details-toggle"
      aria-label={resolveMailLanguage() === "ko" ? "세부 정보" : "Details"}
      title={resolveMailLanguage() === "ko" ? "세부 정보" : "Details"}
      aria-expanded={sheet === "inspector"}
      onClick={toggleInspector}
      className={cn(buttonClass, sheet === "inspector" && "bg-chat-row-hover text-chat-foreground")}
    >
      <PanelRight aria-hidden className="size-4" />
    </button>
  ) : null;
  // The phone screen is only the chat: that the holder is away is a message.
  const ko = resolveMailLanguage() === "ko";
  const routeMessage = ko
    ? `지금 ${holderLabel}에 연결할 수 없습니다. 보낸 메시지는 보관했다가 연결되면 보냅니다.${held > 0 ? ` 이 기기에 ${held}개가 대기 중입니다.` : ""}`
    : `I can't reach ${holderLabel} right now. What you send is kept and goes when it's back.${held > 0 ? ` ${held} waiting here.` : ""}`;
  const routeText = chatRouteText(routing, held);
  const [routeSeen, setRouteSeen] = useState<{ text: string; atMs: number } | null>(() =>
    !wide && fill && !routing.holderReachable ? { text: routeMessage, atMs: nowMs ?? Date.now() } : null,
  );
  useEffect(() => {
    if (wide || !fill || routing.holderReachable) return;
    setRouteSeen((current) =>
      current?.text === routeMessage ? current : { text: routeMessage, atMs: nowMs ?? Date.now() },
    );
  }, [fill, nowMs, routeMessage, routing.holderReachable, wide]);
  const routeNoticeAtMs = routeSeen?.text === routeMessage ? routeSeen.atMs : (nowMs ?? Date.now());
  const routeNotice: ChatFeedEntry | null =
    !wide && fill && !routing.holderReachable
      ? {
          key: "route",
          atMs: routeNoticeAtMs,
          open: true,
          node: (
            <SupervisorEvent touch label={ko ? "알림" : "heads up"} tone="warning" atMs={routeNoticeAtMs}>
              <p role="status" data-testid="phone-chat-route" data-reachable="false" className="text-phone-body text-chat-foreground">
                {routeMessage}
              </p>
            </SupervisorEvent>
          ),
        }
      : null;

  return (
    <section
      aria-label={resolveMailLanguage() === "ko" ? "수퍼바이저 채팅" : "Supervisor chat"}
      data-testid="phone-chat-panel"
      data-variant={variant}
      className={cn("flex min-w-0 flex-col gap-2", wide && !fill ? "mt-3" : null, fill && "min-h-0 flex-1 gap-0")}
    >
      {fill ? null : (
        <div className="flex min-w-0 flex-wrap items-center gap-2">
          <h2 className="min-w-0 flex-1 truncate px-1 text-phone-title font-semibold text-chat-foreground">{resolveMailLanguage() === "ko" ? "채팅" : "Chat"}</h2>
          {harnessButton}
        </div>
      )}
      {!fill || wide ? (
        <div
          className={cn(
            "flex min-w-0 flex-wrap items-center gap-2",
            wide && fill ? "shrink-0 border-b border-chat-border bg-chat-screen px-3 py-1.5" : "px-1",
          )}
        >
          <span
            role="status"
            data-testid="phone-chat-route"
            data-reachable={routing.holderReachable ? "true" : "false"}
            className={cn(
              "inline-flex max-w-full items-center truncate rounded-full bg-chat-surface-raised px-2.5 text-chat-foreground-secondary",
              wide ? "min-h-6 text-xs" : "min-h-7 text-phone-label",
            )}
          >
            {routeText}
          </span>
        </div>
      ) : null}
      <div className={cn("flex min-h-0 min-w-0 flex-1", !fill && "flex-col")}>
        <SupervisorChatSurface
          client={client}
          supervisorSession={supervisorSession}
          variant={surfaceVariant}
          // The wide remote draws this in its session column, which has no room for a session column.
          compact={wide}
          threadId={activeThreadId}
          onThreadChange={handleThreadChange}
          onTitleChange={setSessionTitle}
          holderUnavailableReason={routing.holderReachable ? null : routeMessage}
          feed={routeNotice ? [...(feed ?? []), routeNotice] : feed}
          headerActions={fill ? (
            <>
              {inspectorButton}
              {wide ? (
                // The wide column has no room for more buttons: the menu must not leave the header.
                <OverflowMenu
                  label={resolveMailLanguage() === "ko" ? "수퍼바이저 메뉴" : "More supervisor actions"}
                  trigger={<Ellipsis aria-hidden className="size-4" />}
                  items={[
                    { label: resolveMailLanguage() === "ko" ? "하네스" : "Harnesses", icon: <Cpu aria-hidden className="size-3.5" />, onSelect: openHarnessesSheet },
                    ...menuItems,
                  ]}
                />
              ) : (
                harnessButton
              )}
            </>
          ) : undefined}
          banner={banner}
          voicePort={voicePort}
          hostId={routing.holder?.machineId ?? client.computer}
          decisionItems={decisionItems}
          readOnly={false}
          active={active}
          className={fill ? "min-h-0 flex-1" : undefined}
        />

        <SupervisorSidePanel
          open={sheet === "harnesses" || sheet === "inspector"}
          onOpenChange={closeSheet}
          activeTab={inspectorTab}
          onTabChange={setInspectorTab}
          client={client}
          activityContent={activityContent}
          threadId={null}
          computerLabel={holderLabel}
          readOnly={!routing.holderReachable}
          forceSheet
          title={sheet === "harnesses" ? (resolveMailLanguage() === "ko" ? "하네스" : "Harnesses") : resolveMailLanguage() === "ko" ? "세부 정보" : "Details"}
          testId={sheet === "harnesses" ? "phone-chat-harness-sheet" : "supervisor-details"}
          variant={surfaceVariant}
        />
      </div>

    </section>
  );
}
