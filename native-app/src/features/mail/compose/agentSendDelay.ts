// Agent Send Delay setting parser & controller (Contract §7b + §8 defect fixes).
import { mailError } from "../data/errors";
import type { SettingsTransport } from "./ports";

export const AGENT_SEND_DELAY_KEY = "agent.mail_send_delay_seconds";
export const AGENT_SEND_DELAY_OPTIONS = [10, 20, 30, 60] as const;
export type AgentSendDelayOption = (typeof AGENT_SEND_DELAY_OPTIONS)[number];
export const AGENT_SEND_DELAY_DEFAULT: AgentSendDelayOption = 30;

const ALLOWED_SET: ReadonlySet<number> = new Set(AGENT_SEND_DELAY_OPTIONS);
const STRICT_DIGITS = /^\d+$/;

/**
 * Strictly parses a stored setting value into an allowed `AgentSendDelayOption`.
 * Fixes Contract §8 defect: rejects trailing garbage like `"10abc"`.
 * CHECK: Contract §7b describes `JSON.parse(resultJson)` returning a string, whereas
 * `native-app/src/features/mail/data/behavior.ts` receives an already-parsed value from
 * `MailSource.call("GetAppSetting", ...)`. This parser accepts either a raw JSON-encoded
 * string or an already-decoded string/number.
 */
export function parseAgentSendDelay(raw: unknown): AgentSendDelayOption {
  let candidate: unknown = raw;

  if (typeof candidate === "string") {
    const trimmed = candidate.trim();
    // Unwrap one layer of JSON string encoding if present (e.g. `"\"20\""`).
    if (trimmed.startsWith('"') && trimmed.endsWith('"')) {
      try {
        candidate = JSON.parse(trimmed);
      } catch {
        return AGENT_SEND_DELAY_DEFAULT;
      }
    }
  }

  let parsed: number | null = null;
  if (typeof candidate === "string") {
    const trimmed = candidate.trim();
    if (!STRICT_DIGITS.test(trimmed)) return AGENT_SEND_DELAY_DEFAULT;
    parsed = Number(trimmed);
  } else if (typeof candidate === "number" && Number.isInteger(candidate)) {
    parsed = candidate;
  }

  if (parsed !== null && ALLOWED_SET.has(parsed)) {
    return parsed as AgentSendDelayOption;
  }
  return AGENT_SEND_DELAY_DEFAULT;
}

export interface AgentSendDelayState {
  readonly value: AgentSendDelayOption;
  readonly loading: boolean;
  readonly saving: boolean;
  readonly errorCode: string | null;
}

export interface AgentSendDelayController {
  get(): AgentSendDelayState;
  subscribe(listener: () => void): () => void;
  load(): Promise<void>;
  select(next: AgentSendDelayOption): Promise<boolean>;
  dispose(): void;
}

export function createAgentSendDelayController(
  transport: SettingsTransport,
): AgentSendDelayController {
  const listeners = new Set<() => void>();
  let state: AgentSendDelayState = {
    value: AGENT_SEND_DELAY_DEFAULT,
    loading: false,
    saving: false,
    errorCode: null,
  };
  // Generation counter ensures a slow initial load never overwrites a newer user edit (fixes §8 defect).
  let generation = 0;
  let disposed = false;

  const notify = () => {
    for (const listener of [...listeners]) listener();
  };

  return {
    get: () => state,
    subscribe(listener) {
      listeners.add(listener);
      return () => {
        listeners.delete(listener);
      };
    },

    async load(): Promise<void> {
      if (disposed) return;
      const myGen = ++generation;
      state = { ...state, loading: true };
      notify();

      try {
        const stored = await transport.getAppSetting(AGENT_SEND_DELAY_KEY);
        if (disposed || myGen !== generation) return;
        state = {
          value: parseAgentSendDelay(stored),
          loading: false,
          saving: false,
          errorCode: null,
        };
        notify();
      } catch {
        // Contract §7b: read failure silently keeps default `30`.
        if (disposed || myGen !== generation) return;
        state = {
          ...state,
          value: AGENT_SEND_DELAY_DEFAULT,
          loading: false,
        };
        notify();
      }
    },

    async select(next: AgentSendDelayOption): Promise<boolean> {
      // Block edits while initial load or a save is in flight (fixes Contract §8 defect).
      if (disposed || state.loading || state.saving) return false;
      if (!ALLOWED_SET.has(next)) return false;

      const previous = state.value;
      const myGen = ++generation;
      // Optimistic update (Contract §7b).
      state = {
        value: next,
        loading: false,
        saving: true,
        errorCode: null,
      };
      notify();

      try {
        await transport.setAppSetting(AGENT_SEND_DELAY_KEY, String(next));
        if (disposed || myGen !== generation) return true;
        state = { ...state, saving: false, errorCode: null };
        notify();
        return true;
      } catch (error) {
        if (disposed || myGen !== generation) return false;
        // Revert to previous value and surface error (Contract §7b).
        state = {
          value: previous,
          loading: false,
          saving: false,
          errorCode: mailError(error).code,
        };
        notify();
        return false;
      }
    },

    dispose() {
      disposed = true;
      listeners.clear();
    },
  };
}
