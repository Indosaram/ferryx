import { AlertCircle, CheckCircle2, Clock, Loader2, RotateCw } from "lucide-react";

import { cn } from "../../lib/cn";
import { plainError, type PlainError } from "../../lib/userFacingError";
import { tr } from "../../mail/app/i18n/language";
import { Button } from "../ui/button";
import { ErrorNote } from "../ui/ErrorNote";
import type { CronRun } from "./cronClient";

export interface CronRunHistoryProps {
  readonly jobId: string | null;
  readonly jobLabel?: string;
  readonly runs: readonly CronRun[];
  readonly loading: boolean;
  readonly error: PlainError | string | null;
  readonly onRefresh?: () => void;
}

function formatRunTimestamp(value: string | null): string {
  if (!value) return "—";
  const parsed = new Date(value);
  if (Number.isNaN(parsed.getTime())) return value;
  return parsed.toLocaleString("en-US", {
    month: "short",
    day: "numeric",
    hour: "2-digit",
    minute: "2-digit",
    second: "2-digit",
  });
}

function runStatusTone(status: string): { textClass: string; icon: "ok" | "fail" | "running" | "idle" } {
  const normalized = status.trim().toLowerCase();
  if (normalized === "ok" || normalized === "succeeded" || normalized === "success" || normalized === "completed") {
    return { textClass: "text-status-success", icon: "ok" };
  }
  if (normalized === "failed" || normalized === "error" || normalized === "timed_out") {
    return { textClass: "text-destructive", icon: "fail" };
  }
  if (normalized === "running" || normalized === "in_progress" || normalized === "pending") {
    return { textClass: "text-status-working", icon: "running" };
  }
  return { textClass: "text-muted-foreground", icon: "idle" };
}

export function CronRunHistory({
  jobId,
  jobLabel,
  runs,
  loading,
  error,
  onRefresh,
}: CronRunHistoryProps) {
  return (
    <section
      aria-label="Run history"
      data-testid="cron-run-history"
      className="flex flex-col gap-2.5 rounded-xl border border-border bg-card p-3.5"
    >
      <div className="flex items-center justify-between gap-2">
        <div className="min-w-0">
          <h3 className="text-[13px] font-semibold text-foreground">Run history</h3>
          <p className="truncate text-xs text-muted-foreground">
            {jobId ? `Showing runs for ${jobLabel ?? jobId}` : "Showing recent runs across all jobs"}
          </p>
        </div>
        {onRefresh ? (
          <Button
            type="button"
            size="sm"
            variant="ghost"
            disabled={loading}
            aria-label="Refresh run history"
            onClick={onRefresh}
            className="h-7 px-2 text-[11px]"
          >
            <RotateCw
              aria-hidden
              className={cn("size-3.5", loading && "animate-spin motion-reduce:animate-none")}
            />
            Refresh
          </Button>
        ) : null}
      </div>

      {error ? <ErrorNote error={error} /> : null}

      {loading && runs.length === 0 ? (
        <div role="status" className="flex items-center gap-2 py-3 text-xs text-muted-foreground">
          <Loader2 aria-hidden className="size-3.5 animate-spin motion-reduce:animate-none" />
          Loading run history…
        </div>
      ) : runs.length === 0 ? (
        <p className="py-2 text-xs text-muted-foreground">No runs recorded yet.</p>
      ) : (
        <ul className="divide-y divide-border/40 border-t border-border/40">
          {runs.map((run) => {
            const tone = runStatusTone(run.status);
            return (
              <li
                key={run.id}
                data-testid="cron-run-entry"
                className="flex flex-col gap-1 py-2.5 first:pt-2 last:pb-0"
              >
                <div className="flex flex-wrap items-center justify-between gap-2">
                  <span className={cn("inline-flex items-center gap-1.5 text-xs font-medium", tone.textClass)}>
                    {tone.icon === "ok" ? (
                      <CheckCircle2 aria-hidden className="size-3.5" />
                    ) : tone.icon === "fail" ? (
                      <AlertCircle aria-hidden className="size-3.5" />
                    ) : tone.icon === "running" ? (
                      <Loader2 aria-hidden className="size-3.5 animate-spin motion-reduce:animate-none" />
                    ) : (
                      <Clock aria-hidden className="size-3.5" />
                    )}
                    {run.status}
                  </span>
                  <span className="font-mono text-[11px] text-muted-foreground">{run.job_id}</span>
                </div>
                <div className="flex flex-wrap items-center gap-x-3 gap-y-0.5 text-[11px] text-muted-foreground">
                  <span>Started: {formatRunTimestamp(run.started_at)}</span>
                  {run.completed_at ? (
                    <span>Completed: {formatRunTimestamp(run.completed_at)}</span>
                  ) : null}
                </div>
                {run.error ? (
                  <ErrorNote error={plainError(run.error, tr("This run failed.", "이 실행에 실패했습니다."))} />
                ) : null}
              </li>
            );
          })}
        </ul>
      )}
    </section>
  );
}
