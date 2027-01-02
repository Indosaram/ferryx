// The phone's push service in tests (jest/setup.ts puts it in place of modules/ferryx-push).
import type { Push, PushPermission, PushTap } from "../../../../modules/ferryx-push";

type Listener = (event?: unknown) => void;
const start = () => ({
  provider: "apns" as Push["provider"],
  permission: "granted" as PushPermission,
  /** What the person answers the system's question with. */
  answer: "granted" as PushPermission,
  token: "token-1",
  tokenError: null as string | null,
  captured: false,
  tap: null as PushTap | null,
  keys: new Map<string, string>(),
  calls: [] as string[],
});

const listeners = new Map<string, Set<Listener>>();
export const phonePush = Object.assign(start(), {
  reset: () => {
    listeners.clear();
    Object.assign(phonePush, start());
  },
  emit: (event: "token" | "tap" | "captured", value?: unknown) => [...(listeners.get(event) ?? [])].forEach((listener) => listener(value)),
});

let made = 0;
export const push = {
  get provider() {
    return phonePush.provider;
  },
  permission: async () => phonePush.permission,
  askPermission: async () => {
    phonePush.calls.push("ask");
    if (phonePush.permission === "ask") phonePush.permission = phonePush.answer;
    return phonePush.permission;
  },
  token: async () => {
    if (phonePush.tokenError) throw new Error(phonePush.tokenError);
    return { token: phonePush.token, sandbox: false };
  },
  ensureSealKey: async (grant: string) => {
    const key = phonePush.keys.get(grant) ?? `key-${++made}`;
    phonePush.keys.set(grant, key);
    return key;
  },
  resetLedger: async (grant: string) => void phonePush.calls.push(`reset ${grant}`),
  forgetSealKey: async (grant: string) => void phonePush.keys.delete(grant),
  takeTap: async () => {
    const { tap } = phonePush;
    phonePush.tap = null;
    return tap;
  },
  captured: async () => phonePush.captured,
  openSettings: async () => void phonePush.calls.push("settings"),
  addListener: (event: string, listener: Listener) => {
    const known = listeners.get(event) ?? new Set();
    listeners.set(event, known.add(listener));
    return { remove: () => void known.delete(listener) };
  },
};
