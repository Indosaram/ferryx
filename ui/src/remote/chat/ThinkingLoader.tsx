import React, { useEffect, useState } from "react";
import { cn } from "../../lib/cn";
import { formatDurationCompact, useLiveStopwatch } from "./useLiveStopwatch";

const RAY_ANGLES = [0, 45, 90, 135, 180, 225, 270, 315] as const;

/** Default look-delay before revealing the shimmer loader so sub-700ms replies avoid flicker. */
export const DEFAULT_THINKING_DELAY_MS = 700;

/**
 * The transcript's compact working mark: eight rays, brightest at the head, stepping one ray per
 * eighth of a turn (affectUI's loader grammar). Reduced motion keeps it still.
 */
export const ThinkingRays: React.FC<{ className?: string }> = ({ className }) => (
  <svg
    data-slot="thinking-rays"
    aria-hidden="true"
    viewBox="0 0 16 16"
    className={cn("size-3.5 shrink-0 animate-[spin_0.9s_steps(8)_infinite] motion-reduce:animate-none", className)}
  >
    {RAY_ANGLES.map((angle, index) => (
      <line
        key={angle}
        x1="8"
        y1="1.5"
        x2="8"
        y2="4.5"
        stroke="currentColor"
        strokeWidth="1.6"
        strokeLinecap="round"
        opacity={0.2 + (0.8 * index) / (RAY_ANGLES.length - 1)}
        transform={`rotate(${angle} 8 8)`}
      />
    ))}
  </svg>
);

function remainingDelay(delayMs: number, startedAt: number | null): number {
  if (delayMs <= 0) return 0;
  if (startedAt === null) return delayMs;
  const alreadyElapsed = Math.max(0, Date.now() - startedAt);
  return Math.max(0, delayMs - alreadyElapsed);
}

/** Rays, a pulsing phase label and the time the agent has been at it. */
export const ThinkingLoader: React.FC<{
  label: string;
  /** When the work began; absent draws no clock. */
  startedAt?: number | null;
  /** Delay in ms before visually revealing the shimmer (default 700; 0 shows immediately). */
  delayMs?: number;
  /** Stands in for the rays, such as the agent's logo. */
  mark?: React.ReactNode;
  className?: string;
}> = ({ label, startedAt = null, delayMs = DEFAULT_THINKING_DELAY_MS, mark, className }) => {
  const elapsed = useLiveStopwatch(startedAt, true);
  const [revealed, setRevealed] = useState(() => remainingDelay(delayMs, startedAt) === 0);

  useEffect(() => {
    const wait = remainingDelay(delayMs, startedAt);
    if (wait <= 0) {
      setRevealed(true);
      return;
    }
    setRevealed(false);
    const timer = window.setTimeout(() => setRevealed(true), wait);
    return () => window.clearTimeout(timer);
  }, [delayMs, startedAt]);

  return (
    <span
      data-testid="thinking-loader"
      data-shimmer-delayed={revealed ? "false" : "true"}
      className={cn(
        "inline-flex items-center gap-2",
        delayMs > 0 ? (revealed ? "shimmer-delay-visible" : "shimmer-delay-pending") : undefined,
        className,
      )}
    >
      {mark ?? <ThinkingRays />}
      <span className="work-shimmer-text whitespace-nowrap">{label}</span>
      {elapsed !== null && (
        <span data-testid="thinking-loader-elapsed" className="font-mono text-xs tabular-nums text-chat-foreground-tertiary">
          {formatDurationCompact(elapsed, true)}
        </span>
      )}
    </span>
  );
};
