import { useEffect, useRef, useState } from "react";
import {
  domModifiers,
  isImeKey,
  keyInputs,
  mouseButton,
  onOffscreenCaret,
  onOffscreenContextMenu,
  onOffscreenCursor,
  sendOffscreenInput,
  wheelDelta,
  type OffscreenCaret,
  type OffscreenInput,
} from "../../lib/browserOffscreen";
import { openContextMenu } from "../../lib/contextMenu";

/**
 * The input layer of an off-screen Chromium tab: covers the pane under the page's subsurface
 * (which takes no input) and forwards pointer, wheel, keyboard and input-method events to the
 * engine. A transparent textarea holds keyboard focus, so the system input method composes
 * into it at the page's caret.
 */
export function BrowserOffscreenInput({ browserId }: { browserId: string }) {
  const layerRef = useRef<HTMLDivElement>(null);
  const textRef = useRef<HTMLTextAreaElement>(null);
  const [cursor, setCursor] = useState("default");
  const [caret, setCaret] = useState<OffscreenCaret | null>(null);
  const composingRef = useRef(false);
  const pendingMoveRef = useRef<OffscreenInput | null>(null);
  const moveFrameRef = useRef<number | null>(null);
  const pendingWheelRef = useRef<{
    x: number;
    y: number;
    deltaX: number;
    deltaY: number;
    modifiers: number;
  } | null>(null);
  const wheelFrameRef = useRef<number | null>(null);
  const cachedRectRef = useRef<DOMRect | null>(null);

  const getLayerRect = (layer: HTMLElement): DOMRect => {
    const cached = cachedRectRef.current;
    if (cached && (cached.width > 0 || cached.height > 0)) return cached;
    const next = layer.getBoundingClientRect();
    if (next.width > 0 || next.height > 0) {
      cachedRectRef.current = next;
    }
    return next;
  };

  const flushPendingWheel = () => {
    if (wheelFrameRef.current !== null) {
      cancelAnimationFrame(wheelFrameRef.current);
      wheelFrameRef.current = null;
    }
    const pending = pendingWheelRef.current;
    pendingWheelRef.current = null;
    if (pending && (pending.deltaX !== 0 || pending.deltaY !== 0)) {
      sendRef.current({ kind: "wheel", ...pending });
    }
  };

  const send = (input: OffscreenInput) => {
    void sendOffscreenInput(browserId, input).catch(() => undefined);
  };
  const sendRef = useRef(send);
  sendRef.current = send;

  useEffect(() => {
    let disposed = false;
    const cleanups: Array<() => void> = [];
    let menuAbort: AbortController | null = null;
    const keep = (promise: Promise<() => void>) => {
      void promise
        .then((cleanup) => (disposed ? cleanup() : cleanups.push(cleanup)))
        .catch(() => undefined);
    };
    keep(onOffscreenCursor((payload) => {
      if (payload.browserId === browserId) setCursor(payload.cursor);
    }));
    keep(onOffscreenCaret((payload) => {
      if (payload.browserId === browserId) setCaret(payload);
    }));
    keep(onOffscreenContextMenu((payload) => {
      if (payload.browserId !== browserId) return;
      menuAbort?.abort();
      const abort = new AbortController();
      menuAbort = abort;
      let replied = false;
      const reply = (commandId: number | null) => {
        if (replied) return;
        replied = true;
        void sendOffscreenInput(browserId, {
          kind: "contextMenuSelect",
          requestId: payload.requestId,
          commandId,
        }).catch(() => undefined);
      };
      const layer = layerRef.current;
      const hiddenAncestor = layer?.closest('[hidden], [aria-hidden="true"]') ?? null;
      const rect = layer?.getBoundingClientRect() ?? null;
      const hiddenStyle =
        layer &&
        typeof getComputedStyle === "function" &&
        (getComputedStyle(layer).display === "none" ||
          getComputedStyle(layer).visibility === "hidden");
      // If a secondary/hidden instance ever receives the broadcast event, ignore it silently so
      // it neither opens a duplicate popup at (0, 0) nor cancels the visible pane's active menu.
      if (!layer || !layer.isConnected || hiddenAncestor || hiddenStyle || !rect || rect.width <= 0 || rect.height <= 0) {
        return;
      }
      const position = {
        x: rect.left + payload.x,
        y: rect.top + payload.y,
      };
      void openContextMenu(
        "cmd_native_popup_menu",
        payload.items,
        position,
        (id) => {
          const parsed = Number.parseInt(id, 10);
          reply(Number.isFinite(parsed) ? parsed : null);
        },
        {
          signal: abort.signal,
          ariaLabel: "Page context menu",
          nativeYield: "off",
          onDismiss: () => reply(null),
        },
      ).catch(() => reply(null));
    }));
    return () => {
      disposed = true;
      menuAbort?.abort();
      menuAbort = null;
      cleanups.forEach((cleanup) => cleanup());
      if (moveFrameRef.current !== null) cancelAnimationFrame(moveFrameRef.current);
      if (wheelFrameRef.current !== null) {
        cancelAnimationFrame(wheelFrameRef.current);
        wheelFrameRef.current = null;
      }
      pendingWheelRef.current = null;
    };
  }, [browserId]);

  // Wheel listeners added by React are passive, and a passive listener cannot keep the app
  // from scrolling its own containers. High-frequency wheel ticks are coalesced to one IPC per
  // animation frame with a ResizeObserver/scroll-invalidated bounding rect cache.
  useEffect(() => {
    const layer = layerRef.current;
    if (!layer) return;
    const invalidateRect = () => {
      cachedRectRef.current = null;
    };
    const resizeObserver = typeof ResizeObserver !== "undefined" ? new ResizeObserver(invalidateRect) : null;
    resizeObserver?.observe(layer);
    window.addEventListener("resize", invalidateRect, { passive: true });
    window.addEventListener("scroll", invalidateRect, { passive: true, capture: true });

    const onWheel = (event: WheelEvent) => {
      event.preventDefault();
      const rect = getLayerRect(layer);
      const x = event.clientX - rect.left;
      const y = event.clientY - rect.top;
      const { deltaX, deltaY } = wheelDelta(event, rect.height || layer.clientHeight);
      const modifiers = domModifiers(event);
      const existing = pendingWheelRef.current;
      if (existing && existing.modifiers !== modifiers) {
        flushPendingWheel();
      }
      const current = pendingWheelRef.current;
      if (current) {
        current.x = x;
        current.y = y;
        current.deltaX += deltaX;
        current.deltaY += deltaY;
      } else {
        pendingWheelRef.current = { x, y, deltaX, deltaY, modifiers };
      }
      if (wheelFrameRef.current === null) {
        wheelFrameRef.current = requestAnimationFrame(() => {
          wheelFrameRef.current = null;
          const pending = pendingWheelRef.current;
          pendingWheelRef.current = null;
          if (pending && (pending.deltaX !== 0 || pending.deltaY !== 0)) {
            sendRef.current({ kind: "wheel", ...pending });
          }
        });
      }
    };
    layer.addEventListener("wheel", onWheel, { passive: false });
    return () => {
      layer.removeEventListener("wheel", onWheel);
      resizeObserver?.disconnect();
      window.removeEventListener("resize", invalidateRect);
      window.removeEventListener("scroll", invalidateRect, true);
      cachedRectRef.current = null;
      if (wheelFrameRef.current !== null) {
        cancelAnimationFrame(wheelFrameRef.current);
        wheelFrameRef.current = null;
      }
      pendingWheelRef.current = null;
    };
  }, []);

  const mouse = (event: React.MouseEvent, action: "move" | "down" | "up" | "leave") => {
    const layer = layerRef.current;
    if (!layer) return;
    const button = action === "move" || action === "leave" ? "none" : mouseButton(event.button);
    if (button === null) return;
    const rect = getLayerRect(layer);
    const x = event.clientX - rect.left;
    const y = event.clientY - rect.top;
    const input: OffscreenInput = {
      kind: "mouse",
      action,
      x,
      y,
      button,
      clicks: action === "down" || action === "up" ? Math.max(1, event.detail) : 0,
      modifiers: domModifiers(event.nativeEvent),
    };
    if (action !== "move") {
      flushPendingWheel();
      pendingMoveRef.current = null;
      sendRef.current(input);
      return;
    }
    // Moves are coalesced to one per frame.
    pendingMoveRef.current = input;
    if (moveFrameRef.current !== null) return;
    moveFrameRef.current = requestAnimationFrame(() => {
      moveFrameRef.current = null;
      const pending = pendingMoveRef.current;
      pendingMoveRef.current = null;
      if (pending) sendRef.current(pending);
    });
  };

  const commitText = (text: string) => {
    if (text) send({ kind: "ime", action: "commit", text });
    if (textRef.current) textRef.current.value = "";
  };

  return (
    <div
      ref={layerRef}
      data-testid="browser-offscreen-input"
      className="absolute inset-0"
      style={{ cursor }}
      // Captured, a drag that leaves the pane (a text selection) still ends in the page.
      onPointerDown={(event) => layerRef.current?.setPointerCapture?.(event.pointerId)}
      onMouseMove={(event) => mouse(event, "move")}
      onMouseDown={(event) => {
        // The page takes the keyboard; the textarea keeps the DOM focus for it.
        textRef.current?.focus({ preventScroll: true });
        event.preventDefault();
        mouse(event, "down");
      }}
      onMouseUp={(event) => mouse(event, "up")}
      onMouseLeave={(event) => mouse(event, "leave")}
      onContextMenu={(event) => event.preventDefault()}
    >
      <textarea
        ref={textRef}
        aria-label="Web page"
        data-testid="browser-offscreen-keyboard"
        className="pointer-events-none absolute resize-none overflow-hidden border-0 bg-transparent p-0 text-transparent caret-transparent outline-none"
        style={{
          left: caret?.x ?? 0,
          top: caret?.y ?? 0,
          width: 1,
          height: Math.max(caret?.height ?? 16, 1),
          opacity: 0,
        }}
        autoComplete="off"
        autoCorrect="off"
        spellCheck={false}
        onFocus={() => send({ kind: "focus", focused: true })}
        onBlur={() => {
          if (composingRef.current) {
            composingRef.current = false;
            send({ kind: "ime", action: "finish" });
          }
          send({ kind: "focus", focused: false });
        }}
        onKeyDown={(event) => {
          // A chord Ferryx claimed (its capture-phase shortcut listeners ran first) is not the page's.
          if (event.nativeEvent.defaultPrevented || isImeKey(event.nativeEvent)) return;
          const native = event.nativeEvent;
          // A key typing more than one UTF-16 unit (an emoji key) goes in as text.
          if (!native.ctrlKey && !native.metaKey && native.key.length > 1 && [...native.key].length === 1) {
            event.preventDefault();
            commitText(native.key);
            return;
          }
          event.preventDefault();
          keyInputs(native, "down").forEach(send);
        }}
        onKeyUp={(event) => {
          if (event.nativeEvent.defaultPrevented || isImeKey(event.nativeEvent)) return;
          event.preventDefault();
          keyInputs(event.nativeEvent, "up").forEach(send);
        }}
        onCompositionStart={() => {
          composingRef.current = true;
        }}
        onCompositionUpdate={(event) => {
          const text = event.data ?? "";
          const length = text.length;
          send({ kind: "ime", action: "set", text, start: length, end: length });
        }}
        onCompositionEnd={(event) => {
          composingRef.current = false;
          commitText(event.data ?? "");
        }}
        onInput={(event) => {
          // Text that arrived without a key event or composition (an input method committing
          // directly, a paste through the input method) is typed into the page.
          if (composingRef.current) return;
          commitText((event.target as HTMLTextAreaElement).value);
        }}
      />
    </div>
  );
}
