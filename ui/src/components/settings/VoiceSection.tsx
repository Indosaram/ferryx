import { useCallback, useEffect, useMemo, useState } from "react";
import { CheckCircle2, Mic, Radio, Trash2 } from "lucide-react";

import { invoke } from "@tauri-apps/api/core";

import {
  liveVoiceSettingsProviderLabel,
  type LiveVoiceCapabilities,
  type LiveVoiceKeyStates,
  type LiveVoiceProvider,
  type LiveVoiceProviderPreference,
  type SpeechKeyState,
} from "../../lib/liveVoiceClient";
import { plainError, type PlainError } from "../../lib/userFacingError";
import { tr } from "../../mail/app/i18n/language";
import { Button } from "../ui/button";
import { ErrorNote } from "../ui/ErrorNote";
import { Input } from "../ui/input";
import { SettingRow, SettingsGroup, SettingsHeading } from "./primitives";

interface VoiceStatus {
  readonly available: boolean;
  readonly sttSource: "key" | "codex" | null;
  readonly speakAvailable: boolean;
  readonly speakReason: string | null;
}

type SaveState =
  | { readonly kind: "idle" }
  | { readonly kind: "saving" }
  | { readonly kind: "saved"; readonly source: string }
  | { readonly kind: "error"; readonly error: PlainError };

function resolveActiveLiveProvider(caps: LiveVoiceCapabilities | null): LiveVoiceProvider | null {
  if (!caps || !caps.available) return null;
  const preferred = caps.settings.provider;
  if (preferred !== "auto") {
    const match = caps.providers.find((entry) => entry.provider === preferred && entry.available);
    if (match) return match.provider;
  }
  return caps.defaultProvider;
}

export function VoiceSection() {
  const [keyState, setKeyState] = useState<SpeechKeyState | null>(null);
  const [voice, setVoice] = useState<VoiceStatus | null>(null);
  const [draft, setDraft] = useState("");
  const [save, setSave] = useState<SaveState>({ kind: "idle" });

  const [liveCaps, setLiveCaps] = useState<LiveVoiceCapabilities | null>(null);
  const [liveKeys, setLiveKeys] = useState<LiveVoiceKeyStates | null>(null);
  const [openaiDraft, setOpenaiDraft] = useState("");
  const [geminiDraft, setGeminiDraft] = useState("");
  const [liveBusy, setLiveBusy] = useState(false);
  const [liveError, setLiveError] = useState<PlainError | null>(null);

  const readKeyState = useCallback(async () => {
    try {
      setKeyState(await invoke<SpeechKeyState>("cmd_voice_call_key_state"));
    } catch {
      setKeyState(null);
    }
  }, []);

  const readStatus = useCallback(async () => {
    try {
      setVoice(await invoke<VoiceStatus>("cmd_voice_call_status"));
    } catch {
      setVoice(null);
    }
  }, []);

  const readLiveCapabilities = useCallback(async () => {
    try {
      setLiveCaps(await invoke<LiveVoiceCapabilities>("cmd_voice_live_capabilities"));
    } catch {
      setLiveCaps(null);
    }
  }, []);

  const readLiveKeyStates = useCallback(async () => {
    try {
      setLiveKeys(await invoke<LiveVoiceKeyStates>("cmd_voice_live_key_states"));
    } catch {
      setLiveKeys(null);
    }
  }, []);

  useEffect(() => {
    void readKeyState();
    void readStatus();
    void readLiveCapabilities();
    void readLiveKeyStates();
  }, [readKeyState, readLiveCapabilities, readLiveKeyStates, readStatus]);

  const submit = useCallback(
    async (value: string) => {
      setSave({ kind: "saving" });
      try {
        const next = await invoke<SpeechKeyState>("cmd_voice_call_set_key", { apiKey: value });
        setKeyState(next);
        setDraft("");
        setSave(next.saved ? { kind: "saved", source: "your key" } : { kind: "idle" });
        // A saved key starts paying for speech, so the capability line has to be re-read. The key
        // state itself comes from the save response: re-reading it here would race the write.
        await readStatus();
        void readLiveCapabilities();
        void readLiveKeyStates();
      } catch (error) {
        const lead =
          value.trim() === ""
            ? tr("Couldn't remove the speech API key.", "음성 API 키를 제거하지 못했습니다.")
            : tr("Couldn't save the speech API key.", "음성 API 키를 저장하지 못했습니다.");
        setSave({ kind: "error", error: plainError(error, lead) });
      }
    },
    [readLiveCapabilities, readLiveKeyStates, readStatus],
  );

  const saveProviderKey = useCallback(
    async (provider: "openai" | "gemini", apiKey: string) => {
      setLiveBusy(true);
      setLiveError(null);
      try {
        await invoke("cmd_voice_live_set_provider_key", { provider, apiKey });
        if (provider === "openai") setOpenaiDraft("");
        else setGeminiDraft("");
        await Promise.all([readLiveKeyStates(), readLiveCapabilities()]);
        if (provider === "openai") {
          await Promise.all([readKeyState(), readStatus()]);
        }
      } catch (error) {
        const lead =
          apiKey.trim() === ""
            ? provider === "openai"
              ? tr("Couldn't remove the OpenAI API key.", "OpenAI API 키를 제거하지 못했습니다.")
              : tr("Couldn't remove the Gemini API key.", "Gemini API 키를 제거하지 못했습니다.")
            : provider === "openai"
              ? tr("Couldn't save the OpenAI API key.", "OpenAI API 키를 저장하지 못했습니다.")
              : tr("Couldn't save the Gemini API key.", "Gemini API 키를 저장하지 못했습니다.");
        setLiveError(plainError(error, lead));
      } finally {
        setLiveBusy(false);
      }
    },
    [readKeyState, readLiveCapabilities, readLiveKeyStates, readStatus],
  );

  const saveLiveSettings = useCallback(
    async (next: {
      readonly provider: LiveVoiceProviderPreference;
      readonly voice: string | null;
      readonly model: string | null;
    }) => {
      setLiveBusy(true);
      setLiveError(null);
      try {
        await invoke("cmd_voice_live_set_settings", next);
        await readLiveCapabilities();
      } catch (error) {
        setLiveError(
          plainError(
            error,
            tr("Couldn't update live voice settings.", "실시간 음성 설정을 변경하지 못했습니다."),
          ),
        );
      } finally {
        setLiveBusy(false);
      }
    },
    [readLiveCapabilities],
  );

  const saved = keyState?.saved === true;
  const codex = voice?.sttSource === "codex";

  const activeLiveProvider = useMemo(() => resolveActiveLiveProvider(liveCaps), [liveCaps]);
  const selectedProvider: LiveVoiceProviderPreference = liveCaps?.settings.provider ?? "auto";
  const voiceProviderCapability = useMemo(() => {
    if (!liveCaps) return null;
    if (selectedProvider !== "auto") {
      return liveCaps.providers.find((entry) => entry.provider === selectedProvider) ?? null;
    }
    if (activeLiveProvider) {
      return liveCaps.providers.find((entry) => entry.provider === activeLiveProvider) ?? null;
    }
    return liveCaps.providers[0] ?? null;
  }, [activeLiveProvider, liveCaps, selectedProvider]);

  const availableVoices = voiceProviderCapability?.voices ?? [];
  const selectedVoice =
    liveCaps?.settings.voice && availableVoices.includes(liveCaps.settings.voice) ? liveCaps.settings.voice : "";

  const liveBadgeText = activeLiveProvider ? liveVoiceSettingsProviderLabel(activeLiveProvider) : "Turn-by-turn fallback";
  const showLiveSection = liveCaps !== null || liveKeys !== null;

  const handleProviderChange = (nextProvider: LiveVoiceProviderPreference) => {
    const nextCap =
      nextProvider === "auto"
        ? liveCaps?.providers.find((entry) => entry.provider === liveCaps.defaultProvider) ?? liveCaps?.providers[0] ?? null
        : liveCaps?.providers.find((entry) => entry.provider === nextProvider) ?? null;
    const keepVoice =
      liveCaps?.settings.voice && nextCap?.voices.includes(liveCaps.settings.voice) ? liveCaps.settings.voice : null;
    void saveLiveSettings({
      provider: nextProvider,
      voice: keepVoice,
      model: liveCaps?.settings.model ?? null,
    });
  };

  const handleVoiceChange = (value: string) => {
    void saveLiveSettings({
      provider: selectedProvider,
      voice: value.trim() === "" ? null : value,
      model: liveCaps?.settings.model ?? null,
    });
  };

  const openaiLiveKey = liveKeys?.openai ?? null;
  const geminiLiveKey = liveKeys?.gemini ?? null;

  return (
    <>
      <SettingsHeading
        icon={<Mic />}
        title="Voice"
        description="Speak to a conversation instead of typing. Recording and playback stay on this machine."
      />
      <SettingsGroup title="Speech provider">
        <SettingRow
          label="API key"
          description={
            saved
              ? keyState.source === "environment"
                ? "Using a key from this process's environment."
                : "Your key is saved on this machine and is never shown again."
              : codex
                ? "Not needed: your Codex sign-in covers dictation and the realtime voice that speaks replies. A key only replaces the dictation provider."
                : "Run `codex login` on this machine: dictation and spoken replies (realtime voice) both use that sign-in. A key only replaces the dictation provider."
          }
        >
          {saved ? (
            <div className="flex items-center gap-2">
              <span className="flex items-center gap-1.5 text-[13px] text-muted-foreground">
                <CheckCircle2 className="size-3.5 text-status-success" />
                Saved
              </span>
              {keyState.source === "file" ? (
                <Button variant="ghost" size="sm" onClick={() => void submit("")} aria-label="Remove the saved key">
                  <Trash2 className="size-3.5" />
                  Remove
                </Button>
              ) : null}
            </div>
          ) : (
            <form
              className="flex items-center gap-2"
              onSubmit={(event) => {
                event.preventDefault();
                if (draft.trim() !== "") void submit(draft);
              }}
            >
              <Input
                type="password"
                autoComplete="off"
                spellCheck={false}
                placeholder="sk-…"
                aria-label="Speech provider API key"
                value={draft}
                onChange={(event) => setDraft(event.target.value)}
                className="h-8 w-[260px] font-mono text-[13px]"
              />
              <Button type="submit" size="sm" disabled={draft.trim() === "" || save.kind === "saving"}>
                {save.kind === "saving" ? "Saving…" : "Save"}
              </Button>
            </form>
          )}
        </SettingRow>
        <SettingRow
          label="Billing"
          description={
            voice?.speakAvailable
              ? "Dictation and spoken replies are covered by your Codex sign-in. Replies are spoken by the OpenAI realtime voice."
              : "Spoken replies use the realtime voice on your Codex sign-in. Until you sign in, replies arrive as text."
          }
        >
          <span className="text-[13px] text-muted-foreground">
            {voice?.speakAvailable ? "Codex sign-in" : "Text replies only"}
          </span>
        </SettingRow>
        {save.kind === "error" ? (
          <ErrorNote error={save.error} className="px-4 py-2 text-[13px]" />
        ) : null}
      </SettingsGroup>

      {showLiveSection ? (
        <SettingsGroup
          title="Live Voice"
          description="Full-duplex realtime voice with barge-in and tool execution across desktop, mobile, CarPlay, and Android Auto."
          action={
            <span
              data-testid="live-voice-status-badge"
              className="inline-flex items-center gap-1.5 rounded-full border border-border bg-panel px-2.5 py-0.5 text-[12px] font-medium text-foreground"
            >
              <Radio className="size-3 text-status-working" aria-hidden />
              {liveBadgeText}
            </span>
          }
        >
          <SettingRow
            label="Live provider"
            description="Choose which realtime voice backend handles live calls. Auto prefers a configured OpenAI or Gemini key, then Codex Realtime."
          >
            <select
              aria-label="Live voice provider"
              data-testid="live-voice-provider-select"
              value={selectedProvider}
              disabled={liveBusy || !liveCaps}
              onChange={(event) => handleProviderChange(event.target.value as LiveVoiceProviderPreference)}
              className="h-8 w-[220px] rounded-md border border-input bg-background px-3 text-[13px] focus:outline-none focus:ring-1 focus:ring-ring"
            >
              <option value="auto">Auto</option>
              <option value="openai">OpenAI Realtime (GPT Live)</option>
              <option value="gemini">Gemini Live</option>
              <option value="codex">Codex Realtime</option>
            </select>
          </SettingRow>

          <SettingRow
            label="Voice"
            description={
              voiceProviderCapability
                ? `Voice used by ${liveVoiceSettingsProviderLabel(voiceProviderCapability.provider)}.`
                : "Voice used for live spoken replies."
            }
          >
            <select
              aria-label="Live voice"
              data-testid="live-voice-voice-select"
              value={selectedVoice}
              disabled={liveBusy || !liveCaps || availableVoices.length === 0}
              onChange={(event) => handleVoiceChange(event.target.value)}
              className="h-8 w-[220px] rounded-md border border-input bg-background px-3 text-[13px] focus:outline-none focus:ring-1 focus:ring-ring"
            >
              <option value="">
                {voiceProviderCapability?.defaultVoice
                  ? `Default (${voiceProviderCapability.defaultVoice})`
                  : "Default"}
              </option>
              {availableVoices.map((voiceName) => (
                <option key={voiceName} value={voiceName}>
                  {voiceName}
                </option>
              ))}
            </select>
          </SettingRow>

          <SettingRow
            label="OpenAI API key"
            description={
              openaiLiveKey?.saved
                ? openaiLiveKey.source === "environment"
                  ? "Using OPENAI_API_KEY from this host's environment."
                  : "Saved on this host for OpenAI Realtime (GPT Live). Key values are never shown again."
                : "Host-side key for OpenAI Realtime (GPT Live). Stored on this machine and never synced to phones or cars."
            }
          >
            {openaiLiveKey?.saved ? (
              <div className="flex items-center gap-2">
                <span
                  data-testid="live-voice-openai-saved"
                  className="flex items-center gap-1.5 text-[13px] text-muted-foreground"
                >
                  <CheckCircle2 className="size-3.5 text-status-success" />
                  Configured
                </span>
                {openaiLiveKey.source === "file" ? (
                  <Button
                    variant="ghost"
                    size="sm"
                    disabled={liveBusy}
                    onClick={() => void saveProviderKey("openai", "")}
                    aria-label="Remove OpenAI API key"
                  >
                    <Trash2 className="size-3.5" />
                    Remove
                  </Button>
                ) : null}
              </div>
            ) : (
              <form
                className="flex items-center gap-2"
                onSubmit={(event) => {
                  event.preventDefault();
                  if (openaiDraft.trim() !== "") void saveProviderKey("openai", openaiDraft);
                }}
              >
                <Input
                  type="password"
                  autoComplete="off"
                  spellCheck={false}
                  placeholder="sk-…"
                  aria-label="OpenAI live voice API key"
                  data-testid="live-voice-openai-input"
                  value={openaiDraft}
                  onChange={(event) => setOpenaiDraft(event.target.value)}
                  className="h-8 w-[240px] font-mono text-[13px]"
                />
                <Button type="submit" size="sm" disabled={openaiDraft.trim() === "" || liveBusy}>
                  Save
                </Button>
              </form>
            )}
          </SettingRow>

          <SettingRow
            label="Gemini API key"
            description={
              geminiLiveKey?.saved
                ? geminiLiveKey.source === "environment"
                  ? "Using GEMINI_API_KEY from this host's environment."
                  : "Saved on this host for Gemini Live. Key values are never shown again."
                : "Host-side key for Gemini Live native audio. Stored on this machine and never synced to phones or cars."
            }
          >
            {geminiLiveKey?.saved ? (
              <div className="flex items-center gap-2">
                <span
                  data-testid="live-voice-gemini-saved"
                  className="flex items-center gap-1.5 text-[13px] text-muted-foreground"
                >
                  <CheckCircle2 className="size-3.5 text-status-success" />
                  Configured
                </span>
                {geminiLiveKey.source === "file" ? (
                  <Button
                    variant="ghost"
                    size="sm"
                    disabled={liveBusy}
                    onClick={() => void saveProviderKey("gemini", "")}
                    aria-label="Remove Gemini API key"
                  >
                    <Trash2 className="size-3.5" />
                    Remove
                  </Button>
                ) : null}
              </div>
            ) : (
              <form
                className="flex items-center gap-2"
                onSubmit={(event) => {
                  event.preventDefault();
                  if (geminiDraft.trim() !== "") void saveProviderKey("gemini", geminiDraft);
                }}
              >
                <Input
                  type="password"
                  autoComplete="off"
                  spellCheck={false}
                  placeholder="AIza…"
                  aria-label="Gemini live voice API key"
                  data-testid="live-voice-gemini-input"
                  value={geminiDraft}
                  onChange={(event) => setGeminiDraft(event.target.value)}
                  className="h-8 w-[240px] font-mono text-[13px]"
                />
                <Button type="submit" size="sm" disabled={geminiDraft.trim() === "" || liveBusy}>
                  Save
                </Button>
              </form>
            )}
          </SettingRow>

          {liveError ? (
            <ErrorNote error={liveError} data-testid="live-voice-error" className="px-4 py-2 text-[13px]" />
          ) : null}
        </SettingsGroup>
      ) : null}
    </>
  );
}
