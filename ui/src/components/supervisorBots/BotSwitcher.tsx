// The one bot switcher of every supervisor surface: which bot is shown, where each one runs, and
// the named actions that create, host, stop hosting and move. Choosing a row only changes what is
// shown; anything that stops a bot somewhere is said first and confirmed.
import { Bot, Check, ChevronDown } from "lucide-react";
import { useEffect, useState, useCallback } from "react";

import {
  botPlace,
  heldElsewhere,
  holderLabel,
  readSelectedBot,
  selectBot,
  setBotDialog,
  useBotDialog,
  useBotWork,
  DEFAULT_BOT_ID,
  type BotAction,
  type BotDirectory,
  type BotMachine,
  type BotsView,
  type SupervisorBot,
} from "../../lib/supervisorBots";
import { cn } from "../../lib/cn";
import { isSupervisorConnectionFailure, useReconnectRetry } from "../../lib/supervisorConnection";
import { errorDetail, plainError, type PlainError } from "../../lib/userFacingError";
import { tr } from "../../mail/app/i18n/language";
import { SupervisorReconnecting } from "../supervisorPanel/SupervisorReconnecting";
import { Button } from "../ui/button";
import { Dialog, DialogContent, DialogDescription, DialogTitle } from "../ui/dialog";
import { ErrorNote } from "../ui/ErrorNote";
import { Input } from "../ui/input";

export type BotSwitcherProps = {
  readonly view: BotsView;
  readonly shownId: string;
  readonly directory: BotDirectory;
  /** Read the list again after an action, whatever it answered. */
  readonly onChanged: () => void;
  /** The answering machine, as the rows name it. */
  readonly here: string;
  /** Touch surfaces get 44 px targets. */
  readonly touch?: boolean;
};

/** An action waiting for its confirmation, with what it will do. */
type Pending = { readonly botId: string; readonly action: BotAction; readonly consequence: string };

function botTroubleError(trouble: { readonly code: string; readonly message: string }, lead: string): PlainError {
  if (trouble.code === "HANDOVER_PENDING") {
    return {
      text: tr(
        "This bot is still moving from the other computer. Keep Ferryx running until it finishes.",
        "이 봇이 다른 컴퓨터에서 넘어오는 중입니다. 완료될 때까지 Ferryx를 계속 실행해 두세요.",
      ),
      detail: errorDetail(trouble),
    };
  }
  return plainError(trouble, lead);
}

/** "2 running": a dot and a count in a status colour. */
function CountPill({ count, word, testId, tone }: { count: number; word: string; testId: string; tone: "working" | "warning" }) {
  if (count === 0) return null;
  return (
    <span
      data-testid={testId}
      className={cn(
        "inline-flex items-center gap-1 whitespace-nowrap rounded-full bg-muted px-1.5 py-0.5 text-xs font-medium tabular-nums",
        tone === "working" ? "text-status-working" : "text-status-warning",
      )}
    >
      <span aria-hidden className={cn("size-1.5 rounded-full", tone === "working" ? "bg-status-working" : "bg-status-warning")} />
      {count} {word}
    </span>
  );
}

/** Only the default bot, hosted by the answering machine, with nothing to report. */
function plain(view: BotsView): boolean {
  const [bot] = view.bots;
  if (view.registryError || view.settingsError || view.deletedBot) return false;
  return view.bots.length === 1 && bot.id === DEFAULT_BOT_ID && bot.hostedHere && !bot.warning;
}

export function hostConsequence(view: BotsView, bot: SupervisorBot, here: string): string {
  const current = view.bots.find((other) => other.id === view.hostedBot && other.id !== bot.id);
  const parts = [tr(`${bot.name} will be hosted on ${here}.`, `${bot.name} 봇을 ${here}에서 호스팅합니다.`)];
  if (current) {
    parts.push(
      tr(
        `${current.name} stops being hosted there and does not run there until it is hosted again.`,
        `${current.name} 봇은 이곳에서 호스팅이 중단되며 다시 호스팅할 때까지 실행되지 않습니다.`,
      ),
    );
  }
  if (bot.holder && bot.holder.machineId !== view.machineId) {
    const runningOn = bot.holder.label || bot.holder.machineId;
    parts.push(
      tr(
        `${runningOn} runs it now and keeps it until it gives it up.`,
        `지금은 ${runningOn}에서 실행 중이며 넘겨줄 때까지 유지됩니다.`,
      ),
    );
  }
  return parts.join(" ");
}

export function BotSwitcher({ view, shownId, directory, onChanged, here, touch }: BotSwitcherProps) {
  const { open, busy, report } = useBotDialog();
  const setOpen = useCallback((next: boolean) => setBotDialog({ open: next }), []);
  const work = useBotWork(open, view, directory);
  const [machines, setMachines] = useState<readonly BotMachine[]>([]);
  const [pending, setPending] = useState<Pending | null>(null);
  const [moving, setMoving] = useState<string | null>(null);
  const [name, setName] = useState("");

  useEffect(() => {
    if (!open) return;
    let disposed = false;
    directory.machines().then(
      (list) => {
        if (!disposed) setMachines(list);
      },
      () => undefined,
    );
    onChanged();
    return () => {
      disposed = true;
    };
  }, [open, directory, onChanged]);

  const shown = view.bots.find((bot) => bot.id === shownId) ?? view.bots[0];
  const compact = plain(view);
  const away = heldElsewhere(view, shown) ? holderLabel(shown) : null;
  const size = touch ? "h-11" : "h-8";
  const registry = view.registryError;
  // A list not read in full is asked for again; meanwhile it is only a spinner.
  const unread = Boolean(registry || view.settingsError);
  useReconnectRetry(unread, async () => onChanged());

  const run = async (action: BotAction) => {
    setBotDialog({ busy: true, report: null });
    const chosen = readSelectedBot();
    const outcome = await directory.run(action);
    // A bot chosen while this one was being created stays chosen.
    if (outcome.ok && action.action === "create" && outcome.botId && readSelectedBot() === chosen) selectBot(outcome.botId);
    // The list is read again whatever the answer: an unknown outcome is settled by looking. It is
    // asked for after the choice above, so its answer may speak about the new bot.
    onChanged();
    setBotDialog({ busy: false });
    setPending(null);
    setMoving(null);
    if (!outcome.ok) {
      setBotDialog({ report: { failed: true, notes: [outcome.error] } });
      return;
    }
    if (action.action === "create") setName("");
    setBotDialog({ report: { failed: false, notes: outcome.notes } });
  };

  const choose = (id: string) => {
    selectBot(id);
    setOpen(false);
  };

  const actionButton = (label: string, ariaLabel: string, onClick: () => void) => (
    <Button type="button" variant="outline" size="sm" disabled={busy} aria-label={ariaLabel} onClick={onClick} className={cn("text-xs", touch ? "h-11" : "h-7")}>
      {label}
    </Button>
  );

  return (
    <div className="flex min-w-0 max-w-full flex-col items-start gap-1">
      <button
        type="button"
        data-testid="supervisor-bot-switcher"
        data-bot={shown.id}
        aria-haspopup="dialog"
        aria-label={
          compact
            ? tr("Supervisor bots", "수퍼바이저 봇")
            : tr(
                `Supervisor bot: ${shown.name}${away ? `, runs on ${away}` : ""}. Choose a bot`,
                `수퍼바이저 봇: ${shown.name}${away ? `, ${away}에서 실행 중` : ""}. 봇 선택`,
              )
        }
        title={compact ? tr("Supervisor bots", "수퍼바이저 봇") : away ? `${shown.name} · ${away}` : shown.name}
        onClick={() => {
          setBotDialog({ report: null });
          setPending(null);
          setMoving(null);
          setOpen(true);
        }}
        className={cn(
          "inline-flex min-w-0 max-w-full shrink items-center gap-1.5 rounded-md text-xs font-medium text-foreground hover:bg-accent focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
          size,
          compact ? (touch ? "w-11 justify-center text-muted-foreground" : "w-8 justify-center text-muted-foreground") : "border border-border px-2",
        )}
      >
        <Bot aria-hidden className="size-4 shrink-0" />
        {compact ? null : (
          <>
            <span className="min-w-0 truncate">{shown.name}</span>
            {away ? <span className="max-w-[45%] shrink-0 truncate font-normal text-muted-foreground">· {away}</span> : null}
            <ChevronDown aria-hidden className="size-3.5 shrink-0 text-muted-foreground" />
          </>
        )}
      </button>
      {view.deletedBot ? (
        <p role="status" data-testid="bot-list-notice" className="w-full text-xs text-status-warning">
          {tr(
            `“${view.deletedBot}” no longer exists. Showing ${shown.name}.`,
            `“${view.deletedBot}” 봇이 더 이상 없습니다. ${shown.name} 봇을 표시합니다.`,
          )}
        </p>
      ) : unread ? (
        <SupervisorReconnecting />
      ) : null}
      <Dialog open={open} onOpenChange={setOpen}>
        <DialogContent className="flex max-h-[85dvh] w-[calc(100vw-2rem)] max-w-md flex-col gap-3 overflow-hidden">
          <div className="flex flex-col gap-1 pr-6">
            <DialogTitle>{tr("Supervisor bots", "수퍼바이저 봇")}</DialogTitle>
            <DialogDescription>
              {tr("Choosing a bot shows it here. It does not move it.", "봇을 선택하면 여기에 표시되며 이동하지는 않습니다.")}
            </DialogDescription>
          </div>
          {unread ? <SupervisorReconnecting /> : null}
          {report && report.notes.length > 0 ? (
            <div
              data-testid="bot-report"
              className="flex flex-col gap-1 rounded-md border border-status-warning-border bg-status-warning-container px-2.5 py-2 text-xs text-status-warning-on"
            >
              {report.notes.map((note) =>
                isSupervisorConnectionFailure(note) ? (
                  <SupervisorReconnecting key={note.code} />
                ) : report.failed ? (
                  <div key={note.code} data-code={note.code}>
                    <ErrorNote
                      error={plainError(note, tr("Couldn't complete that bot action.", "봇 작업을 완료하지 못했습니다."))}
                      className="text-status-warning-on"
                    />
                  </div>
                ) : (
                  <div key={note.code} data-code={note.code}>
                    <ErrorNote
                      error={botTroubleError(note, tr("The bot action finished with a note.", "봇 작업에 안내 사항이 있습니다."))}
                      className="text-status-warning-on"
                    />
                  </div>
                ),
              )}
            </div>
          ) : null}
          <ul aria-label={tr("Supervisor bots", "수퍼바이저 봇")} className="-mx-1 min-h-0 flex-1 overflow-y-auto px-1 scrollbar-sleek">
            {view.bots.map((bot) => {
              const selected = bot.id === shown.id;
              const counts = work.get(bot.id);
              const confirming = pending?.botId === bot.id ? pending : null;
              const targets = machines.filter((machine) => machine.id !== bot.holder?.machineId);
              return (
                <li key={bot.id} data-testid="bot-row" data-bot={bot.id} className="border-b border-border py-2 last:border-b-0">
                  <button
                    type="button"
                    aria-current={selected ? "true" : undefined}
                    onClick={() => choose(bot.id)}
                    className={cn(
                      "flex w-full items-start gap-2 rounded-md px-2 py-1.5 text-left hover:bg-accent focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
                      touch && "min-h-11",
                      selected && "bg-accent",
                    )}
                  >
                    <Check aria-hidden className={cn("mt-0.5 size-4 shrink-0", !selected && "invisible")} />
                    <span className="min-w-0 flex-1">
                      <span className="block break-words text-sm font-medium text-foreground">{bot.name}</span>
                      <span data-testid="bot-place" className="block break-words text-xs text-muted-foreground">
                        {botPlace(view, bot, here, machines)}
                      </span>
                    </span>
                    {counts ? (
                      <span className="flex shrink-0 flex-wrap justify-end gap-1 pt-0.5">
                        <CountPill count={counts.running} word={tr("running", "실행 중")} testId="bot-running-count" tone="working" />
                        <CountPill count={counts.waiting} word={tr("waiting", "대기 중")} testId="bot-waiting-count" tone="warning" />
                      </span>
                    ) : null}
                  </button>
                  {bot.warning && !isSupervisorConnectionFailure(bot.warning) ? (
                    <div data-testid="bot-warning" data-code={bot.warning.code} className="px-8 pt-1">
                      <ErrorNote
                        error={botTroubleError(bot.warning, tr("This bot needs attention.", "이 봇을 확인하세요."))}
                        className="text-xs text-status-warning"
                      />
                    </div>
                  ) : null}
                  {bot.deleted && !bot.hostedHere ? null : confirming ? (
                    <div role="group" aria-label={tr(`Confirm for ${bot.name}`, `${bot.name} 확인`)} className="flex flex-col gap-2 px-2 pt-1.5 text-xs">
                      <p data-testid="bot-consequence" className="text-foreground">{confirming.consequence}</p>
                      <div className="flex flex-wrap gap-2">
                        <Button type="button" size="sm" disabled={busy} onClick={() => void run(confirming.action)} className={cn("text-xs", touch ? "h-11" : "h-7")}>
                          {busy ? tr("Working…", "처리 중…") : tr("Continue", "계속")}
                        </Button>
                        {actionButton(tr("Cancel", "취소"), tr(`Cancel for ${bot.name}`, `${bot.name} 취소`), () => setPending(null))}
                      </div>
                    </div>
                  ) : (
                    <div className="flex flex-wrap items-center gap-2 pl-8 pr-2 pt-1">
                      {bot.hostedHere
                        ? actionButton(tr("Stop hosting", "호스팅 중지"), tr(`Stop hosting ${bot.name}`, `${bot.name} 호스팅 중지`), () => {
                            setMoving(null);
                            setPending({
                              botId: bot.id,
                              action: { action: "unhost", supervisorId: bot.id },
                              consequence: tr(
                                `No bot will be hosted on ${here}. ${bot.name} does not run there until it is hosted again.`,
                                `${here}에서 어떤 봇도 호스팅하지 않습니다. ${bot.name} 봇은 다시 호스팅할 때까지 여기에서 실행되지 않습니다.`,
                              ),
                            });
                          })
                        : actionButton(
                            touch ? tr(`Host on ${here}`, `${here}에서 호스팅`) : tr("Host here", "여기서 호스팅"),
                            tr(`Host ${bot.name} on ${here}`, `${here}에서 ${bot.name} 호스팅`),
                            () => {
                              setMoving(null);
                              setPending({ botId: bot.id, action: { action: "host", supervisorId: bot.id }, consequence: hostConsequence(view, bot, here) });
                            },
                          )}
                      {!registry && targets.length > 0 ? (
                        moving === bot.id ? (
                          <label className="flex min-w-0 flex-1 items-center gap-2 text-xs text-muted-foreground">
                            {tr("Move to", "이동 대상")}
                            <select
                              autoFocus
                              aria-label={tr(`Move ${bot.name} to`, `${bot.name} 이동 대상`)}
                              defaultValue=""
                              onChange={(event) => {
                                const to = targets.find((machine) => machine.id === event.target.value);
                                if (!to) return;
                                setPending({
                                  botId: bot.id,
                                  action: { action: "move", supervisorId: bot.id, to: to.id },
                                  consequence: tr(
                                    `${bot.name} moves to ${to.label}. If ${to.label} hosts another bot, it stops hosting that one.`,
                                    `${bot.name} 봇을 ${to.label}(으)로 옮깁니다. ${to.label}에서 다른 봇을 호스팅 중이면 해당 봇의 호스팅이 중단됩니다.`,
                                  ),
                                });
                              }}
                              className={cn("min-w-0 flex-1 rounded-md border border-border bg-popover px-2 text-xs text-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring", touch ? "h-11" : "h-7")}
                            >
                              <option value="" disabled>
                                {tr("Choose a machine", "컴퓨터 선택")}
                              </option>
                              {targets.map((machine) => (
                                <option key={machine.id} value={machine.id}>
                                  {machine.label}
                                </option>
                              ))}
                            </select>
                          </label>
                        ) : (
                          actionButton(tr("Move…", "이동…"), tr(`Move ${bot.name}`, `${bot.name} 이동`), () => setMoving(bot.id))
                        )
                      ) : null}
                    </div>
                  )}
                </li>
              );
            })}
          </ul>
          {registry ? null : (
            <form
              className="flex items-center gap-2"
              onSubmit={(event) => {
                event.preventDefault();
                if (name.trim()) void run({ action: "create", name: name.trim() });
              }}
            >
              <Input
                value={name}
                onChange={(event) => setName(event.target.value)}
                aria-label={tr("Name of the new bot", "새 봇 이름")}
                placeholder={tr("New bot name", "새 봇 이름")}
                className={cn("min-w-0 flex-1 text-xs", touch ? "h-11" : "h-8")}
              />
              <Button type="submit" size="sm" variant="secondary" disabled={busy} className={cn("text-xs", touch ? "h-11" : "h-8")}>
                {tr("Create", "만들기")}
              </Button>
            </form>
          )}
        </DialogContent>
      </Dialog>
    </div>
  );
}
