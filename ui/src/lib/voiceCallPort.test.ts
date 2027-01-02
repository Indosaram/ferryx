import { beforeEach, describe, expect, it, vi } from "vitest";

const tauriCore = vi.hoisted(() => ({ invoke: vi.fn() }));
vi.mock("@tauri-apps/api/core", () => ({ invoke: tauriCore.invoke }));

import { desktopVoicePort, remoteVoicePort, type VoiceFetch } from "./voiceCallPort";

beforeEach(() => {
  tauriCore.invoke.mockReset();
});

function transport(routes: Record<string, { status: number; body: unknown }>) {
  const calls: { path: string; init?: { method?: string; headers?: Record<string, string>; body?: string } }[] = [];
  const fetchLike: VoiceFetch = async (path, init) => {
    calls.push(init ? { path, init } : { path });
    const route = routes[path];
    if (!route) return { status: 404, body: JSON.stringify({ error: { code: "NOT_FOUND", message: "no route" } }) };
    return { status: route.status, body: JSON.stringify(route.body) };
  };
  return { fetchLike, calls };
}

const status = {
  available: true,
  reason: null,
  sttModel: "whisper-1",
  ttsModel: "gpt-4o-mini-tts",
  sttSource: "key",
  speakAvailable: true,
  speakReason: null,
  ttsVoice: "alloy",
  sampleRate: 24000,
  channels: 1,
  maxUtteranceMs: 60000,
  minSpeechMs: 250,
  silenceMs: 900,
};

describe("remoteVoicePort", () => {
  it("reads the same status the desktop call reads, over the gateway", async () => {
    const { fetchLike, calls } = transport({ "/api/v1/voice/status": { status: 200, body: status } });
    await expect(remoteVoicePort(fetchLike).status()).resolves.toEqual(status);
    expect(calls).toEqual([{ path: "/api/v1/voice/status" }]);
  });

  it("posts the recording and returns the transcript text", async () => {
    const { fetchLike, calls } = transport({ "/api/v1/voice/transcribe": { status: 200, body: { text: "  what is running?  " } } });
    await expect(remoteVoicePort(fetchLike).transcribe("UklGRg==")).resolves.toBe("  what is running?  ");
    expect(calls[0].init?.method).toBe("POST");
    expect(calls[0].init?.headers).toEqual({ "Content-Type": "application/json" });
    expect(JSON.parse(String(calls[0].init?.body))).toEqual({ wavBase64: "UklGRg==" });
  });

  it("posts the receipt and returns the playable clip", async () => {
    const spoken = { audioBase64: "AAAA", mimeType: "audio/wav", characters: 5, durationMs: 900 };
    const { fetchLike } = transport({ "/api/v1/voice/speak": { status: 200, body: spoken } });
    await expect(remoteVoicePort(fetchLike).speak("Done.")).resolves.toEqual(spoken);
  });

  it("surfaces the machine's own refusal message instead of a bare status", async () => {
    const { fetchLike } = transport({
      "/api/v1/voice/status": { status: 503, body: { error: { code: "VOICE_UNAVAILABLE", message: "Voice is switched off." } } },
    });
    await expect(remoteVoicePort(fetchLike).status()).rejects.toMatchObject({
      code: "VOICE_UNAVAILABLE",
      message: "Voice is switched off.",
    });
  });

  it("attaches typed codes to capture errors while keeping their messages", async () => {
    const { fetchLike } = transport({});
    const scope = globalThis as { AudioContext?: unknown; webkitAudioContext?: unknown };
    const origAudioContext = scope.AudioContext;
    const origWebkitAudioContext = scope.webkitAudioContext;
    const origMediaDevices = navigator.mediaDevices;
    const take = { sampleRate: 16000, minSpeechMs: 250, silenceMs: 700, maxUtteranceMs: 10000 };
    try {
      scope.AudioContext = undefined;
      scope.webkitAudioContext = undefined;
      await expect(remoteVoicePort(fetchLike).record(take)).rejects.toMatchObject({
        code: "VOICE_AUDIO_UNSUPPORTED",
        message: "This WebView has no audio capture support.",
      });

      scope.AudioContext = class FakeAudioContext {};
      Object.defineProperty(navigator, "mediaDevices", { value: undefined, configurable: true });
      await expect(remoteVoicePort(fetchLike).record(take)).rejects.toMatchObject({
        code: "VOICE_MIC_UNSUPPORTED",
        message: "This WebView has no microphone API.",
      });

      Object.defineProperty(navigator, "mediaDevices", {
        value: { getUserMedia: async () => { throw new Error("denied"); } },
        configurable: true,
      });
      await expect(remoteVoicePort(fetchLike).record(take)).rejects.toMatchObject({
        code: "VOICE_MIC_REFUSED",
        message: "The microphone was refused. Allow it in system settings, or type the request.",
      });

      // Cancelling while getUserMedia is pending must immediately stop late-resolving tracks
      // and never open an AudioContext.
      const stopTrack = vi.fn();
      const ctxCtorSpy = vi.fn();
      scope.AudioContext = class SpyAudioContext {
        constructor() {
          ctxCtorSpy();
        }
      };
      let resolveStream!: (stream: unknown) => void;
      Object.defineProperty(navigator, "mediaDevices", {
        value: {
          getUserMedia: () =>
            new Promise((resolve) => {
              resolveStream = resolve;
            }),
        },
        configurable: true,
      });
      const port = remoteVoicePort(fetchLike);
      const recordPromise = port.record(take);
      port.stopRecording();
      resolveStream({ getTracks: () => [{ stop: stopTrack }] });
      await expect(recordPromise).rejects.toMatchObject({ code: "NOTHING_RECORDED" });
      expect(stopTrack).toHaveBeenCalledOnce();
      expect(ctxCtorSpy).not.toHaveBeenCalled();
    } finally {
      scope.AudioContext = origAudioContext;
      scope.webkitAudioContext = origWebkitAudioContext;
      Object.defineProperty(navigator, "mediaDevices", { value: origMediaDevices, configurable: true });
    }
  });

  it("refuses a spoken reply that is not an object", async () => {
    const { fetchLike } = transport({ "/api/v1/voice/speak": { status: 200, body: null } });
    await expect(remoteVoicePort(fetchLike).speak("Done.")).rejects.toThrow(/not readable/);
  });

  it("forwards optional vocabulary and locale when transcribing over the gateway", async () => {
    const { fetchLike, calls } = transport({ "/api/v1/voice/transcribe": { status: 200, body: { text: "Ferryx" } } });
    await expect(
      remoteVoicePort(fetchLike).transcribe("UklGRg==", {
        vocabulary: ["Ferryx", "libghostty"],
        locale: "ko-KR",
      }),
    ).resolves.toBe("Ferryx");
    expect(JSON.parse(String(calls[0].init?.body))).toEqual({
      wavBase64: "UklGRg==",
      vocabulary: ["Ferryx", "libghostty"],
      locale: "ko-KR",
    });
  });

  it("omits empty vocabulary and absent locale from remote transcribe payload", async () => {
    const { fetchLike, calls } = transport({ "/api/v1/voice/transcribe": { status: 200, body: { text: "hi" } } });
    await expect(remoteVoicePort(fetchLike).transcribe("UklGRg==", { vocabulary: [] })).resolves.toBe("hi");
    expect(JSON.parse(String(calls[0].init?.body))).toEqual({ wavBase64: "UklGRg==" });
  });
});

describe("desktopVoicePort", () => {
  it("invokes cmd_voice_call_transcribe with wavBase64 alone when no options are passed", async () => {
    tauriCore.invoke.mockResolvedValueOnce({ text: "hello" });
    await expect(desktopVoicePort().transcribe("UklGRg==")).resolves.toBe("hello");
    expect(tauriCore.invoke).toHaveBeenCalledWith("cmd_voice_call_transcribe", { wavBase64: "UklGRg==" });
  });

  it("forwards optional vocabulary and locale to cmd_voice_call_transcribe", async () => {
    tauriCore.invoke.mockResolvedValueOnce({ text: "check Cargo.toml" });
    await expect(
      desktopVoicePort().transcribe("UklGRg==", {
        vocabulary: ["Cargo.toml", "VoiceSection"],
        locale: "en-US",
      }),
    ).resolves.toBe("check Cargo.toml");
    expect(tauriCore.invoke).toHaveBeenCalledWith("cmd_voice_call_transcribe", {
      wavBase64: "UklGRg==",
      vocabulary: ["Cargo.toml", "VoiceSection"],
      locale: "en-US",
    });
  });
});

