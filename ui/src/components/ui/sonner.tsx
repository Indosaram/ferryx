import React, { useEffect, useState } from "react";
import {
  InfoIcon,
  ListXIcon,
  Loader2Icon,
  OctagonXIcon,
  TriangleAlertIcon,
} from "lucide-react";
import { toast, Toaster as Sonner, useSonner, type ToasterProps } from "sonner";

import {
  APPEARANCE_SETTINGS_EVENT,
  type AppearanceSettingsState,
  getThemeDraftPreview,
  loadAppearanceSettings,
  prefersLightColorScheme,
  resolveActiveThemeChoice,
  subscribePublishedEnvironmentThemes,
  subscribeSystemColorScheme,
  subscribeThemeDraftPreview,
} from "../../lib/appearanceSettings";
import { cn } from "../../lib/cn";
import { notifyNativeSurfaceOcclusionChanged } from "../../lib/nativeTerminalVisibility";
import "./sonner.css";

/**
 * Lucide's circle-check with a drawable tick. With `animate` the tick draws once on mount
 * (`success-check-draw` in sonner.css); under reduced motion it renders fully drawn.
 */
export function SuccessCheck({ animate = false, className }: { animate?: boolean; className?: string }) {
  return (
    <svg
      viewBox="0 0 24 24"
      fill="none"
      stroke="currentColor"
      strokeWidth={2}
      strokeLinecap="round"
      strokeLinejoin="round"
      aria-hidden="true"
      data-testid="success-check"
      data-animate={animate ? "true" : undefined}
      className={cn("shrink-0", className)}
    >
      <circle cx="12" cy="12" r="10" />
      <path d="m9 12 2 2 4-4" pathLength={1} className={animate ? "success-check-draw" : undefined} />
    </svg>
  );
}
import { APPEARANCE_SETTINGS_STORAGE_KEY } from "../../lib/storageKeys";

function mapToastTheme(settings: AppearanceSettingsState): ToasterProps["theme"] {
  const choice = resolveActiveThemeChoice(settings);
  const halfId = settings.themeHalves?.[prefersLightColorScheme() ? "light" : "dark"];
  const hasOverride = Boolean(getThemeDraftPreview() || choice.doc
    || (halfId && ["light", "dark"].includes(halfId)));
  if (hasOverride) return choice.appearance;
  return settings.theme === "system" ? "system" : choice.appearance;
}

export function useToastTheme(): ToasterProps["theme"] {
  const [theme, setTheme] = useState<ToasterProps["theme"]>(() => {
    return mapToastTheme(loadAppearanceSettings());
  });

  useEffect(() => {
    let settings = loadAppearanceSettings();
    const sync = () => setTheme(mapToastTheme(settings));
    const reload = () => {
      settings = loadAppearanceSettings();
      sync();
    };
    const handleAppearance = (event: Event) => {
      const detail = (event as CustomEvent<AppearanceSettingsState>).detail;
      settings = { ...loadAppearanceSettings(), ...detail };
      sync();
    };
    const handleStorage = (event: StorageEvent) => {
      if (event.key === APPEARANCE_SETTINGS_STORAGE_KEY || event.key === null) {
        reload();
      }
    };
    window.addEventListener(APPEARANCE_SETTINGS_EVENT, handleAppearance);
    window.addEventListener("storage", handleStorage);
    const unsubPreview = subscribeThemeDraftPreview(sync);
    const unsubEnv = subscribePublishedEnvironmentThemes(reload);
    const unsubSystem = subscribeSystemColorScheme(sync);
    return () => {
      window.removeEventListener(APPEARANCE_SETTINGS_EVENT, handleAppearance);
      window.removeEventListener("storage", handleStorage);
      unsubPreview();
      unsubEnv();
      unsubSystem();
    };
  }, []);

  return theme;
}

// Mirrors sonner's viewport-offset defaults (desktop 24px, mobile 16px at <= 600px width)
// and reserves one row beside the toast stack so the clear-all pill never overlaps toasts.
const TOAST_EDGE_OFFSET_PX = 24;
const TOAST_EDGE_OFFSET_MOBILE_PX = 16;
const TOAST_CLEAR_ROW_PX = 36;
export const TOAST_PHONE_QUERY = "(max-width: 600px)";
const TOAST_CLEAR_ROW_PHONE_PX = 52;
const SAFE_TOP = "env(safe-area-inset-top, 0px)";

/**
 * Phones get toasts at the top, below the notch: the bottom of a phone screen belongs to the
 * tab bar, the composer and the keyboard, and a toast there covers the control the user needs.
 */
export function useToastOnPhone(): boolean {
  const [phone, setPhone] = useState(() =>
    typeof window !== "undefined" && typeof window.matchMedia === "function"
      ? window.matchMedia(TOAST_PHONE_QUERY).matches === true
      : false,
  );
  useEffect(() => {
    if (typeof window === "undefined" || typeof window.matchMedia !== "function") return;
    const query = window.matchMedia(TOAST_PHONE_QUERY);
    if (typeof query.addEventListener !== "function") return;
    setPhone(query.matches === true);
    const onChange = (event: MediaQueryListEvent) => setPhone(event.matches === true);
    query.addEventListener("change", onChange);
    return () => query.removeEventListener("change", onChange);
  }, []);
  return phone;
}

const Toaster = ({ ...props }: ToasterProps) => {
  const theme = useToastTheme();
  const phone = useToastOnPhone();
  const { toasts } = useSonner();
  const hasToasts = toasts.length > 0;
  // sonner never times out either kind, so a browser page must not wait under them.
  const hasPersistentToast = toasts.some((item) => item.duration === Infinity || item.type === "loading");

  React.useLayoutEffect(() => {
    notifyNativeSurfaceOcclusionChanged();
  }, [toasts]);

  return (
    // Keep data-native-terminal-yield="off": toasts never take focus or hide/detach terminals.
    // Browser views sit above the DOM, so individual toast cards and the Clear all pill mask
    // overlapping browser panes via browser-only rect occlusion without touching terminals. While
    // a toast that stays until dismissed is up, browser panes make room for the stack instead.
    <div
      data-native-terminal-yield="off"
      data-persistent-toasts={hasPersistentToast ? "true" : undefined}
      className="selectable ferryx-toaster"
    >
      <Sonner
        theme={theme}
        position={phone ? "top-center" : "bottom-right"}
        closeButton
        offset={{
          bottom: TOAST_EDGE_OFFSET_PX + TOAST_CLEAR_ROW_PX,
          right: TOAST_EDGE_OFFSET_PX,
        }}
        mobileOffset={{
          top: `calc(${SAFE_TOP} + ${TOAST_EDGE_OFFSET_MOBILE_PX + TOAST_CLEAR_ROW_PHONE_PX}px)`,
          right: TOAST_EDGE_OFFSET_MOBILE_PX,
          left: TOAST_EDGE_OFFSET_MOBILE_PX,
        }}
        toastOptions={{ className: "font-sans text-sm", ...props.toastOptions }}
        className="toaster group"
        icons={{
          success: <SuccessCheck animate className="size-4 text-status-success" />,
          info: <InfoIcon className="size-4" />,
          warning: <TriangleAlertIcon className="size-4" />,
          error: <OctagonXIcon className="size-4" />,
          loading: <Loader2Icon className="size-4 animate-spin" />,
          ...props.icons,
        }}
        style={
          {
            "--normal-bg": "var(--popover)",
            "--normal-text": "var(--popover-foreground)",
            "--normal-border": "var(--border)",
            "--border-radius": "var(--radius)",
            "--width": "min(26rem, calc(100vw - 2rem))",
            ...props.style,
          } as React.CSSProperties
        }
        {...props}
      />
      {hasToasts ? (
        <button
          type="button"
          className="toast-clear-all transition hover:brightness-110 active:brightness-95"
          data-testid="toast-clear-all"
          data-native-browser-occlusion="rect"
          aria-label="Dismiss all notifications"
          title="Dismiss all notifications"
          onClick={() => toast.dismiss()}
          data-placement={phone ? "phone-top" : "desktop-bottom"}
          style={{
            position: "fixed",
            ...(phone
              ? { top: `calc(${SAFE_TOP} + ${TOAST_EDGE_OFFSET_MOBILE_PX}px)`, right: TOAST_EDGE_OFFSET_MOBILE_PX, minHeight: 44 }
              : { right: TOAST_EDGE_OFFSET_PX, bottom: TOAST_EDGE_OFFSET_PX }),
            zIndex: 1000000000,
            display: "inline-flex",
            alignItems: "center",
            gap: 6,
            padding: "5px 12px",
            borderRadius: 9999,
            border: "1px solid var(--border)",
            background: "var(--popover)",
            color: "var(--popover-foreground)",
            font: "inherit",
            fontSize: 12,
            lineHeight: "16px",
            cursor: "pointer",
            boxShadow: "0 6px 16px rgb(0 0 0 / 0.28)",
          }}
        >
          <ListXIcon className="size-3.5" aria-hidden />
          Clear all
        </button>
      ) : null}
    </div>
  );
};

export { Toaster, toast };
export type { ToasterProps };
