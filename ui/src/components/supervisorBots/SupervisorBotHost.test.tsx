import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";

import { createSupervisorStore, EMPTY_SNAPSHOT, setSupervisorSnapshotForTest, type SupervisorSnapshot } from "../../lib/supervisor";
import { createSupervisorChatClient, type SupervisorChatClient } from "../../lib/supervisorChat";
import { createFakeChatTransport } from "../../lib/supervisorChatFake";
import { resetSelectedBotForTest, selectBot, type BotDirectory, type BotsView } from "../../lib/supervisorBots";
import type { DesktopBotSources } from "../../lib/supervisorDesktopBot";
import type { PanelSnapshot } from "../../lib/supervisorPanel/contract";
import { panelSnapshotFixture } from "../../lib/supervisorPanel/fixtures";
import { revokeDrafts } from "../../remote/chat/composer/draftStorage";
import { botFixture, fakeDirectory, twoBots } from "./botFixtures";
import { SupervisorBotHost } from "./SupervisorBotHost";

afterEach(() => {
  cleanup();
  revokeDrafts(localStorage);
  resetSelectedBotForTest();
  setSupervisorSnapshotForTest(EMPTY_SNAPSHOT);
  localStorage.clear();
});

const quiet: PanelSnapshot = { ...panelSnapshotFixture, decisions: [], handling: [] };

function sources(load: (botId: string) => Promise<PanelSnapshot>) {
  const built: string[] = [];
  const sourcesFor = (botId: string): DesktopBotSources => {
    built.push(botId);
    return {
      store: createSupervisorStore(botId),
      load: () => load(botId),
      subscribe: async () => () => undefined,
      actionsFor: (input: Parameters<DesktopBotSources["actionsFor"]>[0]) => ({
        answer: vi.fn(async () => ({ ok: true }) as const),
        setPaused: vi.fn(async () => ({ ok: true }) as const),
        setLanePaused: vi.fn(async () => ({ ok: true }) as const),
        converse: vi.fn(async () => ({ ok: true }) as const),
        stop: vi.fn(async () => ({ ok: true }) as const),
        undo: vi.fn(async () => ({ ok: true }) as const),
        turnOn: vi.fn(async () => ({ ok: true }) as const),
        openSession: input.openSession,
      }),
    } as unknown as DesktopBotSources;
  };
  return { sourcesFor, built };
}

/** The hub of a standby for `holderMachineId`. Null: this computer holds the bot, and its hub names no holder. */
function hubOf(holderMachineId: string | null): SupervisorSnapshot {
  return {
    ...EMPTY_SNAPSHOT,
    hub: {
      available: true,
      running: false,
      role: holderMachineId ? "standby" : "holder",
      holderMachineId,
      holderLabel: holderMachineId,
      holderPaired: true,
      holderPairing: "paired",
      holderView: holderMachineId ? { reachedAtMs: 1, error: null } : undefined,
    },
  };
}

/** A chat with an older and a latest thread. */
async function twoThreads() {
  const transport = createFakeChatTransport();
  for (const threadId of ["thr-latest", "thr-older"]) await transport.run({ op: "createThread", input: { threadId, title: threadId } });
  transport.state.threads = [...transport.state.threads].sort((a, b) => a.threadId.localeCompare(b.threadId));
  return createSupervisorChatClient(transport);
}

const picker = () => screen.getByTestId("chat-thread-picker");
const shows = (threadId: string) => waitFor(() => expect(picker()).toHaveTextContent(threadId));

async function openOlder() {
  await shows("thr-latest");
  fireEvent.click(picker());
  fireEvent.click(screen.getAllByTestId("chat-thread-row").find((row) => row.dataset.threadId === "thr-older")!);
  await shows("thr-older");
}

/** The bot list of this computer, which hosts `botId`; `holder` runs it. */
function hostedHere(botId: string, holder: string): BotDirectory {
  const { bots, ...view } = twoBots();
  const hosted = botFixture({ id: botId, holder: { machineId: holder, label: holder }, hostedBy: ["mac", holder], hostedHere: true });
  return fakeDirectory({ ...view, hostedBot: botId, bots: [...bots.filter((bot) => bot.id !== botId), hosted] }).directory;
}

// The default bot's read is still under way when the owner switches: its decisions must not
// appear under "work".
it("drops a read of the previous bot that lands after switching", async () => {
  let answerDefault!: (snapshot: PanelSnapshot) => void;
  const slow = new Promise<PanelSnapshot>((resolve) => {
    answerDefault = resolve;
  });
  const { sourcesFor, built } = sources((botId) => (botId === "default" ? slow : Promise.resolve(quiet)));
  const { directory } = fakeDirectory(twoBots());
  await act(async () => {
    render(<SupervisorBotHost onFocusSession={vi.fn()} directory={directory} sourcesFor={sourcesFor} />);
  });
  await act(async () => selectBot("work"));
  await act(async () => {
    answerDefault(panelSnapshotFixture);
    await slow;
  });
  expect(built).toEqual(["default", "work"]);
  expect(screen.queryAllByTestId("decision-card")).toHaveLength(0);
});

// The voice call reaches only this computer's hub, so on another machine's bot it would be dead.
it("offers no voice call for a bot another machine holds", async () => {
  const { sourcesFor } = sources(() => Promise.resolve(quiet));
  const { directory } = fakeDirectory(twoBots());
  await act(async () => {
    render(<SupervisorBotHost layout="workspace" onFocusSession={vi.fn()} directory={directory} sourcesFor={sourcesFor} />);
  });
  const call = () => screen.queryByRole("button", { name: "Start a voice call with the supervisor" });
  expect(call()).not.toBeNull();
  await act(async () => selectBot("work"));
  expect(call()).toBeNull();
});

// A bot on another machine has no holder view here: without its own refused read the panel would
// stay writable with no reason shown.
it("says why a bot on an unreachable machine is read-only", async () => {
  const { sourcesFor } = sources((botId) =>
    botId === "default" ? Promise.resolve(quiet) : Promise.reject({ code: "SUPERVISOR_HOLDER_UNREACHABLE", message: "omarchy did not answer" }),
  );
  const { directory } = fakeDirectory(twoBots());
  await act(async () => {
    render(<SupervisorBotHost layout="workspace" onFocusSession={vi.fn()} directory={directory} sourcesFor={sourcesFor} />);
  });
  await act(async () => selectBot("work"));
  expect(screen.getByTestId("supervisor-holder-banner").getAttribute("data-code")).toBe("SUPERVISOR_HOLDER_UNREACHABLE");
  // Nothing was read from it, so whether its supervisor is on is not known.
  expect(screen.queryByRole("button", { name: "Turn on" })).toBeNull();
});

// What was typed for one bot would otherwise be sent to the next one.
it("does not carry a draft from one bot to another", async () => {
  const { sourcesFor } = sources(() => Promise.resolve(quiet));
  const { directory } = fakeDirectory(twoBots());
  await act(async () => {
    render(<SupervisorBotHost onFocusSession={vi.fn()} directory={directory} sourcesFor={sourcesFor} />);
  });
  const box = () => screen.getByRole("textbox", { name: "Tell the supervisor anything" }) as HTMLTextAreaElement;
  fireEvent.change(box(), { target: { value: "only for the default bot" } });
  await act(async () => selectBot("work"));
  expect(box().value).toBe("");
});

// The panel is drawn anew for the other computer; what is being written belongs to the bot.
it("keeps the message being written when a bot moves between two other computers", async () => {
  const transport = createFakeChatTransport();
  const chat = createSupervisorChatClient(transport);
  const { sourcesFor } = sources(() => Promise.resolve(quiet));
  const withChat = (botId: string, _name: string, heldBy: string | null) =>
    ({ ...sourcesFor(botId), chatClient: { ...chat, botId, ...(heldBy ? { computer: heldBy } : {}) } }) as DesktopBotSources;
  const heldBy = (machineId: string) => {
    const view = twoBots();
    const work = botFixture({ id: "work", name: "Work", holder: { machineId, label: machineId }, hostedBy: [machineId] });
    return fakeDirectory({ ...view, bots: [view.bots[0]!, work] }).directory;
  };
  const host = (machineId: string) => <SupervisorBotHost onFocusSession={vi.fn()} directory={directories[machineId]!} sourcesFor={withChat} />;
  const directories: Record<string, ReturnType<typeof heldBy>> = { box: heldBy("box"), nas: heldBy("nas") };
  const view = render(host("box"));
  await act(async () => selectBot("work"));
  const input = await screen.findByTestId<HTMLTextAreaElement>("chat-composer-input");
  fireEvent.change(input, { target: { value: "half a message" } });
  fireEvent.change(screen.getByTestId("chat-composer-file-input"), { target: { files: [new File(["png"], "shot.png", { type: "image/png" })] } });
  await screen.findByTestId("chat-composer-attachment");

  view.rerender(host("nas"));

  await waitFor(() => {
    expect(screen.getByTestId("chat-composer-input")).not.toBe(input);
    expect(screen.getByTestId("chat-composer-input")).toHaveValue("half a message");
  });
  expect(screen.getByTestId("chat-composer-attachment")).toHaveTextContent("shot.png");
});

// The new computer's panel is read before its chat is drawn.
it("keeps the thread being read when a bot moves between two other computers", async () => {
  const transport = createFakeChatTransport();
  for (const threadId of ["thr-latest", "thr-older"]) await transport.run({ op: "createThread", input: { threadId, title: threadId } });
  transport.state.threads = [...transport.state.threads].sort((a, b) => a.threadId.localeCompare(b.threadId));
  const chat = createSupervisorChatClient(transport);
  const { sourcesFor } = sources(() => Promise.resolve(quiet));
  const withChat = (botId: string, _name: string, heldBy: string | null) =>
    ({ ...sourcesFor(botId), chatClient: { ...chat, botId, ...(heldBy ? { computer: heldBy } : {}) } }) as DesktopBotSources;
  const heldBy = (machineId: string) => {
    const { bots, ...view } = twoBots();
    return fakeDirectory({ ...view, bots: [bots[0]!, botFixture({ id: "work", holder: { machineId, label: machineId }, hostedBy: [machineId] })] }).directory;
  };
  const directories = { box: heldBy("box"), nas: heldBy("nas") };
  const host = (machineId: keyof typeof directories) => <SupervisorBotHost onFocusSession={vi.fn()} directory={directories[machineId]} sourcesFor={withChat} />;
  const view = render(host("box"));
  await act(async () => selectBot("work"));
  const picker = () => screen.getByTestId("chat-thread-picker");
  await waitFor(() => expect(picker()).toHaveTextContent("thr-latest"));
  const surface = picker();
  fireEvent.click(picker());
  fireEvent.click(screen.getAllByTestId("chat-thread-row").find((row) => row.dataset.threadId === "thr-older")!);
  await waitFor(() => expect(picker()).toHaveTextContent("thr-older"));

  view.rerender(host("nas"));

  await waitFor(() => expect(picker()).not.toBe(surface));
  await waitFor(() => expect(picker()).toHaveTextContent("thr-older"));
});

// This computer hosts the bot too, and its hub names the holder only after the panel is drawn.
it("opens the latest thread when the owner returns to a bot this computer stands by for", async () => {
  const chat = await twoThreads();
  const { sourcesFor } = sources(() => Promise.resolve(quiet));
  let shownStore = createSupervisorStore("work");
  const sourcesNaming = (holderMachineId: string | null) => (botId: string) => {
    const store = createSupervisorStore(botId);
    shownStore = store;
    const load = async () => {
      if (store.getSnapshot() === EMPTY_SNAPSHOT) store.publish(hubOf(holderMachineId));
      return quiet;
    };
    return { ...sourcesFor(botId), store, load, chatClient: { ...chat, botId } } as DesktopBotSources;
  };
  const setup = (machineId: string, named: string | null = machineId) => ({ directory: hostedHere("work", machineId), sourcesFor: sourcesNaming(named) });
  const hosts = { box: setup("box"), nas: setup("nas"), takenOver: setup("nas", null) };
  const host = (holder: keyof typeof hosts) => <SupervisorBotHost onFocusSession={vi.fn()} {...hosts[holder]} />;
  selectBot("work");
  const view = render(host("box"));
  await openOlder();

  view.rerender(<div />);
  view.rerender(host("box"));
  await openOlder();

  view.rerender(<div />);
  view.rerender(host("nas"));
  await waitFor(() => expect(picker()).toHaveTextContent("thr-older"));

  // The hub names the next holder while the bot list still says the previous one.
  const surface = picker();
  act(() => shownStore.publish(hubOf("tower")));
  await waitFor(() => expect(picker()).not.toBe(surface));
  await waitFor(() => expect(picker()).toHaveTextContent("thr-older"));

  // This computer takes the bot over while the bot list still says the previous holder.
  view.rerender(<div />);
  view.rerender(host("nas"));
  await waitFor(() => expect(picker()).toHaveTextContent("thr-older"));
  view.rerender(<div />);
  view.rerender(host("takenOver"));
  await waitFor(() => expect(picker()).toHaveTextContent("thr-older"));
});

/** The host of an owner who never chose a bot; `hub` is what this computer's hub says in both panels. */
async function hostOf(sendTurn?: SupervisorChatClient["sendTurn"]) {
  const made = await twoThreads();
  const chat = sendTurn ? { ...made, sendTurn } : made;
  const { sourcesFor } = sources(() => Promise.resolve(quiet));
  let store = createSupervisorStore("default");
  let hub = hubOf(null);
  const named = (botId: string) => {
    store = createSupervisorStore(botId);
    store.publish(hub);
    return { ...sourcesFor(botId), store, chatClient: { ...chat, botId } } as DesktopBotSources;
  };
  const { load, subscribe, actionsFor } = sourcesFor("default");
  const panel = { onFocusSession: vi.fn(), load, subscribe, actionsFor, chatClient: chat, sourcesFor: named };
  const view = render(<div />);
  const visit = (directory: BotDirectory, says: SupervisorSnapshot = hubOf(null)) => {
    hub = says;
    view.rerender(<div />);
    setSupervisorSnapshotForTest(says);
    view.rerender(<SupervisorBotHost {...panel} directory={directory} />);
  };
  return { visit, publish: (says: SupervisorSnapshot) => act(() => store.publish(says)) };
}

/** `directory` whose first list fails; `readAgain` reads it as a change of the bots does. */
function failingFirst(directory: BotDirectory) {
  let onChange: () => void = () => undefined;
  const list = vi.fn(directory.list).mockRejectedValueOnce(new Error("offline"));
  const subscribe = (listener: () => void) => {
    onChange = listener;
    return () => undefined;
  };
  return { directory: { ...directory, list, subscribe }, readAgain: () => act(async () => onChange()) };
}

const loadingBot = () => screen.queryByTestId("supervisor-bot-loading");
const NO_HUB: SupervisorSnapshot = { ...EMPTY_SNAPSHOT, hub: { available: false, running: false, error: "no answer" } };

// A panel under a guessed name would keep the conversation under another bot than the one it is.
it.each(["default", "work"])("shows no panel until the list names the hosted bot (%s)", async (botId) => {
  const { visit } = await hostOf();
  const visitSlowly = async (holder: string, says: SupervisorSnapshot) => {
    const directory = hostedHere(botId, holder);
    let answer!: () => void;
    const answered = new Promise<void>((resolve) => {
      answer = resolve;
    });
    visit({ ...directory, list: () => answered.then(directory.list) }, says);
    expect(loadingBot()).not.toBeNull();
    expect(screen.queryByTestId("supervisor-panel")).toBeNull();
    await act(async () => answer());
    expect(loadingBot()).toBeNull();
  };
  await visitSlowly("mac", hubOf(null));
  await openOlder();
  // Nothing changed computers.
  await visitSlowly("mac", hubOf(null));
  await openOlder();
  // Another computer took the bot over.
  await visitSlowly("nas", hubOf("nas"));
  await shows("thr-older");
});

it("draws a usable panel when the first list takes too long", async () => {
  const { visit } = await hostOf();
  vi.useFakeTimers();
  try {
    visit({ ...hostedHere("work", "mac"), list: () => new Promise(() => undefined) });
    expect(loadingBot()).not.toBeNull();
    await act(async () => void (await vi.advanceTimersByTimeAsync(3_000)));
    expect(loadingBot()).toBeNull();
    expect(screen.getByTestId("supervisor-panel")).toBeInTheDocument();
  } finally {
    vi.useRealTimers();
  }
});

it("gives what was written while the list could not be read to the bot it turns out to be", async () => {
  const { visit } = await hostOf();
  const { directory, readAgain } = failingFirst(hostedHere("work", "mac"));
  visit(directory);
  await openOlder();
  const unnamed = picker();
  fireEvent.change(screen.getByTestId("chat-composer-input"), { target: { value: "half a message" } });
  fireEvent.change(screen.getByTestId("chat-composer-file-input"), { target: { files: [new File(["png"], "shot.png", { type: "image/png" })] } });
  await screen.findByTestId("chat-composer-attachment");

  await readAgain();
  await waitFor(() => expect(picker()).not.toBe(unnamed));
  await shows("thr-older");
  expect(screen.getByTestId("chat-composer-input")).toHaveValue("half a message");
  expect(screen.getByTestId("chat-composer-attachment")).toHaveTextContent("shot.png");
});

it("brings a thread left before the list landed back only for what is unsent in it", async () => {
  const { visit } = await hostOf();
  const hosted = hostedHere("work", "mac");
  visit(failingFirst(hosted).directory);
  await openOlder();
  visit(hosted);
  await shows("thr-latest");

  // The list lands in a later visit, which showed the latest thread.
  visit(failingFirst(hosted).directory);
  await openOlder();
  const { directory, readAgain } = failingFirst(hosted);
  visit(directory);
  await shows("thr-latest");
  const unnamed = picker();
  await readAgain();
  await waitFor(() => expect(picker()).not.toBe(unnamed));
  await shows("thr-latest");

  visit(failingFirst(hosted).directory);
  await openOlder();
  fireEvent.change(screen.getByTestId("chat-composer-input"), { target: { value: "half a message" } });
  visit(hosted);
  await shows("thr-older");
  expect(screen.getByTestId("chat-composer-input")).toHaveValue("half a message");
});

it("gives a message refused after the list landed back to the bot it was written for", async () => {
  let refuse!: () => void;
  const sendTurn = vi.fn<SupervisorChatClient["sendTurn"]>(
    () => new Promise((resolve) => {
      refuse = () => resolve({ ok: false, error: { code: "THREAD_BUSY", message: "busy", status: null, holderMachineId: null, holderLabel: null } });
    }),
  );
  const { visit } = await hostOf(sendTurn);
  const hosted = hostedHere("work", "mac");
  const { directory, readAgain } = failingFirst(hosted);
  visit(directory);
  await openOlder();
  const unnamed = picker();
  fireEvent.change(screen.getByTestId("chat-composer-input"), { target: { value: "try this" } });
  fireEvent.click(screen.getByTestId("chat-send"));
  await waitFor(() => expect(sendTurn).toHaveBeenCalled());

  await readAgain();
  await waitFor(() => expect(picker()).not.toBe(unnamed));
  await act(async () => refuse());
  visit(hosted);
  await waitFor(() => expect(screen.getByTestId("chat-composer-input")).toHaveValue("try this"));
  await shows("thr-older");
});

// The bot list names the previous holder: only the hub tells that this computer took the bot over.
it("decides which thread to open at the first good answer of the hub", async () => {
  const { visit, publish } = await hostOf();
  const directory = hostedHere("work", "nas");
  visit(directory, hubOf("nas"));
  await openOlder();

  visit(directory, NO_HUB);
  await shows("thr-latest");
  publish(hubOf(null));
  await shows("thr-older");

  // What the owner picked before the answer stays.
  visit(directory, hubOf("nas"));
  await shows("thr-older");
  visit(directory, NO_HUB);
  await shows("thr-latest");
  fireEvent.click(picker());
  fireEvent.click(screen.getAllByTestId("chat-thread-row").find((row) => row.dataset.threadId === "thr-latest")!);
  publish(hubOf(null));
  expect(picker()).toHaveTextContent("thr-latest");
});

// A holder remembered from an earlier list may have been replaced since.
it("brings the older thread back when the list tells that another computer took the bot", async () => {
  const { visit } = await hostOf();
  const heldBy = (machineId: string, over: Partial<BotsView> = {}) => {
    const { bots, ...view } = twoBots();
    return fakeDirectory({ ...view, bots: [bots[0]!, botFixture({ id: "work", holder: { machineId, label: machineId }, hostedBy: [machineId] })], ...over });
  };
  selectBot("work");
  visit(heldBy("box").directory);
  await openOlder();
  const { directory, readAgain } = failingFirst(heldBy("nas").directory);
  visit(directory);
  await shows("thr-latest");
  await readAgain();
  await shows("thr-older");
});

// The panel's read can land before the hub's, while the list still names the previous holder.
it("draws the chat of a bot hosted here once its hub has answered", async () => {
  const chat = await twoThreads();
  const load = vi.fn(async () => quiet);
  const { sourcesFor } = sources(load);
  const directory = hostedHere("work", "nas");
  let store = createSupervisorStore("work");
  const unanswered = (botId: string) => {
    const made = createSupervisorStore(botId);
    store = { ...made, awaitingFirst: () => made.getSnapshot() === EMPTY_SNAPSHOT };
    return { ...sourcesFor(botId), store, chatClient: { ...chat, botId } } as DesktopBotSources;
  };
  selectBot("work");
  const view = render(<div />);
  const visit = async (holder: string | null) => {
    view.rerender(<div />);
    load.mockClear();
    view.rerender(<SupervisorBotHost onFocusSession={vi.fn()} directory={directory} sourcesFor={unanswered} />);
    await waitFor(() => expect(load).toHaveBeenCalled());
    await act(async () => void (await load.mock.results[0]!.value));
    expect(screen.queryByTestId("chat-thread-picker")).toBeNull();
    act(() => store.publish(hubOf(holder)));
  };
  await visit("nas");
  await openOlder();
  await visit(null);
  await shows("thr-older");
  await visit(null);
  await shows("thr-latest");
});

// Without the list it is not known which machine this is, so the last known holder tells of no move.
it.each([
  ["its hub holds the bot", hubOf(null)],
  ["its hub cannot be read either", { ...EMPTY_SNAPSHOT, hub: { available: false, running: false, error: "no answer" } }],
])("opens the latest thread when the bot list cannot be read and %s", async (_case, hub) => {
  const chat = await twoThreads();
  const { sourcesFor } = sources(() => Promise.resolve(quiet));
  const answering = (snapshot: SupervisorSnapshot) => (botId: string) => {
    const store = createSupervisorStore(botId);
    store.publish(snapshot);
    return { ...sourcesFor(botId), store, chatClient: { ...chat, botId } } as DesktopBotSources;
  };
  const directory = hostedHere("work", "mac");
  const unreadable: BotDirectory = { ...directory, list: () => Promise.reject(new Error("offline")) };
  const [first, second] = [answering(hubOf(null)), answering(hub)];
  selectBot("work");
  const view = render(<SupervisorBotHost onFocusSession={vi.fn()} directory={directory} sourcesFor={first} />);
  await openOlder();
  view.rerender(<div />);
  view.rerender(<SupervisorBotHost onFocusSession={vi.fn()} directory={unreadable} sourcesFor={second} />);
  await shows("thr-latest");
});
