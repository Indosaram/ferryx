import { invoke } from "@tauri-apps/api/core";
import { isMobileCompanion } from "../lib/clientRuntime";

// Short tactile feedback: uses native UIKit / Android Vibrator via Tauri `trigger_haptic` on
// mobile companion builds, falling back to `navigator.vibrate` on web/PWA where supported.
// Respects `prefers-reduced-motion: reduce` by invoking neither backend.
export type HapticKind =
  | "selection"
  | "light"
  | "medium"
  | "heavy"
  | "success"
  | "warning"
  | "error";

const PATTERNS: Record<HapticKind, number | number[]> = {
  selection: 8,
  light: 6,
  medium: 15,
  heavy: 25,
  success: [10, 40, 10],
  warning: 20,
  error: [20, 40, 20],
};

function prefersReducedMotion(): boolean {
  if (typeof window === "undefined" || typeof window.matchMedia !== "function") return false;
  return window.matchMedia("(prefers-reduced-motion: reduce)").matches;
}

function hasTauriInternals(): boolean {
  return (
    typeof window !== "undefined" &&
    "__TAURI_INTERNALS__" in window &&
    Boolean((window as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__)
  );
}

/** True when running inside the Tauri mobile companion shell where `trigger_haptic` is wired. */
export function isNativeHapticsAvailable(): boolean {
  return hasTauriInternals() && isMobileCompanion();
}

export function haptic(kind: HapticKind): void {
  if (prefersReducedMotion()) return;
  if (isNativeHapticsAvailable()) {
    try {
      void Promise.resolve(invoke("trigger_haptic", { style: kind })).catch(() => undefined);
    } catch {
      // Native bridge errors are swallowed; the tap itself already happened.
    }
    return;
  }
  if (typeof navigator === "undefined" || typeof navigator.vibrate !== "function") return;
  try {
    navigator.vibrate(PATTERNS[kind]);
  } catch {
    // Some WebViews throw instead of ignoring the call; the tap itself already happened.
  }
}
