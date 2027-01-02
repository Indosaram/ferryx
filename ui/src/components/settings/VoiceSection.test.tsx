import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import { VoiceSection } from "./VoiceSection";

const invoke = vi.hoisted(() => vi.fn());
vi.mock("@tauri-apps/api/core", () => ({ invoke }));

afterEach(cleanup);

/**
 * The section asks two commands, so answers are keyed by command rather than by call order:
 * an order-based mock silently feeds the status answer to whichever read happens first.
 */
function answers(overrides: {
  key?: { saved: boolean; source: "file" | "environment" | null };
  status?: { available: boolean; sttSource: "key" | "codex" | null; speakAvailable: boolean; speakReason: string | null };
  save?: () => Promise<unknown>;
}) {
  const key = overrides.key ?? { saved: false, source: null };
  const status = overrides.status ?? {
    available: true,
    sttSource: "codex" as const,
    speakAvailable: false,
    speakReason: "Spoken replies use the realtime voice on your Codex sign-in.",
  };
  invoke.mockImplementation(async (command: string) => {
    if (command === "cmd_voice_call_key_state") return key;
    if (command === "cmd_voice_call_status") return status;
    if (command === "cmd_voice_call_set_key") return overrides.save ? overrides.save() : { saved: true, source: "file" };
    throw new Error(`unexpected command ${command}`);
  });
}

describe("VoiceSection", () => {
  it("explains that voice is off and never claims a key it does not have", async () => {
    // The shared default fixture reports a Codex sign-in (sttSource: "codex"), which is the
    // opposite of "voice is off": this case has to state the no-sign-in status itself.
    answers({
      status: { available: false, sttSource: null, speakAvailable: false, speakReason: "No speech provider is configured." },
    });
    render(<VoiceSection />);

    await waitFor(() => expect(screen.getByLabelText("Speech provider API key")).toBeTruthy());
    expect(screen.getByText(/Run `codex login` on this machine/)).toBeTruthy();
    expect(screen.queryByText("Saved")).toBeNull();
  });

  it("says dictation is already free when a Codex sign-in covers it", async () => {
    answers({});
    render(<VoiceSection />);

    await waitFor(() => expect(screen.getByText("Text replies only")).toBeTruthy());
    expect(screen.getByText(/Spoken replies use the realtime voice on your Codex sign-in/)).toBeTruthy();
  });

  it("says spoken replies run on the Codex sign-in once it is present", async () => {
    answers({
      key: { saved: true, source: "file" },
      status: { available: true, sttSource: "key", speakAvailable: true, speakReason: null },
    });
    render(<VoiceSection />);

    await waitFor(() => expect(screen.getByText("Codex sign-in")).toBeTruthy());
    expect(screen.getByText(/Dictation and spoken replies are covered by your Codex sign-in/)).toBeTruthy();
  });

  it("saves the typed key and then says it is saved", async () => {
    answers({});
    render(<VoiceSection />);

    const field = await screen.findByLabelText("Speech provider API key");
    await act(async () => {
      fireEvent.change(field, { target: { value: "  sk-test  " } });
      fireEvent.submit(field.closest("form") as HTMLFormElement);
    });

    await waitFor(() => expect(screen.getByText("Saved")).toBeTruthy());
    expect(invoke).toHaveBeenCalledWith("cmd_voice_call_set_key", { apiKey: "  sk-test  " });
  });

  it("does not offer removal for a key that came from the environment", async () => {
    answers({ key: { saved: true, source: "environment" } });
    render(<VoiceSection />);

    await waitFor(() => expect(screen.getByText(/process's environment/)).toBeTruthy());
    expect(screen.queryByLabelText("Remove the saved key")).toBeNull();
  });

  it("shows a save failure instead of pretending the key was saved", async () => {
    answers({
      save: async () => {
        throw new Error("the hub env file is not writable");
      },
    });
    render(<VoiceSection />);

    const field = await screen.findByLabelText("Speech provider API key");
    await act(async () => {
      fireEvent.change(field, { target: { value: "sk-test" } });
      fireEvent.submit(field.closest("form") as HTMLFormElement);
    });

    await waitFor(() => {
      const alert = screen.getByRole("alert");
      expect(alert.querySelector("span")?.textContent).toContain("Couldn't save the speech API key.");
      expect(alert.querySelector("span")?.textContent).not.toContain("the hub env file is not writable");
      expect(screen.getByTestId("error-detail").textContent).toContain("the hub env file is not writable");
    });
    expect(screen.queryByText("Saved")).toBeNull();
  });

  it("renders Live Voice provider/voice controls, active status badge, and separate OpenAI & Gemini key rows", async () => {
    let settings = { provider: "auto" as "auto" | "openai" | "gemini" | "codex", voice: null as string | null, model: null as string | null };
    let liveKeys = {
      openai: { saved: false, source: null as "file" | "environment" | null },
      gemini: { saved: false, source: null as "file" | "environment" | null },
      codex: true,
    };

    const makeCaps = () => ({
      available: liveKeys.openai.saved || liveKeys.gemini.saved || liveKeys.codex,
      defaultProvider: liveKeys.openai.saved ? "openai" : liveKeys.gemini.saved ? "gemini" : liveKeys.codex ? "codex" : null,
      providers: [
        {
          provider: "openai",
          available: liveKeys.openai.saved,
          source: liveKeys.openai.source,
          model: "gpt-realtime",
          defaultVoice: "marin",
          voices: ["marin", "alloy"],
          transports: ["pcm_ws"],
        },
        {
          provider: "gemini",
          available: liveKeys.gemini.saved,
          source: liveKeys.gemini.source,
          model: "gemini-2.5-flash-native-audio-preview-12-2025",
          defaultVoice: "Kore",
          voices: ["Kore", "Puck", "Charon"],
          transports: ["pcm_ws"],
        },
        {
          provider: "codex",
          available: liveKeys.codex,
          source: liveKeys.codex ? "codex" : null,
          model: "gpt-realtime-1.5",
          defaultVoice: "alloy",
          voices: ["alloy", "marin"],
          transports: ["pcm_ws"],
        },
      ],
      settings,
    });

    invoke.mockImplementation(async (command: string, args?: Record<string, unknown>) => {
      if (command === "cmd_voice_call_key_state") return liveKeys.openai;
      if (command === "cmd_voice_call_status") {
        return { available: true, sttSource: "codex", speakAvailable: true, speakReason: null };
      }
      if (command === "cmd_voice_live_capabilities") return makeCaps();
      if (command === "cmd_voice_live_key_states") return liveKeys;
      if (command === "cmd_voice_live_set_provider_key") {
        const provider = args?.provider as "openai" | "gemini";
        const apiKey = String(args?.apiKey ?? "");
        liveKeys = {
          ...liveKeys,
          [provider]: apiKey.trim() ? { saved: true, source: "file" } : { saved: false, source: null },
        };
        return liveKeys;
      }
      if (command === "cmd_voice_live_set_settings") {
        settings = {
          provider: args?.provider as "auto" | "openai" | "gemini" | "codex",
          voice: (args?.voice as string | null) ?? null,
          model: (args?.model as string | null) ?? null,
        };
        return makeCaps();
      }
      throw new Error(`unexpected command ${command}`);
    });

    render(<VoiceSection />);

    // Starts with Codex Realtime active
    await waitFor(() => expect(screen.getByTestId("live-voice-status-badge").textContent).toContain("Codex Realtime"));

    // Save a Gemini key -> never echoed in DOM, activates Gemini Live when selected
    const geminiInput = screen.getByLabelText("Gemini live voice API key");
    await act(async () => {
      fireEvent.change(geminiInput, { target: { value: "AIza-secret-999" } });
      fireEvent.submit(geminiInput.closest("form") as HTMLFormElement);
    });
    expect(invoke).toHaveBeenCalledWith("cmd_voice_live_set_provider_key", {
      provider: "gemini",
      apiKey: "AIza-secret-999",
    });
    await waitFor(() => expect(screen.getByTestId("live-voice-gemini-saved")).toBeTruthy());
    expect(screen.queryByText(/AIza-secret-999/)).toBeNull();
    expect(screen.getByTestId("live-voice-status-badge").textContent).toContain("Gemini Live");

    // Switch provider to Gemini and pick voice "Puck"
    const providerSelect = screen.getByTestId("live-voice-provider-select");
    await act(async () => {
      fireEvent.change(providerSelect, { target: { value: "gemini" } });
    });
    expect(invoke).toHaveBeenCalledWith("cmd_voice_live_set_settings", {
      provider: "gemini",
      voice: null,
      model: null,
    });

    const voiceSelect = screen.getByTestId("live-voice-voice-select") as HTMLSelectElement;
    expect(Array.from(voiceSelect.options).map((o) => o.value)).toEqual(["", "Kore", "Puck", "Charon"]);
    await act(async () => {
      fireEvent.change(voiceSelect, { target: { value: "Puck" } });
    });
    expect(invoke).toHaveBeenCalledWith("cmd_voice_live_set_settings", {
      provider: "gemini",
      voice: "Puck",
      model: null,
    });

    // Save OpenAI key and verify GPT Live badge when switched to OpenAI
    const openaiInput = screen.getByLabelText("OpenAI live voice API key");
    await act(async () => {
      fireEvent.change(openaiInput, { target: { value: "sk-live-abc" } });
      fireEvent.submit(openaiInput.closest("form") as HTMLFormElement);
    });
    expect(invoke).toHaveBeenCalledWith("cmd_voice_live_set_provider_key", {
      provider: "openai",
      apiKey: "sk-live-abc",
    });
    await waitFor(() => expect(screen.getByTestId("live-voice-openai-saved")).toBeTruthy());
    expect(screen.queryByText(/sk-live-abc/)).toBeNull();

    await act(async () => {
      fireEvent.change(providerSelect, { target: { value: "openai" } });
    });
    await waitFor(() => expect(screen.getByTestId("live-voice-status-badge").textContent).toContain("GPT Live"));

    // Remove Gemini key
    await act(async () => {
      fireEvent.click(screen.getByLabelText("Remove Gemini API key"));
    });
    expect(invoke).toHaveBeenCalledWith("cmd_voice_live_set_provider_key", {
      provider: "gemini",
      apiKey: "",
    });
    await waitFor(() => expect(screen.getByLabelText("Gemini live voice API key")).toBeTruthy());
  });

  it("shows turn-by-turn fallback badge when no live voice provider is configured", async () => {
    invoke.mockImplementation(async (command: string) => {
      if (command === "cmd_voice_call_key_state") return { saved: false, source: null };
      if (command === "cmd_voice_call_status") {
        return { available: false, sttSource: null, speakAvailable: false, speakReason: "none" };
      }
      if (command === "cmd_voice_live_capabilities") {
        return {
          available: false,
          defaultProvider: null,
          providers: [],
          settings: { provider: "auto", voice: null, model: null },
        };
      }
      if (command === "cmd_voice_live_key_states") {
        return {
          openai: { saved: false, source: null },
          gemini: { saved: false, source: null },
          codex: false,
        };
      }
      throw new Error(`unexpected command ${command}`);
    });

    render(<VoiceSection />);
    await waitFor(() =>
      expect(screen.getByTestId("live-voice-status-badge").textContent).toContain("Turn-by-turn fallback"),
    );
  });

  it("renders Local Dictation (STT) controls, Apple Speech permission grant, Whisper model download/remove, and custom STT URL", async () => {
    let statusCalls = 0;
    let localSttState = {
      appleSpeechSupported: true,
      appleSpeechAuthorized: false,
      appleSpeechAuthStatus: "not_determined",
      whisperCliFound: false,
      whisperCliPath: null as string | null,
      whisperModelReady: false,
      modelsDir: "/Users/test/Library/Application Support/ferryx/whisper-models",
      models: [
        {
          id: "base",
          label: "Whisper Base",
          fileName: "ggml-base.bin",
          sizeMb: 148,
          url: "https://example.invalid/ggml-base.bin",
          installed: false,
          path: null as string | null,
        },
        {
          id: "small-q5_1",
          label: "Whisper Small (Q5)",
          fileName: "ggml-small-q5_1.bin",
          sizeMb: 190,
          url: "https://example.invalid/ggml-small-q5_1.bin",
          installed: false,
          path: null as string | null,
        },
        {
          id: "large-v3-turbo-q5_0",
          label: "Whisper Large v3 Turbo (Q5)",
          fileName: "ggml-large-v3-turbo-q5_0.bin",
          sizeMb: 574,
          url: "https://example.invalid/ggml-large-v3-turbo-q5_0.bin",
          installed: false,
          path: null as string | null,
        },
      ],
      customLocalSttReady: false,
      settings: {
        engine: "auto" as "auto" | "apple_speech" | "whisper_cli" | "openai" | "codex",
        locale: null as string | null,
        whisperCliPath: null as string | null,
        whisperModel: "base",
        customSttBaseUrl: null as string | null,
      },
    };

    invoke.mockImplementation(async (command: string, args?: Record<string, unknown>) => {
      if (command === "cmd_voice_call_key_state") return { saved: false, source: null };
      if (command === "cmd_voice_call_status") {
        statusCalls += 1;
        return {
          available: true,
          sttSource: localSttState.appleSpeechAuthorized ? "apple_speech" : "codex",
          sttEngine: localSttState.settings.engine,
          localSttAvailable: localSttState.appleSpeechAuthorized || localSttState.whisperModelReady,
          speakAvailable: false,
          speakReason: "Spoken replies use the realtime voice on your Codex sign-in.",
        };
      }
      if (command === "cmd_voice_stt_local_status") return structuredClone(localSttState);
      if (command === "cmd_voice_stt_request_apple_permission") {
        localSttState = {
          ...localSttState,
          appleSpeechAuthorized: true,
          appleSpeechAuthStatus: "authorized",
        };
        return structuredClone(localSttState);
      }
      if (command === "cmd_voice_stt_set_settings") {
        localSttState = {
          ...localSttState,
          whisperCliFound: Boolean(args?.whisperCliPath),
          whisperCliPath: (args?.whisperCliPath as string | null) ?? null,
          customLocalSttReady: Boolean(args?.customSttBaseUrl),
          settings: {
            engine: args?.engine as "auto" | "apple_speech" | "whisper_cli" | "openai" | "codex",
            locale: (args?.locale as string | null) ?? null,
            whisperCliPath: (args?.whisperCliPath as string | null) ?? null,
            whisperModel: String(args?.whisperModel ?? "base"),
            customSttBaseUrl: (args?.customSttBaseUrl as string | null) ?? null,
          },
        };
        return structuredClone(localSttState);
      }
      if (command === "cmd_voice_stt_download_whisper_model") {
        const modelId = String(args?.modelId ?? "");
        localSttState = {
          ...localSttState,
          whisperModelReady: true,
          models: localSttState.models.map((m) =>
            m.id === modelId ? { ...m, installed: true, path: `${localSttState.modelsDir}/${m.fileName}` } : m,
          ),
        };
        return structuredClone(localSttState);
      }
      if (command === "cmd_voice_stt_remove_whisper_model") {
        const modelId = String(args?.modelId ?? "");
        const nextModels = localSttState.models.map((m) =>
          m.id === modelId ? { ...m, installed: false, path: null } : m,
        );
        localSttState = {
          ...localSttState,
          whisperModelReady: nextModels.some((m) => m.installed),
          models: nextModels,
        };
        return structuredClone(localSttState);
      }
      throw new Error(`unexpected command ${command}`);
    });

    render(<VoiceSection />);

    // Local Dictation section loads with Apple Speech permission prompt.
    const engineSelect = (await screen.findByTestId("local-stt-engine-select")) as HTMLSelectElement;
    expect(Array.from(engineSelect.options).map((o) => o.value)).toEqual([
      "auto",
      "apple_speech",
      "whisper_cli",
      "openai",
      "codex",
    ]);
    expect(screen.getByTestId("apple-speech-auth-badge").textContent).toBe("Permission required");
    expect(screen.getByTestId("whisper-cli-status").textContent).toContain("missing");

    // Grant Apple Speech permission refreshes both local status and overall voice status.
    const callsBeforeGrant = statusCalls;
    await act(async () => {
      fireEvent.click(screen.getByTestId("apple-speech-grant-button"));
    });
    expect(invoke).toHaveBeenCalledWith("cmd_voice_stt_request_apple_permission");
    await waitFor(() => expect(screen.getByTestId("apple-speech-auth-badge").textContent).toBe("Authorized"));
    expect(screen.queryByTestId("apple-speech-grant-button")).toBeNull();
    expect(statusCalls).toBeGreaterThan(callsBeforeGrant);

    // Change engine and locale.
    const callsBeforeSettings = statusCalls;
    await act(async () => {
      fireEvent.change(engineSelect, { target: { value: "whisper_cli" } });
    });
    expect(invoke).toHaveBeenCalledWith("cmd_voice_stt_set_settings", {
      engine: "whisper_cli",
      locale: null,
      whisperCliPath: null,
      whisperModel: "base",
      customSttBaseUrl: null,
    });
    expect(statusCalls).toBeGreaterThan(callsBeforeSettings);

    const localeSelect = screen.getByTestId("local-stt-locale-select") as HTMLSelectElement;
    await act(async () => {
      fireEvent.change(localeSelect, { target: { value: "ko-KR" } });
    });
    expect(invoke).toHaveBeenCalledWith("cmd_voice_stt_set_settings", {
      engine: "whisper_cli",
      locale: "ko-KR",
      whisperCliPath: null,
      whisperModel: "base",
      customSttBaseUrl: null,
    });

    // Save custom whisper-cli path.
    const pathInput = screen.getByTestId("whisper-cli-path-input");
    await act(async () => {
      fireEvent.change(pathInput, { target: { value: "/opt/homebrew/bin/whisper-cli" } });
      fireEvent.submit(pathInput.closest("form") as HTMLFormElement);
    });
    expect(invoke).toHaveBeenCalledWith("cmd_voice_stt_set_settings", {
      engine: "whisper_cli",
      locale: "ko-KR",
      whisperCliPath: "/opt/homebrew/bin/whisper-cli",
      whisperModel: "base",
      customSttBaseUrl: null,
    });
    await waitFor(() => expect(screen.getByTestId("whisper-cli-status").textContent).toContain("ready"));

    // Download, select, then remove a Whisper model.
    await act(async () => {
      fireEvent.click(screen.getByTestId("whisper-model-download-small-q5_1"));
    });
    expect(invoke).toHaveBeenCalledWith("cmd_voice_stt_download_whisper_model", { modelId: "small-q5_1" });
    await waitFor(() => expect(screen.getByTestId("whisper-model-remove-small-q5_1")).toBeTruthy());

    await act(async () => {
      fireEvent.click(screen.getByTestId("whisper-model-radio-small-q5_1"));
    });
    expect(invoke).toHaveBeenCalledWith("cmd_voice_stt_set_settings", {
      engine: "whisper_cli",
      locale: "ko-KR",
      whisperCliPath: "/opt/homebrew/bin/whisper-cli",
      whisperModel: "small-q5_1",
      customSttBaseUrl: null,
    });

    await act(async () => {
      fireEvent.click(screen.getByTestId("whisper-model-remove-small-q5_1"));
    });
    expect(invoke).toHaveBeenCalledWith("cmd_voice_stt_remove_whisper_model", { modelId: "small-q5_1" });
    await waitFor(() => expect(screen.getByTestId("whisper-model-download-small-q5_1")).toBeTruthy());

    // Save custom local STT URL.
    const urlInput = screen.getByTestId("local-stt-custom-url-input");
    await act(async () => {
      fireEvent.change(urlInput, { target: { value: "http://127.0.0.1:8080/v1" } });
      fireEvent.submit(urlInput.closest("form") as HTMLFormElement);
    });
    expect(invoke).toHaveBeenCalledWith("cmd_voice_stt_set_settings", {
      engine: "whisper_cli",
      locale: "ko-KR",
      whisperCliPath: "/opt/homebrew/bin/whisper-cli",
      whisperModel: "small-q5_1",
      customSttBaseUrl: "http://127.0.0.1:8080/v1",
    });
  });

  it("omits Apple Speech controls when appleSpeechSupported is false", async () => {
    invoke.mockImplementation(async (command: string) => {
      if (command === "cmd_voice_call_key_state") return { saved: false, source: null };
      if (command === "cmd_voice_call_status") {
        return { available: false, sttSource: null, speakAvailable: false, speakReason: "none" };
      }
      if (command === "cmd_voice_stt_local_status") {
        return {
          appleSpeechSupported: false,
          appleSpeechAuthorized: false,
          appleSpeechAuthStatus: "unsupported",
          whisperCliFound: false,
          whisperCliPath: null,
          whisperModelReady: false,
          modelsDir: "/tmp/models",
          models: [],
          customLocalSttReady: false,
          settings: {
            engine: "auto",
            locale: null,
            whisperCliPath: null,
            whisperModel: "base",
            customSttBaseUrl: null,
          },
        };
      }
      throw new Error(`unexpected command ${command}`);
    });

    render(<VoiceSection />);
    const engineSelect = (await screen.findByTestId("local-stt-engine-select")) as HTMLSelectElement;
    expect(Array.from(engineSelect.options).map((o) => o.value)).toEqual([
      "auto",
      "whisper_cli",
      "openai",
      "codex",
    ]);
    expect(screen.queryByTestId("apple-speech-auth-badge")).toBeNull();
  });

  it("saves and clears the Live Voice model override via cmd_voice_live_set_settings", async () => {
    let settings = {
      provider: "openai" as "auto" | "openai" | "gemini" | "codex",
      voice: "marin" as string | null,
      model: null as string | null,
    };

    const makeCaps = () => ({
      available: true,
      defaultProvider: "openai",
      providers: [
        {
          provider: "openai",
          available: true,
          source: "file",
          model: "gpt-realtime",
          defaultVoice: "marin",
          voices: ["marin", "alloy"],
          transports: ["pcm_ws"],
        },
        {
          provider: "gemini",
          available: true,
          source: "file",
          model: "gemini-2.5-flash-native-audio-preview-12-2025",
          defaultVoice: "Kore",
          voices: ["Kore", "Puck"],
          transports: ["pcm_ws"],
        },
      ],
      settings,
    });

    invoke.mockImplementation(async (command: string, args?: Record<string, unknown>) => {
      if (command === "cmd_voice_call_key_state") return { saved: true, source: "file" };
      if (command === "cmd_voice_call_status") {
        return { available: true, sttSource: "key", speakAvailable: true, speakReason: null };
      }
      if (command === "cmd_voice_live_capabilities") return makeCaps();
      if (command === "cmd_voice_live_key_states") {
        return {
          openai: { saved: true, source: "file" },
          gemini: { saved: true, source: "file" },
          codex: false,
        };
      }
      if (command === "cmd_voice_live_set_settings") {
        settings = {
          provider: args?.provider as "auto" | "openai" | "gemini" | "codex",
          voice: (args?.voice as string | null) ?? null,
          model: (args?.model as string | null) ?? null,
        };
        return settings;
      }
      throw new Error(`unexpected command ${command}`);
    });

    render(<VoiceSection />);

    const modelInput = (await screen.findByTestId("live-voice-model-input")) as HTMLInputElement;
    expect(modelInput.placeholder).toBe("gpt-realtime");

    await act(async () => {
      fireEvent.change(modelInput, { target: { value: "gpt-realtime-mini" } });
      fireEvent.submit(modelInput.closest("form") as HTMLFormElement);
    });
    expect(invoke).toHaveBeenCalledWith("cmd_voice_live_set_settings", {
      provider: "openai",
      voice: "marin",
      model: "gpt-realtime-mini",
    });

    // Switching from OpenAI (with OpenAI model override) to Gemini resets incompatible model to null.
    await act(async () => {
      fireEvent.change(screen.getByTestId("live-voice-provider-select"), { target: { value: "gemini" } });
    });
    expect(invoke).toHaveBeenCalledWith("cmd_voice_live_set_settings", {
      provider: "gemini",
      voice: null,
      model: null,
    });
    await waitFor(() =>
      expect((screen.getByTestId("live-voice-model-input") as HTMLInputElement).placeholder).toBe(
        "gemini-2.5-flash-native-audio-preview-12-2025",
      ),
    );
    expect((screen.getByTestId("live-voice-model-input") as HTMLInputElement).value).toBe("");

    // Clear override explicitly back to null after setting a Gemini model override.
    await act(async () => {
      fireEvent.change(modelInput, { target: { value: "gemini-live-custom" } });
      fireEvent.submit(modelInput.closest("form") as HTMLFormElement);
    });
    expect(invoke).toHaveBeenCalledWith("cmd_voice_live_set_settings", {
      provider: "gemini",
      voice: null,
      model: "gemini-live-custom",
    });
    await act(async () => {
      fireEvent.change(modelInput, { target: { value: "" } });
      fireEvent.submit(modelInput.closest("form") as HTMLFormElement);
    });
    expect(
      invoke.mock.calls.filter(([cmd]) => cmd === "cmd_voice_live_set_settings").at(-1),
    ).toEqual([
      "cmd_voice_live_set_settings",
      {
        provider: "gemini",
        voice: null,
        model: null,
      },
    ]);
  });
});
