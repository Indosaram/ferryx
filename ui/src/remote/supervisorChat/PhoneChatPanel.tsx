// Supervisor chat on the phone and the wide remote: the shared chat surface over a client routed
// to the lease holder (or, with the holder unreachable, to the first reachable standby that
// queues sends), and a sheet for the read-only harness list. Where chat runs is not said, and a holder out of
// touch is only the chat's reconnecting spinner. There is no control here that moves the supervisor; `ferryx hub move-here` stays the only way.
import { Cpu, Ellipsis, PanelRight } from "lucide-react";
import { useCallback, useEffect, useRef, useState, type ReactNode } from "react";

import { SupervisorChatSurface, type ChatFeedEntry } from "../../components/supervisorChat/SupervisorChatSurface";
import { OverflowMenu, type MenuItem } from "../../components/supervisorPanel/controls";
import { SupervisorSidePanel, type SupervisorSidePanelTab } from "../../components/supervisorPanel/SupervisorSidePanel";
import { appLanguage } from "../../mail/app/i18n/language";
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
import { usePhoneChatTransport, type PhoneChatRouting } from "./usePhoneChatTransport";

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
  readonly onOpenExternal?: (url: string) => void;
};

type Sheet = "harnesses" | "inspector";

const SHEET_BUTTON =
  "inline-flex min-h-11 min-w-11 items-center justify-center gap-1.5 rounded-lg bg-chat-surface-raised px-3 text-sm font-medium text-chat-foreground transition-colors hover:bg-chat-surface-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:opacity-50";
const WIDE_HEADER_BUTTON =
  "inline-flex h-7 items-center justify-center gap-1.5 rounded-md px-2 text-xs font-medium text-chat-foreground-secondary transition-colors hover:bg-chat-row-hover hover:text-chat-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:opacity-50";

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
  onOpenExternal,
  routing,
  supervisorSession,
}: Omit<PhoneChatPanelProps, "chat"> & {
  readonly routing: PhoneChatRouting;
  readonly supervisorSession?: (verb: SupervisorSessionVerb) => Promise<SupervisorSessionOutcome>;
}) {
  const { client } = routing;
  // Held messages go out on a timer while any wait, not only when the chat reads the holder.
  const held = useHeldMessageDelivery(client);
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
  const holderLabel = routing.holder?.label ?? (appLanguage() === "ko" ? "수퍼바이저 컴퓨터" : "your supervisor's computer");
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
    <button type="button" data-testid="phone-chat-open-harnesses" aria-label={appLanguage() === "ko" ? "하네스" : "Harnesses"} onClick={openHarnessesSheet} className={buttonClass}>
      <Cpu aria-hidden className="size-4" />
    </button>
  );
  const inspectorButton = activityContent ? (
    <button
      type="button"
      data-testid="supervisor-details-toggle"
      aria-label={appLanguage() === "ko" ? "세부 정보" : "Details"}
      title={appLanguage() === "ko" ? "세부 정보" : "Details"}
      aria-expanded={sheet === "inspector"}
      onClick={toggleInspector}
      className={cn(buttonClass, sheet === "inspector" && "bg-chat-row-hover text-chat-foreground")}
    >
      <PanelRight aria-hidden className="size-4" />
    </button>
  ) : null;
  return (
    <section
      aria-label={appLanguage() === "ko" ? "수퍼바이저 채팅" : "Supervisor chat"}
      data-testid="phone-chat-panel"
      data-variant={variant}
      className={cn("flex min-w-0 flex-col gap-2", wide && !fill ? "mt-3" : null, fill && "min-h-0 flex-1 gap-0")}
    >
      {fill ? null : (
        <div className="flex min-w-0 flex-wrap items-center gap-2">
          <h2 className="min-w-0 flex-1 truncate px-1 text-phone-title font-semibold text-chat-foreground">{appLanguage() === "ko" ? "채팅" : "Chat"}</h2>
          {harnessButton}
        </div>
      )}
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
          reconnecting={!routing.holderReachable}
          feed={feed}
          headerActions={fill ? (
            <>
              {inspectorButton}
              {wide ? (
                // The wide column has no room for more buttons: the menu must not leave the header.
                <OverflowMenu
                  label={appLanguage() === "ko" ? "수퍼바이저 메뉴" : "More supervisor actions"}
                  trigger={<Ellipsis aria-hidden className="size-4" />}
                  items={[
                    { label: appLanguage() === "ko" ? "하네스" : "Harnesses", icon: <Cpu aria-hidden className="size-3.5" />, onSelect: openHarnessesSheet },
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
          onOpenExternal={onOpenExternal}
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
          title={sheet === "harnesses" ? (appLanguage() === "ko" ? "하네스" : "Harnesses") : appLanguage() === "ko" ? "세부 정보" : "Details"}
          testId={sheet === "harnesses" ? "phone-chat-harness-sheet" : "supervisor-details"}
          variant={surfaceVariant}
        />
      </div>

    </section>
  );
}
