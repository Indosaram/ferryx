import React, { useEffect, useRef, useState } from "react";
import { AlertCircle, Check, Copy } from "lucide-react";
import { copyTextToClipboard } from "../../../lib/clipboard";
import { cn } from "../../../lib/cn";
import { chatDensityClasses, useChatDensity } from "../ChatDensityContext";
import { CHAT_COPY } from "../chatCopy";

import { tr } from "../../../mail/app/i18n/language";
/**
 * The quiet row under a turn: its time and a copy button that morphs into a check. On a desktop
 * pane it stays out of the way until the turn is hovered or focused; on a phone it is always
 * there, with 44px targets. A message the agent has received keeps its receipt in sight.
 */
export const MessageActionsBar: React.FC<{
  /** Exactly what Copy puts on the clipboard. */
  copyText: string;
  formattedTime: string | null;
  /** The user's own message, already in the agent's transcript. */
  received?: boolean;
}> = ({ copyText, formattedTime, received = false }) => {
  const dc = chatDensityClasses(useChatDensity());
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
        received ? "flex-row-reverse" : dc.messageActionsBar,
        !received && (copied || copyFailed) && dc.messageActionsPinned,
      )}
    >
      {received ? (
        <span data-testid="message-receipt" className="text-xs tabular-nums text-chat-foreground-tertiary select-none">
          Read
          {formattedTime ? (
            <>
              {" · "}
              <span>{formattedTime}</span>
            </>
          ) : null}
        </span>
      ) : formattedTime ? (
        <span className="font-mono text-[11px] tabular-nums text-chat-foreground-tertiary select-none">
          {formattedTime}
        </span>
      ) : null}
      <button
        type="button"
        data-testid="message-copy-button"
        onClick={handleCopy}
        title={copyFailed ? CHAT_COPY.copyUnavailable : CHAT_COPY.copyMessage}
        aria-label={copyFailed ? CHAT_COPY.copyFailed : CHAT_COPY.copyMessage}
        className={cn(
          "flex items-center justify-center rounded text-chat-foreground-secondary hover:text-chat-foreground transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
          dc.messageCopyButton,
          received && dc.messageActionsBar,
          received && (copied || copyFailed) && dc.messageActionsPinned,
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
        {copied ? tr("Message copied", "메시지를 복사했습니다") : copyFailed ? tr("Couldn't copy the message", "메시지를 복사하지 못했습니다") : ""}
      </span>
    </div>
  );
};
