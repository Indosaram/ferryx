import { useEffect, useMemo, useRef, useState } from "react";
import {
  Loader2,
  MoreHorizontal,
  Pencil,
  Check,
  GripVertical,
  Plus,
  X,
} from "lucide-react";
import { useTranslation } from "react-i18next";
import {
  DndContext,
  KeyboardSensor,
  PointerSensor,
  closestCenter,
  useSensor,
  useSensors,
  type DragEndEvent,
} from "@dnd-kit/core";
import {
  SortableContext,
  arrayMove,
  horizontalListSortingStrategy,
  sortableKeyboardCoordinates,
  useSortable,
} from "@dnd-kit/sortable";
import { CSS } from "@dnd-kit/utilities";
import { Popover, PopoverContent, PopoverTrigger } from "../ui/popover";
import { useToolbarConfig } from "../../hooks/useToolbarConfig";
import { UNDO_WINDOW_MS } from "../../hooks/useDeferredCommits";
import { ACTION_BY_ID, ALL_ACTION_IDS, type ActionId, type ActionSpec } from "../../types/toolbar";
import { useToast } from "../ui/Toast";
import { useIsMobile } from "../../utils/platform";
import { cn } from "../../lib/utils";

export const CONTEXT_MENU_WIDTH = 200;
export const CONTEXT_MENU_HEIGHT = 120;

export interface ClampedPosition {
  x: number;
  y: number;
  left: number;
  top: number;
}

export function clampContextMenuPosition(
  x: number,
  y: number,
  menuWidth: number = CONTEXT_MENU_WIDTH,
  menuHeight: number = CONTEXT_MENU_HEIGHT,
  viewportWidth: number = typeof window !== "undefined" ? window.innerWidth : 1024,
  viewportHeight: number = typeof window !== "undefined" ? window.innerHeight : 768,
): ClampedPosition {
  const maxX = Math.max(0, viewportWidth - menuWidth);
  const maxY = Math.max(0, viewportHeight - menuHeight);
  const clampedX = Math.max(0, Math.min(x, maxX));
  const clampedY = Math.max(0, Math.min(y, maxY));
  return {
    x: clampedX,
    y: clampedY,
    left: clampedX,
    top: clampedY,
  };
}

export interface EmailActionsToolbarProps {
  onArchive?: () => void;
  onReply: () => void;
  onReplyWithAI: () => void;
  onForward: () => void;
  onPrint: () => void;
  onDelete: () => void;
  onPin?: () => void;
  onSnooze?: () => void;
  onReminder?: () => void;
  onDelegate?: () => void;
  onToggleMute?: () => void;
  onPopOut?: () => void;
  onToggleStar?: () => void;
  draftLoading?: boolean;
  isThreadMuted?: boolean;
  isStarred?: boolean;
  placement?: "top" | "bottom";
}

interface ContextMenuState {
  x: number;
  y: number;
  actionId: ActionId;
  zone: "primary" | "overflow";
}

function shouldShowLabelInPrimary(spec: ActionSpec): boolean {
  if (spec.variant === "primary" || spec.variant === "destructive") return true;
  return spec.id === "archive" || spec.id === "reply" || spec.id === "forward";
}

function primaryButtonClassName(variant: ActionSpec["variant"]): string {
  switch (variant) {
    case "primary":
      return "mail-pressable flex h-9 items-center gap-2 rounded-lg bg-primary/10 px-3 text-sm font-medium text-primary transition-colors hover:bg-primary/15 disabled:opacity-50";
    case "destructive":
      return "mail-pressable flex h-9 items-center gap-2 rounded-lg px-3 text-sm text-muted-foreground transition-colors hover:bg-destructive/10 hover:text-destructive";
    default:
      return "mail-pressable flex h-9 items-center gap-2 rounded-lg px-3 text-sm text-foreground transition-colors hover:bg-surface-hover";
  }
}

interface SortablePrimaryProps {
  id: ActionId;
  children: React.ReactNode;
}

function SortablePrimary({ id, children }: SortablePrimaryProps) {
  const { attributes, listeners, setNodeRef, transform, transition, isDragging } = useSortable({ id });
  return (
    <div
      ref={setNodeRef}
      style={{
        transform: CSS.Transform.toString(transform),
        transition,
        opacity: isDragging ? 0.4 : 1,
      }}
      className="relative inline-flex items-center"
      {...attributes}
      {...listeners}
    >
      {children}
    </div>
  );
}

export function EmailActionsToolbar(props: EmailActionsToolbarProps) {
  const {
    onArchive,
    onReply,
    onReplyWithAI,
    onForward,
    onPrint,
    onDelete,
    onPin,
    onSnooze,
    onReminder,
    onDelegate,
    onToggleMute,
    onPopOut,
    onToggleStar,
    draftLoading,
    isThreadMuted,
    isStarred,
    placement = "bottom",
  } = props;

  const { t } = useTranslation();
  // A phone has room for the actions' icons only; each keeps its accessible name and a 44px target.
  const isMobile = useIsMobile();
  const { config, hideAction, moveToPrimary, moveToOverflow, setPrimary, replaceConfig } = useToolbarConfig();
  const { toastAction } = useToast();
  const [overflowOpen, setOverflowOpen] = useState(false);
  const [editMode, setEditMode] = useState(false);
  // The phone toolbar has no Done control, so customizing ends when the width becomes a phone's.
  useEffect(() => {
    if (isMobile) setEditMode(false);
  }, [isMobile]);
  const [contextMenu, setContextMenu] = useState<ContextMenuState | null>(null);
  const contextMenuRef = useRef<HTMLDivElement | null>(null);

  const sensors = useSensors(
    useSensor(PointerSensor, { activationConstraint: { distance: 4 } }),
    useSensor(KeyboardSensor, { coordinateGetter: sortableKeyboardCoordinates }),
  );

  const handlerMap = useMemo<Partial<Record<ActionId, () => void>>>(() => ({
    "archive": onArchive,
    "reply": onReply,
    "reply-ai": onReplyWithAI,
    "forward": onForward,
    "star": onToggleStar,
    "delete": onDelete,
    "print": onPrint,
    "pin": onPin,
    "snooze": onSnooze,
    "remind": onReminder,
    "delegate": onDelegate,
    "mute": onToggleMute,
    "pop-out": onPopOut,
  }), [onArchive, onReply, onReplyWithAI, onForward, onToggleStar, onDelete, onPrint, onPin, onSnooze, onReminder, onDelegate, onToggleMute, onPopOut]);

  const toggleState = useMemo<Partial<Record<ActionId, boolean>>>(() => ({
    "star": !!isStarred,
    "mute": !!isThreadMuted,
  }), [isStarred, isThreadMuted]);

  const loadingState = useMemo<Partial<Record<ActionId, boolean>>>(() => ({
    "reply-ai": !!draftLoading,
  }), [draftLoading]);

  useEffect(() => {
    if (!contextMenu) return;
    const close = (e: MouseEvent) => {
      if (contextMenuRef.current && !contextMenuRef.current.contains(e.target as Node)) {
        setContextMenu(null);
      }
    };
    const closeOnEsc = (e: KeyboardEvent) => {
      if (e.key === "Escape") setContextMenu(null);
    };
    document.addEventListener("mousedown", close);
    document.addEventListener("keydown", closeOnEsc);
    return () => {
      document.removeEventListener("mousedown", close);
      document.removeEventListener("keydown", closeOnEsc);
    };
  }, [contextMenu]);

  function openContextMenu(e: React.MouseEvent, actionId: ActionId, zone: "primary" | "overflow") {
    e.preventDefault();
    e.stopPropagation();
    const clamped = clampContextMenuPosition(e.clientX, e.clientY);
    setContextMenu({ x: clamped.x, y: clamped.y, actionId, zone });
  }

  function resolveLabel(spec: ActionSpec): string {
    if (spec.hasToggle && toggleState[spec.id]) {
      const activeKey = `${spec.labelKey}.active`;
      const activeLabel = t(activeKey);
      if (activeLabel !== activeKey) return activeLabel;
    }
    return t(spec.labelKey);
  }

  /** Hiding is one click away from losing an action, so it can be undone from the toast. */
  function hideWithUndo(id: ActionId) {
    const previous = config;
    hideAction(id);
    toastAction("success", t("email.actions.hiddenToast", { action: resolveLabel(ACTION_BY_ID[id]) }), {
      label: t("common.undo"),
      onClick: () => replaceConfig(previous),
    }, UNDO_WINDOW_MS);
  }

  function handleHorizontalDragEnd(event: DragEndEvent) {
    const { active, over } = event;
    if (!over || active.id === over.id) return;
    const ids = config.primary;
    const from = ids.indexOf(active.id as ActionId);
    const to = ids.indexOf(over.id as ActionId);
    if (from < 0 || to < 0) return;
    setPrimary(arrayMove(ids, from, to));
  }

  function renderPrimaryButton(id: ActionId): React.ReactNode {
    const spec = ACTION_BY_ID[id];
    const handler = handlerMap[id];
    if (!spec || !handler) return null;

    const label = resolveLabel(spec);
    const loading = loadingState[id] ?? false;
    const toggled = toggleState[id] ?? false;
    const showLabel = !isMobile && shouldShowLabelInPrimary(spec);

    const Icon = spec.icon;
    const iconClassName = spec.id === "star" && toggled ? "fill-amber-400 text-amber-400" : undefined;

    return (
      <button
        type="button"
        onClick={editMode ? undefined : handler}
        onContextMenu={(e) => openContextMenu(e, id, "primary")}
        disabled={loading || editMode}
        aria-label={label}
        title={label}
        className={cn(primaryButtonClassName(spec.variant), isMobile && "h-11 min-w-11 justify-center px-0")}
      >
        {loading ? (
          <Loader2 size={16} className="animate-spin" />
        ) : (
          <Icon size={16} className={iconClassName} />
        )}
        {showLabel && label}
      </button>
    );
  }

  function renderOverflowItem(id: ActionId): React.ReactNode {
    const spec = ACTION_BY_ID[id];
    const handler = handlerMap[id];
    if (!spec || !handler) return null;

    const label = resolveLabel(spec);
    const Icon = spec.icon;

    return (
      <button
        key={id}
        type="button"
        role="menuitem"
        onClick={() => {
          setOverflowOpen(false);
          handler();
        }}
        onContextMenu={(e) => {
          setOverflowOpen(false);
          openContextMenu(e, id, "overflow");
        }}
        className="flex w-full items-center gap-2 rounded-md px-2 py-1.5 pointer-coarse:min-h-11 text-left text-sm text-foreground transition-colors hover:bg-surface-hover"
      >
        <Icon size={14} />
        <span className="flex-1">{label}</span>
      </button>
    );
  }

  // A phone row holds six 44px buttons beside More; the rest of a customized set goes into More.
  const PHONE_PRIMARY_LIMIT = 6;
  const configuredPrimary = config.primary.filter((id) => handlerMap[id] !== undefined);
  const renderablePrimary = isMobile ? configuredPrimary.slice(0, PHONE_PRIMARY_LIMIT) : configuredPrimary;
  const renderableOverflow = [
    ...(isMobile ? configuredPrimary.slice(PHONE_PRIMARY_LIMIT) : []),
    ...config.overflow.filter((id) => handlerMap[id] !== undefined),
  ];

  // Actions this message supports that are in neither zone: restorable while customizing.
  const hiddenActions = ALL_ACTION_IDS.filter(
    (id) => handlerMap[id] !== undefined && !config.primary.includes(id) && !config.overflow.includes(id),
  );

  const a11yLabel = t("a11y.emailActions");
  const moreLabel = t("email.actions.more");
  const editLabel = editMode ? t("email.actions.done") : t("email.actions.edit");
  const customizeLabel = t("email.actions.customize");

  return (
    <>
      <div
        role="toolbar"
        aria-label={a11yLabel}
        className={cn(
          "sticky z-10 flex items-center bg-background/95 backdrop-blur-sm",
          placement === "top"
            ? "top-0 border-b border-border/70"
            : "bottom-0 border-t border-border",
          isMobile
            ? "gap-1 px-2 py-1.5"
            : placement === "top"
              ? "gap-1.5 px-6 py-2"
              : "gap-2 p-4",
        )}
      >
        {editMode ? (
          <DndContext sensors={sensors} collisionDetection={closestCenter} onDragEnd={handleHorizontalDragEnd}>
            <SortableContext items={renderablePrimary} strategy={horizontalListSortingStrategy}>
              <div className="flex items-center gap-2">
                {renderablePrimary.map((id) => (
                  <div key={id} className="relative">
                    <SortablePrimary id={id}>
                      <span className="flex items-center gap-1 rounded-lg border border-dashed border-primary/40 bg-card/50 px-2 py-1.5 text-xs text-foreground">
                        <GripVertical size={12} className="cursor-grab text-muted-foreground" />
                        {resolveLabel(ACTION_BY_ID[id])}
                      </span>
                    </SortablePrimary>
                    <button
                      type="button"
                      onClick={() => hideWithUndo(id)}
                      aria-label={t("email.actions.hideNamed", { action: resolveLabel(ACTION_BY_ID[id]) })}
                      title={t("email.actions.hideNamed", { action: resolveLabel(ACTION_BY_ID[id]) })}
                      // The 20px badge gets a 44px touch area without growing visually.
                      className="absolute -right-1.5 -top-1.5 flex h-5 w-5 items-center justify-center rounded-full border border-destructive/60 bg-background text-destructive transition-colors hover:bg-destructive hover:text-destructive-foreground pointer-coarse:after:absolute pointer-coarse:after:-inset-3 pointer-coarse:after:content-['']"
                    >
                      <X size={10} />
                    </button>
                  </div>
                ))}
              </div>
            </SortableContext>
            {hiddenActions.length > 0 && (
              // Hidden actions stay one click away while customizing, not only via Settings > Reset.
              <div role="group" aria-label={t("email.actions.hiddenTitle")} className="flex flex-wrap items-center gap-1.5 border-l border-border/70 pl-3">
                <span className="text-xs text-muted-foreground">{t("email.actions.hiddenTitle")}</span>
                {hiddenActions.map((id) => {
                  const label = resolveLabel(ACTION_BY_ID[id]);
                  return (
                    <button
                      key={id}
                      type="button"
                      onClick={() => moveToPrimary(id)}
                      aria-label={t("email.actions.showNamed", { action: label })}
                      title={t("email.actions.showNamed", { action: label })}
                      className="mail-pressable flex items-center gap-1 rounded-lg border border-border/70 px-2 py-1 text-xs text-muted-foreground transition-colors hover:bg-surface-hover hover:text-foreground pointer-coarse:min-h-11"
                    >
                      <Plus size={12} aria-hidden="true" />
                      {label}
                    </button>
                  );
                })}
              </div>
            )}
          </DndContext>
        ) : (
          <>
            {renderablePrimary.map((id) => (
              <span key={id}>{renderPrimaryButton(id)}</span>
            ))}

            {renderableOverflow.length > 0 && (
              <Popover open={overflowOpen} onOpenChange={setOverflowOpen}>
                <PopoverTrigger asChild>
                  <button
                    type="button"
                    aria-label={moreLabel}
                    aria-haspopup="menu"
                    aria-expanded={overflowOpen}
                    className={cn("mail-pressable flex items-center gap-2 rounded-lg text-sm text-foreground hover:bg-surface-hover", isMobile ? "h-11 min-w-11 justify-center" : "h-9 px-3")}
                  >
                    <MoreHorizontal size={16} />
                  </button>
                </PopoverTrigger>
                <PopoverContent align="start" sideOffset={4} className="w-48 p-1">
                  <div role="menu">
                    {renderableOverflow.map(renderOverflowItem)}
                  </div>
                </PopoverContent>
              </Popover>
            )}
          </>
        )}

        <div className="flex-1" />

        {!isMobile && <button
          type="button"
          onClick={() => setEditMode((v) => !v)}
          aria-label={editLabel}
          title={editLabel}
          className={`flex items-center gap-1.5 rounded-lg px-2.5 py-1.5 text-xs transition-colors ${
            editMode
              ? "bg-primary/10 text-primary hover:bg-primary/20"
              : "text-muted-foreground hover:bg-surface-hover hover:text-foreground"
          }`}
        >
          {editMode ? <Check size={12} /> : <Pencil size={12} />}
          {editLabel}
        </button>}
      </div>

      {contextMenu && (
        <div
          ref={contextMenuRef}
          role="menu"
          aria-label={t("email.actions.optionsMenu")}
          className="fixed z-[60] min-w-[200px] rounded-lg border border-border bg-card py-1 shadow-xl"
          style={(() => {
            const clamped = clampContextMenuPosition(contextMenu.x, contextMenu.y);
            return { left: clamped.left, top: clamped.top };
          })()}
        >
          <button
            type="button"
            role="menuitem"
            onClick={() => {
              hideWithUndo(contextMenu.actionId);
              setContextMenu(null);
            }}
            className="flex w-full items-center gap-2 px-3 py-1.5 text-left text-sm text-foreground hover:bg-surface-hover"
          >
            {t("email.actions.hideAction")}
          </button>
          {contextMenu.zone === "primary" ? (
            <button
              type="button"
              role="menuitem"
              onClick={() => {
                moveToOverflow(contextMenu.actionId);
                setContextMenu(null);
              }}
              className="flex w-full items-center gap-2 px-3 py-1.5 text-left text-sm text-foreground hover:bg-surface-hover"
            >
              {t("email.actions.moveToMore")}
            </button>
          ) : (
            <button
              type="button"
              role="menuitem"
              onClick={() => {
                moveToPrimary(contextMenu.actionId);
                setContextMenu(null);
              }}
              className="flex w-full items-center gap-2 px-3 py-1.5 text-left text-sm text-foreground hover:bg-surface-hover"
            >
              {t("email.actions.moveToVisible")}
            </button>
          )}
          <div className="my-1 h-px bg-border" />
          <button
            type="button"
            role="menuitem"
            onClick={() => {
              setContextMenu(null);
              window.dispatchEvent(new CustomEvent("ferryx:mail-open-settings", { detail: { pane: "behavior" } }));
            }}
            className="flex w-full items-center gap-2 px-3 py-1.5 text-left text-sm text-foreground hover:bg-surface-hover"
          >
            {customizeLabel}
          </button>
        </div>
      )}
    </>
  );
}
