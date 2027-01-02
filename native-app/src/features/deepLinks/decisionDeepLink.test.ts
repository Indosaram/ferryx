import { FakeClock } from "../shared/fakeClock";
import {
  DECISION_FOCUS_TTL_MS,
  createDecisionDeepLinkController,
  decisionForFocus,
  isSessionRef,
  isThreadId,
  parseDecisionDeepLink,
  stripDecisionDeepLinkParams,
  withFocusedRowFirst,
  type DecisionFocus,
  type DeepLinkTransport,
  type MailLinkHandler,
} from "./decisionDeepLink";

const ORIGIN = "https://app.ferryx.example";

function createFakeTransport(opts?: {
  pending?: readonly unknown[];
  bridgeResult?: Promise<string | null>;
}) {
  const listeners = new Set<(url: unknown) => void>();
  const callOrder: string[] = [];
  let pending = [...(opts?.pending ?? [])];

  const transport: DeepLinkTransport = {
    subscribe(listener) {
      callOrder.push("subscribe");
      listeners.add(listener);
      return () => {
        listeners.delete(listener);
      };
    },
    drainPendingUrls() {
      callOrder.push("drainPendingUrls");
      const drained = pending;
      pending = [];
      return drained;
    },
    takePendingNotificationUrl() {
      callOrder.push("takePendingNotificationUrl");
      return opts?.bridgeResult ?? Promise.resolve(null);
    },
  };

  return {
    transport,
    callOrder,
    emit(url: unknown) {
      for (const listener of listeners) {
        listener(url);
      }
    },
  };
}

describe("decisionDeepLink validation & parsing", () => {
  test("isThreadId allows Unicode/Hangul and rejects empty, untrimmed, control, and bidi chars", () => {
    expect(isThreadId("thread-1")).toBe(true);
    expect(isThreadId("스레드-한글-42")).toBe(true);
    expect(isThreadId("")).toBe(false);
    expect(isThreadId(" thread")).toBe(false);
    expect(isThreadId("thread ")).toBe(false);
    expect(isThreadId("a\nb")).toBe(false);
    expect(isThreadId("a\u007fb")).toBe(false);
    expect(isThreadId("a\u009fb")).toBe(false);
    expect(isThreadId("a\u200eb")).toBe(false);
    expect(isThreadId("a\u202eb")).toBe(false);
    expect(isThreadId("a\u2069b")).toBe(false);
  });

  test("isSessionRef requires non-empty halves and rejects whitespace, control, and bidi chars", () => {
    expect(isSessionRef("host1:sess-42")).toBe(true);
    expect(isSessionRef("host1:a:b")).toBe(true);
    expect(isSessionRef(":sess")).toBe(false);
    expect(isSessionRef("host:")).toBe(false);
    expect(isSessionRef("nocolon")).toBe(false);
    expect(isSessionRef(" host:sess")).toBe(false);
    expect(isSessionRef("host: sess")).toBe(false);
    expect(isSessionRef("host:se\nss")).toBe(false);
    expect(isSessionRef("host:se\u202ess")).toBe(false);
  });

  test("parses decision, session, chat thread, chat pane, and legacy supervisor routes", () => {
    expect(parseDecisionDeepLink("/?panel=decision&session=h1:s1", ORIGIN)).toEqual({
      panel: "decision",
      sessionRef: "h1:s1",
    });
    expect(parseDecisionDeepLink("/?panel=session&session=h1:s2", ORIGIN)).toEqual({
      panel: "session",
      sessionRef: "h1:s2",
    });
    expect(parseDecisionDeepLink("/?panel=decision&session=bad", ORIGIN)).toEqual({
      panel: "decision",
      sessionRef: null,
    });
    expect(parseDecisionDeepLink("/#/supervisor?session=h1:s3", ORIGIN)).toEqual({
      panel: "decision",
      sessionRef: "h1:s3",
    });
    expect(parseDecisionDeepLink("/#/supervisor", ORIGIN)).toEqual({
      panel: "decision",
      sessionRef: null,
    });
    expect(parseDecisionDeepLink("/?panel=chat&thread=한글스레드", ORIGIN)).toEqual({
      panel: "chat",
      sessionRef: null,
      threadId: "한글스레드",
    });
    expect(parseDecisionDeepLink("/?panel=chat&session=abc&message=m1", ORIGIN)).toEqual({
      panel: "chat",
      sessionRef: null,
      threadId: "pane:abc/m1",
    });
  });

  test("rejects mismatched origins, invalid chat threads, and empty pane message", () => {
    expect(parseDecisionDeepLink("https://evil.example/?panel=decision&session=h1:s1", ORIGIN)).toBeNull();
    expect(parseDecisionDeepLink("/?panel=chat&thread=", ORIGIN)).toBeNull();
    expect(parseDecisionDeepLink("/?panel=chat&session=abc&message=", ORIGIN)).toBeNull();
    expect(parseDecisionDeepLink("/?panel=chat", ORIGIN)).toBeNull();
  });

  test("stripDecisionDeepLinkParams removes panel, session, chat params, and legacy hash", () => {
    expect(stripDecisionDeepLinkParams("/?panel=decision&session=h1:s1&keep=1", ORIGIN)).toBe(
      "/?keep=1",
    );
    expect(
      stripDecisionDeepLinkParams("/?panel=chat&thread=t1&message=m1&keep=1#sec", ORIGIN),
    ).toBe("/?keep=1#sec");
    expect(stripDecisionDeepLinkParams("/#/supervisor?session=h1:s1", ORIGIN)).toBe("/");
  });
});

describe("decisionDeepLink controller lifecycle, ordering, and TTL", () => {
  test("registers live listener before draining pending queue and polling bridge", () => {
    const clock = new FakeClock();
    const fake = createFakeTransport();
    const controller = createDecisionDeepLinkController({
      origin: ORIGIN,
      scheduler: clock,
      transport: fake.transport,
    });

    controller.start();
    expect(fake.callOrder).toEqual([
      "subscribe",
      "drainPendingUrls",
      "takePendingNotificationUrl",
    ]);
    controller.dispose();
  });

  test("deduplicates bridge_poll URL already followed on mount, but allows live double taps", async () => {
    const clock = new FakeClock();
    const url = `${ORIGIN}/?panel=decision&session=h1:s1`;
    let resolveBridge!: (val: string | null) => void;
    const bridgePromise = new Promise<string | null>((resolve) => {
      resolveBridge = resolve;
    });
    const fake = createFakeTransport({ bridgeResult: bridgePromise });
    const linked: DecisionFocus[] = [];

    const controller = createDecisionDeepLinkController({
      origin: ORIGIN,
      scheduler: clock,
      transport: fake.transport,
      initialUrl: url,
      onLink: (f) => linked.push(f),
    });

    controller.start();
    expect(linked).toHaveLength(1);
    expect(linked[0]?.seq).toBe(1);

    resolveBridge(url);
    await Promise.resolve();
    expect(linked).toHaveLength(1);

    // Warm double tap bumps seq so same card focuses twice.
    fake.emit(url);
    expect(linked).toHaveLength(2);
    expect(linked[1]?.seq).toBe(2);

    controller.dispose();
  });

  test("mailLinkHandler blocks both initialUrl and live URLs", () => {
    const clock = new FakeClock();
    const fake = createFakeTransport();
    const mailLinkHandler: MailLinkHandler = {
      captureMailLink: (url) => url.includes("mail=1"),
    };
    const linked: DecisionFocus[] = [];

    const controller = createDecisionDeepLinkController({
      origin: ORIGIN,
      scheduler: clock,
      transport: fake.transport,
      mailLinkHandler,
      initialUrl: `${ORIGIN}/?panel=decision&session=h1:s1&mail=1`,
      onLink: (f) => linked.push(f),
    });

    controller.start();
    fake.emit(`${ORIGIN}/?panel=decision&session=h1:s2&mail=1`);
    expect(linked).toHaveLength(0);
    expect(controller.getState().focus).toBeNull();
    controller.dispose();
  });

  test("enforces panel matching on decisionForFocus and tryConsumeCardFocus", () => {
    const clock = new FakeClock();
    const fake = createFakeTransport();
    const controller = createDecisionDeepLinkController({
      origin: ORIGIN,
      scheduler: clock,
      transport: fake.transport,
      initialUrl: `${ORIGIN}/?panel=session&session=h1:s1`,
    });

    controller.start();
    const focus = controller.getState().focus;
    expect(decisionForFocus(focus, "decision", ["h1:s1"])).toBeNull();
    expect(decisionForFocus(focus, "session", ["h1:s1"])).toBe("h1:s1");

    // Wrong panel cannot spend focus.
    expect(
      controller.tryConsumeCardFocus({
        panel: "decision",
        target: "h1:s1",
        latestCardRefs: ["h1:s1"],
      }),
    ).toBe(false);
    expect(controller.getState().focus).not.toBeNull();

    // requireRendered blocks consumption until rendered.
    expect(
      controller.tryConsumeCardFocus({
        panel: "session",
        target: "h1:s1",
        latestCardRefs: ["h1:s1"],
        requireRendered: true,
        renderedProbe: { isSessionRefRendered: () => false },
      }),
    ).toBe(false);

    expect(
      controller.tryConsumeCardFocus({
        panel: "session",
        target: "h1:s1",
        latestCardRefs: ["h1:s1"],
        requireRendered: true,
        renderedProbe: { isSessionRefRendered: (ref) => ref === "h1:s1" },
      }),
    ).toBe(true);
    expect(controller.getState().focus).toBeNull();
    controller.dispose();
  });

  test("TTL pauses while armed is false and expires after 10_000ms once armed", () => {
    const clock = new FakeClock();
    const fake = createFakeTransport();
    const expired: DecisionFocus[] = [];

    const controller = createDecisionDeepLinkController({
      origin: ORIGIN,
      scheduler: clock,
      transport: fake.transport,
      initialUrl: `${ORIGIN}/?panel=decision&session=h1:s1`,
      initialArmed: false,
      onExpire: (f) => expired.push(f),
    });

    controller.start();
    clock.advanceBy(DECISION_FOCUS_TTL_MS * 3);
    expect(expired).toHaveLength(0);
    expect(controller.getState().focus).not.toBeNull();

    controller.setArmed(true);
    clock.advanceBy(DECISION_FOCUS_TTL_MS - 1);
    expect(expired).toHaveLength(0);

    clock.advanceBy(1);
    expect(expired).toHaveLength(1);
    expect(controller.getState().focus).toBeNull();
    controller.dispose();
  });

  test("surfaces bridge errors via onBridgeError instead of swallowing", async () => {
    const clock = new FakeClock();
    const err = new Error("ipc failed");
    const fake = createFakeTransport({ bridgeResult: Promise.reject(err) });
    const errors: unknown[] = [];

    const controller = createDecisionDeepLinkController({
      origin: ORIGIN,
      scheduler: clock,
      transport: fake.transport,
      onBridgeError: (e) => errors.push(e),
    });

    controller.start();
    await Promise.resolve();
    await Promise.resolve();
    expect(errors).toEqual([err]);
    controller.dispose();
  });

  test("does not invoke onBridgeError if disposed before takePendingNotificationUrl rejects", async () => {
    const clock = new FakeClock();
    let rejectBridge!: (error: unknown) => void;
    const bridgeResult = new Promise<string | null>((_resolve, reject) => {
      rejectBridge = reject;
    });
    const fake = createFakeTransport({ bridgeResult });
    const errors: unknown[] = [];

    const controller = createDecisionDeepLinkController({
      origin: ORIGIN,
      scheduler: clock,
      transport: fake.transport,
      onBridgeError: (e) => errors.push(e),
    });

    controller.start();
    controller.dispose();
    rejectBridge(new Error("late ipc failure"));
    await Promise.resolve();
    await Promise.resolve();
    expect(errors).toEqual([]);
  });

  test("withFocusedRowFirst promotes target row and preserves relative order", () => {
    const rows = [{ id: "a:1" }, { id: "b:2" }, { id: "c:3" }];
    expect(withFocusedRowFirst(rows, "c:3", (r) => r.id)).toEqual([
      { id: "c:3" },
      { id: "a:1" },
      { id: "b:2" },
    ]);
    expect(withFocusedRowFirst(rows, "missing:9", (r) => r.id)).toEqual(rows);
  });
});
