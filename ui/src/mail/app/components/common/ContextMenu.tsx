import { useCallback, useEffect, useRef, useState } from "react";
import { createPortal } from "react-dom";
import { useTranslation } from "react-i18next";
import { useMailPortalContainer } from "../../pane_scope";
import type { EmailSummary } from "../../types";

interface ContextMenuProps {
  children: React.ReactNode;
  email: EmailSummary;
  onMarkRead?: (id: string) => void;
  onMarkUnread?: (id: string) => void;
  onToggleStar?: (id: string) => void;
  onPin?: (id: string, nextPinned: boolean) => void | Promise<void>;
  isPinned?: boolean;
  onSnooze?: (id: string) => void;
  onDelete?: (id: string) => void;
  onArchive?: (id: string) => void;
  onReply?: (id: string) => void;
  onForward?: (id: string) => void;
  onBlockSender?: (id: string) => void;
  /** Set by a row's "More actions" button: opens the menu at that point (a phone has no right-click). */
  openAt?: MenuPosition | null;
  onOpenChange?: (open: boolean) => void;
}

interface MenuPosition {
  x: number;
  y: number;
}

export function ContextMenu({
  children,
  email,
  onMarkRead,
  onMarkUnread,
  onToggleStar,
  onPin,
  isPinned = false,
  onSnooze,
  onDelete,
  onArchive,
  onReply,
  onForward,
  onBlockSender,
  openAt,
  onOpenChange,
}: ContextMenuProps) {
  const { t } = useTranslation();
  const portalContainer = useMailPortalContainer();
  const [position, setPosition] = useState<MenuPosition | null>(null);
  const menuRef = useRef<HTMLDivElement>(null);
  // Focus goes back to whatever opened the menu (the row, or its More actions button) when it closes.
  const returnFocusRef = useRef<HTMLElement | null>(null);

  const toContainerCoords = useCallback(
    (clientX: number, clientY: number): MenuPosition => {
      if (!portalContainer) return { x: clientX, y: clientY };
      const bounds = portalContainer.getBoundingClientRect();
      return { x: clientX - bounds.left, y: clientY - bounds.top };
    },
    [portalContainer],
  );

  useEffect(() => {
    if (!openAt) return;
    returnFocusRef.current = document.activeElement instanceof HTMLElement ? document.activeElement : null;
    setPosition(toContainerCoords(openAt.x, openAt.y));
  }, [openAt, toContainerCoords]);
  useEffect(() => {
    onOpenChange?.(position !== null);
  }, [onOpenChange, position]);

  useEffect(() => {
    if (!position || !menuRef.current) return;
    const rect = menuRef.current.getBoundingClientRect();
    const pad = 8;
    const maxW = portalContainer ? portalContainer.clientWidth : window.innerWidth;
    const maxH = portalContainer ? portalContainer.clientHeight : window.innerHeight;
    let x = position.x;
    let y = position.y;
    if (x + rect.width > maxW - pad) x = maxW - rect.width - pad;
    if (y + rect.height > maxH - pad) y = maxH - rect.height - pad;
    if (x < pad) x = pad;
    if (y < pad) y = pad;
    if (x !== position.x || y !== position.y) {
      setPosition({ x, y });
    }
  }, [position, portalContainer]);

  useEffect(() => {
    if (position && menuRef.current) {
      const first = menuRef.current.querySelector('[role="menuitem"]') as HTMLElement | null;
      first?.focus();
    }
  }, [position]);

  const close = useCallback(() => {
    setPosition(null);
    const target = returnFocusRef.current;
    returnFocusRef.current = null;
    if (target?.isConnected) target.focus();
  }, []);

  const handleKeyDown = useCallback((e: React.KeyboardEvent) => {
    const items = menuRef.current?.querySelectorAll('[role="menuitem"]');
    if (!items?.length) return;
    const currentIndex = Array.from(items).indexOf(document.activeElement as Element);

    if (e.key === "ArrowDown") {
      e.preventDefault();
      const next = currentIndex < items.length - 1 ? currentIndex + 1 : 0;
      (items[next] as HTMLElement).focus();
    } else if (e.key === "ArrowUp") {
      e.preventDefault();
      const prev = currentIndex > 0 ? currentIndex - 1 : items.length - 1;
      (items[prev] as HTMLElement).focus();
    } else if (e.key === "Escape" || e.key === "Tab") {
      e.preventDefault();
      close();
    }
  }, [close]);

  const handleContextMenu = useCallback((e: React.MouseEvent) => {
    e.preventDefault();
    const row = (e.target as HTMLElement).closest<HTMLElement>('[role="row"]');
    returnFocusRef.current = row ?? (document.activeElement instanceof HTMLElement ? document.activeElement : null);
    // The menu key / Shift+F10 fire a contextmenu with no pointer (0,0): open beside the row.
    if (e.clientX === 0 && e.clientY === 0) {
      const anchor = row ?? (e.currentTarget as HTMLElement);
      const rect = anchor.getBoundingClientRect();
      setPosition(
        toContainerCoords(
          rect.left + Math.min(48, rect.width / 2),
          rect.top + Math.min(rect.height, 32),
        ),
      );
      return;
    }
    setPosition(toContainerCoords(e.clientX, e.clientY));
  }, [toContainerCoords]);

  const action = (fn?: (id: string) => void | Promise<void>) => {
    void fn?.(email.id);
    close();
  };

  const pinAction = (fn?: (id: string, nextPinned: boolean) => void | Promise<void>) => {
    void fn?.(email.id, !isPinned);
    close();
  };

  return (
    <>
      <div onContextMenu={handleContextMenu}>{children}</div>
      {position && createPortal(
        <div className="mail-portal">
          <div className={portalContainer ? "absolute inset-0 z-40" : "fixed inset-0 z-40"} onClick={close} />
          <div
            ref={menuRef}
            role="menu"
            onKeyDown={handleKeyDown}
            className={`${portalContainer ? "absolute" : "fixed"} z-50 min-w-[160px] rounded-xl border border-border bg-popover py-1 text-popover-foreground shadow-xl`}
            style={{ left: position.x, top: position.y }}
          >
            {onReply && (
              <button type="button" onClick={() => action(onReply)} className="context-menu-item" role="menuitem" tabIndex={-1}>
                {t("email.row.reply")}
              </button>
            )}
            {onForward && (
              <button type="button" onClick={() => action(onForward)} className="context-menu-item" role="menuitem" tabIndex={-1}>
                {t("email.row.forward")}
              </button>
            )}
            <div className="my-1 border-t border-border" role="separator" />
            {email.is_read && onMarkUnread && (
              <button type="button" onClick={() => action(onMarkUnread)} className="context-menu-item" role="menuitem" tabIndex={-1}>
                {t("email.row.markUnread")}
              </button>
            )}
            {!email.is_read && onMarkRead && (
              <button type="button" onClick={() => action(onMarkRead)} className="context-menu-item" role="menuitem" tabIndex={-1}>
                {t("email.row.markRead")}
              </button>
            )}
            {onToggleStar && (
              <button type="button" onClick={() => action(onToggleStar)} className="context-menu-item" role="menuitem" tabIndex={-1}>
                {email.is_starred ? t("email.row.unstar") : t("email.row.star")}
              </button>
            )}
            {onPin && (
              <button type="button" onClick={() => pinAction(onPin)} className="context-menu-item" role="menuitem" tabIndex={-1}>
                {isPinned ? t("email.row.unpin") : t("email.row.pin")}
              </button>
            )}
            {onSnooze && (
              <button type="button" onClick={() => action(onSnooze)} className="context-menu-item" role="menuitem" tabIndex={-1}>
                {t("email.row.snooze")}
              </button>
            )}
            <div className="my-1 border-t border-border" role="separator" />
            {onArchive && (
              <button type="button" onClick={() => action(onArchive)} className="context-menu-item" role="menuitem" tabIndex={-1}>
                {t("email.row.archive")}
              </button>
            )}
            {onBlockSender && (
              <button type="button" onClick={() => action(onBlockSender)} className="context-menu-item" role="menuitem" tabIndex={-1}>
                {t("email.row.blockSender", { address: email.from_address })}
              </button>
            )}
            {onDelete && (
              <button type="button" onClick={() => action(onDelete)} className="context-menu-item text-destructive hover:text-destructive" role="menuitem" tabIndex={-1}>
                {t("email.row.delete")}
              </button>
            )}
          </div>
        </div>,
        portalContainer ?? document.body,
      )}
    </>
  );
}
