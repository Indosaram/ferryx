// The supervisor speaking in a chat feed, shared by the desktop workspace and the phone.
import type { ReactNode } from "react";

import { clockTime } from "../../lib/supervisorPanel/timeFormat";
import { SUPERVISOR_COPY } from "./copy";
import { SupervisorMark } from "./StatusLine";

/**
 * The supervisor speaking in the chat feed: its mark, name, what kind of message this is and
 * when, then the card. A compact event (an action line, a confirmation) sits under the name
 * column without its own header.
 */
export function SupervisorEvent({
  label,
  tone,
  atMs,
  compact = false,
  disabled = false,
  touch = false,
  children,
}: {
  label?: string;
  tone?: "warning";
  atMs?: number;
  compact?: boolean;
  /** A read-only view: the card's controls are shown but cannot act. */
  disabled?: boolean;
  /** Phone: the name sits above a full-width card instead of beside it. */
  touch?: boolean;
  children: ReactNode;
}) {
  const body = (
    <fieldset disabled={disabled} className="m-0 min-w-0 border-0 p-0">
      {children}
    </fieldset>
  );
  if (compact) return <div className={touch ? undefined : "pl-9"}>{body}</div>;
  if (touch) {
    return (
      <div className="flex min-w-0 flex-col gap-2">
        <div className="flex items-center gap-2 text-phone-label">
          <SupervisorMark className="size-5 rounded-md" />
          <span className="font-semibold text-chat-foreground">{SUPERVISOR_COPY.title}</span>
          {label ? <span className={tone === "warning" ? "font-medium text-status-warning" : "text-chat-foreground-secondary"}>{label}</span> : null}
          {atMs ? <span className="tabular-nums text-chat-foreground-secondary">{clockTime(atMs)}</span> : null}
        </div>
        {body}
      </div>
    );
  }
  return (
    <div className="flex min-w-0 gap-3">
      <SupervisorMark className="mt-0.5 size-6 rounded-lg" />
      <div className="flex min-w-0 flex-1 flex-col gap-1.5">
        <div className="flex items-center gap-2 text-xs">
          <span className="font-semibold text-chat-foreground">{SUPERVISOR_COPY.title}</span>
          {label ? <span className={tone === "warning" ? "font-medium text-status-warning" : "text-chat-foreground-secondary"}>{label}</span> : null}
          {atMs ? <span className="tabular-nums text-chat-foreground-secondary">{clockTime(atMs)}</span> : null}
        </div>
        {body}
      </div>
    </div>
  );
}
