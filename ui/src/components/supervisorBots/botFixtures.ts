import type { BotAction, BotDirectory, BotOutcome, BotsView, BotWork, SupervisorBot } from "../../lib/supervisorBots";

export function botFixture(over: Partial<SupervisorBot> & { id: string }): SupervisorBot {
  return { name: over.id, holder: null, hostedBy: [], hostedHere: false, deleted: false, warning: null, ...over };
}

/** This machine hosts and holds the default bot; another one holds "work". */
export function twoBots(over: Partial<BotsView> = {}): BotsView {
  return {
    machineId: "mac",
    hostedBot: "default",
    bots: [
      botFixture({ id: "default", name: "Default", holder: { machineId: "mac", label: "Mac" }, hostedBy: ["mac"], hostedHere: true }),
      botFixture({ id: "work", name: "Work", holder: { machineId: "box", label: "omarchy" }, hostedBy: ["box"] }),
    ],
    registryError: null,
    settingsError: null,
    ...over,
  };
}

export function fakeDirectory(view: BotsView, answer: (action: BotAction) => BotOutcome = () => ({ ok: true, notes: [], botId: null }), work: (bot: SupervisorBot) => Promise<BotWork | null> = async () => null) {
  const runs: BotAction[] = [];
  let lists = 0;
  const directory: BotDirectory = {
    list: async () => {
      lists += 1;
      return view;
    },
    run: async (action) => {
      runs.push(action);
      return answer(action);
    },
    machines: async () => [
      { id: "mac", label: "This computer" },
      { id: "box", label: "omarchy" },
    ],
    work,
    subscribe: () => () => undefined,
  };
  return { directory, runs, lists: () => lists };
}
