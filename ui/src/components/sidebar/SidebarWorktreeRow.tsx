import { isTauri } from "@tauri-apps/api/core";
import { Eye, LoaderCircle, Pin } from "lucide-react";
import { memo, useId, type MouseEvent, type ReactNode } from "react";

import { cn } from "../../lib/cn";
import { handleContextMenuKeyDown, wasContextMenuKeyJustHandled } from "../../lib/contextMenu";
import { openExternalUrl } from "../../lib/browserTauri";
import { toastError } from "../../lib/toastError";
import { tr } from "../../mail/app/i18n/language";
import type { SidebarRowLive, SidebarWorktreeNode } from "./sidebarModel";
import { RemoteMachineBadge, SidebarStateSlot } from "./SidebarStateSlot";
import { sidebarActivityLabel, useSidebarHoverCardTrigger } from "./SidebarHoverCard";

/** `compact` is the desktop sidebar; `touch` is the phone drawer (44px rows, 14px labels). */
export type SidebarDensity = "compact" | "touch";

export type SidebarWorktreeRowProps = {
  readonly node: Pick<SidebarWorktreeNode, "path" | "label" | "hostLabel" | "hostPlatform" | "hostConnectivity" | "stale" | "pullRequest"> & {
    readonly lifecycle?: SidebarWorktreeNode["lifecycle"];
  };
  readonly live: SidebarRowLive;
  readonly density?: SidebarDensity;
  readonly onSelect?: () => void;
  /** Dims the row and marks it aria-disabled; the select handler still runs so it can explain why. */
  readonly disabled?: boolean;
  /** Touch only: a visible reason shown in the slot (e.g. "Opening…", "Out of date"). */
  readonly statusText?: string;
  /** Touch only: the row is the one being opened; it shows a spinner and stays undimmed. */
  readonly busy?: boolean;
  readonly hoverDetail?: string;
  readonly hoverCardDisabled?: boolean;
  readonly shortcutWorkspaceId?: string;
  readonly onContextMenu?: (event: MouseEvent) => void;
  /** Hover actions on the right edge; undefined renders none and reserves no space. */
  readonly trailing?: ReactNode;
};

/** One worktree row of the sidebar tree (ui/DESIGN.md section 2), shared by desktop and remote. */
export const SidebarWorktreeRow = memo(function SidebarWorktreeRow({
  node,
  live,
  density = "compact",
  onSelect,
  disabled = false,
  statusText,
  busy = false,
  hoverDetail,
  hoverCardDisabled,
  shortcutWorkspaceId,
  onContextMenu,
  trailing,
}: SidebarWorktreeRowProps) {
  const hoverId = useId();
  const hoverProps = useSidebarHoverCardTrigger({ id: hoverId, disabled: hoverCardDisabled, payload: {
    title: node.label, hostLabel: node.hostLabel, hostPlatform: node.hostPlatform,
    hostConnectivity: node.hostConnectivity, stale: node.stale,
    activityLabel: sidebarActivityLabel(live), detail: hoverDetail ?? (node.stale ? "Out of date" : node.path),
  } });
  const touch = density === "touch";
  const pullRequest = node.pullRequest;
  const hiddenLifecycle = node.lifecycle === "settled" || node.lifecycle === "snoozed" || node.lifecycle === "archived"
    ? node.lifecycle
    : null;
  const touchReason = touch && Boolean(busy || statusText);
  // A finished or failed row says so in its one state slot; the extra outcome mark would repeat it.
  const outcomeInSlot = live.outcome !== undefined && (live.slot === "done" || live.slot === "failed");
  const showOutcome = Boolean(live.outcome) && !outcomeInSlot && !live.supervisorTyping && !touchReason;
  const showSupervisor = live.supervisorTyping && !touchReason;
  const showState = !live.supervisorTyping && !touchReason && live.slot !== null;
  return (
    <div
      data-thread-item=""
      data-sidebar-row=""
      data-active={live.active ? "true" : undefined}
      data-stale={node.stale ? "true" : undefined}
      data-disabled={disabled ? "true" : undefined}
      onContextMenu={
        onContextMenu
          ? (event) => {
              if (
                event.nativeEvent.isTrusted &&
                event.clientX === 0 &&
                event.clientY === 0 &&
                wasContextMenuKeyJustHandled()
              ) {
                event.preventDefault();
                event.stopPropagation();
                return;
              }
              onContextMenu(event);
            }
          : undefined
      }
      onKeyDown={
        onContextMenu
          ? (event) => {
              handleContextMenuKeyDown(event, (position) => {
                event.currentTarget.dispatchEvent(
                  new MouseEvent("contextmenu", { bubbles: true, cancelable: true, clientX: position.x, clientY: position.y }),
                );
              });
            }
          : undefined
      }
      className={cn(
        "group/worktree-row relative my-0.5 w-full rounded-md transition-colors",
        disabled && !(touch && (busy || statusText)) && "opacity-60",
        touch
          ? live.active
            ? "bg-chat-surface-raised text-chat-foreground"
            : "bg-transparent hover:bg-chat-row-hover"
          : live.active
            ? "bg-worktree-sidebar-accent text-foreground"
            : "bg-transparent hover:bg-worktree-sidebar-accent/60",
      )}
    >
      {live.active ? (
        <span
          aria-hidden="true"
          data-testid="worktree-rail-active"
          className="pointer-events-none absolute -left-[9px] top-1 bottom-1 w-px bg-worktree-sidebar-ring"
        />
      ) : null}
      <button
        type="button"
        {...hoverProps}
        onClick={onSelect}
        data-slot="sidebar-menu-button"
        data-shortcut-worktree-path={node.path}
        data-shortcut-workspace-id={shortcutWorkspaceId}
        aria-current={live.active ? "true" : undefined}
        aria-disabled={disabled ? "true" : undefined}
        className={cn(
          "flex w-full items-center gap-1.5 rounded-md px-2 text-left focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring aria-disabled:cursor-not-allowed",
          touch ? "min-h-11" : "h-7",
          trailing === undefined ? null : "pr-8",
        )}
      >
        <span
          className={cn(
            "min-w-0 truncate font-semibold leading-tight",
            touch ? "text-sm" : "text-[12px]",
            touch ? "text-chat-foreground" : live.active ? "text-foreground" : "text-worktree-sidebar-foreground",
          )}
        >
          {node.label}
        </span>
        {node.lifecycle === "pinned" ? (
          <Pin
            aria-label="Pinned row"
            data-testid="worktree-pin-mark"
            className={cn("shrink-0 text-muted-foreground", touch ? "size-3.5" : "size-3")}
          />
        ) : hiddenLifecycle ? (
          <span
            data-testid="worktree-lifecycle-badge"
            className={cn(
              "shrink-0 rounded border border-border/60 px-1 py-0.25 uppercase tracking-wide text-muted-foreground",
              touch ? "text-xs" : "text-[10px]",
            )}
          >
            {hiddenLifecycle}
          </span>
        ) : null}
        {showOutcome ? (
          <span
            data-testid="worktree-outcome-mark"
            data-outcome={live.outcome}
            className={cn(
              "ml-auto shrink-0 leading-none",
              touch ? "text-xs" : "text-[10px]",
              live.outcome === "error" ? "text-destructive" : "text-status-success",
            )}
          >
            {live.outcome}
          </span>
        ) : null}
        {touchReason ? (
          <span data-testid="worktree-row-reason" className="ml-auto inline-flex min-w-0 shrink-0 items-center gap-1 truncate text-xs text-chat-foreground-secondary">
            {busy ? <LoaderCircle aria-hidden="true" className="size-3.5 shrink-0 animate-spin motion-reduce:animate-none" /> : null}
            <span className="truncate">{busy ? "Opening…" : statusText}</span>
          </span>
        ) : showSupervisor ? (
          <span
            data-testid="worktree-supervisor-slot"
            className={cn("ml-auto inline-flex min-w-0 shrink-0 items-center gap-1 truncate leading-none text-foreground", touch ? "text-xs" : "text-[10px]")}
          >
            <Eye aria-hidden="true" className={cn(touch ? "size-3.5" : "size-2.5", "shrink-0")} />
            {touch || !node.hostLabel ? (
              <span className="truncate">{touch ? "Supervisor typing" : "supervisor typing"}</span>
            ) : (
              <span className="sr-only">supervisor typing</span>
            )}
          </span>
        ) : null}
        {showState ? (
          <SidebarStateSlot
            state={live.slot}
            hideActivityProse={Boolean(node.hostLabel)}
            className={cn("min-w-0 truncate", showOutcome ? null : "ml-auto")}
            density={density}
            data-testid="worktree-status-dot"
            {...(outcomeInSlot ? { "data-outcome": live.outcome } : {})}
          />
        ) : null}
        {node.hostLabel && !touchReason ? (
          <RemoteMachineBadge
            host={node.hostLabel}
            hostPlatform={node.hostPlatform}
            density={density}
            className={showOutcome || showSupervisor || showState ? undefined : "ml-auto"}
          />
        ) : null}
      </button>
      {pullRequest ? (
        <a
          href={pullRequest.url}
          target="_blank"
          rel="noopener noreferrer"
          data-pr-state={pullRequest.state}
          onClick={(event) => {
            event.stopPropagation();
            if (!isTauri()) return;
            event.preventDefault();
            void openExternalUrl(pullRequest.url).catch((error: unknown) => {
              console.error("Could not open pull request.", error);
              toastError(error, tr("Couldn't open the pull request.", "풀 리퀘스트를 열지 못했습니다."));
            });
          }}
          className={cn(
            "mx-2 mb-1 inline-flex items-center gap-1 rounded leading-tight hover:underline focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
            touch ? "text-xs text-chat-foreground-secondary" : "text-[10px] text-muted-foreground",
          )}
        >
          <span>#{pullRequest.prNumber}</span>
          <span className={pullRequest.state === "open" ? undefined : "font-semibold"}>{pullRequest.state}</span>
        </a>
      ) : null}
      {trailing === undefined ? null : (
        <div
          className={cn(
            "absolute right-1.5 top-1/2 flex -translate-y-1/2 items-center gap-0.5 rounded-md pl-1.5 transition-opacity",
            touch
              ? "bg-chat-surface-raised/95"
              : live.active
                ? "bg-worktree-sidebar-accent opacity-0 focus-within:opacity-100 group-hover/worktree-row:opacity-100"
                : "bg-worktree-sidebar-accent/95 opacity-0 focus-within:opacity-100 group-hover/worktree-row:opacity-100",
          )}
        >
          {trailing}
        </div>
      )}
    </div>
  );
});

/** The role=status box a project section shows instead of rows. */
export function SidebarEmptyStatus({ children, density = "compact" }: { readonly children: ReactNode; readonly density?: SidebarDensity }) {
  return (
    <div role="status" className={cn("px-2 py-1.5 leading-relaxed text-muted-foreground", density === "touch" ? "text-sm" : "text-[11px]")}>
      {children}
    </div>
  );
}

/** Empty-section hint: says what is going on and offers the one action when there is one. */
export function SidebarWorktreesEmpty({
  text,
  onCreateWorktree,
  density = "compact",
}: {
  readonly text: string;
  readonly onCreateWorktree?: () => void;
  readonly density?: SidebarDensity;
}) {
  const touch = density === "touch";
  return (
    <span className="flex items-center justify-between gap-2">
      <span>{text}</span>
      {onCreateWorktree ? (
        <button
          type="button"
          onClick={onCreateWorktree}
          className={cn(
            "shrink-0 rounded text-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
            touch ? "min-h-11 px-3 text-sm hover:bg-chat-row-hover" : "px-1.5 py-0.5 text-[11px] hover:bg-worktree-sidebar-accent/60",
          )}
        >
          Add worktree
        </button>
      ) : null}
    </span>
  );
}
