import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { CheckCircle2, Download, Mic, Radio, Trash2 } from "lucide-react";

import { invoke } from "@tauri-apps/api/core";

import {
  DEFAULT_CODEX_LIVE_MODEL,
  DEFAULT_GEMINI_LIVE_MODEL,
  DEFAULT_OPENAI_LIVE_MODEL,
  liveVoiceSettingsProviderLabel,
  type LiveVoiceCapabilities,
  type LiveVoiceKeyStates,
  type LiveVoiceProvider,
  type LiveVoiceProviderPreference,
  type SpeechKeyState,
} from "../../lib/liveVoiceClient";
import { plainError, type PlainError } from "../../lib/userFacingError";
import {
  VOICE_SETTINGS_CHANGED_EVENT,
  type LocalSttSettingsSnapshot,
  type LocalSttStatus,
  type SttEnginePreference,
  type VoiceCallStatus,
} from "../../lib/voiceCall";
import { Button } from "../ui/button";
import { ErrorNote } from "../ui/ErrorNote";
import { Input } from "../ui/input";
import { SettingRow, SettingsGroup, SettingsHeading } from "./primitives";

interface VoiceStatus {
  readonly available: boolean;
  readonly sttSource: VoiceCallStatus["sttSource"];
  readonly sttEngine?: string;
  readonly localSttAvailable?: boolean;
  readonly speakAvailable: boolean;
  readonly speakReason: string | null;
}

const LOCALE_OPTIONS: ReadonlyArray<{ readonly value: string; readonly label: string }> = [
  { value: "", label: "Auto" },
  { value: "ko-KR", label: "한국어 (Korean)" },
  { value: "en-US", label: "English (US)" },
  { value: "ja-JP", label: "日本語 (Japanese)" },
];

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

function appleSpeechStatusLabel(status: LocalSttStatus): string {
  if (status.appleSpeechAuthorized || status.appleSpeechAuthStatus === "authorized") {
    return "Authorized";
  }
  if (status.appleSpeechAuthStatus === "not_determined") {
    return "Permission required";
  }
  if (status.appleSpeechAuthStatus === "restricted") {
    return "Restricted";
  }
  if (status.appleSpeechAuthStatus === "denied") {
    return "Denied";
  }
  return "Unavailable";
}

function defaultLiveModelForProvider(provider: LiveVoiceProvider | null): string {
  switch (provider) {
    case "gemini":
      return DEFAULT_GEMINI_LIVE_MODEL;
    case "codex":
      return DEFAULT_CODEX_LIVE_MODEL;
    case "openai":
    default:
      return DEFAULT_OPENAI_LIVE_MODEL;
  }
}

function isLiveModelCompatibleWithProvider(model: string, provider: LiveVoiceProvider): boolean {
  const lower = model.trim().toLowerCase();
  const looksGemini = lower.startsWith("gemini") || lower.startsWith("models/gemini");
  return provider === "gemini" ? looksGemini : !looksGemini;
}

function notifyVoiceSettingsChanged(): void {
  if (typeof window !== "undefined") {
    window.dispatchEvent(new Event(VOICE_SETTINGS_CHANGED_EVENT));
  }
}

export function VoiceSection() {
  const mountedRef = useRef(true);
  const localSttInFlightRef = useRef(false);
  const liveInFlightRef = useRef(false);
  const whisperPathDirtyRef = useRef(false);
  const customSttUrlDirtyRef = useRef(false);
  const liveModelDirtyRef = useRef(false);

  const [keyState, setKeyState] = useState<SpeechKeyState | null>(null);
  const [voice, setVoice] = useState<VoiceStatus | null>(null);
  const [draft, setDraft] = useState("");
  const [save, setSave] = useState<SaveState>({ kind: "idle" });

  const [localStt, setLocalStt] = useState<LocalSttStatus | null>(null);
  const [whisperPathDraft, setWhisperPathDraft] = useState("");
  const [customSttUrlDraft, setCustomSttUrlDraft] = useState("");
  const [localSttBusy, setLocalSttBusy] = useState(false);
  const [downloadingModelId, setDownloadingModelId] = useState<string | null>(null);
  const [removingModelId, setRemovingModelId] = useState<string | null>(null);
  const [localSttError, setLocalSttError] = useState<PlainError | null>(null);

  const [liveCaps, setLiveCaps] = useState<LiveVoiceCapabilities | null>(null);
  const [liveKeys, setLiveKeys] = useState<LiveVoiceKeyStates | null>(null);
  const [openaiDraft, setOpenaiDraft] = useState("");
  const [geminiDraft, setGeminiDraft] = useState("");
  const [liveModelDraft, setLiveModelDraft] = useState("");
  const [liveBusy, setLiveBusy] = useState(false);
  const [liveError, setLiveError] = useState<PlainError | null>(null);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  const applyLocalSttSnapshot = useCallback(
    (
      next: LocalSttStatus,
      options?: { readonly syncWhisperPath?: boolean; readonly syncCustomUrl?: boolean },
    ) => {
      if (!mountedRef.current) return;
      setLocalStt(next);
      if (options?.syncWhisperPath || !whisperPathDirtyRef.current) {
        setWhisperPathDraft(next.settings.whisperCliPath ?? "");
        whisperPathDirtyRef.current = false;
      }
      if (options?.syncCustomUrl || !customSttUrlDirtyRef.current) {
        setCustomSttUrlDraft(next.settings.customSttBaseUrl ?? "");
        customSttUrlDirtyRef.current = false;
      }
    },
    [],
  );

  const applyLiveCapsSnapshot = useCallback(
    (next: LiveVoiceCapabilities, options?: { readonly syncModel?: boolean }) => {
      if (!mountedRef.current) return;
      setLiveCaps(next);
      if (options?.syncModel || !liveModelDirtyRef.current) {
        setLiveModelDraft(next.settings.model ?? "");
        liveModelDirtyRef.current = false;
      }
    },
    [],
  );

  const readKeyState = useCallback(async () => {
    try {
      const next = await invoke<SpeechKeyState>("cmd_voice_call_key_state");
      if (mountedRef.current) setKeyState(next);
    } catch {
      if (mountedRef.current) setKeyState((prev) => prev);
    }
  }, []);

  const readStatus = useCallback(async () => {
    try {
      const next = await invoke<VoiceStatus>("cmd_voice_call_status");
      if (mountedRef.current) setVoice(next);
    } catch {
      if (mountedRef.current) setVoice((prev) => prev);
    }
  }, []);

  const readLocalSttStatus = useCallback(
    async (options?: { readonly syncWhisperPath?: boolean; readonly syncCustomUrl?: boolean }) => {
      try {
        const next = await invoke<LocalSttStatus>("cmd_voice_stt_local_status");
        applyLocalSttSnapshot(next, options);
      } catch {
        // Keep the last known snapshot on transient refresh failures instead of unmounting the section.
      }
    },
    [applyLocalSttSnapshot],
  );

  const readLiveCapabilities = useCallback(
    async (options?: { readonly syncModel?: boolean }) => {
      try {
        const next = await invoke<LiveVoiceCapabilities>("cmd_voice_live_capabilities");
        applyLiveCapsSnapshot(next, options);
      } catch {
        // Preserve prior capabilities snapshot on transient refresh errors.
      }
    },
    [applyLiveCapsSnapshot],
  );

  const readLiveKeyStates = useCallback(async () => {
    try {
      const next = await invoke<LiveVoiceKeyStates>("cmd_voice_live_key_states");
      if (mountedRef.current) setLiveKeys(next);
    } catch {
      // Preserve prior key states on transient refresh errors.
    }
  }, []);

  useEffect(() => {
    void readKeyState();
    void readStatus();
    void readLocalSttStatus({ syncWhisperPath: true, syncCustomUrl: true });
    void readLiveCapabilities({ syncModel: true });
    void readLiveKeyStates();
  }, [readKeyState, readLiveCapabilities, readLiveKeyStates, readLocalSttStatus, readStatus]);

  const submit = useCallback(
    async (value: string) => {
      setSave({ kind: "saving" });
      try {
        const next = await invoke<SpeechKeyState>("cmd_voice_call_set_key", { apiKey: value });
        if (!mountedRef.current) return;
        setKeyState(next);
        setDraft("");
        setSave(next.saved ? { kind: "saved", source: "your key" } : { kind: "idle" });
        // A saved key starts paying for speech, so the capability line has to be re-read. The key
        // state itself comes from the save response: re-reading it here would race the write.
        await readStatus();
        void readLiveCapabilities();
        void readLiveKeyStates();
        notifyVoiceSettingsChanged();
      } catch (error) {
        if (!mountedRef.current) return;
        const lead =
          value.trim() === ""
            ? "Couldn't remove the speech API key."
            : "Couldn't save the speech API key.";
        setSave({ kind: "error", error: plainError(error, lead) });
      }
    },
    [readLiveCapabilities, readLiveKeyStates, readStatus],
  );

  const saveLocalSttSettings = useCallback(
    async (patch: Partial<LocalSttSettingsSnapshot>) => {
      if (!localStt || localSttInFlightRef.current) return;
      const next: LocalSttSettingsSnapshot = {
        ...localStt.settings,
        ...patch,
      };
      localSttInFlightRef.current = true;
      setLocalSttBusy(true);
      setLocalSttError(null);
      try {
        const updated = await invoke<LocalSttStatus | undefined>("cmd_voice_stt_set_settings", {
          engine: next.engine,
          locale: next.locale,
          whisperCliPath: next.whisperCliPath,
          whisperModel: next.whisperModel,
          customSttBaseUrl: next.customSttBaseUrl,
        });
        if (!mountedRef.current) return;
        const syncOpts = {
          syncWhisperPath: "whisperCliPath" in patch,
          syncCustomUrl: "customSttBaseUrl" in patch,
        };
        if (updated && typeof updated === "object" && "settings" in updated) {
          applyLocalSttSnapshot(updated, syncOpts);
        } else {
          await readLocalSttStatus(syncOpts);
        }
        await readStatus();
        notifyVoiceSettingsChanged();
      } catch (error) {
        if (mountedRef.current) {
          setLocalSttError(plainError(error, "Couldn't update local dictation settings."));
        }
      } finally {
        localSttInFlightRef.current = false;
        if (mountedRef.current) setLocalSttBusy(false);
      }
    },
    [applyLocalSttSnapshot, localStt, readLocalSttStatus, readStatus],
  );

  const requestAppleSpeechPermission = useCallback(async () => {
    if (localSttInFlightRef.current) return;
    localSttInFlightRef.current = true;
    setLocalSttBusy(true);
    setLocalSttError(null);
    try {
      const updated = await invoke<LocalSttStatus | undefined>(
        "cmd_voice_stt_request_apple_permission",
      );
      if (!mountedRef.current) return;
      if (updated && typeof updated === "object" && "settings" in updated) {
        applyLocalSttSnapshot(updated);
      } else {
        await readLocalSttStatus();
      }
      await readStatus();
      notifyVoiceSettingsChanged();
    } catch (error) {
      if (mountedRef.current) {
        setLocalSttError(plainError(error, "Couldn't request Apple Speech permission."));
      }
    } finally {
      localSttInFlightRef.current = false;
      if (mountedRef.current) setLocalSttBusy(false);
    }
  }, [applyLocalSttSnapshot, readLocalSttStatus, readStatus]);

  const downloadWhisperModel = useCallback(
    async (modelId: string) => {
      if (localSttInFlightRef.current) return;
      localSttInFlightRef.current = true;
      setDownloadingModelId(modelId);
      setLocalSttError(null);
      try {
        await invoke("cmd_voice_stt_download_whisper_model", { modelId });
        if (!mountedRef.current) return;
        await Promise.all([readLocalSttStatus(), readStatus()]);
        notifyVoiceSettingsChanged();
      } catch (error) {
        if (mountedRef.current) {
          setLocalSttError(plainError(error, "Couldn't download the Whisper model."));
        }
      } finally {
        localSttInFlightRef.current = false;
        if (mountedRef.current) setDownloadingModelId(null);
      }
    },
    [readLocalSttStatus, readStatus],
  );

  const removeWhisperModel = useCallback(
    async (modelId: string) => {
      if (localSttInFlightRef.current) return;
      localSttInFlightRef.current = true;
      setRemovingModelId(modelId);
      setLocalSttError(null);
      try {
        const updated = await invoke<LocalSttStatus | undefined>(
          "cmd_voice_stt_remove_whisper_model",
          { modelId },
        );
        if (!mountedRef.current) return;
        if (updated && typeof updated === "object" && "settings" in updated) {
          applyLocalSttSnapshot(updated);
        } else {
          await readLocalSttStatus();
        }
        await readStatus();
        notifyVoiceSettingsChanged();
      } catch (error) {
        if (mountedRef.current) {
          setLocalSttError(plainError(error, "Couldn't remove the Whisper model."));
        }
      } finally {
        localSttInFlightRef.current = false;
        if (mountedRef.current) setRemovingModelId(null);
      }
    },
    [applyLocalSttSnapshot, readLocalSttStatus, readStatus],
  );

  const saveProviderKey = useCallback(
    async (provider: "openai" | "gemini", apiKey: string) => {
      if (liveInFlightRef.current) return;
      liveInFlightRef.current = true;
      setLiveBusy(true);
      setLiveError(null);
      try {
        await invoke("cmd_voice_live_set_provider_key", { provider, apiKey });
        if (!mountedRef.current) return;
        if (provider === "openai") setOpenaiDraft("");
        else setGeminiDraft("");
        await Promise.all([readLiveKeyStates(), readLiveCapabilities()]);
        if (provider === "openai") {
          await Promise.all([readKeyState(), readStatus()]);
        }
        notifyVoiceSettingsChanged();
      } catch (error) {
        if (!mountedRef.current) return;
        const lead =
          apiKey.trim() === ""
            ? provider === "openai"
              ? "Couldn't remove the OpenAI API key."
              : "Couldn't remove the Gemini API key."
            : provider === "openai"
              ? "Couldn't save the OpenAI API key."
              : "Couldn't save the Gemini API key.";
        setLiveError(plainError(error, lead));
      } finally {
        liveInFlightRef.current = false;
        if (mountedRef.current) setLiveBusy(false);
      }
    },
    [readKeyState, readLiveCapabilities, readLiveKeyStates, readStatus],
  );

  const saveLiveSettings = useCallback(
    async (
      next: {
        readonly provider: LiveVoiceProviderPreference;
        readonly voice: string | null;
        readonly model: string | null;
      },
      options?: { readonly syncModel?: boolean },
    ) => {
      if (liveInFlightRef.current) return;
      liveInFlightRef.current = true;
      setLiveBusy(true);
      setLiveError(null);
      try {
        await invoke("cmd_voice_live_set_settings", next);
        if (!mountedRef.current) return;
        await readLiveCapabilities({ syncModel: options?.syncModel });
        notifyVoiceSettingsChanged();
      } catch (error) {
        if (mountedRef.current) {
          setLiveError(plainError(error, "Couldn't update live voice settings."));
        }
      } finally {
        liveInFlightRef.current = false;
        if (mountedRef.current) setLiveBusy(false);
      }
    },
    [readLiveCapabilities],
  );

  const saved = keyState?.saved === true;
  const codex = voice?.sttSource === "codex";
  const localActive =
    voice?.sttSource === "apple_speech" ||
    voice?.sttSource === "whisper_cli" ||
    voice?.sttSource === "local_server";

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
  const savedLiveModel = liveCaps?.settings.model ?? "";
  const liveModelDirty = liveModelDraft.trim() !== savedLiveModel;
  liveModelDirtyRef.current = liveModelDirty;
  const defaultLiveModelPlaceholder =
    voiceProviderCapability?.model && voiceProviderCapability.model !== liveCaps?.settings.model
      ? voiceProviderCapability.model
      : defaultLiveModelForProvider(voiceProviderCapability?.provider ?? activeLiveProvider);

  const liveBadgeText = activeLiveProvider ? liveVoiceSettingsProviderLabel(activeLiveProvider) : "Turn-by-turn fallback";
  const showLiveSection = liveCaps !== null || liveKeys !== null;

  const handleProviderChange = (nextProvider: LiveVoiceProviderPreference) => {
    const nextCap =
      nextProvider === "auto"
        ? liveCaps?.providers.find((entry) => entry.provider === liveCaps.defaultProvider) ?? liveCaps?.providers[0] ?? null
        : liveCaps?.providers.find((entry) => entry.provider === nextProvider) ?? null;
    const keepVoice =
      liveCaps?.settings.voice && nextCap?.voices.includes(liveCaps.settings.voice) ? liveCaps.settings.voice : null;
    const currentModel = liveCaps?.settings.model ?? null;
    const keepModel =
      currentModel &&
      (nextProvider === "auto" || isLiveModelCompatibleWithProvider(currentModel, nextProvider))
        ? currentModel
        : null;
    void saveLiveSettings(
      {
        provider: nextProvider,
        voice: keepVoice,
        model: keepModel,
      },
      { syncModel: keepModel !== currentModel },
    );
  };

  const handleVoiceChange = (value: string) => {
    void saveLiveSettings({
      provider: selectedProvider,
      voice: value.trim() === "" ? null : value,
      model: liveCaps?.settings.model ?? null,
    });
  };

  const handleLiveModelSave = () => {
    const trimmed = liveModelDraft.trim();
    void saveLiveSettings(
      {
        provider: selectedProvider,
        voice: liveCaps?.settings.voice ?? null,
        model: trimmed === "" ? null : trimmed,
      },
      { syncModel: true },
    );
  };

  const openaiLiveKey = liveKeys?.openai ?? null;
  const geminiLiveKey = liveKeys?.gemini ?? null;

  const selectedLocale = localStt?.settings.locale ?? "";
  const hasCustomLocale =
    selectedLocale !== "" && !LOCALE_OPTIONS.some((option) => option.value === selectedLocale);
  const localSttActionsLocked = localSttBusy || downloadingModelId !== null || removingModelId !== null;
  const whisperPathDirty = whisperPathDraft.trim() !== (localStt?.settings.whisperCliPath ?? "");
  const customSttUrlDirty = customSttUrlDraft.trim() !== (localStt?.settings.customSttBaseUrl ?? "");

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
                : localActive
                  ? "Not needed for dictation: local on-device speech recognition is active. A key only replaces cloud dictation."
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

      {localStt !== null ? (
        <SettingsGroup
          title="Local Dictation (STT)"
          description="Transcribe speech locally without sending audio to the cloud. Works offline with Apple Speech, Whisper CLI, or a local OpenAI-compatible STT server."
        >
          <SettingRow
            label="Dictation engine"
            description="Auto prefers on-device Apple Speech, local Whisper CLI, or a configured localhost STT server before falling back to cloud dictation."
          >
            <select
              aria-label="Dictation engine"
              data-testid="local-stt-engine-select"
              value={localStt.settings.engine}
              disabled={localSttActionsLocked}
              onChange={(event) =>
                void saveLocalSttSettings({ engine: event.target.value as SttEnginePreference })
              }
              className="h-8 w-[240px] rounded-md border border-input bg-background px-3 text-[13px] focus:outline-none focus:ring-1 focus:ring-ring"
            >
              <option value="auto">Auto (Local first)</option>
              {localStt.appleSpeechSupported || localStt.settings.engine === "apple_speech" ? (
                <option value="apple_speech" disabled={!localStt.appleSpeechSupported}>
                  Apple Speech (On-Device)
                </option>
              ) : null}
              <option value="whisper_cli">Local Whisper CLI</option>
              <option value="openai">OpenAI / Custom STT</option>
              <option value="codex">Codex sign-in</option>
            </select>
          </SettingRow>

          <SettingRow
            label="Language"
            description="Hint the dictation language for faster, more accurate local transcription."
          >
            <select
              aria-label="Dictation language"
              data-testid="local-stt-locale-select"
              value={selectedLocale}
              disabled={localSttActionsLocked}
              onChange={(event) =>
                void saveLocalSttSettings({ locale: event.target.value.trim() === "" ? null : event.target.value })
              }
              className="h-8 w-[240px] rounded-md border border-input bg-background px-3 text-[13px] focus:outline-none focus:ring-1 focus:ring-ring"
            >
              {LOCALE_OPTIONS.map((option) => (
                <option key={option.value || "auto"} value={option.value}>
                  {option.label}
                </option>
              ))}
              {hasCustomLocale ? <option value={selectedLocale}>{selectedLocale}</option> : null}
            </select>
          </SettingRow>

          {localStt.appleSpeechSupported ? (
            <SettingRow
              label="Apple Speech"
              description="Built-in macOS on-device speech recognition with zero extra download."
            >
              <div className="flex items-center gap-2">
                <span
                  data-testid="apple-speech-auth-badge"
                  className="inline-flex items-center gap-1.5 rounded-full border border-border bg-background px-2.5 py-0.5 text-[12px] font-medium text-foreground"
                >
                  {localStt.appleSpeechAuthorized ? (
                    <CheckCircle2 className="size-3 text-status-success" aria-hidden />
                  ) : null}
                  {appleSpeechStatusLabel(localStt)}
                </span>
                {localStt.appleSpeechAuthStatus === "not_determined" ? (
                  <Button
                    type="button"
                    size="sm"
                    variant="secondary"
                    data-testid="apple-speech-grant-button"
                    disabled={localSttActionsLocked}
                    onClick={() => void requestAppleSpeechPermission()}
                  >
                    Grant Apple Speech
                  </Button>
                ) : null}
              </div>
            </SettingRow>
          ) : null}

          <SettingRow
            label="Local Whisper (On-Demand, 0 KB in app bundle)"
            description={
              localStt.whisperCliFound
                ? `Detected whisper-cli at ${localStt.whisperCliPath ?? "PATH"}.`
                : "whisper-cli not detected. Install via `brew install whisper-cpp` or set a custom binary path."
            }
          >
            <form
              className="flex items-center gap-2"
              onSubmit={(event) => {
                event.preventDefault();
                if (localSttActionsLocked || !whisperPathDirty) return;
                void saveLocalSttSettings({
                  whisperCliPath: whisperPathDraft.trim() === "" ? null : whisperPathDraft.trim(),
                });
              }}
            >
              <Input
                type="text"
                autoComplete="off"
                spellCheck={false}
                placeholder="/opt/homebrew/bin/whisper-cli"
                aria-label="Whisper CLI path"
                data-testid="whisper-cli-path-input"
                disabled={localSttActionsLocked}
                value={whisperPathDraft}
                onChange={(event) => {
                  whisperPathDirtyRef.current =
                    event.target.value.trim() !== (localStt.settings.whisperCliPath ?? "");
                  setWhisperPathDraft(event.target.value);
                }}
                className="h-8 w-[240px] font-mono text-[13px]"
              />
              <Button
                type="submit"
                size="sm"
                data-testid="whisper-cli-path-save"
                disabled={localSttActionsLocked || !whisperPathDirty}
              >
                Save
              </Button>
            </form>
          </SettingRow>

          {localStt.models.length > 0 ? (
            <div className="border-b border-border/50 px-4 py-3.5 last:border-b-0">
              <div className="mb-2 flex items-center justify-between gap-2">
                <div>
                  <div className="text-[14px] font-medium leading-5 text-foreground">Whisper models</div>
                  <div className="mt-0.5 text-[13px] leading-[19px] text-muted-foreground">
                    Models are downloaded on demand to{" "}
                    <span className="font-mono text-[12px]">{localStt.modelsDir}</span>.
                  </div>
                </div>
                <span
                  data-testid="whisper-cli-status"
                  className="text-[12px] text-muted-foreground"
                >
                  {localStt.whisperCliFound ? "whisper-cli ready" : "whisper-cli missing"}
                </span>
              </div>
              <div role="radiogroup" aria-label="Whisper models" className="flex flex-col gap-2">
                {localStt.models.map((model) => {
                  const selected = localStt.settings.whisperModel === model.id;
                  const isDownloading = downloadingModelId === model.id;
                  const isRemoving = removingModelId === model.id;
                  return (
                    <div
                      key={model.id}
                      data-testid={`whisper-model-row-${model.id}`}
                      className="flex items-center justify-between gap-3 rounded-lg border border-border/60 bg-background/60 px-3 py-2"
                    >
                      <label className="flex min-w-0 flex-1 cursor-pointer items-center gap-2.5">
                        <input
                          type="radio"
                          name="local-whisper-model"
                          data-testid={`whisper-model-radio-${model.id}`}
                          checked={selected}
                          disabled={localSttActionsLocked}
                          onChange={() => void saveLocalSttSettings({ whisperModel: model.id })}
                          className="accent-primary"
                        />
                        <div className="min-w-0">
                          <div className="flex items-center gap-2 text-[13px] font-medium text-foreground">
                            <span>{model.label}</span>
                            <span className="text-[12px] font-normal text-muted-foreground">
                              {model.sizeMb} MB
                            </span>
                            {model.installed ? (
                              <span className="inline-flex items-center gap-1 text-[11px] font-medium text-status-success">
                                <CheckCircle2 className="size-3" aria-hidden />
                                Installed
                              </span>
                            ) : null}
                          </div>
                          <div className="truncate font-mono text-[11px] text-muted-foreground">
                            {model.fileName}
                          </div>
                        </div>
                      </label>
                      <div className="shrink-0">
                        {model.installed ? (
                          <Button
                            type="button"
                            variant="ghost"
                            size="sm"
                            aria-label={`Remove ${model.label}`}
                            data-testid={`whisper-model-remove-${model.id}`}
                            disabled={localSttActionsLocked}
                            onClick={() => void removeWhisperModel(model.id)}
                          >
                            <Trash2 className="size-3.5" aria-hidden />
                            {isRemoving ? "Removing…" : "Remove"}
                          </Button>
                        ) : (
                          <Button
                            type="button"
                            variant="secondary"
                            size="sm"
                            aria-label={`Download ${model.label}`}
                            data-testid={`whisper-model-download-${model.id}`}
                            disabled={localSttActionsLocked}
                            onClick={() => void downloadWhisperModel(model.id)}
                          >
                            <Download className="size-3.5" aria-hidden />
                            {isDownloading ? "Downloading…" : "Download"}
                          </Button>
                        )}
                      </div>
                    </div>
                  );
                })}
              </div>
            </div>
          ) : null}

          <SettingRow
            label="Local / Custom STT URL"
            description="OpenAI-compatible transcription endpoint (e.g. whisper-server or mlx-whisper). Localhost URLs work without an API key."
          >
            <form
              className="flex items-center gap-2"
              onSubmit={(event) => {
                event.preventDefault();
                if (localSttActionsLocked || !customSttUrlDirty) return;
                void saveLocalSttSettings({
                  customSttBaseUrl: customSttUrlDraft.trim() === "" ? null : customSttUrlDraft.trim(),
                });
              }}
            >
              <Input
                type="url"
                autoComplete="off"
                spellCheck={false}
                placeholder="http://127.0.0.1:8080/v1"
                aria-label="Local or custom STT base URL"
                data-testid="local-stt-custom-url-input"
                disabled={localSttActionsLocked}
                value={customSttUrlDraft}
                onChange={(event) => {
                  customSttUrlDirtyRef.current =
                    event.target.value.trim() !== (localStt.settings.customSttBaseUrl ?? "");
                  setCustomSttUrlDraft(event.target.value);
                }}
                className="h-8 w-[240px] font-mono text-[13px]"
              />
              <Button
                type="submit"
                size="sm"
                data-testid="local-stt-custom-url-save"
                disabled={localSttActionsLocked || !customSttUrlDirty}
              >
                Save
              </Button>
            </form>
          </SettingRow>

          {localSttError ? (
            <ErrorNote error={localSttError} data-testid="local-stt-error" className="px-4 py-2 text-[13px]" />
          ) : null}
        </SettingsGroup>
      ) : null}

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
            label="Model override"
            description="Optional realtime model ID override. Leave blank to use the active provider's default model."
          >
            <form
              className="flex items-center gap-2"
              onSubmit={(event) => {
                event.preventDefault();
                if (liveModelDirty) handleLiveModelSave();
              }}
            >
              <Input
                type="text"
                autoComplete="off"
                spellCheck={false}
                placeholder={defaultLiveModelPlaceholder}
                aria-label="Live voice model override"
                data-testid="live-voice-model-input"
                value={liveModelDraft}
                disabled={liveBusy || !liveCaps}
                onChange={(event) => setLiveModelDraft(event.target.value)}
                className="h-8 w-[240px] font-mono text-[13px]"
              />
              <Button
                type="submit"
                size="sm"
                data-testid="live-voice-model-save"
                disabled={liveBusy || !liveCaps || !liveModelDirty}
              >
                Save
              </Button>
            </form>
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
