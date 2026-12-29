import React, { createContext, useCallback, useContext, useEffect, useRef, useState } from "react";
import { createPortal } from "react-dom";
import { Copy, Download, Minus, Plus, RotateCcw, X } from "lucide-react";
import { cn } from "../../../lib/cn";

import { tr } from "../../../mail/app/i18n/language";
/**
 * Images in messages (t3code ExpandedImageDialog / ZoomableImage): a thumbnail
 * opens a lightbox dialog, zoom controls and Escape live there, and a
 * right-click or long-press opens the save/copy path.
 */

export interface ImageActions {
  /** Save or share the image at `src` (a data:, blob:, or resolved URL). */
  onSaveImage?: (src: string, name?: string) => void;
  /** Copy the image bytes, or on devices without that, its path or URL. */
  onCopyImage?: (src: string) => void;
}

const ImageActionsContext = createContext<ImageActions | null>(null);

export function ImageActionsProvider({
  actions,
  children,
}: {
  actions: ImageActions | null;
  children: React.ReactNode;
}) {
  return <ImageActionsContext.Provider value={actions}>{children}</ImageActionsContext.Provider>;
}

function useImageActions(): ImageActions | null {
  return useContext(ImageActionsContext);
}

/** Last resort save: a plain download anchor, which works for data: and blob: URLs. */
function saveViaAnchor(src: string, name?: string): void {
  const anchor = document.createElement("a");
  anchor.href = src;
  anchor.download = name ?? "image";
  document.body.append(anchor);
  anchor.click();
  anchor.remove();
}

function handleMenuArrowKeys(
  event: React.KeyboardEvent<HTMLDivElement>,
  container: HTMLDivElement | null,
  onClose: () => void,
): void {
  if (event.key === "Escape") {
    event.preventDefault();
    event.stopPropagation();
    onClose();
    return;
  }
  const items = Array.from(container?.querySelectorAll<HTMLButtonElement>('[role="menuitem"]:not(:disabled)') ?? []);
  if (items.length === 0) return;
  const current = items.indexOf(document.activeElement as HTMLButtonElement);
  let next: number;
  if (event.key === "ArrowDown") next = current < 0 ? 0 : (current + 1) % items.length;
  else if (event.key === "ArrowUp") next = current < 0 ? items.length - 1 : (current - 1 + items.length) % items.length;
  else if (event.key === "Home") next = 0;
  else if (event.key === "End") next = items.length - 1;
  else return;
  event.preventDefault();
  items[next]?.focus();
}

export const ExpandedImageDialog: React.FC<{
  src: string;
  alt?: string;
  /** `src` is a preview whose original has not arrived, so saving or copying it must wait. */
  loadingOriginal?: boolean;
  onClose: () => void;
}> = ({ src, alt, loadingOriginal = false, onClose }) => {
  const [zoom, setZoom] = useState(1);
  const [menuOpen, setMenuOpen] = useState(false);
  const longPressTimer = useRef<ReturnType<typeof setTimeout> | null>(null);
  const menuRef = useRef<HTMLDivElement | null>(null);
  const actions = useImageActions();

  useEffect(() => {
    if (!menuOpen) return;
    menuRef.current?.querySelector<HTMLButtonElement>('[role="menuitem"]')?.focus();
  }, [menuOpen]);

  useEffect(() => {
    const onKey = (event: KeyboardEvent) => {
      if (event.key === "Escape") {
        event.preventDefault();
        // An open action menu is dismissed first, the way the reference layers them.
        if (menuOpen) {
          setMenuOpen(false);
          return;
        }
        onClose();
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [onClose, menuOpen]);

  useEffect(() => {
    return () => {
      if (longPressTimer.current) clearTimeout(longPressTimer.current);
    };
  }, []);

  const openMenu = useCallback(() => setMenuOpen(true), []);
  const closeMenu = useCallback(() => setMenuOpen(false), []);

  const handleSave = () => {
    if (actions?.onSaveImage) actions.onSaveImage(src, alt);
    else saveViaAnchor(src, alt);
    closeMenu();
  };
  const handleCopy = () => {
    actions?.onCopyImage?.(src);
    closeMenu();
  };

  return (
    <div
      data-testid="expanded-image-dialog"
      role="dialog"
      aria-modal="true"
      aria-label={alt ?? tr("Image preview", "이미지 미리보기")}
      onClick={() => {
        if (menuOpen) {
          closeMenu();
          return;
        }
        onClose();
      }}
      onContextMenu={(event) => {
        if (event.target instanceof Element && event.target.closest("button")) {
          event.preventDefault();
          return;
        }
        event.preventDefault();
        openMenu();
      }}
      className="fixed inset-0 z-50 flex flex-col items-center justify-center bg-chat-screen/90 p-4"
    >
      <div className="absolute inset-x-0 top-0 flex items-center justify-between gap-2 p-2">
        <span className="flex items-center gap-1">
          <button
            type="button"
            data-testid="image-zoom-out"
            aria-label={tr("Zoom out", "축소")}
            onClick={(event) => {
              event.stopPropagation();
              setZoom((prev) => Math.max(0.25, prev - 0.5));
            }}
            className="flex size-11 items-center justify-center rounded text-chat-foreground transition-colors hover:bg-chat-surface-hover"
          >
            <Minus aria-hidden="true" className="size-4" />
          </button>
          <button
            type="button"
            data-testid="image-zoom-reset"
            aria-label={tr("Reset zoom", "확대/축소 초기화")}
            onClick={(event) => {
              event.stopPropagation();
              setZoom(1);
            }}
            className="flex size-11 items-center justify-center rounded text-chat-foreground transition-colors hover:bg-chat-surface-hover"
          >
            <RotateCcw aria-hidden="true" className="size-4" />
          </button>
          <button
            type="button"
            data-testid="image-zoom-in"
            aria-label={tr("Zoom in", "확대")}
            onClick={(event) => {
              event.stopPropagation();
              setZoom((prev) => Math.min(4, prev + 0.5));
            }}
            className="flex size-11 items-center justify-center rounded text-chat-foreground transition-colors hover:bg-chat-surface-hover"
          >
            <Plus aria-hidden="true" className="size-4" />
          </button>
          <span data-testid="image-zoom-level" className="font-mono text-xs text-chat-foreground-secondary">
            {Math.round(zoom * 100)}%
          </span>
        </span>
        <button
          type="button"
          data-testid="expanded-image-close"
          aria-label={tr("Close image preview", "이미지 미리보기 닫기")}
          onClick={(event) => {
            event.stopPropagation();
            onClose();
          }}
          className="flex size-11 items-center justify-center rounded text-chat-foreground transition-colors hover:bg-chat-surface-hover"
        >
          <X aria-hidden="true" className="size-4" />
        </button>
      </div>
      <img
        data-testid="expanded-image"
        src={src}
        alt={alt ?? ""}
        onClick={(event) => event.stopPropagation()}
        style={{ transform: `scale(${zoom})` }}
        className="max-h-[80%] max-w-full select-none object-contain transition-transform duration-150 motion-reduce:transition-none"
      />
      {menuOpen && (
        <div
          ref={menuRef}
          data-testid="image-action-menu"
          role="menu"
          onClick={(event) => event.stopPropagation()}
          onKeyDown={(event) => handleMenuArrowKeys(event, menuRef.current, closeMenu)}
          className="absolute bottom-6 flex flex-col overflow-hidden rounded-xl border border-chat-border bg-chat-surface shadow-xl"
        >
          <button
            type="button"
            role="menuitem"
            data-testid="image-save"
            onClick={handleSave}
            disabled={loadingOriginal}
            className="flex min-h-11 items-center gap-2 px-4 text-sm text-chat-foreground transition-colors hover:bg-chat-surface-hover disabled:opacity-50"
          >
            <Download aria-hidden="true" className="size-4" />
            {tr("Save or Share", "저장 또는 공유")}
          </button>
          <button
            type="button"
            role="menuitem"
            data-testid="image-copy"
            onClick={handleCopy}
            disabled={loadingOriginal}
            className="flex min-h-11 items-center gap-2 px-4 text-sm text-chat-foreground transition-colors hover:bg-chat-surface-hover disabled:opacity-50"
          >
            <Copy aria-hidden="true" className="size-4" />
            {tr("Copy Image", "이미지 복사")}
          </button>
          <button
            type="button"
            role="menuitem"
            onClick={closeMenu}
            className="flex min-h-11 items-center px-4 text-sm text-chat-foreground-secondary transition-colors hover:bg-chat-surface-hover"
          >
            {tr("Cancel", "취소")}
          </button>
        </div>
      )}
    </div>
  );
};

/**
 * A thumbnail that opens the lightbox. A long press (500ms) opens the save/copy
 * menu straight from the thumbnail, the way the reference's mobile flow does;
 * a plain tap or click opens the dialog.
 */
export const ZoomableImage: React.FC<{
  src: string;
  /** Loads the full picture `src` previews; asked for only while the image or its menu is open. */
  originalSrc?: () => string | null;
  alt?: string;
  className?: string;
  thumbnailTestId?: string;
}> = ({ src, originalSrc, alt, className, thumbnailTestId }) => {
  const [expanded, setExpanded] = useState(false);
  const [menuOpen, setMenuOpen] = useState(false);
  const original = originalSrc && (expanded || menuOpen) ? originalSrc() : src;
  const loadingOriginal = original === null;
  const fullSrc = original ?? src;
  // The menu is drawn fixed at the thumbnail, because the chat clips and sizes the box it
  // sits in: an absolute menu inside it is cut off and unreachable.
  const [menuAt, setMenuAt] = useState<{ top: number; left: number } | null>(null);
  const longPressTimer = useRef<ReturnType<typeof setTimeout> | null>(null);
  // A long press opens the menu; the click that follows the finger lifting must not also
  // open the full-screen dialog.
  const longPressOpened = useRef(false);
  const buttonRef = useRef<HTMLButtonElement | null>(null);
  const menuRef = useRef<HTMLDivElement | null>(null);
  const actions = useImageActions();

  useEffect(() => {
    return () => {
      if (longPressTimer.current) clearTimeout(longPressTimer.current);
    };
  }, []);

  // A menu that cannot be dismissed is a trap: Escape and a tap outside close it.
  useEffect(() => {
    if (!menuOpen) return;
    menuRef.current?.querySelector<HTMLButtonElement>('[role="menuitem"]')?.focus();
    const onKey = (event: KeyboardEvent) => {
      if (event.key === "Escape") {
        event.preventDefault();
        setMenuOpen(false);
        buttonRef.current?.focus();
      }
    };
    const onPointerDown = (event: PointerEvent) => {
      if (menuRef.current && !menuRef.current.contains(event.target as Node)) setMenuOpen(false);
    };
    window.addEventListener("keydown", onKey);
    window.addEventListener("pointerdown", onPointerDown);
    return () => {
      window.removeEventListener("keydown", onKey);
      window.removeEventListener("pointerdown", onPointerDown);
    };
  }, [menuOpen]);

  const openMenu = (point?: { x: number; y: number }) => {
    const width = 176;
    const height = 132;
    if (point && (point.x !== 0 || point.y !== 0)) {
      const left = Math.max(8, Math.min(point.x, window.innerWidth - width - 8));
      const top = Math.max(8, Math.min(point.y, window.innerHeight - height - 8));
      setMenuAt({ top, left });
      setMenuOpen(true);
      return;
    }
    const box = buttonRef.current?.getBoundingClientRect();
    if (!box) {
      setMenuAt(null);
      setMenuOpen(true);
      return;
    }
    // Keep the menu on screen: it opens below the thumbnail unless that overflows the viewport.
    const left = Math.max(8, Math.min(box.left, window.innerWidth - width - 8));
    const below = box.bottom + 4;
    const top = below + height > window.innerHeight ? Math.max(8, box.top - height - 4) : below;
    setMenuAt({ top, left });
    setMenuOpen(true);
  };

  const startLongPress = () => {
    longPressOpened.current = false;
    longPressTimer.current = setTimeout(() => {
      longPressOpened.current = true;
      openMenu();
    }, 500);
  };
  const cancelLongPress = () => {
    if (longPressTimer.current) {
      clearTimeout(longPressTimer.current);
      longPressTimer.current = null;
    }
  };

  const handleSave = () => {
    if (actions?.onSaveImage) actions.onSaveImage(fullSrc, alt);
    else saveViaAnchor(fullSrc, alt);
    setMenuOpen(false);
  };

  return (
    <>
      <button
        ref={buttonRef}
        type="button"
        data-testid={`${thumbnailTestId ?? "zoomable-image"}-button`}
        aria-label={alt ? `Preview image: ${alt}` : tr("Preview image", "이미지 미리보기")}
        onClick={() => {
          if (longPressOpened.current) {
            longPressOpened.current = false;
            return;
          }
          setExpanded(true);
        }}
        onContextMenu={(event) => {
          event.preventDefault();
          event.stopPropagation();
          cancelLongPress();
          const pointerType = (event.nativeEvent as { pointerType?: string }).pointerType;
          if (pointerType === "touch") {
            longPressOpened.current = true;
          }
          openMenu({ x: event.clientX, y: event.clientY });
        }}
        onTouchStart={startLongPress}
        onTouchEnd={cancelLongPress}
        onTouchCancel={cancelLongPress}
        onTouchMove={cancelLongPress}
        className={cn(
          "block cursor-zoom-in overflow-hidden rounded-md focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
          className,
        )}
      >
        {/* The testid stays on the image itself: callers and tests key on the picture. */}
        <img
          data-testid={thumbnailTestId ?? "zoomable-image"}
          src={src}
          alt={alt ?? ""}
          loading="lazy"
          className="my-1 max-w-full rounded-md"
        />
      </button>
      {menuOpen &&
        typeof document !== "undefined" &&
        createPortal(
          <div
            ref={menuRef}
            data-testid="image-action-menu"
            role="menu"
            onKeyDown={(event) => handleMenuArrowKeys(event, menuRef.current, () => {
              setMenuOpen(false);
              buttonRef.current?.focus();
            })}
            style={menuAt ? { top: menuAt.top, left: menuAt.left } : undefined}
            className={cn(
              "z-50 flex flex-col overflow-hidden rounded-xl border border-chat-border bg-chat-surface shadow-xl",
              menuAt ? "fixed w-44" : "fixed",
            )}
          >
            <button
              type="button"
              role="menuitem"
              data-testid="image-save"
              disabled={loadingOriginal}
              onClick={handleSave}
              className="flex min-h-11 items-center gap-2 px-4 text-sm text-chat-foreground transition-colors hover:bg-chat-surface-hover disabled:opacity-50"
            >
              <Download aria-hidden="true" className="size-4" />
              {tr("Save or Share", "저장 또는 공유")}
            </button>
            <button
              type="button"
              role="menuitem"
              data-testid="image-copy"
              disabled={loadingOriginal}
              onClick={() => {
                actions?.onCopyImage?.(fullSrc);
                setMenuOpen(false);
              }}
              className="flex min-h-11 items-center gap-2 px-4 text-sm text-chat-foreground transition-colors hover:bg-chat-surface-hover disabled:opacity-50"
            >
              <Copy aria-hidden="true" className="size-4" />
              {tr("Copy Image", "이미지 복사")}
            </button>
            <button
              type="button"
              role="menuitem"
              onClick={() => setMenuOpen(false)}
              className="flex min-h-11 items-center px-4 text-sm text-chat-foreground-secondary transition-colors hover:bg-chat-surface-hover"
            >
              {tr("Cancel", "취소")}
            </button>
          </div>,
          document.body,
        )}
      {expanded && (
        <ExpandedImageDialog src={fullSrc} alt={alt} loadingOriginal={loadingOriginal} onClose={() => setExpanded(false)} />
      )}
    </>
  );
};
