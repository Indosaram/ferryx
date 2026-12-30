// One pane of the supervisor's work shown on its own, over the supervisor screen. The supervisor's
// panes are in no tab or layout (the daemon leaves them out of every listing a person reads), so
// "Open terminal" attaches a view here; closing it detaches the view and the process runs on.
import { useEffect, useState, useSyncExternalStore } from "react";
import { X } from "lucide-react";

import { isNativeRendererUnavailable, subscribeNativeRendererAvailability } from "../../lib/nativeTerminalLifecycle";
import { NativeTerminalVisibilityProvider } from "../../lib/nativeTerminalVisibility";
import { describeTerminal } from "../../lib/tauri";
import type { TerminalSession } from "../../lib/types";
import { resolveMailLanguage } from "../../mail/app/i18n/language";
import { CompatibilityTerminal } from "../CompatibilityTerminal";
import { NativeTerminalPane } from "../NativeTerminalPane";

const COPY = {
  en: { title: "Supervisor terminal", close: "Close terminal", gone: "This terminal is not running." },
  ko: { title: "수퍼바이저 터미널", close: "터미널 닫기", gone: "이 터미널은 실행 중이 아닙니다." },
} as const;

/** The daemon identity a native attach is bound to; the surface host refuses any other epoch. */
export type SupervisorPaneIdentity = { readonly daemonEpoch: string; readonly incarnation: string | null };

/**
 * The view's own pane identity: never a layout session, so no store, tab or save sees it. No
 * workspace owns it: the native pane then resolves its host as this computer and links as local
 * paths, and with `outsideLayout` its binding is never written into a saved workspace.
 */
export function supervisorTerminalSession(backendSessionId: string, identity: SupervisorPaneIdentity): TerminalSession {
  return {
    id: `supervisor-view:${backendSessionId}`,
    cwd: "",
    workspaceId: "",
    worktree: null,
    backendSessionId,
    daemonEpoch: identity.daemonEpoch,
    incarnation: identity.incarnation,
    lifecycle: "running",
  };
}

export function SupervisorTerminalView({ backendSessionId, onClose }: {
  readonly backendSessionId: string;
  readonly onClose: () => void;
}) {
  const copy = COPY[resolveMailLanguage()];
  const nativeUnavailable = useSyncExternalStore(subscribeNativeRendererAvailability, isNativeRendererUnavailable);
  // Read once per pane: a native attach carries the daemon epoch and incarnation it serves.
  const [session, setSession] = useState<TerminalSession | "gone" | null>(null);
  useEffect(() => {
    let current = true;
    setSession(null);
    describeTerminal(backendSessionId)
      .then((described) => {
        if (!current) return;
        setSession(described?.running && described.daemonEpoch
          ? supervisorTerminalSession(backendSessionId, { daemonEpoch: described.daemonEpoch, incarnation: described.incarnation ?? null })
          : "gone");
      })
      .catch(() => {
        if (current) setSession("gone");
      });
    return () => {
      current = false;
    };
  }, [backendSessionId]);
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
          ) : session === "gone" ? (
            <p data-testid="supervisor-terminal-gone" className="p-4 text-sm text-muted-foreground">{copy.gone}</p>
          ) : session ? (
            <NativeTerminalPane sessionId={session.id} session={session} active outsideLayout />
          ) : null}
        </NativeTerminalVisibilityProvider>
      </div>
    </section>
  );
}
