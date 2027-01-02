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
});
