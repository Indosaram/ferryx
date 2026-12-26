import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";

import { createSupervisorStore, EMPTY_SNAPSHOT } from "../../lib/supervisor";
import { createSupervisorChatClient } from "../../lib/supervisorChat";
import { createFakeChatTransport } from "../../lib/supervisorChatFake";
import { resetSelectedBotForTest, selectBot } from "../../lib/supervisorBots";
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
  const transport = createFakeChatTransport();
  for (const threadId of ["thr-latest", "thr-older"]) await transport.run({ op: "createThread", input: { threadId, title: threadId } });
  transport.state.threads = [...transport.state.threads].sort((a, b) => a.threadId.localeCompare(b.threadId));
  const chat = createSupervisorChatClient(transport);
  const { sourcesFor } = sources(() => Promise.resolve(quiet));
  // Null: this computer holds the bot, and its hub names no holder.
  const hubOf = (holderMachineId: string | null) => ({
    ...EMPTY_SNAPSHOT,
    hub: {
      available: true,
      running: false,
      role: holderMachineId ? ("standby" as const) : ("holder" as const),
      holderMachineId,
      holderLabel: holderMachineId,
      holderPaired: true,
      holderPairing: "paired" as const,
      holderView: holderMachineId ? { reachedAtMs: 1, error: null } : undefined,
    },
  });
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
  const setup = (machineId: string, named: string | null = machineId) => {
    const { bots, ...view } = twoBots();
    const work = botFixture({ id: "work", holder: { machineId, label: machineId }, hostedBy: ["mac", machineId], hostedHere: true });
    return { directory: fakeDirectory({ ...view, bots: [bots[0]!, work] }).directory, sourcesFor: sourcesNaming(named) };
  };
  const hosts = { box: setup("box"), nas: setup("nas"), takenOver: setup("nas", null) };
  const host = (holder: keyof typeof hosts) => <SupervisorBotHost onFocusSession={vi.fn()} {...hosts[holder]} />;
  const picker = () => screen.getByTestId("chat-thread-picker");
  const openOlder = async () => {
    await waitFor(() => expect(picker()).toHaveTextContent("thr-latest"));
    fireEvent.click(picker());
    fireEvent.click(screen.getAllByTestId("chat-thread-row").find((row) => row.dataset.threadId === "thr-older")!);
    await waitFor(() => expect(picker()).toHaveTextContent("thr-older"));
  };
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
