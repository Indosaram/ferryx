import { useContext, useRef, type ReactNode } from "react";

import { cn } from "../../lib/cn";
import { AccountButton } from "./AccountButton";
import { PullToRefreshIndicator } from "./PullToRefreshIndicator";
import { PullToRefreshContext, pullContentProps, usePullToRefresh, type RefreshHandler } from "./usePullToRefresh";

export type WorktreesHomeProps = {
  /** The inline RemoteWorkspaceMirror (it owns rows, New terminal and New worktree). */
  readonly children: ReactNode;
  /** Trailing header content; wins over `onOpenAccount`. */
  readonly headerAction?: ReactNode;
  /** Where the session already open on this phone lives, shown under the header title. */
  readonly contextTitle?: string | null;
  /** Opens the Account sheet from this header when no `headerAction` is given. */
  readonly onOpenAccount?: () => void;
  /** Pull-to-refresh on the list; defaults to the refresh the phone home provides. */
  readonly onRefresh?: RefreshHandler;
};

export function WorktreesHome({ children, headerAction, contextTitle, onOpenAccount, onRefresh }: WorktreesHomeProps) {
  const trailing = headerAction ?? (onOpenAccount ? <AccountButton onOpen={onOpenAccount} /> : undefined);
  const contextRefresh = useContext(PullToRefreshContext);
  const refresh = onRefresh ?? contextRefresh;
  const scrollRef = useRef<HTMLDivElement>(null);
  const pull = usePullToRefresh(scrollRef, refresh);
  const pullContent = pullContentProps(pull);
  const context = contextTitle?.trim();

  return (
    <div data-testid="worktrees-home" className="flex min-h-0 min-w-0 flex-1 flex-col bg-chat-screen">
      <header data-testid="phone-home-header" className="flex shrink-0 flex-col gap-0.5 px-4 pb-2 pt-1">
        <div className="flex h-[52px] items-center justify-end gap-1">{trailing}</div>
        <div className="px-1">
          <h1 className="text-[32px] font-bold leading-[38px] tracking-[-0.01em] text-chat-foreground">
            Worktrees
          </h1>
          {context ? (
            <p data-testid="phone-home-context" className="mt-0.5 truncate text-sm text-chat-foreground-secondary">
              {context}
            </p>
          ) : null}
        </div>
      </header>
      <div ref={scrollRef} className="relative flex min-h-0 min-w-0 flex-1 flex-col overflow-hidden">
        {refresh ? <PullToRefreshIndicator {...pull} /> : null}
        <div className={cn("flex min-h-0 min-w-0 flex-1 flex-col", pullContent.className)} style={pullContent.style}>
          {children}
        </div>
      </div>
    </div>
  );
}
