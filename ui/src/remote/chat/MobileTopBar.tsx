import { useId } from "react";
import { ChevronDown, ChevronLeft, Ellipsis, MessageSquare, Server, SquarePen } from "lucide-react";
import { isMonochromeAgentLogo, resolveAgentLogo } from "../../lib/agentIcon";
import { cn } from "../../lib/cn";

import { tr } from "../../mail/app/i18n/language";
/**
 * The phone top bar (plan task 3): a left context island, the two-line title group and a
 * right control island - the structure of paseo compact-header.tsx:43-140 drawn in Ferryx
 * chat tokens. Chat is always the default view on phones, so Terminal lives in the overflow
 * ("More actions") menu; the top bar shows a compact "Back to chat" control only when the
 * user has explicitly opened another surface (Terminal, Browser, or Mail).
 */

// Every control is a 44x44 target; the visible chip inside it stays 32px.
const ICON_BUTTON =
  "group/icon relative flex size-11 shrink-0 items-center justify-center rounded-full transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring";

const ATTENTION_BUTTON =
  "relative flex h-11 min-w-0 items-center gap-1.5 rounded-full px-2.5 text-status-warning text-xs font-medium disabled:opacity-60 transition-colors hover:bg-chat-surface-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring";

export type MobileTopBarActivityState = "working" | "waiting" | "done" | null;

export interface MobileTopBarHostBadge {
  readonly label: string;
  readonly transport: string;
  readonly ariaLabel: string;
}

export interface MobileTopBarAttention {
  readonly label: string;
  readonly count: number;
  readonly ariaLabel: string;
  readonly disabled: boolean;
  readonly onPress: () => void;
}

export interface MobileTopBarProps {
  readonly title: string;
  readonly agentType?: string | null;
  readonly activityState?: MobileTopBarActivityState;
  readonly contextLabel: string;
  readonly hostBadge?: MobileTopBarHostBadge | null;
  readonly pickerOpen: boolean;
  readonly onTogglePicker: () => void;
  readonly attention?: MobileTopBarAttention | null;
  /** The session view shown, or null while neither applies (Mail, Browser), so no toggle reads as pressed. */
  readonly viewMode: "chat" | "terminal" | null;
  readonly onViewModeChange: (mode: "chat" | "terminal") => void;
  readonly sessionCount?: number | null;
  /** When true (and the square count badge is hidden), tapping the header title opens the session switcher. */
  readonly canSwitchSessions?: boolean;
  readonly switcherOpen?: boolean;
  readonly onOpenSwitcher?: () => void;
  readonly menuOpen?: boolean;
  readonly onOpenMenu?: () => void;
  readonly hideControls?: boolean;
  /** Phone home: returns from the Session screen to the home destination it was opened from. */
  readonly onBack?: () => void;
  /** Starts a new chat in the current worktree directly from the top bar. */
  readonly onNewChat?: () => void;
  readonly newChatDisabled?: boolean;
}

export function MobileTopBar({
  title,
  agentType = null,
  activityState = null,
  contextLabel,
  hostBadge = null,
  pickerOpen,
  onTogglePicker,
  attention = null,
  viewMode,
  onViewModeChange,
  sessionCount = null,
  canSwitchSessions = false,
  switcherOpen = false,
  onOpenSwitcher,
  menuOpen = false,
  onOpenMenu,
  hideControls = false,
  onBack,
  onNewChat,
  newChatDisabled = false,
}: MobileTopBarProps) {
  const contextLabelId = useId();
  const logo = resolveAgentLogo(agentType);
  const monochrome = isMonochromeAgentLogo(agentType);
  const trimmedContextLabel = contextLabel.trim();
  const showContextLabel =
    trimmedContextLabel.length > 0 && trimmedContextLabel.toLowerCase() !== title.trim().toLowerCase();
  const showSubtitleRow = showContextLabel || Boolean(hostBadge);

  return (
    <header
      data-testid="mobile-top-bar"
      className="shrink-0 bg-chat-header border-b border-chat-header-border pt-safe-header px-1"
    >
      <div className="h-14 flex items-center gap-1 overflow-hidden">
        <div className="flex shrink-0">
          {onBack ? (
            <button
              type="button"
              data-testid="mobile-session-back"
              aria-label={tr("Back to home", "홈으로 돌아가기")}
              title={tr("Back to home", "홈으로 돌아가기")}
              onClick={onBack}
              className={cn(ICON_BUTTON, "text-chat-foreground-secondary hover:text-chat-foreground")}
            >
              <ChevronLeft aria-hidden="true" className="size-5" />
            </button>
          ) : (
            <button
              type="button"
              aria-label={tr("Change workspace context", "워크스페이스 컨텍스트 변경")}
              title={tr("Change workspace context", "워크스페이스 컨텍스트 변경")}
              aria-expanded={pickerOpen}
              onClick={onTogglePicker}
              className={cn(ICON_BUTTON, "text-chat-foreground-secondary hover:text-chat-foreground")}
            >
              {/* Three bars: 16px, 16px, 8px at 1.5px thick, 4px apart (paseo sidebar-menu-toggle.tsx:30-45). */}
              <span aria-hidden="true" className="flex flex-col items-start gap-1">
                <span className="h-0.5 w-4 rounded-full bg-current" />
                <span className="h-0.5 w-4 rounded-full bg-current" />
                <span className="h-0.5 w-2 rounded-full bg-current" />
              </span>
            </button>
          )}
        </div>

        {canSwitchSessions && onOpenSwitcher && !hideControls ? (
          <button
            type="button"
            data-testid="mobile-topbar-session-switcher"
            aria-label={tr(`Switch session: ${title}`, `세션 전환: ${title}`)}
            aria-haspopup="dialog"
            aria-expanded={switcherOpen}
            onClick={onOpenSwitcher}
            className="flex min-w-12 flex-1 flex-col items-start rounded-lg px-1 py-0.5 text-left transition-colors hover:bg-chat-surface-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
          >
            <div className="flex w-full min-w-0 items-center gap-1.5">
              {logo ? (
                <img
                  src={logo}
                  alt=""
                  data-agent-type={agentType}
                  className={cn("size-4 shrink-0", monochrome && "agent-tab-logo--monochrome opacity-80")}
                />
              ) : null}
              <span className="min-w-0 truncate text-base font-medium text-chat-foreground">{title}</span>
              <ChevronDown aria-hidden="true" className="size-3.5 shrink-0 text-chat-foreground-secondary" />
              {activityState === "working" ? (
                <>
                  <span
                    aria-hidden="true"
                    className="size-1.5 shrink-0 rounded-full bg-status-working motion-safe:animate-pulse"
                  />
                  <span className="sr-only">{tr("Working", "작업 중")}</span>
                </>
              ) : activityState === "waiting" ? (
                <>
                  <span aria-hidden="true" className="size-1.5 shrink-0 rounded-full bg-status-warning" />
                  <span className="sr-only">{tr("Needs approval", "승인 필요")}</span>
                </>
              ) : null}
            </div>
            {showSubtitleRow ? (
              <div className="flex w-full min-w-0 items-center gap-1.5 text-[0.8125rem] leading-tight text-chat-foreground-secondary">
                {showContextLabel ? (
                  <>
                    <span id={contextLabelId} className="sr-only">{tr("Current desktop context", "현재 데스크톱 컨텍스트")}</span>
                    <span
                      aria-labelledby={contextLabelId}
                      data-testid="remote-context-label"
                      className="min-w-8 shrink truncate"
                    >
                      {contextLabel}
                    </span>
                  </>
                ) : null}
                {hostBadge ? (
                  <>
                    {showContextLabel ? (
                      <span aria-hidden="true" className="shrink-0 text-chat-foreground-tertiary max-[374px]:hidden">·</span>
                    ) : null}
                    {/* Cap the badge via max-w rather than shrinking so the host name stays legible (R1/IS-4). */}
                    <span
                      data-testid="remote-connection-badge"
                      data-connection={hostBadge.transport}
                      className="flex min-w-12 max-w-[50%] shrink-0 items-center gap-1"
                    >
                      <span className="sr-only">{hostBadge.ariaLabel}</span>
                      <Server aria-hidden="true" className="size-3 shrink-0" />
                      <span data-testid="remote-connection-badge-label" className="min-w-0 truncate">
                        {hostBadge.label}
                      </span>
                    </span>
                  </>
                ) : null}
              </div>
            ) : null}
          </button>
        ) : (
        <div className="flex-1 min-w-12">
          <div className="flex min-w-0 items-center gap-1.5">
            {logo ? (
              <img
                src={logo}
                alt=""
                data-agent-type={agentType}
                className={cn("size-4 shrink-0", monochrome && "agent-tab-logo--monochrome opacity-80")}
              />
            ) : null}
            <span className="min-w-12 truncate text-base font-medium text-chat-foreground">{title}</span>
            {activityState === "working" ? (
              <>
                <span
                  aria-hidden="true"
                  className="size-1.5 shrink-0 rounded-full bg-status-working motion-safe:animate-pulse"
                />
                <span className="sr-only">{tr("Working", "작업 중")}</span>
              </>
            ) : activityState === "waiting" ? (
              <>
                <span aria-hidden="true" className="size-1.5 shrink-0 rounded-full bg-status-warning" />
                <span className="sr-only">{tr("Needs approval", "승인 필요")}</span>
              </>
            ) : null}
          </div>
          {showSubtitleRow ? (
            <div className="flex min-w-0 items-center gap-1.5 text-[0.8125rem] leading-tight text-chat-foreground-secondary">
              {showContextLabel ? (
                <>
                  <span id={contextLabelId} className="sr-only">{tr("Current desktop context", "현재 데스크톱 컨텍스트")}</span>
                  <span
                    aria-labelledby={contextLabelId}
                    data-testid="remote-context-label"
                    className="min-w-8 shrink truncate"
                  >
                    {contextLabel}
                  </span>
                </>
              ) : null}
              {hostBadge ? (
                <>
                  {showContextLabel ? (
                    <span aria-hidden="true" className="shrink-0 text-chat-foreground-tertiary max-[374px]:hidden">·</span>
                  ) : null}
                  {/* Cap the badge via max-w rather than shrinking so the host name stays legible (R1/IS-4). */}
                  <span
                    data-testid="remote-connection-badge"
                    data-connection={hostBadge.transport}
                    className="flex min-w-12 max-w-[50%] shrink-0 items-center gap-1"
                  >
                    <span className="sr-only">{hostBadge.ariaLabel}</span>
                    <Server aria-hidden="true" className="size-3 shrink-0" />
                    <span data-testid="remote-connection-badge-label" className="min-w-0 truncate">
                      {hostBadge.label}
                    </span>
                  </span>
                </>
              ) : null}
            </div>
          ) : null}
        </div>
        )}

        {/* Shrinks with the row: at large text sizes the controls scroll sideways instead of widening the page. */}
        {hideControls ? null : (
          <div className="flex min-w-0 shrink overflow-x-auto scrollbar-none">
            {attention ? (
              <button
                type="button"
                data-testid="remote-attention-badge"
                aria-label={attention.ariaLabel}
                title={attention.ariaLabel}
                disabled={attention.disabled}
                onClick={attention.onPress}
                className={ATTENTION_BUTTON}
              >
                <span aria-hidden="true" className="size-1.5 shrink-0 rounded-full bg-status-warning" />
                <span className="min-w-0 max-w-24 truncate max-[390px]:sr-only">{attention.label}</span>
                {attention.count > 1 ? <span className="shrink-0 tabular-nums">{attention.count}</span> : null}
              </button>
            ) : null}

            {typeof sessionCount === "number" ? (
              <button
                type="button"
                aria-label={"Sessions (" + sessionCount + ")"}
                title={"Sessions (" + sessionCount + ")"}
                aria-haspopup="dialog"
                aria-expanded={switcherOpen}
                onClick={onOpenSwitcher}
                className={cn(ICON_BUTTON, "text-chat-foreground-secondary hover:text-chat-foreground")}
              >
                {/* Count badge sized like paseo tab-switcher.tsx:472-480 (16px, hairline border, tabular digits). */}
                <span className="flex h-5 min-w-5 items-center justify-center rounded border border-chat-foreground-secondary px-1 text-xs font-medium tabular-nums">
                  {sessionCount}
                </span>
              </button>
            ) : null}

            {viewMode !== "chat" ? (
              <button
                type="button"
                data-testid="remote-view-mode-chat"
                aria-label={tr("Back to chat", "채팅으로 돌아가기")}
                title={tr("Back to chat", "채팅으로 돌아가기")}
                onClick={() => onViewModeChange("chat")}
                className={cn(ICON_BUTTON, "text-chat-foreground-secondary hover:text-chat-foreground")}
              >
                <MessageSquare aria-hidden="true" className="size-4" />
              </button>
            ) : null}

            {onNewChat ? (
              <button
                type="button"
                data-testid="mobile-topbar-new-chat"
                aria-label={tr("New chat", "새 채팅")}
                title={tr("New chat", "새 채팅")}
                disabled={newChatDisabled}
                onClick={onNewChat}
                className={cn(ICON_BUTTON, "text-chat-foreground-secondary hover:text-chat-foreground disabled:opacity-50")}
              >
                <SquarePen aria-hidden="true" className="size-4" />
              </button>
            ) : null}

            <button
              type="button"
              aria-label={tr("More actions", "추가 작업")}
              title={tr("More actions", "추가 작업")}
              aria-haspopup="dialog"
              aria-expanded={menuOpen}
              onClick={onOpenMenu}
              className={cn(ICON_BUTTON, "text-chat-foreground-secondary hover:text-chat-foreground")}
            >
              <Ellipsis aria-hidden="true" className="size-4" />
            </button>
          </div>
        )}
      </div>
      <span className="sr-only">Ferryx Remote</span>
    </header>
  );
}

