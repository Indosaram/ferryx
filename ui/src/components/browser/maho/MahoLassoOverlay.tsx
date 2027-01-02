// Maho Lasso Overlay: free-region drag selection + text/region quick actions
// (`role="dialog"` while open so NativeTerminalVisibility cleanly occludes the
// native CEF page underneath and restores it on close/unmount).

import {
  BookOpen,
  Copy,
  Crosshair,
  Languages,
  MousePointer2,
  RotateCcw,
  Sparkles,
  X,
} from "lucide-react";
import { useCallback, useEffect, useLayoutEffect, useRef, useState, type PointerEvent as ReactPointerEvent } from "react";

import { focusAppWebview } from "../../../lib/browserTauri";
import { copyTextToClipboard } from "../../../lib/clipboard";

export type LassoSelectionRect = {
  x: number;
  y: number;
  width: number;
  height: number;
};

export type LassoQuickAction = "summarize" | "translate" | "explain" | "ask" | "copy";

export type LassoSelectionPayload = {
  rect: LassoSelectionRect | null;
  selectedText: string;
  pageUrl: string | null;
  pageTitle: string | null;
  browserId: string | null;
};

export type LassoActionRequest = {
  action: LassoQuickAction;
  selection: LassoSelectionPayload;
  prompt: string;
};

const MIN_DRAG_PIXELS = 6;
const TOOLBAR_MARGIN = 12;
const TOOLBAR_TOP_FLOOR = 64;
const TOOLBAR_GAP = 10;
const FALLBACK_TOOLBAR_WIDTH = 360;
const FALLBACK_TOOLBAR_HEIGHT = 76;

export function computeLassoToolbarPosition(
  rect: LassoSelectionRect,
  viewportWidth: number,
  viewportHeight: number,
  toolbarWidth: number,
  toolbarHeight: number,
): { left: number; top: number } {
  const effectiveW = toolbarWidth > 0 ? toolbarWidth : FALLBACK_TOOLBAR_WIDTH;
  const effectiveH = toolbarHeight > 0 ? toolbarHeight : FALLBACK_TOOLBAR_HEIGHT;
  const maxLeft = Math.max(TOOLBAR_MARGIN, viewportWidth - effectiveW - TOOLBAR_MARGIN);
  const left = Math.min(Math.max(TOOLBAR_MARGIN, rect.x), maxLeft);

  const belowTop = rect.y + rect.height + TOOLBAR_GAP;
  const maxTop = Math.max(TOOLBAR_TOP_FLOOR, viewportHeight - effectiveH - TOOLBAR_MARGIN);
  let top = belowTop;
  if (belowTop + effectiveH > viewportHeight - TOOLBAR_MARGIN) {
    const aboveTop = rect.y - effectiveH - TOOLBAR_GAP;
    top = aboveTop >= TOOLBAR_TOP_FLOOR ? aboveTop : maxTop;
  }
  top = Math.min(Math.max(TOOLBAR_TOP_FLOOR, top), maxTop);
  return { left: Math.round(left), top: Math.round(top) };
}

export function normalizeLassoRect(
  startX: number,
  startY: number,
  currentX: number,
  currentY: number,
): LassoSelectionRect {
  return {
    x: Math.round(Math.min(startX, currentX)),
    y: Math.round(Math.min(startY, currentY)),
    width: Math.round(Math.abs(currentX - startX)),
    height: Math.round(Math.abs(currentY - startY)),
  };
}

export function buildLassoContextPrompt(
  action: Exclude<LassoQuickAction, "copy">,
  selection: LassoSelectionPayload,
): string {
  const attrs: string[] = [];
  if (selection.browserId) attrs.push(`browser-id="${selection.browserId}"`);
  if (selection.pageUrl) attrs.push(`url="${selection.pageUrl}"`);
  if (selection.rect) {
    attrs.push(
      `rect="${selection.rect.x},${selection.rect.y},${selection.rect.width},${selection.rect.height}"`,
    );
  }
  const openTag = attrs.length > 0 ? `<lasso ${attrs.join(" ")}>` : "<lasso>";
  const lines = [openTag];
  if (selection.pageTitle) lines.push(`Title: ${selection.pageTitle}`);
  if (selection.selectedText.trim()) {
    lines.push("Selected text:", selection.selectedText.trim());
  } else if (selection.rect) {
    lines.push(
      `Selected viewport region: x=${selection.rect.x}, y=${selection.rect.y}, width=${selection.rect.width}, height=${selection.rect.height}`,
    );
  }
  lines.push("</lasso>", "");

  switch (action) {
    case "summarize":
      lines.push("Summarize the selected content concisely.");
      break;
    case "translate":
      lines.push("Translate the selected content into clear English.");
      break;
    case "explain":
      lines.push("Explain the selected content clearly and highlight key details.");
      break;
    case "ask":
      lines.push("Question about this selection: ");
      break;
  }
  return lines.join("\n");
}

export type MahoLassoOverlayProps = {
  open: boolean;
  browserId?: string | null;
  pageUrl?: string | null;
  pageTitle?: string | null;
  initialSelectedText?: string;
  onClose: () => void;
  onAction: (request: LassoActionRequest) => void;
  /** Optional handoff to the existing Element Picker (`pick-element`). */
  onPickElement?: () => void;
  onCopyText?: (text: string) => Promise<unknown> | unknown;
};

export function MahoLassoOverlay({
  open,
  browserId = null,
  pageUrl = null,
  pageTitle = null,
  initialSelectedText = "",
  onClose,
  onAction,
  onPickElement,
  onCopyText = copyTextToClipboard,
}: MahoLassoOverlayProps) {
  const overlayRef = useRef<HTMLDivElement>(null);
  const toolbarRef = useRef<HTMLDivElement>(null);
  const dragOriginRef = useRef<{ x: number; y: number } | null>(null);

  const [dragging, setDragging] = useState(false);
  const [rect, setRect] = useState<LassoSelectionRect | null>(null);
  const [selectedText, setSelectedText] = useState(initialSelectedText);
  const [toolbarPos, setToolbarPos] = useState<{ left: number; top: number }>({
    left: TOOLBAR_MARGIN,
    top: TOOLBAR_TOP_FLOOR,
  });

  const updateToolbarPosition = useCallback(() => {
    if (!rect || typeof window === "undefined") return;
    const measured = toolbarRef.current?.getBoundingClientRect();
    setToolbarPos(
      computeLassoToolbarPosition(
        rect,
        window.innerWidth,
        window.innerHeight,
        measured?.width ?? 0,
        measured?.height ?? 0,
      ),
    );
  }, [rect]);

  useLayoutEffect(() => {
    if (!open || !rect || dragging) return;
    updateToolbarPosition();
    window.addEventListener("resize", updateToolbarPosition);
    return () => window.removeEventListener("resize", updateToolbarPosition);
  }, [dragging, open, rect, updateToolbarPosition]);

  useEffect(() => {
    if (!open) {
      setDragging(false);
      setRect(null);
      dragOriginRef.current = null;
      return;
    }
    setSelectedText(initialSelectedText);
    overlayRef.current?.focus();
    void focusAppWebview()
      .catch(() => undefined)
      .then(() => overlayRef.current?.focus());

    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key !== "Escape" || event.defaultPrevented) return;
      event.preventDefault();
      onClose();
    };
    window.addEventListener("keydown", onKeyDown, true);
    return () => window.removeEventListener("keydown", onKeyDown, true);
  }, [initialSelectedText, onClose, open]);

  if (!open) return null;

  const hasSelection = Boolean(rect || selectedText.trim());

  const handlePointerDown = (event: ReactPointerEvent<HTMLDivElement>) => {
    if (event.button !== 0) return;
    const target = event.target as HTMLElement | null;
    if (target?.closest('[data-lasso-interactive="true"]')) return;
    const bounds = event.currentTarget.getBoundingClientRect();
    const x = event.clientX - bounds.left;
    const y = event.clientY - bounds.top;
    dragOriginRef.current = { x, y };
    setDragging(true);
    setRect({ x: Math.round(x), y: Math.round(y), width: 0, height: 0 });
    try {
      event.currentTarget.setPointerCapture?.(event.pointerId);
    } catch {
      // Ignore synthetic events in tests without active pointer capture.
    }
  };

  const handlePointerMove = (event: ReactPointerEvent<HTMLDivElement>) => {
    if (!dragging || !dragOriginRef.current) return;
    const bounds = event.currentTarget.getBoundingClientRect();
    const currentX = event.clientX - bounds.left;
    const currentY = event.clientY - bounds.top;
    setRect(normalizeLassoRect(dragOriginRef.current.x, dragOriginRef.current.y, currentX, currentY));
  };

  const handlePointerUp = (event: ReactPointerEvent<HTMLDivElement>) => {
    if (!dragging || !dragOriginRef.current) return;
    const bounds = event.currentTarget.getBoundingClientRect();
    const currentX = event.clientX - bounds.left;
    const currentY = event.clientY - bounds.top;
    const finalRect = normalizeLassoRect(dragOriginRef.current.x, dragOriginRef.current.y, currentX, currentY);
    dragOriginRef.current = null;
    setDragging(false);
    if (finalRect.width < MIN_DRAG_PIXELS || finalRect.height < MIN_DRAG_PIXELS) {
      setRect(null);
    } else {
      setRect(finalRect);
    }
    try {
      if (event.currentTarget.hasPointerCapture?.(event.pointerId)) {
        event.currentTarget.releasePointerCapture(event.pointerId);
      }
    } catch {
      // Ignore synthetic pointer release errors.
    }
  };

  const handlePointerCancel = (event: ReactPointerEvent<HTMLDivElement>) => {
    if (!dragging && !dragOriginRef.current) return;
    dragOriginRef.current = null;
    setDragging(false);
    setRect(null);
    try {
      if (event.currentTarget.hasPointerCapture?.(event.pointerId)) {
        event.currentTarget.releasePointerCapture(event.pointerId);
      }
    } catch {
      // Ignore synthetic pointer release errors.
    }
  };

  const buildPayload = (): LassoSelectionPayload => ({
    rect,
    selectedText: selectedText.trim(),
    pageUrl,
    pageTitle,
    browserId,
  });

  const dispatchAction = (action: LassoQuickAction) => {
    const selection = buildPayload();
    if (action === "copy") {
      const textToCopy =
        selection.selectedText ||
        (selection.rect
          ? `${selection.pageTitle ? `${selection.pageTitle} — ` : ""}${selection.pageUrl ?? ""} [region ${selection.rect.x},${selection.rect.y} ${selection.rect.width}x${selection.rect.height}]`.trim()
          : selection.pageUrl ?? "");
      if (textToCopy) {
        void Promise.resolve(onCopyText(textToCopy)).catch(() => undefined);
      }
      onAction({ action: "copy", selection, prompt: textToCopy });
      return;
    }
    const prompt = buildLassoContextPrompt(action, selection);
    onAction({ action, selection, prompt });
  };

  return (
    <div
      ref={overlayRef}
      role="dialog"
      aria-modal="true"
      aria-label="Lasso selection"
      data-testid="maho-lasso-overlay"
      tabIndex={-1}
      onPointerDown={handlePointerDown}
      onPointerMove={handlePointerMove}
      onPointerUp={handlePointerUp}
      onPointerCancel={handlePointerCancel}
      className="fixed inset-0 z-50 cursor-crosshair select-none bg-background/35 outline-none backdrop-blur-[1px]"
    >
      <div
        data-lasso-interactive="true"
        className="mx-auto mt-4 flex w-fit max-w-[calc(100vw-2rem)] items-center gap-2 rounded-full border border-border bg-popover/95 px-3 py-1.5 text-xs text-popover-foreground shadow-lg"
      >
        <Crosshair className="size-3.5 text-primary" aria-hidden="true" />
        <span className="font-medium">
          Drag a region on the page or pick an action
        </span>
        {onPickElement ? (
          <button
            type="button"
            data-testid="maho-lasso-pick-element"
            onClick={() => {
              onClose();
              onPickElement();
            }}
            className="inline-flex items-center gap-1 rounded-full border border-border px-2 py-0.5 text-[11px] font-medium hover:bg-accent"
          >
            <MousePointer2 className="size-3" aria-hidden="true" />
            <span>Pick element</span>
          </button>
        ) : null}
        <button
          type="button"
          aria-label="Cancel lasso selection"
          onClick={onClose}
          className="inline-flex size-5 items-center justify-center rounded-full text-muted-foreground hover:bg-accent hover:text-foreground"
        >
          <X className="size-3.5" aria-hidden="true" />
        </button>
      </div>

      {rect ? (
        <div
          data-testid="maho-lasso-rect"
          style={{
            left: `${rect.x}px`,
            top: `${rect.y}px`,
            width: `${rect.width}px`,
            height: `${rect.height}px`,
          }}
          className="pointer-events-none absolute rounded border-2 border-primary bg-primary/15 shadow-sm"
        >
          <span className="absolute -top-5 left-0 rounded bg-popover px-1.5 py-0.5 font-mono text-[10px] text-popover-foreground shadow">
            {rect.width}×{rect.height}
          </span>
        </div>
      ) : null}

      {hasSelection && !dragging ? (
        <div
          ref={toolbarRef}
          data-lasso-interactive="true"
          data-testid="maho-lasso-actions"
          role="toolbar"
          aria-label="Lasso quick actions"
          style={
            rect
              ? {
                  left: `${toolbarPos.left}px`,
                  top: `${toolbarPos.top}px`,
                }
              : undefined
          }
          className={`${rect ? "absolute" : "mx-auto mt-16 w-fit"} flex max-w-[calc(100vw-1.5rem)] flex-col gap-2 rounded-xl border border-border bg-popover p-2 text-popover-foreground shadow-xl`}
        >
          {selectedText.trim() ? (
            <p
              data-testid="maho-lasso-selected-text"
              className="line-clamp-2 max-w-md rounded bg-muted/60 px-2 py-1 text-[11px] text-muted-foreground"
            >
              {selectedText.trim()}
            </p>
          ) : null}

          <div className="flex flex-wrap items-center gap-1">
            <button
              type="button"
              onClick={() => dispatchAction("summarize")}
              className="inline-flex h-7 items-center gap-1 rounded-md bg-muted/60 px-2 text-xs font-medium hover:bg-accent"
            >
              <BookOpen className="size-3.5 text-primary" aria-hidden="true" />
              <span>Summarize</span>
            </button>
            <button
              type="button"
              onClick={() => dispatchAction("translate")}
              className="inline-flex h-7 items-center gap-1 rounded-md bg-muted/60 px-2 text-xs font-medium hover:bg-accent"
            >
              <Languages className="size-3.5 text-primary" aria-hidden="true" />
              <span>Translate</span>
            </button>
            <button
              type="button"
              onClick={() => dispatchAction("explain")}
              className="inline-flex h-7 items-center gap-1 rounded-md bg-muted/60 px-2 text-xs font-medium hover:bg-accent"
            >
              <Sparkles className="size-3.5 text-primary" aria-hidden="true" />
              <span>Explain</span>
            </button>
            <button
              type="button"
              onClick={() => dispatchAction("ask")}
              className="inline-flex h-7 items-center gap-1 rounded-md bg-primary px-2.5 text-xs font-medium text-primary-foreground hover:opacity-90"
            >
              <Sparkles className="size-3.5" aria-hidden="true" />
              <span>Ask Maho</span>
            </button>
            <button
              type="button"
              onClick={() => dispatchAction("copy")}
              className="inline-flex h-7 items-center gap-1 rounded-md border border-border px-2 text-xs font-medium hover:bg-accent"
            >
              <Copy className="size-3.5" aria-hidden="true" />
              <span>Copy</span>
            </button>
            <button
              type="button"
              aria-label="Clear selection"
              onClick={() => {
                setRect(null);
                setSelectedText("");
              }}
              className="inline-flex size-7 items-center justify-center rounded-md text-muted-foreground hover:bg-accent hover:text-foreground"
            >
              <RotateCcw className="size-3.5" aria-hidden="true" />
            </button>
          </div>
        </div>
      ) : null}
    </div>
  );
}
