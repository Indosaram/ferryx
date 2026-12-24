import { useState, type ReactNode } from "react";

import { cn } from "../lib/cn";
import { prefersReducedMotion } from "./useDragDismiss";
import "./remoteMotion.css";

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
