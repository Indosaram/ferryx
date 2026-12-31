import { useCallback } from "react";
import { Loader2 } from "lucide-react";

import { cn } from "../../lib/cn";
import { chatHostRefusalRetryable, chatHostRefusalText, type ChatHostRefusal } from "../../lib/chatHostRefusal";
import { reconnectingText, useReconnectRetry } from "../../lib/supervisorConnection";
import { chatDensityClasses, useChatDensity } from "./ChatDensityContext";

import { tr } from "../../mail/app/i18n/language";
export interface ChatHostRefusalBannerProps {
  readonly refusal: ChatHostRefusal;
  /** Asks the host again. Not offered for an older Ferryx, which will answer the same way. */
  readonly onRetry?: () => void;
  /** Starts the pane's session again: asking a host about a session that ended cannot bring it back. */
  readonly onRestart?: () => void;
  readonly onShowTerminal?: () => void;
  /** Leads to pairing the host again. Absent where the app has no machine settings. */
  readonly onOpenMachineSettings?: () => void;
}

export function ChatHostRefusalBanner({ refusal, onRetry, onRestart, onShowTerminal, onOpenMachineSettings }: ChatHostRefusalBannerProps) {
  const dc = chatDensityClasses(useChatDensity());
  const isUnreachable = refusal.cause === "unreachable";
  const retryAttempt = useCallback(() => {
    onRetry?.();
    return Promise.resolve();
  }, [onRetry]);
  useReconnectRetry(isUnreachable && onRetry !== undefined, retryAttempt);

  if (isUnreachable) {
    return (
      <div
        role="status"
        data-testid="chat-host-refusal"
        data-cause={refusal.cause}
        className="flex flex-wrap items-center gap-2 border-b border-chat-border bg-chat-surface px-3 py-2 text-xs text-chat-foreground-secondary"
      >
        <Loader2 aria-hidden="true" className="size-3.5 shrink-0 animate-spin motion-reduce:animate-none" />
        <span className="min-w-0 flex-1">{reconnectingText()}</span>
      </div>
    );
  }

  const restart = refusal.cause === "expired" ? onRestart : undefined;
  const retry = restart === undefined && onRetry !== undefined && chatHostRefusalRetryable(refusal);
  const showTerminal = restart === undefined && !retry && onShowTerminal !== undefined;
  return (
    <div
      role="alert"
      data-testid="chat-host-refusal"
      data-cause={refusal.cause}
      className="flex flex-wrap items-center gap-2 border-b border-chat-border bg-chat-surface px-3 py-2 text-xs text-chat-foreground"
    >
      <span className="min-w-0 flex-1">{chatHostRefusalText(refusal)}</span>
      {restart ? (
        <button
          type="button"
          data-testid="chat-host-refusal-restart"
          onClick={restart}
          className={cn(
            "inline-flex items-center rounded-lg border border-chat-border px-3 font-medium text-chat-foreground hover:bg-chat-surface-hover",
            dc.trayActionButton,
          )}
        >
          {tr("Restart", "다시 시작")}
        </button>
      ) : null}
      {refusal.cause === "repairRequired" && onOpenMachineSettings ? (
        <button
          type="button"
          data-testid="chat-host-refusal-settings"
          onClick={onOpenMachineSettings}
          className={cn(
            "inline-flex items-center rounded-lg border border-chat-border px-3 font-medium text-chat-foreground hover:bg-chat-surface-hover",
            dc.trayActionButton,
          )}
        >
          {tr("Open machine settings", "컴퓨터 설정 열기")}
        </button>
      ) : null}
      {retry ? (
        <button
          type="button"
          data-testid="chat-host-refusal-retry"
          onClick={onRetry}
          className={cn(
            "inline-flex items-center rounded-lg border border-chat-border px-3 font-medium text-chat-foreground hover:bg-chat-surface-hover",
            dc.trayActionButton,
          )}
        >
          {tr("Retry", "다시 시도")}
        </button>
      ) : null}
      {showTerminal ? (
        <button
          type="button"
          data-testid="chat-host-refusal-terminal"
          onClick={onShowTerminal}
          className={cn(
            "inline-flex items-center rounded-lg border border-chat-border px-3 font-medium text-chat-foreground hover:bg-chat-surface-hover",
            dc.trayActionButton,
          )}
        >
          {tr("View terminal", "터미널 보기")}
        </button>
      ) : null}
    </div>
  );
}
