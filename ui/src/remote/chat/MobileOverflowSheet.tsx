import { useState } from "react";
import {
  ArrowLeftRight,
  ArrowUpFromLine,
  Bell,
  Eye,
  GitBranch,
  GitCommitHorizontal,
  GitMerge,
  GitPullRequest,
  Globe,
  LogOut,
  Mail,
  MessageSquare,
  Palette,
  Plus,
  Search,
  Server,
  SquareTerminal,
} from "lucide-react";
import { GIT_ACTION_LABEL, type GitLandingAction } from "../../lib/gitWriteTypes";
import { MobileSheet, MobileSheetItem } from "./MobileSheet";
import { formatMailUnread, remoteMailLabels } from "../RemoteMailSurface";

const GIT_ACTIONS: readonly { action: GitLandingAction; icon: typeof GitMerge }[] = [
  { action: "commit", icon: GitCommitHorizontal },
  { action: "push", icon: ArrowUpFromLine },
  { action: "prCreate", icon: GitPullRequest },
  { action: "prMergeSquash", icon: GitMerge },
  { action: "land", icon: GitMerge },
];

/**
 * Phone overflow action sheet (plan todo 7f): exposes secondary actions like new terminal,
 * new worktree, host switcher or sign out, plus connection info.
 * Reference: paseo workspace-header-menu.tsx:62-132 (Apache-2.0).
 */

export interface MobileOverflowSheetProps {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  onOpenSearch?: () => void;
  onOpenFindInThread?: () => void;
  onOpenSwitcher?: () => void;
  onOpenChat?: () => void;
  onOpenTerminal?: () => void;
  /** Receives the element the open terminal draws its own options into; absent outside the terminal. */
  terminalOptionsRef?: (element: HTMLDivElement | null) => void;
  onNewTerminal?: () => void;
  onNewWorktree?: () => void;
  onOpenMachines?: () => void;
  onOpenBrowser?: () => void;
  onOpenMail?: () => void;
  mailUnreadCount?: number;
  /** Offered instead of Open mail while this phone has no mail account. */
  onAddMailAccount?: () => void;
  /** The secure channel is reconnecting: Open mail stays listed but disabled, with the reason. */
  mailReconnecting?: boolean;
  onOpenPhoneAlerts?: () => void;
  /** Opens the dev-server preview of the connected computer. */
  onOpenPreview?: () => void;
  /** Opens the appearance (theme) sheet. */
  onOpenAppearance?: () => void;
  /** Opens the chat preferences sheet. */
  onOpenChatPreferences?: () => void;
  /** Starts a confirmed git write (commit, push, PR create, squash merge, Land) on the current worktree. */
  onGitAction?: (action: GitLandingAction) => void;
  onSignOut?: () => void;
  connectionLabel?: string;
  buildStamp?: string;
  disabled?: boolean;
}

export function MobileOverflowSheet({
  open,
  onOpenChange,
  onOpenSearch,
  onOpenFindInThread,
  onOpenSwitcher,
  onOpenChat,
  onOpenTerminal,
  terminalOptionsRef,
  onNewTerminal,
  onNewWorktree,
  onOpenMachines,
  onOpenBrowser,
  onOpenMail,
  mailUnreadCount,
  onAddMailAccount,
  mailReconnecting = false,
  onOpenPhoneAlerts,
  onOpenPreview,
  onOpenAppearance,
  onOpenChatPreferences,
  onGitAction,
  onSignOut,
  connectionLabel,
  buildStamp,
  disabled = false,
}: MobileOverflowSheetProps) {
  // Sign out takes a second, explicit press; closing the sheet forgets the first one.
  const [confirmingSignOut, setConfirmingSignOut] = useState(false);
  const changeOpen = (next: boolean) => {
    if (!next) setConfirmingSignOut(false);
    onOpenChange(next);
  };
  const mailLabels = remoteMailLabels();

  return (
    <MobileSheet
      open={open}
      onOpenChange={changeOpen}
      title="Actions"
      ariaLabel="Actions"
      testId="mobile-overflow-sheet"
    >
      {onOpenSearch ? (
        <MobileSheetItem
          icon={Search}
          label="Search"
          onSelect={() => {
            onOpenSearch();
            changeOpen(false);
          }}
          testId="overflow-action-search"
        />
      ) : null}

      {onOpenFindInThread ? (
        <MobileSheetItem
          icon={Search}
          label="Find in thread"
          onSelect={() => {
            onOpenFindInThread();
            changeOpen(false);
          }}
          testId="overflow-action-find-in-thread"
        />
      ) : null}

      {onOpenSwitcher ? (
        <MobileSheetItem
          icon={ArrowLeftRight}
          label="Switch session"
          onSelect={() => {
            onOpenSwitcher();
            changeOpen(false);
          }}
          testId="overflow-action-switch-session"
        />
      ) : null}

            {onOpenChat ? (
        <MobileSheetItem
          icon={MessageSquare}
          label="Back to chat"
          onSelect={() => {
            onOpenChat();
            changeOpen(false);
          }}
          testId="overflow-action-open-chat"
        />
      ) : null}

      {onOpenTerminal ? (
        <MobileSheetItem
          icon={SquareTerminal}
          label="Open terminal"
          onSelect={() => {
            onOpenTerminal();
            changeOpen(false);
          }}
          testId="overflow-action-open-terminal"
        />
      ) : null}

      {terminalOptionsRef ? <div ref={terminalOptionsRef} data-testid="overflow-terminal-options" /> : null}

      {onNewTerminal ? (
        <MobileSheetItem
          icon={Plus}
          label="New terminal"
          disabled={disabled}
          onSelect={() => {
            onNewTerminal();
            changeOpen(false);
          }}
          testId="overflow-action-new-terminal"
        />
      ) : null}

      {onNewWorktree ? (
        <MobileSheetItem
          icon={GitBranch}
          label="New worktree"
          disabled={disabled}
          onSelect={() => {
            onNewWorktree();
            changeOpen(false);
          }}
          testId="overflow-action-new-worktree"
        />
      ) : null}

      {onOpenMachines ? (
        <MobileSheetItem
          icon={Server}
          label="Computers"
          onSelect={() => {
            onOpenMachines();
            changeOpen(false);
          }}
          testId="overflow-action-machines"
        />
      ) : null}

      {onOpenBrowser ? (
        <MobileSheetItem
          icon={Globe}
          label="Open browser"
          onSelect={() => {
            onOpenBrowser();
            changeOpen(false);
          }}
          testId="overflow-action-open-browser"
        />
      ) : null}

      {onOpenMail ? (
        <MobileSheetItem
          icon={Mail}
          label={
            mailUnreadCount && mailUnreadCount > 0
              ? `${mailLabels.open} (${formatMailUnread(mailUnreadCount)})`
              : mailLabels.open
          }
          description={mailReconnecting ? mailLabels.unavailable : undefined}
          disabled={mailReconnecting}
          onSelect={() => {
            onOpenMail();
            changeOpen(false);
          }}
          testId="overflow-action-open-mail"
        />
      ) : null}

      {onAddMailAccount ? (
        <MobileSheetItem
          icon={Mail}
          label={mailLabels.addAccount}
          onSelect={() => {
            onAddMailAccount();
            changeOpen(false);
          }}
          testId="overflow-action-add-mail"
        />
      ) : null}

      {onOpenPhoneAlerts ? (
        <MobileSheetItem
          icon={Bell}
          label="Phone alerts"
          onSelect={() => {
            onOpenPhoneAlerts();
            changeOpen(false);
          }}
          testId="overflow-action-phone-alerts"
        />
      ) : null}

      {onOpenPreview ? (
        <MobileSheetItem
          icon={Eye}
          label="Preview dev server"
          onSelect={() => {
            onOpenPreview();
            changeOpen(false);
          }}
          testId="overflow-action-preview"
        />
      ) : null}

      {onOpenAppearance ? (
        <MobileSheetItem
          icon={Palette}
          label="Settings"
          onSelect={() => {
            onOpenAppearance();
            changeOpen(false);
          }}
          testId="overflow-action-appearance"
        />
      ) : null}

      {onOpenChatPreferences ? (
        <MobileSheetItem
          icon={MessageSquare}
          label="Chat preferences"
          onSelect={() => {
            onOpenChatPreferences();
            changeOpen(false);
          }}
          testId="overflow-action-chat-preferences"
        />
      ) : null}

      {onGitAction
        ? GIT_ACTIONS.map(({ action, icon }) => (
            <MobileSheetItem
              key={action}
              icon={icon}
              label={GIT_ACTION_LABEL[action]}
              disabled={disabled}
              onSelect={() => {
                onGitAction(action);
                changeOpen(false);
              }}
              testId={`overflow-action-git-${action}`}
            />
          ))
        : null}

      {onSignOut ? (
        <div className="mt-1 border-t border-chat-border pt-1">
          <MobileSheetItem
            icon={LogOut}
            label={confirmingSignOut ? "Tap again to sign out" : "Sign out"}
            description={confirmingSignOut ? "You'll need to sign in again on this phone." : undefined}
            danger
            onSelect={() => {
              if (!confirmingSignOut) {
                setConfirmingSignOut(true);
                return;
              }
              onSignOut();
              changeOpen(false);
            }}
            testId="overflow-action-sign-out"
          />
        </div>
      ) : null}

      {connectionLabel || buildStamp ? (
        <div className="mt-2 flex items-center justify-between px-3 py-2 font-mono text-xs text-chat-foreground-secondary">
          <span>{connectionLabel ?? ""}</span>
          <span>{buildStamp ?? ""}</span>
        </div>
      ) : null}
    </MobileSheet>
  );
}
