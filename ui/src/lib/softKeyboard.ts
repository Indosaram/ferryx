// The space the soft keyboard leaves, from the two places that know it: the visual viewport, and
// on Android the shell, which reports every frame of the keyboard's own slide (MainActivity in
// mobile/scripts/android-patches.mjs). The shell resizes the webview only once the keyboard has
// settled, so until then its report is the smaller of the two and the page follows that.

/** Shrink of the visual viewport below the layout viewport that counts as an open soft keyboard. */
const KEYBOARD_MIN_SHRINK_PX = 120;

type ShellKeyboard = { readonly visibleHeight: number; readonly open: boolean; readonly width: number };

declare global {
  interface Window {
    /** Called by the Android shell: CSS px left above the keyboard, or null once it is closed. */
    __ferryxSoftKeyboard?: (visibleHeight: number | null, open: boolean) => void;
  }
}

let shell: ShellKeyboard | null = null;
const listeners = new Set<() => void>();

if (typeof window !== "undefined") {
  window.__ferryxSoftKeyboard = (visibleHeight, open) => {
    shell = visibleHeight === null ? null : { visibleHeight, open, width: window.innerWidth };
    for (const listener of listeners) listener();
  };
}

/** The shell's report, unless the screen was rotated since: its height is for the old width. */
function shellKeyboard(): ShellKeyboard | null {
  return shell !== null && shell.width === window.innerWidth ? shell : null;
}

/** Top and height of the page area the keyboard leaves visible; null without a visual viewport. */
export function visibleViewport(): { readonly top: number; readonly height: number } | null {
  const viewport = window.visualViewport;
  if (!viewport) return null;
  const reported = shellKeyboard();
  return {
    top: viewport.offsetTop,
    height: reported ? Math.min(viewport.height, reported.visibleHeight) : viewport.height,
  };
}

/** True while a soft keyboard is open, or opening; read at call time. */
export function isSoftKeyboardOpen(): boolean {
  const reported = shellKeyboard();
  if (reported) return reported.open;
  const viewport = window.visualViewport;
  return viewport !== null && viewport !== undefined && window.innerHeight - viewport.height > KEYBOARD_MIN_SHRINK_PX;
}

/** Calls back whenever `visibleViewport` or `isSoftKeyboardOpen` may have changed. */
export function subscribeSoftKeyboard(listener: () => void): () => void {
  const viewport = window.visualViewport;
  listeners.add(listener);
  viewport?.addEventListener("resize", listener);
  viewport?.addEventListener("scroll", listener);
  return () => {
    listeners.delete(listener);
    viewport?.removeEventListener("resize", listener);
    viewport?.removeEventListener("scroll", listener);
  };
}
