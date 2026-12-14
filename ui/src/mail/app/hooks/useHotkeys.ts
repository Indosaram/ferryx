import { useCallback, useEffect, useRef, type RefObject } from "react";
import { formatBindingLabel, isMacShortcutPlatform } from "../../../lib/shortcuts";

/** Return `false` when the key was not used, so it is left to the rest of the app (no preventDefault). */
type HotkeyHandler = (e: KeyboardEvent) => void | boolean;

export interface HotkeyConfig {
  key: string;
  handler: HotkeyHandler;
  /** Optional two-key vim/Gmail chord prefix (e.g. `"g"` for `g i`, `g s`, `g a`, `g d`). */
  chordPrefix?: string;
  /** Cmd on macOS, Ctrl on Windows and Linux: the app shortcut registry's `mod`. */
  mod?: boolean;
  ctrl?: boolean;
  shift?: boolean;
  meta?: boolean;
  alt?: boolean;
  disabled?: boolean;
}

export interface HotkeyScope {
  /**
   * An element inside this mail client. Keys act only while focus is inside the `.mail-root`
   * pane holding it (or inside the element itself when there is no pane, as in a popout window),
   * so a hidden or unfocused mail pane never acts on the selected message and two panes never
   * both fire.
   */
  scopeRef?: RefObject<HTMLElement | null>;
  /** False while the pane is hidden. */
  enabled?: boolean;
  /** Told the pending chord prefix (`"g"`) while the next key is awaited, and `null` when it ends. */
  onChordChange?: (prefix: string | null) => void;
}

const SHIFTED_PRINTABLE_KEYS_BY_CODE: Record<string, string> = {
  Backquote: "~",
  Digit1: "!",
  Digit2: "@",
  Digit3: "#",
  Digit4: "$",
  Digit5: "%",
  Digit6: "^",
  Digit7: "&",
  Digit8: "*",
  Digit9: "(",
  Digit0: ")",
  Minus: "_",
  Equal: "+",
  BracketLeft: "{",
  BracketRight: "}",
  Backslash: "|",
  Semicolon: ":",
  Quote: '"',
  Comma: "<",
  Period: ">",
  Slash: "?",
};

/** The pane a keydown must come from, or null when keys must not act at all. */
export function hotkeyScopeRoot(scopeElement: HTMLElement | null | undefined): Element | null {
  if (!scopeElement) return null;
  return scopeElement.closest(".mail-root") ?? scopeElement;
}

/** Whether `target` is inside the mail pane that `scopeElement` belongs to. */
export function isEventInScope(target: EventTarget | null, scopeElement: HTMLElement | null | undefined): boolean {
  const root = hotkeyScopeRoot(scopeElement);
  if (!root) return false;
  if (!(target instanceof Node)) return false;
  // A popout window has no pane around it: the window is the mail client, so a key aimed at the
  // document body still belongs to it.
  const doc = root.ownerDocument;
  if (!root.classList.contains("mail-root") && (target === doc || target === doc.body || target === doc.documentElement)) {
    return true;
  }
  return root.contains(target);
}

/** The label of a mail hotkey in the platform's notation (⌘⇧K on macOS, Ctrl+Shift+K elsewhere). */
export function formatHotkeyLabel(hotkey: Pick<HotkeyConfig, "key" | "chordPrefix" | "mod" | "ctrl" | "meta" | "shift" | "alt">, isMac = isMacShortcutPlatform()): string {
  if (hotkey.chordPrefix) {
    return `${hotkey.chordPrefix} ${hotkey.key}`;
  }
  const printableShifted = Object.values(SHIFTED_PRINTABLE_KEYS_BY_CODE).includes(hotkey.key);
  if (!hotkey.mod && !hotkey.ctrl && !hotkey.meta && !hotkey.alt && (!hotkey.shift || printableShifted)) {
    // A bare key reads as the character typed: `c`, `#`, `Enter`.
    return hotkey.key;
  }
  const control = Boolean(hotkey.ctrl && !(hotkey.mod && !isMac));
  const meta = Boolean(hotkey.meta && !(hotkey.mod && isMac));
  if (meta && !isMac) {
    // Windows / Super key: no app-registry notation for it, spell it out.
    return ["Meta", formatBindingLabel({ key: hotkey.key, mod: hotkey.mod, control, alt: hotkey.alt, shift: hotkey.shift && !printableShifted }, isMac)].join("+");
  }
  return formatBindingLabel({
    key: hotkey.key,
    mod: Boolean(hotkey.mod || (meta && isMac)),
    control,
    alt: hotkey.alt,
    shift: Boolean(hotkey.shift && !printableShifted),
  }, isMac);
}

export function useHotkeys(hotkeys: HotkeyConfig[], scope: HotkeyScope = {}) {
  const hotkeysRef = useRef(hotkeys);
  hotkeysRef.current = hotkeys;
  const { scopeRef, enabled = true } = scope;
  const onChordChangeRef = useRef(scope.onChordChange);
  onChordChangeRef.current = scope.onChordChange;

  const isTypingTarget = useCallback((target: EventTarget | null) => {
    const node = target as HTMLElement | null;
    if (!node) return false;
    return (
      node.tagName === "INPUT" ||
      node.tagName === "TEXTAREA" ||
      node.tagName === "SELECT" ||
      node.isContentEditable
    );
  }, []);

  useEffect(() => {
    if (!enabled) return;
    const isMac = isMacShortcutPlatform();
    let pendingChord: { key: string; expiresAt: number } | null = null;
    let chordTimer: ReturnType<typeof setTimeout> | null = null;

    const clearChord = () => {
      const hadChord = pendingChord !== null;
      pendingChord = null;
      if (chordTimer !== null) {
        clearTimeout(chordTimer);
        chordTimer = null;
      }
      if (hadChord) onChordChangeRef.current?.(null);
    };

    function handleKeyDown(e: KeyboardEvent) {
      // The app shortcut registry (capture phase) or an open menu already took this key.
      if (e.defaultPrevented) return;
      if (e.isComposing || e.keyCode === 229) return;
      if (scopeRef && !isEventInScope(e.target, scopeRef.current)) return;

      const typing = isTypingTarget(e.target);
      const allowGlobal = e.key === "Escape" || (e.key === "Enter" && (e.metaKey || e.ctrlKey));

      if (typing && !allowGlobal) return;

      const now = Date.now();
      const activePrefix = pendingChord && pendingChord.expiresAt > now ? pendingChord.key : null;
      if (pendingChord && !activePrefix) {
        clearChord();
      }

      const plainKey = !e.ctrlKey && !e.metaKey && !e.altKey && !e.shiftKey && e.key.length === 1;
      if (activePrefix) {
        clearChord();
        if (plainKey) {
          for (const hotkey of hotkeysRef.current) {
            if (hotkey.disabled || !hotkey.chordPrefix) continue;
            if (
              hotkey.chordPrefix.toLowerCase() === activePrefix &&
              hotkey.key.toLowerCase() === e.key.toLowerCase()
            ) {
              if (hotkey.handler(e) === false) continue;
              e.preventDefault();
              return;
            }
          }
        }
      }

      if (plainKey) {
        const lower = e.key.toLowerCase();
        const isPrefix = hotkeysRef.current.some(
          (hotkey) => !hotkey.disabled && hotkey.chordPrefix?.toLowerCase() === lower,
        );
        if (isPrefix) {
          pendingChord = { key: lower, expiresAt: now + 900 };
          chordTimer = setTimeout(clearChord, 900);
          onChordChangeRef.current?.(lower);
          e.preventDefault();
          return;
        }
      }

      for (const hotkey of hotkeysRef.current) {
        if (hotkey.disabled || hotkey.chordPrefix) continue;

        const shiftedPrintableKey = e.shiftKey ? SHIFTED_PRINTABLE_KEYS_BY_CODE[e.code] : undefined;

        const keyMatch =
          e.key.toLowerCase() === hotkey.key.toLowerCase() ||
          e.code === hotkey.key ||
          shiftedPrintableKey?.toLowerCase() === hotkey.key.toLowerCase();
        const wantCtrl = Boolean(hotkey.ctrl || (hotkey.mod && !isMac));
        const wantMeta = Boolean(hotkey.meta || (hotkey.mod && isMac));
        const ctrlMatch = wantCtrl ? e.ctrlKey : !e.ctrlKey;
        const metaMatch = wantMeta ? e.metaKey : !e.metaKey;
        const shiftMatch = hotkey.shift ? e.shiftKey : !e.shiftKey || shiftedPrintableKey?.toLowerCase() === hotkey.key.toLowerCase();
        const altMatch = hotkey.alt ? e.altKey : !e.altKey;

        if (keyMatch && ctrlMatch && metaMatch && shiftMatch && altMatch) {
          if (hotkey.handler(e) === false) continue;
          e.preventDefault();
          return;
        }
      }
    }

    document.addEventListener("keydown", handleKeyDown);
    return () => {
      clearChord();
      document.removeEventListener("keydown", handleKeyDown);
    };
  }, [enabled, isTypingTarget, scopeRef]);
}

/** A mail hotkey that also names itself for the shortcut cheatsheet (an i18n key). */
export interface MailHotkey extends HotkeyConfig {
  descriptionKey?: string;
}

/** Compose's send chord: handled inside ComposeForm, listed here so the cheatsheet shows it. */
export const COMPOSE_SEND_HOTKEY = { key: "Enter", mod: true } as const;

/**
 * The cheatsheet rows for the live bindings, customized toolbar keys included, in the platform's
 * notation. A chord bound twice is listed once (the first binding wins, as in useHotkeys).
 */
export function mailHotkeyCheatsheet(
  hotkeys: readonly MailHotkey[],
  t: (key: string) => string,
  isMac = isMacShortcutPlatform(),
): { keys: string; description: string }[] {
  const rows: { keys: string; description: string }[] = [];
  const seen = new Set<string>();
  for (const hotkey of [...hotkeys, { ...COMPOSE_SEND_HOTKEY, descriptionKey: "app.sendEmail" }]) {
    if (!hotkey.descriptionKey) continue;
    const keys = formatHotkeyLabel(hotkey, isMac);
    if (seen.has(keys)) continue;
    seen.add(keys);
    rows.push({ keys, description: t(hotkey.descriptionKey) });
  }
  return rows;
}
