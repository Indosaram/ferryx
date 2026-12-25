import { act, cleanup, renderHook } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";

const invoke = vi.hoisted(() => vi.fn());
vi.mock("@tauri-apps/api/core", () => ({ invoke, isTauri: () => true }));
vi.mock("@tauri-apps/api/event", () => ({ listen: vi.fn(async () => () => undefined) }));

import { botPlace, parseBotsView, shownBot, useSupervisorBots, type BotDirectory, type BotsView } from "./supervisorBots";
import { desktopBotSources } from "./supervisorDesktopBot";

afterEach(() => cleanup());

const raw = (name: string) => ({
  machineId: "mac",
  hostedBot: "default",
  bots: [
    { supervisorId: "default", name, holder: null, hostedBy: ["mac"], hostedHere: true },
    { supervisorId: "work", name: "Work", holder: { machineId: "box", label: "omarchy" }, hostedBy: ["box"] },
    { supervisorId: "idle", name: "Idle", holder: null, hostedBy: [] },
  ],
});

it("says where each bot is and falls back to the hosted one for an unknown choice", () => {
  const view = parseBotsView(raw("Default"))!;
  expect(view.bots.map((bot) => botPlace(view, bot, "This computer"))).toEqual([
    "Hosted on This computer, not started",
    "Runs on omarchy",
    "No machine hosts it",
  ]);
  expect(shownBot(view, "gone").id).toBe("default");
});

it("keeps the newest list when an older read answers last", async () => {
  const answers: ((view: BotsView) => void)[] = [];
  const directory: BotDirectory = {
    list: () => new Promise((resolve) => answers.push(resolve)),
    run: vi.fn(),
    machines: async () => [],
    work: async () => null,
    subscribe: () => () => undefined,
  };
  const { result } = renderHook(() => useSupervisorBots(directory));
  act(() => result.current.reload());
  await act(async () => answers[1](parseBotsView(raw("new"))!));
  await act(async () => answers[0](parseBotsView(raw("old"))!));
  expect(result.current.view?.bots[0].name).toBe("new");
});

// A command without the id would be answered by whichever bot this machine hosts.
it("names its bot on every desktop command of that bot's sources", async () => {
  invoke.mockResolvedValue({});
  const sources = desktopBotSources("work", "Work", "omarchy");
  expect(sources.chatClient.botId).toBe("work");
  expect(desktopBotSources("work", "Work", null).chatClient.botId).toBe("work");
  await sources.chatClient.cancelTurn("thr-1", "req-1");
  await sources.load();
  await sources.loadPrs();
  await sources.actionsFor({ openSession: () => undefined, onChanged: () => undefined }).converse("hello", []);
  await sources.triagePortFor({ onChanged: () => undefined })?.send({ op: "triage", body: {} } as never);
  const calls = invoke.mock.calls.filter(([command]) => String(command).startsWith("cmd_"));
  expect(calls.length).toBeGreaterThanOrEqual(4);
  expect(calls.filter(([, args]) => (args as { supervisorId?: string } | undefined)?.supervisorId !== "work")).toEqual([]);
});

// A poll that left before the write would answer with the state from before it.
it("reads a remote bot again after a write even while an older read is under way", async () => {
  const reads: ((value: unknown) => void)[] = [];
  invoke.mockImplementation((command: string) =>
    command === "cmd_supervisor_panel" ? new Promise((resolve) => reads.push(resolve)) : Promise.resolve({}),
  );
  const sources = desktopBotSources("work", "Work", "omarchy");
  const reloads: Promise<unknown>[] = [];
  const onChanged = () => void reloads.push(sources.load());

  const poll = sources.load();
  expect(sources.load()).toBe(poll);
  expect(reads).toHaveLength(1);

  await sources.actionsFor({ openSession: () => undefined, onChanged }).setPaused(true);
  expect(reads).toHaveLength(2);
  await sources.triagePortFor({ onChanged })?.send({ op: "triage", body: {} } as never);
  expect(reads).toHaveLength(3);

  // The older read ending does not drop the newer one that later polls share.
  reads[0]({ read: "before the write" });
  await poll;
  expect(sources.load()).toBe(reloads[1]);
  reads[1]({ read: "after the first write" });
  reads[2]({ read: "after the second write" });
  await expect(reloads[1]).resolves.toEqual({ read: "after the second write" });
  await reloads[0];
});
