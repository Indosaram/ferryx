import {
  Bot,
  ChevronLeft,
  ChevronRight,
  Ellipsis,
  History,
  Layers,
  MessageSquare,
  Palette,
  Pause,
  Play,
  Plus,
  Shield,
  UserRound,
} from "lucide-react";
import { useEffect, useMemo, useRef, useState, type ReactNode, type TouchEvent } from "react";

import { useSoftKeyboardOpen } from "../../components/MobileKeyDock";
import { SupervisorCallButton } from "../../components/supervisor/SupervisorCallButton";
import { Composer } from "../../components/supervisorPanel/Composer";
import { toComposerResult } from "../../components/supervisorPanel/composerResult";
import { SUPERVISOR_COPY, undoneNotice } from "../../components/supervisorPanel/copy";
import {
  FeedbackLine,
  OverflowMenu,
  StopControl,
  useSupervisorControls,
  type MenuItem,
} from "../../components/supervisorPanel/controls";
import type { ChatFeedEntry } from "../../components/supervisorChat/SupervisorChatSurface";
import type { DecisionShelfItem } from "../chat/DockedDecisionShelf";
import { LogLine } from "../../components/supervisorPanel/ActionLog";
import { DecisionCard } from "../../components/supervisorPanel/DecisionCard";
import { logLine } from "../../components/supervisorPanel/PanelSurface";
import { SupervisorEvent } from "../../components/supervisorPanel/SupervisorEvent";
import { LiveDecision } from "../../components/supervisorPanel/LiveDecision";
import { SecretRequestCard } from "../../components/supervisorPanel/SecretRequestCard";
import { PrSection } from "../../components/supervisorPanel/PrSection";
import { DeliveryPill, HeldDraftIndicator, HeldRowList, SnoozedPill } from "../../components/supervisorPanel/Rows";
import { SetupCard } from "../../components/supervisorPanel/SetupCard";
import { StatusGlyph } from "../../components/supervisorPanel/StatusGlyph";
import { StopReasonLine, useStopReasonActions } from "../../components/supervisorPanel/StopReasonLine";
import { ErrorNote } from "../../components/ui/ErrorNote";
import { activeRuleCount, SupervisorRulesList } from "../../components/supervisorPanel/SupervisorRulesList";
import { TranscriptSection } from "../../components/supervisorPanel/TranscriptSection";
import { cn } from "../../lib/cn";
import { DEFAULT_BOT_ID } from "../../lib/supervisorBots";
import { setSupervisorDecisions } from "../../lib/supervisorMoodStore";
import type { PanelActions } from "../../lib/supervisorPanel/actions";
import { buildAllSessionsList, type SessionFilter, type UnifiedSessionItem } from "../../lib/supervisorPanel/allSessions";
import type { PrLane, WorkItem } from "../../lib/supervisorPanel/contract";
import { describeGoalBlock } from "../../lib/supervisorPanel/goalBlocks";
import { bandOfGlyph, buildPanelView, inboxAnswerRequest, needsYouCount, SESSION_TRIAGE_LABELS, type DecisionView } from "../../lib/supervisorPanel/model";
import { buildPrLaneView } from "../../lib/supervisorPanel/prLane";
import { clockTime } from "../../lib/supervisorPanel/timeFormat";
import { useSessionTriage, useSnoozeWake, type SessionTriagePort } from "../../lib/supervisorPanel/usePanelAttention";
import type { TranscriptSource } from "../../lib/supervisorPanel/useTranscript";
import type { HubMessenger } from "../../lib/supervisorModel";
import type { UnifiedGoal, UnifiedSupervisorClient, UnifiedSupervisorView } from "../../lib/unifiedSupervisor";
import { useVoiceConversation } from "../../lib/useVoiceConversation";
import type { VoiceCallPort } from "../../lib/voiceCall";
import { ORCHESTRATION_COPY, OrchestrationPanel } from "../../components/supervisorPanel/OrchestrationPanel";
import { useFocusedDecision } from "../decisionDeepLink";
import { HOME_HEADER_ICON, PhoneHomeHeader } from "../home/PhoneHomeHeader";
import { PullToRefreshIndicator } from "../home/PullToRefreshIndicator";
import { useOverlayHistory } from "../home/usePhoneNavigation";
import type { SealedSecretEnvelope } from "../secretSeal";
import { PhoneChatPanel, type PhoneChatSource } from "../supervisorChat/PhoneChatPanel";
import { pullContentProps, usePullToRefresh } from "../home/usePullToRefresh";
import { useStablePick } from "../../lib/useStablePick";
import { sessionTriageChips, type SessionTriageChips } from "./panelModel";
import { SupervisorReconnecting } from "../../components/supervisorPanel/SupervisorReconnecting";
import type { SupervisorNotice } from "./leaseFeed";
import type { PanelState } from "./usePhonePanel";
import { localized, tr } from "../../mail/app/i18n/language";
import { CHAT_COPY } from "../chat/chatCopy";

const PHONE_COPY = localized({
  en: {
    unavailable: "The supervisor is not available on your computer yet.",
    previousQuestion: "Previous question",
    nextQuestion: "Next question",
    questionOf: (index: number, count: number) => `Question ${index} of ${count} · swipe for more`,
    seeAll: (count: number) => `See all ${count}`,
    all: "All",
    waiting: "Waiting",
    running: "Running",
  },
  ko: {
    unavailable: "아직 내 컴퓨터에서 수퍼바이저를 쓸 수 없습니다.",
    previousQuestion: "이전 질문",
    nextQuestion: "다음 질문",
    questionOf: (index: number, count: number) => `질문 ${index}/${count} · 밀어서 더 보기`,
    seeAll: (count: number) => `${count}개 모두 보기`,
    all: "전체",
    waiting: "대기",
    running: "실행 중",
  },
});

/** Why there is no panel to show, when only the person can change that; null while it is waited for. */
export function panelMissingText(state: PanelState): string | null {
  if (state.kind === "unhosted") return state.message;
  return state.kind === "unsupported" ? PHONE_COPY.unavailable : null;
}

export type PhoneSupervisorHomeProps = {
  readonly state: PanelState;
  readonly now: number;
  readonly actions: PanelActions;
  readonly transcript?: TranscriptSource;
  readonly onRefresh: () => Promise<unknown> | void;
  readonly onStartSession?: () => void;
  readonly computerLabel?: string;
  readonly headerAction?: ReactNode;
  readonly onOpenAccount?: () => void;
  readonly onOpenAppearance?: () => void;
  readonly onOpenMachines?: () => void;
  readonly resume?: { readonly title: string; readonly subtitle: string; readonly onOpen: () => void } | null;
  /** What the supervisor has to tell the owner (lease news), drawn as its messages in the chat. */
  readonly notices?: readonly SupervisorNotice[];
  readonly suppressSetupCard?: boolean;
  readonly prLane?: PrLane | null;
  readonly voice?: {
    readonly port: VoiceCallPort;
    readonly view: UnifiedSupervisorView;
    readonly client: UnifiedSupervisorClient;
    readonly projectId: string | null;
  } | null;
  /** Synced session triage (Done / Snooze / Undo), inbox answers and held-draft clears. */
  readonly triage?: SessionTriagePort | null;
  /**
   * The panel host's account machine id. A secret request is sealed to the attach key this device
   * pinned for it; without it (or without `triage`) no secret request card is drawn.
   */
  readonly machineId?: string | null;
  /** A session snooze ended: ask the host for a resync. Defaults to `onRefresh`. */
  readonly onSnoozeWake?: () => void;
  /** The shown host's client for parts and limits; omitted while it cannot be reached. */
  readonly orchestration?: {
    readonly client: UnifiedSupervisorClient;
    readonly changed: unknown;
    readonly messengers?: readonly HubMessenger[];
    readonly goals?: readonly UnifiedGoal[];
  } | null;
  /** The bot switcher, drawn beside the title. */
  readonly switcher?: ReactNode;
  /** Project-decision switches and automations of the panel host, shown with the rules. */
  readonly settings?: ReactNode;
  /** The shown bot and its computer: the screen is remounted when it changes. */
  readonly botScope?: string;
  /** No call for the shown bot: its computer is not the one a call would reach. */
  readonly noCall?: boolean;
  /** Supervisor chat on the account's machines; omitted, no chat panel. */
  readonly chat?: PhoneChatSource | null;
  /** A chat deep link's thread, opened in the chat panel. */
  readonly chatThreadId?: string | null;
};

type PhoneSupervisorSubview = "home" | "sessions" | "activity" | "conversation" | "rules" | "agents";

/** How many running sessions the home screen previews before "See all". */
const RUNNING_PREVIEW = 3;
/** A horizontal swipe this long (px) moves the decision pager. */
const SWIPE_PX = 48;

const ROW_BUTTON =
  "flex min-h-[54px] w-full min-w-0 items-center gap-3 px-4 py-2.5 text-left transition-colors hover:bg-chat-row-hover active:bg-chat-row-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring";
const INSET_DIVIDER = "relative before:pointer-events-none before:absolute before:left-[52px] before:right-0 before:top-0 before:h-px before:bg-chat-border/50";
const PLAIN_DIVIDER = "relative before:pointer-events-none before:absolute before:left-4 before:right-0 before:top-0 before:h-px before:bg-chat-border/50";
const GROUP_HEADING = "flex items-center justify-between px-3.5 text-phone-label uppercase tracking-[0.02em] text-chat-foreground-secondary";
/** Subviews slide in from the right; reduced motion shows them at once. */
const SUBVIEW_ENTER = "animate-in fade-in slide-in-from-right-4 duration-200 motion-reduce:animate-none";

function SubviewHeader({ title, onBack, action }: { title: string; onBack: () => void; action?: ReactNode }) {
  return (
    <header className="flex min-h-11 items-center justify-between gap-2">
      <div className="-ml-2 flex min-w-0 flex-1 items-center gap-0.5">
        <button type="button" aria-label={tr("Back to Supervisor", "수퍼바이저로 돌아가기")} onClick={onBack} className={HOME_HEADER_ICON}>
          <ChevronLeft aria-hidden className="size-6" />
        </button>
        <h1 className="min-w-0 truncate text-xl font-bold leading-7 tracking-[-0.015em] text-chat-foreground">{title}</h1>
      </div>
      {action}
    </header>
  );
}

export function PhoneSupervisorHome(props: PhoneSupervisorHomeProps) {
  const { state, now, actions, headerAction, onOpenAccount, onOpenAppearance, onStartSession } = props;
  // Nothing sits between the message box and an open keyboard.
  const keyboardOpen = useSoftKeyboardOpen();
  const resume = keyboardOpen ? null : props.resume;
  const scrollRef = useRef<HTMLDivElement>(null);
  const pull = usePullToRefresh(scrollRef, props.onRefresh);
  const pullContent = pullContentProps(pull);

  const [subview, setSubview] = useState<PhoneSupervisorSubview>("home");
  const [activeChatThreadId, setActiveChatThreadId] = useState<string | null>(props.chatThreadId ?? null);
  const [sessionFilter, setSessionFilter] = useState<SessionFilter>("all");
  const swipeStart = useRef<{ x: number; y: number } | null>(null);

  useEffect(() => {
    if (props.chatThreadId !== undefined) setActiveChatThreadId(props.chatThreadId ?? null);
  }, [props.chatThreadId]);
  // A notice keeps the time it first appeared, so it stays where it arrived in the conversation.
  const [noticeSeenAt, setNoticeSeenAt] = useState<Record<string, number>>({});
  const seenKeysSignature = useMemo(() => {
    const snap = state.kind === "ready" ? state.snapshot : null;
    const keys: string[] = (props.notices ?? []).map((item) => item.key);
    if (panelMissingText(state)) keys.push("panel-missing");
    if (snap && !props.suppressSetupCard) keys.push("setup");
    if (snap) keys.push("paused", "unsupervised");
    return keys.join("\n");
  }, [props.notices, props.suppressSetupCard, state]);
  useEffect(() => {
    const keys = seenKeysSignature ? seenKeysSignature.split("\n") : [];
    if (keys.length === 0) return;
    setNoticeSeenAt((prev) => {
      let changed = false;
      const next = { ...prev };
      const stamp = props.now ?? Date.now();
      for (const k of keys) {
        if (next[k] === undefined) {
          next[k] = stamp;
          changed = true;
        }
      }
      return changed ? next : prev;
    });
  }, [props.now, seenKeysSignature]);

  // A subview is its own history entry: the platform back gesture returns to the home screen
  // instead of leaving the Supervisor tab.
  useOverlayHistory(subview !== "home", () => setSubview("home"));
  // Every screen starts at its top.
  useEffect(() => {
    scrollRef.current?.scrollTo?.({ top: 0 });
  }, [subview]);

  const rawSnapshot = state.kind === "ready" ? state.snapshot : null;
  const triage = useSessionTriage(props.triage, rawSnapshot?.sessions);
  const onSnoozeWake = props.onSnoozeWake ?? props.onRefresh;
  const judgedNow = useSnoozeWake(rawSnapshot?.sessions ?? [], now, () => void onSnoozeWake());
  const applyTriage = triage.apply;
  const snapshot = useMemo(() => (rawSnapshot ? applyTriage(rawSnapshot) : null), [rawSnapshot, applyTriage]);
  const view = useMemo(() => (snapshot ? buildPanelView(snapshot, { nowMs: judgedNow }) : null), [snapshot, judgedNow]);
  const phoneMoodId = props.chat
    ? ("direct" in props.chat ? props.chat.direct.client.botId : props.chat.botId) ?? DEFAULT_BOT_ID
    : DEFAULT_BOT_ID;
  useEffect(() => {
    setSupervisorDecisions(phoneMoodId, view?.decisions.length ?? 0, view?.handling.length ?? 0);
  }, [phoneMoodId, view?.decisions.length, view?.handling.length]);
  const controls = useSupervisorControls(actions, view?.paused ?? false);
  const { feedback } = controls;
  const stopActions = useStopReasonActions(props.orchestration?.client, "phone", props.orchestration?.goals);
  const stoppedWork = (snapshot?.work ?? []).filter((item) => describeGoalBlock(item.blocks) !== null);
  const allSessions = useMemo(
    () => (snapshot && view ? buildAllSessionsList(snapshot, view, judgedNow) : []),
    [snapshot, view, judgedNow],
  );
  const prView = useMemo(
    () => (props.prLane ? buildPrLaneView(props.prLane, []) : null),
    [props.prLane],
  );
  const mentions = useMemo(
    () => (snapshot?.sessions ?? []).map((s) => ({ sessionRef: s.sessionRef, title: s.title, computer: s.hostLabel })),
    [snapshot],
  );
  const ready = Boolean(snapshot && view && !snapshot.setupRequired);
  // Chat owns the screen when ready: voice in chat mode routes directly through SupervisorChatClient.
  const chatFirst = Boolean(props.chat && ready && view);
  const converseText = (text: string) =>
    actions.converse(text, []).then((result) => (result.ok && result.reply ? result.reply.text : ""));
  const voiceConversation = useVoiceConversation({
    port: chatFirst ? null : (props.voice?.port ?? null),
    send: converseText,
  });

  const decisionCount = view?.decisions.length ?? 0;
  const [decisionIdx, setDecisionIdx] = useStablePick(
    (view?.decisions ?? []).map((decision) => `${decision.sessionRef}\u0000${decision.promptId}`),
  );
  const activeDecision = view && decisionCount > 0 ? view.decisions[decisionIdx] : null;
  const secretMetaFor = (decision: DecisionView) =>
    decision.origin === "inboxSecret"
      ? rawSnapshot?.decisions.find((escalation) => escalation.prompt.promptId === decision.promptId)?.prompt.secretMeta ?? null
      : null;
  const [deniedSecrets, setDeniedSecrets] = useState<ReadonlySet<string>>(() => new Set());
  /** Sends only the sealed envelope; the plaintext never leaves `SecretRequestCard`. */
  const shareSecret = async (port: SessionTriagePort, askId: string, envelope: SealedSecretEnvelope) => {
    const request = inboxAnswerRequest(askId, "", port.newRequestId?.() ?? globalThis.crypto.randomUUID());
    const result = await port.send({ ...request, body: { ...request.body, sealedPayload: envelope } });
    if (!result.ok) throw new Error(result.code);
  };

  /** One question's card: an inbox ask, a sealed-secret request, or a session prompt. */
  const decisionNode = (decision: DecisionView): ReactNode => (
    decision.origin === "inboxAsk" && props.triage ? (
                    <DecisionCard
                      touch
                      origin="inboxAsk"
                      sessionName={decision.sessionTitle}
                      computer={decision.hostLabel ?? ""}
                      question={decision.question}
                      command={decision.command}
                      options={[...decision.options].sort((a, b) => a.index - b.index).map((option) => option.label)}
                      recommendation={null}
                      onAnswer={(index) => {
                        const option = decision.options.find((item) => item.index === index);
                        if (option) void triage.answerInbox(decision.promptId, option.label, index);
                      }}
                      onOpenTerminal={() => actions.openSession(decision.sessionRef)}
                    />
                  ) : decision.origin === "inboxSecret" && props.triage && props.machineId && secretMetaFor(decision) ? (
                    <LiveDecision
                      decision={decision}
                      actions={actions}
                      touch
                      renderSecretRequest={() => {
                        const port = props.triage;
                        const machineId = props.machineId;
                        if (!port || !machineId) return null;
                        if (deniedSecrets.has(decision.promptId)) {
                          return (
                            <p role="status" data-testid="secret-request-denied" className="px-1 text-phone-body text-chat-foreground-secondary">
                              {tr("Denied. Nothing was shared.", "거부했습니다. 아무것도 공유하지 않았습니다.")}
                            </p>
                          );
                        }
                        return (
                          <SecretRequestCard
                            touch
                            itemId={decision.promptId}
                            machineId={machineId}
                            hostLabel={decision.hostLabel ?? props.computerLabel ?? "your computer"}
                            secretMeta={secretMetaFor(decision)!}
                            onShare={(envelope) => shareSecret(port, decision.promptId, envelope)}
                            onDeny={() => setDeniedSecrets((prev) => new Set(prev).add(decision.promptId))}
                          />
                        );
                      }}
                    />
                  ) : (
                    <LiveDecision decision={decision} actions={actions} touch />
                  )
  );

  const waitingSessions = allSessions.filter((s) => s.bucket === "waiting");
  const runningSessions = allSessions.filter((s) => s.bucket === "running");
  const finishedSessions = allSessions.filter((s) => s.bucket === "finished");
  const waitingRows = view ? view.sessions.filter((row) => row.waiting) : [];

  // A deep link (alert tap) names a decision card or a waiting row; it is shown even while the
  // list is held under a finger.
  const focused = useFocusedDecision([...(view?.decisions ?? []), ...waitingRows].map((item) => item.sessionRef));
  const focusedRef = useRef(focused);
  focusedRef.current = focused;
  const focusedDecisionIdx = focused && view ? view.decisions.findIndex((decision) => decision.sessionRef === focused.sessionRef) : -1;
  useEffect(() => {
    if (focusedDecisionIdx < 0) return;
    setSubview("home");
    setDecisionIdx(focusedDecisionIdx);
    focusedRef.current?.done();
  }, [focusedDecisionIdx, setDecisionIdx]);
  const revealWaitingRef = focused && focusedDecisionIdx < 0 ? focused.sessionRef : null;

  const sessionByRef = useMemo(() => new Map((snapshot?.sessions ?? []).map((session) => [session.sessionRef, session] as const)), [snapshot]);
  const chipsFor = (sessionRef: string): SessionTriageChips | null => {
    const session = sessionByRef.get(sessionRef);
    return session ? sessionTriageChips(session, judgedNow) : null;
  };
  const chipLine = (chips: SessionTriageChips | null) =>
    chips && (chips.snoozedLabel || chips.delivery) ? (
      <span className="mt-0.5 flex flex-wrap gap-1">
        {chips.snoozedLabel ? <SnoozedPill label={chips.snoozedLabel} /> : null}
        {chips.delivery ? <DeliveryPill delivery={chips.delivery} /> : null}
      </span>
    ) : null;
  const heldDraftLine = (sessionRef: string, chips: SessionTriageChips | null) => {
    const held = chips?.heldDraft;
    if (!held) return null;
    const draftRequestId = held.draftRequestId;
    return (
      <HeldDraftIndicator
        touch
        heldDraft={{
          unknown: held.unknown,
          onClear: props.triage && draftRequestId ? () => void triage.clearUnknownDraft(sessionRef, draftRequestId) : undefined,
        }}
      />
    );
  };
  const triageMenu = (sessionRef: string, title: string): ReactNode => {
    const session = sessionByRef.get(sessionRef);
    if (!props.triage || !session) return null;
    const pending = triage.pending.has(sessionRef);
    return (
      <OverflowMenu
        label={tr(`Session triage for ${title}`, `${title} 세션 분류`)}
        touch
        triggerTestId="session-triage-menu"
        trigger={<Ellipsis aria-hidden className="size-4" />}
        items={[
          { label: SESSION_TRIAGE_LABELS.done, disabled: pending, onSelect: () => void triage.mark(session, "done"), testId: "session-triage-done" },
          { label: SESSION_TRIAGE_LABELS.snooze1h, disabled: pending, onSelect: () => void triage.mark(session, "snooze1h"), testId: "session-triage-snooze-1h" },
          {
            label: SESSION_TRIAGE_LABELS.snoozeUntil0900,
            disabled: pending,
            onSelect: () => void triage.mark(session, "snoozeUntil0900"),
            testId: "session-triage-snooze-0900",
          },
        ]}
      />
    );
  };
  /** A row button, alone or beside its triage menu with its held-draft line under it. */
  const withTriage = (sessionRef: string, title: string, idx: number, chips: SessionTriageChips | null, button: (divided: boolean) => ReactNode) => {
    const menu = triageMenu(sessionRef, title);
    const held = heldDraftLine(sessionRef, chips);
    if (!menu && !held) return button(idx > 0);
    return (
      <div key={sessionRef} className={cn("flex flex-col", idx > 0 && INSET_DIVIDER)}>
        <div className="flex items-center pr-1">
          {button(false)}
          {menu}
        </div>
        {held ? <div className="pb-2 pl-[52px]">{held}</div> : null}
      </div>
    );
  };
  const rulesOnCount = snapshot ? activeRuleCount(snapshot.rules) : 0;
  const messages = props.transcript?.messages ?? [];


  const goSessions = (filter: SessionFilter) => {
    setSessionFilter(filter);
    setSubview("sessions");
  };
  const back = () => setSubview("home");

  const onSwipeStart = (event: TouchEvent) => {
    const touch = event.touches[0];
    swipeStart.current = touch ? { x: touch.clientX, y: touch.clientY } : null;
  };
  const onSwipeEnd = (event: TouchEvent) => {
    const start = swipeStart.current;
    swipeStart.current = null;
    const touch = event.changedTouches[0];
    if (!start || !touch || decisionCount < 2) return;
    const dx = touch.clientX - start.x;
    const dy = touch.clientY - start.y;
    if (Math.abs(dx) < SWIPE_PX || Math.abs(dx) < Math.abs(dy) * 1.5) return;
    setDecisionIdx(dx < 0 ? Math.min(decisionCount - 1, decisionIdx + 1) : Math.max(0, decisionIdx - 1));
  };

  const supervisorMenu: MenuItem[] = [];
  if (ready && view) {
    supervisorMenu.push({
      label: view.paused ? SUPERVISOR_COPY.resume : SUPERVISOR_COPY.pause,
      icon: view.paused ? <Play aria-hidden className="size-4" /> : <Pause aria-hidden className="size-4" />,
      disabled: controls.pausing,
      onSelect: () => void controls.togglePause(),
    });
  }
  if (onStartSession) supervisorMenu.push({ get label() { return tr("New session", "새 세션"); }, icon: <Plus aria-hidden className="size-4" />, onSelect: onStartSession });
  if (chatFirst && view) {
    supervisorMenu.push(
      { label: `${SUPERVISOR_COPY.allSessions} (${allSessions.length})`, icon: <Layers aria-hidden className="size-4" />, onSelect: () => goSessions("all"), testId: "phone-supervisor-open-sessions" },
      { label: SUPERVISOR_COPY.doneToday, icon: <History aria-hidden className="size-4" />, onSelect: () => setSubview("activity"), testId: "phone-supervisor-open-activity" },
      { label: `${SUPERVISOR_COPY.rules} (${rulesOnCount} on)`, icon: <Shield aria-hidden className="size-4" />, onSelect: () => setSubview("rules"), testId: "phone-supervisor-open-rules" },
    );
    if (props.orchestration) {
      supervisorMenu.push({ label: ORCHESTRATION_COPY.title, icon: <Bot aria-hidden className="size-4" />, onSelect: () => setSubview("agents"), testId: "phone-supervisor-open-agents" });
    }
    if (messages.length > 0) {
      supervisorMenu.push({ label: SUPERVISOR_COPY.conversation, icon: <MessageSquare aria-hidden className="size-4" />, onSelect: () => setSubview("conversation"), testId: "phone-supervisor-open-conversation" });
    }
  }
  // The app's own settings live behind the profile button, apart from what the supervisor does.
  const profileMenu: MenuItem[] = [];
  if (onOpenAppearance) profileMenu.push({ get label() { return tr("Appearance", "모양"); }, icon: <Palette aria-hidden className="size-4" />, onSelect: onOpenAppearance });
  if (onOpenAccount) {
    profileMenu.push({ get label() { return tr("Account", "계정"); }, icon: <UserRound aria-hidden className="size-4" />, onSelect: onOpenAccount, testId: "account-open" });
  }

  const renderSessionRow = (item: UnifiedSessionItem, idx: number) => {
    const chips = chipsFor(item.sessionRef);
    return withTriage(item.sessionRef, item.title, idx, chips, (divided) => (
    <button
      key={item.sessionRef}
      type="button"
      data-testid="session-row"
      data-state={item.glyph}
      onClick={() => actions.openSession(item.sessionRef)}
      className={cn(ROW_BUTTON, divided && INSET_DIVIDER)}
    >
      <span className="grid size-6 shrink-0 place-items-center">
        <StatusGlyph state={item.glyph} />
      </span>
      <span className="min-w-0 flex-1">
        <span className="block truncate text-phone-input text-chat-foreground">{item.title}</span>
        <span className="block truncate text-phone-label text-chat-foreground-secondary">{item.detail}</span>
        {chipLine(chips)}
      </span>
      {item.statusLabel ? (
        <span className={cn("shrink-0 text-phone-label font-medium", item.retrying ? "text-status-working" : "text-status-warning")}>
          {item.statusLabel}
        </span>
      ) : null}
      <ChevronRight aria-hidden className="size-4 shrink-0 text-chat-foreground-tertiary" />
    </button>
    ));
  };

  const navRow = (testId: string, icon: ReactNode, label: string, count: ReactNode, onOpen: () => void, idx: number, detail?: string) => (
    <button type="button" data-testid={testId} onClick={onOpen} className={cn(ROW_BUTTON, idx > 0 && INSET_DIVIDER)}>
      <span className="grid size-6 shrink-0 place-items-center text-chat-foreground-secondary">{icon}</span>
      <span className="min-w-0 flex-1">
        <span className="block text-phone-input text-chat-foreground">{label}</span>
        {detail ? <span className="block truncate text-phone-label text-chat-foreground-secondary">{detail}</span> : null}
      </span>
      <span className="text-phone-input tabular-nums text-chat-foreground-secondary">{count}</span>
      <ChevronRight aria-hidden className="size-4 shrink-0 text-chat-foreground-tertiary" />
    </button>
  );

  const homeBody = () => {
    if (state.kind === "loading") {
      return (
        <div data-testid="phone-panel-loading" role="status" aria-label={tr("Checking your computers…", "컴퓨터 확인 중…")} className="flex flex-col gap-3">
          <p className="px-1 text-sm text-chat-foreground-secondary">{tr("Checking your computers…", "컴퓨터 확인 중…")}</p>
          {[0, 1].map((i) => (
            <div key={i} className="h-24 animate-pulse rounded-[20px] bg-chat-surface-raised motion-reduce:animate-none" />
          ))}
        </div>
      );
    }
    if (!snapshot || !view) {
      const missing = panelMissingText(state);
      return missing ? (
        <p data-testid="phone-panel-missing" role="status" className="px-1 text-sm text-chat-foreground-secondary">{missing}</p>
      ) : (
        <SupervisorReconnecting fill className="min-h-60" error={state.kind === "reconnecting" ? state.error : undefined} onOpenMachines={props.onOpenMachines ?? null} />
      );
    }
    if (view.setupRequired) {
      return props.suppressSetupCard ? null : (
        <SetupCard
          touch
          computer={props.computerLabel ?? "your computer"}
          onTurnOn={() => void controls.turnOn()}
          pending={controls.setupPending}
          error={controls.setupError}
        />
      );
    }
    const handlingCount = view.handling.length;
    return (
      <>
        {view.paused ? (
          <div className="flex items-center gap-3 rounded-xl bg-chat-surface-raised px-4 py-3">
            <Pause aria-hidden className="size-5 shrink-0 text-chat-foreground-secondary" />
            <div className="min-w-0 flex-1">
              <p className="text-phone-input font-semibold text-chat-foreground">{SUPERVISOR_COPY.paused}</p>
              <p className="text-sm text-chat-foreground-secondary">{SUPERVISOR_COPY.pausedDetail}</p>
            </div>
            <button
              type="button"
              disabled={controls.pausing}
              onClick={() => void controls.togglePause()}
              className="inline-flex min-h-11 shrink-0 items-center justify-center rounded-lg bg-primary/15 px-3.5 text-sm font-semibold text-chat-link disabled:opacity-50"
            >
              {tr("Resume", "재개")}
            </button>
          </div>
        ) : null}

        {needsYouCount(view) > 0 ? (
          <section aria-label={SUPERVISOR_COPY.needsYou} className="flex flex-col gap-2">
            {activeDecision ? (
              <div onTouchStart={onSwipeStart} onTouchEnd={onSwipeEnd} data-testid="decision-swipe-area">
                <div key={activeDecision.sessionRef} className="animate-in fade-in slide-in-from-right-2 duration-200 motion-reduce:animate-none">
                  {decisionNode(activeDecision)}
                </div>
              </div>
            ) : null}
            {decisionCount > 1 ? (
              <div className="-my-1.5 flex items-center justify-center gap-2" data-testid="decision-pager">
                <button
                  type="button"
                  aria-label={PHONE_COPY.previousQuestion}
                  disabled={decisionIdx === 0}
                  onClick={() => setDecisionIdx(Math.max(0, decisionIdx - 1))}
                  className="grid size-11 place-items-center rounded-full text-chat-foreground-secondary transition-colors hover:text-chat-foreground disabled:opacity-30"
                >
                  <ChevronLeft aria-hidden className="size-4" />
                </button>
                <span role="status" className="min-w-[8rem] text-center text-phone-label tabular-nums text-chat-foreground-secondary">
                  {PHONE_COPY.questionOf(decisionIdx + 1, decisionCount)}
                </span>
                <button
                  type="button"
                  aria-label={PHONE_COPY.nextQuestion}
                  disabled={decisionIdx >= decisionCount - 1}
                  onClick={() => setDecisionIdx(Math.min(decisionCount - 1, decisionIdx + 1))}
                  className="grid size-11 place-items-center rounded-full text-chat-foreground-secondary transition-colors hover:text-chat-foreground disabled:opacity-30"
                >
                  <ChevronRight aria-hidden className="size-4" />
                </button>
              </div>
            ) : null}
            {waitingRows.length > 0 ? (
              <div className="overflow-hidden rounded-xl bg-chat-surface-raised">
                <HeldRowList
                  label={SUPERVISOR_COPY.waitingForYou}
                  rows={waitingRows}
                  keyOf={(row) => row.sessionRef}
                  bandOf={(row) => bandOfGlyph(row.glyph)}
                  revealKey={revealWaitingRef}
                  onRevealed={() => focusedRef.current?.done()}
                  renderRow={(row, idx) => {
                    const chips = chipsFor(row.sessionRef);
                    return withTriage(row.sessionRef, row.title, idx, chips, (divided) => (
                  <button
                    key={row.sessionRef}
                    type="button"
                    data-testid="waiting-row"
                    onClick={() => actions.openSession(row.sessionRef)}
                    className={cn(ROW_BUTTON, divided && INSET_DIVIDER)}
                  >
                    <span className="grid size-6 shrink-0 place-items-center">
                      <StatusGlyph state={row.glyph === "failed" ? "failed" : "needs"} />
                    </span>
                    <span className="min-w-0 flex-1">
                      <span className="block truncate text-phone-input text-chat-foreground">{row.title}</span>
                      <span className="block truncate text-phone-label text-chat-foreground-secondary">
                        {[row.hostLabel, row.reason ?? row.why, row.age].filter(Boolean).join(" · ")}
                      </span>
                      {chipLine(chips)}
                    </span>
                    <ChevronRight aria-hidden className="size-4 shrink-0 text-chat-foreground-tertiary" />
                  </button>
                    ));
                  }}
                />
              </div>
            ) : null}
          </section>
        ) : (
          <div className="flex flex-col items-center gap-1.5 rounded-[20px] bg-chat-surface-raised px-5 py-7 text-center">
            <StatusGlyph state="done" className="size-6" />
            <p className="text-phone-title font-semibold text-chat-foreground">{SUPERVISOR_COPY.nothingNeedsYou}</p>
            <p className="text-sm text-chat-foreground-secondary">{SUPERVISOR_COPY.questionsShowHere}</p>
          </div>
        )}
        {view.unsupervisedHosts ? (
          <p className="px-1 text-sm text-chat-foreground-secondary">{view.unsupervisedHosts}</p>
        ) : null}

        {runningSessions.length > 0 ? (
          <section aria-label={SUPERVISOR_COPY.runningNow} className="flex flex-col gap-1.5" data-testid="phone-running-preview">
            <h2 className={GROUP_HEADING}>
              <span>{SUPERVISOR_COPY.runningNow}</span>
              <span className="tabular-nums">{runningSessions.length}</span>
            </h2>
            <div className="overflow-hidden rounded-xl bg-chat-surface-raised">
              {runningSessions.slice(0, RUNNING_PREVIEW).map(renderSessionRow)}
              {runningSessions.length > RUNNING_PREVIEW ? (
                <button
                  type="button"
                  onClick={() => goSessions("running")}
                  className={cn(ROW_BUTTON, PLAIN_DIVIDER, "min-h-11 text-phone-body text-chat-link")}
                >
                  {PHONE_COPY.seeAll(runningSessions.length)}
                </button>
              ) : null}
            </div>
          </section>
        ) : null}

        {stoppedWork.length > 0 ? (
          <section aria-label={SUPERVISOR_COPY.work} className="flex flex-col gap-1.5">
            <h2 className={GROUP_HEADING}>
              <span>{SUPERVISOR_COPY.work}</span>
              <span className="tabular-nums">{stoppedWork.length}</span>
            </h2>
            {stopError}
            <div className="divide-y divide-chat-border/50 overflow-hidden rounded-xl bg-chat-surface-raised">
              {stoppedWork.map(stoppedWorkRow)}
            </div>
          </section>
        ) : null}

        <nav aria-label={tr("Supervisor sections", "수퍼바이저 섹션")} className="overflow-hidden rounded-xl bg-chat-surface-raised">
          {navRow("phone-supervisor-open-sessions", <Layers aria-hidden className="size-4" />, SUPERVISOR_COPY.allSessions, allSessions.length, () => goSessions("all"), 0)}
          {navRow(
            "phone-supervisor-open-activity",
            <History aria-hidden className="size-4" />,
            SUPERVISOR_COPY.doneToday,
            view.log.total,
            () => setSubview("activity"),
            1,
            handlingCount > 0 ? `${handlingCount} in progress` : undefined,
          )}
          {messages.length > 0
            ? navRow(
                "phone-supervisor-open-conversation",
                <MessageSquare aria-hidden className="size-4" />,
                SUPERVISOR_COPY.conversation,
                messages.length,
                () => setSubview("conversation"),
                2,
              )
            : null}
          {navRow("phone-supervisor-open-rules", <Shield aria-hidden className="size-4" />, SUPERVISOR_COPY.rules, `${rulesOnCount} on`, () => setSubview("rules"), 3)}
          {props.orchestration
            ? navRow("phone-supervisor-open-agents", <Bot aria-hidden className="size-4" />, ORCHESTRATION_COPY.title, null, () => setSubview("agents"), 4)
            : null}
        </nav>

        {prView ? <PrSection view={prView} actions={actions} touch /> : null}

      </>
    );
  };

  const stopError = stopActions.error ? <ErrorNote error={stopActions.error} className="text-status-warning" /> : null;
  const stoppedWorkRow = (item: WorkItem) => (
    <div key={item.goalId} data-testid="work-row" className="flex flex-col gap-1 px-4 py-3">
      <p className="truncate text-phone-input text-chat-foreground">{item.title}</p>
      <StopReasonLine
        touch
        blocks={item.blocks}
        handlers={stopActions.handlersFor(item.goalId)}
        disabled={stopActions.pending}
        className="text-phone-label"
      />
      {item.detail && item.detail !== item.blocks?.[0]?.detail ? (
        <p className="break-words text-phone-label text-chat-foreground-secondary">{item.detail}</p>
      ) : null}
    </div>
  );

  const sessionGroup = (label: string, items: UnifiedSessionItem[]) =>
    items.length > 0 ? (
      <section aria-label={label} className="flex flex-col gap-1.5">
        <h2 className={GROUP_HEADING}>
          <span>{label}</span>
          <span className="tabular-nums">{items.length}</span>
        </h2>
        <div className="overflow-hidden rounded-xl bg-chat-surface-raised">{items.map(renderSessionRow)}</div>
      </section>
    ) : null;


  const headerBlock = (
    <div data-testid="supervisor-status-line">
      <PhoneHomeHeader
        title={SUPERVISOR_COPY.title}
        beside={props.switcher}
        trailing={
          <>
          {ready && !props.noCall ? (
            <SupervisorCallButton
              variant="mobile"
              view={props.voice?.view ?? null}
              client={props.voice?.client ?? null}
              projectId={props.voice?.projectId ?? null}
              port={props.voice ? () => props.voice!.port : null}
              onConverse={converseText}
            />
          ) : null}
          <OverflowMenu
            label={tr("More supervisor actions", "수퍼바이저 메뉴")}
            touch
            triggerTestId="phone-supervisor-more"
            triggerClassName={HOME_HEADER_ICON}
            trigger={<Ellipsis aria-hidden className="size-[19px]" />}
            items={supervisorMenu}
          />
          {profileMenu.length === 1 && onOpenAccount && !onOpenAppearance ? (
            <button
              type="button"
              data-testid="account-open"
              aria-label={tr("Account", "계정")}
              onClick={onOpenAccount}
              className={HOME_HEADER_ICON}
            >
              <UserRound aria-hidden className="size-[19px]" />
            </button>
          ) : (
            <OverflowMenu
              label={tr("Profile and settings", "프로필과 설정")}
              touch
              triggerTestId="phone-profile-menu"
              triggerClassName={HOME_HEADER_ICON}
              trigger={<UserRound aria-hidden className="size-[19px]" />}
              items={profileMenu}
            />
          )}
          {headerAction}
          </>
        }
      />
    </div>
  );

  if (props.chat && subview === "home") {
    const decisionItems: DecisionShelfItem[] = !chatFirst || !snapshot || !view
      ? []
      : view.decisions.map((decision) => ({
          id: `decision:${decision.promptId}`,
          label: decision.sessionTitle
            ? `${decision.sessionTitle}${decision.hostLabel ? ` · ${decision.hostLabel}` : ""}`
            : CHAT_COPY.needsYourAnswer,
          tone: decision.blocking ? "danger" : "warning",
          kind: decision.origin === "inboxAsk" || decision.origin === "inboxSecret" ? "question" : "approval",
          content: decisionNode(decision),
        }));
    const feed: ChatFeedEntry[] = !chatFirst || !snapshot || !view ? [] : [
      ...waitingRows.map((row) => {
        const atMs = sessionByRef.get(row.sessionRef)?.stateSinceMs ?? judgedNow;
        const chips = chipsFor(row.sessionRef);
        return {
          key: "waiting:" + row.sessionRef,
          atMs,
          open: true,
          node: (
            <SupervisorEvent touch label={row.glyph === "failed" ? "stopped" : "waiting"} tone="warning" atMs={atMs}>
              <article data-testid="waiting-row" aria-label={row.title + " is waiting"} className="flex flex-col gap-2 rounded-[20px] bg-chat-surface-raised p-4">
                <div className="flex items-center gap-2">
                  <StatusGlyph state={row.glyph === "failed" ? "failed" : "needs"} />
                  <p className="min-w-0 flex-1 truncate text-phone-input font-semibold text-chat-foreground">{row.title}</p>
                  {row.age ? <span className="shrink-0 text-phone-label tabular-nums text-chat-foreground-secondary">{row.age}</span> : null}
                </div>
                <p className="text-phone-label text-chat-foreground-secondary">{[row.hostLabel, row.reason ?? row.why].filter(Boolean).join(" · ")}</p>
                {chipLine(chips)}
                {heldDraftLine(row.sessionRef, chips)}
                <div className="flex items-center gap-2">
                  <button
                    type="button"
                    onClick={() => actions.openSession(row.sessionRef)}
                    className="inline-flex min-h-11 flex-1 items-center justify-center rounded-xl bg-chat-primary px-4 text-phone-body font-semibold text-chat-primary-foreground"
                  >
                    {SUPERVISOR_COPY.openTerminal}
                  </button>
                  {triageMenu(row.sessionRef, row.title)}
                </div>
              </article>
            </SupervisorEvent>
          ),
        };
      }),
      ...stoppedWork.map((item) => ({
        key: "work:" + item.goalId,
        atMs: item.updatedAtMs,
        open: true,
        node: (
          <SupervisorEvent touch label="stopped" tone="warning" atMs={item.updatedAtMs}>
            <div className="rounded-[20px] bg-chat-surface-raised">{stoppedWorkRow(item)}</div>
          </SupervisorEvent>
        ),
      })),
      ...view.handling.map((entry) => {
        const ref = entry.sessionRef;
        const session = ref ? snapshot.sessions.find((s) => s.sessionRef === ref) : undefined;
        return {
          key: "handling:" + entry.id,
          atMs: entry.createdAtMs,
          open: true,
          node: (
            <SupervisorEvent touch label="working on it" atMs={entry.createdAtMs}>
              <div data-testid="handling-row" className="flex items-center gap-3 rounded-[20px] bg-chat-surface-raised px-4 py-3">
                <StatusGlyph state="working" />
                <span className="min-w-0 flex-1 text-phone-body text-chat-foreground">{entry.summary}</span>
                {ref ? <StopControl title={session?.title ?? entry.summary} onStop={() => actions.stop(ref)} feedback={feedback} touch /> : null}
              </div>
            </SupervisorEvent>
          ),
        };
      }),
      ...view.log.all.map((entry) => ({
        key: "log:" + entry.id,
        atMs: entry.createdAtMs,
        node: (
          <SupervisorEvent compact touch>
            <ol className="flex flex-col">
              <LogLine
                touch
                line={logLine(entry, judgedNow)}
                onUndo={(id) => void feedback.report(actions.undo(id), undoneNotice(entry.summary))}
              />
            </ol>
          </SupervisorEvent>
        ),
      })),
    ];
    // Everything the owner has to be told arrives as a supervisor message, never as a banner.
    const notice = (key: string, body: ReactNode, tone?: "warning"): ChatFeedEntry => {
      const atMs = noticeSeenAt[key] ?? now;
      return {
        key: "notice:" + key,
        atMs,
        open: true,
        node: (
          <SupervisorEvent touch label={tone ? "heads up" : undefined} tone={tone} atMs={atMs}>
            <div data-testid="supervisor-notice" data-notice={key} className="flex flex-col gap-2">
              {body}
            </div>
          </SupervisorEvent>
        ),
      };
    };
    const noticeText = "text-phone-body text-chat-foreground";
    const noticeButton =
      "inline-flex min-h-11 items-center justify-center gap-2 self-start rounded-lg bg-primary/15 px-3.5 text-sm font-semibold text-chat-link disabled:opacity-50";
    const notices: ChatFeedEntry[] = (props.notices ?? []).map((item) => notice(item.key, item.body, item.tone));
    const missing = panelMissingText(state);
    if (missing) notices.push(notice("panel-missing", <p className={noticeText}>{missing}</p>));
    if (view?.setupRequired && !props.suppressSetupCard) {
      notices.push(
        notice(
          "setup",
          <SetupCard
            touch
            computer={props.computerLabel ?? "your computer"}
            onTurnOn={() => void controls.turnOn()}
            pending={controls.setupPending}
            error={controls.setupError}
          />,
        ),
      );
    }
    if (view?.paused && !view.setupRequired) {
      notices.push(
        notice(
          "paused",
          <>
            <p className={noticeText}>{SUPERVISOR_COPY.paused}. {SUPERVISOR_COPY.pausedDetail}</p>
            <button type="button" disabled={controls.pausing} onClick={() => void controls.togglePause()} className={noticeButton}>
              {tr("Resume", "재개")}
            </button>
          </>,
        ),
      );
    }
    if (view?.unsupervisedHosts && !view.setupRequired) {
      notices.push(notice("unsupervised", <p className={noticeText}>{view.unsupervisedHosts}</p>));
    }
    if (stopError) notices.push(notice("stop-action-error", stopError, "warning"));
    if (feedback.error) {
      notices.push(notice("feedback-error:" + feedback.error, <p role="alert" className={noticeText}>{feedback.error}</p>, "warning"));
    } else if (feedback.notice) {
      notices.push(notice("feedback:" + feedback.notice, <p role="status" className={noticeText}>{feedback.notice}</p>));
    }
    const resumeBar = resume ? (
      <aside aria-label={tr("Open session", "세션 열기")} className="shrink-0 border-t border-chat-border bg-chat-header">
        <button type="button" data-testid="mobile-home-resume" onClick={resume.onOpen} className={cn(ROW_BUTTON, "min-h-11 rounded-none px-5")}>
          <span className="min-w-0 flex-1 truncate text-sm">
            <span className="text-chat-foreground-secondary">{tr("Back to", "돌아가기:")} </span>
            <span className="font-medium text-chat-foreground">{resume.title}</span>
          </span>
          <span className="min-w-0 max-w-[40%] truncate text-xs text-chat-foreground-secondary">{resume.subtitle}</span>
          <ChevronRight aria-hidden className="size-4 shrink-0 text-chat-foreground-secondary" />
        </button>
      </aside>
    ) : null;
    return (
      <div data-testid="phone-supervisor-home" data-subview="home" data-layout="chat" className="flex min-h-0 min-w-0 flex-1 flex-col bg-chat-screen">
        {chatFirst && activeChatThreadId !== null ? null : headerBlock}
        {chatFirst ? (
          <PhoneChatPanel
            fill
            variant="phone"
            chat={props.chat}
            threadId={props.chatThreadId}
            onThreadChange={setActiveChatThreadId}
            feed={[...feed, ...notices]}
            decisionItems={decisionItems}
            activityContent={
              snapshot ? (
                <>
                  {prView ? <PrSection view={prView} actions={actions} touch /> : null}
                  <section aria-label={SUPERVISOR_COPY.rules} className="flex flex-col gap-2">
                    <div className="flex items-center justify-between px-0.5 text-xs font-medium uppercase tracking-wide text-muted-foreground">
                      <span>{SUPERVISOR_COPY.rules}</span>
                      <span className="tabular-nums">{rulesOnCount} on</span>
                    </div>
                    <SupervisorRulesList touch rules={snapshot.rules} onChangeRule={(instruction) => actions.converse(instruction, [])} />
                  </section>
                  {props.settings}
                  {props.transcript && props.transcript.messages.length > 0 ? (
                    <TranscriptSection touch messages={props.transcript.messages} onExport={props.transcript.exportFile} />
                  ) : null}
                </>
              ) : undefined
            }
            voicePort={props.noCall ? null : (props.voice?.port ?? null)}
          />
        ) : (
          // No supervisor to talk to yet (still loading, off, or out of touch): only its messages.
          <div data-testid="phone-supervisor-notices" className="flex min-h-0 flex-1 flex-col overflow-y-auto px-5 scrollbar-none">
            {state.kind === "loading" ? (
              <p data-testid="phone-panel-loading" role="status" className="py-4 text-sm text-chat-foreground-secondary">
                {tr("Checking your computers…", "컴퓨터 확인 중…")}
              </p>
            ) : null}
            <ol role="log" aria-label={tr("Supervisor messages", "수퍼바이저 메시지")} className="mx-auto flex w-full max-w-[672px] flex-col gap-5 py-4">
              {[...notices]
                .sort((a, b) => a.atMs - b.atMs)
                .map((entry) => (
                  <li key={entry.key} data-testid="chat-feed-event" className="min-w-0">
                    {entry.node}
                  </li>
                ))}
            </ol>
            {state.kind === "reconnecting" ? <SupervisorReconnecting fill error={state.error} onOpenMachines={props.onOpenMachines ?? null} /> : null}
          </div>
        )}
        {resumeBar}
      </div>
    );
  }

  return (
    <div data-testid="phone-supervisor-home" data-subview={subview} className="flex min-h-0 min-w-0 flex-1 flex-col bg-chat-screen">
      <main className="flex min-h-0 min-w-0 flex-1 flex-col">
        <div ref={scrollRef} className="relative flex min-h-0 flex-1 flex-col overflow-y-auto overscroll-y-contain scrollbar-sleek">
          <PullToRefreshIndicator {...pull} />
          <div className={cn("flex w-full flex-col gap-4 px-5 pb-6", pullContent.className)} style={pullContent.style}>
            {subview === "home" ? (
              <>
                <div className="-mx-5">{headerBlock}</div>

                {props.notices?.map((item) => <div key={item.key}>{item.body}</div>)}
                <FeedbackLine feedback={feedback} touch />
                {homeBody()}
              </>
            ) : subview === "sessions" ? (
              <div data-testid="phone-supervisor-subview" className={cn("flex flex-col gap-3.5", SUBVIEW_ENTER)}>
                <SubviewHeader
                  title={SUPERVISOR_COPY.allSessions}
                  onBack={back}
                  action={
                    onStartSession ? (
                      <button type="button" aria-label={tr("Start a session", "세션 시작")} onClick={onStartSession} className={cn(HOME_HEADER_ICON, "-mr-1")}>
                        <span className="grid size-[34px] place-items-center rounded-full bg-chat-surface-raised">
                          <Plus aria-hidden className="size-[18px]" />
                        </span>
                      </button>
                    ) : undefined
                  }
                />
                <div role="tablist" aria-label={tr("Filter sessions", "세션 필터")} className="grid grid-cols-3 rounded-lg bg-chat-surface p-0.5">
                  {(
                    [
                      ["all", `${PHONE_COPY.all} · ${allSessions.length}`],
                      ["waiting", `${PHONE_COPY.waiting} · ${waitingSessions.length}`],
                      ["running", `${PHONE_COPY.running} · ${runningSessions.length}`],
                    ] as const
                  ).map(([key, label]) => (
                    <button
                      key={key}
                      type="button"
                      role="tab"
                      aria-selected={sessionFilter === key}
                      onClick={() => setSessionFilter(key)}
                      className={cn(
                        "min-h-11 rounded-md text-phone-label font-semibold transition-colors",
                        sessionFilter === key ? "bg-chat-surface-raised text-chat-foreground shadow-sm" : "text-chat-foreground-secondary",
                      )}
                    >
                      {label}
                    </button>
                  ))}
                </div>
                {sessionFilter === "all" || sessionFilter === "waiting" ? sessionGroup(SUPERVISOR_COPY.waitingForYou, waitingSessions) : null}
                {sessionFilter === "all" || sessionFilter === "running" ? sessionGroup(SUPERVISOR_COPY.running, runningSessions) : null}
                {sessionFilter === "all" ? sessionGroup(SUPERVISOR_COPY.finished, finishedSessions) : null}
                {allSessions.length === 0 ? <p className="px-1 text-sm text-chat-foreground-secondary">{SUPERVISOR_COPY.noSessions}</p> : null}
              </div>
            ) : subview === "activity" && view ? (
              <div data-testid="phone-supervisor-subview" className={cn("flex flex-col gap-3.5", SUBVIEW_ENTER)}>
                <SubviewHeader title={SUPERVISOR_COPY.doneToday} onBack={back} />
                <FeedbackLine feedback={feedback} touch />
                {view.handling.length > 0 ? (
                  <section aria-label={SUPERVISOR_COPY.inProgress} className="flex flex-col gap-1.5">
                    <h2 className={GROUP_HEADING}>{SUPERVISOR_COPY.inProgress}</h2>
                    <div className="overflow-hidden rounded-xl bg-chat-surface-raised">
                      {view.handling.map((entry, idx) => {
                        const ref = entry.sessionRef;
                        const session = ref ? snapshot?.sessions.find((s) => s.sessionRef === ref) : undefined;
                        const title = session?.title ?? entry.summary;
                        return (
                          <div key={entry.id} data-testid="handling-row" className={cn("flex items-center gap-3 px-4 py-3", idx > 0 && INSET_DIVIDER)}>
                            <span className="grid size-6 shrink-0 place-items-center">
                              <StatusGlyph state="working" />
                            </span>
                            <button
                              type="button"
                              onClick={() => {
                                if (ref) actions.openSession(ref);
                              }}
                              className="min-h-11 min-w-0 flex-1 text-left"
                            >
                              <span className="block truncate text-phone-input text-chat-foreground">{title}</span>
                              <span className="block text-phone-label text-chat-foreground-secondary">{entry.summary}</span>
                            </button>
                            {ref ? <StopControl title={title} onStop={() => actions.stop(ref)} feedback={feedback} touch /> : null}
                          </div>
                        );
                      })}
                    </div>
                  </section>
                ) : null}
                <section aria-label={tr("Earlier today", "오늘 앞선 내용")} className="flex flex-col gap-1.5">
                  {view.log.all.length > 0 ? <h2 className={GROUP_HEADING}>{tr("Earlier today", "오늘 앞선 내용")}</h2> : null}
                  {view.log.all.length === 0 ? (
                    <p className="rounded-xl bg-chat-surface-raised px-4 py-4 text-sm text-chat-foreground-secondary">
                      {SUPERVISOR_COPY.doneTodayEmpty}
                    </p>
                  ) : (
                    <ul className="overflow-hidden rounded-xl bg-chat-surface-raised">
                      {view.log.all.map((entry, idx) => (
                        <li key={entry.id} data-testid="action-log-line" className={cn("flex items-start gap-3 px-4 py-3", idx > 0 && PLAIN_DIVIDER)}>
                          <StatusGlyph state="done" className="mt-1" />
                          <div className="min-w-0 flex-1">
                            <p className="text-phone-body leading-snug text-chat-foreground">
                              {entry.summary}
                              {entry.unverified ? (
                                <span className="ml-1.5 rounded bg-muted px-1.5 py-0.5 text-xs text-muted-foreground">{tr("Unverified", "미확인")}</span>
                              ) : null}
                            </p>
                            <p className="mt-0.5 text-xs text-chat-foreground-secondary">
                              {clockTime(entry.createdAtMs)} · {entry.basis}
                            </p>
                          </div>
                          {entry.undoable ? (
                            <button
                              type="button"
                              aria-label={`${SUPERVISOR_COPY.undo}: ${entry.summary}`}
                              onClick={() => void feedback.report(actions.undo(entry.id), undoneNotice(entry.summary))}
                              className="inline-flex min-h-11 shrink-0 items-center justify-center rounded-full bg-primary/15 px-3.5 text-sm font-semibold text-chat-link"
                            >
                              {SUPERVISOR_COPY.undo}
                            </button>
                          ) : null}
                        </li>
                      ))}
                    </ul>
                  )}
                </section>
              </div>
            ) : subview === "conversation" && props.transcript ? (
              <div data-testid="phone-supervisor-subview" className={cn("flex flex-col gap-3.5", SUBVIEW_ENTER)}>
                <SubviewHeader title={SUPERVISOR_COPY.conversation} onBack={back} />
                <TranscriptSection touch hideHeading limit={200} messages={props.transcript.messages} onExport={props.transcript.exportFile} />
              </div>
            ) : subview === "agents" ? (
              <div data-testid="phone-supervisor-subview" className={cn("flex flex-col gap-3.5", SUBVIEW_ENTER)}>
                <SubviewHeader title={ORCHESTRATION_COPY.title} onBack={back} />
                {props.orchestration ? (
                  <OrchestrationPanel touch surface="phone" client={props.orchestration.client} changed={props.orchestration.changed} goals={props.orchestration.goals} messengers={props.orchestration.messengers} />
                ) : (
                  <SupervisorReconnecting className="px-1 text-sm" onOpenMachines={props.onOpenMachines ?? null} />
                )}
              </div>
            ) : subview === "rules" && snapshot ? (
              <div data-testid="phone-supervisor-subview" className={cn("flex flex-col gap-3.5", SUBVIEW_ENTER)}>
                <SubviewHeader title={SUPERVISOR_COPY.rules} onBack={back} />
                <SupervisorRulesList touch rules={snapshot.rules} onChangeRule={(instruction) => actions.converse(instruction, [])} />
                {props.settings}
              </div>
            ) : null}
          </div>
        </div>
      </main>
      {ready && !chatFirst && (subview === "home" || subview === "conversation") ? (
        <div data-testid="phone-panel-composer" className="shrink-0 border-t border-chat-border bg-chat-header px-3 py-2">
          <Composer
            touch
            sessions={mentions}
            voiceConversation={voiceConversation}
            onSend={async (text, refs) => toComposerResult(await actions.converse(text, refs))}
          />
        </div>
      ) : null}
      {resume ? (
        <aside aria-label={tr("Open session", "세션 열기")} className="shrink-0 border-t border-chat-border bg-chat-header">
          <button type="button" data-testid="mobile-home-resume" onClick={resume.onOpen} className={cn(ROW_BUTTON, "min-h-11 rounded-none px-5")}>
            <span className="min-w-0 flex-1 truncate text-sm">
              <span className="text-chat-foreground-secondary">{tr("Back to", "돌아가기:")} </span>
              <span className="font-medium text-chat-foreground">{resume.title}</span>
            </span>
            <span className="min-w-0 max-w-[40%] truncate text-xs text-chat-foreground-secondary">{resume.subtitle}</span>
            <ChevronRight aria-hidden className="size-4 shrink-0 text-chat-foreground-secondary" />
          </button>
        </aside>
      ) : null}
    </div>
  );
}
