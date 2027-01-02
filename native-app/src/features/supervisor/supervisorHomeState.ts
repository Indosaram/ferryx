import {
  Clock,
  DecisionOption,
  DecisionShelfItem,
  FeedbackState,
  LeaseNoticeInput,
  Locale,
  PanelState,
  PhoneSupervisorSubview,
  RUNNING_PREVIEW,
  SWIPE_AXIS_RATIO,
  SWIPE_PX,
  SessionSummary,
  SessionsFilterTab,
  SupervisorDecision,
  SupervisorFeedEvent,
  SupervisorHomeExternalDeps,
  SupervisorSnapshot,
  SupervisorView,
  TRANSCRIPT_LIMIT,
  TimerHandle,
  TriageAction,
} from "./types";

// ---------------------------------------------------------------------------
// Localization (Fixes Defect #16: all UI strings localized for en/ko)
// ---------------------------------------------------------------------------

export function tr(locale: Locale, en: string, ko: string): string {
  return locale === "ko" ? ko : en;
}

export const SUPERVISOR_STRINGS = {
  unsupportedPanel(locale: Locale): string {
    return tr(
      locale,
      "The supervisor is not available on your computer yet.",
      "아직 내 컴퓨터에서 수퍼바이저를 쓸 수 없습니다.",
    );
  },
  secretDenied(locale: Locale): string {
    return tr(
      locale,
      "Denied. Nothing was shared.",
      "거부했습니다. 아무것도 공유하지 않았습니다.",
    );
  },
  seeAll(locale: Locale, count: number): string {
    return tr(locale, `See all ${count}`, `${count}개 모두 보기`);
  },
  needsYourAnswer(locale: Locale): string {
    return tr(locale, "Needs your answer", "답변이 필요합니다");
  },
  yourComputer(locale: Locale): string {
    return tr(locale, "your computer", "내 컴퓨터");
  },
  rulesOn(locale: Locale, count: number): string {
    return tr(locale, `${count} on`, `${count}개 켜짐`);
  },
  handlingInProgress(locale: Locale, count: number): string {
    return tr(locale, `${count} in progress`, `${count}개 진행 중`);
  },
  stopped(locale: Locale): string {
    return tr(locale, "stopped", "중지됨");
  },
  waiting(locale: Locale): string {
    return tr(locale, "waiting", "대기 중");
  },
  workingOnIt(locale: Locale): string {
    return tr(locale, "working on it", "처리 중");
  },
  headsUp(locale: Locale): string {
    return tr(locale, "heads up", "알림");
  },
  rowIsWaiting(locale: Locale, title: string): string {
    return tr(locale, `${title} is waiting`, `${title} 대기 중`);
  },
  pausedNotice(locale: Locale): string {
    return tr(locale, "Supervisor is paused.", "수퍼바이저가 일시 중지되었습니다.");
  },
  setupNotice(locale: Locale): string {
    return tr(locale, "Supervisor setup is required.", "수퍼바이저 설정이 필요합니다.");
  },
  unsupervisedNotice(locale: Locale, count: number): string {
    return tr(
      locale,
      `${count} computer(s) are unsupervised.`,
      `${count}대의 컴퓨터가 관리되지 않고 있습니다.`,
    );
  },
  noSessions(locale: Locale, tab: SessionsFilterTab): string {
    if (tab === "waiting") {
      return tr(locale, "No waiting sessions.", "대기 중인 세션이 없습니다.");
    }
    if (tab === "running") {
      return tr(locale, "No running sessions.", "실행 중인 세션이 없습니다.");
    }
    return tr(locale, "No sessions yet.", "아직 세션이 없습니다.");
  },
} as const;

// ---------------------------------------------------------------------------
// Panel Missing Message & Gating
// ---------------------------------------------------------------------------

export function panelMissingText(
  state: PanelState,
  locale: Locale = "en",
): string | null {
  if (state.kind === "unhosted") {
    return state.message;
  }
  if (state.kind === "unsupported") {
    return SUPERVISOR_STRINGS.unsupportedPanel(locale);
  }
  return null;
}

export interface LayoutGating {
  readonly ready: boolean;
  readonly chatFirst: boolean;
  readonly layoutMode: "chat" | "legacy";
  readonly showHeader: boolean;
  readonly showCallButton: boolean;
  readonly showNonChatComposer: boolean;
  readonly showResumeBar: boolean;
  readonly pullToRefreshEnabled: boolean;
  readonly transcriptLimit: number;
}

export interface LayoutGatingInput {
  readonly chatEnabled: boolean;
  readonly noCall: boolean;
  readonly keyboardOpen: boolean;
  readonly hasResume: boolean;
  readonly snapshot: SupervisorSnapshot | null;
  readonly view: SupervisorView | null;
  readonly subview: PhoneSupervisorSubview;
  readonly activeChatThreadId: string | null;
}

/**
 * Computes layout mode and visibility flags.
 * - Fixes Defect #14: pullToRefreshEnabled is true in both chat-first and legacy layouts.
 * - Fixes Defect #17: transcriptLimit is consistently TRANSCRIPT_LIMIT (200) everywhere.
 */
export function selectLayoutGating(input: LayoutGatingInput): LayoutGating {
  const ready = Boolean(
    input.snapshot && input.view && !input.snapshot.setupRequired,
  );
  const chatFirst = Boolean(input.chatEnabled && ready && input.view);
  const layoutMode: "chat" | "legacy" =
    input.chatEnabled && input.subview === "home" ? "chat" : "legacy";
  const showHeader = !(chatFirst && input.activeChatThreadId !== null);
  const showCallButton = ready && !input.noCall;
  const showNonChatComposer =
    ready &&
    !chatFirst &&
    (input.subview === "home" || input.subview === "conversation");
  const showResumeBar = !input.keyboardOpen && input.hasResume;

  return {
    ready,
    chatFirst,
    layoutMode,
    showHeader,
    showCallButton,
    showNonChatComposer,
    showResumeBar,
    pullToRefreshEnabled: true,
    transcriptLimit: TRANSCRIPT_LIMIT,
  };
}

/**
 * In chatFirst mode, voice routes through PhoneChatPanel so legacy voice gets null.
 */
export function selectVoicePort<TPort>(
  chatFirst: boolean,
  noCall: boolean,
  voicePort: TPort | null,
): { readonly chatPanelPort: TPort | null; readonly legacyPort: TPort | null } {
  if (noCall) {
    return { chatPanelPort: null, legacyPort: null };
  }
  return chatFirst
    ? { chatPanelPort: voicePort, legacyPort: null }
    : { chatPanelPort: null, legacyPort: voicePort };
}

// ---------------------------------------------------------------------------
// Header Overflow & Profile Menu Selectors
// ---------------------------------------------------------------------------

export type SupervisorMenuItemId =
  | "togglePause"
  | "newSession"
  | "allSessions"
  | "doneToday"
  | "rules"
  | "agents"
  | "conversation";

export interface SupervisorMenuItem {
  readonly id: SupervisorMenuItemId;
  readonly disabled: boolean;
}

export function selectSupervisorMenu(params: {
  readonly ready: boolean;
  readonly chatFirst: boolean;
  readonly hasView: boolean;
  readonly pausing: boolean;
  readonly hasStartSession: boolean;
  readonly hasOrchestration: boolean;
  readonly messageCount: number;
}): readonly SupervisorMenuItem[] {
  const items: SupervisorMenuItem[] = [];
  if (params.ready && params.hasView) {
    items.push({ id: "togglePause", disabled: params.pausing });
  }
  if (params.hasStartSession) {
    items.push({ id: "newSession", disabled: false });
  }
  if (params.chatFirst && params.hasView) {
    items.push({ id: "allSessions", disabled: false });
    items.push({ id: "doneToday", disabled: false });
    items.push({ id: "rules", disabled: false });
    if (params.hasOrchestration) {
      items.push({ id: "agents", disabled: false });
    }
    if (params.messageCount > 0) {
      items.push({ id: "conversation", disabled: false });
    }
  }
  return items;
}

export type ProfileActionMode =
  | { readonly kind: "none" }
  | { readonly kind: "singleAccountButton" }
  | { readonly kind: "overflowMenu"; readonly items: readonly ("appearance" | "account")[] };

export function selectProfileAction(params: {
  readonly hasOpenAppearance: boolean;
  readonly hasOpenAccount: boolean;
}): ProfileActionMode {
  const items: ("appearance" | "account")[] = [];
  if (params.hasOpenAppearance) items.push("appearance");
  if (params.hasOpenAccount) items.push("account");
  if (items.length === 0) {
    return { kind: "none" };
  }
  if (items.length === 1 && params.hasOpenAccount && !params.hasOpenAppearance) {
    return { kind: "singleAccountButton" };
  }
  return { kind: "overflowMenu", items };
}

// ---------------------------------------------------------------------------
// Decision Selection, Ordering, Swipe & Rendering Mode
// ---------------------------------------------------------------------------

export function decisionPickKey(decision: SupervisorDecision): string {
  return `${decision.sessionRef}\u0000${decision.promptId}`;
}

/**
 * Fixes Defect #10: transition key uses `promptId` (not `sessionRef`) to avoid
 * collisions when multiple decisions belong to the same session.
 */
export function decisionTransitionKey(decision: SupervisorDecision): string {
  return decision.promptId;
}

/**
 * Sorts `inboxAsk` options ascending by `option.index`.
 */
export function sortInboxAskOptions(
  options: readonly DecisionOption[],
): readonly DecisionOption[] {
  return [...options].sort((a, b) => a.index - b.index);
}

/**
 * Stable selection index when the decisions list changes.
 */
export function resolveStableDecisionIndex(
  decisions: readonly SupervisorDecision[],
  selectedKey: string | null,
  fallbackIndex: number,
): { readonly index: number; readonly key: string | null } {
  if (decisions.length === 0) {
    return { index: 0, key: null };
  }
  if (selectedKey !== null) {
    const found = decisions.findIndex((d) => decisionPickKey(d) === selectedKey);
    if (found >= 0) {
      return { index: found, key: selectedKey };
    }
  }
  const clamped = Math.max(0, Math.min(fallbackIndex, decisions.length - 1));
  return { index: clamped, key: decisionPickKey(decisions[clamped]) };
}

/**
 * Computes swipe delta for the non-chat decision pager.
 * Requires `decisionCount >= 2`, `|dx| >= 48`, and `|dx| >= |dy| * 1.5`.
 */
export function computeDecisionSwipeDelta(
  dx: number,
  dy: number,
  decisionCount: number,
): -1 | 0 | 1 {
  if (decisionCount < 2) {
    return 0;
  }
  const absX = Math.abs(dx);
  const absY = Math.abs(dy);
  if (absX < SWIPE_PX || absX < absY * SWIPE_AXIS_RATIO) {
    return 0;
  }
  // Swipe left (dx < 0) advances to next (+1); swipe right (dx > 0) moves to prev (-1).
  // CHECK: Confirm swipe direction polarity with native gesture handler expectations.
  return dx < 0 ? 1 : -1;
}

export type DecisionRenderKind =
  | { readonly kind: "inboxAsk"; readonly sortedOptions: readonly DecisionOption[] }
  | { readonly kind: "inboxSecret"; readonly denied: boolean }
  | { readonly kind: "liveDecision" }
  | { readonly kind: "hidden" };

/**
 * Resolves how a decision should be presented.
 * Fixes Defect #12: when `origin === "inboxSecret"` lacks `hasTriage`, `machineId`, or
 * `secretMeta`, returns `{ kind: "hidden" }` instead of falling through to `LiveDecision`.
 */
export function resolveDecisionRenderKind(
  decision: SupervisorDecision,
  params: {
    readonly hasTriage: boolean;
    readonly machineId: string | null;
    readonly deniedSecrets: ReadonlySet<string>;
    readonly deps: Pick<SupervisorHomeExternalDeps, "secretMetaFor">;
  },
): DecisionRenderKind {
  if (decision.origin === "inboxAsk" && params.hasTriage) {
    return {
      kind: "inboxAsk",
      sortedOptions: sortInboxAskOptions(decision.options ?? []),
    };
  }
  if (decision.origin === "inboxSecret") {
    const meta = params.deps.secretMetaFor(decision);
    if (!params.hasTriage || !params.machineId || !meta) {
      // CHECK: Contract Defect #12 states no secret card should be drawn without triage/machineId/meta.
      return { kind: "hidden" };
    }
    return {
      kind: "inboxSecret",
      denied: params.deniedSecrets.has(decision.promptId),
    };
  }
  return { kind: "liveDecision" };
}

/**
 * Maps decisions to chat-first `DecisionShelfItem[]`.
 * Fixes Defect #9: carries `focused` flag for chat-first deep linking.
 */
export function selectDecisionShelfItems(
  decisions: readonly SupervisorDecision[],
  focusedDecisionPromptId: string | null,
  locale: Locale,
): readonly DecisionShelfItem[] {
  return decisions.map((d) => {
    const baseTitle = d.sessionTitle?.trim() || null;
    const label = baseTitle
      ? d.hostLabel
        ? `${baseTitle} · ${d.hostLabel}`
        : baseTitle
      : SUPERVISOR_STRINGS.needsYourAnswer(locale);

    return {
      id: `decision:${d.promptId}`,
      promptId: d.promptId,
      sessionRef: d.sessionRef,
      label,
      tone: d.blocking ? "danger" : "warning",
      kind:
        d.origin === "inboxAsk" || d.origin === "inboxSecret"
          ? "question"
          : "approval",
      focused: focusedDecisionPromptId === d.promptId,
    };
  });
}

// ---------------------------------------------------------------------------
// Sessions Bucketing & Filtering
// ---------------------------------------------------------------------------

export interface SessionBuckets {
  readonly waiting: readonly SessionSummary[];
  readonly running: readonly SessionSummary[];
  readonly finished: readonly SessionSummary[];
  readonly runningPreview: readonly SessionSummary[];
  readonly runningOverflowCount: number;
  readonly counts: {
    readonly all: number;
    readonly waiting: number;
    readonly running: number;
  };
}

export function selectSessionBuckets(
  allSessions: readonly SessionSummary[],
): SessionBuckets {
  const waiting = allSessions.filter((s) => s.bucket === "waiting");
  const running = allSessions.filter((s) => s.bucket === "running");
  const finished = allSessions.filter((s) => s.bucket === "finished");
  return {
    waiting,
    running,
    finished,
    runningPreview: running.slice(0, RUNNING_PREVIEW),
    runningOverflowCount: Math.max(0, running.length - RUNNING_PREVIEW),
    counts: {
      all: allSessions.length,
      waiting: waiting.length,
      running: running.length,
    },
  };
}

/**
 * Selects visible session groups for the sessions subview and computes per-tab empty state.
 * Fixes Defect #15: shows empty state when the selected tab has zero matching sessions.
 */
export function selectSessionsSubview(
  buckets: SessionBuckets,
  tab: SessionsFilterTab,
  locale: Locale,
): {
  readonly groups: readonly {
    readonly bucket: "waiting" | "running" | "finished";
    readonly sessions: readonly SessionSummary[];
  }[];
  readonly emptyMessage: string | null;
} {
  if (tab === "waiting") {
    const empty = buckets.waiting.length === 0;
    return {
      groups: empty ? [] : [{ bucket: "waiting", sessions: buckets.waiting }],
      emptyMessage: empty ? SUPERVISOR_STRINGS.noSessions(locale, "waiting") : null,
    };
  }
  if (tab === "running") {
    const empty = buckets.running.length === 0;
    return {
      groups: empty ? [] : [{ bucket: "running", sessions: buckets.running }],
      emptyMessage: empty ? SUPERVISOR_STRINGS.noSessions(locale, "running") : null,
    };
  }

  const groups: {
    readonly bucket: "waiting" | "running" | "finished";
    readonly sessions: readonly SessionSummary[];
  }[] = [];
  if (buckets.waiting.length > 0) {
    groups.push({ bucket: "waiting", sessions: buckets.waiting });
  }
  if (buckets.running.length > 0) {
    groups.push({ bucket: "running", sessions: buckets.running });
  }
  if (buckets.finished.length > 0) {
    groups.push({ bucket: "finished", sessions: buckets.finished });
  }
  return {
    groups,
    emptyMessage:
      buckets.counts.all === 0
        ? SUPERVISOR_STRINGS.noSessions(locale, "all")
        : null,
  };
}

// ---------------------------------------------------------------------------
// Notice Timestamp Pinning & Chat Feed Assembly
// ---------------------------------------------------------------------------

export interface ActiveNoticeSource {
  readonly panelState: PanelState;
  readonly snapshot: SupervisorSnapshot | null;
  readonly view: SupervisorView | null;
  readonly suppressSetupCard: boolean;
  readonly leaseNotices: readonly LeaseNoticeInput[];
  readonly feedback: FeedbackState;
  readonly locale: Locale;
}

/**
 * Computes currently active notice keys and builds `SupervisorFeedEvent` entries.
 * - Fixes Defect #7: only includes "paused", "unsupervised", and "setup" when
 *   those conditions are actually active.
 * - Fixes Defect #8: includes `feedback-error:` and `feedback:` keys in `noticeSeenAt`
 *   so their `atMs` is pinned on first sight and never drifts.
 */
export function buildActiveNotices(
  source: ActiveNoticeSource,
  noticeSeenAt: Readonly<Record<string, number>>,
  nowMs: number,
): {
  readonly notices: readonly SupervisorFeedEvent[];
  readonly nextNoticeSeenAt: Readonly<Record<string, number>>;
} {
  const raw: {
    readonly key: string;
    readonly label: string;
    readonly text: string;
    readonly tone: "info" | "warning" | "danger";
    readonly role?: "alert" | "status";
    readonly canResume?: boolean;
  }[] = [];

  for (const item of source.leaseNotices) {
    raw.push({
      key: item.key,
      label: SUPERVISOR_STRINGS.headsUp(source.locale),
      text: item.text,
      tone: item.tone ?? "info",
    });
  }

  const missing = panelMissingText(source.panelState, source.locale);
  if (missing !== null) {
    raw.push({
      key: "panel-missing",
      label: SUPERVISOR_STRINGS.headsUp(source.locale),
      text: missing,
      tone: "warning",
    });
  }

  if (
    source.snapshot &&
    source.snapshot.setupRequired &&
    !source.suppressSetupCard
  ) {
    raw.push({
      key: "setup",
      label: SUPERVISOR_STRINGS.headsUp(source.locale),
      text: SUPERVISOR_STRINGS.setupNotice(source.locale),
      tone: "info",
    });
  }

  if (source.view?.paused) {
    raw.push({
      key: "paused",
      label: SUPERVISOR_STRINGS.headsUp(source.locale),
      text: SUPERVISOR_STRINGS.pausedNotice(source.locale),
      tone: "warning",
      canResume: true,
    });
  }

  if (source.view && source.view.unsupervisedHostsCount > 0) {
    raw.push({
      key: "unsupervised",
      label: SUPERVISOR_STRINGS.headsUp(source.locale),
      text: SUPERVISOR_STRINGS.unsupervisedNotice(
        source.locale,
        source.view.unsupervisedHostsCount,
      ),
      tone: "warning",
    });
  }

  if (source.feedback.error) {
    raw.push({
      key: `feedback-error:${source.feedback.error}`,
      label: SUPERVISOR_STRINGS.headsUp(source.locale),
      text: source.feedback.error,
      tone: "warning",
      role: "alert",
    });
  }

  if (source.feedback.notice) {
    raw.push({
      key: `feedback:${source.feedback.notice}`,
      label: SUPERVISOR_STRINGS.headsUp(source.locale),
      text: source.feedback.notice,
      tone: "info",
      role: "status",
    });
  }

  let changed = false;
  const nextSeen: Record<string, number> = { ...noticeSeenAt };
  for (const item of raw) {
    if (nextSeen[item.key] === undefined) {
      nextSeen[item.key] = nowMs;
      changed = true;
    }
  }

  const notices: SupervisorFeedEvent[] = raw.map((item) => ({
    key: `notice:${item.key}`,
    kind: "notice",
    label: item.label,
    text: item.text,
    tone: item.tone,
    role: item.role,
    atMs: nextSeen[item.key],
    canResume: item.canResume,
  }));

  return {
    notices,
    nextNoticeSeenAt: changed ? nextSeen : noticeSeenAt,
  };
}

/**
 * Sorts notices ascending by `atMs` (used on not-ready chat screen).
 */
export function sortNoticesAscending(
  notices: readonly SupervisorFeedEvent[],
): readonly SupervisorFeedEvent[] {
  return [...notices].sort((a, b) => a.atMs - b.atMs);
}

/**
 * Assembles the chat-first feed in contract order:
 * `[...waitingRows, ...view.handling, ...view.log.all, ...notices]`.
 */
export function buildChatFeed(
  view: SupervisorView | null,
  notices: readonly SupervisorFeedEvent[],
  judgedNowMs: number,
  locale: Locale,
  deps: Pick<SupervisorHomeExternalDeps, "clockTime">,
): readonly SupervisorFeedEvent[] {
  if (!view) {
    return notices;
  }

  const waitingEvents: SupervisorFeedEvent[] = view.waitingRows.map((row) => ({
    key: `waiting:${row.sessionRef}`,
    kind: "waiting",
    label:
      row.glyph === "failed"
        ? SUPERVISOR_STRINGS.stopped(locale)
        : SUPERVISOR_STRINGS.waiting(locale),
    text: SUPERVISOR_STRINGS.rowIsWaiting(locale, row.title),
    tone: "warning",
    atMs: row.stateSinceMs ?? judgedNowMs,
    sessionRef: row.sessionRef,
  }));

  const handlingEvents: SupervisorFeedEvent[] = view.handling.map((entry) => ({
    key: `handling:${entry.id}`,
    kind: "handling",
    label: SUPERVISOR_STRINGS.workingOnIt(locale),
    text: entry.title,
    tone: "info",
    atMs: entry.createdAtMs ?? judgedNowMs,
    sessionRef: entry.sessionRef ?? undefined,
    entryId: entry.id,
  }));

  const logEvents: SupervisorFeedEvent[] = view.log.all.map((entry) => ({
    key: `log:${entry.id}`,
    kind: "log",
    label: `${deps.clockTime(entry.createdAtMs)} · ${entry.basis}`,
    text: entry.summary,
    tone: "info",
    atMs: entry.createdAtMs,
    entryId: entry.id,
    undoable: entry.undoable,
    unverified: entry.unverified,
  }));

  return [...waitingEvents, ...handlingEvents, ...logEvents, ...notices];
}

// ---------------------------------------------------------------------------
// Non-Chat Home Section Ordering
// ---------------------------------------------------------------------------

export type LegacyHomeSectionId =
  | "pausedBanner"
  | "needsYou"
  | "emptyNeedsYou"
  | "unsupervisedHosts"
  | "runningPreview"
  | "supervisorSectionsNav"
  | "prSection";

export function selectLegacyHomeSections(
  view: SupervisorView,
  deps: Pick<SupervisorHomeExternalDeps, "needsYouCount">,
): readonly LegacyHomeSectionId[] {
  const sections: LegacyHomeSectionId[] = [];
  if (view.paused) {
    sections.push("pausedBanner");
  }
  if (deps.needsYouCount(view) > 0) {
    sections.push("needsYou");
  } else {
    sections.push("emptyNeedsYou");
  }
  if (view.unsupervisedHostsCount > 0) {
    sections.push("unsupervisedHosts");
  }
  sections.push("runningPreview");
  sections.push("supervisorSectionsNav");
  if (view.hasPrView) {
    sections.push("prSection");
  }
  return sections;
}

// ---------------------------------------------------------------------------
// Supervisor Home Reducer (Pure State Machine)
// ---------------------------------------------------------------------------

export interface SupervisorHomeState {
  readonly subview: PhoneSupervisorSubview;
  readonly sessionsTab: SessionsFilterTab;
  readonly activeChatThreadId: string | null;
  readonly selectedDecisionKey: string | null;
  readonly decisionIdx: number;
  readonly focusedDecisionPromptId: string | null;
  readonly revealWaitingRef: string | null;
  readonly noticeSeenAt: Readonly<Record<string, number>>;
  readonly deniedSecrets: ReadonlySet<string>;
  readonly scrollResetNonce: number;
}

export function createInitialSupervisorHomeState(
  initialChatThreadId?: string | null,
): SupervisorHomeState {
  return {
    subview: "home",
    sessionsTab: "all",
    activeChatThreadId: initialChatThreadId ?? null,
    selectedDecisionKey: null,
    decisionIdx: 0,
    focusedDecisionPromptId: null,
    revealWaitingRef: null,
    noticeSeenAt: {},
    deniedSecrets: new Set<string>(),
    scrollResetNonce: 0,
  };
}

export type SupervisorHomeAction =
  | {
      readonly type: "NAVIGATE_SUBVIEW";
      readonly subview: PhoneSupervisorSubview;
      readonly sessionsTab?: SessionsFilterTab;
    }
  | { readonly type: "BACK" }
  | { readonly type: "SET_SESSIONS_TAB"; readonly tab: SessionsFilterTab }
  | { readonly type: "SET_ACTIVE_CHAT_THREAD"; readonly threadId: string | null }
  | {
      readonly type: "SYNC_DEEP_LINK_THREAD";
      readonly chatThreadId: string | null | undefined;
    }
  | {
      readonly type: "SELECT_DECISION_INDEX";
      readonly index: number;
      readonly decisions: readonly SupervisorDecision[];
    }
  | {
      readonly type: "SWIPE_DECISION";
      readonly dx: number;
      readonly dy: number;
      readonly decisions: readonly SupervisorDecision[];
    }
  | {
      readonly type: "RECONCILE_DECISIONS";
      readonly decisions: readonly SupervisorDecision[];
    }
  | {
      readonly type: "FOCUS_SESSION_REF";
      readonly sessionRef: string;
      readonly view: SupervisorView;
    }
  | { readonly type: "CLEAR_REVEAL_WAITING" }
  | { readonly type: "DENY_SECRET"; readonly promptId: string }
  | {
      readonly type: "PIN_NOTICE_TIMESTAMPS";
      readonly noticeSeenAt: Readonly<Record<string, number>>;
    };

export function supervisorHomeReducer(
  state: SupervisorHomeState,
  action: SupervisorHomeAction,
): SupervisorHomeState {
  switch (action.type) {
    case "NAVIGATE_SUBVIEW": {
      const changed = state.subview !== action.subview;
      return {
        ...state,
        subview: action.subview,
        sessionsTab: action.sessionsTab ?? state.sessionsTab,
        scrollResetNonce: changed
          ? state.scrollResetNonce + 1
          : state.scrollResetNonce,
      };
    }

    case "BACK": {
      if (state.subview === "home") {
        return state;
      }
      return {
        ...state,
        subview: "home",
        scrollResetNonce: state.scrollResetNonce + 1,
      };
    }

    case "SET_SESSIONS_TAB": {
      if (state.sessionsTab === action.tab) {
        return state;
      }
      return { ...state, sessionsTab: action.tab };
    }

    case "SET_ACTIVE_CHAT_THREAD": {
      if (state.activeChatThreadId === action.threadId) {
        return state;
      }
      return { ...state, activeChatThreadId: action.threadId };
    }

    case "SYNC_DEEP_LINK_THREAD": {
      if (action.chatThreadId === undefined) {
        return state;
      }
      const next = action.chatThreadId ?? null;
      if (state.activeChatThreadId === next) {
        return state;
      }
      return { ...state, activeChatThreadId: next };
    }

    case "SELECT_DECISION_INDEX": {
      if (action.decisions.length === 0) {
        return { ...state, decisionIdx: 0, selectedDecisionKey: null };
      }
      const clamped = Math.max(
        0,
        Math.min(action.index, action.decisions.length - 1),
      );
      const picked = action.decisions[clamped];
      return {
        ...state,
        decisionIdx: clamped,
        selectedDecisionKey: decisionPickKey(picked),
      };
    }

    case "SWIPE_DECISION": {
      const delta = computeDecisionSwipeDelta(
        action.dx,
        action.dy,
        action.decisions.length,
      );
      if (delta === 0) {
        return state;
      }
      const nextIdx = Math.max(
        0,
        Math.min(state.decisionIdx + delta, action.decisions.length - 1),
      );
      if (nextIdx === state.decisionIdx) {
        return state;
      }
      return {
        ...state,
        decisionIdx: nextIdx,
        selectedDecisionKey: decisionPickKey(action.decisions[nextIdx]),
      };
    }

    case "RECONCILE_DECISIONS": {
      const resolved = resolveStableDecisionIndex(
        action.decisions,
        state.selectedDecisionKey,
        state.decisionIdx,
      );
      if (
        resolved.index === state.decisionIdx &&
        resolved.key === state.selectedDecisionKey
      ) {
        return state;
      }
      return {
        ...state,
        decisionIdx: resolved.index,
        selectedDecisionKey: resolved.key,
      };
    }

    case "FOCUS_SESSION_REF": {
      const decisionIdx = action.view.decisions.findIndex(
        (d) => d.sessionRef === action.sessionRef,
      );
      if (decisionIdx >= 0) {
        const decision = action.view.decisions[decisionIdx];
        const subviewChanged = state.subview !== "home";
        return {
          ...state,
          subview: "home",
          decisionIdx,
          selectedDecisionKey: decisionPickKey(decision),
          // Fixes Defect #9: also expose focusedDecisionPromptId for chat-first mode.
          focusedDecisionPromptId: decision.promptId,
          revealWaitingRef: null,
          scrollResetNonce: subviewChanged
            ? state.scrollResetNonce + 1
            : state.scrollResetNonce,
        };
      }
      const waitingMatch = action.view.waitingRows.find(
        (row) => row.sessionRef === action.sessionRef,
      );
      if (waitingMatch) {
        const subviewChanged = state.subview !== "home";
        return {
          ...state,
          subview: "home",
          revealWaitingRef: waitingMatch.sessionRef,
          focusedDecisionPromptId: null,
          scrollResetNonce: subviewChanged
            ? state.scrollResetNonce + 1
            : state.scrollResetNonce,
        };
      }
      return state;
    }

    case "CLEAR_REVEAL_WAITING": {
      if (state.revealWaitingRef === null) {
        return state;
      }
      return { ...state, revealWaitingRef: null };
    }

    case "DENY_SECRET": {
      if (state.deniedSecrets.has(action.promptId)) {
        return state;
      }
      const next = new Set(state.deniedSecrets);
      next.add(action.promptId);
      return { ...state, deniedSecrets: next };
    }

    case "PIN_NOTICE_TIMESTAMPS": {
      if (action.noticeSeenAt === state.noticeSeenAt) {
        return state;
      }
      return { ...state, noticeSeenAt: action.noticeSeenAt };
    }
  }
}

// ---------------------------------------------------------------------------
// Mood Store Sync & Snooze Wake Scheduler
// ---------------------------------------------------------------------------

export function syncMoodStore(
  moodId: string,
  view: SupervisorView | null,
  deps: Pick<SupervisorHomeExternalDeps, "setSupervisorDecisions">,
): void {
  deps.setSupervisorDecisions(
    moodId,
    view?.decisions.length ?? 0,
    view?.handling.length ?? 0,
  );
}

/**
 * Schedules a single injected-clock wake timer for the earliest active snooze expiry.
 */
export class SnoozeWakeScheduler {
  private handle: TimerHandle | null = null;

  constructor(
    private readonly clock: Clock,
    private readonly deps: Pick<SupervisorHomeExternalDeps, "nextSnoozeExpiry">,
  ) {}

  schedule(
    sessions: readonly SessionSummary[],
    onWake: () => void,
  ): number | null {
    this.cancel();
    const now = this.clock.now();
    const nextExpiry = this.deps.nextSnoozeExpiry(sessions, now);
    if (nextExpiry === null) {
      return null;
    }
    const delayMs = Math.max(0, nextExpiry - now);
    this.handle = this.clock.setTimeout(() => {
      this.handle = null;
      onWake();
    }, delayMs);
    return delayMs;
  }

  cancel(): void {
    if (this.handle !== null) {
      this.clock.clearTimeout(this.handle);
      this.handle = null;
    }
  }
}

// ---------------------------------------------------------------------------
// Triage Action Helper
// ---------------------------------------------------------------------------

export interface TriageMenuEntry {
  readonly action: TriageAction;
  readonly disabled: boolean;
}

export function selectTriageActions(
  sessionRef: string,
  pendingSessionRefs: ReadonlySet<string>,
): readonly TriageMenuEntry[] {
  const disabled = pendingSessionRefs.has(sessionRef);
  return [
    { action: "done", disabled },
    { action: "snooze1h", disabled },
    { action: "snoozeUntil0900", disabled },
  ];
}
