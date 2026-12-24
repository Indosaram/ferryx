// Lane 10 (plan goat-supervisor-lease-chat-ui rev 4): harness kind, model or CLI, executing
// machine, BYOK provider/env var status and duration. The props are frozen by task 1.
import { cn } from "../../lib/cn";
import type { HarnessKind, RuntimeStamp } from "../../lib/supervisorChatTypes";

export type RuntimeStampPillProps = {
  readonly stamp: RuntimeStamp;
  /** The assistant turn's run time; null while running or when unknown. */
  readonly durationMs?: number | null;
  /** One line for the phone's turn rows. */
  readonly compact?: boolean;
};

export const KIND_LABEL: Record<HarnessKind, string> = {
  mhc: "mhc",
  claude_code: "Claude Code",
  codex: "Codex",
  opencode: "OpenCode",
  cursor: "Cursor",
  acp: "ACP",
  custom: "Custom",
};

/** A duration in the shortest whole unit that still reads right (never a raw millisecond count). */
export function formatStampDuration(durationMs: number): string {
  if (!Number.isFinite(durationMs) || durationMs < 0) return "";
  if (durationMs < 1000) return `${Math.round(durationMs)} ms`;
  const seconds = durationMs / 1000;
  if (seconds < 60) return `${seconds < 10 ? seconds.toFixed(1) : Math.round(seconds)} s`;
  const minutes = seconds / 60;
  if (minutes < 60) return `${Math.round(minutes)} min`;
  const hours = minutes / 60;
  return `${hours < 10 ? hours.toFixed(1) : Math.round(hours)} h`;
}

/** How a stamp's BYOK credential is configured, by provider/env var name only (never a value). */
export function byokLabel(stamp: RuntimeStamp): string {
  const { provider, envVar, configured } = stamp.byok;
  const name = provider && envVar ? `${provider} · ${envVar}` : (provider ?? envVar ?? "");
  if (!name) return "No BYOK";
  return `BYOK ${name} · ${configured ? "configured" : "not configured"}`;
}

export function RuntimeStampPill({ stamp, durationMs, compact = false }: RuntimeStampPillProps) {
  const cli = stamp.cliVersion ? `${stamp.cliBinary} ${stamp.cliVersion}` : stamp.cliBinary;
  const runner = stamp.model ?? cli;
  const duration = durationMs === null || durationMs === undefined ? "" : formatStampDuration(durationMs);
  const parts = [KIND_LABEL[stamp.harnessKind], runner, stamp.hostId, byokLabel(stamp), duration].filter(Boolean);

  return (
    <div
      data-testid="runtime-stamp-pill"
      data-compact={compact ? "true" : "false"}
      title={parts.join(" · ")}
      className={cn(
        "flex min-w-0 items-center gap-1.5 text-chat-foreground-tertiary",
        compact ? "flex-nowrap overflow-hidden text-xs whitespace-nowrap" : "flex-wrap text-xs",
      )}
    >
      <span className={cn("shrink-0 font-medium text-chat-foreground-secondary", compact && "truncate")}>
        {KIND_LABEL[stamp.harnessKind]}
      </span>
      <span aria-hidden className="shrink-0">·</span>
      <span className={cn("min-w-0 font-mono", compact ? "truncate" : "break-all")}>{runner}</span>
      <span aria-hidden className="shrink-0">·</span>
      <span className={cn("shrink-0", compact && "truncate")}>{stamp.hostId}</span>
      <span aria-hidden className="shrink-0">·</span>
      <span className={cn("shrink-0", compact && "truncate")}>{byokLabel(stamp)}</span>
      {duration ? (
        <>
          <span aria-hidden className="shrink-0">·</span>
          <span className="shrink-0 tabular-nums">{duration}</span>
        </>
      ) : null}
    </div>
  );
}
