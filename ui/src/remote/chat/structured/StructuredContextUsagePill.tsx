import React from "react";
import { cn } from "../../../lib/cn";
import { formatTokenCount } from "../../../components/dag/dagViewUtils";
import type { StructuredUsageTotal } from "../../../lib/structuredChatTypes";

const RING_RADIUS = 5.25;
const RING_LENGTH = 2 * Math.PI * RING_RADIUS;

/**
 * How full the agent's context window is, from the newest usage the provider reported: a small
 * ring and a percentage in the chat header. Without a reported window there is nothing honest
 * to show, so nothing is drawn.
 */
export const StructuredContextUsagePill: React.FC<{ usage: StructuredUsageTotal | null }> = ({ usage }) => {
  const contextWindow = usage?.contextWindow ?? 0;
  if (usage === null || contextWindow <= 0) return null;
  const percent = Math.min(100, Math.round((usage.totalTokens / contextWindow) * 100));
  const tone = percent >= 95 ? "text-chat-danger" : percent >= 80 ? "text-status-warning" : "text-chat-foreground-secondary";
  const label = `Context ${formatTokenCount(usage.totalTokens)} of ${formatTokenCount(contextWindow)} tokens (${percent}%)`;
  return (
    <span
      data-testid="structured-context-usage"
      data-percent={percent}
      role="img"
      aria-label={label}
      title={label}
      className={cn(
        "inline-flex h-7 shrink-0 items-center gap-1.5 rounded-full border border-chat-border/70 px-2 font-mono text-[11.5px] tabular-nums",
        tone,
      )}
    >
      <svg aria-hidden="true" viewBox="0 0 14 14" className="size-3.5 -rotate-90">
        <circle cx="7" cy="7" r={RING_RADIUS} fill="none" stroke="currentColor" strokeOpacity="0.25" strokeWidth="1.75" />
        <circle
          cx="7"
          cy="7"
          r={RING_RADIUS}
          fill="none"
          stroke="currentColor"
          strokeWidth="1.75"
          strokeLinecap="round"
          strokeDasharray={`${(RING_LENGTH * percent) / 100} ${RING_LENGTH}`}
        />
      </svg>
      {percent}%
    </span>
  );
};
