// The mail settings that an open message depends on, as the engine keeps them for every Ferryx app.
import { useCallback, useEffect, useMemo, useSyncExternalStore } from "react";

import type { BodyRequest } from "../../../../../packages/mail-html/src/request";
import { DEFAULT_TOOLBAR_CONFIG, sanitizeConfig, type ToolbarConfig } from "../../../../../ui/src/mail/app/utils/toolbarConfig";
import { type BehaviorPrefs, DEFAULT_BEHAVIOR_PREFS, parseBehaviorPrefs } from "../../../../../ui/src/mail/settings/mail_behavior_prefs";
import { type MailStore, useMailStore } from "../data";
import { useNotices } from "./Notices";
import { readerWords } from "./words";

type Stored = { raw: string | null; state: "reading" | "ready" | "failed" };
type Setting = {
  get(): Stored;
  subscribe(listener: () => void): () => void;
  read(): Promise<void>;
  /** Shows the change at once and saves one after the other. Rejects when it could not be saved, and takes it back. */
  change(edit: (now: string | null) => string): Promise<void>;
};

/** One copy of each setting for every screen of a store. */
const settings = new WeakMap<MailStore, Map<string, Setting>>();

function settingOf(store: MailStore, key: string): Setting {
  const all = settings.get(store) ?? new Map<string, Setting>();
  settings.set(store, all);
  const known = all.get(key);
  if (known) return known;
  const listeners = new Set<() => void>();
  let stored: Stored = { raw: null, state: "reading" };
  let writes = 0;
  let saving: Promise<unknown> = Promise.resolve();
  const show = (raw: string | null, state: Stored["state"] = "ready") => {
    if (raw === stored.raw && state === stored.state) return;
    stored = { raw, state };
    for (const listener of [...listeners]) listener();
  };
  const setting: Setting = {
    get: () => stored,
    subscribe(listener) {
      listeners.add(listener);
      return () => listeners.delete(listener);
    },
    async read() {
      const before = writes;
      try {
        const next = await store.source.call("GetAppSetting", key);
        // What was chosen here meanwhile is newer.
        if (before === writes) show(next);
      } catch (error) {
        if (stored.state === "reading") show(null, "failed");
        throw error;
      }
    },
    async change(edit) {
      const before = stored.raw;
      const mine = ++writes;
      const shown = edit(before);
      show(shown);
      const saved = saving.then(async () => {
        // Another device may have changed another part of the same setting.
        const next = edit(await store.source.call("GetAppSetting", key));
        await store.source.call("SetAppSetting", key, next);
        if (mine === writes) show(next);
      });
      saving = saved.catch(() => undefined);
      try {
        await saved;
      } catch (error) {
        if (mine === writes) await setting.read().catch(() => show(before));
        throw error;
      }
    },
  };
  all.set(key, setting);
  return setting;
}

export type SettingState = { state: Stored["state"]; retry: () => void };

/** `parse` gets null until the setting was read, and answers anything unreadable with its default. */
export function useSetting<T>(key: string, parse: (raw: unknown) => T): [T, (edit: (now: T) => T) => void, SettingState] {
  const store = useMailStore();
  const setting = settingOf(store, key);
  const { fail } = useNotices();
  const { raw, state } = useSyncExternalStore(setting.subscribe, setting.get);
  const retry = useCallback(() => void setting.read().catch((error: unknown) => console.warn(`[mail] the setting ${key} was not read`, error)), [setting, key]);
  useEffect(() => {
    retry();
    return store.onEvent((event) => {
      if (event.kind === "behaviorPrefsChanged") retry();
    });
  }, [store, retry]);
  const value = useMemo(() => read(raw, parse), [raw, parse]);
  return [value, (edit) => void setting.change((now) => JSON.stringify(edit(read(now, parse)))).catch(() => fail(readerWords.errors.setting)), { state, retry }];
}

function read<T>(raw: string | null, parse: (raw: unknown) => T): T {
  try {
    return parse(raw === null ? null : JSON.parse(raw));
  } catch {
    return parse(null);
  }
}

const record = (raw: unknown): Record<string, unknown> => (typeof raw === "object" && raw !== null ? (raw as Record<string, unknown>) : {});

export type Reading = Pick<BodyRequest, "blockImages" | "blockTrackers" | "fontFamily" | "fontSize">;

/** Everything is blocked unless the setting clearly says otherwise. */
export function readingOf(raw: unknown): Reading {
  const { block_remote_images: images, block_trackers: trackers, email_body_font_family: family, email_body_font_size: size } = record(raw);
  const points = Number(size);
  return {
    blockImages: images !== false && images !== "false",
    blockTrackers: trackers !== false && trackers !== "false",
    fontFamily: family === "Georgia" || family === "Courier New" ? family : "system-ui",
    fontSize: points >= 10 && points <= 24 ? points : 14,
  };
}
export const useReading = (): Reading => useSetting("mail_behavior_prefs", readingOf)[0];

/** Every mail preference, which the desktop app keeps in the same setting. What this app does not know stays as it is. */
export function useBehavior() {
  const [stored, change, { state, retry }] = useSetting("mail_behavior_prefs", record);
  const prefs = useMemo(() => parseBehaviorPrefs(JSON.stringify(stored)) ?? DEFAULT_BEHAVIOR_PREFS, [stored]);
  const set = <Key extends keyof BehaviorPrefs>(key: Key, value: BehaviorPrefs[Key]) =>
    change((now) => ({ ...now, version: 1, revision: (Number(now.revision) || 0) + 1, [key]: value }));
  return { prefs, set, state, retry };
}

const toolbarOf = (raw: unknown): ToolbarConfig => (raw === null ? DEFAULT_TOOLBAR_CONFIG : sanitizeConfig(raw));
export const useToolbar = () => useSetting("toolbar_config", toolbarOf);

export type TranslationChoice = { provider: string; defaultTargetLang: string | null; alwaysTranslateFrom: readonly string[] };
export function translationChoiceOf(raw: unknown): TranslationChoice {
  const { provider, defaultTargetLang: target, alwaysTranslateFrom: always } = record(raw);
  return {
    provider: typeof provider === "string" ? provider : "byok",
    defaultTargetLang: typeof target === "string" ? target : null,
    alwaysTranslateFrom: Array.isArray(always) ? always.filter((code) => typeof code === "string") : [],
  };
}
export const useTranslationChoice = () => useSetting("translation_config", translationChoiceOf);
