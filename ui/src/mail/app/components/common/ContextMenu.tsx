import { useCallback, useEffect, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { MailFloatingContextMenu } from "../ui/context-menu";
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
  const [position, setPosition] = useState<MenuPosition | null>(null);
  // What opened the menu (the row, or its More actions button); focus returns there after an action
  // that leaves the row in place. Escape and Tab are handled by MailFloatingContextMenu.
  const returnFocusRef = useRef<HTMLElement | null>(null);

  useEffect(() => {
    if (!openAt) return;
    returnFocusRef.current = document.activeElement instanceof HTMLElement ? document.activeElement : null;
    setPosition({ x: openAt.x, y: openAt.y });
  }, [openAt]);
  useEffect(() => {
    onOpenChange?.(position !== null);
  }, [onOpenChange, position]);

  const close = useCallback(() => {
    setPosition(null);
    returnFocusRef.current = null;
  }, []);

  const handleContextMenu = useCallback((e: React.MouseEvent) => {
    e.preventDefault();
    e.stopPropagation();
    const row = (e.target as HTMLElement).closest<HTMLElement>('[role="row"]');
    returnFocusRef.current = row ?? (document.activeElement instanceof HTMLElement ? document.activeElement : null);
    // The menu key / Shift+F10 fire a contextmenu with no pointer (0,0): open beside the row.
    if (e.clientX === 0 && e.clientY === 0) {
      const anchor = row ?? (e.currentTarget as HTMLElement);
      const rect = anchor.getBoundingClientRect();
      setPosition({
        x: rect.left + Math.min(48, rect.width / 2),
        y: rect.top + Math.min(rect.height, 32),
      });
      return;
    }
    setPosition({ x: e.clientX, y: e.clientY });
  }, []);

  const action = (fn?: (id: string) => void | Promise<void>) => {
    void fn?.(email.id);
    close();
  };

  // For star, pin and read state: the person stays in the list, so keep their place in it. The other
  // actions open something else or remove the row.
  const inPlaceAction = (run: () => void | Promise<void>) => {
    const opener = returnFocusRef.current;
    void run();
    close();
    if (opener?.isConnected) opener.focus();
  };

  const hasComposeGroup = Boolean(onReply || onForward);
  const hasStateGroup = Boolean(
    (email.is_read && onMarkUnread) ||
      (!email.is_read && onMarkRead) ||
      onToggleStar ||
      onPin ||
      onSnooze,
  );
  const hasDestructiveGroup = Boolean(onArchive || onBlockSender || onDelete);

  return (
    <>
      <div onContextMenu={handleContextMenu}>{children}</div>
      {position && (
        <MailFloatingContextMenu
          x={position.x}
          y={position.y}
          onClose={close}
          ariaLabel={t("a11y.emailActions", { defaultValue: "Email actions" })}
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
          {hasComposeGroup && (hasStateGroup || hasDestructiveGroup) && (
            <div className="my-1 border-t border-border" role="separator" />
          )}
          {email.is_read && onMarkUnread && (
            <button type="button" onClick={() => inPlaceAction(() => onMarkUnread(email.id))} className="context-menu-item" role="menuitem" tabIndex={-1}>
              {t("email.row.markUnread")}
            </button>
          )}
          {!email.is_read && onMarkRead && (
            <button type="button" onClick={() => inPlaceAction(() => onMarkRead(email.id))} className="context-menu-item" role="menuitem" tabIndex={-1}>
              {t("email.row.markRead")}
            </button>
          )}
          {onToggleStar && (
            <button type="button" onClick={() => inPlaceAction(() => onToggleStar(email.id))} className="context-menu-item" role="menuitem" tabIndex={-1}>
              {email.is_starred ? t("email.row.unstar") : t("email.row.star")}
            </button>
          )}
          {onPin && (
            <button type="button" onClick={() => inPlaceAction(() => onPin(email.id, !isPinned))} className="context-menu-item" role="menuitem" tabIndex={-1}>
              {isPinned ? t("email.row.unpin") : t("email.row.pin")}
            </button>
          )}
          {onSnooze && (
            <button type="button" onClick={() => action(onSnooze)} className="context-menu-item" role="menuitem" tabIndex={-1}>
              {t("email.row.snooze")}
            </button>
          )}
          {hasStateGroup && hasDestructiveGroup && (
            <div className="my-1 border-t border-border" role="separator" />
          )}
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
        </MailFloatingContextMenu>
      )}
    </>
  );
}
