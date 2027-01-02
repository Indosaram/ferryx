import type { IdGenerator } from "../clock";
import {
  FALLBACK_SESSION_LABEL,
  VoiceDictationController,
  joinUtterance,
  parseDictationSubmitResponse,
  parseDictionaryDraft,
  selectValidInitialSessionIds,
} from "../voiceDictation";
import type {
  DictationEngine,
  DictationEngineCallbacks,
  DictationSubmitRequest,
  DictationSubmitTransport,
  DictionaryHintStorage,
  DictionaryLimits,
  NetworkMonitor,
  VoiceTargetSession,
} from "../voiceDictationTypes";
import { FakeClock } from "./fakeClock";

class FakeDictationEngine implements DictationEngine {
  available: boolean;
  startCalls = 0;
  stopCalls = 0;
  lastHints: readonly string[] = [];
  callbacks: DictationEngineCallbacks | null = null;

  constructor(available = true) {
    this.available = available;
  }

  start(hints: readonly string[], callbacks: DictationEngineCallbacks): void {
    this.startCalls += 1;
    this.lastHints = hints;
    this.callbacks = callbacks;
    callbacks.onStateChange(true);
  }

  stop(): void {
    this.stopCalls += 1;
    this.callbacks?.onStateChange(false);
  }
}

class SequentialIdGenerator implements IdGenerator {
  private counter = 0;
  nextId(): string {
    this.counter += 1;
    return `req-${this.counter}`;
  }
}

const LIMITS: DictionaryLimits = {
  maxEntries: 3,
  maxLength: 10,
  mapArrow: "->",
};

const SESSIONS: readonly VoiceTargetSession[] = [
  { sessionId: "s1", label: "Main" },
  { sessionId: "s2", label: null },
  { sessionId: "s3", label: "Build" },
];

describe("voiceDictation pure helpers", () => {
  it("joins utterances with a single space unless base ends with whitespace or is empty", () => {
    expect(joinUtterance("", "hello")).toBe("hello");
    expect(joinUtterance("hello", "")).toBe("hello");
    expect(joinUtterance("hello", "world")).toBe("hello world");
    expect(joinUtterance("hello ", "world")).toBe("hello world");
    expect(joinUtterance("hello\n", "world")).toBe("hello\nworld");
  });

  it("filters initialSessionIds to valid unique session IDs", () => {
    expect(
      selectValidInitialSessionIds(SESSIONS, ["s2", "missing", "s1", "s2"]),
    ).toEqual(["s2", "s1"]);
  });

  it("parses dictionary drafts, trimming blanks and counting overLong and extraSkipped", () => {
    const parsed = parseDictionaryDraft(
      "  alpha \n\nthis-entry-is-way-too-long\nbeta\ngamma\ndelta\n",
      LIMITS,
    );
    expect(parsed).toEqual({
      entries: ["alpha", "beta", "gamma"],
      overLongCount: 1,
      extraSkippedCount: 1,
    });
  });

  it("validates server submit answers and fails closed on malformed payloads", () => {
    expect(parseDictationSubmitResponse({ ok: true, status: "sent" })).toEqual({
      ok: true,
      status: "sent",
      retryable: false,
    });
    expect(
      parseDictationSubmitResponse({
        ok: false,
        status: "failed",
        retryable: false,
        errorCode: "REJECTED",
        errorMessage: "No access",
      }),
    ).toEqual({
      ok: false,
      status: "failed",
      retryable: false,
      errorCode: "REJECTED",
      errorMessage: "No access",
    });
    expect(parseDictationSubmitResponse("bad")).toMatchObject({
      ok: false,
      status: "failed",
      retryable: true,
      errorCode: "MALFORMED_RESPONSE",
    });
  });
});

describe("VoiceDictationController", () => {
  function setup(options?: {
    available?: boolean;
    online?: boolean;
    submitImpl?: (
      req: DictationSubmitRequest,
      signal?: AbortSignal,
    ) => Promise<unknown>;
    storage?: DictionaryHintStorage | null;
    timeoutMs?: number;
  }) {
    const clock = new FakeClock();
    const idGenerator = new SequentialIdGenerator();
    const dictationEngine = new FakeDictationEngine(options?.available ?? true);
    let online = options?.online ?? true;
    const network: NetworkMonitor = {
      isOnline: () => online,
    };
    const submitted: DictationSubmitRequest[] = [];
    const submitTransport: DictationSubmitTransport = {
      submit: async (req, signal) => {
        submitted.push(req);
        if (options?.submitImpl) {
          return options.submitImpl(req, signal);
        }
        return { ok: true, status: req.sendChoice === "inMinutes" ? "scheduled" : "sent" };
      },
    };
    const controller = new VoiceDictationController({
      clock,
      idGenerator,
      dictationEngine,
      submitTransport,
      network,
      dictionaryStorage: options?.storage ?? null,
      dictionaryLimits: LIMITS,
      submitTimeoutMs: options?.timeoutMs ?? 5_000,
    });

    return {
      clock,
      dictationEngine,
      submitted,
      controller,
      setOnline: (value: boolean) => {
        online = value;
      },
    };
  }

  it("auto-starts dictation on open and handles partial, final, and manual edits", () => {
    const { controller, dictationEngine } = setup();
    controller.open({
      sessions: SESSIONS,
      initialSessionIds: ["s1"],
      hints: ["FerryX"],
      autoStart: true,
    });

    expect(dictationEngine.startCalls).toBe(1);
    expect(controller.getState().dictating).toBe(true);

    dictationEngine.callbacks?.onPartial("hello");
    expect(controller.getState().committedText).toBe("");
    expect(controller.getState().text).toBe("hello");

    dictationEngine.callbacks?.onFinal("hello");
    expect(controller.getState().committedText).toBe("hello");
    expect(controller.getState().text).toBe("hello");

    dictationEngine.callbacks?.onPartial("world");
    expect(controller.getState().committedText).toBe("hello");
    expect(controller.getState().text).toBe("hello world");

    controller.editText("manual override");
    expect(controller.getState().committedText).toBe("manual override");
    expect(controller.getState().text).toBe("manual override");
  });

  it("prevents same-tick double taps on send and clears text only when zero targets fail", async () => {
    let releaseFirst: () => void = () => {
      throw new Error("Expected s1 submit to be pending");
    };
    const { controller, submitted } = setup({
      submitImpl: (req) =>
        new Promise((resolve) => {
          if (req.sessionId === "s1") {
            releaseFirst = () => resolve({ ok: true, status: "sent" });
          } else {
            resolve({ ok: true, status: "sent" });
          }
        }),
    });

    controller.open({
      sessions: SESSIONS,
      initialSessionIds: ["s1", "s2"],
      hints: [],
    });
    controller.editText("deploy now");

    const p1 = controller.send();
    const p2 = controller.send(); // Same-tick double tap.
    expect(await p2).toBeNull();
    expect(submitted).toHaveLength(2);

    // Target toggle, send-mode, and manual edit are locked while sending.
    controller.toggleTarget("s3");
    controller.setSendChoice("inMinutes");
    controller.editText("ignored");
    expect(controller.getState().selectedSessionIds).toEqual(["s1", "s2"]);
    expect(controller.getState().sendChoice).toBe("afterTurn");

    releaseFirst();
    const result = await p1;
    expect(result?.outcomes.map((o) => [o.sessionId, o.sessionLabel, o.state.state])).toEqual([
      ["s1", "Main", "sent"],
      ["s2", FALLBACK_SESSION_LABEL, "sent"],
    ]);
    expect(controller.getState().text).toBe("");
    expect(controller.getState().committedText).toBe("");
    expect(controller.getState().resultLocked).toBe(true);
  });

  it("retries only failed targets using their original requestIds and preserves order", async () => {
    let attempt = 0;
    const { controller, submitted } = setup({
      submitImpl: async (req) => {
        if (req.sessionId === "s2") {
          attempt += 1;
          if (attempt === 1) {
            return {
              ok: false,
              status: "failed",
              retryable: true,
              errorCode: "TEMP",
              errorMessage: "Try again",
            };
          }
        }
        return { ok: true, status: "sent" };
      },
    });

    controller.open({
      sessions: SESSIONS,
      initialSessionIds: ["s1", "s2", "s3"],
      hints: [],
    });
    controller.editText("run tests");

    const first = await controller.send();
    expect(first?.retryableSessionIds).toEqual(["s2"]);
    expect(controller.getState().text).toBe("run tests"); // Not cleared because s2 failed.

    const s2OriginalRequestId = first?.outcomes[1]?.requestId;
    expect(s2OriginalRequestId).toBe("req-2");

    const retried = await controller.retryFailed();
    expect(submitted).toHaveLength(4);
    expect(submitted[3]).toMatchObject({
      sessionId: "s2",
      requestId: s2OriginalRequestId,
    });
    expect(retried?.outcomes.map((o) => [o.sessionId, o.state.state])).toEqual([
      ["s1", "sent"],
      ["s2", "sent"],
      ["s3", "sent"],
    ]);
    expect(retried?.retryableSessionIds).toEqual([]);
    expect(controller.getState().text).toBe("");
  });

  it("clears locked results when mic is tapped while not dictating", async () => {
    const { controller, dictationEngine } = setup();
    controller.open({
      sessions: SESSIONS,
      initialSessionIds: ["s1"],
      hints: [],
    });
    controller.editText("hello");
    await controller.send();
    expect(controller.getState().resultLocked).toBe(true);

    controller.toggleMic();
    expect(controller.getState().resultLocked).toBe(false);
    expect(controller.getState().result).toBeNull();
    expect(dictationEngine.startCalls).toBe(1);
  });

  it("times out hung submit calls via injected clock without real sleeps", async () => {
    const { controller, clock } = setup({
      timeoutMs: 3_000,
      submitImpl: () => new Promise(() => undefined),
    });

    controller.open({
      sessions: SESSIONS,
      initialSessionIds: ["s1"],
      hints: [],
    });
    controller.editText("slow request");

    const sendPromise = controller.send();
    clock.advanceBy(3_000);
    const result = await sendPromise;

    expect(result?.outcomes[0]?.state).toEqual({
      state: "failed",
      errorCode: "TIMEOUT",
      errorMessage: "Request timed out",
    });
    expect(result?.retryableSessionIds).toEqual(["s1"]);
  });

  it("queues dispatches while offline and flushes idempotently FIFO on reconnect", async () => {
    const { controller, submitted, setOnline } = setup({ online: false });
    controller.open({
      sessions: SESSIONS,
      initialSessionIds: ["s1", "s3"],
      hints: [],
    });
    controller.editText("offline message");

    const queuedResult = await controller.send();
    expect(submitted).toHaveLength(0);
    expect(queuedResult?.outcomes.map((o) => o.state.state)).toEqual([
      "queued",
      "queued",
    ]);
    expect(controller.getState().offlineQueue).toHaveLength(2);

    setOnline(true);
    await controller.flushOfflineQueue();

    expect(submitted.map((r) => [r.sessionId, r.requestId])).toEqual([
      ["s1", "req-1"],
      ["s3", "req-2"],
    ]);
    expect(controller.getState().offlineQueue).toHaveLength(0);
    expect(controller.getState().result?.outcomes.map((o) => o.state.state)).toEqual([
      "sent",
      "sent",
    ]);
  });

  it("syncs external dictionary hints and reports session_only when storage fails", async () => {
    const failingStorage: DictionaryHintStorage = {
      save: async () => false,
    };
    const { controller } = setup({ storage: failingStorage });
    controller.open({
      sessions: SESSIONS,
      initialSessionIds: ["s1"],
      hints: ["one"],
    });
    controller.syncExternalDictionaryHints(["one", "two"]);
    expect(controller.getState().dictionaryDraft).toBe("one\ntwo");

    controller.setDictionaryDraft("alpha\nbeta");
    await controller.saveDictionaryDraft();
    expect(controller.getState().dictionarySaveStatus).toBe("session_only");
    expect(controller.getState().dictionaryHints).toEqual(["alpha", "beta"]);
  });

  it("guards close when unsent text exists", () => {
    const { controller } = setup();
    controller.open({
      sessions: SESSIONS,
      initialSessionIds: ["s1"],
      hints: [],
    });
    controller.editText("unsent draft");

    expect(controller.requestClose()).toBe("confirm_needed");
    expect(controller.getState().open).toBe(true);

    controller.forceClose();
    expect(controller.getState().open).toBe(false);
  });
});
