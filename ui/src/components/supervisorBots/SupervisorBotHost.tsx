// The desktop supervisor panel for the chosen bot. The one guard against an answer of one bot
// showing under, or being sent to, another is here: the panel is keyed by the bot and where it is
// served, so switching unmounts everything read for the previous one (chats, drafts, memory,
// goals, approvals, live updates), and every command of the new panel names its own bot.
import { Loader2 } from 'lucide-react';
import { useContext, useEffect, useMemo, useRef, useState, type ReactNode } from 'react';
import { SidebarSupervisorVisibilityContext } from '../sidebar/SidebarView';

import { tr } from '../../mail/app/i18n/language';
import { createSupervisorChatClient, desktopChatTransport } from '../../lib/supervisorChat';
import { useBotDraftCarry } from '../../lib/supervisorPaneChat';
import { desktopBots, desktopBotSources } from '../../lib/supervisorDesktopBot';
import {
  DEFAULT_BOT_ID,
  botPlace,
  heldElsewhere,
  holderLabel,
  settledView,
  shownBot,
  useSelectedBot,
  useSupervisorBots,
  type BotDirectory,
  type BotsView,
  type SupervisorBot,
} from '../../lib/supervisorBots';
import { SUPERVISOR_COPY } from '../supervisorPanel/copy';
import { SupervisorColumn, SupervisorIdentity, SupervisorPane } from '../supervisorPanel/SupervisorFrame';
import { SupervisorPanelHost, type SupervisorPanelHostProps } from '../supervisorPanel/SupervisorPanelHost';
import { BotSwitcher } from './BotSwitcher';

const hereLabel = () => tr('this computer', '이 컴퓨터');
/** How long the first bot list may take before a panel is drawn without it. */
const LIST_PATIENCE_MS = 2_500;
/** A list that could not be read is asked for again after this long, doubling up to the maximum. */
const LIST_RETRY_MS = 5_000;
const LIST_RETRY_MAX_MS = 60_000;

export type SupervisorBotHostProps = SupervisorPanelHostProps & {
  /** Test seams; the defaults talk to the daemon. */
  directory?: BotDirectory | null;
  sourcesFor?: typeof desktopBotSources;
};

/** The other machine that holds `bot`, or null when this daemon serves it. */
function servedElsewhere(view: BotsView, bot: SupervisorBot): string | null {
  return !bot.hostedHere && heldElsewhere(view, bot) ? holderLabel(bot) : null;
}

/** Whether `waiting` has lasted longer than the patience for the first list. */
function useOverdue(waiting: boolean): boolean {
  const [overdue, setOverdue] = useState(false);
  useEffect(() => {
    if (!waiting) return;
    const timer = setTimeout(() => setOverdue(true), LIST_PATIENCE_MS);
    return () => {
      clearTimeout(timer);
      setOverdue(false);
    };
  }, [waiting]);
  return waiting && overdue;
}

/** The workspace while there is no bot's panel to show: the frame the panel is drawn in later. */
function EmptyWorkspace({ botId = DEFAULT_BOT_ID, switcher, insetPx, children }: {
  readonly botId?: string;
  readonly switcher?: ReactNode;
  readonly insetPx?: number;
  readonly children: ReactNode;
}) {
  return (
    <div className="flex h-full min-h-0 min-w-0 flex-1 overflow-hidden bg-background text-foreground">
      <SupervisorColumn insetPx={insetPx} header={<SupervisorIdentity supervisorId={botId} switcher={switcher} />} />
      <SupervisorPane title={SUPERVISOR_COPY.title}>{children}</SupervisorPane>
    </div>
  );
}

export function SupervisorBotHost({ directory = desktopBots(), sourcesFor = desktopBotSources, ...props }: SupervisorBotHostProps) {
  const { view: listed, loading, failures, reload } = useSupervisorBots(directory);
  const selected = useSelectedBot();
  const workspace = props.layout === 'workspace';
  const overdue = useOverdue(loading);
  // A list that takes too long counts as one that cannot be read: the chosen bot is shown as last known.
  const view = useMemo(() => listed ?? (overdue ? settledView(null, 'The bot list has not been read yet.', selected) : null), [listed, overdue, selected]);
  useEffect(() => {
    if (failures === 0) return;
    const timer = setTimeout(reload, Math.min(LIST_RETRY_MS * 2 ** (failures - 1), LIST_RETRY_MAX_MS));
    return () => clearTimeout(timer);
  }, [failures, reload]);
  const shown = view ? shownBot(view, selected) : null;
  const idle = view !== null && shown !== null && (shown.deleted || (!shown.hostedHere && servedElsewhere(view, shown) === null));
  // Which bot this computer hosts is the list's to say. Until it answers nothing is shown; when it
  // cannot be read the hosted bot's panel is, under a stand-in id.
  const unlisted = view === null && (overdue || failures > 0);
  if (!view || !shown || !directory) {
    if (unlisted) return <UnlistedPanel key="unlisted" panel={props} />;
    const waiting = (
      <div
        data-testid="supervisor-bot-loading"
        role="status"
        className="flex min-h-0 flex-1 flex-col items-center justify-center gap-3 p-6 text-sm text-muted-foreground"
      >
        <Loader2 aria-hidden className="size-6 shrink-0 animate-spin motion-reduce:animate-none" />
        <span>{tr('Loading supervisor…', '수퍼바이저를 불러오는 중…')}</span>
      </div>
    );
    return loading ? (
      workspace ? <EmptyWorkspace insetPx={props.trafficLightClearancePx}>{waiting}</EmptyWorkspace> : waiting
    ) : (
      <SupervisorPanelHost key="hosted" {...props} />
    );
  }
  const bot = shown;
  const heldBy = servedElsewhere(view, bot);
  const here = hereLabel();
  const switcher = <BotSwitcher view={view} shownId={bot.id} directory={directory} onChanged={reload} here={here} />;
  // Hosted here or held by another machine: there is a supervisor to show.
  if (!idle) {
    return (
      <BotPanel key={`${bot.id}:${heldBy === null ? '' : (bot.holder?.machineId ?? heldBy)}`} botId={bot.id} botName={bot.name} heldBy={heldBy} holderId={view.registryError || view.settingsError ? undefined : bot.holder?.machineId} hereId={view.machineId} sourcesFor={sourcesFor} switcher={switcher} panel={props} />
    );
  }
  const idlePanel = (
    <div
      data-testid="supervisor-bot-idle"
      className={workspace ? 'flex min-h-0 min-w-0 flex-1 flex-col items-center justify-center gap-3 p-6 text-center' : 'flex min-h-0 flex-1 flex-col gap-2 p-3'}
    >
      {workspace ? null : switcher}
      <p role="status" className="text-sm font-medium text-foreground break-words">
        {bot.name}: {botPlace(view, bot, here)}
      </p>
      <p className="max-w-sm text-xs text-muted-foreground">
        {bot.deleted
          ? tr('Choose another bot.', '다른 봇을 선택하세요.')
          : bot.hostedHere
            ? tr('Turn it on to start it on this computer.', '이 컴퓨터에서 시작하려면 켜세요.')
            : tr('It answers once a machine hosts it. Open the bot list to host it here.', '어느 컴퓨터에서든 호스팅하면 응답합니다. 여기에서 호스팅하려면 봇 목록을 여세요.')}
      </p>
    </div>
  );
  return workspace ? (
    <EmptyWorkspace botId={bot.id} switcher={switcher} insetPx={props.trafficLightClearancePx}>{idlePanel}</EmptyWorkspace>
  ) : (
    idlePanel
  );
}

const UNLISTED_BOT = 'unlisted';

/** The panel of the bot this computer hosts, while the list cannot say which one that is. */
function UnlistedPanel({ panel }: { panel: SupervisorPanelHostProps }) {
  const given = panel.chatClient;
  const chatClient = useMemo(() => ({ ...(given ?? createSupervisorChatClient(desktopChatTransport())), botId: UNLISTED_BOT }), [given]);
  return <SupervisorPanelHost {...panel} chatClient={chatClient} />;
}

function BotPanel({
  botId,
  botName,
  heldBy,
  holderId,
  hereId,
  sourcesFor,
  switcher,
  panel,
}: {
  botId: string;
  botName: string;
  heldBy: string | null;
  holderId: string | undefined;
  hereId: string | null;
  sourcesFor: typeof desktopBotSources;
  switcher: SupervisorPanelHostProps['switcher'];
  panel: SupervisorPanelHostProps;
}) {
  // The sidebar keeps the panel mounted while it shows something else: polling stops then.
  const visible = useRef(true);
  visible.current = useContext(SidebarSupervisorVisibilityContext);
  const sources = useMemo(() => sourcesFor(botId, botName, heldBy, () => visible.current), [sourcesFor, botId, botName, heldBy]);
  // What was typed while the list could not name this computer's bot is this bot's, once it is known.
  useBotDraftCarry(UNLISTED_BOT, heldBy === null ? botId : null);
  return <SupervisorPanelHost {...panel} {...sources} bot={{ name: botName, heldBy, holderId, hereId }} switcher={switcher} />;
}
