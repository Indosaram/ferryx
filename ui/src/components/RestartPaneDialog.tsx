import { useEffect, useRef, type KeyboardEvent as ReactKeyboardEvent } from "react";
import { useModalDialog } from "./useModalDialog";

type RestartPaneDialogProps = {
  agentName: string;
  onCancel: () => void;
  /** Restart the pane as the same agent, continuing its provider session. */
  onResume: () => void;
  /** Restart the pane as a plain shell; the agent identity is dropped. */
  onFreshShell: () => void;
  /** False when the provider session cannot be continued; only a plain shell is offered. */
  canResume: boolean;
};

const BUTTON_FOCUS_RING =
  "focus:outline-none focus:ring-2 focus:ring-ring focus:ring-offset-2 focus:ring-offset-popover";

/**
 * Two-step choice for restarting an agent pane. A restart replaces the process, so resuming the
 * provider session and dropping the agent are different outcomes and the user picks explicitly.
 */
export function RestartPaneDialog({ agentName, onCancel, onResume, onFreshShell, canResume }: RestartPaneDialogProps) {
  const { dialogRef } = useModalDialog({ onEscape: onCancel });
  const resumeRef = useRef<HTMLButtonElement>(null);
  const shellRef = useRef<HTMLButtonElement>(null);
  const cancelRef = useRef<HTMLButtonElement>(null);

  useEffect(() => {
    const target = canResume ? resumeRef.current : shellRef.current;
    target?.focus({ preventScroll: true });
  }, [canResume]);

  const handleKeyDown = (event: ReactKeyboardEvent<HTMLDivElement>) => {
    if (event.defaultPrevented || event.nativeEvent.isComposing || event.keyCode === 229) return;
    if (event.altKey || event.ctrlKey || event.metaKey) return;
    const buttons = [resumeRef.current, shellRef.current, cancelRef.current].filter(
      (button): button is HTMLButtonElement => button !== null,
    );
    if (buttons.length === 0) return;
    const currentIndex = buttons.findIndex((button) => button === document.activeElement);

    if ((!event.shiftKey && (event.key === "ArrowDown" || event.key === "ArrowRight")) || (event.key === "Tab" && !event.shiftKey)) {
      event.preventDefault();
      event.stopPropagation();
      const nextIndex = currentIndex >= 0 ? (currentIndex + 1) % buttons.length : 0;
      buttons[nextIndex]?.focus({ preventScroll: true });
      return;
    }
    if ((!event.shiftKey && (event.key === "ArrowUp" || event.key === "ArrowLeft")) || (event.key === "Tab" && event.shiftKey)) {
      event.preventDefault();
      event.stopPropagation();
      const prevIndex = currentIndex >= 0 ? (currentIndex - 1 + buttons.length) % buttons.length : buttons.length - 1;
      buttons[prevIndex]?.focus({ preventScroll: true });
      return;
    }
    if (!event.shiftKey && event.key === "Home") {
      event.preventDefault();
      event.stopPropagation();
      buttons[0]?.focus({ preventScroll: true });
      return;
    }
    if (!event.shiftKey && event.key === "End") {
      event.preventDefault();
      event.stopPropagation();
      buttons[buttons.length - 1]?.focus({ preventScroll: true });
      return;
    }
    if (event.key === "Enter" && !event.shiftKey) {
      event.preventDefault();
      event.stopPropagation();
      if (event.repeat) return;
      const target = currentIndex >= 0 ? buttons[currentIndex] : buttons[0];
      target?.click();
    }
  };

  return (
    <div className="fixed inset-0 z-50 flex items-center justify-center bg-black/60 p-4 backdrop-blur-sm" onMouseDown={onCancel}>
      <div
        ref={dialogRef}
        role="dialog"
        aria-modal="true"
        aria-label="Restart pane"
        className="w-full max-w-md animate-enter overflow-hidden rounded-xl border border-border bg-popover shadow-elevation-4"
        onMouseDown={(event) => event.stopPropagation()}
        onKeyDown={handleKeyDown}
      >
        <header className="border-b border-border px-4 py-3 text-sm font-semibold text-foreground">Restart pane</header>
        <div className="selectable space-y-4 p-4 text-xs">
          <p className="text-muted-foreground">
            This pane is running {agentName}. Restarting replaces the process in place; choose whether the agent
            session continues.
          </p>
          {canResume ? null : (
            <p className="rounded-md border border-amber-500/40 bg-amber-500/10 px-3 py-2 text-amber-600 dark:text-amber-400" data-testid="restart-pane-drop-notice">
              Restarting as a plain shell ends this {agentName} session and drops the pane&apos;s agent
              identity. The conversation cannot be brought back from this pane.
            </p>
          )}
          <div className="flex flex-col gap-2">
            {canResume ? (
              <button
                ref={resumeRef}
                type="button"
                data-testid="restart-pane-resume"
                onClick={onResume}
                className={`rounded-md bg-primary px-3 py-2 font-semibold text-primary-foreground hover:bg-primary/90 ${BUTTON_FOCUS_RING}`}
              >
                Restart &amp; resume {agentName}
              </button>
            ) : null}
            <button
              ref={shellRef}
              type="button"
              data-testid="restart-pane-shell"
              onClick={onFreshShell}
              className={`rounded-md border border-border px-3 py-2 text-foreground hover:bg-accent ${BUTTON_FOCUS_RING}`}
            >
              {canResume ? "Restart as plain shell" : "End session and restart as plain shell"}
            </button>
          </div>
          <div className="flex justify-end">
            <button
              ref={cancelRef}
              type="button"
              onClick={onCancel}
              className={`rounded-md px-3 py-2 text-muted-foreground hover:bg-accent hover:text-foreground ${BUTTON_FOCUS_RING}`}
            >
              Cancel
            </button>
          </div>
        </div>
      </div>
    </div>
  );
}
