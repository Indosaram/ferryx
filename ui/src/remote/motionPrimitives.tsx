import { useState, type ReactNode } from "react";

import { cn } from "../lib/cn";
import { prefersReducedMotion } from "./useDragDismiss";
import "./remoteMotion.css";

/** Draw time of the success tick (remoteMotion.css `remote-check-draw`). */
export const SUCCESS_CHECK_DRAW_MS = 300;

/** A tick that strokes itself in once (transitions.dev success-check); static under reduced motion. */
export function SuccessCheck({ className }: { className?: string }) {
  return (
    <svg
      aria-hidden="true"
      viewBox="0 0 24 24"
      fill="none"
      stroke="currentColor"
      strokeWidth={2.6}
      strokeLinecap="round"
      strokeLinejoin="round"
      className={cn("remote-success-check", className)}
    >
      <path d="M5 12.5l4.5 4.5L19 7.5" pathLength={1} />
    </svg>
  );
}

/**
 * One slot whose content swaps with an opacity crossfade (transitions.dev thinking-states):
 * the new content fades in while the previous one fades out in the same grid cell. `swapKey`
 * names the content; a new key starts a swap. Under reduced motion the content changes at once.
 */
export function CrossfadeSlot({
  swapKey,
  children,
  className,
}: {
  swapKey: string;
  children: ReactNode;
  className?: string;
}) {
  const [shown, setShown] = useState<{ key: string; node: ReactNode }>({ key: swapKey, node: children });
  const [outgoing, setOutgoing] = useState<{ key: string; node: ReactNode } | null>(null);
  if (shown.key !== swapKey) {
    setShown({ key: swapKey, node: children });
    setOutgoing(prefersReducedMotion() ? null : shown);
  }

  return (
    <span className={cn("remote-swap", className)}>
      {outgoing && outgoing.key !== swapKey ? (
        <span
          key={`out-${outgoing.key}`}
          aria-hidden="true"
          className="remote-swap-out"
          onAnimationEnd={() => setOutgoing(null)}
        >
          {outgoing.node}
        </span>
      ) : null}
      <span key={`in-${swapKey}`} className={outgoing ? "remote-swap-in" : undefined}>
        {children}
      </span>
    </span>
  );
}
