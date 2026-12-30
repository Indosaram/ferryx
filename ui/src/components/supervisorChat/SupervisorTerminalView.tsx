// One pane of the supervisor's work shown on its own, over the supervisor screen. The supervisor's
// panes are in no tab or layout (the daemon leaves them out of every listing a person reads), so
// "Open terminal" attaches a view here; closing it detaches the view and the process runs on.
import { useMemo, useSyncExternalStore } from "react";
import { X } from "lucide-react";

import { isNativeRendererUnavailable, subscribeNativeRendererAvailability } from "../../lib/nativeTerminalLifecycle";
import { NativeTerminalVisibilityProvider } from "../../lib/nativeTerminalVisibility";
import type { TerminalSession } from "../../lib/types";
import { resolveMailLanguage } from "../../mail/app/i18n/language";
import { CompatibilityTerminal } from "../CompatibilityTerminal";
import { NativeTerminalPane } from "../NativeTerminalPane";

const COPY = {
  en: { title: "Supervisor terminal", close: "Close terminal" },
  ko: { title: "수퍼바이저 터미널", close: "터미널 닫기" },
} as const;

/** The view's own pane identity: never a layout session, so no store, tab or save sees it. */
export function supervisorTerminalSession(backendSessionId: string): TerminalSession {
  return {
    id: `supervisor-view:${backendSessionId}`,
    cwd: "",
    workspaceId: "",
    worktree: null,
    backendSessionId,
    lifecycle: "running",
  };
}

export function SupervisorTerminalView({ backendSessionId, onClose }: {
  readonly backendSessionId: string;
  readonly onClose: () => void;
}) {
  const copy = COPY[resolveMailLanguage()];
  const session = useMemo(() => supervisorTerminalSession(backendSessionId), [backendSessionId]);
  const nativeUnavailable = useSyncExternalStore(subscribeNativeRendererAvailability, isNativeRendererUnavailable);
  return (
    <section
      data-testid="supervisor-terminal-view"
      data-backend-session-id={backendSessionId}
      aria-label={copy.title}
      className="fixed inset-x-6 bottom-6 top-12 z-40 flex flex-col overflow-hidden rounded-lg border border-border bg-background shadow-xl"
    >
      <header className="flex h-9 shrink-0 items-center gap-2 border-b border-border px-3 text-xs text-muted-foreground">
        <span className="min-w-0 flex-1 truncate">{copy.title}</span>
        <button
          type="button"
          data-testid="supervisor-terminal-close"
          aria-label={copy.close}
          title={copy.close}
          onClick={onClose}
          className="rounded p-1 hover:bg-accent/60"
        >
          <X aria-hidden className="size-4" />
        </button>
      </header>
      <div className="relative min-h-0 flex-1">
        <NativeTerminalVisibilityProvider visible>
          {nativeUnavailable ? (
            <CompatibilityTerminal backendSessionId={backendSessionId} />
          ) : (
            <NativeTerminalPane sessionId={session.id} session={session} active />
          )}
        </NativeTerminalVisibilityProvider>
      </div>
    </section>
  );
}
