// Per-bot roster rail / switcher for multi-bot supervisor chat.
// Uses only semantic --chat-* and --status-* tokens (no raw hex literals).
import { cn } from "../../lib/cn";

export type SupervisorBotHolder = {
  readonly machineId: string;
  readonly label?: string | null;
};

export type SupervisorBotSummary = {
  readonly supervisorId: string;
  readonly name: string;
  readonly holder?: SupervisorBotHolder | null;
  readonly hostedBy?: readonly string[];
  readonly hostedHere?: boolean;
  readonly state?: "held" | "hosted" | "free" | "deleted";
  /** Hosting machine display label resolved by the caller or relay. */
  readonly hostLabel?: string | null;
  /** False when the bot's lease holder cannot be reached. */
  readonly reachable?: boolean;
  /** Active turns or tasks currently running on this bot. */
  readonly runningCount: number;
  /** Decisions (approvals, questions, goal contracts) waiting for user action. */
  readonly waitingCount: number;
};

export type BotRosterRailProps = {
  readonly bots: readonly SupervisorBotSummary[];
  readonly activeBotId: string | null;
  readonly onSelectBot: (supervisorId: string) => void;
  readonly variant?: "desktop" | "mobile";
  readonly className?: string;
};

function hostingMachineLabel(bot: SupervisorBotSummary): string {
  if (bot.hostLabel) return bot.hostLabel;
  if (bot.holder?.label) return bot.holder.label;
  if (bot.holder?.machineId) return bot.holder.machineId;
  if (bot.hostedHere) return "This computer";
  if (bot.hostedBy && bot.hostedBy.length > 0) return bot.hostedBy[0]!;
  return "Unassigned";
}

/**
 * Displays each supervisor bot with its hosting machine label and strictly separate
 * `running` vs `waiting/blocked` counts. Never collapses waiting prompts into unread.
 */
export function BotRosterRail({
  bots,
  activeBotId,
  onSelectBot,
  variant = "desktop",
  className,
}: BotRosterRailProps) {
  if (bots.length === 0) return null;
  const mobile = variant === "mobile";

  return (
    <nav
      data-testid="bot-roster-rail"
      data-variant={variant}
      aria-label="Supervisor bots"
      className={cn(
        mobile
          ? "flex min-w-0 items-center gap-2 overflow-x-auto pb-1"
          : "flex flex-col gap-1 border-b border-chat-border px-2 pb-2 pt-2",
        className,
      )}
    >
      {!mobile ? (
        <span className="px-1 text-xs font-medium text-chat-foreground-tertiary">
          Bots
        </span>
      ) : null}
      <ul
        className={cn(
          mobile ? "flex min-w-0 items-center gap-2" : "flex flex-col gap-0.5",
        )}
      >
        {bots.map((bot) => {
          const active = activeBotId === bot.supervisorId;
          const host = hostingMachineLabel(bot);
          const running = Math.max(0, bot.runningCount);
          const waiting = Math.max(0, bot.waitingCount);
          const unreachable = bot.reachable === false;

          return (
            <li key={bot.supervisorId} className={mobile ? "shrink-0" : undefined}>
              <button
                type="button"
                data-testid="bot-roster-item"
                data-bot-id={bot.supervisorId}
                data-running={running}
                data-waiting={waiting}
                aria-current={active ? "true" : undefined}
                onClick={() => onSelectBot(bot.supervisorId)}
                className={cn(
                  "flex items-center gap-2 rounded-lg text-left transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
                  mobile
                    ? "min-h-11 shrink-0 border border-chat-border px-3 py-1.5 text-phone-body"
                    : "w-full min-w-0 px-2 py-1.5 text-xs",
                  active
                    ? "bg-chat-surface-raised font-medium text-chat-foreground"
                    : "bg-transparent text-chat-foreground-secondary hover:bg-chat-row-hover hover:text-chat-foreground",
                )}
              >
                <span className="flex min-w-0 flex-1 flex-col">
                  <span className="flex min-w-0 items-center gap-1.5">
                    <span className="truncate text-chat-foreground">{bot.name}</span>
                    {unreachable ? (
                      <span
                        data-testid="bot-unreachable-label"
                        className="shrink-0 text-xs text-chat-foreground-tertiary"
                      >
                        offline
                      </span>
                    ) : null}
                  </span>
                  <span
                    data-testid="bot-host-label"
                    className="truncate text-xs text-chat-foreground-tertiary"
                  >
                    {host}
                  </span>
                </span>
                {running > 0 || waiting > 0 ? (
                  <span className="flex shrink-0 items-center gap-1.5">
                    {running > 0 ? (
                      <span
                        data-testid="bot-running-count"
                        aria-label={`${running} running`}
                        className="inline-flex items-center gap-1 rounded-full bg-chat-surface px-1.5 py-0.5 text-xs font-medium tabular-nums text-status-working"
                      >
                        <span
                          aria-hidden="true"
                          className="size-1.5 rounded-full bg-status-working"
                        />
                        {running} running
                      </span>
                    ) : null}
                    {waiting > 0 ? (
                      <span
                        data-testid="bot-waiting-count"
                        aria-label={`${waiting} waiting`}
                        className="inline-flex items-center gap-1 rounded-full bg-chat-surface px-1.5 py-0.5 text-xs font-medium tabular-nums text-status-warning"
                      >
                        <span
                          aria-hidden="true"
                          className="size-1.5 rounded-full bg-status-warning"
                        />
                        {waiting} waiting
                      </span>
                    ) : null}
                  </span>
                ) : null}
              </button>
            </li>
          );
        })}
      </ul>
    </nav>
  );
}
