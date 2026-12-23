import { Check, ChevronRight } from "lucide-react";
import { useCallback, useEffect, useLayoutEffect, useRef, useState, useSyncExternalStore } from "react";
import { createPortal } from "react-dom";
import { cn } from "../../lib/cn";
import {
  getActiveDomContextMenu,
  subscribeActiveDomContextMenu,
  type ActiveDomContextMenu,
  type NativeMenuEntry,
} from "../../lib/contextMenu";
import { isMacShortcutPlatform } from "../../lib/shortcuts";

const VIEWPORT_MARGIN = 8;

/** Formats Tauri/muda accelerator tokens (e.g. `CmdOrCtrl+Shift+B`) for DOM fallback display. */
function formatMenuShortcut(shortcut: string | undefined): string | null {
  if (!shortcut) return null;
  const trimmed = shortcut.trim();
  if (!trimmed) return null;
  if (!/\b(?:CmdOrCtrl|CommandOrControl|Cmd|Super|Ctrl|Control|Alt|Option|Shift)\+/i.test(trimmed)) {
    return trimmed;
  }
  const isMac = isMacShortcutPlatform();
  const parts = trimmed.split("+").filter(Boolean);
  if (parts.length === 0) return trimmed;
  const keyPart = parts.pop()!;
  const formattedKey =
    keyPart === "Space" ? "Space" :
    keyPart === "Enter" ? (isMac ? "↵" : "Enter") :
    keyPart === "Backspace" ? (isMac ? "⌫" : "Backspace") :
    keyPart === "Escape" ? (isMac ? "⎋" : "Esc") :
    keyPart.length === 1 ? keyPart.toUpperCase() : keyPart;
  const mods = parts.map((part) => {
    switch (part.toLowerCase()) {
      case "cmdorctrl":
      case "commandorcontrol":
        return isMac ? "⌘" : "Ctrl";
      case "cmd":
      case "command":
      case "super":
        return isMac ? "⌘" : "Super";
      case "ctrl":
      case "control":
        return isMac ? "⌃" : "Ctrl";
      case "alt":
      case "option":
        return isMac ? "⌥" : "Alt";
      case "shift":
        return isMac ? "⇧" : "Shift";
      default:
        return part;
    }
  });
  return isMac ? `${mods.join("")}${formattedKey}` : [...mods, formattedKey].join("+");
}

function clampToViewport(
  x: number,
  y: number,
  width: number,
  height: number,
): { left: number; top: number } {
  const vw = typeof window !== "undefined" ? window.innerWidth : 1024;
  const vh = typeof window !== "undefined" ? window.innerHeight : 768;
  const maxLeft = Math.max(VIEWPORT_MARGIN, vw - width - VIEWPORT_MARGIN);
  const maxTop = Math.max(VIEWPORT_MARGIN, vh - height - VIEWPORT_MARGIN);
  return {
    left: Math.max(VIEWPORT_MARGIN, Math.min(x, maxLeft)),
    top: Math.max(VIEWPORT_MARGIN, Math.min(y, maxTop)),
  };
}

function isDestructiveEntry(entry: Extract<NativeMenuEntry, { kind: "item" }>): boolean {
  if (entry.destructive) return true;
  if (entry.icon === "trash") return true;
  return /^(delete|remove|close-browser-session|close-session)$/i.test(entry.id);
}

let savedReturnFocus: HTMLElement | null = null;

function captureReturnFocus(): void {
  if (typeof document === "undefined") return;
  const active = document.activeElement;
  if (active instanceof HTMLElement && !active.closest('[data-slot="menu-popup"]')) {
    savedReturnFocus = active;
  }
}

function SubmenuPopup({
  label,
  items,
  side,
  autoFocusFirst,
  onSelect,
}: {
  readonly label: string;
  readonly items: readonly NativeMenuEntry[];
  readonly side: "right" | "left";
  readonly autoFocusFirst: boolean;
  readonly onSelect: (id: string) => void;
}) {
  const popupRef = useRef<HTMLDivElement | null>(null);
  const [offsetTop, setOffsetTop] = useState(0);
  const [offsetLeft, setOffsetLeft] = useState(0);

  useEffect(() => {
    if (!autoFocusFirst) return;
    const firstChild = popupRef.current?.querySelector<HTMLElement>(
      '[role="menuitem"]:not([disabled]), [role="menuitemcheckbox"]:not([disabled])',
    );
    firstChild?.focus();
  }, [autoFocusFirst]);

  useLayoutEffect(() => {
    const el = popupRef.current;
    if (!el || typeof window === "undefined") return;
    const rect = el.getBoundingClientRect();
    const overflowY = rect.bottom + VIEWPORT_MARGIN - window.innerHeight;
    if (overflowY > 0) {
      setOffsetTop(Math.max(-rect.top + VIEWPORT_MARGIN, -overflowY));
    } else {
      setOffsetTop(0);
    }
    let shiftX = 0;
    if (rect.right + VIEWPORT_MARGIN > window.innerWidth) {
      shiftX = window.innerWidth - VIEWPORT_MARGIN - rect.right;
    }
    if (rect.left + shiftX < VIEWPORT_MARGIN) {
      shiftX = VIEWPORT_MARGIN - rect.left;
    }
    setOffsetLeft(shiftX);
  }, [items, side]);

  return (
    <div
      className={cn(
        "absolute top-0 z-[125]",
        side === "right" ? "left-full pl-1" : "right-full pr-1",
      )}
      style={
        offsetTop !== 0 || offsetLeft !== 0
          ? {
              ...(offsetTop !== 0 ? { top: offsetTop } : {}),
              ...(offsetLeft !== 0 ? { transform: `translateX(${offsetLeft}px)` } : {}),
            }
          : undefined
      }
    >
      <div
        ref={popupRef}
        role="menu"
        aria-label={label}
        data-slot="menu-popup"
        className="max-h-[calc(100vh-16px)] min-w-[180px] overflow-y-auto rounded-lg border border-border bg-popover p-1 text-popover-foreground shadow-elevation-3"
      >
        {items.map((child, childIndex) => {
          if (child.kind === "separator") {
            return <div key={`sub-sep-${childIndex}`} role="separator" className="my-1 h-px bg-border" />;
          }
          if (child.kind !== "item") return null;
          const disabled = child.enabled === false;
          const destructive = isDestructiveEntry(child);
          return (
            <button
              key={`${child.id}-${childIndex}`}
              type="button"
              role={child.checked !== undefined ? "menuitemcheckbox" : "menuitem"}
              aria-checked={child.checked}
              disabled={disabled}
              onClick={() => onSelect(child.id)}
              className={cn(
                "flex w-full items-center gap-2 rounded-md px-2.5 py-1.5 text-left text-[12px] outline-none disabled:pointer-events-none disabled:opacity-45",
                destructive
                  ? "text-destructive hover:bg-destructive/10 focus-visible:bg-destructive/10"
                  : "text-foreground hover:bg-surface-hover focus-visible:bg-surface-hover",
              )}
            >
              {child.checked !== undefined ? (
                <span className="inline-flex size-3.5 shrink-0 items-center justify-center">
                  {child.checked ? <Check aria-hidden="true" className="size-3" /> : null}
                </span>
              ) : null}
              <span className="min-w-0 flex-1 truncate">{child.label}</span>
              {formatMenuShortcut(child.shortcut) ? (
                <span className="ml-2 shrink-0 text-[11px] text-muted-foreground">
                  {formatMenuShortcut(child.shortcut)}
                </span>
              ) : null}
            </button>
          );
        })}
      </div>
    </div>
  );
}

function MenuContent({
  menu,
}: {
  readonly menu: ActiveDomContextMenu;
}) {
  const containerRef = useRef<HTMLDivElement | null>(null);
  const [coords, setCoords] = useState<{ left: number; top: number }>({
    left: menu.position.x,
    top: menu.position.y,
  });
  const [openSubIndex, setOpenSubIndex] = useState<number | null>(null);
  const [openSubAutoFocus, setOpenSubAutoFocus] = useState(false);
  const [subSide, setSubSide] = useState<"right" | "left">("right");

  const closeOnly = useCallback(() => {
    savedReturnFocus = null;
    menu.dismiss();
  }, [menu]);

  const closeAndRestoreFocus = useCallback(() => {
    const previous = savedReturnFocus;
    savedReturnFocus = null;
    menu.dismiss();
    if (previous?.isConnected) previous.focus();
  }, [menu]);

  useEffect(() => {
    captureReturnFocus();
    setOpenSubIndex(null);
    setOpenSubAutoFocus(false);
  }, [menu.id]);

  useLayoutEffect(() => {
    const el = containerRef.current;
    if (!el) return;
    const rect = el.getBoundingClientRect();
    const width = rect.width > 0 ? rect.width : 200;
    const height = rect.height > 0 ? rect.height : 180;
    const next = clampToViewport(menu.position.x, menu.position.y, width, height);
    setCoords(next);
    const vw = typeof window !== "undefined" ? window.innerWidth : 1024;
    setSubSide(next.left + width + 200 > vw - VIEWPORT_MARGIN ? "left" : "right");
  }, [menu.id, menu.position.x, menu.position.y]);

  useEffect(() => {
    const first = containerRef.current?.querySelector<HTMLElement>(
      '[role="menuitem"]:not([disabled]), [role="menuitemcheckbox"]:not([disabled])',
    );
    first?.focus();
  }, [menu.id]);

  useEffect(() => {
    const onPointerDown = (event: PointerEvent) => {
      if (containerRef.current && !containerRef.current.contains(event.target as Node)) {
        closeOnly();
      }
    };
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key === "Escape") {
        event.preventDefault();
        event.stopPropagation();
        closeAndRestoreFocus();
      } else if (event.key === "Tab") {
        event.preventDefault();
        closeAndRestoreFocus();
      }
    };
    const onScroll = (event: Event) => {
      const target = event.target;
      if (target instanceof Node && containerRef.current?.contains(target)) return;
      closeOnly();
    };
    const onResizeOrBlur = () => closeOnly();
    window.addEventListener("pointerdown", onPointerDown, true);
    window.addEventListener("keydown", onKeyDown, true);
    window.addEventListener("scroll", onScroll, true);
    window.addEventListener("resize", onResizeOrBlur);
    window.addEventListener("blur", onResizeOrBlur);
    return () => {
      window.removeEventListener("pointerdown", onPointerDown, true);
      window.removeEventListener("keydown", onKeyDown, true);
      window.removeEventListener("scroll", onScroll, true);
      window.removeEventListener("resize", onResizeOrBlur);
      window.removeEventListener("blur", onResizeOrBlur);
    };
  }, [closeAndRestoreFocus, closeOnly]);

  const handleMenuKeyDown = (event: React.KeyboardEvent<HTMLDivElement>) => {
    const scope = (event.target as HTMLElement | null)?.closest('[role="menu"]') ?? containerRef.current;
    if (!scope) return;
    const isParentMenu = scope === containerRef.current;
    const items = Array.from(
      scope.querySelectorAll<HTMLElement>(
        ':scope > [role="menuitem"]:not([disabled]), :scope > [role="menuitemcheckbox"]:not([disabled]), :scope > [data-submenu-wrapper] > [role="menuitem"]:not([disabled])',
      ),
    );
    if (items.length === 0) return;
    const current = items.indexOf(document.activeElement as HTMLElement);
    if (event.key === "ArrowDown") {
      event.preventDefault();
      if (isParentMenu) setOpenSubIndex(null);
      items[current < 0 ? 0 : (current + 1) % items.length]?.focus();
    } else if (event.key === "ArrowUp") {
      event.preventDefault();
      if (isParentMenu) setOpenSubIndex(null);
      items[current < 0 ? items.length - 1 : (current - 1 + items.length) % items.length]?.focus();
    } else if (event.key === "Home") {
      event.preventDefault();
      if (isParentMenu) setOpenSubIndex(null);
      items[0]?.focus();
    } else if (event.key === "End") {
      event.preventDefault();
      if (isParentMenu) setOpenSubIndex(null);
      items[items.length - 1]?.focus();
    } else if (event.key === "ArrowLeft" && openSubIndex !== null) {
      event.preventDefault();
      const triggerIndex = openSubIndex;
      setOpenSubIndex(null);
      const trigger = containerRef.current?.querySelector<HTMLElement>(
        `[data-submenu-index="${triggerIndex}"]`,
      );
      trigger?.focus();
    }
  };

  const yieldAttrs =
    menu.nativeYield === "force"
      ? { "data-native-terminal-force-yield": "true" }
      : menu.nativeYield === "off"
        ? { "data-native-terminal-yield": "off" }
        : { "data-native-terminal-occlusion": "rect" };

  return (
    <div
      ref={containerRef}
      role="menu"
      {...yieldAttrs}
      aria-label={menu.ariaLabel}
      data-testid={menu.testId ?? "dom-context-menu"}
      data-slot="menu-popup"
      className="fixed z-[120] flex max-h-[calc(100vh-16px)] min-w-[196px] max-w-[300px] flex-col overflow-y-auto rounded-lg border border-border bg-popover p-1 text-popover-foreground shadow-elevation-3 outline-none"
      style={{ left: coords.left, top: coords.top }}
      onPointerDown={(event) => event.stopPropagation()}
      onContextMenu={(event) => event.preventDefault()}
      onKeyDown={handleMenuKeyDown}
    >
      {menu.items.map((entry, index) => {
        if (entry.kind === "separator") {
          return <div key={`sep-${index}`} role="separator" className="my-1 h-px bg-border" />;
        }
        if (entry.kind === "submenu") {
          const isOpen = openSubIndex === index;
          return (
            <div
              key={`sub-${entry.label}-${index}`}
              data-submenu-wrapper={index}
              className="relative"
              onMouseEnter={() => {
                setOpenSubAutoFocus(false);
                setOpenSubIndex(index);
              }}
              onMouseLeave={() => setOpenSubIndex((prev) => (prev === index ? null : prev))}
            >
              <button
                type="button"
                role="menuitem"
                aria-haspopup="menu"
                aria-expanded={isOpen}
                data-submenu-index={index}
                onClick={() => {
                  setOpenSubAutoFocus(false);
                  setOpenSubIndex((prev) => (prev === index ? null : index));
                }}
                onKeyDown={(event) => {
                  if (event.key === "ArrowRight" || event.key === "Enter" || event.key === " ") {
                    event.preventDefault();
                    event.stopPropagation();
                    if (isOpen) {
                      const subMenu = containerRef.current?.querySelector<HTMLElement>(
                        `[data-submenu-wrapper="${index}"] [data-slot="menu-popup"]`,
                      );
                      const firstChild = subMenu?.querySelector<HTMLElement>(
                        '[role="menuitem"]:not([disabled]), [role="menuitemcheckbox"]:not([disabled])',
                      );
                      firstChild?.focus();
                    } else {
                      setOpenSubAutoFocus(true);
                      setOpenSubIndex(index);
                    }
                  }
                }}
                className="flex w-full items-center justify-between gap-2 rounded-md px-2.5 py-1.5 text-left text-[12px] text-foreground outline-none hover:bg-surface-hover focus-visible:bg-surface-hover"
              >
                <span className="truncate">{entry.label}</span>
                <ChevronRight aria-hidden="true" className="size-3.5 shrink-0 text-muted-foreground" />
              </button>
              {isOpen ? (
                <SubmenuPopup
                  label={entry.label}
                  items={entry.items}
                  side={subSide}
                  autoFocusFirst={openSubAutoFocus}
                  onSelect={(selectedId) => {
                    savedReturnFocus = null;
                    menu.select(selectedId);
                  }}
                />
              ) : null}
            </div>
          );
        }
        const disabled = entry.enabled === false;
        const destructive = isDestructiveEntry(entry);
        return (
          <button
            key={`${entry.id}-${index}`}
            type="button"
            role={entry.checked !== undefined ? "menuitemcheckbox" : "menuitem"}
            aria-checked={entry.checked}
            disabled={disabled}
            onClick={() => {
              savedReturnFocus = null;
              menu.select(entry.id);
            }}
            className={cn(
              "flex w-full items-center gap-2 rounded-md px-2.5 py-1.5 text-left text-[12px] outline-none disabled:pointer-events-none disabled:opacity-45",
              destructive
                ? "text-destructive hover:bg-destructive/10 focus-visible:bg-destructive/10"
                : "text-foreground hover:bg-surface-hover focus-visible:bg-surface-hover",
            )}
          >
            {entry.checked !== undefined ? (
              <span className="inline-flex size-3.5 shrink-0 items-center justify-center">
                {entry.checked ? <Check aria-hidden="true" className="size-3" /> : null}
              </span>
            ) : null}
            <span className="min-w-0 flex-1 truncate">{entry.label}</span>
            {formatMenuShortcut(entry.shortcut) ? (
              <span className="ml-2 shrink-0 text-[11px] text-muted-foreground">
                {formatMenuShortcut(entry.shortcut)}
              </span>
            ) : null}
          </button>
        );
      })}
    </div>
  );
}

/**
 * Single portaled host for DOM fallback context menus (used on Remote Web, mobile, and non-Tauri
 * environments when `openContextMenu` does not dispatch to Tauri's native popup menu).
 */
export function ContextMenuHost() {
  const menu = useSyncExternalStore(
    subscribeActiveDomContextMenu,
    getActiveDomContextMenu,
    () => null,
  );
  if (!menu || typeof document === "undefined") return null;
  return createPortal(<MenuContent key={menu.id} menu={menu} />, document.body);
}
