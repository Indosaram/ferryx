import React from "react";
import { cn } from "../../lib/cn";
import { formatDurationCompact, useLiveStopwatch } from "./useLiveStopwatch";

const RAY_ANGLES = [0, 45, 90, 135, 180, 225, 270, 315] as const;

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

/** Rays, a pulsing phase label and the time the agent has been at it. */
export const ThinkingLoader: React.FC<{
  label: string;
  /** When the work began; absent draws no clock. */
  startedAt?: number | null;
  className?: string;
}> = ({ label, startedAt = null, className }) => {
  const elapsed = useLiveStopwatch(startedAt, true);
  return (
    <span data-testid="thinking-loader" className={cn("inline-flex items-center gap-2", className)}>
      <ThinkingRays />
      <span className="work-shimmer-text whitespace-nowrap">{label}</span>
      {elapsed !== null && (
        <span data-testid="thinking-loader-elapsed" className="font-mono text-xs tabular-nums text-chat-foreground-tertiary">
          {formatDurationCompact(elapsed, true)}
        </span>
      )}
    </span>
  );
};
