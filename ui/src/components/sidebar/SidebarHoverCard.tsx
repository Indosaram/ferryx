import { useDndMonitor } from "@dnd-kit/core";
import { createContext, useCallback, useContext, useEffect, useId, useLayoutEffect, useMemo, useRef, useState, useSyncExternalStore, type HTMLAttributes, type ReactNode, type RefObject } from "react";
import { createPortal } from "react-dom";
import type { HostPlatform } from "../../lib/platform";
import type { HostConnectivity } from "../../lib/types";
import { floatingSurface } from "../../lib/surface";
import { MachinePlatformMark } from "./MachinePlatformMark";
import type { SidebarRowLive } from "./sidebarModel";

export type SidebarHoverCardPayload = {
  readonly title: string;
  readonly hostLabel?: string | null;
  readonly hostPlatform?: HostPlatform | null;
  readonly hostConnectivity?: HostConnectivity | null;
  readonly activityLabel: string;
  readonly detail: string;
  readonly stale?: boolean;
};

export function sidebarActivityLabel(live: SidebarRowLive): string {
  if (live.supervisorTyping) return "Supervisor typing";
  switch (live.slot) {
    case "waiting": return "Needs input";
    case "working": return "Running";
    case "failed": return "Failed";
    case "unread": return "Unread";
    case "done": return "Done";
    case "stale": return "Stale";
    default: return "Idle";
  }
}

/**
 * Warms data for a hovered row (e.g. a workspace snapshot). It receives an `AbortSignal` that
 * fires when the pointer moves on, and may return a release callback. It must only load data:
 * attaching or mounting a native terminal surface from a hover is never allowed.
 */
export type SidebarHoverPreload = (signal: AbortSignal) => void | (() => void);

export const SIDEBAR_HOVER_PRELOAD_DELAY_MS = 50;

type PreloadSlot = {
  id: string;
  controller: AbortController;
  timer: ReturnType<typeof setTimeout> | null;
  release: (() => void) | null;
};

/** The single preload slot shared by every sidebar row: entering a row always frees the previous one. */
let preloadSlot: PreloadSlot | null = null;

function releaseSidebarHoverPreload(id?: string) {
  const slot = preloadSlot;
  if (!slot || (id !== undefined && slot.id !== id)) return;
  preloadSlot = null;
  if (slot.timer !== null) clearTimeout(slot.timer);
  slot.controller.abort();
  slot.release?.();
}

function scheduleSidebarHoverPreload(id: string, onPreload: SidebarHoverPreload) {
  releaseSidebarHoverPreload();
  const slot: PreloadSlot = { id, controller: new AbortController(), timer: null, release: null };
  slot.timer = setTimeout(() => {
    slot.timer = null;
    const release = onPreload(slot.controller.signal);
    if (typeof release === "function") slot.release = release;
  }, SIDEBAR_HOVER_PRELOAD_DELAY_MS);
  preloadSlot = slot;
}

type OpenIdStore = {
  get: () => string | undefined;
  set: (next: string | undefined) => void;
  subscribe: (listener: () => void) => () => void;
};

function createOpenIdStore(): OpenIdStore {
  let current: string | undefined = undefined;
  const listeners = new Set<() => void>();
  return {
    get: () => current,
    set(next) {
      if (current === next) return;
      current = next;
      for (const listener of listeners) listener();
    },
    subscribe(listener) {
      listeners.add(listener);
      return () => {
        listeners.delete(listener);
      };
    },
  };
}

const NOOP_SUBSCRIBE = () => () => {};
const NOOP_ENTER = () => undefined;
const NOOP_PRELOAD = () => undefined;
const DISABLED_OPEN_ID_STORE: OpenIdStore = {
  get: () => undefined,
  set: () => undefined,
  subscribe: NOOP_SUBSCRIBE,
};

type OpenCard = { id: string; trigger: HTMLElement; boundary: HTMLElement; payload: SidebarHoverCardPayload };
type CardContext = {
  openIdStore: OpenIdStore;
  tooltipId: string;
  keyboard: RefObject<boolean | null>;
  enter: (id: string, trigger: HTMLElement, payload: SidebarHoverCardPayload, immediate: boolean) => void;
  dismiss: (id?: string, warm?: boolean) => void;
  preload: (id: string, onPreload: SidebarHoverPreload) => void;
  setDragging: (dragging: boolean) => void;
};
const Context = createContext<CardContext | null>(null);

export function SidebarHoverCardProvider({ children, disabled = false }: { children: ReactNode; disabled?: boolean }) {
  const outer = useContext(Context);
  const dismiss = outer?.dismiss;
  useEffect(() => { if (disabled) dismiss?.(); }, [disabled, dismiss]);
  const disabledOuter = useMemo<CardContext | null>(
    () =>
      outer
        ? {
            ...outer,
            openIdStore: DISABLED_OPEN_ID_STORE,
            enter: NOOP_ENTER,
            preload: NOOP_PRELOAD,
          }
        : null,
    [outer],
  );
  return outer ? <Context.Provider value={disabled ? disabledOuter : outer}>{children}</Context.Provider> : (
    <HoverCardRoot disabled={disabled}>{children}</HoverCardRoot>
  );
}

function HoverCardRoot({ children, disabled }: { children: ReactNode; disabled: boolean }) {
  const tooltipId = useId();
  const openIdStore = useMemo(() => createOpenIdStore(), []);
  const [card, setCard] = useState<OpenCard | null>(null);
  const current = useRef<OpenCard | null>(null);
  const pending = useRef<string | null>(null);
  const timer = useRef<ReturnType<typeof setTimeout> | null>(null);
  const boundaryObserver = useRef<ResizeObserver | null>(null);
  const warmUntil = useRef(0);
  const keyboard = useRef<boolean | null>(null);
  const dragging = useRef(false);
  const disabledRef = useRef(disabled);
  disabledRef.current = disabled;
  const surface = useRef<HTMLDivElement>(null);
  const [position, setPosition] = useState({ left: 0, top: 8, width: 120 });

  const dismiss = useCallback((id?: string, warm = false) => {
    if (id && current.current?.id !== id && pending.current !== id) return;
    if (timer.current !== null) clearTimeout(timer.current);
    timer.current = null;
    boundaryObserver.current?.disconnect();
    boundaryObserver.current = null;
    pending.current = null;
    warmUntil.current = warm && current.current ? Date.now() + 400 : 0;
    current.current = null;
    openIdStore.set(undefined);
    setCard(null);
  }, [openIdStore]);
  const enter = useCallback((id: string, trigger: HTMLElement, payload: SidebarHoverCardPayload, immediate: boolean) => {
    if (disabledRef.current || dragging.current) return;
    const boundary = trigger.closest<HTMLElement>('[data-sidebar-boundary="true"]');
    if (!boundary) return;
    const warm = Date.now() < warmUntil.current;
    dismiss();
    pending.current = id;
    if (typeof ResizeObserver !== "undefined") {
      const initialRect = boundary.getBoundingClientRect();
      boundaryObserver.current = new ResizeObserver(() => {
        const rect = boundary.getBoundingClientRect();
        if (rect.width !== initialRect.width || rect.height !== initialRect.height) dismiss();
      });
      boundaryObserver.current.observe(boundary);
    }
    const open = () => {
      timer.current = null;
      pending.current = null;
      if (!trigger.isConnected || disabledRef.current || dragging.current) return;
      const next = { id, trigger, boundary, payload };
      current.current = next;
      openIdStore.set(id);
      setCard(next);
    };
    if (immediate || warm) open();
    else timer.current = setTimeout(open, 400);
  }, [dismiss, openIdStore]);
  const preload = useCallback((id: string, onPreload: SidebarHoverPreload) => {
    if (disabledRef.current || dragging.current) return;
    scheduleSidebarHoverPreload(id, onPreload);
  }, []);
  const setDragging = useCallback((value: boolean) => {
    dragging.current = value;
    if (value) releaseSidebarHoverPreload();
    dismiss();
  }, [dismiss]);

  useEffect(() => {
    const keydown = (event: KeyboardEvent) => {
      if (["Tab", "ArrowUp", "ArrowDown", "ArrowLeft", "ArrowRight"].includes(event.key)) keyboard.current = true;
      if (event.key === "Escape") dismiss();
    };
    const pointerdown = () => { keyboard.current = false; dismiss(); };
    const invalidate = () => dismiss();
    document.addEventListener("keydown", keydown, true);
    document.addEventListener("pointerdown", pointerdown, true);
    document.addEventListener("scroll", invalidate, true);
    window.addEventListener("resize", invalidate);
    return () => {
      document.removeEventListener("keydown", keydown, true);
      document.removeEventListener("pointerdown", pointerdown, true);
      document.removeEventListener("scroll", invalidate, true);
      window.removeEventListener("resize", invalidate);
      if (timer.current !== null) clearTimeout(timer.current);
      boundaryObserver.current?.disconnect();
    };
  }, [dismiss]);
  useEffect(() => {
    if (!disabled) return;
    releaseSidebarHoverPreload();
    dismiss();
  }, [disabled, dismiss]);
  useLayoutEffect(() => {
    if (!card || !surface.current) return;
    const boundaryRect = card.boundary.getBoundingClientRect();
    const triggerRect = card.trigger.getBoundingClientRect();
    const width = Math.max(Math.min(boundaryRect.width - 16, 280), Math.min(boundaryRect.width - 8, 120));
    surface.current.style.width = `${width}px`;
    const cardHeight = surface.current.getBoundingClientRect().height;
    const left = Math.max(boundaryRect.left + 8, Math.min(triggerRect.left, Math.max(boundaryRect.left + 8, boundaryRect.right - width - 8)));
    const below = triggerRect.bottom + 4;
    const preferredTop = below + cardHeight > window.innerHeight - 8 ? triggerRect.top - cardHeight - 4 : below;
    const top = Math.max(8, Math.min(preferredTop, Math.max(8, window.innerHeight - 8 - cardHeight)));
    setPosition({ left, top, width });
  }, [card]);
  const value = useMemo(() => ({ openIdStore, tooltipId, keyboard, enter, dismiss, preload, setDragging }), [openIdStore, tooltipId, enter, dismiss, preload, setDragging]);
  const connectivity = card?.payload.hostConnectivity;
  return <Context.Provider value={value}>
    {children}
    {card && !disabled ? createPortal(
      <div ref={surface} role="tooltip" id={tooltipId} style={position}
        className={floatingSurface("fixed z-50 pointer-events-none rounded-md px-2.5 py-2 text-[11px]", "max-h-[45vh] overflow-hidden break-words")}>
        <div className="font-semibold text-popover-foreground break-words">{card.payload.title}</div>
        <div className="flex items-center gap-1 text-muted-foreground">
          {card.payload.hostLabel ? <><MachinePlatformMark platform={card.payload.hostPlatform} className="size-3 shrink-0" /><span className="min-w-0 break-words">{card.payload.hostLabel}</span></> : <span>This computer</span>}
          {connectivity ? <span>{({ online: "Online", offline: "Offline", checking: "Checking", ssh: "SSH" })[connectivity]}</span> : null}
        </div>
        <div>{card.payload.activityLabel}</div>
        <div className="font-mono text-[10px] text-muted-foreground break-all">{card.payload.detail}</div>
      </div>, document.body,
    ) : null}
  </Context.Provider>;
}

export function useSidebarHoverCardTrigger({ id, payload, disabled = false, onPreload }: {
  id: string;
  payload: SidebarHoverCardPayload;
  disabled?: boolean;
  /** Fired after the pointer rests on the row for `SIDEBAR_HOVER_PRELOAD_DELAY_MS`; never on touch. */
  onPreload?: SidebarHoverPreload;
}): HTMLAttributes<HTMLElement> {
  const context = useContext(Context);
  const dismiss = context?.dismiss;
  const subscribe = context && !disabled ? context.openIdStore.subscribe : NOOP_SUBSCRIBE;
  const isOpen = useSyncExternalStore(
    subscribe,
    () => (context && !disabled ? context.openIdStore.get() === id : false),
    () => false,
  );
  useEffect(() => () => {
    dismiss?.(id);
    releaseSidebarHoverPreload(id);
  }, [dismiss, id]);
  useEffect(() => {
    if (!disabled) return;
    dismiss?.(id);
    releaseSidebarHoverPreload(id);
  }, [disabled, dismiss, id]);
  if (!context || disabled) return {};
  return {
    "aria-describedby": isOpen ? context.tooltipId : undefined,
    onPointerEnter: (event) => {
      if (event.pointerType === "touch") return;
      context.enter(id, event.currentTarget, payload, false);
      if (onPreload) context.preload(id, onPreload);
    },
    onPointerLeave: () => {
      context.dismiss(id, true);
      releaseSidebarHoverPreload(id);
    },
    onPointerDown: () => context.dismiss(),
    onBlur: () => context.dismiss(id),
    onFocus: (event) => {
      let focusVisible = false;
      try { focusVisible = event.currentTarget.matches(":focus-visible"); } catch { /* Older engines: keyboard tracking is the fallback. */ }
      if (context.keyboard.current === true || (context.keyboard.current === null && focusVisible)) context.enter(id, event.currentTarget, payload, true);
    },
  };
}

export function useSidebarHoverCardDismiss() {
  return useContext(Context)?.dismiss;
}

export function SidebarHoverCardDndMonitor() {
  const context = useContext(Context);
  useDndMonitor({
    onDragStart: () => context?.setDragging(true),
    onDragEnd: () => context?.setDragging(false),
    onDragCancel: () => context?.setDragging(false),
  });
  return null;
}
