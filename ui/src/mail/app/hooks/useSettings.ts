import {
  useCallback,
  useEffect,
  useRef,
  useState,
  type PointerEvent as ReactPointerEvent,
} from "react";
import * as api from "../api";
import { getMailItem, MAIL_BEHAVIOR_PREFS_CACHE_STORAGE_KEY, MAIL_DENSITY_STORAGE_KEY, MAIL_SIDEBAR_COLLAPSED_STORAGE_KEY } from "@/lib/storageKeys";

export type EmailBodyFontFamily = "system-ui" | "Georgia" | "Courier New";
export type NotificationPreview = "sender_subject" | "sender_only" | "generic";

export interface MailBehaviorPrefs {
  readonly version: number;
  readonly revision: number;
  readonly sidebar_width: number;
  readonly email_list_width: number;
  readonly block_remote_images: boolean;
  readonly block_trackers: boolean;
  readonly desktop_notifications: boolean;
  readonly notification_preview: NotificationPreview;
  readonly unread_badge_enabled: boolean;
  readonly muted_thread_ids: readonly string[];
  readonly sound_enabled: boolean;
  readonly undo_send_delay: number;
  readonly auto_save_drafts: boolean;
  readonly sync_interval: number;
  readonly font_size: number;
  /** The mail language the user chose explicitly; null follows the app language. */
  readonly language: "en" | "ko" | null;
  readonly analytics_enabled: boolean;
  readonly email_body_font_family: EmailBodyFontFamily;
  readonly email_body_font_size: number;
}

export interface UseSettingsReturn {
  readonly syncInterval: number;
  readonly setSyncInterval: (value: number) => void;
  readonly sidebarWidth: number;
  readonly setSidebarWidth: (value: number) => void;
  readonly sidebarCollapsed: boolean;
  readonly setSidebarCollapsed: (value: boolean) => void;
  readonly isResizing: boolean;
  readonly handleResizeMouseDown: (event: ReactPointerEvent) => void;
  readonly emailListWidth: number;
  readonly setEmailListWidth: (value: number) => void;
  readonly isEmailListResizing: boolean;
  readonly handleEmailListResizeMouseDown: (event: ReactPointerEvent) => void;
  readonly showSettings: boolean;
  readonly openSettings: () => void;
  readonly closeSettings: () => void;
  readonly fontSize: number;
  readonly setFontSize: (value: number) => void;
  readonly density: 'comfortable' | 'compact';
  readonly setDensity: (value: 'comfortable' | 'compact') => void;
  readonly desktopNotifications: boolean;
  readonly setDesktopNotifications: (value: boolean) => void;
  readonly soundEnabled: boolean;
  readonly setSoundEnabled: (value: boolean) => void;
  readonly autoSaveDrafts: boolean;
  readonly setAutoSaveDrafts: (value: boolean) => void;
  readonly blockRemoteImages: boolean;
  readonly setBlockRemoteImages: (value: boolean) => void;
  readonly blockTrackers: boolean;
  readonly setBlockTrackers: (value: boolean) => void;
  readonly undoSendDelay: number;
  readonly setUndoSendDelay: (value: number) => void;
  readonly analyticsEnabled: boolean;
  readonly setAnalyticsEnabled: (value: boolean) => void;
  readonly emailBodyFontFamily: EmailBodyFontFamily;
  readonly emailBodyFontSize: number;
}

const BEHAVIOR_PREFS_KEY = "mail_behavior_prefs";
const BEHAVIOR_PREFS_CACHE_KEY = MAIL_BEHAVIOR_PREFS_CACHE_STORAGE_KEY;
const EMAIL_LIST_WIDTH_MIN = 280;
const EMAIL_LIST_WIDTH_MAX = 600;
const DEFAULT_PREFS: MailBehaviorPrefs = {
  version: 1,
  revision: 0,
  sidebar_width: 240, // Matches test fallback to 240
  email_list_width: 350, // Matches test fallback to 350
  block_remote_images: true,
  block_trackers: true,
  desktop_notifications: true,
  notification_preview: "sender_subject",
  unread_badge_enabled: true,
  muted_thread_ids: [],
  sound_enabled: true,
  undo_send_delay: 5,
  auto_save_drafts: true,
  sync_interval: 15,
  font_size: 14,
  language: null,
  analytics_enabled: true,
  email_body_font_family: "system-ui",
  email_body_font_size: 14,
};

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function readNumber(
  source: Record<string, unknown>,
  key: string,
  fallback: number,
  minimum: number,
  maximum: number,
): number {
  const value = source[key];
  const parsed = typeof value === "number" ? value : typeof value === "string" ? Number(value) : Number.NaN;
  return Number.isFinite(parsed) && parsed >= minimum && parsed <= maximum ? parsed : fallback;
}

function readBoolean(source: Record<string, unknown>, key: string, fallback: boolean): boolean {
  const value = source[key];
  if (typeof value === "boolean") return value;
  if (value === "true") return true;
  if (value === "false") return false;
  return fallback;
}

export function parseMailBehaviorPrefs(raw: string | null): MailBehaviorPrefs {
  if (!raw) return DEFAULT_PREFS;

  let parsed: unknown;
  try {
    parsed = JSON.parse(raw);
  } catch (error) {
    if (error instanceof SyntaxError) return DEFAULT_PREFS;
    throw error;
  }
  if (!isRecord(parsed)) return DEFAULT_PREFS;

  const language = parsed.language === "ko" || parsed.language === "en" ? parsed.language : null;
  const fontFamily =
    parsed.email_body_font_family === "Georgia" || parsed.email_body_font_family === "Courier New"
      ? parsed.email_body_font_family
      : "system-ui";
  const rawSyncInterval =
    typeof parsed.sync_interval === "number"
      ? parsed.sync_interval
      : DEFAULT_PREFS.sync_interval;
  const migratedSyncInterval =
    rawSyncInterval > 60 && rawSyncInterval % 60 === 0
      ? rawSyncInterval / 60
      : rawSyncInterval;
  const syncInterval = [5, 15, 30, 60].includes(migratedSyncInterval)
    ? migratedSyncInterval
    : DEFAULT_PREFS.sync_interval;

  return {
    version: 1,
    revision: readNumber(parsed, "revision", DEFAULT_PREFS.revision, 0, Number.MAX_SAFE_INTEGER),
    sidebar_width: readNumber(parsed, "sidebar_width", DEFAULT_PREFS.sidebar_width, 200, 400),
    email_list_width: readNumber(parsed, "email_list_width", DEFAULT_PREFS.email_list_width, EMAIL_LIST_WIDTH_MIN, EMAIL_LIST_WIDTH_MAX),
    block_remote_images: readBoolean(parsed, "block_remote_images", DEFAULT_PREFS.block_remote_images),
    block_trackers: readBoolean(parsed, "block_trackers", DEFAULT_PREFS.block_trackers),
    desktop_notifications: readBoolean(parsed, "desktop_notifications", DEFAULT_PREFS.desktop_notifications),
    notification_preview:
      parsed.notification_preview === "sender_only" || parsed.notification_preview === "generic"
        ? parsed.notification_preview
        : "sender_subject",
    unread_badge_enabled: readBoolean(parsed, "unread_badge_enabled", DEFAULT_PREFS.unread_badge_enabled),
    muted_thread_ids: Array.isArray(parsed.muted_thread_ids)
      ? parsed.muted_thread_ids.filter((item): item is string => typeof item === "string")
      : [],
    sound_enabled: readBoolean(parsed, "sound_enabled", DEFAULT_PREFS.sound_enabled),
    undo_send_delay: readNumber(parsed, "undo_send_delay", DEFAULT_PREFS.undo_send_delay, 0, 30),
    auto_save_drafts: readBoolean(parsed, "auto_save_drafts", DEFAULT_PREFS.auto_save_drafts),
    sync_interval: syncInterval,
    font_size: readNumber(parsed, "font_size", DEFAULT_PREFS.font_size, 12, 20),
    language,
    analytics_enabled: readBoolean(parsed, "analytics_enabled", DEFAULT_PREFS.analytics_enabled),
    email_body_font_family: fontFamily,
    email_body_font_size: readNumber(parsed, "email_body_font_size", DEFAULT_PREFS.email_body_font_size, 10, 24),
  };
}

export function getSynchronousPrefs(): MailBehaviorPrefs {
  return parseMailBehaviorPrefs(getMailItem(BEHAVIOR_PREFS_CACHE_KEY));
}

export async function loadMailBehaviorPrefs(): Promise<MailBehaviorPrefs> {
  try {
    const raw = await api.getAppSetting(BEHAVIOR_PREFS_KEY);
    if (raw) {
      const prefs = parseMailBehaviorPrefs(raw);
      localStorage.setItem(BEHAVIOR_PREFS_CACHE_KEY, JSON.stringify(prefs));
      return prefs;
    }
  } catch (e) {
    // Normal in unit tests where Mojo client is not available or stubbed
  }

  return getSynchronousPrefs();
}

/**
 * The mail font size styles mail panes only, never the whole Ferryx document: it is set on each
 * `.mail-root`. A popout window is all mail and has no pane, so there it goes on the document.
 */
export function applyMailFontSize(px: number) {
  if (typeof document === "undefined") return;
  const value = `${px}px`;
  const roots = document.querySelectorAll<HTMLElement>(".mail-root");
  if (roots.length === 0) {
    document.documentElement.style.setProperty(MAIL_FONT_SIZE_VAR, value);
    return;
  }
  roots.forEach((root) => root.style.setProperty(MAIL_FONT_SIZE_VAR, value));
}

export function applyMailDensity(value: "comfortable" | "compact") {
  if (typeof document === "undefined") return;
  const roots = document.querySelectorAll<HTMLElement>(".mail-root");
  roots.forEach((root) => root.setAttribute("data-mail-density", value));
}

export const MAIL_FONT_SIZE_VAR = "--mail-base-font-size";
export const MAIL_SIDEBAR_WIDTH_VAR = "--mail-sidebar-width";
export const MAIL_EMAIL_LIST_WIDTH_VAR = "--mail-email-list-width";

function setMailPaneCssVar(varName: string, value: string | null, paneSelector: string): void {
  if (typeof document === "undefined") return;
  const roots = document.querySelectorAll<HTMLElement>(".mail-root");
  for (const root of roots) {
    if (value === null) root.style.removeProperty(varName);
    else root.style.setProperty(varName, value);
  }
  const pane = document.querySelector<HTMLElement>(paneSelector);
  if (pane) {
    if (value === null) pane.style.removeProperty(varName);
    else pane.style.setProperty(varName, value);
  }
}

export function useSettings(): UseSettingsReturn {
  const [prefs, setPrefs] = useState<MailBehaviorPrefs>(() => getSynchronousPrefs());
  const [sidebarCollapsed, setSidebarCollapsedState] = useState(
    () => getMailItem(MAIL_SIDEBAR_COLLAPSED_STORAGE_KEY) !== "false",
  );
  const [density, setDensityState] = useState<'comfortable' | 'compact'>(() => {
    const saved = getMailItem(MAIL_DENSITY_STORAGE_KEY);
    if (saved === 'compact' || saved === 'comfortable') return saved;
    if (saved !== null) return 'comfortable'; // If present but invalid, fall back directly to comfortable
    return 'comfortable';
  });
  const [showSettings, setShowSettings] = useState(false);
  const [isResizing, setIsResizing] = useState(false);
  const [isEmailListResizing, setIsEmailListResizing] = useState(false);
  const prefsRef = useRef(prefs);
  prefsRef.current = prefs;
  // Live drag widths stay in refs + CSS custom properties during pointermove so
  // 60–120Hz dragging never triggers per-frame React re-renders; committed once on pointerup.
  const liveSidebarWidthRef = useRef<number | null>(null);
  const liveEmailListWidthRef = useRef<number | null>(null);

  const refreshPrefs = useCallback(() => {
    void loadMailBehaviorPrefs().then((loaded) => {
      setPrefs(loaded);
      // Scope mail font size and density strictly to `.mail-root` (never stomp global app attrs).
      applyMailFontSize(loaded.font_size);
      applyMailDensity(density);
    }, (error: unknown) => {
      console.error("Failed to load mail behavior preferences", error);
    });
  }, [density]);

  useEffect(() => {
    refreshPrefs();
    window.addEventListener("focus", refreshPrefs);
    return () => window.removeEventListener("focus", refreshPrefs);
  }, [refreshPrefs]);

  useEffect(() => {
    applyMailFontSize(prefs.font_size);
    applyMailDensity(density);
  }, [density, prefs.font_size]);

  const persistPref = useCallback(<Key extends keyof MailBehaviorPrefs>(key: Key, value: MailBehaviorPrefs[Key]) => {
    const next = { ...prefsRef.current, [key]: value };
    prefsRef.current = next;
    setPrefs(next);
    
    localStorage.setItem(BEHAVIOR_PREFS_CACHE_KEY, JSON.stringify(next));

    // Persist to Mojo
    void api.setAppSetting(BEHAVIOR_PREFS_KEY, JSON.stringify(next)).catch(() => {});
  }, []);

  useEffect(() => {
    if (!isResizing) return;
    let rafId: number | null = null;
    const handleMouseMove = (event: PointerEvent) => {
      const width = Math.min(Math.max(event.clientX, 200), 400);
      liveSidebarWidthRef.current = width;
      if (rafId === null) {
        rafId = requestAnimationFrame(() => {
          rafId = null;
          const pending = liveSidebarWidthRef.current;
          if (pending !== null) {
            setMailPaneCssVar(MAIL_SIDEBAR_WIDTH_VAR, `${pending}px`, "[data-mail-sidebar-pane]");
          }
        });
      }
    };
    const handleMouseUp = () => {
      if (rafId !== null) {
        cancelAnimationFrame(rafId);
        rafId = null;
      }
      const committed = liveSidebarWidthRef.current ?? prefsRef.current.sidebar_width;
      liveSidebarWidthRef.current = null;
      setMailPaneCssVar(MAIL_SIDEBAR_WIDTH_VAR, null, "[data-mail-sidebar-pane]");
      setIsResizing(false);
      persistPref("sidebar_width", committed);
    };
    // Pointer events cover mouse, touch and pen, so the handle drags on a touch screen too.
    document.addEventListener("pointermove", handleMouseMove);
    document.addEventListener("pointerup", handleMouseUp);
    document.addEventListener("pointercancel", handleMouseUp);
    document.addEventListener("lostpointercapture", handleMouseUp);
    window.addEventListener("blur", handleMouseUp);
    return () => {
      if (rafId !== null) cancelAnimationFrame(rafId);
      document.removeEventListener("pointermove", handleMouseMove);
      document.removeEventListener("pointerup", handleMouseUp);
      document.removeEventListener("pointercancel", handleMouseUp);
      document.removeEventListener("lostpointercapture", handleMouseUp);
      window.removeEventListener("blur", handleMouseUp);
    };
  }, [isResizing, persistPref]);

  useEffect(() => {
    if (!isEmailListResizing) return;
    let cachedPane = document.querySelector<HTMLElement>("[data-email-list-pane]");
    let cachedPaneLeft: number | null = cachedPane ? cachedPane.getBoundingClientRect().left : null;
    let rafId: number | null = null;
    const handleMouseMove = (event: PointerEvent) => {
      if (cachedPaneLeft === null) {
        cachedPane = document.querySelector<HTMLElement>("[data-email-list-pane]");
        if (!cachedPane) return;
        cachedPaneLeft = cachedPane.getBoundingClientRect().left;
      }
      const proposed = event.clientX - cachedPaneLeft;
      const width = Math.min(Math.max(proposed, EMAIL_LIST_WIDTH_MIN), EMAIL_LIST_WIDTH_MAX);
      liveEmailListWidthRef.current = width;
      if (rafId === null) {
        rafId = requestAnimationFrame(() => {
          rafId = null;
          const pending = liveEmailListWidthRef.current;
          if (pending !== null) {
            setMailPaneCssVar(MAIL_EMAIL_LIST_WIDTH_VAR, `${pending}px`, "[data-email-list-pane]");
          }
        });
      }
    };
    const handleMouseUp = () => {
      if (rafId !== null) {
        cancelAnimationFrame(rafId);
        rafId = null;
      }
      const committed = liveEmailListWidthRef.current ?? prefsRef.current.email_list_width;
      liveEmailListWidthRef.current = null;
      setMailPaneCssVar(MAIL_EMAIL_LIST_WIDTH_VAR, null, "[data-email-list-pane]");
      setIsEmailListResizing(false);
      persistPref("email_list_width", committed);
    };
    // Pointer events cover mouse, touch and pen, so the handle drags on a touch screen too.
    document.addEventListener("pointermove", handleMouseMove);
    document.addEventListener("pointerup", handleMouseUp);
    document.addEventListener("pointercancel", handleMouseUp);
    document.addEventListener("lostpointercapture", handleMouseUp);
    window.addEventListener("blur", handleMouseUp);
    return () => {
      if (rafId !== null) cancelAnimationFrame(rafId);
      document.removeEventListener("pointermove", handleMouseMove);
      document.removeEventListener("pointerup", handleMouseUp);
      document.removeEventListener("pointercancel", handleMouseUp);
      document.removeEventListener("lostpointercapture", handleMouseUp);
      window.removeEventListener("blur", handleMouseUp);
    };
  }, [isEmailListResizing, persistPref]);

  const setSidebarCollapsed = useCallback((value: boolean) => {
    setSidebarCollapsedState(value);
    localStorage.setItem(MAIL_SIDEBAR_COLLAPSED_STORAGE_KEY, String(value));
  }, []);

  const setDensity = useCallback((value: 'comfortable' | 'compact') => {
    setDensityState(value);
    applyMailDensity(value);
    localStorage.setItem(MAIL_DENSITY_STORAGE_KEY, value);
  }, []);

  return {
    syncInterval: prefs.sync_interval,
    setSyncInterval: (value) => {
      const minutes =
        value > 60 && value % 60 === 0 ? value / 60 : value;
      persistPref(
        "sync_interval",
        [5, 15, 30, 60].includes(minutes) ? minutes : 15,
      );
    },
    get sidebarWidth() {
      return liveSidebarWidthRef.current ?? prefs.sidebar_width;
    },
    setSidebarWidth: (value) => {
      const clamped = Math.min(Math.max(value, 200), 400);
      persistPref("sidebar_width", clamped);
    },
    sidebarCollapsed,
    setSidebarCollapsed,
    isResizing,
    handleResizeMouseDown: (event) => {
      event.preventDefault();
      // Capture keeps the drag on the handle even over the reader's iframe, so the release is seen.
      (event.currentTarget as Element | null)?.setPointerCapture?.(event.pointerId);
      setIsResizing(true);
    },
    get emailListWidth() {
      return liveEmailListWidthRef.current ?? prefs.email_list_width;
    },
    setEmailListWidth: (value) => {
      const clamped = Math.min(Math.max(value, EMAIL_LIST_WIDTH_MIN), EMAIL_LIST_WIDTH_MAX);
      persistPref("email_list_width", clamped);
    },
    isEmailListResizing,
    handleEmailListResizeMouseDown: (event) => {
      event.preventDefault();
      (event.currentTarget as Element | null)?.setPointerCapture?.(event.pointerId);
      setIsEmailListResizing(true);
    },
    showSettings,
    openSettings: () => setShowSettings(true),
    closeSettings: () => setShowSettings(false),
    fontSize: prefs.font_size,
    setFontSize: (value) => {
      const clamped = Math.min(Math.max(value, 12), 20);
      persistPref("font_size", clamped);
    },
    density,
    setDensity,
    desktopNotifications: prefs.desktop_notifications,
    setDesktopNotifications: (value) => persistPref("desktop_notifications", value),
    soundEnabled: prefs.sound_enabled,
    setSoundEnabled: (value) => persistPref("sound_enabled", value),
    autoSaveDrafts: prefs.auto_save_drafts,
    setAutoSaveDrafts: (value) => persistPref("auto_save_drafts", value),
    blockRemoteImages: prefs.block_remote_images,
    setBlockRemoteImages: (value) => persistPref("block_remote_images", value),
    blockTrackers: prefs.block_trackers,
    setBlockTrackers: (value) => persistPref("block_trackers", value),
    undoSendDelay: prefs.undo_send_delay,
    setUndoSendDelay: (value) => persistPref("undo_send_delay", value),
    analyticsEnabled: prefs.analytics_enabled,
    setAnalyticsEnabled: (value) => persistPref("analytics_enabled", value),
    emailBodyFontFamily: prefs.email_body_font_family,
    emailBodyFontSize: prefs.email_body_font_size,
  };
}
