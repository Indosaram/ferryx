import { Plus, SquarePen, Terminal, type LucideIcon } from "lucide-react";
import type { RemoteTerminalTabInfo } from "../RemoteSessionList";
import { isMonochromeAgentLogo, resolveAgentLogo } from "../../lib/agentIcon";
import { agentDisplayNameForType } from "../../lib/agentTitle";
import { cn } from "../../lib/cn";
import { disambiguateTabTexts } from "../../lib/tabTitle";
import { useOverlayHistory } from "../home/usePhoneNavigation";
import { MobileSheet, MobileSheetItem } from "./MobileSheet";

/** Status vocabulary from t3code STATUS_LABEL_BY_STATUS (t3code, MIT): working -> "Working",
 * waiting -> "Approval", done recedes with no label. */
function touchStatusLabel(activity: "working" | "waiting" | "done" | null): { text: string; className: string } | null {
  if (activity === "working") return { text: "Working", className: "text-status-working" };
  if (activity === "waiting") return { text: "Needs approval", className: "text-status-warning" };
  return null;
}

/**
 * Row names a person can tell apart. A computer often names every pane "Terminal" or after its
 * worktree, which the sheet already shows; such a pane is named by the agent running in it, and a
 * name that still repeats gets the desktop tab bar's own " (2)" ordinal.
 */
export function sessionRowLabels(
  tabs: readonly Pick<RemoteTerminalTabInfo, "label" | "agentType" | "worktreeLabel">[],
  worktreeLabel?: string | null,
): string[] {
  return disambiguateTabTexts(tabs.map((tab) => {
    const label = tab.label.trim();
    const generic = !label || label === "Terminal" || label === tab.worktreeLabel || label === worktreeLabel;
    const agent = generic ? agentDisplayNameForType(tab.agentType) : undefined;
    return agent ?? (label || "Terminal");
  }));
}

/**
 * Mobile session switcher bottom sheet (plan todo 7e): lists open tabs in the current
 * or sibling worktrees so phones can switch panes without opening the full inventory drawer.
 * Reference: paseo tab-switcher.tsx:243-470 (Apache-2.0).
 */

export interface MobileSessionSwitcherSheetProps {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  tabs: RemoteTerminalTabInfo[];
  activeTabId?: string | null;
  worktreeLabel?: string | null;
  pending?: unknown;
  disabled?: boolean;
  onSelectTab: (tab: RemoteTerminalTabInfo) => void;
  onNewTerminal: () => void;
  onNewChat?: () => void;
}

export function MobileSessionSwitcherSheet({
  open,
  onOpenChange,
  tabs,
  activeTabId,
  worktreeLabel,
  pending,
  disabled = false,
  onSelectTab,
  onNewTerminal,
  onNewChat,
}: MobileSessionSwitcherSheetProps) {
  useOverlayHistory(open, () => onOpenChange(false));
  const isPending = Boolean(pending);
  const rowLabels = sessionRowLabels(tabs, worktreeLabel);

  const footer = onNewChat ? (
    <div className="flex items-center gap-2">
      <button
        type="button"
        data-testid="session-switcher-new-chat"
        disabled={isPending || disabled}
        onClick={() => {
          onNewChat();
          onOpenChange(false);
        }}
        className="flex h-11 flex-1 items-center justify-center gap-2 rounded-xl bg-chat-foreground font-medium text-chat-screen transition-opacity hover:opacity-90 disabled:cursor-not-allowed disabled:opacity-50 focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
      >
        <SquarePen className="size-4 shrink-0" aria-hidden="true" />
        <span>New chat</span>
      </button>
      <button
        type="button"
        data-testid="session-switcher-new-terminal"
        disabled={isPending || disabled}
        onClick={() => {
          onNewTerminal();
          onOpenChange(false);
        }}
        className="flex h-11 shrink-0 items-center justify-center gap-1.5 rounded-xl border border-chat-border bg-chat-surface-raised px-3.5 text-sm font-medium text-chat-foreground transition-colors hover:bg-chat-surface-hover disabled:cursor-not-allowed disabled:opacity-50 focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
      >
        <Terminal className="size-4 shrink-0" aria-hidden="true" />
        <span>Terminal</span>
      </button>
    </div>
  ) : (
    <button
      type="button"
      data-testid="session-switcher-new-terminal"
      disabled={isPending || disabled}
      onClick={() => {
        onNewTerminal();
        onOpenChange(false);
      }}
      className="flex h-11 w-full items-center justify-center gap-2 rounded-xl border border-chat-border bg-chat-surface-raised font-medium text-chat-foreground transition-colors hover:bg-chat-surface-hover disabled:cursor-not-allowed disabled:opacity-50 focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
    >
      <Plus className="size-4 shrink-0" aria-hidden="true" />
      <span>New session</span>
    </button>
  );

  return (
    <MobileSheet
      open={open}
      onOpenChange={onOpenChange}
      title="Sessions"
      ariaLabel="Sessions"
      footer={footer}
      testId="mobile-session-switcher-sheet"
    >
      {tabs.map((tab, index) => {
        const logo = resolveAgentLogo(tab.agentType);
        const monochrome = isMonochromeAgentLogo(tab.agentType);

        const TabIcon = logo
          ? (((props: { className?: string; "aria-hidden"?: boolean | "true" | "false" }) => (
              <img
                src={logo}
                alt=""
                data-agent-type={tab.agentType}
                className={cn(
                  "size-4 shrink-0",
                  monochrome && "agent-tab-logo--monochrome opacity-80",
                  props.className,
                )}
              />
            )) as unknown as LucideIcon)
          : Terminal;

        const description =
          tab.worktreeLabel && tab.worktreeLabel !== worktreeLabel
            ? tab.worktreeLabel
            : undefined;

        const status = touchStatusLabel(tab.activityState ?? null);
        const trailing = status ? (
          // not aria-hidden: the status is how a screen-reader user finds the session needing approval
          <span className={cn("text-xs font-medium tabular-nums", status.className)}>
            {status.text}
          </span>
        ) : null;

        return (
          <MobileSheetItem
            key={tab.id}
            icon={TabIcon}
            label={rowLabels[index]}
            description={description}
            trailing={trailing}
            selected={tab.id === activeTabId}
            disabled={isPending}
            onSelect={() => {
              onSelectTab(tab);
            }}
            testId={"session-switcher-tab-" + tab.id}
          />
        );
      })}
    </MobileSheet>
  );
}

