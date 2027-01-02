import { useEffect, useRef, useState } from "react";
import { focusAppWebview, type BrowserDesignSnapshot, type DesignFeedbackTarget } from "../lib/browserTauri";
import type { PlainError } from "../lib/userFacingError";
import { ErrorNote } from "./ui/ErrorNote";

export interface BrowserDesignFeedbackPopoverProps {
  snapshot: BrowserDesignSnapshot;
  targets: DesignFeedbackTarget[];
  sending: boolean;
  error: PlainError | string | null;
  onSend: (request: { sessionId: string; workspaceId: string; memo: string }) => void;
  onCancel: () => void;
}

export function BrowserDesignFeedbackPopover({
  snapshot,
  targets,
  sending,
  error,
  onSend,
  onCancel,
}: BrowserDesignFeedbackPopoverProps) {
  const [memo, setMemo] = useState("");
  const [targetSessionId, setTargetSessionId] = useState(targets[0]?.sessionId ?? "");
  const memoRef = useRef<HTMLTextAreaElement>(null);
  const onCancelRef = useRef(onCancel);
  onCancelRef.current = onCancel;
  // The pick that opened the panel was a click in the page view, which keeps OS keyboard focus
  // (a Chromium engine window is another app's window on macOS): the note takes no typing until
  // the app webview takes the keyboard back. Escape cancels, as on the history popover.
  useEffect(() => {
    memoRef.current?.focus();
    let open = true;
    void focusAppWebview()
      .catch(() => undefined)
      .then(() => {
        if (open) memoRef.current?.focus();
      });
    const cancelOnEscape = (event: KeyboardEvent) => {
      if (event.key !== "Escape" || event.defaultPrevented) return;
      event.preventDefault();
      onCancelRef.current();
    };
    document.addEventListener("keydown", cancelOnEscape);
    return () => {
      open = false;
      document.removeEventListener("keydown", cancelOnEscape);
    };
  }, []);
  // Targets follow the workspace's live sessions; a selection that left the list must not keep
  // addressing a session that can no longer receive the feedback.
  useEffect(() => {
    if (!targets.some((target) => target.sessionId === targetSessionId)) {
      setTargetSessionId(targets[0]?.sessionId ?? "");
    }
  }, [targets, targetSessionId]);
  const first = snapshot.dom_elements[0];
  const element = first
    ? `${first.tag}#${first.id} ${first.bounds[2]}x${first.bounds[3]} at (${first.bounds[0]}, ${first.bounds[1]})`
    : "capture only";
  const summary = snapshot.element_ref ? `${element} ref=${snapshot.element_ref}` : element;
  const canSend = memo.trim().length > 0 && targetSessionId !== "" && !sending;

  return (
    // Floats over the page below the pane's bars instead of pushing the page down. The page view
    // is a native surface drawn above the app, so the panel is an anchored occluder and the page
    // view yields while the two boxes meet, like under the history popover.
    <div
      role="dialog"
      aria-label="Design feedback"
      data-testid="design-feedback-popover"
      data-native-terminal-occlusion="rect"
      className="absolute inset-x-3 top-full z-30 mt-1 rounded-md border border-border bg-popover px-3 py-2 text-xs shadow-lg"
    >
      <div className="flex flex-col gap-2">
        <div className="flex items-start gap-2">
          <img
            alt="Selected element capture"
            className="max-h-24 w-auto rounded border border-border"
            src={`data:image/png;base64,${snapshot.screenshot_png_base64}`}
          />
          <div className="flex flex-col gap-1 text-muted-foreground">
            <span className="font-mono text-[11px] text-foreground">{summary}</span>
          </div>
        </div>

        <div className="flex flex-col gap-1">
          {targets.length === 0 ? (
            <p role="status" className="text-muted-foreground">
              No terminal session in this workspace can receive the feedback.
            </p>
          ) : (
            <>
              <label htmlFor="design-feedback-target-select" className="text-muted-foreground">
                Target
              </label>
              <select
                id="design-feedback-target-select"
                aria-label="Delivery target"
                className="rounded border border-border bg-background px-2 py-1 text-xs text-foreground focus:outline-none focus:ring-1 focus:ring-ring"
                value={targetSessionId}
                onChange={(e) => setTargetSessionId(e.target.value)}
              >
                {targets.map((target) => (
                  <option key={target.sessionId} value={target.sessionId}>
                    {target.label}
                  </option>
                ))}
              </select>
            </>
          )}
        </div>

        <div className="flex flex-col gap-1">
          <label htmlFor="design-feedback-memo-input" className="text-muted-foreground">
            Note
          </label>
          <textarea
            ref={memoRef}
            id="design-feedback-memo-input"
            aria-label="Design feedback note"
            rows={3}
            className="rounded border border-border bg-background px-2 py-1 text-xs text-foreground focus:outline-none focus:ring-1 focus:ring-ring"
            placeholder="Describe what needs to change..."
            value={memo}
            onChange={(e) => setMemo(e.target.value)}
          />
        </div>

        {error ? <ErrorNote error={error} /> : null}

        <div className="flex items-center justify-end gap-2 pt-1">
          <button
            type="button"
            className="rounded border border-border px-2 py-1 text-xs hover:bg-muted"
            onClick={onCancel}
          >
            Cancel
          </button>
          <button
            type="button"
            className="rounded border border-border bg-primary px-2 py-1 text-xs text-primary-foreground hover:bg-primary/90 disabled:opacity-50"
            disabled={!canSend}
            onClick={() =>
              onSend({
                sessionId: targetSessionId,
                workspaceId: targets.find((target) => target.sessionId === targetSessionId)?.workspaceId ?? "",
                memo: memo.trim(),
              })
            }
          >
            Send
          </button>
        </div>
      </div>
    </div>
  );
}
