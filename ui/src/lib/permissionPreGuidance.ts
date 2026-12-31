import { toast } from "sonner";
import { PERMISSION_PRE_GUIDANCE_STORAGE_PREFIX } from "./storageKeys";

/** What and why, shown before an OS permission prompt so the system dialog does not arrive unexplained. */
const GUIDANCE: Record<string, { title: string; description: string }> = {
  notifications: {
    title: "Ferryx will ask for notification permission",
    description:
      "macOS is about to show its notification prompt. Allow it so you hear when an agent finishes or needs your input; nothing is sent without it.",
  },
  accessibility: {
    title: "Ferryx will ask for Accessibility access",
    description:
      "macOS is about to show its Accessibility prompt. Ferryx uses it for global keyboard shortcuts and native terminal focus; it does not read other apps.",
  },
  screenRecording: {
    title: "Ferryx will ask for Screen Recording access",
    description:
      "macOS is about to show its Screen Recording prompt. The daemon uses it only while a Remote Desktop session streams your display; nothing is captured otherwise.",
  },
};

function browserStorage(): Storage | null {
  if (typeof window === "undefined") return null;
  try {
    return window.localStorage;
  } catch {
    return null;
  }
}

/**
 * Shows the pre-guidance toast for `permissionKey` ahead of its OS prompt: once per install,
 * and again when `repeat` is passed (a previous request was denied, so the new prompt should
 * not surprise). Returns true when guidance was shown.
 */
export function showPermissionPreGuidance(
  permissionKey: string,
  options?: { repeat?: boolean; storage?: Storage | null }
): boolean {
  const copy = GUIDANCE[permissionKey];
  if (!copy) return false;
  const storage = options?.storage !== undefined ? options.storage : browserStorage();
  const storageKey = `${PERMISSION_PRE_GUIDANCE_STORAGE_PREFIX}${permissionKey}`;

  if (!options?.repeat && storage) {
    try {
      if (storage.getItem(storageKey) !== null) return false;
    } catch {
      void 0;
    }
  }

  toast(copy.title, { description: copy.description });

  if (storage) {
    try {
      storage.setItem(storageKey, "shown");
    } catch {
      void 0;
    }
  }
  return true;
}
