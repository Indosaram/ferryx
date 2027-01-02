import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import type {
  LiveVoiceAudioChannel,
  LiveVoiceCapabilities,
  LiveVoiceChannelCallbacks,
  LiveVoicePort,
  LiveVoiceSessionStartResponse,
} from "../../lib/liveVoiceClient";
import { VoiceConversationButton } from "./VoiceConversationButton";
import type { VoiceCallPort, VoiceCallStatus } from "../../lib/voiceCall";

afterEach(cleanup);

const status: VoiceCallStatus = {
  available: true,
  reason: null,
  sttModel: "whisper-1",
  ttsModel: "tts-1",
  sttSource: "key",
  speakAvailable: true,
  speakReason: null,
  ttsVoice: "alloy",
  sampleRate: 16000,
  channels: 1,
  maxUtteranceMs: 30000,
  minSpeechMs: 400,
  silenceMs: 700,
};

function port(overrides: Partial<VoiceCallPort> = {}): VoiceCallPort {
  return {
    status: async () => status,
    record: async () => "WAV",
    transcribe: async () => "what is running",
    speak: async (text) => ({ audioBase64: "AUDIO", mimeType: "audio/wav", characters: text.length, durationMs: 100 }),
    play: async () => undefined,
    stopRecording: () => undefined,
    stopPlayback: () => undefined,
    ...overrides,
  };
}

describe("VoiceConversationButton", () => {
  it("records one sentence, sends it, and speaks the reply the surface gave", async () => {
    const send = vi.fn(() => "Two goals are running.");
    const play = vi.fn(async () => undefined);
    const onTurn = vi.fn();

    render(<VoiceConversationButton port={port({ play })} status={status} host={{ send }} onTurn={onTurn} />);
    await act(async () => {
      fireEvent.click(screen.getByTestId("voice-conversation-button"));
    });

    await waitFor(() => expect(onTurn).toHaveBeenCalledOnce());
    expect(send).toHaveBeenCalledWith("what is running");
    expect(play).toHaveBeenCalledOnce();
    expect(onTurn.mock.calls[0]?.[0]).toMatchObject({ transcript: "what is running", reply: "Two goals are running." });
  });

  it("says why voice is off instead of pretending it listened", () => {
    const send = vi.fn();
    render(
      <VoiceConversationButton
        port={port()}
        status={{ ...status, available: false, reason: "No speech provider is configured." }}
        host={{ send }}
      />,
    );

    const button = screen.getByTestId<HTMLButtonElement>("voice-conversation-button");
    expect(button.disabled).toBe(true);
    expect(button.getAttribute("title")).toBe("Voice isn't configured on that computer.");
    expect(send).not.toHaveBeenCalled();
  });

  it("shows a failed turn without losing the surface", async () => {
    render(<VoiceConversationButton port={port({ record: async () => "" })} status={status} host={{ send: vi.fn() }} />);
    await act(async () => {
      fireEvent.click(screen.getByTestId("voice-conversation-button"));
    });

    await waitFor(() => expect(screen.getByTestId("voice-conversation-error")).toBeTruthy());
    expect(screen.getByTestId("voice-conversation-error").textContent).toBe("Nothing was recorded.");
  });

  it("loops turns hands-free when continuous is enabled and stops cleanly on click", async () => {
    let recordCount = 0;
    let releaseThird: (() => void) | null = null;
    const stopRecording = vi.fn(() => {
      releaseThird?.();
    });
    const send = vi.fn((text: string) => `Reply to ${text}`);
    const onTurn = vi.fn();

    render(
      <VoiceConversationButton
        continuous
        port={port({
          record: async () => {
            recordCount += 1;
            if (recordCount <= 2) return `WAV-${recordCount}`;
            return new Promise<string>((resolve) => {
              releaseThird = () => resolve("");
            });
          },
          transcribe: async (wav) => `turn ${wav}`,
          stopRecording,
        })}
        status={status}
        host={{ send }}
        onTurn={onTurn}
      />,
    );

    await act(async () => {
      fireEvent.click(screen.getByTestId("voice-conversation-button"));
    });

    await waitFor(() => expect(onTurn).toHaveBeenCalledTimes(2));
    expect(send).toHaveBeenNthCalledWith(1, "turn WAV-1");
    expect(send).toHaveBeenNthCalledWith(2, "turn WAV-2");

    await act(async () => {
      fireEvent.click(screen.getByTestId("voice-conversation-button"));
    });
    expect(stopRecording).toHaveBeenCalled();
    await waitFor(() =>
      expect(screen.getByTestId("voice-conversation-button")).toHaveAttribute("aria-pressed", "false"),
    );
  });

  it("supports Live Voice V2 mode directly from the chat composer and toggles cleanly", async () => {
    let callbacks: LiveVoiceChannelCallbacks | null = null;
    const channel: LiveVoiceAudioChannel = {
      sendTypedText: vi.fn(async () => true),
      bargeIn: vi.fn(async () => undefined),
      cutPlayback: vi.fn(),
      setMuted: vi.fn(async () => undefined),
      close: vi.fn(async () => undefined),
    };
    const livePort: LiveVoicePort = {
      capabilities: vi.fn(async (): Promise<LiveVoiceCapabilities> => ({
        available: true,
        defaultProvider: "openai",
        providers: [],
        settings: { provider: "auto", voice: null, model: null },
      })),
      startSession: vi.fn(async (): Promise<LiveVoiceSessionStartResponse> => ({
        sessionId: "chat-live-1",
        provider: "openai",
        transport: "pcm_ws",
        model: "gpt-realtime",
        voice: "marin",
        sampleRateInHz: 16_000,
        sampleRateOutHz: 24_000,
        threadId: "thread-9",
        pendingDecisionCount: 0,
      })),
      stopSession: vi.fn(async () => undefined),
      openAudioChannel: vi.fn(async (_session, cb) => {
        callbacks = cb;
        return channel;
      }),
    };
    const onTurn = vi.fn();
    const onLiveEvent = vi.fn();

    render(
      <VoiceConversationButton
        port={port()}
        livePort={livePort}
        threadId="thread-9"
        status={status}
        host={{ send: vi.fn() }}
        onTurn={onTurn}
        onLiveEvent={onLiveEvent}
      />,
    );

    await act(async () => undefined);

    await act(async () => {
      fireEvent.click(screen.getByTestId("voice-conversation-button"));
    });

    await waitFor(() => expect(screen.getByTestId("voice-conversation-live-status")).toBeTruthy());
    expect(livePort.startSession).toHaveBeenCalledWith({ includePendingDecisions: true, threadId: "thread-9" });
    expect(screen.getByTestId("voice-conversation-live-status").textContent).toContain("GPT Live");

    act(() => {
      callbacks?.onEvent({ type: "caption_done", role: "user", itemId: "u-1", text: "Check CI" });
      callbacks?.onEvent({ type: "caption_done", role: "assistant", itemId: "a-1", text: "CI is green." });
    });
    expect(onLiveEvent).toHaveBeenCalledTimes(2);
    expect(onTurn).toHaveBeenCalledWith({ transcript: "Check CI", reply: "CI is green.", audio: null });

    await act(async () => {
      fireEvent.click(screen.getByTestId("voice-conversation-button"));
    });
    await waitFor(() => expect(screen.queryByTestId("voice-conversation-live-status")).toBeNull());
    expect(channel.close).toHaveBeenCalledWith("client_stop");
    expect(livePort.stopSession).toHaveBeenCalledWith("chat-live-1");
  });

  it("shows the reconnecting spinner instead of an error when live voice drops mid-call", async () => {
    let callbacks: LiveVoiceChannelCallbacks | null = null;
    const channel: LiveVoiceAudioChannel = {
      sendTypedText: vi.fn(async () => true),
      bargeIn: vi.fn(async () => undefined),
      cutPlayback: vi.fn(),
      setMuted: vi.fn(async () => undefined),
      close: vi.fn(async () => undefined),
    };
    const livePort: LiveVoicePort = {
      capabilities: vi.fn(async (): Promise<LiveVoiceCapabilities> => ({
        available: true,
        defaultProvider: "openai",
        providers: [],
        settings: { provider: "auto", voice: null, model: null },
      })),
      startSession: vi.fn(async (): Promise<LiveVoiceSessionStartResponse> => ({
        sessionId: "chat-live-drop",
        provider: "openai",
        transport: "pcm_ws",
        model: "gpt-realtime",
        voice: "marin",
        sampleRateInHz: 16_000,
        sampleRateOutHz: 24_000,
        threadId: null,
        pendingDecisionCount: 0,
      })),
      stopSession: vi.fn(async () => undefined),
      openAudioChannel: vi.fn(async (_session, cb) => {
        callbacks = cb;
        return channel;
      }),
    };

    render(<VoiceConversationButton port={port()} livePort={livePort} status={status} host={{ send: vi.fn() }} />);
    await act(async () => undefined);

    await act(async () => {
      fireEvent.click(screen.getByTestId("voice-conversation-button"));
    });
    await waitFor(() => expect(screen.getByTestId("voice-conversation-live-status")).toBeTruthy());

    act(() => {
      callbacks?.onError?.("Live voice stream encountered a transport error.", "TRANSPORT_ERROR");
    });

    expect(screen.getByTestId("supervisor-reconnecting").textContent).toContain("Reconnecting…");
    expect(screen.queryByTestId("voice-conversation-error")).toBeNull();
  });

  it("forwards activeSessionRef and activeSessionTitle to Live Voice startSession", async () => {
    const channel: LiveVoiceAudioChannel = {
      sendTypedText: vi.fn(async () => true),
      bargeIn: vi.fn(async () => undefined),
      cutPlayback: vi.fn(),
      setMuted: vi.fn(async () => undefined),
      close: vi.fn(async () => undefined),
    };
    const livePort: LiveVoicePort = {
      capabilities: vi.fn(async (): Promise<LiveVoiceCapabilities> => ({
        available: true,
        defaultProvider: "openai",
        providers: [],
        settings: { provider: "auto", voice: null, model: null },
      })),
      startSession: vi.fn(async (): Promise<LiveVoiceSessionStartResponse> => ({
        sessionId: "chat-live-ctx",
        provider: "openai",
        transport: "pcm_ws",
        model: "gpt-realtime",
        voice: "marin",
        sampleRateInHz: 16_000,
        sampleRateOutHz: 24_000,
        threadId: "thread-11",
        pendingDecisionCount: 0,
      })),
      stopSession: vi.fn(async () => undefined),
      openAudioChannel: vi.fn(async () => channel),
    };

    render(
      <VoiceConversationButton
        port={port()}
        livePort={livePort}
        threadId="thread-11"
        activeSessionRef="local:sess-7"
        activeSessionTitle="Refactor STT"
        status={status}
        host={{ send: vi.fn() }}
      />,
    );

    await act(async () => undefined);
    await act(async () => {
      fireEvent.click(screen.getByTestId("voice-conversation-button"));
    });

    await waitFor(() => expect(livePort.startSession).toHaveBeenCalledOnce());
    expect(livePort.startSession).toHaveBeenCalledWith({
      includePendingDecisions: true,
      threadId: "thread-11",
      activeSessionRef: "local:sess-7",
      activeSessionTitle: "Refactor STT",
    });
  });
});
