import { useState } from "react";
import {
  ArrowLeftRight,
  Bell,
  Eye,
  GitBranch,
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
import { MobileSheet, MobileSheetItem } from "./MobileSheet";
import { formatMailUnread, remoteMailLabels } from "../RemoteMailSurface";

import { tr } from "../../mail/app/i18n/language";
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
      title={tr("Actions", "작업")}
      ariaLabel="Actions"
      testId="mobile-overflow-sheet"
    >
      {onOpenSearch ? (
        <MobileSheetItem
          icon={Search}
          label={tr("Search", "검색")}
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
          label={tr("Find in thread", "스레드에서 찾기")}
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
          label={tr("Switch session", "세션 전환")}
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
          label={tr("Back to chat", "채팅으로 돌아가기")}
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
          label={tr("Open terminal", "터미널 열기")}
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
          label={tr("New terminal", "새 터미널")}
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
          label={tr("New worktree", "새 워크트리")}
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
          label={tr("Computers", "컴퓨터")}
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
          label={tr("Open browser", "브라우저 열기")}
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
          label={tr("Phone alerts", "휴대폰 알림")}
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
          label={tr("Preview dev server", "개발 서버 미리보기")}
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
          label={tr("Settings", "설정")}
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
          label={tr("Chat preferences", "채팅 환경설정")}
          onSelect={() => {
            onOpenChatPreferences();
            changeOpen(false);
          }}
          testId="overflow-action-chat-preferences"
        />
      ) : null}

      {onSignOut ? (
        <div className="mt-1 border-t border-chat-border pt-1">
          <MobileSheetItem
            icon={LogOut}
            label={confirmingSignOut ? tr("Tap again to sign out", "한 번 더 탭하면 로그아웃됩니다") : tr("Sign out", "로그아웃")}
            description={confirmingSignOut ? tr("You'll need to sign in again on this phone.", "이 휴대폰에서 다시 로그인해야 합니다.") : undefined}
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
