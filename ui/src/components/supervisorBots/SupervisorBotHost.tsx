// The desktop supervisor panel for the chosen bot. The one guard against an answer of one bot
// showing under, or being sent to, another is here: the panel is keyed by the bot and where it is
// served, so switching unmounts everything read for the previous one (chats, drafts, memory,
// goals, approvals, live updates), and every command of the new panel names its own bot.
import { useMemo, useContext, useRef } from 'react';
import { SidebarSupervisorVisibilityContext } from '../sidebar/SidebarView';

import { desktopBotDirectory, desktopBotSources } from '../../lib/supervisorDesktopBot';
import {
  DEFAULT_BOT_ID,
  botPlace,
  heldElsewhere,
  holderLabel,
  shownBot,
  useSelectedBot,
  useSupervisorBots,
  type BotDirectory,
  type BotsView,
  type SupervisorBot,
} from '../../lib/supervisorBots';
import { chatView, useServing, useUnlistedConversation } from '../supervisorChat/composerKeep';
import { SupervisorPanelHost, type SupervisorPanelHostProps } from '../supervisorPanel/SupervisorPanelHost';
import { BotSwitcher } from './BotSwitcher';

const HERE = 'this computer';

export type SupervisorBotHostProps = SupervisorPanelHostProps & {
  /** Test seams; the defaults talk to the daemon. */
  directory?: BotDirectory;
  sourcesFor?: typeof desktopBotSources;
};

/** The other machine that holds `bot`, or null when this daemon serves it. */
function servedElsewhere(view: BotsView, bot: SupervisorBot): string | null {
  return !bot.hostedHere && heldElsewhere(view, bot) ? holderLabel(bot) : null;
}

export function SupervisorBotHost({ directory = desktopBotDirectory, sourcesFor = desktopBotSources, ...props }: SupervisorBotHostProps) {
  const { view, loading, reload } = useSupervisorBots(directory);
  const selected = useSelectedBot();
  const shown = view ? shownBot(view, selected) : null;
  const idle = view !== null && shown !== null && (shown.deleted || (!shown.hostedHere && servedElsewhere(view, shown) === null));
  // A list that could not be read does not tell that nobody serves the bot.
  const nobody = idle && (shown?.deleted || !view?.registryError);
  // A remembered choice waits for the list: the hosted bot is never shown in its place.
  const waiting = shown === null && loading && selected !== null;
  const chat = chatView('desktop', props.layout !== 'workspace');
  useServing(shown?.id ?? DEFAULT_BOT_ID, chat, nobody ? 'nobody' : null);
  useUnlistedConversation(shown?.id ?? DEFAULT_BOT_ID, chat, shown === null && !waiting);
  if (!view || !shown) {
    return waiting ? (
      <div data-testid="supervisor-bot-loading" role="status" className="flex-1 p-4 text-xs text-muted-foreground">
        Loading supervisor…
      </div>
    ) : (
      <SupervisorPanelHost key="hosted" {...props} />
    );
  }
  const bot = shown;
  const heldBy = servedElsewhere(view, bot);
  const switcher = <BotSwitcher view={view} shownId={bot.id} directory={directory} onChanged={reload} here={HERE} />;
  // Hosted here or held by another machine: there is a supervisor to show.
  if (!idle) {
    return (
      <BotPanel key={`${bot.id}:${heldBy === null ? '' : (bot.holder?.machineId ?? heldBy)}`} botId={bot.id} botName={bot.name} heldBy={heldBy} holderId={bot.holder?.machineId} hereId={view.machineId} sourcesFor={sourcesFor} switcher={switcher} panel={props} />
    );
  }
  return (
    <div
      data-testid="supervisor-bot-idle"
      className={props.layout === 'workspace' ? 'flex min-h-0 min-w-0 flex-1 flex-col items-center justify-center gap-3 bg-background p-6 text-center' : 'flex min-h-0 flex-1 flex-col gap-2 p-3'}
    >
      {switcher}
      <p role="status" className="text-sm font-medium text-foreground break-words">
        {bot.name}: {botPlace(view, bot, HERE)}
      </p>
      <p className="max-w-sm text-xs text-muted-foreground">
        {bot.deleted ? 'Choose another bot.' : bot.hostedHere ? 'Turn it on to start it on this computer.' : 'It answers once a machine hosts it. Open the bot list to host it here.'}
      </p>
    </div>
  );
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
  return <SupervisorPanelHost {...panel} {...sources} bot={{ name: botName, heldBy, holderId, hereId }} switcher={switcher} />;
}
