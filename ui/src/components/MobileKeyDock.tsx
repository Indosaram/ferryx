import {
  ArrowDown,
  ArrowLeft,
  ArrowRight,
  ArrowUp,
  ChevronDown,
  ChevronUp,
  ClipboardPaste,
  CornerDownLeft,
  Delete,
  GripVertical,
  Lock,
  Maximize2,
  Minimize2,
  Move,
  Pencil,
  Plus,
  RotateCcw,
  SlidersHorizontal,
  Trash2,
} from "lucide-react";
import React, { useCallback, useEffect, useRef, useState } from "react";
import { MobileSheet } from "../remote/chat/MobileSheet";
import { haptic } from "../remote/haptics";
import {
  addFavoriteKey,
  AGENT_QA_PACK_ID,
  BUILTIN_AGENT_QA_KEYS,
  BUILTIN_KEY_PACKS,
  CORE_PACK_ID,
  DEFAULT_MOBILE_KEY_DOCK_CONFIG,
  formatSequenceCaption,
  loadMobileKeyDockConfig,
  parseKeySequenceInput,
  removeFavoriteKey,
  reorderFavoriteKey,
  resetMobileKeyDockConfig,
  saveMobileKeyDockConfig,
  validateCustomKeyInput,
  type CustomKeyEntry,
  type KeyPack,
  type KeyPackId,
  type MobileKeyDockConfig,
} from "./mobileKeyDockConfig";

export {
  addFavoriteKey,
  AGENT_QA_PACK_ID,
  BUILTIN_AGENT_QA_KEYS,
  BUILTIN_KEY_PACKS,
  CORE_PACK_ID,
  DEFAULT_MOBILE_KEY_DOCK_CONFIG,
  formatSequenceCaption,
  loadMobileKeyDockConfig,
  parseKeySequenceInput,
  removeFavoriteKey,
  reorderFavoriteKey,
  resetMobileKeyDockConfig,
  saveMobileKeyDockConfig,
  validateCustomKeyInput,
  type CustomKeyEntry,
  type KeyPack,
  type KeyPackId,
  type MobileKeyDockConfig,
};

export type DockModifierState = "off" | "oneshot" | "locked";

export type DockModifierName = "ctrl" | "alt" | "shift";

export type DockModifiers = Readonly<Record<DockModifierName, DockModifierState>>;

export const NO_DOCK_MODIFIERS: DockModifiers = { ctrl: "off", alt: "off", shift: "off" };

/** A second tap on a one-shot modifier within this window locks it. */
export const MODIFIER_LOCK_WINDOW_MS = 350;
/** Holding a modifier this long locks it without a second tap. */
export const MODIFIER_LONG_PRESS_MS = 400;
/** A held arrow or Backspace starts repeating after this delay, then every interval. */
export const HOLD_REPEAT_INITIAL_DELAY_MS = 380;
export const HOLD_REPEAT_INTERVAL_MS = 55;
/** Trackpad drags shorter than the deadzone send nothing; past it, every step sends one arrow. */
export const TRACKPAD_DEADZONE_PX = 14;
export const TRACKPAD_STEP_PX = 18;
/** Upward swipe distance on an arrow key that emits its navigation counterpart (Home/End/PgUp/PgDn). */
export const ARROW_SWIPE_THRESHOLD_PX = -28;

export type ArrowAction = "up" | "down" | "left" | "right";

export const ARROW_SWIPE_SEQUENCES: Readonly<Record<ArrowAction, string>> = {
  left: "\x1b[H",
  right: "\x1b[F",
  up: "\x1b[5~",
  down: "\x1b[6~",
};

/**
 * Arrow keys for a trackpad drag of (dx, dy) from its anchor: the dominant axis only, one key per
 * whole step, nothing inside the deadzone. `consumedX`/`consumedY` is how far the anchor moves.
 */
export function trackpadSteps(
  dx: number,
  dy: number,
): { readonly action: ArrowAction | null; readonly count: number; readonly consumedX: number; readonly consumedY: number } {
  if (Math.max(Math.abs(dx), Math.abs(dy)) < TRACKPAD_DEADZONE_PX) {
    return { action: null, count: 0, consumedX: 0, consumedY: 0 };
  }
  const horizontal = Math.abs(dx) >= Math.abs(dy);
  const delta = horizontal ? dx : dy;
  const count = Math.floor(Math.abs(delta) / TRACKPAD_STEP_PX);
  if (count === 0) return { action: null, count: 0, consumedX: 0, consumedY: 0 };
  const action: ArrowAction = horizontal ? (dx > 0 ? "right" : "left") : (dy > 0 ? "down" : "up");
  const consumed = Math.sign(delta) * count * TRACKPAD_STEP_PX;
  return { action, count, consumedX: horizontal ? consumed : 0, consumedY: horizontal ? 0 : consumed };
}

/** Advance one modifier through off -> one-shot -> (double tap) locked -> off. */
export function nextModifierState(
  current: DockModifierState,
  sinceLastTapMs: number,
): DockModifierState {
  if (current === "off") return "oneshot";
  if (current === "oneshot" && sinceLastTapMs <= MODIFIER_LOCK_WINDOW_MS) return "locked";
  return "off";
}

/** Drop one-shot modifiers after a key consumed them; locked ones stay. */
export function releaseOneShotModifiers(modifiers: DockModifiers): DockModifiers {
  return {
    ctrl: modifiers.ctrl === "oneshot" ? "off" : modifiers.ctrl,
    alt: modifiers.alt === "oneshot" ? "off" : modifiers.alt,
    shift: modifiers.shift === "oneshot" ? "off" : modifiers.shift,
  };
}

export function hasActiveModifier(modifiers: DockModifiers): boolean {
  return modifiers.ctrl !== "off" || modifiers.alt !== "off" || modifiers.shift !== "off";
}

/** `ctrl-alt-shift-` style prefix for a dock action, in a fixed order. */
export function modifierPrefix(modifiers: DockModifiers): string {
  return `${modifiers.ctrl !== "off" ? "ctrl-" : ""}${modifiers.alt !== "off" ? "alt-" : ""}${
    modifiers.shift !== "off" ? "shift-" : ""
  }`;
}

export type TerminalInputMode = "direct" | "line";

/** Shrink of the visual viewport below the layout viewport that counts as an open soft keyboard. */
const KEYBOARD_MIN_SHRINK_PX = 120;

/** True while a soft keyboard covers part of the layout viewport; read at call time. */
export function isSoftKeyboardOpen(): boolean {
  const viewport = window.visualViewport;
  return viewport !== null && viewport !== undefined && window.innerHeight - viewport.height > KEYBOARD_MIN_SHRINK_PX;
}

/** Re-renders when the soft keyboard opens or closes. */
export function useSoftKeyboardOpen(): boolean {
  const [open, setOpen] = useState(false);
  useEffect(() => {
    const viewport = window.visualViewport;
    if (!viewport) return;
    const update = () => setOpen(isSoftKeyboardOpen());
    update();
    viewport.addEventListener("resize", update);
    return () => viewport.removeEventListener("resize", update);
  }, []);
  return open;
}

type MobileKeyDockProps = {
  onSendKey: (key: string) => void;
  /** Controlled modifier state; the dock keeps its own when omitted. */
  modifiers?: DockModifiers;
  onModifiersChange?: (modifiers: DockModifiers) => void;
  /** Shows the Line input toggle when both are provided. */
  inputMode?: TerminalInputMode;
  onInputModeChange?: (mode: TerminalInputMode) => void;
  /** One row only (navigation keys move behind More), for when a text field already takes space. */
  compact?: boolean;
  /** The soft keyboard already sits over the home indicator, so the bottom safe-area inset is dropped. */
  keyboardOpen?: boolean;
  /** Receives clipboard text read on an explicit Paste tap; the Paste key is shown only with it. */
  onPasteText?: (text: string) => void;
  /** Blurs the active terminal input sink to dismiss the soft keyboard without losing session focus. */
  onHideKeyboard?: () => void;
};

/** Keys that already carry their chord and ignore latched modifiers. */
const FIXED_CHORD_ACTIONS = new Set([
  "ctrl-c", "ctrl-d", "ctrl-z", "ctrl-a", "ctrl-e", "ctrl-r", "ctrl-l", "ctrl-k", "ctrl-w", "shift-tab",
]);

/** Labels fit a seven-key row on a phone; the full chord is the accessible name. */
const CHORD_KEYS: ReadonlyArray<readonly [label: string, name: string, action: string]> = [
  ["Ctrl-A", "Ctrl+A", "ctrl-a"],
  ["Ctrl-E", "Ctrl+E", "ctrl-e"],
  ["Ctrl-R", "Ctrl+R", "ctrl-r"],
  ["Ctrl-L", "Ctrl+L", "ctrl-l"],
  ["Ctrl-K", "Ctrl+K", "ctrl-k"],
  ["Ctrl-W", "Ctrl+W", "ctrl-w"],
  ["\u21e7Tab", "Shift+Tab", "shift-tab"],
];

const ARROW_ICON = "size-4";
const MINI_DOCK_EDGE_GAP_PX = 8;

type MiniDockPosition = { readonly side: "left" | "right"; readonly top: number };

type ViewportBox = { readonly left: number; readonly top: number; readonly width: number; readonly height: number };

function viewportBox(): ViewportBox {
  const viewport = window.visualViewport;
  return viewport
    ? { left: viewport.offsetLeft, top: viewport.offsetTop, width: viewport.width, height: viewport.height }
    : { left: 0, top: 0, width: window.innerWidth, height: window.innerHeight };
}

export const MobileKeyDock: React.FC<MobileKeyDockProps> = ({
  onSendKey,
  modifiers: controlledModifiers,
  onModifiersChange,
  inputMode,
  onInputModeChange,
  compact = false,
  keyboardOpen = false,
  onPasteText,
  onHideKeyboard,
}) => {
  const [isExpanded, setIsExpanded] = useState(false);
  const [trackpadOpen, setTrackpadOpen] = useState(false);
  const [miniPosition, setMiniPosition] = useState<MiniDockPosition | null>(null);
  const [ownModifiers, setOwnModifiers] = useState<DockModifiers>(NO_DOCK_MODIFIERS);
  const [dockConfig, setDockConfig] = useState<MobileKeyDockConfig>(() => loadMobileKeyDockConfig());
  const [editorOpen, setEditorOpen] = useState(false);
  const [draftLabel, setDraftLabel] = useState("");
  const [draftSequence, setDraftSequence] = useState("");
  const [editorError, setEditorError] = useState<string | null>(null);

  const updateDockConfig = useCallback((updater: (current: MobileKeyDockConfig) => MobileKeyDockConfig) => {
    setDockConfig((current) => {
      const next = updater(current);
      saveMobileKeyDockConfig(next);
      return next;
    });
  }, []);

  const allPacks: readonly KeyPack[] = [...BUILTIN_KEY_PACKS, ...dockConfig.customPacks];
  const activePack = allPacks.find((pack) => pack.id === dockConfig.activePackId) ?? BUILTIN_KEY_PACKS[0]!;

  const selectPack = (packId: string) => {
    vibrate();
    updateDockConfig((current) => ({ ...current, activePackId: packId }));
  };

  const triggerCustomKey = (entry: CustomKeyEntry) => {
    vibrate();
    onSendKeyRef.current(entry.sequence);
  };

  const handleAddFavorite = (event: React.FormEvent) => {
    event.preventDefault();
    const validation = validateCustomKeyInput(draftLabel, draftSequence);
    if (!validation.ok) {
      setEditorError(validation.error);
      return;
    }
    setEditorError(null);
    updateDockConfig((current) => addFavoriteKey(current, validation.entry));
    setDraftLabel("");
    setDraftSequence("");
  };

  const handleAddPresetFavorite = (preset: CustomKeyEntry) => {
    setEditorError(null);
    updateDockConfig((current) =>
      addFavoriteKey(current, {
        label: preset.label,
        sequence: preset.sequence,
        chordLabel: preset.chordLabel,
      }),
    );
  };

  const handleResetDefaults = () => {
    setEditorError(null);
    setDraftLabel("");
    setDraftSequence("");
    setDockConfig(resetMobileKeyDockConfig());
  };
  const lastTapRef = useRef<Record<DockModifierName, number>>({ ctrl: 0, alt: 0, shift: 0 });
  const modifiers = controlledModifiers ?? ownModifiers;
  // Repeat and long-press timers fire after the render that armed them, so they read the latest
  // modifiers and callbacks through refs rather than a stale closure.
  const modifiersRef = useRef(modifiers);
  modifiersRef.current = modifiers;
  const onSendKeyRef = useRef(onSendKey);
  onSendKeyRef.current = onSendKey;
  const onModifiersChangeRef = useRef(onModifiersChange);
  onModifiersChangeRef.current = onModifiersChange;
  const controlledRef = useRef(controlledModifiers !== undefined);
  controlledRef.current = controlledModifiers !== undefined;

  const repeatDelayRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  const repeatIntervalRef = useRef<ReturnType<typeof setInterval> | null>(null);
  const longPressRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  const longPressFiredRef = useRef(false);
  const arrowSwipeRef = useRef<{ action: ArrowAction; startY: number; swiped: boolean } | null>(null);
  const trackpadAnchorRef = useRef<{ x: number; y: number } | null>(null);
  const miniDragRef = useRef<{ startY: number; startTop: number; lastX: number } | null>(null);
  const miniDockRef = useRef<HTMLDivElement | null>(null);

  const stopGestureTimers = useCallback(() => {
    if (repeatDelayRef.current !== null) clearTimeout(repeatDelayRef.current);
    if (repeatIntervalRef.current !== null) clearInterval(repeatIntervalRef.current);
    if (longPressRef.current !== null) clearTimeout(longPressRef.current);
    repeatDelayRef.current = null;
    repeatIntervalRef.current = null;
    longPressRef.current = null;
  }, []);

  useEffect(() => {
    window.addEventListener("blur", stopGestureTimers);
    return () => {
      window.removeEventListener("blur", stopGestureTimers);
      stopGestureTimers();
    };
  }, [stopGestureTimers]);

  const updateModifiers = (next: DockModifiers) => {
    modifiersRef.current = next;
    if (!controlledRef.current) setOwnModifiers(next);
    onModifiersChangeRef.current?.(next);
  };

  const vibrate = () => {
    haptic("selection");
  };

  const hideKeyboard = () => {
    vibrate();
    if (onHideKeyboard) {
      onHideKeyboard();
      return;
    }
    const active = document.activeElement;
    if (active instanceof HTMLElement) active.blur();
  };

  const toggleModifier = (name: DockModifierName) => {
    if (longPressFiredRef.current) {
      // The click that ends a long press must not undo the lock it just set.
      longPressFiredRef.current = false;
      return;
    }
    vibrate();
    const now = Date.now();
    const sinceLastTap = now - lastTapRef.current[name];
    lastTapRef.current[name] = now;
    const current = modifiersRef.current;
    updateModifiers({ ...current, [name]: nextModifierState(current[name], sinceLastTap) });
  };

  const startModifierLongPress = (name: DockModifierName) => {
    stopGestureTimers();
    longPressFiredRef.current = false;
    longPressRef.current = setTimeout(() => {
      longPressRef.current = null;
      longPressFiredRef.current = true;
      lastTapRef.current[name] = 0;
      vibrate();
      updateModifiers({ ...modifiersRef.current, [name]: "locked" });
    }, MODIFIER_LONG_PRESS_MS);
  };

  const triggerKey = (action: string) => {
    vibrate();
    if (FIXED_CHORD_ACTIONS.has(action)) {
      onSendKeyRef.current(action);
      return;
    }
    const current = modifiersRef.current;
    const prefix = modifierPrefix(current);
    if (prefix.length > 0) updateModifiers(releaseOneShotModifiers(current));
    onSendKeyRef.current(`${prefix}${action}`);
  };

  /** The first key goes out on press; holding repeats it until any release signal. */
  const startRepeat = (action: string) => {
    stopGestureTimers();
    triggerKey(action);
    repeatDelayRef.current = setTimeout(() => {
      repeatDelayRef.current = null;
      repeatIntervalRef.current = setInterval(() => triggerKey(action), HOLD_REPEAT_INTERVAL_MS);
    }, HOLD_REPEAT_INITIAL_DELAY_MS);
  };

  const paste = () => {
    if (!onPasteText) return;
    const read = navigator.clipboard?.readText?.bind(navigator.clipboard);
    if (!read) return;
    vibrate();
    read().then(
      (text) => { if (text.length > 0) onPasteText(text); },
      () => undefined,
    );
  };

  const handleTrackpadMove = (event: React.PointerEvent<HTMLDivElement>) => {
    const anchor = trackpadAnchorRef.current;
    if (!anchor) return;
    const step = trackpadSteps(event.clientX - anchor.x, event.clientY - anchor.y);
    if (step.action === null) return;
    trackpadAnchorRef.current = { x: anchor.x + step.consumedX, y: anchor.y + step.consumedY };
    for (let index = 0; index < step.count; index += 1) triggerKey(step.action);
  };

  const enterMiniDock = () => {
    stopGestureTimers();
    const box = viewportBox();
    setMiniPosition({ side: "right", top: Math.round(box.top + box.height / 2) });
  };

  const exitMiniDock = () => {
    stopGestureTimers();
    miniDragRef.current = null;
    setMiniPosition(null);
  };

  const handleMiniDragMove = (event: React.PointerEvent<HTMLElement>) => {
    const drag = miniDragRef.current;
    if (!drag) return;
    drag.lastX = event.clientX;
    const box = viewportBox();
    const height = miniDockRef.current?.getBoundingClientRect().height ?? 0;
    const minTop = box.top + MINI_DOCK_EDGE_GAP_PX;
    const maxTop = Math.max(minTop, box.top + box.height - height - MINI_DOCK_EDGE_GAP_PX);
    const top = Math.min(maxTop, Math.max(minTop, drag.startTop + event.clientY - drag.startY));
    setMiniPosition((current) => (current ? { ...current, top } : current));
  };

  const endMiniDrag = () => {
    const drag = miniDragRef.current;
    miniDragRef.current = null;
    if (!drag) return;
    const box = viewportBox();
    const side = drag.lastX < box.left + box.width / 2 ? "left" : "right";
    setMiniPosition((current) => (current ? { ...current, side } : current));
  };

  if (miniPosition !== null) {
    return (
      <div
        ref={miniDockRef}
        data-testid="mobile-key-dock-mini"
        data-side={miniPosition.side}
        className="fixed z-40 flex select-none touch-none flex-col gap-1 rounded-lg border border-chat-border bg-chat-surface p-1 shadow-lg"
        style={miniPosition.side === "left"
          ? { top: miniPosition.top, left: MINI_DOCK_EDGE_GAP_PX }
          : { top: miniPosition.top, right: MINI_DOCK_EDGE_GAP_PX }}
      >
        <button
          type="button"
          data-testid="mobile-key-dock-mini-handle"
          aria-label="Move key dock"
          title="Drag to move"
          className="flex h-6 items-center justify-center rounded text-chat-foreground-secondary"
          onPointerDown={(event) => {
            event.preventDefault();
            (event.currentTarget as Element).setPointerCapture?.(event.pointerId);
            miniDragRef.current = { startY: event.clientY, startTop: miniPosition.top, lastX: event.clientX };
          }}
          onPointerMove={handleMiniDragMove}
          onPointerUp={endMiniDrag}
          onPointerCancel={endMiniDrag}
          onLostPointerCapture={endMiniDrag}
        >
          <GripVertical className="size-4" aria-hidden="true" />
        </button>
        <KeyButton label="Esc" onClick={() => triggerKey("esc")} />
        <ModifierButton
          label="Ctrl"
          state={modifiers.ctrl}
          onClick={() => toggleModifier("ctrl")}
          onPress={() => startModifierLongPress("ctrl")}
          onRelease={stopGestureTimers}
        />
        <KeyButton
          icon={<CornerDownLeft className={ARROW_ICON} aria-hidden="true" />}
          ariaLabel="Enter"
          title="Enter"
          onClick={() => triggerKey("enter")}
        />
        <KeyButton
          icon={<Maximize2 className={ARROW_ICON} aria-hidden="true" />}
          ariaLabel="Expand key dock"
          title="Expand key dock"
          onClick={exitMiniDock}
        />
      </div>
    );
  }

  const showNavigationRow = !compact || isExpanded;
  const repeatKey = (action: string, ariaLabel: string, icon: React.ReactNode, fluid = false) => (
    <KeyButton
      icon={icon}
      ariaLabel={ariaLabel}
      fluid={fluid}
      onClick={(event) => {
        // A pointer press already sent the key; only keyboard activation (detail 0) sends here.
        if (event.detail === 0) triggerKey(action);
      }}
      onPress={() => startRepeat(action)}
      onRelease={stopGestureTimers}
    />
  );

  const arrowKey = (action: ArrowAction, ariaLabel: string, icon: React.ReactNode, fluid = false) => (
    <KeyButton
      icon={icon}
      ariaLabel={ariaLabel}
      fluid={fluid}
      title={`${ariaLabel} (swipe up for ${
        action === "left" ? "Home" : action === "right" ? "End" : action === "up" ? "Page Up" : "Page Down"
      })`}
      onClick={(event) => {
        if (event.detail === 0) triggerKey(action);
      }}
      onPress={(event) => {
        arrowSwipeRef.current = { action, startY: event.clientY, swiped: false };
        startRepeat(action);
      }}
      onPointerMove={(event) => {
        const swipe = arrowSwipeRef.current;
        if (!swipe || swipe.action !== action || swipe.swiped) return;
        if (event.clientY - swipe.startY <= ARROW_SWIPE_THRESHOLD_PX) {
          swipe.swiped = true;
          stopGestureTimers();
          haptic("light");
          onSendKeyRef.current(ARROW_SWIPE_SEQUENCES[action]);
        }
      }}
      onRelease={() => {
        arrowSwipeRef.current = null;
        stopGestureTimers();
      }}
    />
  );

  return (
    <div
      data-testid="mobile-key-dock"
      className={`z-30 w-full select-none touch-manipulation border-t border-chat-border bg-chat-surface ${keyboardOpen ? "" : "pb-safe"}`}
    >
      {isExpanded && (
        <div data-testid="mobile-key-dock-more" className="flex flex-col gap-1.5 px-2 pt-2">
          <div
            data-testid="mobile-key-dock-pack-bar"
            role="tablist"
            aria-label="Key packs"
            className="flex flex-wrap items-center gap-1"
          >
            {allPacks.map((pack) => {
              const selected = pack.id === activePack.id;
              return (
                <button
                  key={pack.id}
                  type="button"
                  role="tab"
                  aria-selected={selected}
                  data-testid={`mobile-key-pack-${pack.id}`}
                  onPointerDown={(event) => event.preventDefault()}
                  onMouseDown={(event) => event.preventDefault()}
                  onClick={() => selectPack(pack.id)}
                  className={`flex min-h-11 items-center justify-center rounded border px-2.5 text-xs font-medium transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring ${
                    selected
                      ? "border-chat-primary bg-chat-primary text-chat-primary-foreground"
                      : "border-chat-border bg-chat-surface-raised text-chat-foreground-secondary hover:bg-chat-surface-hover hover:text-chat-foreground"
                  }`}
                >
                  {pack.name}
                </button>
              );
            })}
            <button
              type="button"
              data-testid="mobile-key-dock-customize"
              aria-label="Customize keys"
              title="Customize key bar"
              onClick={() => {
                vibrate();
                setEditorError(null);
                setEditorOpen(true);
              }}
              className="ml-auto flex min-h-11 items-center justify-center gap-1 rounded border border-chat-border bg-chat-surface-raised px-2.5 text-xs font-medium text-chat-foreground transition-colors hover:bg-chat-surface-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
            >
              <Pencil className="size-3.5" aria-hidden="true" />
              <span>Customize</span>
            </button>
          </div>

          {activePack.id === CORE_PACK_ID ? (
            <div className="grid grid-cols-[repeat(auto-fill,minmax(2.75rem,1fr))] gap-1">
              <KeyButton label="~" onClick={() => triggerKey("~")} />
              <KeyButton label="`" onClick={() => triggerKey("`")} />
              <KeyButton label="|" onClick={() => triggerKey("|")} />
              <KeyButton label="/" onClick={() => triggerKey("/")} />
              <KeyButton label="\" onClick={() => triggerKey("\\")} />
              <KeyButton label="-" onClick={() => triggerKey("-")} />
              <KeyButton label="_" onClick={() => triggerKey("_")} />
              <KeyButton label="=" onClick={() => triggerKey("=")} />
              <KeyButton label="PgUp" ariaLabel="Page up" onClick={() => triggerKey("pageup")} />
              <KeyButton label="PgDn" ariaLabel="Page down" onClick={() => triggerKey("pagedown")} />
              <KeyButton label="Home" onClick={() => triggerKey("home")} />
              <KeyButton label="End" onClick={() => triggerKey("end")} />
              <KeyButton label="Ctrl-Z" onClick={() => triggerKey("ctrl-z")} />
              <KeyButton label="Ctrl-D" onClick={() => triggerKey("ctrl-d")} />
              {CHORD_KEYS.map(([label, name, action]) => (
                <KeyButton key={action} label={label} ariaLabel={name} onClick={() => triggerKey(action)} />
              ))}
              {onPasteText ? (
                <KeyButton
                  icon={<ClipboardPaste className={ARROW_ICON} aria-hidden="true" />}
                  ariaLabel="Paste"
                  title="Paste"
                  onClick={paste}
                />
              ) : null}
              <KeyButton
                icon={<Move className={ARROW_ICON} aria-hidden="true" />}
                ariaLabel="Arrow pad"
                title="Arrow pad"
                active={trackpadOpen}
                pressed={trackpadOpen}
                onClick={() => setTrackpadOpen(!trackpadOpen)}
              />
              <KeyButton
                icon={<Minimize2 className={ARROW_ICON} aria-hidden="true" />}
                ariaLabel="Mini dock"
                title="Shrink to a floating mini dock"
                onClick={enterMiniDock}
              />
            </div>
          ) : (
            <div
              data-testid="mobile-key-dock-pack-keys"
              className="grid grid-cols-[repeat(auto-fill,minmax(4.75rem,1fr))] gap-1"
            >
              {activePack.keys.map((entry) => (
                <KeyButton
                  key={entry.id}
                  label={entry.label}
                  ariaLabel={entry.label}
                  title={entry.chordLabel ? `${entry.label} (${entry.chordLabel})` : entry.label}
                  testId={`mobile-key-pack-key-${entry.id}`}
                  className="px-2 text-xs"
                  onClick={() => triggerCustomKey(entry)}
                />
              ))}
            </div>
          )}
        </div>
      )}

      {dockConfig.favorites.length > 0 && (!compact || isExpanded) ? (
        <div
          data-testid="mobile-key-dock-favorites"
          aria-label="Favorite keys"
          className="flex flex-wrap gap-1 px-1.5 pt-1.5"
        >
          {dockConfig.favorites.map((fav) => (
            <KeyButton
              key={fav.id}
              label={fav.label}
              ariaLabel={fav.label}
              title={fav.chordLabel ? `${fav.label} (${fav.chordLabel})` : fav.label}
              testId={`mobile-key-favorite-${fav.id}`}
              className="px-2 text-xs"
              onClick={() => triggerCustomKey(fav)}
            />
          ))}
        </div>
      ) : null}

      {isExpanded && trackpadOpen ? (
        <div className="grid grid-cols-[auto_1fr] gap-2 px-2 pt-2">
          <div className="grid grid-cols-3 gap-1" aria-label="Arrow keys">
            <span aria-hidden="true" />
            {repeatKey("up", "Pad up", <ArrowUp className={ARROW_ICON} aria-hidden="true" />)}
            <span aria-hidden="true" />
            {repeatKey("left", "Pad left", <ArrowLeft className={ARROW_ICON} aria-hidden="true" />)}
            {repeatKey("down", "Pad down", <ArrowDown className={ARROW_ICON} aria-hidden="true" />)}
            {repeatKey("right", "Pad right", <ArrowRight className={ARROW_ICON} aria-hidden="true" />)}
          </div>
          <div
            data-testid="mobile-key-dock-trackpad"
            aria-label="Arrow trackpad: drag to move the cursor"
            className="min-h-24 touch-none rounded border border-dashed border-chat-border bg-chat-surface-raised"
            onPointerDown={(event) => {
              event.preventDefault();
              (event.currentTarget as Element).setPointerCapture?.(event.pointerId);
              trackpadAnchorRef.current = { x: event.clientX, y: event.clientY };
            }}
            onPointerMove={handleTrackpadMove}
            onPointerUp={() => { trackpadAnchorRef.current = null; }}
            onPointerCancel={() => { trackpadAnchorRef.current = null; }}
            onLostPointerCapture={() => { trackpadAnchorRef.current = null; }}
          />
        </div>
      ) : null}

      <div data-testid="mobile-key-dock-primary" className="flex flex-nowrap gap-1 px-1.5 pt-1.5">
        <KeyButton label="Esc" fluid className="text-[11px]" onClick={() => triggerKey("esc")} />
        <KeyButton label="Tab" fluid className="text-[11px]" onClick={() => triggerKey("tab")} />
        {(["ctrl", "alt", "shift"] as const).map((name) => (
          <ModifierButton
            key={name}
            label={name === "ctrl" ? "Ctrl" : name === "alt" ? "Alt" : "Shift"}
            state={modifiers[name]}
            fluid
            className="text-[11px]"
            onClick={() => toggleModifier(name)}
            onPress={() => startModifierLongPress(name)}
            onRelease={stopGestureTimers}
          />
        ))}
        <KeyButton label="Ctrl-C" fluid onClick={() => triggerKey("ctrl-c")} className="font-bold text-[11px] text-chat-danger" />
        <KeyButton
          icon={<SlidersHorizontal className="size-4" aria-hidden="true" />}
          active={isExpanded}
          pressed={isExpanded}
          fluid
          onClick={() => setIsExpanded(!isExpanded)}
          title="More keys"
          ariaLabel="More keys"
        />
        {/* The mode toggle belongs to the always-visible row: in line mode the navigation row
            collapses while the line input is focused, and a toggle that collapsed with it would
            leave the user no way back to direct input. */}
        {inputMode !== undefined && onInputModeChange ? (
          <KeyButton
            label="Line"
            active={inputMode === "line"}
            pressed={inputMode === "line"}
            fluid
            className="text-[11px]"
            title={inputMode === "line" ? "Line input: edit a whole line, then send it" : "Direct input: every key goes straight to the terminal"}
            testId="remote-terminal-input-mode-toggle"
            onClick={() => onInputModeChange(inputMode === "line" ? "direct" : "line")}
          />
        ) : null}
      </div>

      {showNavigationRow ? (
        <div data-testid="mobile-key-dock-navigation" className="flex flex-nowrap gap-1 px-1.5 pt-1">
          {arrowKey("left", "Left", <ArrowLeft className={ARROW_ICON} aria-hidden="true" />, true)}
          {arrowKey("up", "Up", <ArrowUp className={ARROW_ICON} aria-hidden="true" />, true)}
          {arrowKey("down", "Down", <ArrowDown className={ARROW_ICON} aria-hidden="true" />, true)}
          {arrowKey("right", "Right", <ArrowRight className={ARROW_ICON} aria-hidden="true" />, true)}
          {repeatKey("backspace", "Backspace", <Delete className={ARROW_ICON} aria-hidden="true" />, true)}
          <KeyButton
            icon={<CornerDownLeft className={ARROW_ICON} aria-hidden="true" />}
            ariaLabel="Enter"
            title="Enter"
            fluid
            onClick={() => triggerKey("enter")}
          />
          <KeyButton
            icon={<ChevronDown className={ARROW_ICON} aria-hidden="true" />}
            ariaLabel="Hide keyboard"
            title="Hide keyboard"
            testId="mobile-key-dock-hide-keyboard"
            fluid
            onClick={hideKeyboard}
          />
        </div>
      ) : null}
      <div className="h-1.5" aria-hidden="true" />

      <MobileSheet
        open={editorOpen}
        onOpenChange={(open) => {
          setEditorOpen(open);
          if (!open) setEditorError(null);
        }}
        title="Customize Key Bar"
        ariaLabel="Customize key bar"
        testId="mobile-key-editor-sheet"
      >
        <div className="flex flex-col gap-4 px-2 py-2">
          <form onSubmit={handleAddFavorite} className="flex flex-col gap-2" noValidate>
            <div className="text-xs font-semibold uppercase tracking-wide text-chat-foreground-secondary">
              Add Favorite Key
            </div>
            <div className="grid grid-cols-2 gap-2">
              <label className="flex flex-col gap-1 text-xs text-chat-foreground-secondary">
                <span>Label</span>
                <input
                  type="text"
                  aria-label="Key label"
                  data-testid="mobile-key-editor-label"
                  value={draftLabel}
                  onChange={(event) => {
                    setDraftLabel(event.target.value);
                    if (editorError) setEditorError(null);
                  }}
                  placeholder="질문"
                  className="min-h-11 rounded border border-chat-border bg-chat-screen px-2.5 text-sm text-chat-foreground outline-none focus-visible:ring-1 focus-visible:ring-ring"
                />
              </label>
              <label className="flex flex-col gap-1 text-xs text-chat-foreground-secondary">
                <span>Chord or sequence</span>
                <input
                  type="text"
                  aria-label="Chord or sequence"
                  data-testid="mobile-key-editor-sequence"
                  value={draftSequence}
                  onChange={(event) => {
                    setDraftSequence(event.target.value);
                    if (editorError) setEditorError(null);
                  }}
                  placeholder="Alt+A or /answer"
                  className="min-h-11 rounded border border-chat-border bg-chat-screen px-2.5 font-mono text-sm text-chat-foreground outline-none focus-visible:ring-1 focus-visible:ring-ring"
                />
              </label>
            </div>
            {editorError ? (
              <p
                role="alert"
                data-testid="mobile-key-editor-error"
                className="text-xs font-medium text-chat-danger"
              >
                {editorError}
              </p>
            ) : null}
            <button
              type="submit"
              data-testid="mobile-key-editor-add"
              className="flex min-h-11 items-center justify-center gap-1.5 rounded border border-chat-primary bg-chat-primary px-3 text-sm font-medium text-chat-primary-foreground transition-colors hover:bg-chat-primary/90 focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
            >
              <Plus className="size-4" aria-hidden="true" />
              <span>Add key</span>
            </button>
          </form>

          <div className="flex flex-col gap-1.5">
            <div className="text-xs font-semibold uppercase tracking-wide text-chat-foreground-secondary">
              Agent / Q&amp;A Presets
            </div>
            <div className="flex flex-wrap gap-1.5">
              {BUILTIN_AGENT_QA_KEYS.map((preset) => (
                <button
                  key={preset.id}
                  type="button"
                  data-testid={`mobile-key-editor-preset-${preset.id}`}
                  onClick={() => handleAddPresetFavorite(preset)}
                  className="flex min-h-11 items-center gap-1.5 rounded border border-chat-border bg-chat-surface-raised px-2.5 text-xs font-medium text-chat-foreground transition-colors hover:bg-chat-surface-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
                >
                  <Plus className="size-3.5" aria-hidden="true" />
                  <span>{preset.label}</span>
                  {preset.chordLabel && preset.chordLabel !== preset.label ? (
                    <span className="font-mono text-[11px] text-chat-foreground-secondary">{preset.chordLabel}</span>
                  ) : null}
                </button>
              ))}
            </div>
          </div>

          <div className="flex flex-col gap-1.5">
            <div className="flex items-center justify-between">
              <span className="text-xs font-semibold uppercase tracking-wide text-chat-foreground-secondary">
                Favorites ({dockConfig.favorites.length})
              </span>
              <button
                type="button"
                data-testid="mobile-key-editor-reset"
                onClick={handleResetDefaults}
                className="flex min-h-11 items-center gap-1 rounded px-2 text-xs font-medium text-chat-foreground-secondary transition-colors hover:bg-chat-surface-hover hover:text-chat-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
              >
                <RotateCcw className="size-3.5" aria-hidden="true" />
                <span>Reset defaults</span>
              </button>
            </div>

            {dockConfig.favorites.length === 0 ? (
              <p className="rounded border border-dashed border-chat-border px-3 py-3 text-xs text-chat-foreground-secondary">
                No favorite keys yet. Add a custom chord above or pin one from Agent / Q&amp;A.
              </p>
            ) : (
              <ul data-testid="mobile-key-editor-list" className="flex flex-col gap-1.5">
                {dockConfig.favorites.map((item, index) => (
                  <li
                    key={item.id}
                    data-testid={`mobile-key-editor-item-${item.id}`}
                    className="flex items-center gap-1.5 rounded border border-chat-border bg-chat-surface-raised px-2.5 py-1"
                  >
                    <div className="min-w-0 flex-1">
                      <div className="truncate text-sm font-medium text-chat-foreground">{item.label}</div>
                      <div className="truncate font-mono text-xs text-chat-foreground-secondary">
                        {item.chordLabel ?? formatSequenceCaption(item.sequence)}
                      </div>
                    </div>
                    <button
                      type="button"
                      aria-label={`Move ${item.label} up`}
                      disabled={index === 0}
                      onClick={() => updateDockConfig((current) => reorderFavoriteKey(current, item.id, "up"))}
                      className="flex min-h-11 min-w-11 items-center justify-center rounded border border-chat-border bg-chat-surface text-chat-foreground disabled:opacity-40 focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
                    >
                      <ChevronUp className="size-4" aria-hidden="true" />
                    </button>
                    <button
                      type="button"
                      aria-label={`Move ${item.label} down`}
                      disabled={index === dockConfig.favorites.length - 1}
                      onClick={() => updateDockConfig((current) => reorderFavoriteKey(current, item.id, "down"))}
                      className="flex min-h-11 min-w-11 items-center justify-center rounded border border-chat-border bg-chat-surface text-chat-foreground disabled:opacity-40 focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
                    >
                      <ChevronDown className="size-4" aria-hidden="true" />
                    </button>
                    <button
                      type="button"
                      aria-label={`Delete ${item.label}`}
                      onClick={() => updateDockConfig((current) => removeFavoriteKey(current, item.id))}
                      className="flex min-h-11 min-w-11 items-center justify-center rounded border border-chat-border bg-chat-surface text-chat-danger focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
                    >
                      <Trash2 className="size-4" aria-hidden="true" />
                    </button>
                  </li>
                ))}
              </ul>
            )}
          </div>
        </div>
      </MobileSheet>
    </div>
  );
};

function ModifierButton({
  label,
  state,
  onClick,
  onPress,
  onRelease,
  fluid,
  className = "",
}: {
  label: string;
  state: DockModifierState;
  onClick: () => void;
  onPress?: () => void;
  onRelease?: () => void;
  fluid?: boolean;
  className?: string;
}) {
  return (
    <KeyButton
      label={label}
      active={state !== "off"}
      pressed={state !== "off"}
      dataState={state}
      fluid={fluid}
      onClick={onClick}
      onPress={onPress}
      onRelease={onRelease}
      title={state === "locked" ? `${label} locked` : state === "oneshot" ? `${label} for the next key` : "Tap for the next key, double-tap or hold to lock"}
      className={`font-semibold ${className}`}
      indicator={
        state === "locked" ? (
          <Lock data-testid="dock-modifier-locked" className="size-3" aria-hidden="true" />
        ) : state === "oneshot" ? (
          <span data-testid="dock-modifier-oneshot" className="size-1.5 rounded-full bg-current" aria-hidden="true" />
        ) : null
      }
    />
  );
}

function KeyButton({
  label,
  icon,
  active,
  onClick,
  onPress,
  onPointerMove,
  onRelease,
  className = "",
  title,
  ariaLabel,
  pressed,
  dataState,
  testId,
  indicator,
  fluid = false,
}: {
  label?: string;
  icon?: React.ReactNode;
  active?: boolean;
  onClick: (event: React.MouseEvent<HTMLButtonElement>) => void;
  /** Pointer press, for hold-to-repeat and long-press; focus stays where it was either way. */
  onPress?: (event: React.PointerEvent<HTMLButtonElement>) => void;
  /** Pointer movement while pressed (e.g. swipe-up arrow shortcuts). */
  onPointerMove?: (event: React.PointerEvent<HTMLButtonElement>) => void;
  /** Every way a press can end, so no repeat or long-press timer outlives the finger. */
  onRelease?: () => void;
  className?: string;
  title?: string;
  ariaLabel?: string;
  pressed?: boolean;
  dataState?: string;
  testId?: string;
  indicator?: React.ReactNode;
  /** Let flex rows size the button without forcing a 44px minimum width that wraps narrow viewports. */
  fluid?: boolean;
}) {
  return (
    <button
      type="button"
      onClick={onClick}
      onPointerDown={(e) => {
        e.preventDefault();
        onPress?.(e);
      }}
      onPointerMove={onPointerMove}
      // WebKit on iOS still moves focus on the compatibility mousedown it synthesizes after the
      // tap, even with pointerdown prevented. That blur closes the soft keyboard, the dock jumps
      // down with it, and the click lands on nothing, so the first key after typing was lost.
      onMouseDown={(e) => e.preventDefault()}
      onPointerUp={onRelease}
      onPointerCancel={onRelease}
      onPointerLeave={onRelease}
      onLostPointerCapture={onRelease}
      onBlur={onRelease}
      title={title}
      aria-label={ariaLabel}
      aria-pressed={pressed}
      data-state={dataState}
      data-testid={testId}
      className={`flex min-h-11 items-center justify-center gap-0.5 whitespace-nowrap rounded border px-1 font-mono font-medium transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring ${
        fluid ? "min-w-0 flex-auto" : "min-w-11 text-xs"
      } ${
        active
          ? "border-chat-primary bg-chat-primary text-chat-primary-foreground"
          : "border-chat-border bg-chat-surface-raised text-chat-foreground hover:bg-chat-surface-hover"
      } ${className}`}
    >
      {icon || label}
      {indicator}
    </button>
  );
}
