import { act, cleanup, fireEvent, render, renderHook, screen, waitFor } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";

import { BotSwitcher } from "../../components/supervisorBots/BotSwitcher";
import { botWorkOf, resetSelectedBotForTest, selectBot } from "../../lib/supervisorBots";
import { panelSnapshotFixture } from "../../lib/supervisorPanel/fixtures";
import { createSupervisorFrameBus } from "../home/machineSupervisorSources";
import type { SupervisorMachineView } from "../home/phoneHomeModel";
import type { SupervisorFetch, SupervisorHttpResponse } from "../remoteSupervisor";
import { BOT_LIST_PATIENCE_MS, botScopedFetch, usePhoneBots } from "./phoneBots";
import { usePhonePanel } from "./usePhonePanel";

afterEach(() => {
  cleanup();
  vi.useRealTimers();
  resetSelectedBotForTest();
  localStorage.clear();
});

const ok = (body: unknown): SupervisorHttpResponse => ({ status: 200, body: JSON.stringify(body) });
const machine = (machineId: string): SupervisorMachineView => ({ machineId, label: machineId, state: "ok", snapshot: null, error: null });
const panelRoutes: SupervisorFetch = async (path) => {
  if (path.startsWith("/api/v1/supervisor/prs")) return ok({ prs: [], outage: null, refreshedAtMs: 1 });
  if (path.startsWith("/api/v1/supervisor/transcript")) return ok({ messages: [], nextCursor: 0, hasMore: false });
  return ok(panelSnapshotFixture);
};

const bot = (supervisorId: string, holder: string | null, hostedBy: string[]) => ({
  supervisorId,
  name: supervisorId,
  holder: holder ? { machineId: holder, label: holder } : null,
  hostedBy,
  hostedHere: hostedBy.includes("mac"),
});

function listing(bots: unknown[]): SupervisorFetch {
  return vi.fn(async () => ok({ machineId: "mac", hostedBot: "default", bots }));
}

it("names the bot on supervisor routes only, with one function per bot", async () => {
  const fetchLike = vi.fn<SupervisorFetch>(async () => ok({}));
  const named = botScopedFetch(fetchLike, "work");
  await named("/api/v1/supervisor/panel");
  await named("/api/v1/supervisor/transcript?cursor=0");
  await named("/api/v1/supervisor/bots");
  await named("/api/v1/capabilities");
  expect(fetchLike.mock.calls.map(([path]) => path)).toEqual([
    "/api/v1/supervisor/panel?supervisorId=work",
    "/api/v1/supervisor/transcript?cursor=0&supervisorId=work",
    "/api/v1/supervisor/bots",
    "/api/v1/capabilities",
  ]);
  expect(botScopedFetch(fetchLike, "work")).toBe(named);
});

// A queued send or memory write on a computer that hosts another bot would file it under that bot.
it("serves a bot from its holder and lets chat queue only on computers that host it", async () => {
  const fetchLike = listing([bot("default", "mac", ["mac"]), bot("work", "box", ["box", "spare"])]);
  const bus = createSupervisorFrameBus();
  const machines = [machine("mac"), machine("box"), machine("spare")];
  const fetchFor = () => fetchLike;
  selectBot("work");
  const { result } = renderHook(() => usePhoneBots({ enabled: true, machines, holderId: "mac", fetchFor, bus }));
  await waitFor(() => expect(result.current.servingId).toBe("box"));
  expect(result.current.chatMachines.map((item) => item.machineId)).toEqual(["box", "spare"]);
  expect(result.current.chatHolderId).toBe("box");
});

it("counts a bot's work on its own computer, naming it, and not at all when that is out of reach", async () => {
  const listed = listing([bot("default", "mac", ["mac"]), bot("work", "box", ["box"]), bot("away", "gone", ["gone"])]);
  const box = vi.fn<SupervisorFetch>(async () => ok(panelSnapshotFixture));
  const bus = createSupervisorFrameBus();
  const machines = [machine("mac"), machine("box")];
  const fetchFor = (id: string) => (id === "mac" ? listed : id === "box" ? box : null);
  const { result } = renderHook(() => usePhoneBots({ enabled: true, machines, holderId: "mac", fetchFor, bus }));
  await waitFor(() => expect(result.current.view).not.toBeNull());
  const find = (id: string) => result.current.view!.bots.find((item) => item.id === id)!;
  expect(await result.current.directory!.work(find("work"))).toEqual(botWorkOf(panelSnapshotFixture, Date.now()));
  expect(box.mock.calls.map(([path]) => path)).toEqual(["/api/v1/supervisor/panel?supervisorId=work"]);
  expect(await result.current.directory!.work(find("away"))).toBeNull();
});

it("keeps an out-of-reach bot's chat on its holder and says why it cannot be read", async () => {
  const fetchLike = listing([bot("default", "mac", ["mac"]), bot("work", "box", ["box"])]);
  const bus = createSupervisorFrameBus();
  const machines = [machine("mac")];
  const fetchFor = (id: string) => (id === "mac" ? fetchLike : null);
  selectBot("work");
  const { result } = renderHook(() => usePhoneBots({ enabled: true, machines, holderId: "mac", fetchFor, bus }));
  await waitFor(() => expect(result.current.unreadable).toContain("box"));
  expect(result.current.servingId).toBeNull();
  expect(result.current.panelOverride?.kind).toBe("ready");
  expect(result.current.chatHolderId).toBe("box");
});

it("changes nothing for an owner with only the default bot", async () => {
  const fetchLike = listing([bot("default", "mac", ["mac"])]);
  const bus = createSupervisorFrameBus();
  const machines = [machine("mac")];
  const fetchFor = () => fetchLike;
  const { result } = renderHook(() => usePhoneBots({ enabled: true, machines, holderId: "mac", fetchFor, bus }));
  await waitFor(() => expect(result.current.view).not.toBeNull());
  expect(result.current.routed).toBe(false);
  expect(result.current.fetchFor).toBe(fetchFor);
  expect(result.current.panelOverride).toBeNull();
});

// The switch leaves no newer read behind it (the new bot's computer is out of reach), so only
// the scope tells the late answer apart.
it("drops a panel answer read for the previous bot and sends none of its actions", async () => {
  let answer!: (response: SupervisorHttpResponse) => void;
  const slow = new Promise<SupervisorHttpResponse>((resolve) => {
    answer = resolve;
  });
  const fetchLike = vi.fn<SupervisorFetch>((path, init) => (path === "/api/v1/supervisor/panel" ? slow : panelRoutes(path, init)));
  const fetchFor = () => fetchLike;
  const bus = createSupervisorFrameBus();
  const { result, rerender } = renderHook(
    (input: { scope: string; hostId: string | null }) => usePhonePanel({ ...input, fetchFor, bus, enabled: true }),
    { initialProps: { scope: "default@mac", hostId: "mac" as string | null } },
  );
  const oldActions = result.current.actions;
  rerender({ scope: "work@", hostId: null });
  await act(async () => {
    answer(ok(panelSnapshotFixture));
    await slow;
  });
  expect(result.current.state.kind).toBe("loading");
  const sent = await oldActions.converse("for the default bot", []);
  expect(sent.ok).toBe(false);
  expect(fetchLike.mock.calls.some(([path]) => path === "/api/v1/supervisor/converse")).toBe(false);
});

// A list the relay could not fill holds only the default bot: the chosen one must not be left.
it("stays on the chosen bot's holder when the list could not be read in full", async () => {
  localStorage.setItem("ferryx.supervisor.bot.last", JSON.stringify(bot("work", "box", ["box"])) .replace('"supervisorId"', '"id"'));
  const fetchLike: SupervisorFetch = async () =>
    ok({ machineId: "mac", hostedBot: "default", bots: [bot("default", "mac", ["mac"])], registryError: { code: "RELAY", message: "no answer" } });
  const bus = createSupervisorFrameBus();
  const machines = [machine("mac"), machine("box")];
  const fetchFor = () => fetchLike;
  selectBot("work");
  const { result } = renderHook(() => usePhoneBots({ enabled: true, machines, holderId: "mac", fetchFor, bus }));
  await waitFor(() => expect(result.current.servingId).toBe("box"));
  expect(result.current.bot?.id).toBe("work");
});

// The listing computer could not read the registry: its own bot is not the whole account.
it("names the shown bot when a partial list holds only the default one", async () => {
  const fetchLike: SupervisorFetch = async () =>
    ok({ machineId: "mac", hostedBot: "default", bots: [bot("default", "mac", ["mac"])], registryError: { code: "RELAY", message: "no answer" } });
  const bus = createSupervisorFrameBus();
  const machines = [machine("box"), machine("mac")];
  const fetchFor = () => fetchLike;
  const { result } = renderHook(() => usePhoneBots({ enabled: true, machines, holderId: "mac", fetchFor, bus }));
  await waitFor(() => expect(result.current.routed).toBe(true));
  expect(result.current.bot?.id).toBe("default");
  expect(result.current.chatHolderId).toBe("mac");
});

it("keeps the shown bot when the listing computer disconnects, with nothing chosen", async () => {
  const bots = [bot("default", "mac", ["mac"]), bot("work", "box", ["box"])];
  const lists: Record<string, SupervisorFetch> = {
    mac: listing(bots),
    box: async () => ok({ machineId: "box", hostedBot: "work", bots }),
  };
  const bus = createSupervisorFrameBus();
  const machines = [machine("mac"), machine("box")];
  const { result, rerender } = renderHook(
    ({ online }: { online: readonly string[] }) =>
      usePhoneBots({ enabled: true, machines, holderId: "mac", fetchFor: (id) => (online.includes(id) ? lists[id] : null), bus }),
    { initialProps: { online: ["mac", "box"] as readonly string[] } },
  );
  await waitFor(() => expect(result.current.bot?.id).toBe("default"));
  rerender({ online: ["box"] });
  await waitFor(() => expect(result.current.view?.machineId).toBe("box"));
  expect(result.current.bot?.id).toBe("default");
});

// Creating a bot reads the list again while the old one is still in hand: the old list does not
// know the new bot, and must not put the hosted one back in its place.
it("keeps a just-created bot chosen until a list asked for afterwards answers", async () => {
  let bots = [bot("default", "mac", ["mac"])];
  const lists: (() => void)[] = [];
  let hold = false;
  const fetchLike: SupervisorFetch = async (_path, init) => {
    if (init?.method === "POST") {
      bots = [...bots, bot("ops", null, [])];
      return ok({ requestId: "r", outcome: "applied", bot: { supervisorId: "ops" }, bots });
    }
    if (hold) await new Promise<void>((resolve) => lists.push(resolve));
    return ok({ machineId: "mac", hostedBot: "default", bots });
  };
  const bus = createSupervisorFrameBus();
  const machines = [machine("mac")];
  const fetchFor = () => fetchLike;
  let phone!: ReturnType<typeof usePhoneBots>;
  function Harness() {
    phone = usePhoneBots({ enabled: true, machines, holderId: "mac", fetchFor, bus });
    return phone.view && phone.bot && phone.directory ? (
      <BotSwitcher view={phone.view} shownId={phone.bot.id} directory={phone.directory} onChanged={phone.reload} here={phone.here} />
    ) : null;
  }
  render(<Harness />);
  await waitFor(() => expect(phone.bot?.id).toBe("default"));
  await act(async () => {
    fireEvent.click(screen.getByTestId("supervisor-bot-switcher"));
  });
  hold = true;
  fireEvent.change(screen.getByPlaceholderText("New bot name"), { target: { value: "ops" } });
  await act(async () => {
    fireEvent.click(screen.getByRole("button", { name: "Create" }));
  });

  expect(phone.bot?.id).toBe("ops");
  expect(phone.view?.deletedBot).toBeUndefined();
  await act(async () => lists.splice(0).forEach((answer) => answer()));
  expect(phone.bot?.id).toBe("ops");
  expect(phone.view?.deletedBot).toBeUndefined();

  // Deleted elsewhere: a list asked for after the choice does drop it, and says so.
  hold = false;
  bots = [bot("default", "mac", ["mac"])];
  await act(async () => phone.reload());
  await waitFor(() => expect(phone.bot?.id).toBe("default"));
  expect(phone.view?.deletedBot).toBe("ops");
});

it("asks the only connected computer again after its list read failed", async () => {
  vi.useFakeTimers();
  let up = false;
  const fetchLike = vi.fn<SupervisorFetch>(async () => {
    if (!up) throw new Error("STREAM_CLOSED");
    return ok({ machineId: "mac", hostedBot: "default", bots: [bot("default", "mac", ["mac"]), bot("work", null, ["box"])] });
  });
  const bus = createSupervisorFrameBus();
  const machines = [machine("mac")];
  const fetchFor = () => fetchLike;
  const { result } = renderHook(() => usePhoneBots({ enabled: true, machines, holderId: null, fetchFor, bus }));
  await act(async () => vi.advanceTimersByTimeAsync(0));
  expect(result.current.view).toBeNull();
  expect(result.current.unsettled?.kind).toBe("error");
  up = true;
  await act(async () => vi.advanceTimersByTimeAsync(1_000));
  expect(result.current.view?.bots.map((item) => item.id)).toEqual(["default", "work"]);
});

it("moves on from a computer that never answers the list, and never says the supervisor is off meanwhile", async () => {
  vi.useFakeTimers();
  const silent: SupervisorFetch = () => new Promise(() => {});
  const answering = listing([bot("default", "away", ["away"])]);
  const bus = createSupervisorFrameBus();
  const machines = [machine("mac"), machine("box")];
  const fetchFor = (id: string) => (id === "mac" ? silent : id === "box" ? answering : null);
  const { result } = renderHook(() => usePhoneBots({ enabled: true, machines, holderId: null, fetchFor, bus }));
  expect(result.current.unsettled).toEqual({ kind: "loading" });
  await act(async () => vi.advanceTimersByTimeAsync(BOT_LIST_PATIENCE_MS));
  expect(result.current.here).toBe("box");
  // The only bot runs on a computer this browser cannot reach.
  expect(result.current.unsettled).toMatchObject({ kind: "error", message: expect.stringContaining("away") });
});

it("leaves the setup card to a computer without bots and to a list that names no holder", async () => {
  const bus = createSupervisorFrameBus();
  const machines = [machine("mac")];
  for (const fetchLike of [listing([bot("default", null, [])]), vi.fn<SupervisorFetch>(async () => ({ status: 404, body: "" }))]) {
    const fetchFor = () => fetchLike;
    const { result, unmount } = renderHook(() => usePhoneBots({ enabled: true, machines, holderId: null, fetchFor, bus }));
    expect(result.current.unsettled).toEqual({ kind: "loading" });
    await waitFor(() => expect(result.current.unsettled).toBeNull());
    expect(result.current.panelOverride).toBeNull();
    unmount();
  }
});
