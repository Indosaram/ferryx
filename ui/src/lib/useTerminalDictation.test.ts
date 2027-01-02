import { act, renderHook, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { writeDictionaryHints } from "../remote/chat/useMultiDictation";
import type { VoiceCallPort, VoiceCallStatus } from "./voiceCall";
import {
  sanitizeTerminalDictationText,
  useTerminalDictation,
} from "./useTerminalDictation";

function readyStatus(overrides: Partial<VoiceCallStatus> = {}): VoiceCallStatus {
  return {
    available: true,
    reason: null,
    sttSource: "apple_speech",
    speakAvailable: false,
    speakReason: null,
    sttModel: "apple-speech",
    ttsModel: null,
    ttsVoice: "alloy",
    sampleRate: 16_000,
    channels: 1,
    maxUtteranceMs: 30_000,
    minSpeechMs: 400,
    silenceMs: 700,
    ...overrides,
  };
}

function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (reason?: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

function makePort(overrides: Partial<VoiceCallPort> = {}): VoiceCallPort {
  return {
    status: vi.fn(async () => readyStatus()),
    record: vi.fn(async () => "UklGRg=="),
    stopRecording: vi.fn(),
    transcribe: vi.fn(async () => "git status"),
    speak: vi.fn(async () => ({
      audioBase64: "",
      mimeType: "audio/wav",
      characters: 0,
      durationMs: 0,
    })),
    play: vi.fn(async () => undefined),
    stopPlayback: vi.fn(),
    ...overrides,
  };
}

afterEach(() => {
  window.localStorage.clear();
});

describe("sanitizeTerminalDictationText", () => {
  it("replaces CRLF, CR, and LF with spaces and trims trailing newlines so commands never auto-run", () => {
    expect(sanitizeTerminalDictationText("git status\n")).toBe("git status");
    expect(sanitizeTerminalDictationText("rm -rf /tmp/a\r\necho done\r")).toBe(
      "rm -rf /tmp/a echo done",
    );
    expect(sanitizeTerminalDictationText("line1\nline2\r\nline3\n\n")).toBe(
      "line1 line2 line3",
    );
    expect(sanitizeTerminalDictationText("   \r\n\n  ")).toBe("");
  });

  it("strips bracketed-paste breakouts (7-bit & 8-bit C1), ANSI CSI/OSC, C0 controls, and Unicode separators", () => {
    expect(sanitizeTerminalDictationText("ls\u001b[201~; rm -rf /\u001b[200~")).toBe("ls; rm -rf /");
    expect(sanitizeTerminalDictationText("echo ok\u009b201~whoami")).toBe("echo okwhoami");
    expect(sanitizeTerminalDictationText("a\u001b[31mred\u001b[0m\u001b]0;title\u0007b")).toBe("aredb");
    expect(sanitizeTerminalDictationText("one\ttwo\u000bthree\u000cfour\u0085five\u2028six\u2029seven")).toBe(
      "one two three four five six seven",
    );
    expect(sanitizeTerminalDictationText("safe\u0018\u0007\u202etext")).toBe("safetext");
  });

  it("applies stored dictionary hints before stripping newlines", () => {
    writeDictionaryHints(["ferry x => Ferryx", "lib ghosty => libghostty"]);
    expect(
      sanitizeTerminalDictationText("check ferry x and lib ghosty\n"),
    ).toBe("check Ferryx and libghostty");
  });
});

describe("useTerminalDictation", () => {
  it("records, stops on second toggle, transcribes with vocabulary, sanitizes newlines, and inserts", async () => {
    const rec = deferred<string>();
    const tx = deferred<string>();
    const stopRecording = vi.fn(() => {
      rec.resolve("WAV_BASE64");
    });
    const port = makePort({
      record: vi.fn(() => rec.promise),
      stopRecording,
      transcribe: vi.fn(() => tx.promise),
    });
    const onInsert = vi.fn();

    const { result } = renderHook(() =>
      useTerminalDictation({ port, onInsert }),
    );
    expect(result.current.phase).toBe("idle");

    act(() => {
      result.current.toggle({
        sessionId: "be-1",
        vocabulary: ["ferryx", "main", "ferryx"],
      });
    });

    await waitFor(() => expect(result.current.phase).toBe("recording"));
    expect(result.current.targetSessionId).toBe("be-1");

    act(() => {
      result.current.toggle({ sessionId: "be-1" });
    });
    expect(stopRecording).toHaveBeenCalledTimes(1);

    await waitFor(() => expect(result.current.phase).toBe("transcribing"));
    expect(port.transcribe).toHaveBeenCalledWith("WAV_BASE64", {
      vocabulary: ["ferryx", "main"],
    });

    await act(async () => {
      tx.resolve("cargo test\r\ngit diff\n");
    });

    await waitFor(() => expect(result.current.phase).toBe("idle"));
    expect(result.current.targetSessionId).toBeNull();
    expect(onInsert).toHaveBeenCalledWith("be-1", "cargo test git diff");
  });

  it("cancels recording via cancel() or Escape and drops captured audio without transcribing", async () => {
    const rec = deferred<string>();
    const stopRecording = vi.fn(() => {
      rec.resolve("DROPPED_WAV");
    });
    const port = makePort({
      record: vi.fn(() => rec.promise),
      stopRecording,
    });
    const onInsert = vi.fn();

    const { result } = renderHook(() =>
      useTerminalDictation({ port, onInsert }),
    );

    act(() => {
      result.current.toggle({ sessionId: "be-2" });
    });
    await waitFor(() => expect(result.current.phase).toBe("recording"));

    act(() => {
      window.dispatchEvent(
        new KeyboardEvent("keydown", {
          key: "Escape",
          bubbles: true,
          cancelable: true,
        }),
      );
    });

    expect(result.current.phase).toBe("idle");
    expect(result.current.targetSessionId).toBeNull();
    expect(stopRecording).toHaveBeenCalledTimes(1);
    await Promise.resolve();
    expect(port.transcribe).not.toHaveBeenCalled();
    expect(onInsert).not.toHaveBeenCalled();
  });

  it("ignores nothing-recorded errors triggered by cancelling a take", async () => {
    const rec = deferred<string>();
    const stopRecording = vi.fn(() => {
      rec.reject(new Error("nothing-recorded"));
    });
    const port = makePort({
      record: vi.fn(() => rec.promise),
      stopRecording,
    });
    const onInsert = vi.fn();

    const { result } = renderHook(() =>
      useTerminalDictation({ port, onInsert }),
    );

    act(() => {
      result.current.toggle({ sessionId: "be-3" });
    });
    await waitFor(() => expect(result.current.phase).toBe("recording"));

    act(() => {
      result.current.cancel();
    });

    await Promise.resolve();
    expect(result.current.phase).toBe("idle");
    expect(result.current.error).toBeNull();
    expect(onInsert).not.toHaveBeenCalled();
  });

  it("reports unavailable voice status via error state and onUnavailable callback", async () => {
    const port = makePort({
      status: vi.fn(async () =>
        readyStatus({
          available: false,
          reason: "Install whisper-cli or configure an API key.",
          sttSource: null,
        }),
      ),
    });
    const onInsert = vi.fn();
    const onUnavailable = vi.fn();

    const { result } = renderHook(() =>
      useTerminalDictation({ port, onInsert, onUnavailable }),
    );

    act(() => {
      result.current.toggle({ sessionId: "be-4" });
    });

    await waitFor(() => expect(result.current.phase).toBe("error"));
    expect(result.current.error).toBe(
      "Install whisper-cli or configure an API key.",
    );
    expect(onUnavailable).toHaveBeenCalledWith(
      "Install whisper-cli or configure an API key.",
    );
    expect(port.record).not.toHaveBeenCalled();

    act(() => {
      result.current.dismissError();
    });
    expect(result.current.phase).toBe("idle");
    expect(result.current.error).toBeNull();
  });

  it("applies stored dictionary hints to transcribed text and forwards their canonical words as vocabulary", async () => {
    writeDictionaryHints(["ferry x => Ferryx", "work tree => worktree"]);
    const port = makePort({
      transcribe: vi.fn(async () => "open ferry x work tree\n"),
    });
    const onInsert = vi.fn();

    const { result } = renderHook(() =>
      useTerminalDictation({ port, onInsert }),
    );

    act(() => {
      result.current.toggle({
        sessionId: "be-5",
        vocabulary: ["main"],
      });
    });

    await waitFor(() => expect(onInsert).toHaveBeenCalledTimes(1));
    expect(port.transcribe).toHaveBeenCalledWith("UklGRg==", {
      vocabulary: ["Ferryx", "worktree", "main"],
    });
    expect(onInsert).toHaveBeenCalledWith("be-5", "open Ferryx worktree");
  });

  it("recovers from a transcription error on the next toggle", async () => {
    const transcribe = vi
      .fn<VoiceCallPort["transcribe"]>()
      .mockRejectedValueOnce(new Error("STT backend timed out"))
      .mockResolvedValueOnce("echo recovered");
    const port = makePort({ transcribe });
    const onInsert = vi.fn();

    const { result } = renderHook(() =>
      useTerminalDictation({ port, onInsert }),
    );

    act(() => {
      result.current.toggle({ sessionId: "be-6" });
    });

    await waitFor(() => expect(result.current.phase).toBe("error"));
    expect(result.current.error).toBe("STT backend timed out");

    act(() => {
      result.current.toggle({ sessionId: "be-6" });
    });

    await waitFor(() => expect(onInsert).toHaveBeenCalledWith("be-6", "echo recovered"));
    expect(result.current.phase).toBe("idle");
    expect(result.current.error).toBeNull();
  });

  it("stops recording and discards late results on unmount", async () => {
    const rec = deferred<string>();
    const stopRecording = vi.fn();
    const port = makePort({
      record: vi.fn(() => rec.promise),
      stopRecording,
    });
    const onInsert = vi.fn();

    const { result, unmount } = renderHook(() =>
      useTerminalDictation({ port, onInsert }),
    );

    act(() => {
      result.current.toggle({ sessionId: "be-7" });
    });
    await waitFor(() => expect(result.current.phase).toBe("recording"));

    unmount();
    expect(stopRecording).toHaveBeenCalled();

    rec.resolve("LATE_WAV");
    await Promise.resolve();
    expect(port.transcribe).not.toHaveBeenCalled();
    expect(onInsert).not.toHaveBeenCalled();
  });
});
