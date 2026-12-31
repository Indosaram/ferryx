// The one frame of the desktop supervisor view: a session column on the left and a pane under a
// 40px header on the right. Every state (loading, turned off, reconnecting, automations, chat) is
// drawn inside it, so a change of state changes what a region holds and never where it is.
import type { ReactNode } from "react";

import { cn } from "../../lib/cn";
import { SUPERVISOR_COPY } from "./copy";
import { SupervisorAvatar } from "./SupervisorAvatar";

/** The left column. */
export function SupervisorColumn({ insetPx = 0, header, children }: {
  /** Room left of the header for the window controls. */
  readonly insetPx?: number;
  readonly header?: ReactNode;
  readonly children?: ReactNode;
}) {
  return (
    <aside data-testid="supervisor-column" className="flex w-[232px] shrink-0 flex-col gap-2 border-r border-chat-border bg-worktree-sidebar px-2 pb-3">
      <div data-tauri-drag-region="true" className="shrink-0 pt-2.5" style={{ paddingLeft: insetPx + "px" }}>
        {header}
      </div>
      {children}
    </aside>
  );
}

/** The right side while it shows something other than a chat; the chat draws the same header itself. */
export function SupervisorPane({ title, actions, notes, children }: {
  readonly title: string;
  readonly actions?: ReactNode;
  /** Notes under the header. */
  readonly notes?: ReactNode;
  readonly children: ReactNode;
}) {
  return (
    <div data-testid="supervisor-pane" className="flex min-h-0 min-w-0 flex-1 flex-col bg-chat-screen">
      <header className="flex h-10 shrink-0 select-none items-center justify-between gap-2 border-b border-chat-border px-3">
        <h2 className="min-w-10 flex-1 truncate text-sm font-medium tracking-tight text-chat-foreground">{title}</h2>
        <div className="flex min-w-0 items-center gap-1.5">{actions}</div>
      </header>
      {notes}
      {children}
    </div>
  );
}

/** Whose supervisor this is, at the top of the column. The switcher takes its own line when it does not fit. */
export function SupervisorIdentity({ supervisorId, switcher, connection }: {
  readonly supervisorId: string;
  readonly switcher?: ReactNode;
  /** Omitted while nothing is known about the connection. */
  readonly connection?: { readonly state: "live" | "reconnecting"; readonly label: string; readonly title?: string; readonly muted: boolean };
}) {
  return (
    <div data-testid="supervisor-status-line" className="flex flex-col gap-1 pb-1">
      <div className="relative flex min-h-8 flex-wrap items-center gap-x-2 gap-y-1 pr-4">
        <SupervisorAvatar supervisorId={supervisorId} size={24} className="size-6 rounded-lg" />
        <h1 className="text-sm font-semibold text-foreground">{SUPERVISOR_COPY.title}</h1>
        {switcher ? <div className="flex min-w-0 max-w-full">{switcher}</div> : null}
        {connection ? (
          <span
            data-testid="supervisor-connection"
            data-state={connection.state}
            role="img"
            aria-label={connection.label}
            title={connection.title}
            className={cn("absolute right-0 top-3 size-2 rounded-full", connection.muted ? "bg-muted-foreground" : "bg-status-success")}
          />
        ) : null}
      </div>
    </div>
  );
}
