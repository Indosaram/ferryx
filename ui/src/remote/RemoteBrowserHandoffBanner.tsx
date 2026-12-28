import React from "react";
import type { BrowserHandoffRecord } from "./browserHandoff";

export interface RemoteBrowserHandoffBannerProps {
  handoffs: readonly BrowserHandoffRecord[];
  busyBrowserId?: string | null;
  errorMessage?: string | null;
  onTakeOver: (browserId: string) => void;
  onDone: (browserId: string) => void | Promise<void>;
  onCancel: (browserId: string) => void | Promise<void>;
}

/**
 * Mobile-first Browser Handoff Banner with parity to desktop `MahoAgentControl.tsx`.
 *
 * Displays pending agent help requests (reason, tab title/URL) with >=44px touch targets for:
 * - "Take over" (focuses the remote browser tab for direct interaction)
 * - "Done — hand back to agent" (completes handoff and resumes agent control)
 * - "Cancel" (revokes agent lease: agentControlled = false)
 */
export const RemoteBrowserHandoffBanner: React.FC<RemoteBrowserHandoffBannerProps> = ({
  handoffs,
  busyBrowserId = null,
  errorMessage = null,
  onTakeOver,
  onDone,
  onCancel,
}) => {
  const pending = handoffs.filter((item) => item.status === "pending");
  if (pending.length === 0) return null;

  return (
    <section
      aria-label="Browser handoff requested"
      data-testid="remote-browser-handoff-banner"
      className="flex shrink-0 flex-col gap-2 border-b border-amber-500/30 bg-amber-500/10 px-3 py-2.5 text-sm text-chat-foreground"
    >
      {pending.map((item) => {
        const isBusy = busyBrowserId === item.browserId;
        const tabLabel = item.title?.trim() || item.url?.trim() || item.browserId;
        const tabUrl = item.url?.trim();
        return (
          <div
            key={item.requestId || item.browserId}
            data-testid={`browser-handoff-card-${item.browserId}`}
            className="flex flex-col gap-2 rounded-lg border border-amber-500/35 bg-chat-surface/90 p-3 shadow-sm"
          >
            <div className="flex flex-col gap-0.5">
              <div className="flex items-center justify-between gap-2">
                <span className="text-xs font-semibold uppercase tracking-wide text-amber-400">
                  Browser handoff needed
                </span>
                <span className="truncate text-xs text-chat-foreground-secondary">
                  {tabLabel}
                </span>
              </div>
              <p className="text-sm font-medium text-chat-foreground">
                {item.reason?.trim() || "Agent requested human assistance in the browser."}
              </p>
              {tabUrl && tabUrl !== tabLabel && (
                <p className="truncate text-xs text-chat-foreground-secondary" title={tabUrl}>
                  {tabUrl}
                </p>
              )}
            </div>

            {errorMessage && (
              <p role="alert" className="text-xs text-red-400">
                {errorMessage}
              </p>
            )}

            <div className="flex flex-wrap items-center gap-2">
              <button
                type="button"
                disabled={isBusy}
                onClick={() => onTakeOver(item.browserId)}
                className="min-h-[44px] flex-1 rounded-lg bg-amber-500 px-3 py-2 text-xs font-semibold text-neutral-950 transition-colors hover:bg-amber-400 disabled:opacity-50"
              >
                Take over
              </button>
              <button
                type="button"
                disabled={isBusy}
                onClick={() => void onDone(item.browserId)}
                className="min-h-[44px] flex-1 rounded-lg border border-emerald-500/40 bg-emerald-500/15 px-3 py-2 text-xs font-semibold text-emerald-200 transition-colors hover:bg-emerald-500/25 disabled:opacity-50"
              >
                Done — hand back to agent
              </button>
              <button
                type="button"
                disabled={isBusy}
                onClick={() => void onCancel(item.browserId)}
                className="min-h-[44px] rounded-lg border border-chat-border bg-chat-surface-raised px-3 py-2 text-xs font-medium text-chat-foreground-secondary transition-colors hover:bg-chat-surface-hover hover:text-chat-foreground disabled:opacity-50"
              >
                Cancel
              </button>
            </div>
          </div>
        );
      })}
    </section>
  );
};
