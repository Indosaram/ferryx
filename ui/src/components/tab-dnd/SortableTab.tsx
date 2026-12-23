import { useSortable } from "@dnd-kit/sortable";
import { CSS } from "@dnd-kit/utilities";
import {
  AlertCircle,
  Eye,
  File,
  FileAudio,
  FileCode,
  FileImage,
  FileText,
  FileVideo,
  Globe,
  Loader2,
  Mail,
  Monitor,
  Moon,
  NotebookPen,
  Pin,
  Sheet,
  TerminalSquare,
  WifiOff,
  X,
  type LucideIcon,
} from "lucide-react";
import { memo, useMemo, type KeyboardEvent, type MouseEvent, type PointerEvent } from "react";

import { resolveActivityIndicator, type ActivitySummary } from "../../lib/activity";
import { isMonochromeAgentLogo, resolveAgentLogo } from "../../lib/agentIcon";
import { cn } from "../../lib/cn";
import { handleContextMenuKeyDown, type NativeMenuPoint } from "../../lib/contextMenu";
import { fileTabIconKind, type FileTabIconKind } from "../../lib/fileTabIcon";
import type { WorkspaceTab } from "../../lib/types";
import { StatusDot } from "../ui/StatusDot";

const FILE_ICON_MAP: Record<FileTabIconKind, LucideIcon> = {
  image: FileImage,
  video: FileVideo,
  audio: FileAudio,
  pdf: FileText,
  markdown: FileText,
  code: FileCode,
  table: Sheet,
  notebook: NotebookPen,
  text: File,
};

export type TabConnectionState = "reconnecting" | "disconnected" | "blocked";

type SortableTabProps = {
  tab: WorkspaceTab;
  groupId: string;
  index: number;
  active: boolean;
  unread: boolean;
  sleeping?: boolean;
  activity?: ActivitySummary;
  supervisorActing?: boolean;
  connectionState?: TabConnectionState;
  displayText?: string;
  displayTooltip?: string;
  fileTitle?: string;
  isRenaming: boolean;
  renameValue: string;
  onRenameValueChange: (value: string) => void;
  onCommitRename: (tabId: string) => void;
  onCancelRename: () => void;
  onActivate: (tabId: string) => void;
  onClose: (tabId: string) => void;
  onContextMenu: (event: MouseEvent, tab: WorkspaceTab) => void;
  onOpenContextMenuAt?: (position: NativeMenuPoint, tab: WorkspaceTab) => void;
};

export const SortableTab = memo(function SortableTab({
  tab,
  groupId,
  index,
  active,
  unread,
  sleeping = false,
  activity,
  supervisorActing = false,
  connectionState,
  displayText,
  displayTooltip,
  fileTitle,
  isRenaming,
  renameValue,
  onRenameValueChange,
  onCommitRename,
  onCancelRename,
  onActivate,
  onClose,
  onContextMenu,
  onOpenContextMenuAt,
}: SortableTabProps) {
  const sortableData = useMemo(
    () => ({ type: "tab", tabId: tab.id, groupId, index }),
    [tab.id, groupId, index],
  );
  const sortable = useSortable({
    id: `tab:${tab.id}`,
    disabled: isRenaming,
    data: sortableData,
  });
  const resolvedActivity = tab.kind === "browser" || tab.kind === "file" || tab.kind === "remoteDesktop" || tab.kind === "remoteBrowser" || tab.kind === "mail" ? null : resolveActivityIndicator(activity);
  const activityIndicator = unread && (resolvedActivity === null || resolvedActivity === "done") ? "unread" : resolvedActivity;
  const isPinned = Boolean(tab.pinned);
  const agentType = activity?.agentType;
  const agentLogo = resolveAgentLogo(agentType);
  const isMonochrome = isMonochromeAgentLogo(agentType);
  const fileIconKind = tab.kind === "file" ? fileTabIconKind(tab.path) : null;
  const FileIcon = fileIconKind ? FILE_ICON_MAP[fileIconKind] : FileText;

  const style = {
    transform: CSS.Transform.toString(sortable.transform),
    transition: sortable.transition,
  };

  const stopPointer = (event: PointerEvent) => event.stopPropagation();

  return (
    <div
      ref={sortable.setNodeRef}
      {...sortable.attributes}
      {...sortable.listeners}
      role="tab"
      aria-selected={active}
      tabIndex={active ? 0 : -1}
      title={tab.kind === "file" ? (fileTitle ?? tab.path) : displayTooltip}
      data-tab-dnd-id={tab.id}
      data-tab-group-id={groupId}
      data-tab-index={index}
      data-dnd-type="tab"
      draggable={false}
      onContextMenu={(event) => onContextMenu(event, tab)}
      onClick={() => onActivate(tab.id)}
      onAuxClick={(e) => {
        if (e.button === 1 && !isPinned) {
          e.preventDefault();
          e.stopPropagation();
          onClose(tab.id);
        }
      }}
      onMouseDown={(e) => {
        if (e.button === 1) {
          e.preventDefault();
        }
      }}
      onKeyDown={(event: KeyboardEvent<HTMLDivElement>) => {
        if (onOpenContextMenuAt && handleContextMenuKeyDown(event, (position) => onOpenContextMenuAt(position, tab))) {
          return;
        }
        if (event.key === "Enter" || event.key === " ") {
          event.preventDefault();
          onActivate(tab.id);
        }
      }}
      style={style}
      className={cn(
        "no-drag group relative flex min-w-tab max-w-tab cursor-pointer touch-none items-center gap-1.5 border-r border-border px-2 text-[12px] transition-colors outline-none focus-visible:ring-1 focus-visible:ring-inset focus-visible:ring-ring",
        active ? "bg-accent text-foreground" : "bg-card text-muted-foreground hover:bg-accent/45 hover:text-foreground",
        sortable.isDragging && "z-40 opacity-30",
      )}
    >
      {tab.kind === "browser" || tab.kind === "remoteBrowser" ? (
        <Globe className="size-3 shrink-0 text-primary" />
      ) : tab.kind === "remoteDesktop" ? (
        <Monitor data-testid="tab-remote-desktop-icon" className="size-3 shrink-0 text-primary" />
      ) : tab.kind === "mail" ? (
        <Mail data-testid="tab-mail-icon" className="size-3 shrink-0 text-primary" />
      ) : tab.kind === "file" ? (
        <FileIcon
          data-testid="tab-file-icon"
          data-file-icon={fileIconKind}
          className="size-3 shrink-0 text-primary"
        />
      ) : (
        <>
          {agentLogo ? (
            <img
              src={agentLogo}
              alt=""
              aria-hidden="true"
              data-testid="tab-agent-icon"
              data-agent-type={agentType}
              className={cn(
                "size-4 shrink-0",
                isMonochrome && "agent-tab-logo--monochrome opacity-80 group-hover:opacity-100",
                isMonochrome && active && "opacity-100",
              )}
            />
          ) : (
            <TerminalSquare data-testid="tab-terminal-icon" className="size-4 shrink-0" />
          )}
          {sleeping ? (
            <span
              data-testid="tab-hibernated-indicator"
              aria-label="Hibernated session"
              title="Hibernated"
              className="inline-flex size-3 shrink-0 items-center justify-center"
            >
              <Moon className="size-3 text-muted-foreground" aria-hidden="true" />
            </span>
          ) : null}
          {supervisorActing ? (
            <Eye data-testid="tab-supervisor-indicator" aria-label="Supervisor typing" className="size-3 shrink-0 text-foreground" />
          ) : null}
          {connectionState === "reconnecting" ? (
            <span
              data-testid="tab-connection-indicator"
              data-connection-state="reconnecting"
              aria-label="Reconnecting"
              title="Reconnecting"
              className="inline-flex size-3 shrink-0 items-center justify-center"
            >
              <Loader2 className="size-3 animate-spin text-status-warning motion-reduce:animate-none" aria-hidden="true" />
            </span>
          ) : connectionState === "blocked" ? (
            <span
              data-testid="tab-connection-indicator"
              data-connection-state="blocked"
              aria-label="Session recovery blocked"
              title="Session recovery blocked"
              className="inline-flex size-3 shrink-0 items-center justify-center"
            >
              <AlertCircle className="size-3 text-destructive" aria-hidden="true" />
            </span>
          ) : connectionState === "disconnected" ? (
            <span
              data-testid="tab-connection-indicator"
              data-connection-state="disconnected"
              aria-label="Connection lost"
              title="Connection lost"
              className="inline-flex size-3 shrink-0 items-center justify-center"
            >
              <WifiOff className="size-3 text-status-warning" aria-hidden="true" />
            </span>
          ) : null}
          {activityIndicator && !(connectionState === "reconnecting" && activityIndicator === "working") ? (
            <span
              data-testid={activityIndicator === "unread" ? "tab-unread-dot" : `tab-${activityIndicator}-indicator`}
              aria-label={`Agent ${activityIndicator}`}
              className="inline-flex size-3 shrink-0 items-center justify-center"
            >
              <StatusDot state={activityIndicator} />
            </span>
          ) : null}
        </>
      )}

      {isRenaming ? (
        <input
          type="text"
          value={renameValue}
          autoFocus
          data-tab-rename-input="true"
          onClick={(event) => event.stopPropagation()}
          onPointerDown={stopPointer}
          onChange={(event) => onRenameValueChange(event.target.value)}
          onBlur={() => onCommitRename(tab.id)}
          onKeyDown={(event) => {
            event.stopPropagation();
            if (event.key === "Enter") {
              event.preventDefault();
              event.currentTarget.blur();
            } else if (event.key === "Escape") {
              event.preventDefault();
              onCancelRename();
              event.currentTarget.blur();
            }
          }}
          className="min-w-0 flex-1 rounded border border-ring bg-background px-1 py-0.5 text-xs text-foreground outline-none"
        />
      ) : (
        <span className="min-w-0 flex-1 truncate text-left">{displayText ?? tab.label}</span>
      )}

      {isPinned ? <Pin className="size-2.5 shrink-0 text-muted-foreground/80" aria-label="Pinned tab" /> : null}

      {!isPinned ? (
        <span
          role="button"
          tabIndex={0}
          aria-label={`Close ${displayText ?? tab.label}`}
          data-shortcut-close-tab={tab.id}
          onPointerDown={stopPointer}
          onClick={(event) => {
            event.stopPropagation();
            onClose(tab.id);
          }}
          onKeyDown={(event) => {
            if (event.key === "Enter" || event.key === " ") {
              event.preventDefault();
              event.stopPropagation();
              onClose(tab.id);
            }
          }}
          className="no-drag rounded p-0.5 text-muted-foreground opacity-0 hover:bg-muted hover:text-foreground group-hover:opacity-100 focus:opacity-100"
        >
          <X className="size-3" />
        </span>
      ) : null}

      {active ? (
        <span data-testid="tab-active-indicator" className="pointer-events-none absolute inset-x-0 bottom-0 h-px bg-foreground" />
      ) : null}
    </div>
  );
});
