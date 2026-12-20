import { Bot, FolderGit2, Mail, Server } from "lucide-react";
import { useState, type ReactNode } from "react";

import { cn } from "../../lib/cn";
import { buildPanelView, needsYouCount } from "../../lib/supervisorPanel/model";
import { MailUnreadBadge, remoteMailLabels } from "../RemoteMailSurface";
import { PhoneSupervisorHome, type PhoneSupervisorHomeProps } from "../supervisorPanel/PhoneSupervisorHome";
import type { PhoneDestination } from "./usePhoneNavigation";
import { PullToRefreshContext } from "./usePullToRefresh";

export type PhoneHomeViewProps = {
  readonly panel: PhoneSupervisorHomeProps;
  readonly destination: PhoneDestination;
  readonly onSelectTab: (destination: PhoneDestination) => void;
  readonly worktrees: ReactNode;
  /** The Mail destination (owner's mail store); omitted when the host does not advertise `mailV1`. */
  readonly mail?: ReactNode;
  readonly mailUnreadCount?: number;
  /** The secure channel is reconnecting: an open Mail stays put, and the tab cannot be entered until it is back. */
  readonly mailReconnecting?: boolean;
  /** The Fleet destination (every paired computer); without it the tab is not offered. */
  readonly fleet?: ReactNode;
  readonly onRefresh?: (destination: PhoneDestination) => Promise<unknown> | void;
};

export function PhoneHomeView({ panel, destination, onSelectTab, worktrees, mail, mailUnreadCount = 0, mailReconnecting = false, fleet, onRefresh }: PhoneHomeViewProps) {
  const showMail = destination === "mail" && mail !== undefined;
  const mailLabels = remoteMailLabels();
  const mailTabDisabled = mailReconnecting && !showMail;
  /* Mail mounts on first visit and then stays mounted (hidden) across tab switches, so the open
     message, scroll position and drafts survive; it is dropped only when Mail goes away. */
  const [mailMounted, setMailMounted] = useState(showMail);
  if (showMail && !mailMounted) setMailMounted(true);
  if (mail === undefined && mailMounted) setMailMounted(false);
  const keepMail = mailMounted && mail !== undefined;
  const showFleet = destination === "fleet" && fleet !== undefined;
  const refresh = onRefresh ? () => onRefresh(destination) : undefined;
  const badgeCount =
    panel.state.kind === "ready" && !panel.state.snapshot.setupRequired
      ? needsYouCount(buildPanelView(panel.state.snapshot, { nowMs: panel.now }))
      : 0;
  const tabs: PhoneDestination[] = ["worktrees", "supervisor"];
  if (mail !== undefined) tabs.push("mail");
  const effectiveDestination: PhoneDestination =
    destination === "supervisor"
      ? "supervisor"
      : showMail
        ? "mail"
        : showFleet
          ? "fleet"
          : "worktrees";
  const currentTab: PhoneDestination | null =
    effectiveDestination === "supervisor" || effectiveDestination === "worktrees"
      ? effectiveDestination
      : showMail
        ? "mail"
        : null;
  const currentTabIndex = currentTab ? tabs.indexOf(currentTab) : -1;

  return (
    <div
      data-testid="mobile-home"
      data-destination={effectiveDestination}
      data-home={effectiveDestination === "worktrees" ? "panel-start" : showFleet ? "fleet" : showMail ? "mail" : "panel"}
      className="flex min-h-0 min-w-0 flex-1 flex-col bg-chat-screen pt-[env(safe-area-inset-top)] px-safe"
    >
      <div className="flex min-h-0 min-w-0 flex-1 flex-col overflow-hidden">
        {keepMail ? (
          <div data-testid="phone-home-mail-slot" className={cn("min-h-0 min-w-0 flex-1 flex-col", showMail ? "flex" : "hidden")}>
            {mail}
          </div>
        ) : null}
        {effectiveDestination === "worktrees" ? (
          <PullToRefreshContext.Provider value={refresh}>{worktrees}</PullToRefreshContext.Provider>
        ) : showMail ? null : showFleet ? (
          fleet
        ) : (
          <PhoneSupervisorHome {...panel} />
        )}
      </div>
      <nav
        data-testid="phone-home-nav"
        aria-label="Primary tabs"
        className="relative flex shrink-0 items-center justify-around border-t border-chat-border bg-chat-header pb-[max(0.5rem,env(safe-area-inset-bottom))] pt-1.5"
      >
        {/* transitions.dev tabs-sliding: one marker glides to the selected tab (transform only).
            Tab changes never run the push/pop view transition, so the two slides cannot overlap. */}
        {currentTabIndex >= 0 ? (
          <span
            aria-hidden="true"
            data-testid="phone-home-nav-indicator"
            className="pointer-events-none absolute left-0 top-0 flex justify-center transition-transform duration-[250ms] ease-out-quart motion-reduce:transition-none"
            style={{ width: `${100 / tabs.length}%`, transform: `translateX(${currentTabIndex * 100}%)` }}
          >
            <span className="h-0.5 w-8 rounded-full bg-chat-link" />
          </span>
        ) : null}
        <button
          type="button"
          data-testid="phone-panel-start-session"
          aria-current={effectiveDestination === "worktrees" ? "page" : undefined}
          onClick={() => onSelectTab("worktrees")}
          className={cn(
            "flex min-h-11 min-w-[72px] flex-1 flex-col items-center justify-center gap-0.5 text-phone-meta font-medium transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
            effectiveDestination === "worktrees" ? "text-chat-link" : "text-chat-foreground-tertiary",
          )}
        >
          <FolderGit2 aria-hidden className="size-6" />
          <span>Worktrees</span>
        </button>
        <button
          type="button"
          data-testid="phone-home-nav-supervisor"
          aria-current={effectiveDestination === "supervisor" ? "page" : undefined}
          onClick={() => onSelectTab("supervisor")}
          className={cn(
            "relative flex min-h-11 min-w-[72px] flex-1 flex-col items-center justify-center gap-0.5 text-phone-meta font-medium transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
            effectiveDestination === "supervisor" ? "text-chat-link" : "text-chat-foreground-tertiary",
          )}
        >
          <Bot aria-hidden className="size-6" />
          <span>Supervisor</span>
          {badgeCount > 0 ? (
            <span
              data-testid="phone-home-nav-supervisor-badge"
              className="absolute left-[calc(50%+6px)] top-0 grid h-5 min-w-5 place-items-center rounded-full bg-chat-danger px-1 text-phone-meta font-semibold tabular-nums text-chat-screen"
            >
              {badgeCount}
            </span>
          ) : null}
        </button>
        {mail !== undefined ? (
          <button
            type="button"
            data-testid="phone-home-nav-mail"
            aria-current={showMail ? "page" : undefined}
            disabled={mailTabDisabled}
            title={mailTabDisabled ? mailLabels.unavailable : undefined}
            onClick={() => onSelectTab("mail")}
            className={cn(
              "relative flex min-h-11 min-w-[72px] flex-1 flex-col items-center justify-center gap-0.5 text-phone-meta font-medium transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:cursor-not-allowed disabled:opacity-50",
              showMail ? "text-chat-link" : "text-chat-foreground-tertiary",
            )}
          >
            <Mail aria-hidden className="size-6" />
            <span>{mailLabels.tab}</span>
            {mailTabDisabled ? <span className="sr-only">{mailLabels.unavailable}</span> : null}
            <MailUnreadBadge count={mailUnreadCount} testId="phone-home-nav-mail-badge" className="absolute left-[calc(50%+6px)] top-0" />
          </button>
        ) : null}
        {fleet !== undefined ? (
          <button
            type="button"
            data-testid="phone-home-nav-fleet"
            aria-current={showFleet ? "page" : undefined}
            onClick={() => onSelectTab("fleet")}
            className={cn(
              "flex min-h-11 min-w-[72px] flex-1 flex-col items-center justify-center gap-0.5 text-phone-meta font-medium transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
              showFleet ? "text-chat-link" : "text-chat-foreground-tertiary",
            )}
          >
            <Server aria-hidden className="size-6" />
            <span>Fleet</span>
          </button>
        ) : null}
      </nav>
    </div>
  );
}
