import { chatHostRefusalRetryable, chatHostRefusalText, type ChatHostRefusal } from "../../lib/chatHostRefusal";

export interface ChatHostRefusalBannerProps {
  readonly refusal: ChatHostRefusal;
  /** Asks the host again. Not offered for an older Ferryx, which will answer the same way. */
  readonly onRetry?: () => void;
  readonly onShowTerminal?: () => void;
}

export function ChatHostRefusalBanner({ refusal, onRetry, onShowTerminal }: ChatHostRefusalBannerProps) {
  const retry = onRetry !== undefined && chatHostRefusalRetryable(refusal);
  return (
    <div
      role="alert"
      data-testid="chat-host-refusal"
      data-cause={refusal.cause}
      className="flex flex-wrap items-center gap-2 border-b border-chat-border bg-chat-surface px-3 py-2 text-xs text-chat-foreground"
    >
      <span className="min-w-0 flex-1">{chatHostRefusalText(refusal)}</span>
      {retry ? (
        <button
          type="button"
          data-testid="chat-host-refusal-retry"
          onClick={onRetry}
          className="inline-flex min-h-10 items-center rounded-lg border border-chat-border px-3 text-sm font-medium text-chat-foreground hover:bg-chat-surface-hover"
        >
          Retry
        </button>
      ) : null}
      {onShowTerminal ? (
        <button
          type="button"
          data-testid="chat-host-refusal-terminal"
          onClick={onShowTerminal}
          className="inline-flex min-h-10 items-center rounded-lg border border-chat-border px-3 text-sm font-medium text-chat-foreground hover:bg-chat-surface-hover"
        >
          View terminal
        </button>
      ) : null}
    </div>
  );
}
