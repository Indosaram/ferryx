import { useEffect, useRef } from "react";
import { Clock, Pause, Play, Trash2, Zap } from "lucide-react";

import { copyTextToClipboard } from "../../lib/clipboard";
import { cn } from "../../lib/cn";
import { handleContextMenuKeyDown, openContextMenu, type NativeMenuEntry, type NativeMenuPoint } from "../../lib/contextMenu";
import { plainError, type PlainError } from "../../lib/userFacingError";
import { tr } from "../../mail/app/i18n/language";
import { Badge } from "../ui/badge";
import { Button } from "../ui/button";
import { ErrorNote } from "../ui/ErrorNote";
import type { CronJob } from "./cronClient";

export type CronJobBusyAction = "pause" | "resume" | "trigger" | "delete" | null;

export interface CronJobRowProps {
  readonly job: CronJob;
  readonly selected: boolean;
  readonly busyAction: CronJobBusyAction;
  readonly error: PlainError | string | null;
  readonly notice: string | null;
  readonly onSelect: (jobId: string) => void;
  readonly onPause: (jobId: string) => void;
  readonly onResume: (jobId: string) => void;
  readonly onTrigger: (jobId: string) => void;
  readonly onDelete: (jobId: string) => void;
}

function formatScheduleTimestamp(value: string | null): string {
  if (!value) return "Not scheduled";
  const parsed = new Date(value);
  if (Number.isNaN(parsed.getTime())) return value;
  return parsed.toLocaleString("en-US", {
    month: "short",
    day: "numeric",
    hour: "2-digit",
    minute: "2-digit",
  });
}

export function CronJobRow({
  job,
  selected,
  busyAction,
  error,
  notice,
  onSelect,
  onPause,
  onResume,
  onTrigger,
  onDelete,
}: CronJobRowProps) {
  const title =
    typeof job.payload?.preset_name === "string" && job.payload.preset_name.trim()
      ? job.payload.preset_name
      : job.id;
  const prompt = typeof job.payload?.prompt === "string" ? job.payload.prompt : null;
  const isBusy = busyAction !== null;
  const menuAbortRef = useRef<AbortController | null>(null);
  useEffect(() => () => menuAbortRef.current?.abort(), []);

  const openJobMenu = (position: NativeMenuPoint) => {
    menuAbortRef.current?.abort();
    const controller = new AbortController();
    menuAbortRef.current = controller;
    const items: NativeMenuEntry[] = [
      { kind: "item", id: "trigger", label: "Run Now", enabled: !isBusy && job.enabled },
      job.enabled
        ? { kind: "item", id: "pause", label: "Pause Job", enabled: !isBusy }
        : { kind: "item", id: "resume", label: "Resume Job", enabled: !isBusy },
      { kind: "separator" },
      { kind: "item", id: "copy-schedule", label: "Copy Schedule" },
      { kind: "item", id: "copy-id", label: "Copy Job ID" },
      { kind: "separator" },
      { kind: "item", id: "delete", label: "Delete Job", enabled: !isBusy, destructive: true },
    ];
    void openContextMenu(
      "cmd_native_popup_menu",
      items,
      position,
      (id) => {
        if (id === "trigger") onTrigger(job.id);
        else if (id === "pause") onPause(job.id);
        else if (id === "resume") onResume(job.id);
        else if (id === "copy-schedule") void copyTextToClipboard(job.expression);
        else if (id === "copy-id") void copyTextToClipboard(job.id);
        else if (id === "delete") onDelete(job.id);
      },
      { signal: controller.signal, ariaLabel: `Job actions for ${title}` },
    ).catch(() => undefined);
  };

  return (
    <article
      data-testid="cron-job-row"
      data-job-id={job.id}
      data-enabled={job.enabled ? "true" : "false"}
      onKeyDown={(event) => {
        handleContextMenuKeyDown(event, openJobMenu);
      }}
      onContextMenu={(event) => {
        event.preventDefault();
        event.stopPropagation();
        openJobMenu({ x: event.clientX, y: event.clientY });
      }}
      className={cn(
        "flex flex-col gap-2 rounded-xl border border-border bg-card p-3.5 transition-colors",
        selected && "bg-worktree-sidebar-accent",
      )}
    >
      <div className="flex flex-wrap items-start justify-between gap-2.5">
        <button
          type="button"
          aria-pressed={selected}
          onClick={() => onSelect(job.id)}
          className="min-w-0 flex-1 rounded-md text-left focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
        >
          <div className="flex flex-wrap items-center gap-2">
            <span className="truncate text-[13px] font-semibold text-foreground">
              {title}
            </span>
            <span
              className={cn(
                "inline-flex items-center gap-1 text-[11px] font-medium",
                job.enabled ? "text-status-success" : "text-status-warning",
              )}
            >
              <span
                aria-hidden
                className={cn(
                  "size-1.5 rounded-full",
                  job.enabled ? "bg-status-success" : "bg-status-warning",
                )}
              />
              {job.enabled ? "Active" : "Paused"}
            </span>
            {job.session_key ? (
              <Badge variant="outline" className="px-1.5 py-0 font-mono text-[10px] text-muted-foreground">
                {job.session_key}
              </Badge>
            ) : null}
          </div>

          <div className="mt-1 flex flex-wrap items-center gap-x-3 gap-y-1 text-xs text-muted-foreground">
            <span className="inline-flex items-center gap-1">
              <Clock aria-hidden className="size-3 shrink-0" />
              <code className="font-mono text-[11px] text-foreground">{job.expression}</code>
            </span>
            <span>
              Next run: {job.enabled ? formatScheduleTimestamp(job.next_run_at) : "Paused"}
            </span>
            {title !== job.id ? (
              <span className="font-mono text-[11px] text-muted-foreground">{job.id}</span>
            ) : null}
          </div>

          {prompt ? (
            <p className="mt-1.5 line-clamp-2 text-xs text-muted-foreground">{prompt}</p>
          ) : null}
        </button>

        <div className="flex shrink-0 flex-wrap items-center gap-1.5">
          {job.enabled ? (
            <Button
              type="button"
              size="sm"
              variant="secondary"
              disabled={isBusy}
              aria-label={`Pause ${title}`}
              onClick={() => onPause(job.id)}
              className="h-7 px-2.5 text-[11px]"
            >
              <Pause aria-hidden className="size-3" />
              {busyAction === "pause" ? "Pausing…" : "Pause"}
            </Button>
          ) : (
            <Button
              type="button"
              size="sm"
              variant="secondary"
              disabled={isBusy}
              aria-label={`Resume ${title}`}
              onClick={() => onResume(job.id)}
              className="h-7 px-2.5 text-[11px]"
            >
              <Play aria-hidden className="size-3" />
              {busyAction === "resume" ? "Resuming…" : "Resume"}
            </Button>
          )}

          <Button
            type="button"
            size="sm"
            variant="outline"
            disabled={isBusy || !job.enabled}
            aria-label={`Trigger ${title}`}
            onClick={() => onTrigger(job.id)}
            className="h-7 px-2.5 text-[11px]"
          >
            <Zap aria-hidden className="size-3" />
            {busyAction === "trigger" ? "Triggering…" : "Run now"}
          </Button>

          <Button
            type="button"
            size="sm"
            variant="ghost"
            disabled={isBusy}
            aria-label={`Delete ${title}`}
            onClick={() => onDelete(job.id)}
            className="h-7 px-2 text-[11px] text-muted-foreground hover:text-destructive"
          >
            <Trash2 aria-hidden className="size-3.5" />
          </Button>
        </div>
      </div>

      {job.error ? (
        <ErrorNote error={plainError(job.error, tr("The last run failed.", "마지막 실행에 실패했습니다."))} />
      ) : null}

      {notice ? (
        <p role="status" className="text-xs text-status-success">
          {notice}
        </p>
      ) : null}

      {error ? <ErrorNote error={error} /> : null}
    </article>
  );
}
