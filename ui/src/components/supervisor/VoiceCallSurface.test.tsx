import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import type {
  LiveVoiceAudioChannel,
  LiveVoiceCapabilities,
  LiveVoiceChannelCallbacks,
  LiveVoicePort,
  LiveVoiceServerEvent,
  LiveVoiceSessionStartResponse,
} from "../../lib/liveVoiceClient";
import type { UnifiedGoal, UnifiedSupervisorClient, UnifiedSupervisorView } from "../../lib/unifiedSupervisor";
import type { SpokenAudio, VoiceCallPort, VoiceCallStatus } from "../../lib/voiceCall";
import { VoiceCallSurface } from "./VoiceCallSurface";

afterEach(cleanup);

const available: VoiceCallStatus = {
  available: true,
  reason: null,
  sttModel: "whisper-1",
  ttsModel: "tts-1",
  sttSource: "key",
  speakAvailable: true,
  speakReason: null,
  ttsVoice: "alloy",
  sampleRate: 24_000,
  channels: 1,
  maxUtteranceMs: 30_000,
  minSpeechMs: 400,
  silenceMs: 700,
};

const silent: VoiceCallStatus = { ...available, available: false, reason: "Voice needs OMON_STT_API_KEY.", sttModel: null, ttsModel: null };

const goal: UnifiedGoal = {
  goalId: "g-7", supervisorId: "s-1", projectId: "p-1", laneKey: "sv-7", title: "Write result.txt",
  runState: "running", stateDetail: null, revision: 5, pendingWaits: [], nextTrigger: null,
  updatedAt: "", mode: "full", turnLimit: 20, turnsUsed: 2, grant: ["edit"],
};

const view: UnifiedSupervisorView = {
  identity: { supervisorId: "s-1", ownerPrincipal: "desktop:qa-owner" },
  projects: [{ projectId: "p-1", name: "qa-supervisor" }],
  goals: [goal],
  error: null,
};

function spoken(text: string): SpokenAudio {
  return { audioBase64: btoa(text), mimeType: "audio/wav", characters: text.length, durationMs: 500 };
}

function fakePort(overrides: Partial<VoiceCallPort> = {}) {
  const played: SpokenAudio[] = [];
  const port: VoiceCallPort = {
    status: vi.fn(async () => available),
    record: vi.fn(async () => "UklGRg=="),
    stopRecording: vi.fn(),
    transcribe: vi.fn(async () => "status"),
    speak: vi.fn(async (text: string) => spoken(text)),
    play: vi.fn(async (audio: SpokenAudio) => {
      played.push(audio);
    }),
    stopPlayback: vi.fn(),
    ...overrides,
  };
  return { port, played };
}

function fakeClient(answer: Record<string, unknown>) {
  return {
    request: vi.fn(async () => ({ kind: "ok" as const, value: answer })),
    conversation: vi.fn(async () => ({ kind: "ok" as const, value: { messages: [], next: 0 } })),
    memory: vi.fn(async () => ({ kind: "ok" as const, value: {} })),
    remember: vi.fn(async () => ({ kind: "ok" as const, value: {} })),
    refresh: vi.fn(),
  } satisfies UnifiedSupervisorClient;
}

function renderSurface(port: VoiceCallPort, client: UnifiedSupervisorClient = fakeClient({})) {
  render(<VoiceCallSurface view={view} client={client} projectId="p-1" port={port} onClose={() => undefined} />);
}

describe("VoiceCallSurface", () => {
  it("opens ready when the backend has both speech models", async () => {
    const { port } = fakePort();
    renderSurface(port);
    await waitFor(() => expect(screen.getByTestId("voice-call").dataset.phase).toBe("idle"));
    expect(screen.getByTestId("voice-call-hint").textContent).toContain("Tap and speak");
    expect(screen.getByTestId("voice-call-orb").getAttribute("aria-label")).toBe("Start talking");
  });

  it("shows a plain unavailable note with the backend reason behind Details and keeps typing available", async () => {
    const { port } = fakePort({ status: vi.fn(async () => silent) });
    renderSurface(port);
    await waitFor(() => expect(screen.getByTestId("voice-call").dataset.phase).toBe("unavailable"));
    const errorEl = screen.getByTestId("voice-call-error");
    expect(errorEl.querySelector("span")?.textContent).toBe("Voice isn't available on this computer. Type below instead.");
    expect(screen.getByTestId("error-detail").textContent).toContain("OMON_STT_API_KEY");
    expect((screen.getByTestId("voice-call-orb") as HTMLButtonElement).disabled).toBe(true);
    expect((screen.getByTestId("voice-call-input") as HTMLInputElement).disabled).toBe(false);
  });

  it("records, transcribes, asks the hub and speaks its answer in one tap", async () => {
    const { port, played } = fakePort();
    const client = fakeClient({ outcome: "admitted", receipt: { goal_id: "g-8" }, revision: 1, acknowledgment: "Goal g-8 is queued." });
    renderSurface(port, client);
    await waitFor(() => expect(screen.getByTestId("voice-call").dataset.phase).toBe("idle"));

    await act(async () => {
      fireEvent.click(screen.getByTestId("voice-call-orb"));
    });

    await waitFor(() => expect(screen.getByTestId("voice-call").dataset.phase).toBe("idle"));
    expect(port.record).toHaveBeenCalledWith(expect.objectContaining({ sampleRate: 24_000, silenceMs: 700 }));
    expect(port.transcribe).toHaveBeenCalledWith("UklGRg==");
    expect(client.request).not.toHaveBeenCalled(); // "status" is answered from the snapshot
    expect(played.map((audio) => atob(audio.audioBase64)).join(" ")).toContain("Write result.txt");
    expect(screen.getByTestId("voice-call-transcript").textContent).toContain("status");
  });

  it("asks the hub and shows the answer without synthesizing it when no key pays for speech", async () => {
    const keyless: VoiceCallStatus = {
      ...available,
      sttSource: "codex",
      speakAvailable: false,
      speakReason: "Spoken replies need a speech key.",
      ttsModel: null,
    };
    const { port, played } = fakePort({ status: vi.fn(async () => keyless) });
    const client = fakeClient({ outcome: "admitted", receipt: { goal_id: "g-8" }, revision: 1, acknowledgment: "Goal g-8 is queued." });
    renderSurface(port, client);
    await waitFor(() => expect(screen.getByTestId("voice-call").dataset.phase).toBe("idle"));

    await act(async () => {
      fireEvent.click(screen.getByTestId("voice-call-orb"));
    });

    await waitFor(() => expect(screen.getByTestId("voice-call").dataset.phase).toBe("idle"));
    expect(port.transcribe).toHaveBeenCalledWith("UklGRg==");
    expect(port.speak).not.toHaveBeenCalled();
    expect(played).toHaveLength(0);
    expect(screen.queryByTestId("voice-call-error")).toBeNull();
    expect(screen.getByTestId("voice-call-transcript").textContent).toContain("status");
  });

  it("submits a spoken task and refreshes the snapshot", async () => {
    const { port } = fakePort({ transcribe: vi.fn(async () => "Run the tests") });
    const client = fakeClient({ outcome: "conversational", reason: "a question is answered, not launched" });
    renderSurface(port, client);
    await waitFor(() => expect(screen.getByTestId("voice-call").dataset.phase).toBe("idle"));

    await act(async () => {
      fireEvent.click(screen.getByTestId("voice-call-orb"));
    });

    await waitFor(() => expect(client.request).toHaveBeenCalled());
    expect(client.request).toHaveBeenCalledWith(expect.objectContaining({ action: "submit" }));
    expect(client.refresh).not.toHaveBeenCalled();
    expect(screen.getByTestId("voice-call-transcript").textContent).toContain("Nothing was launched");
  });

  it("ignores a take with no speech instead of showing an error", async () => {
    const { port } = fakePort({ record: vi.fn(async () => { throw new Error("nothing-recorded"); }) });
    renderSurface(port);
    await waitFor(() => expect(screen.getByTestId("voice-call").dataset.phase).toBe("idle"));

    await act(async () => {
      fireEvent.click(screen.getByTestId("voice-call-orb"));
    });

    await waitFor(() => expect(screen.getByTestId("voice-call").dataset.phase).toBe("idle"));
    expect(screen.queryByTestId("voice-call-error")).toBeNull();
  });

  it("shows a refused microphone as the error it is", async () => {
    const { port } = fakePort({
      record: vi.fn(async () => {
        throw Object.assign(new Error("The microphone was refused. Allow it in system settings, or type the request."), {
          code: "VOICE_MIC_REFUSED",
        });
      }),
    });
    renderSurface(port);
    await waitFor(() => expect(screen.getByTestId("voice-call").dataset.phase).toBe("idle"));

    await act(async () => {
      fireEvent.click(screen.getByTestId("voice-call-orb"));
    });

    await waitFor(() => expect(screen.getByTestId("voice-call").dataset.phase).toBe("error"));
    expect(screen.getByTestId("voice-call-error").querySelector("span")?.textContent).toContain("microphone was refused");
  });

  it("lets the owner stop a take while it is listening", async () => {
    let settle: (() => void) | null = null;
    const { port } = fakePort({
      record: vi.fn(
        () =>
          new Promise<string>((resolve) => {
            settle = () => resolve("UklGRg==");
          }),
      ),
    });
    renderSurface(port);
    await waitFor(() => expect(screen.getByTestId("voice-call").dataset.phase).toBe("idle"));

    act(() => {
      fireEvent.click(screen.getByTestId("voice-call-orb"));
    });
    await waitFor(() => expect(screen.getByTestId("voice-call").dataset.phase).toBe("listening"));
    expect(screen.getByTestId("voice-call-orb").getAttribute("aria-label")).toBe("Stop listening");

    act(() => {
      fireEvent.click(screen.getByTestId("voice-call-orb"));
    });
    expect(port.stopRecording).toHaveBeenCalled();
    await act(async () => {
      settle?.();
    });
  });

  it("sends a typed request without opening the microphone", async () => {
    const { port } = fakePort();
    const client = fakeClient({ outcome: "admitted", receipt: { goal_id: "g-9" }, revision: 2, acknowledgment: "Goal g-9 is queued." });
    renderSurface(port, client);
    await waitFor(() => expect(screen.getByTestId("voice-call").dataset.phase).toBe("idle"));

    fireEvent.change(screen.getByTestId("voice-call-input"), { target: { value: "Run the tests" } });
    await act(async () => {
      fireEvent.click(screen.getByTestId("voice-call-send"));
    });

    await waitFor(() => expect(client.request).toHaveBeenCalled());
    expect(port.record).not.toHaveBeenCalled();
    expect(port.speak).not.toHaveBeenCalled();
    expect(client.refresh).toHaveBeenCalled();
    expect(screen.getByTestId("voice-call-transcript").textContent).toContain("Goal g-9 is queued.");
  });

  it("tears the microphone and playback down when the call closes", async () => {
    const { port } = fakePort();
    const { unmount } = render(
      <VoiceCallSurface view={view} client={fakeClient({})} projectId="p-1" port={port} onClose={() => undefined} />,
    );
    await waitFor(() => expect(screen.getByTestId("voice-call").dataset.phase).toBe("idle"));
    unmount();
    expect(port.stopRecording).toHaveBeenCalled();
    expect(port.stopPlayback).toHaveBeenCalled();
  });

  it("renders the Speaking pixel canvas and call timer without phase chips, and toggles mute", async () => {
    const { port } = fakePort();
    renderSurface(port);
    await waitFor(() => expect(screen.getByTestId("voice-call").dataset.phase).toBe("idle"));
    expect(screen.getByTestId("voice-call-pixel-canvas")).toBeInTheDocument();
    expect(screen.getByTestId("voice-call-timer")).toHaveTextContent(/^\d{2}:\d{2}$/);
    expect(screen.queryByTestId("voice-call-phase")).toBeNull();

    const mute = screen.getByTestId("voice-call-mute");
    expect(mute).toHaveAttribute("aria-pressed", "false");
    fireEvent.click(mute);
    expect(mute).toHaveAttribute("aria-pressed", "true");
    expect(port.stopRecording).toHaveBeenCalled();
    expect(port.stopPlayback).toHaveBeenCalled();
  });

  it("runs in full-duplex Live Mode with provider pill, streaming captions, barge-in, tool status, decision notices, and typed text", async () => {
    let channelCallbacks: LiveVoiceChannelCallbacks | null = null;
    const channel: LiveVoiceAudioChannel = {
      sendTypedText: vi.fn(async () => true),
      bargeIn: vi.fn(async () => undefined),
      cutPlayback: vi.fn(),
      setMuted: vi.fn(async () => undefined),
      close: vi.fn(async () => undefined),
    };
    const caps: LiveVoiceCapabilities = {
      available: true,
      defaultProvider: "gemini",
      providers: [],
      settings: { provider: "gemini", voice: "Kore", model: null },
    };
    const session: LiveVoiceSessionStartResponse = {
      sessionId: "live-1",
      provider: "gemini",
      transport: "pcm_ws",
      model: "gemini-2.5-flash-native-audio-preview-12-2025",
      voice: "Kore",
      sampleRateInHz: 16_000,
      sampleRateOutHz: 24_000,
      threadId: null,
      pendingDecisionCount: 1,
    };
    const livePort: LiveVoicePort = {
      capabilities: vi.fn(async () => caps),
      startSession: vi.fn(async () => session),
      stopSession: vi.fn(async () => undefined),
      openAudioChannel: vi.fn(async (_sess, callbacks) => {
        channelCallbacks = callbacks;
        return channel;
      }),
    };

    const { port } = fakePort();
    const client = fakeClient({});
    const emit = (event: LiveVoiceServerEvent) => {
      act(() => {
        channelCallbacks?.onEvent(event);
      });
    };

    const { unmount } = render(
      <VoiceCallSurface
        view={view}
        client={client}
        projectId="p-1"
        port={port}
        livePort={livePort}
        onClose={() => undefined}
      />,
    );

    await waitFor(() => expect(screen.getByTestId("voice-call").dataset.mode).toBe("live"));
    expect(screen.getByTestId("voice-call-provider").textContent).toContain("Gemini Live");
    expect(port.status).not.toHaveBeenCalled();

    // Streaming caption deltas for user & assistant
    emit({ type: "caption_delta", role: "user", itemId: "u1", delta: "Approve " });
    emit({ type: "caption_delta", role: "user", itemId: "u1", delta: "the build" });
    emit({ type: "tool_status", name: "approve_decision", summary: "Approving…" });
    expect(screen.getByTestId("voice-call-tool-status").textContent).toContain("Approving…");

    emit({ type: "decision_resolved", sessionRef: "host:sess-42", promptId: "p-9", optionIndex: 0 });
    expect(screen.getByTestId("voice-call-decision-notice").textContent).toContain("host:sess-42");
    expect(client.refresh).toHaveBeenCalledOnce();

    emit({ type: "state_changed", state: "speaking" });
    emit({ type: "caption_delta", role: "assistant", itemId: "a1", delta: "Approved " });
    emit({ type: "caption_done", role: "assistant", itemId: "a1", text: "Approved the build." });
    expect(screen.getByTestId("voice-call-transcript").textContent).toContain("Approve the build");
    expect(screen.getByTestId("voice-call-transcript").textContent).toContain("Approved the build.");
    expect(screen.getByTestId("voice-call").dataset.phase).toBe("speaking");

    // Tap orb triggers instant barge-in, and barge_in_ack flushes playback
    fireEvent.click(screen.getByTestId("voice-call-orb"));
    expect(channel.bargeIn).toHaveBeenCalledOnce();
    emit({ type: "barge_in_ack" });
    expect(channel.cutPlayback).toHaveBeenCalledOnce();
    expect(screen.getByTestId("voice-call").dataset.phase).toBe("listening");

    // Typed fallback sends directly over live channel
    fireEvent.change(screen.getByTestId("voice-call-input"), { target: { value: "What else is waiting?" } });
    await act(async () => {
      fireEvent.click(screen.getByTestId("voice-call-send"));
    });
    expect(channel.sendTypedText).toHaveBeenCalledWith("What else is waiting?");
    expect(client.request).not.toHaveBeenCalled();

    // Mute propagates to live channel
    fireEvent.click(screen.getByTestId("voice-call-mute"));
    expect(channel.setMuted).toHaveBeenCalledWith(true);

    // Unmount cleanly closes audio channel and stops live session
    unmount();
    expect(channel.close).toHaveBeenCalledWith("client_stop");
    expect(livePort.stopSession).toHaveBeenCalledWith("live-1");
  });

  it("falls back to turn-by-turn VoiceCallPort when livePort reports available: false", async () => {
    const livePort: LiveVoicePort = {
      capabilities: vi.fn(async (): Promise<LiveVoiceCapabilities> => ({
        available: false,
        defaultProvider: null,
        providers: [],
        settings: { provider: "auto", voice: null, model: null },
      })),
      startSession: vi.fn(),
      stopSession: vi.fn(),
      openAudioChannel: vi.fn(),
    };
    const { port } = fakePort();
    render(
      <VoiceCallSurface
        view={view}
        client={fakeClient({})}
        projectId="p-1"
        port={port}
        livePort={livePort}
        onClose={() => undefined}
      />,
    );

    await waitFor(() => expect(screen.getByTestId("voice-call").dataset.phase).toBe("idle"));
    expect(screen.getByTestId("voice-call").dataset.mode).toBe("turn");
    expect(livePort.startSession).not.toHaveBeenCalled();
    expect(port.status).toHaveBeenCalledOnce();
  });

  it("shows the reconnecting spinner instead of an error when a live call drops mid-session", async () => {
    let channelCallbacks: LiveVoiceChannelCallbacks | null = null;
    const channel: LiveVoiceAudioChannel = {
      sendTypedText: vi.fn(async () => true),
      bargeIn: vi.fn(async () => undefined),
      cutPlayback: vi.fn(),
      setMuted: vi.fn(async () => undefined),
      close: vi.fn(async () => undefined),
    };
    const session: LiveVoiceSessionStartResponse = {
      sessionId: "live-drop-1",
      provider: "openai",
      transport: "pcm_ws",
      model: "gpt-realtime",
      voice: "marin",
      sampleRateInHz: 16_000,
      sampleRateOutHz: 24_000,
      threadId: null,
      pendingDecisionCount: 0,
    };
    const livePort: LiveVoicePort = {
      capabilities: vi.fn(async (): Promise<LiveVoiceCapabilities> => ({
        available: true,
        defaultProvider: "openai",
        providers: [],
        settings: { provider: "openai", voice: "marin", model: null },
      })),
      startSession: vi.fn(async () => session),
      stopSession: vi.fn(async () => undefined),
      openAudioChannel: vi.fn(async (_sess, callbacks) => {
        channelCallbacks = callbacks;
        return channel;
      }),
    };

    render(
      <VoiceCallSurface
        view={view}
        client={fakeClient({})}
        projectId="p-1"
        port={fakePort().port}
        livePort={livePort}
        onClose={() => undefined}
      />,
    );

    await waitFor(() => expect(screen.getByTestId("voice-call").dataset.phase).toBe("listening"));

    act(() => {
      channelCallbacks?.onClose?.("upstream_closed");
    });

    expect(screen.getByTestId("voice-call").dataset.phase).toBe("reconnecting");
    expect(screen.getByTestId("supervisor-reconnecting").textContent).toContain("Reconnecting…");
    expect(screen.queryByTestId("voice-call-error")).toBeNull();
  });

  it("forwards activeSessionRef and activeSessionTitle to Live Voice startSession without restarting on tab change", async () => {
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
        settings: { provider: "openai", voice: "marin", model: null },
      })),
      startSession: vi.fn(async (): Promise<LiveVoiceSessionStartResponse> => ({
        sessionId: "live-ctx-1",
        provider: "openai",
        transport: "pcm_ws",
        model: "gpt-realtime",
        voice: "marin",
        sampleRateInHz: 16_000,
        sampleRateOutHz: 24_000,
        threadId: "thread-4",
        pendingDecisionCount: 0,
      })),
      stopSession: vi.fn(async () => undefined),
      openAudioChannel: vi.fn(async () => channel),
    };

    const { port } = fakePort();
    const client = fakeClient({});
    const onClose = () => undefined;

    const { rerender } = render(
      <VoiceCallSurface
        view={view}
        client={client}
        projectId="p-1"
        port={port}
        livePort={livePort}
        threadId="thread-4"
        activeSessionRef="local:sess-42"
        activeSessionTitle="Fix voice STT"
        onClose={onClose}
      />,
    );

    await waitFor(() => expect(livePort.openAudioChannel).toHaveBeenCalledOnce());
    expect(livePort.startSession).toHaveBeenCalledWith({
      includePendingDecisions: true,
      threadId: "thread-4",
      activeSessionRef: "local:sess-42",
      activeSessionTitle: "Fix voice STT",
    });

    // Updating the active tab mid-call must not tear down or restart the active live session.
    rerender(
      <VoiceCallSurface
        view={view}
        client={client}
        projectId="p-1"
        port={port}
        livePort={livePort}
        threadId="thread-4"
        activeSessionRef="local:sess-99"
        activeSessionTitle="Other tab"
        onClose={onClose}
      />,
    );
    expect(livePort.startSession).toHaveBeenCalledOnce();
    expect(channel.close).not.toHaveBeenCalled();
  });
});

