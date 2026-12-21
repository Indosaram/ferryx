import React, { useEffect, useRef, useState } from "react";
import { AlertCircle, Check, Copy } from "lucide-react";
import { copyTextToClipboard } from "../../../lib/clipboard";
import { cn } from "../../../lib/cn";
import { useChatDensity } from "../ChatDensityContext";

/**
 * The quiet row under a turn: its time and a copy button that morphs into a check. On a desktop
 * pane it stays out of the way until the turn is hovered or focused; on a phone it is always
 * there, with 44px targets.
 */
export const MessageActionsBar: React.FC<{
  /** Exactly what Copy puts on the clipboard. */
  copyText: string;
  formattedTime: string | null;
}> = ({ copyText, formattedTime }) => {
  const desktop = useChatDensity() === "desktop";
  const [copied, setCopied] = useState(false);
  const [copyFailed, setCopyFailed] = useState(false);
  const timerRef = useRef<ReturnType<typeof setTimeout> | null>(null);

  useEffect(() => {
    return () => {
      if (timerRef.current) {
        clearTimeout(timerRef.current);
      }
    };
  }, []);

  const handleCopy = async () => {
    if (timerRef.current) {
      clearTimeout(timerRef.current);
    }
    const ok = await copyTextToClipboard(copyText);
    setCopied(ok);
    setCopyFailed(!ok);
    timerRef.current = setTimeout(() => {
      setCopied(false);
      setCopyFailed(false);
    }, 2000);
  };

  return (
    <div
      data-testid="message-actions-bar"
      className={cn(
        "flex items-center gap-1",
        desktop &&
          "opacity-0 transition-opacity duration-150 focus-within:opacity-100 group-hover/message:opacity-100 motion-reduce:transition-none",
        desktop && (copied || copyFailed) && "opacity-100",
      )}
    >
      {formattedTime && (
        <span className="font-mono text-[11px] tabular-nums text-chat-foreground-tertiary select-none">
          {formattedTime}
        </span>
      )}
      <button
        type="button"
        data-testid="message-copy-button"
        onClick={handleCopy}
        title={copyFailed ? "Copy unavailable" : "Copy message"}
        aria-label={copyFailed ? "Copy failed" : "Copy message"}
        className={cn(
          "flex items-center justify-center rounded text-chat-foreground-secondary hover:text-chat-foreground transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
          desktop ? "size-7 hover:bg-chat-surface-hover" : "-my-2.5 size-11",
        )}
      >
        {copied ? (
          <Check aria-hidden="true" className="size-3.5 text-status-success" />
        ) : copyFailed ? (
          <AlertCircle aria-hidden="true" className="size-3.5 text-chat-danger" />
        ) : (
          <Copy aria-hidden="true" className="size-3.5" />
        )}
      </button>
      <span role="status" className="sr-only">
        {copied ? "Message copied" : copyFailed ? "Couldn't copy the message" : ""}
      </span>
    </div>
  );
};
