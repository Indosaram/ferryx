import { mailError } from "./errors";
import type { MailStore } from "./store";

/** The mail settings that decide how new mail is told. */
export type Behavior = { notices: boolean; sound: boolean; badge: boolean };
const DEFAULT: Behavior = { notices: true, sound: true, badge: true };

export function parseBehavior(stored: unknown): Behavior {
  let prefs: unknown = stored;
  try {
    if (typeof stored === "string") prefs = JSON.parse(stored);
  } catch {
    return DEFAULT;
  }
  if (typeof prefs !== "object" || prefs === null) return DEFAULT;
  const flag = (name: string) => (prefs as Record<string, unknown>)[name] !== false;
  return { notices: flag("desktop_notifications"), sound: flag("sound_enabled"), badge: flag("unread_badge_enabled") };
}

/** Plays one sound for new mail that arrives while the app is open, unless the settings say no. */
export function soundForNewMail(store: MailStore, play: () => void): () => void {
  return store.onArrival(() => {
    store.source.call("GetAppSetting", "mail_behavior_prefs").then(
      (stored) => parseBehavior(stored).sound && play(),
      (error: unknown) => console.warn("[mail] the sound setting could not be read", mailError(error).code),
    );
  });
}
