import { ArrowRightLeft, Clock, PauseCircle, X } from "lucide-react";
import { useEffect, useState } from "react";

import { PROVIDER_LABEL } from "../lib/agentAccounts";
import { cn } from "../lib/cn";
import { usePageHidden } from "../lib/pageVisibility";
import {
  formatResetCountdown,
  resolveSessionAutoResumeEnabled,
  type UsageLimitPauseState,
} from "../lib/usageLimitAutoResume";
import { Button } from "./ui/button";
import { Switch } from "./ui/switch";

/** Fixed height (px) reserved above the native terminal surface while the pill is docked. */
export const USAGE_LIMIT_PILL_HEIGHT = 32;

export type UsageLimitPausePillProps = {
  readonly pause: UsageLimitPauseState;
  readonly globalAutoResumeEnabled: boolean;
  readonly onToggleSessionAutoResume: (enabled: boolean) => void;
  readonly onCancel: () => void;
  /** Top offset (px) when docked below another strip (e.g. search dock or unsaved notice). */
  readonly topOffset?: number;
  /** Clock provider for countdown formatting; injectable in tests. */
  readonly now?: () => number;
  readonly className?: string;
};

/**
 * Compact countdown/status pill shown when a pane is paused on a Claude or Codex usage limit.
 * Offers a one-click per-session auto-resume toggle and an immediate Cancel button.
 */
export function UsageLimitPausePill({
  pause,
  globalAutoResumeEnabled,
  onToggleSessionAutoResume,
  onCancel,
  topOffset = 0,
  now = Date.now,
  className,
}: UsageLimitPausePillProps) {
  const pageHidden = usePageHidden();
  const [nowMs, setNowMs] = useState(() => now());

  const effectiveEnabled = resolveSessionAutoResumeEnabled(pause, globalAutoResumeEnabled);
  const needsCountdownTick =
    !pageHidden &&
    pause.expectedResetAtMs !== null &&
    pause.phase !== "fallbackRecommended";

  useEffect(() => {
    setNowMs(now());
    if (!needsCountdownTick) return;
    const timer = window.setInterval(() => {
      setNowMs(now());
    }, 1000);
    return () => window.clearInterval(timer);
  }, [needsCountdownTick, now, pause.expectedResetAtMs]);

  const providerLabel = PROVIDER_LABEL[pause.provider];
  const countdown = formatResetCountdown(pause.expectedResetAtMs, nowMs);
  const isFallback =
    effectiveEnabled && pause.phase === "fallbackRecommended" && Boolean(pause.fallbackAccountId);

  const statusText = isFallback
    ? `Fallback ready: ${pause.fallbackAccountId}`
    : effectiveEnabled
      ? `Auto-resume · ${countdown}`
      : `Auto-resume off · ${countdown}`;

  return (
    <div
      role="status"
      aria-live="polite"
      data-testid="usage-limit-pause-pill"
      data-phase={pause.phase}
      data-provider={pause.provider}
      data-auto-resume={effectiveEnabled ? "on" : "off"}
      style={{ top: topOffset, height: USAGE_LIMIT_PILL_HEIGHT }}
      className={cn(
        "no-drag absolute inset-x-0 z-20 flex items-center gap-2 border-b border-border bg-card px-3 text-[12px] text-foreground",
        className,
      )}
    >
      <span className="inline-flex shrink-0 items-center gap-1.5 rounded-full bg-status-warning-container px-2 py-0.5 text-[11px] font-medium leading-none text-status-warning-on">
        {isFallback ? (
          <ArrowRightLeft className="size-3 shrink-0" aria-hidden="true" />
        ) : effectiveEnabled ? (
          <Clock className="size-3 shrink-0" aria-hidden="true" />
        ) : (
          <PauseCircle className="size-3 shrink-0" aria-hidden="true" />
        )}
        <span>{providerLabel} limit</span>
        {pause.accountId ? (
          <span className="font-mono text-[10px] opacity-85" data-testid="usage-limit-account">
            {pause.accountId}
          </span>
        ) : null}
      </span>

      <span
        data-testid="usage-limit-countdown"
        className="min-w-0 flex-1 truncate tabular-nums text-muted-foreground"
      >
        {statusText}
      </span>

      <label className="flex shrink-0 cursor-pointer select-none items-center gap-1.5 text-[11px] text-muted-foreground">
        <span>Auto-resume</span>
        <Switch
          aria-label="Auto-resume this session on limit reset"
          checked={effectiveEnabled}
          onCheckedChange={onToggleSessionAutoResume}
        />
      </label>

      <Button
        type="button"
        variant="ghost"
        size="sm"
        aria-label="Cancel usage-limit auto-resume"
        onClick={onCancel}
        className="h-6 shrink-0 gap-1 px-2 text-[11px] text-muted-foreground hover:text-foreground"
      >
        <X className="size-3" aria-hidden="true" />
        <span>Cancel</span>
      </Button>
    </div>
  );
}
