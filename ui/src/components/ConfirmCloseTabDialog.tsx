import { useEffect, useRef, type KeyboardEvent as ReactKeyboardEvent } from "react";
import { inUseElsewhereCopy } from "../lib/recoveryReasonCopy";
import { useModalDialog } from "./useModalDialog";

type ConfirmCloseKind = "pane" | "tab" | "batch";

type ConfirmCloseTabDialogProps = {
  tabLabel: string;
  kind?: ConfirmCloseKind;
  /** Tabs the close would remove; only meaningful for a batch close. */
  tabCount?: number;
  activeAgentCount?: number;
  /** Live backend sessions (shells or agents) the close would destroy. */
  liveSessionCount?: number;
  onCancel: () => void;
  onConfirm: () => void;
};

const BUTTON_FOCUS_RING =
  "focus:outline-none focus:ring-2 focus:ring-ring focus:ring-offset-2 focus:ring-offset-popover";

function titleFor(kind: ConfirmCloseKind): string {
  if (kind === "pane") return "Close pane";
  return kind === "batch" ? "Close tabs" : "Close tab";
}

/** What a confirmed action ends besides the panes themselves; `outcome` says so when it is not certain. */
export function TerminationNotice({ liveSessionCount, activeAgentCount, elsewhereCount = 0, outcome = "will be terminated." }: {
  liveSessionCount: number;
  /** How many of the sessions another device is known to control. */
  elsewhereCount?: number;
  activeAgentCount: number;
  outcome?: string;
}) {
  const elsewhere = inUseElsewhereCopy(liveSessionCount, elsewhereCount);
  return (
    <>
      {liveSessionCount > 0 ? (
        <p className="text-muted-foreground">
          {liveSessionCount === 1 ? "1 running session" : `${liveSessionCount} running sessions`} {outcome}{elsewhere ? ` ${elsewhere}` : null}
        </p>
      ) : null}
      {activeAgentCount > 0 ? (
        <p className="text-muted-foreground">
          {activeAgentCount === 1 ? "1 running agent" : `${activeAgentCount} running agents`} {outcome}
        </p>
      ) : null}
    </>
  );
}

export function ConfirmCloseTabDialog({
  tabLabel,
  kind = "tab",
  tabCount = 0,
  activeAgentCount = 0,
  liveSessionCount = 0,
  onCancel,
  onConfirm,
}: ConfirmCloseTabDialogProps) {
  const title = titleFor(kind);
  const { dialogRef } = useModalDialog({ onEscape: onCancel });
  const cancelRef = useRef<HTMLButtonElement>(null);
  const confirmRef = useRef<HTMLButtonElement>(null);

  useEffect(() => {
    confirmRef.current?.focus({ preventScroll: true });
  }, []);

  const handleKeyDown = (event: ReactKeyboardEvent<HTMLDivElement>) => {
    if (event.defaultPrevented || event.nativeEvent.isComposing || event.keyCode === 229) return;
    if (event.altKey || event.ctrlKey || event.metaKey) return;
    const buttons = [cancelRef.current, confirmRef.current].filter(
      (button): button is HTMLButtonElement => button !== null,
    );
    if (buttons.length === 0) return;
    const currentIndex = buttons.findIndex((button) => button === document.activeElement);

    if ((!event.shiftKey && (event.key === "ArrowRight" || event.key === "ArrowDown")) || (event.key === "Tab" && !event.shiftKey)) {
      event.preventDefault();
      event.stopPropagation();
      const nextIndex = currentIndex >= 0 ? (currentIndex + 1) % buttons.length : buttons.length - 1;
      buttons[nextIndex]?.focus({ preventScroll: true });
      return;
    }
    if ((!event.shiftKey && (event.key === "ArrowLeft" || event.key === "ArrowUp")) || (event.key === "Tab" && event.shiftKey)) {
      event.preventDefault();
      event.stopPropagation();
      const prevIndex = currentIndex >= 0 ? (currentIndex - 1 + buttons.length) % buttons.length : 0;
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
      const target = currentIndex >= 0 ? buttons[currentIndex] : confirmRef.current;
      target?.click();
    }
  };

  const subject = kind === "batch"
    ? `${tabCount === 1 ? "1 tab" : `${tabCount} tabs`} next to “${tabLabel}”`
    : `${kind === "pane" ? "pane in " : ""}“${tabLabel}”`;

  return (
    <div className="fixed inset-0 z-50 flex items-center justify-center bg-black/60 p-4 backdrop-blur-sm" onMouseDown={onCancel}>
      <div
        ref={dialogRef}
        role="dialog"
        aria-modal="true"
        aria-label={title}
        className="w-full max-w-md animate-enter overflow-hidden rounded-xl border border-border bg-popover shadow-elevation-4"
        onMouseDown={(event) => event.stopPropagation()}
        onKeyDown={handleKeyDown}
      >
        <header className="border-b border-border px-4 py-3 text-sm font-semibold text-foreground">{title}</header>
        <div className="selectable space-y-4 p-4 text-xs">
          <p className="text-muted-foreground">Close {subject}? Its terminal or browser session will be released.</p>
          <TerminationNotice liveSessionCount={liveSessionCount} activeAgentCount={activeAgentCount} />
          <div className="flex justify-end gap-2">
            <button
              ref={cancelRef}
              type="button"
              onClick={onCancel}
              className={`rounded-md px-3 py-2 text-muted-foreground hover:bg-accent hover:text-foreground ${BUTTON_FOCUS_RING}`}
            >
              Cancel
            </button>
            <button
              ref={confirmRef}
              type="button"
              onClick={onConfirm}
              className={`rounded-md bg-destructive px-3 py-2 font-semibold text-destructive-foreground ${BUTTON_FOCUS_RING}`}
            >
              {title}
            </button>
          </div>
        </div>
      </div>
    </div>
  );
}
