import React, { useEffect, useRef } from "react";
import { copyTextToClipboard } from "../../lib/clipboard";
import { handleContextMenuKeyDown, openContextMenu, type NativeMenuEntry, type NativeMenuPoint } from "../../lib/contextMenu";
import type { DagNodeSnapshot, DagNodeState } from "../../lib/dagTypes";
import { userFacingError } from "../../lib/userFacingError";
import { tr } from "../../mail/app/i18n/language";
import { formatDurationMs, formatRouteText, getNodeStateGlyph } from "./dagViewUtils";

export type DagNodeCardProps = {
  readonly node: DagNodeSnapshot;
  readonly isCriticalPath: boolean;
  readonly blockedCount: number;
  readonly style?: React.CSSProperties;
  readonly isSelected?: boolean;
  readonly onClick?: () => void;
};

type StateAppearance = {
  readonly label: string;
  readonly card: string;
  readonly accent: string;
};

const STATE_APPEARANCE: Record<DagNodeState, StateAppearance> = {
  running: {
    label: "running",
    card: "border-indigo-500/70 bg-indigo-500/10 shadow-[0_0_0_1px_rgb(99_102_241_/_0.15)]",
    accent: "text-indigo-500",
  },
  completed: {
    label: "done",
    card: "border-border bg-foreground/[0.04]",
    accent: "text-foreground/60",
  },
  failed: {
    label: "failed",
    card: "border-rose-500/60 bg-rose-500/10",
    accent: "text-rose-500",
  },
  paused: {
    label: "paused",
    card: "border-amber-500/50 bg-amber-500/10",
    accent: "text-amber-500",
  },
  blocked: {
    label: "blocked",
    card: "border-border bg-muted/40",
    accent: "text-muted-foreground",
  },
  scheduled: {
    label: "queued",
    card: "border-border bg-muted/40",
    accent: "text-muted-foreground",
  },
  pending: {
    label: "waiting",
    card: "border-border bg-muted/30",
    accent: "text-muted-foreground",
  },
  skipped: {
    label: "skipped",
    card: "border-border bg-muted/30",
    accent: "text-muted-foreground",
  },
  cancelled: {
    label: "cancelled",
    card: "border-border bg-muted/30",
    accent: "text-muted-foreground",
  },
  unknown: {
    label: "unknown",
    card: "border-border bg-muted/30",
    accent: "text-muted-foreground",
  },
};

export function DagNodeCard({
  node,
  isCriticalPath,
  blockedCount,
  style,
  isSelected = false,
  onClick,
}: DagNodeCardProps): JSX.Element {
  const appearance = STATE_APPEARANCE[node.state];
  const glyph = getNodeStateGlyph(node.state);
  const routeText = formatRouteText(node.route);
  const displayLabel = node.label || node.id;
  const criticalPathClass = isCriticalPath
    ? "outline outline-1 -outline-offset-1 outline-primary/70"
    : "";
  const selectedClass = isSelected
    ? "ring-2 ring-indigo-500/90 border-indigo-500/60"
    : "";
  const durationText = node.runStats?.runtimeMs
    ? formatDurationMs(node.runStats.runtimeMs)
    : null;
  const menuAbortRef = useRef<AbortController | null>(null);
  useEffect(() => () => menuAbortRef.current?.abort(), []);

  const openNodeMenu = (position: NativeMenuPoint) => {
    menuAbortRef.current?.abort();
    const controller = new AbortController();
    menuAbortRef.current = controller;
    const items: NativeMenuEntry[] = [
      ...(onClick ? [{ kind: "item" as const, id: "inspect", label: "Inspect Node" }] : []),
      { kind: "item", id: "copy-node-id", label: "Copy Node ID" },
      ...(node.taskId ? [{ kind: "item" as const, id: "copy-task-id", label: "Copy Task ID" }] : []),
      ...(node.error?.message ? [{ kind: "item" as const, id: "copy-error", label: "Copy Error" }] : []),
    ];
    void openContextMenu(
      "cmd_native_popup_menu",
      items,
      position,
      (id) => {
        if (id === "inspect") onClick?.();
        else if (id === "copy-node-id") void copyTextToClipboard(node.id);
        else if (id === "copy-task-id" && node.taskId) void copyTextToClipboard(node.taskId);
        else if (id === "copy-error" && node.error?.message) void copyTextToClipboard(node.error.message);
      },
      { signal: controller.signal, ariaLabel: `Node actions for ${displayLabel}` },
    ).catch(() => undefined);
  };

  return (
    <div
      data-testid={`dag-node-${node.id}`}
      data-node-id={node.id}
      data-node-state={node.state}
      data-critical-path={isCriticalPath ? "true" : "false"}
      role={onClick ? "button" : undefined}
      tabIndex={onClick ? 0 : undefined}
      onClick={onClick}
      onContextMenu={(event) => {
        event.preventDefault();
        event.stopPropagation();
        openNodeMenu({ x: event.clientX, y: event.clientY });
      }}
      onKeyDown={(e) => {
        if (handleContextMenuKeyDown(e, openNodeMenu)) return;
        if (onClick && (e.key === "Enter" || e.key === " ")) {
          e.preventDefault();
          onClick();
        }
      }}
      style={style}
      className={`group relative flex flex-col justify-between overflow-hidden rounded-lg border p-2 text-xs select-none ${
        onClick ? "cursor-pointer hover:border-foreground/40 hover:shadow-sm" : ""
      } ${appearance.card} ${criticalPathClass} ${selectedClass}`}
    >
      <div className="flex items-center justify-between gap-1.5 min-w-0">
        <div className="flex items-center gap-1.5 min-w-0 flex-1">
          <span
            className={`font-mono text-sm shrink-0 leading-none ${appearance.accent}`}
            data-testid="dag-node-glyph"
          >
            {glyph}
          </span>
          <span className="truncate font-medium text-foreground text-[12px]" title={displayLabel}>
            {displayLabel}
          </span>
        </div>
        <div className="flex items-center gap-1 shrink-0">
          {node.attempt > 1 && (
            <span className="shrink-0 font-mono text-[10px] text-muted-foreground px-1 py-0.5 rounded bg-muted/60">
              x{node.attempt}
            </span>
          )}
          {node.taskId && (
            <span
              data-testid="dag-node-task-id"
              className="shrink-0 font-mono text-[9px] text-muted-foreground/80 px-1 py-0.5 rounded bg-muted/50"
              title={node.taskId}
            >
              {node.taskId.slice(0, 7)}
            </span>
          )}
        </div>
      </div>

      <div className="mt-1 flex items-center justify-between gap-1 text-[11px]">
        <span className={`shrink-0 font-medium ${appearance.accent}`} data-testid="dag-node-state-label">
          {appearance.label}
        </span>
        <span
          className="truncate font-mono text-[10px] text-muted-foreground"
          title={routeText}
        >
          {routeText}
        </span>
        {blockedCount > 1 ? (
          <span
            className="shrink-0 inline-flex items-center rounded-full border border-amber-500/40 bg-amber-500/15 px-1.5 py-0.5 text-[10px] font-medium text-amber-600"
            data-testid="dag-bottleneck-badge"
          >
            blocks {blockedCount}
          </span>
        ) : node.error ? (
          <span
            className="shrink-0 inline-flex items-center rounded border border-rose-500/40 bg-rose-500/15 px-1 py-0.5 text-[9px] font-medium text-rose-500"
            title={userFacingError(node.error, { lead: tr("This step failed.", "이 단계에 실패했습니다.") })}
          >
            error
          </span>
        ) : durationText ? (
          <span className="shrink-0 font-mono text-[10px] text-muted-foreground/70">
            {durationText}
          </span>
        ) : null}
      </div>
    </div>
  );
}
