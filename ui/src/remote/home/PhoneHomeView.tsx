import { Bot, FolderGit2, Mail, Server } from "lucide-react";
import type { ReactNode } from "react";

import { cn } from "../../lib/cn";
import { buildPanelView, needsYouCount } from "../../lib/supervisorPanel/model";
import { PhoneSupervisorHome, type PhoneSupervisorHomeProps } from "../supervisorPanel/PhoneSupervisorHome";
import type { PhoneDestination } from "./usePhoneNavigation";
import { PullToRefreshContext } from "./usePullToRefresh";

export type PhoneHomeViewProps = {
  readonly panel: PhoneSupervisorHomeProps;
  readonly destination: PhoneDestination;
  readonly onSelectTab: (destination: PhoneDestination) => void;
  readonly worktrees: ReactNode;
  /** The Fleet destination (every paired computer); without it the tab is not offered. */
  readonly fleet?: ReactNode;
  /** The Mail destination (owner's mail store); omitted when the host does not advertise `mailV1`. */
  readonly mail?: ReactNode;
  readonly mailUnreadCount?: number;
  readonly onRefresh?: (destination: PhoneDestination) => Promise<unknown> | void;
};

export function PhoneHomeView({ panel, destination, onSelectTab, worktrees, fleet, mail, mailUnreadCount = 0, onRefresh }: PhoneHomeViewProps) {
  const showFleet = destination === "fleet" && fleet !== undefined;
  const showMail = destination === "mail" && mail !== undefined;
  const refresh = onRefresh ? () => onRefresh(destination) : undefined;
  const badgeCount =
    panel.state.kind === "ready" && !panel.state.snapshot.setupRequired
      ? needsYouCount(buildPanelView(panel.state.snapshot, { nowMs: panel.now }))
      : 0;

  return (
    <div
      data-testid="mobile-home"
      data-destination={destination}
      data-home={destination === "worktrees" ? "panel-start" : showFleet ? "fleet" : showMail ? "mail" : "panel"}
      className="flex min-h-0 min-w-0 flex-1 flex-col bg-chat-screen pt-[env(safe-area-inset-top)] px-safe"
    >
      <div className="flex min-h-0 min-w-0 flex-1 flex-col overflow-hidden">
        {destination === "worktrees" ? (
          <PullToRefreshContext.Provider value={refresh}>{worktrees}</PullToRefreshContext.Provider>
        ) : showFleet ? (
          fleet
        ) : showMail ? (
          mail
        ) : (
          <PhoneSupervisorHome {...panel} />
        )}
      </div>
      <nav
        data-testid="phone-home-nav"
        aria-label="Primary tabs"
        className="flex shrink-0 items-center justify-around border-t border-chat-border bg-chat-header pb-[max(0.5rem,env(safe-area-inset-bottom))] pt-1.5"
      >
        <button
          type="button"
          data-testid="phone-home-nav-supervisor"
          aria-current={destination === "supervisor" ? "page" : undefined}
          onClick={() => onSelectTab("supervisor")}
          className={cn(
            "relative flex min-h-11 min-w-[72px] flex-1 flex-col items-center justify-center gap-0.5 text-[10px] font-medium transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
            destination === "supervisor" ? "text-chat-link" : "text-chat-foreground-tertiary",
          )}
        >
          <Bot aria-hidden className="size-6" />
          <span>Supervisor</span>
          {badgeCount > 0 ? (
            <span
              data-testid="phone-home-nav-supervisor-badge"
              className="absolute left-[calc(50%+6px)] top-0 grid h-[18px] min-w-[18px] place-items-center rounded-full bg-chat-danger px-1 text-[11px] font-semibold tabular-nums text-white"
            >
              {badgeCount}
            </span>
          ) : null}
        </button>
        <button
          type="button"
          data-testid="phone-panel-start-session"
          aria-current={destination === "worktrees" ? "page" : undefined}
          onClick={() => onSelectTab("worktrees")}
          className={cn(
            "flex min-h-11 min-w-[72px] flex-1 flex-col items-center justify-center gap-0.5 text-[10px] font-medium transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
            destination === "worktrees" ? "text-chat-link" : "text-chat-foreground-tertiary",
          )}
        >
          <FolderGit2 aria-hidden className="size-6" />
          <span>Worktrees</span>
        </button>
        {fleet !== undefined ? (
          <button
            type="button"
            data-testid="phone-home-nav-fleet"
            aria-current={showFleet ? "page" : undefined}
            onClick={() => onSelectTab("fleet")}
            className={cn(
              "flex min-h-11 min-w-[72px] flex-1 flex-col items-center justify-center gap-0.5 text-[10px] font-medium transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
              showFleet ? "text-chat-link" : "text-chat-foreground-tertiary",
            )}
          >
            <Server aria-hidden className="size-6" />
            <span>Fleet</span>
          </button>
        ) : null}
        {mail !== undefined ? (
          <button
            type="button"
            data-testid="phone-home-nav-mail"
            aria-current={showMail ? "page" : undefined}
            onClick={() => onSelectTab("mail")}
            className={cn(
              "relative flex min-h-11 min-w-[72px] flex-1 flex-col items-center justify-center gap-0.5 text-[10px] font-medium transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
              showMail ? "text-chat-link" : "text-chat-foreground-tertiary",
            )}
          >
            <Mail aria-hidden className="size-6" />
            <span>Mail</span>
            {mailUnreadCount > 0 ? (
              <span
                data-testid="phone-home-nav-mail-badge"
                className="absolute left-[calc(50%+6px)] top-0 grid h-[18px] min-w-[18px] place-items-center rounded-full bg-chat-danger px-1 text-[11px] font-semibold tabular-nums text-white"
              >
                {mailUnreadCount > 99 ? "99+" : mailUnreadCount}
              </span>
            ) : null}
          </button>
        ) : null}
      </nav>
    </div>
  );
}
