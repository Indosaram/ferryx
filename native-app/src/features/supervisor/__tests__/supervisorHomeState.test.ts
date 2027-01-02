import {
  SUPERVISOR_STRINGS,
  SnoozeWakeScheduler,
  buildActiveNotices,
  buildChatFeed,
  computeDecisionSwipeDelta,
  createInitialSupervisorHomeState,
  decisionTransitionKey,
  panelMissingText,
  resolveDecisionRenderKind,
  selectDecisionShelfItems,
  selectLayoutGating,
  selectLegacyHomeSections,
  selectProfileAction,
  selectSessionBuckets,
  selectSessionsSubview,
  selectSupervisorMenu,
  selectVoicePort,
  sortInboxAskOptions,
  sortNoticesAscending,
  supervisorHomeReducer,
  syncMoodStore,
} from "../supervisorHomeState";
import {
  SupervisorDecision,
  SupervisorSnapshot,
  SupervisorView,
  TRANSCRIPT_LIMIT,
} from "../types";
import { FakeClock, createTestHomeDeps } from "./testHelpers";

function makeView(overrides?: Partial<SupervisorView>): SupervisorView {
  return {
    setupRequired: false,
    paused: false,
    unsupervisedHostsCount: 0,
    rulesOnCount: 2,
    decisions: [],
    waitingRows: [],
    handling: [],
    log: { all: [] },
    sessions: [],
    hasPrView: false,
    ...overrides,
  };
}

describe("supervisorHomeState", () => {
  test("panelMissingText handles unhosted, unsupported (en/ko), and other states", () => {
    expect(
      panelMissingText({ kind: "unhosted", message: "No host" }, "en"),
    ).toBe("No host");
    expect(panelMissingText({ kind: "unsupported" }, "en")).toBe(
      "The supervisor is not available on your computer yet.",
    );
    expect(panelMissingText({ kind: "unsupported" }, "ko")).toBe(
      "아직 내 컴퓨터에서 수퍼바이저를 쓸 수 없습니다.",
    );
    expect(panelMissingText({ kind: "loading" }, "en")).toBeNull();
    expect(panelMissingText({ kind: "reconnecting", error: null }, "en")).toBeNull();
    expect(panelMissingText({ kind: "ready" }, "en")).toBeNull();
  });

  test("selectLayoutGating enforces ready, chatFirst, header, keyboard, pull-to-refresh (Defect #14), and transcript limit (Defect #17)", () => {
    const snap: SupervisorSnapshot = {
      setupRequired: false,
      lanes: [],
      sessions: [],
    };
    const view = makeView();

    const chatThreadOpen = selectLayoutGating({
      chatEnabled: true,
      noCall: false,
      keyboardOpen: true,
      hasResume: true,
      snapshot: snap,
      view,
      subview: "home",
      activeChatThreadId: "thread-1",
    });

    expect(chatThreadOpen.ready).toBe(true);
    expect(chatThreadOpen.chatFirst).toBe(true);
    expect(chatThreadOpen.layoutMode).toBe("chat");
    expect(chatThreadOpen.showHeader).toBe(false);
    expect(chatThreadOpen.showResumeBar).toBe(false);
    expect(chatThreadOpen.showNonChatComposer).toBe(false);
    expect(chatThreadOpen.pullToRefreshEnabled).toBe(true);
    expect(chatThreadOpen.transcriptLimit).toBe(TRANSCRIPT_LIMIT);

    const voice = selectVoicePort(true, false, { id: "port-1" });
    expect(voice.chatPanelPort).toEqual({ id: "port-1" });
    expect(voice.legacyPort).toBeNull();
  });

  test("header overflow menu and profile action follow contract rules", () => {
    const menu = selectSupervisorMenu({
      ready: true,
      chatFirst: true,
      hasView: true,
      pausing: true,
      hasStartSession: true,
      hasOrchestration: true,
      messageCount: 3,
    });
    expect(menu.map((m) => m.id)).toEqual([
      "togglePause",
      "newSession",
      "allSessions",
      "doneToday",
      "rules",
      "agents",
      "conversation",
    ]);
    expect(menu[0].disabled).toBe(true);

    expect(
      selectProfileAction({ hasOpenAccount: true, hasOpenAppearance: false }),
    ).toEqual({ kind: "singleAccountButton" });
    expect(
      selectProfileAction({ hasOpenAccount: true, hasOpenAppearance: true }),
    ).toEqual({ kind: "overflowMenu", items: ["appearance", "account"] });
  });

  test("notice timestamp pinning avoids premature pinning (Defect #7) and pins feedback notices (Defect #8)", () => {
    const snap: SupervisorSnapshot = {
      setupRequired: false,
      lanes: [],
      sessions: [],
    };
    const initial = buildActiveNotices(
      {
        panelState: { kind: "ready" },
        snapshot: snap,
        view: makeView({ paused: false, unsupervisedHostsCount: 0 }),
        suppressSetupCard: false,
        leaseNotices: [],
        feedback: { error: "Boom", notice: null },
        locale: "en",
      },
      {},
      1000,
    );

    // "paused", "setup", "unsupervised" are NOT pinned while inactive
    expect(initial.nextNoticeSeenAt.paused).toBeUndefined();
    expect(initial.nextNoticeSeenAt.setup).toBeUndefined();
    expect(initial.nextNoticeSeenAt.unsupervised).toBeUndefined();
    // Feedback error IS pinned at 1000
    expect(initial.nextNoticeSeenAt["feedback-error:Boom"]).toBe(1000);

    // Later at 5000, supervisor becomes paused; feedback error timestamp stays 1000
    const later = buildActiveNotices(
      {
        panelState: { kind: "ready" },
        snapshot: snap,
        view: makeView({ paused: true }),
        suppressSetupCard: false,
        leaseNotices: [],
        feedback: { error: "Boom", notice: null },
        locale: "en",
      },
      initial.nextNoticeSeenAt,
      5000,
    );
    expect(later.nextNoticeSeenAt.paused).toBe(5000);
    expect(later.nextNoticeSeenAt["feedback-error:Boom"]).toBe(1000);

    const sorted = sortNoticesAscending(later.notices);
    expect(sorted.map((n) => n.key)).toEqual([
      "notice:feedback-error:Boom",
      "notice:paused",
    ]);
  });

  test("decisions: option sorting, swipe math, transition key (Defect #10), secret fallback (Defect #12), and chat-first deep link (Defect #9)", () => {
    const deps = createTestHomeDeps();
    const d1: SupervisorDecision = {
      promptId: "p1",
      sessionRef: "s1",
      sessionTitle: "Build",
      hostLabel: "Mac",
      origin: "inboxAsk",
      blocking: true,
      options: [
        { index: 2, label: "Second" },
        { index: 0, label: "Zero" },
        { index: 1, label: "First" },
      ],
    };
    const d2: SupervisorDecision = {
      promptId: "p2",
      sessionRef: "s1",
      origin: "inboxSecret",
      blocking: false,
    };

    expect(sortInboxAskOptions(d1.options ?? []).map((o) => o.label)).toEqual([
      "Zero",
      "First",
      "Second",
    ]);

    // Same sessionRef, distinct transition keys by promptId (Defect #10)
    expect(decisionTransitionKey(d1)).toBe("p1");
    expect(decisionTransitionKey(d2)).toBe("p2");

    // Swipe thresholds
    expect(computeDecisionSwipeDelta(-47, 0, 2)).toBe(0);
    expect(computeDecisionSwipeDelta(-48, 33, 2)).toBe(0); // 48 < 33 * 1.5 (49.5)
    expect(computeDecisionSwipeDelta(-48, 32, 2)).toBe(1);
    expect(computeDecisionSwipeDelta(60, 10, 2)).toBe(-1);
    expect(computeDecisionSwipeDelta(-60, 0, 1)).toBe(0);

    // inboxSecret without secretMeta is hidden, not LiveDecision (Defect #12)
    expect(
      resolveDecisionRenderKind(d2, {
        hasTriage: true,
        machineId: "m1",
        deniedSecrets: new Set(),
        deps,
      }),
    ).toEqual({ kind: "hidden" });

    // Deep link focuses both non-chat decisionIdx and chat-first focusedDecisionPromptId (Defect #9)
    let state = createInitialSupervisorHomeState();
    state = supervisorHomeReducer(state, {
      type: "NAVIGATE_SUBVIEW",
      subview: "sessions",
    });
    state = supervisorHomeReducer(state, {
      type: "FOCUS_SESSION_REF",
      sessionRef: "s1",
      view: makeView({ decisions: [d1, d2] }),
    });
    expect(state.subview).toBe("home");
    expect(state.decisionIdx).toBe(0);
    expect(state.focusedDecisionPromptId).toBe("p1");

    const shelf = selectDecisionShelfItems([d1, d2], state.focusedDecisionPromptId, "en");
    expect(shelf[0]).toMatchObject({
      id: "decision:p1",
      label: "Build · Mac",
      tone: "danger",
      kind: "question",
      focused: true,
    });
    expect(shelf[1].focused).toBe(false);
  });

  test("sessions bucketing, preview cap 3, and per-tab empty states (Defect #15)", () => {
    const buckets = selectSessionBuckets([
      { sessionRef: "r1", title: "R1", bucket: "running" },
      { sessionRef: "r2", title: "R2", bucket: "running" },
      { sessionRef: "r3", title: "R3", bucket: "running" },
      { sessionRef: "r4", title: "R4", bucket: "running" },
      { sessionRef: "f1", title: "F1", bucket: "finished" },
    ]);

    expect(buckets.runningPreview).toHaveLength(3);
    expect(buckets.runningOverflowCount).toBe(1);

    const waitingTab = selectSessionsSubview(buckets, "waiting", "ko");
    expect(waitingTab.groups).toHaveLength(0);
    expect(waitingTab.emptyMessage).toBe("대기 중인 세션이 없습니다.");

    const allTab = selectSessionsSubview(buckets, "all", "en");
    expect(allTab.groups.map((g) => g.bucket)).toEqual(["running", "finished"]);
    expect(allTab.emptyMessage).toBeNull();
  });

  test("chat feed ordering, Korean localization (Defect #16), legacy home ordering, mood sync, and snooze wake", () => {
    const deps = createTestHomeDeps();
    const view = makeView({
      paused: true,
      unsupervisedHostsCount: 1,
      hasPrView: true,
      waitingRows: [
        { sessionRef: "w1", title: "Deploy", glyph: "failed", stateSinceMs: 100 },
      ],
      handling: [{ id: "h1", title: "Checking logs", createdAtMs: 200 }],
      log: {
        all: [
          {
            id: "l1",
            summary: "Restarted worker",
            createdAtMs: 300,
            basis: "rule",
            unverified: true,
            undoable: true,
          },
        ],
      },
    });

    const feed = buildChatFeed(view, [], 500, "ko", deps);
    expect(feed.map((e) => e.key)).toEqual([
      "waiting:w1",
      "handling:h1",
      "log:l1",
    ]);
    expect(feed[0].label).toBe("중지됨");
    expect(feed[0].text).toBe("Deploy 대기 중");
    expect(feed[1].label).toBe("처리 중");
    expect(SUPERVISOR_STRINGS.seeAll("ko", 5)).toBe("5개 모두 보기");

    expect(selectLegacyHomeSections(view, deps)).toEqual([
      "pausedBanner",
      "needsYou",
      "unsupervisedHosts",
      "runningPreview",
      "supervisorSectionsNav",
      "prSection",
    ]);

    syncMoodStore("bot-1", view, deps);
    expect(deps.moodReports).toEqual([
      { moodId: "bot-1", decisions: 0, handling: 1 },
    ]);

    // Snooze wake scheduler with FakeClock
    const clock = new FakeClock(1_000);
    const scheduler = new SnoozeWakeScheduler(clock, deps);
    let woke = 0;
    const delay = scheduler.schedule(
      [
        { sessionRef: "s1", title: "A", bucket: "waiting", snoozeUntilMs: 5_000 },
        { sessionRef: "s2", title: "B", bucket: "waiting", snoozeUntilMs: 3_500 },
      ],
      () => {
        woke += 1;
      },
    );
    expect(delay).toBe(2_500);
    clock.advanceBy(2_499);
    expect(woke).toBe(0);
    clock.advanceBy(1);
    expect(woke).toBe(1);
  });
});
