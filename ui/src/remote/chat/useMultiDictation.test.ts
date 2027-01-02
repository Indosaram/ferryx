import "@testing-library/jest-dom/vitest";
import { createElement as h } from "react";
import { act, cleanup, fireEvent, render, renderHook, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, onTestFinished, vi } from "vitest";

import { RemoteSessionRow, SWIPE_DICTATE_THRESHOLD_PX, classifySwipe } from "../RemoteSessionList";
import type { VoiceCallStatus } from "../../lib/voiceCall";
import { MultiTargetVoiceSheet } from "./MultiTargetVoiceSheet";
import { referenceChatRoute } from "./referenceTypes";
import {
  DICTIONARY_HINT_MAX_LENGTH,
  DICTIONARY_HINTS_MAX_ENTRIES,
  VOICE_DICTIONARY_HINTS_KEY,
  applyDictionaryHints,
  dictationRequestId,
  dictionaryPromptHint,
  dictionaryVocabulary,
  dispatchDictationToSessions,
  normalizeDictionaryHints,
  readDictionaryHints,
  retryDictationDispatch,
  selectDictationEngine,
  useMultiDictation,
  writeDictionaryHints,
  type DictationSubmit,
  type DictationSubmitRequest,
  type DictationSubmitResult,
  type HostSttOption,
} from "./useMultiDictation";
import { probeDictation } from "./referenceDictation";

afterEach(cleanup);

function memoryStorage(seed: Record<string, string> = {}) {
  const items = new Map(Object.entries(seed));
  return {
    items,
    getItem: (key: string) => items.get(key) ?? null,
    setItem: (key: string, value: string) => {
      items.set(key, value);
    },
    removeItem: (key: string) => {
      items.delete(key);
    },
  };
}

function deferred<T = void>() {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>((done) => {
    resolve = done;
  });
  return { promise, resolve };
}

type FakeRecognition = {
  onresult: ((event: unknown) => void) | null;
  onerror: ((event: unknown) => void) | null;
  onend: (() => void) | null;
  startCount: number;
};

function fakeSpeechWindow() {
  const instances: FakeRecognition[] = [];
  class Recognition implements FakeRecognition {
    continuous = false;
    interimResults = false;
    onresult: ((event: unknown) => void) | null = null;
    onerror: ((event: unknown) => void) | null = null;
    onend: (() => void) | null = null;
    startCount = 0;
    constructor() {
      instances.push(this);
    }
    start() {
      this.startCount += 1;
    }
    stop() {}
    abort() {}
  }
  return { win: { SpeechRecognition: Recognition }, instances };
}

const HOST_STATUS: VoiceCallStatus = {
  available: true,
  reason: null,
  sttSource: "key",
  speakAvailable: false,
  speakReason: null,
  sttModel: "whisper-1",
  ttsModel: null,
  ttsVoice: "",
  sampleRate: 16_000,
  channels: 1,
  maxUtteranceMs: 30_000,
  minSpeechMs: 200,
  silenceMs: 800,
};

const WAV = "UklGRiQAAABXQVZFZm10IBAAAAABAAEA";

function hostPort(transcript: string) {
  return {
    status: vi.fn(async () => HOST_STATUS),
    record: vi.fn(async () => WAV),
    stopRecording: vi.fn(),
    transcribe: vi.fn(async () => transcript),
  };
}

class TestPointerEvent extends MouseEvent {
  readonly pointerType: string;
  readonly pointerId: number;
  constructor(type: string, init: PointerEventInit = {}) {
    super(type, init);
    this.pointerType = init.pointerType ?? "touch";
    this.pointerId = init.pointerId ?? 1;
  }
}

function stubPointerEvents() {
  vi.stubGlobal("PointerEvent", TestPointerEvent);
  onTestFinished(() => {
    vi.unstubAllGlobals();
  });
}

function drag(row: HTMLElement, dx: number, dy: number) {
  fireEvent.pointerDown(row, { clientX: 10, clientY: 10, pointerId: 1, pointerType: "touch" });
  fireEvent.pointerMove(row, { clientX: 10 + dx, clientY: 10 + dy, pointerId: 1, pointerType: "touch" });
  fireEvent.pointerUp(row, { clientX: 10 + dx, clientY: 10 + dy, pointerId: 1, pointerType: "touch" });
}

describe("dictionary hints", () => {
  it("persists under ferryx.voice.dictionaryHints and caps entries at 100 of at most 64 characters", () => {
    expect(VOICE_DICTIONARY_HINTS_KEY).toBe("ferryx.voice.dictionaryHints");
    const storage = memoryStorage();
    const many = Array.from({ length: 140 }, (_, index) => `word${index}`);
    const tooLong = "x".repeat(DICTIONARY_HINT_MAX_LENGTH + 1);
    const written = writeDictionaryHints([tooLong, " Ferryx\u0007 ", "ferryx", ...many], storage);
    expect(written.saved).toBe(true);
    expect(written.hints).toHaveLength(DICTIONARY_HINTS_MAX_ENTRIES);
    expect(written.hints[0]).toBe("Ferryx");
    expect(written.hints).not.toContain(tooLong);
    expect(written.hints.filter((hint) => hint.toLowerCase() === "ferryx")).toHaveLength(1);
    expect([...storage.items.keys()]).toEqual(["ferryx.voice.dictionaryHints"]);
    expect(readDictionaryHints(storage)).toEqual(written.hints);
    expect(normalizeDictionaryHints("not a list")).toEqual([]);
  });

  it("reports an unsaved write without losing the normalized hints", () => {
    const refusing = {
      getItem: () => null,
      setItem: () => {
        throw new Error("quota");
      },
    };
    expect(writeDictionaryHints(["Ferryx"], refusing)).toEqual({ hints: ["Ferryx"], saved: false });
  });

  it("corrects whole words only, longest entry first, without re-matching a replacement", () => {
    const hints = ["Ferryx", "fairy x => Ferryx", "omo => OMO", "git hub => GitHub"];
    expect(applyDictionaryHints("open ferryx and ferryxes", hints)).toBe("open Ferryx and ferryxes");
    expect(applyDictionaryHints("launch fairy   x on git hub", hints)).toBe("launch Ferryx on GitHub");
    expect(applyDictionaryHints("ask omo, not omok", hints)).toBe("ask OMO, not omok");
    expect(applyDictionaryHints("nothing here", [])).toBe("nothing here");
  });

  it("turns the hints into a vocabulary and a prompt line for host transcription", () => {
    const hints = ["fairy x => Ferryx", "Ferryx", "Codemagic"];
    expect(dictionaryVocabulary(hints)).toEqual(["Ferryx", "Codemagic"]);
    expect(dictionaryPromptHint(hints)).toBe("Vocabulary: Ferryx, Codemagic.");
    expect(dictionaryPromptHint([])).toBe("");
  });
});

describe("engine selection and host transcription", () => {
  it("surfaces a typed unsupported error without throwing when Web Speech is missing and host STT is off", () => {
    const port = hostPort("unused");
    const { result } = renderHook(() =>
      useMultiDictation({
        fence: "pane-a",
        speechWindow: {},
        hostStt: { port, enabled: false },
        storage: memoryStorage(),
        onPartial: vi.fn(),
        onFinal: vi.fn(),
      }),
    );
    expect(result.current.available).toBe(false);
    expect(result.current.engine).toBeNull();
    expect(() => act(() => result.current.start())).not.toThrow();
    expect(result.current.error?.code).toBe("unsupported");
    expect(result.current.dictating).toBe(false);
    expect(port.status).not.toHaveBeenCalled();
  });

  it("prefers host STT once the person turns it on, else the browser engine", () => {
    const speech = probeDictation(fakeSpeechWindow().win);
    const port = hostPort("");
    expect(selectDictationEngine(speech, { port, enabled: true })).toBe("host");
    expect(selectDictationEngine(speech, { port, enabled: false })).toBe("browser");
    expect(selectDictationEngine(probeDictation({}), null)).toBeNull();
  });

  it("routes a take through the voice port and applies the dictionary hints, keeping audio out of storage", async () => {
    const storage = memoryStorage({ [VOICE_DICTIONARY_HINTS_KEY]: JSON.stringify(["Ferryx"]) });
    const port = hostPort("deploy ferryx now");
    const finalSeen = deferred<string>();
    const { result } = renderHook(() =>
      useMultiDictation({
        fence: "pane-a",
        speechWindow: {},
        hostStt: { port, enabled: true },
        storage,
        onPartial: vi.fn(),
        onFinal: (text) => finalSeen.resolve(text),
      }),
    );
    expect(result.current.engine).toBe("host");
    let transcript = "";
    await act(async () => {
      result.current.start();
      transcript = await finalSeen.promise;
    });
    expect(transcript).toBe("deploy Ferryx now");
    expect(port.record).toHaveBeenCalledWith(HOST_STATUS);
    expect(port.transcribe).toHaveBeenCalledWith(WAV);
    for (const value of storage.items.values()) expect(value).not.toContain(WAV);
    for (let index = 0; index < window.localStorage.length; index += 1) {
      const key = window.localStorage.key(index);
      expect(key ? window.localStorage.getItem(key) : "").not.toContain(WAV);
    }
  });

  it("hands the vocabulary to a host transcriber that accepts it", async () => {
    const storage = memoryStorage({ [VOICE_DICTIONARY_HINTS_KEY]: JSON.stringify(["fairy x => Ferryx"]) });
    const port = hostPort("unused");
    const transcribe = vi.fn(async () => "fairy x ready");
    const hostStt: HostSttOption = { port, enabled: true, transcribe };
    const finalSeen = deferred<string>();
    const { result } = renderHook(() =>
      useMultiDictation({ fence: "pane-a", speechWindow: {}, hostStt, storage, onPartial: vi.fn(), onFinal: finalSeen.resolve }),
    );
    let transcript = "";
    await act(async () => {
      result.current.start();
      transcript = await finalSeen.promise;
    });
    expect(transcribe).toHaveBeenCalledWith(WAV, ["Ferryx"]);
    expect(port.transcribe).not.toHaveBeenCalled();
    expect(transcript).toBe("Ferryx ready");
  });

  it("drops a host transcript that lands after the fence changed", async () => {
    const port = hostPort("late words");
    const transcribed = deferred<string>();
    port.transcribe.mockImplementation(() => transcribed.promise);
    const onFinal = vi.fn();
    const settledAfterFenceChange = deferred();
    let fenceChanged = false;
    const { result, rerender } = renderHook(
      ({ fence }: { fence: string }) =>
        useMultiDictation({
          fence,
          speechWindow: {},
          hostStt: { port, enabled: true },
          storage: memoryStorage(),
          onPartial: vi.fn(),
          onFinal,
          onSettled: () => {
            if (fenceChanged) settledAfterFenceChange.resolve();
          },
        }),
      { initialProps: { fence: "pane-a" } },
    );
    act(() => result.current.start());
    await act(async () => {
      await vi.waitFor(() => expect(port.transcribe).toHaveBeenCalled());
    });
    fenceChanged = true;
    rerender({ fence: "pane-b" });
    await act(async () => {
      await settledAfterFenceChange.promise;
      transcribed.resolve("late words");
      await transcribed.promise;
    });
    expect(port.stopRecording).toHaveBeenCalled();
    expect(onFinal).not.toHaveBeenCalled();
  });

  it("corrects Web Speech transcripts with the hints", () => {
    const { win, instances } = fakeSpeechWindow();
    const storage = memoryStorage({ [VOICE_DICTIONARY_HINTS_KEY]: JSON.stringify(["Ferryx"]) });
    const onFinal = vi.fn();
    const { result } = renderHook(() =>
      useMultiDictation({ fence: "pane-a", speechWindow: win, storage, onPartial: vi.fn(), onFinal }),
    );
    act(() => result.current.start());
    const engine = instances.at(-1);
    expect(engine?.startCount).toBe(1);
    act(() => engine?.onresult?.({ resultIndex: 0, results: [{ isFinal: true, 0: { transcript: "open ferryx" }, length: 1 }] }));
    expect(onFinal).toHaveBeenCalledWith("open Ferryx", "pane-a");
  });
});

describe("multi-target dispatch", () => {
  const outcomesBySession: Record<string, () => Promise<DictationSubmitResult>> = {
    "s-sent": async () => ({ ok: true }),
    "s-queued": async () => ({ ok: false, code: "AGENT_BUSY", message: "busy" }),
    "s-failed": async () => ({ ok: false, code: "SESSION_NOT_FOUND", message: "gone" }),
    "s-unknown": async () => {
      throw new Error("socket closed mid-write");
    },
  };

  it("submits every target through the reference-chat route and retries only the pre-write failure", async () => {
    const requests: DictationSubmitRequest[] = [];
    const submit: DictationSubmit = (request) => {
      requests.push(request);
      return outcomesBySession[request.payload.sessionId]!();
    };
    const sessionIds = ["s-sent", "s-queued", "s-failed", "s-unknown"];
    const result = await dispatchDictationToSessions({ batchId: "b1", text: " ship it ", sessionIds, mode: "afterTurn", submit });

    expect(requests.map((request) => request.path)).toEqual(sessionIds.map((id) => referenceChatRoute(id, "submit")));
    expect(requests.map((request) => request.payload.requestId)).toEqual(sessionIds.map((id) => dictationRequestId("b1", id)));
    expect(new Set(requests.map((request) => request.payload.requestId)).size).toBe(4);
    expect(requests.every((request) => request.payload.text === "ship it" && request.payload.mode === "afterTurn")).toBe(true);
    expect(Object.fromEntries(result.outcomes.map((outcome) => [outcome.sessionId, outcome.state.state]))).toEqual({
      "s-sent": "sent",
      "s-queued": "queued",
      "s-failed": "failed",
      "s-unknown": "unknown",
    });
    expect(result.retryableSessionIds).toEqual(["s-failed"]);

    requests.length = 0;
    const retried = await retryDictationDispatch(result, async (request) => {
      requests.push(request);
      return { ok: true };
    });
    expect(requests).toHaveLength(1);
    expect(requests[0]?.payload).toMatchObject({ sessionId: "s-failed", requestId: dictationRequestId("b1", "s-failed"), text: "ship it" });
    expect(retried.retryableSessionIds).toEqual([]);
    expect(retried.outcomes.find((outcome) => outcome.sessionId === "s-unknown")?.state).toMatchObject({ state: "unknown", held: true });
    expect(retried.outcomes.find((outcome) => outcome.sessionId === "s-failed")?.state.state).toBe("sent");
  });

  it("sends nothing for empty text or no target", async () => {
    const submit = vi.fn<DictationSubmit>();
    const empty = await dispatchDictationToSessions({ batchId: "b2", text: "  ", sessionIds: ["s1"], mode: "interrupt", submit });
    const none = await dispatchDictationToSessions({ batchId: "b3", text: "hi", sessionIds: [], mode: "interrupt", submit });
    expect(submit).not.toHaveBeenCalled();
    expect(empty.outcomes).toEqual([]);
    expect(none.retryableSessionIds).toEqual([]);
  });
});

describe("swipe-to-dictate session rows", () => {
  it("classifies a vertical drag as a scroll and a rightward drag past 64 px as dictation", () => {
    expect(classifySwipe(SWIPE_DICTATE_THRESHOLD_PX, 0)).toBe("dictate");
    expect(classifySwipe(SWIPE_DICTATE_THRESHOLD_PX - 1, 0)).toBe("pending");
    expect(classifySwipe(70, 90)).toBe("scroll");
    expect(classifySwipe(-80, 0)).toBe("pending");
  });

  it("dictates to the swiped row's session once the swipe passes 64 px", () => {
    stubPointerEvents();
    const onDictate = vi.fn();
    const onSelect = vi.fn();
    render(h(RemoteSessionRow, { sessionId: "s1", title: "API server", onDictate, onSelect }));
    const row = screen.getByTestId("remote-session-row-s1");
    drag(row, 70, 4);
    expect(onDictate).toHaveBeenCalledTimes(1);
    fireEvent.click(screen.getByRole("button", { name: "API server" }));
    expect(onSelect).not.toHaveBeenCalled();
  });

  it("does not dictate when the drag is a vertical scroll", () => {
    stubPointerEvents();
    const onDictate = vi.fn();
    render(h(RemoteSessionRow, { sessionId: "s1", title: "API server", onDictate }));
    drag(screen.getByTestId("remote-session-row-s1"), 70, 90);
    expect(onDictate).not.toHaveBeenCalled();
  });

  it("offers the same dictation as an explicit row action", () => {
    const onDictate = vi.fn();
    render(h(RemoteSessionRow, { sessionId: "s1", title: "API server", onDictate }));
    fireEvent.click(screen.getByRole("button", { name: "Dictate to API server" }));
    expect(onDictate).toHaveBeenCalledTimes(1);
  });

  it("mounts the session preview line and suppresses one that echoes the title", () => {
    const { rerender } = render(
      h(RemoteSessionRow, { sessionId: "s1", title: "Fix login", activity: { lastAction: "  fix   LOGIN " }, onDictate: vi.fn() }),
    );
    expect(screen.queryByTestId("session-preview-line")).not.toBeInTheDocument();
    rerender(h(RemoteSessionRow, { sessionId: "s1", title: "Fix login", activity: { lastAction: "Running tests" }, onDictate: vi.fn() }));
    expect(screen.getByTestId("session-preview-line")).toHaveTextContent("Running tests");
  });
});

describe("MultiTargetVoiceSheet", () => {
  it("starts dictation pre-targeted at the swiped session and retries only the failed target", async () => {
    const { win, instances } = fakeSpeechWindow();
    const submit = vi.fn<DictationSubmit>(async (request) =>
      request.payload.sessionId === "s1" ? { ok: true } : { ok: false, code: "SESSION_NOT_FOUND", message: "gone" },
    );
    render(
      h(MultiTargetVoiceSheet, {
        open: true,
        onOpenChange: vi.fn(),
        sessions: [
          { sessionId: "s1", label: "API" },
          { sessionId: "s2", label: "Web" },
        ],
        initialSessionIds: ["s1"],
        submit,
        autoStart: true,
        speechWindow: win,
        storage: memoryStorage(),
        newBatchId: () => "batch-1",
      }),
    );
    expect(instances.at(-1)?.startCount).toBe(1);
    expect(screen.getByTestId("voice-target-s1")).toHaveAttribute("aria-pressed", "true");
    expect(screen.getByTestId("voice-target-s2")).toHaveAttribute("aria-pressed", "false");
    expect(screen.getByTestId("voice-sheet-mic")).toHaveAttribute("aria-pressed", "true");

    act(() => instances.at(-1)?.onresult?.({ resultIndex: 0, results: [{ isFinal: true, 0: { transcript: "ship it" }, length: 1 }] }));
    expect(screen.getByTestId("voice-sheet-transcript")).toHaveValue("ship it");

    fireEvent.click(screen.getByTestId("voice-target-s2"));
    fireEvent.click(screen.getByTestId("voice-send-mode-nextWake"));
    fireEvent.click(screen.getByTestId("voice-sheet-send"));
    const retry = await screen.findByTestId("voice-sheet-retry");
    expect(retry).toHaveTextContent("Retry failed (1)");
    expect(submit.mock.calls.map(([request]) => request.payload.mode)).toEqual(["nextWake", "nextWake"]);
    expect(screen.getByTestId("voice-outcome-s1")).toHaveAttribute("data-state", "sent");
    expect(screen.getByTestId("voice-outcome-s2")).toHaveAttribute("data-state", "failed");

    submit.mockClear();
    submit.mockImplementation(async () => ({ ok: true }));
    fireEvent.click(retry);
    await vi.waitFor(() => expect(submit).toHaveBeenCalledTimes(1));
    expect(submit.mock.calls[0]?.[0].payload).toMatchObject({ sessionId: "s2", requestId: dictationRequestId("batch-1", "s2") });
    await vi.waitFor(() => expect(screen.queryByTestId("voice-sheet-retry")).not.toBeInTheDocument());
    expect(screen.getByTestId("voice-outcome-s2")).toHaveAttribute("data-state", "sent");
  });

  it("locks Send after a mixed outcome so only the failed target is retried under its original request id", async () => {
    const submit = vi.fn<DictationSubmit>(async (request) => {
      if (request.payload.sessionId === "s3") throw new Error("socket closed mid-write");
      return request.payload.sessionId === "s1" ? { ok: true } : { ok: false, code: "SESSION_NOT_FOUND", message: "gone" };
    });
    let batches = 0;
    render(
      h(MultiTargetVoiceSheet, {
        open: true,
        onOpenChange: vi.fn(),
        sessions: [
          { sessionId: "s1", label: "API" },
          { sessionId: "s2", label: "Web" },
          { sessionId: "s3", label: "Docs" },
        ],
        initialSessionIds: ["s1", "s2", "s3"],
        submit,
        speechWindow: fakeSpeechWindow().win,
        storage: memoryStorage(),
        newBatchId: () => `batch-${++batches}`,
      }),
    );
    fireEvent.change(screen.getByTestId("voice-sheet-transcript"), { target: { value: "ship it" } });
    fireEvent.click(screen.getByTestId("voice-sheet-send"));
    const retry = await screen.findByTestId("voice-sheet-retry");
    expect(screen.getByTestId("voice-outcome-s1")).toHaveAttribute("data-state", "sent");
    expect(screen.getByTestId("voice-outcome-s2")).toHaveAttribute("data-state", "failed");
    expect(screen.getByTestId("voice-outcome-s3")).toHaveAttribute("data-state", "unknown");
    expect(screen.getByTestId("voice-sheet-transcript")).toHaveValue("ship it");

    submit.mockClear();
    const send = screen.getByTestId("voice-sheet-send");
    expect(send).toBeDisabled();
    fireEvent.click(send);
    fireEvent.change(screen.getByTestId("voice-sheet-transcript"), { target: { value: "ship it " } });
    expect(screen.getByTestId("voice-sheet-send")).toBeDisabled();
    fireEvent.click(screen.getByTestId("voice-sheet-send"));
    expect(submit).not.toHaveBeenCalled();

    expect(retry).toHaveTextContent("Retry failed (1)");
    submit.mockImplementation(async () => ({ ok: true }));
    fireEvent.click(retry);
    await vi.waitFor(() => expect(submit).toHaveBeenCalledTimes(1));
    expect(submit.mock.calls[0]?.[0].payload).toMatchObject({ sessionId: "s2", requestId: dictationRequestId("batch-1", "s2") });
    await vi.waitFor(() => expect(screen.queryByTestId("voice-sheet-retry")).not.toBeInTheDocument());
    expect(screen.getByTestId("voice-sheet-send")).toBeDisabled();

    fireEvent.click(screen.getByRole("button", { name: "New message (clear results)" }));
    expect(screen.queryByTestId("voice-sheet-outcomes")).not.toBeInTheDocument();
    expect(screen.getByTestId("voice-sheet-transcript")).toHaveValue("");
    expect(submit).toHaveBeenCalledTimes(1);
  });

  it("shows a plain sentence for browser dictation errors and keeps raw detail behind Details", () => {
    const { win, instances } = fakeSpeechWindow();
    render(
      h(MultiTargetVoiceSheet, {
        open: true,
        onOpenChange: vi.fn(),
        sessions: [{ sessionId: "s1", label: "API" }],
        initialSessionIds: ["s1"],
        submit: vi.fn<DictationSubmit>(async () => ({ ok: true })),
        autoStart: true,
        speechWindow: win,
        storage: memoryStorage(),
      }),
    );
    act(() => instances.at(-1)?.onerror?.({ error: "audio-capture", message: "raw hardware fault" }));
    const alert = screen.getByTestId("voice-sheet-error");
    expect(alert).toHaveTextContent("Dictation didn't work. Try again.");
    expect(screen.getByTestId("error-detail")).toHaveTextContent("raw hardware fault");
  });
});
