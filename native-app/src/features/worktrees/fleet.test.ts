import { createLink, type Link } from "../../connection/link";
import { deferred, fakeAccess, fakeApp, fakeNetwork, manualClock, settle } from "../../connection/testing/fakes";
import type { ResponseLike, Target } from "../../connection/types";
import type { Machine } from "../machines/machine";
import type { RosterState } from "../machines/roster";
import { createFleet, type FleetState, KEEP_MS, SLOW_MS, TOGETHER_MS, WATCH_MS } from "./fleet";
import type { WorktreeNode } from "./shared";
import { answer, project, refusal, worktree, worktreeComputer } from "./testing";

const LANE = "/api/v1/workspace/worktrees/lane";
type Studio = ReturnType<typeof worktreeComputer>;

beforeEach(() => void jest.spyOn(console, "warn").mockImplementation(() => undefined));
afterEach(() => jest.restoreAllMocks());

const machine = (name: string, more: Partial<Machine> = {}): Machine => ({
  key: `account:${name}`, name, target: { kind: "account", machineId: name, name }, listed: true, lastUsed: false, phase: { name: "connected" }, route: "relay", latencyMs: 1, agents: null, ...more,
});

/** The store over computers that are all connected, and a list of computers the test changes. */
function phoneWith(computers: Record<string, Studio>, kept = new Map<string, string>()) {
  const [clock, network, app] = [manualClock(), fakeNetwork(), fakeApp()];
  const ports = { clock, network: network.port, app: app.port, random: () => 0 };
  const links: Link[] = [];
  const refused: string[] = [];
  const listeners = new Set<() => void>();
  let list: RosterState = { read: "done", failed: false, refreshing: false, machines: Object.keys(computers).map((name) => machine(name)), plan: null, joining: null };
  const open = async (target: Target) => computers[target.kind === "account" ? target.machineId : ""]?.connection ?? Promise.reject(new Error("unknown"));
  const fleet = createFleet({
    ...ports,
    engine: {
      take(target) {
        const link = createLink(() => open(target), false, { ...ports, access: fakeAccess().port, warn: () => undefined });
        link.want();
        links.push(link);
        return { link, update: () => undefined, release: link.dispose };
      },
    },
    roster: { state: () => list, subscribe: (listener) => (listeners.add(listener), () => void listeners.delete(listener)), refresh: async () => undefined },
    onRefused: (name) => void refused.push(name),
    kept: { seen: (name) => kept.get(name) ?? null, keepSeen: (name, text) => void (text === null ? kept.delete(name) : kept.set(name, text)) },
  });
  const phone = {
    fleet, app, refused,
    see: (change: Partial<RosterState>) => {
      list = { ...list, ...change };
      for (const listener of [...listeners]) listener();
    },
    async pass(ms: number) {
      clock.advance(ms);
      await settle();
    },
    section: (name: string) => fleet.state().sections.find((one) => one.name === name),
    rows: (name: string): readonly WorktreeNode[] => phone.section(name)?.model?.projects.flatMap(({ worktrees }) => worktrees) ?? [],
    lane: (name: string, slug: string) => phone.rows(name).find(({ label }) => label === slug)?.lifecycle,
    act(name: string, slug: string, action: "pin" | "archive" | "settle") {
      const node = phone.rows(name).find(({ label }) => label === slug);
      if (!node) throw new Error(`no row ${slug}`);
      fleet.lanes.act({ machineId: name, node }, action, slug);
    },
  };
  return phone;
}

async function ready(computers: Record<string, Studio>) {
  const phone = phoneWith(computers);
  await settle();
  for (const studio of Object.values(computers)) studio.subscribed();
  await settle();
  return phone;
}

test("a start without a network shows what each computer listed last, and a removed computer leaves nothing", async () => {
  const kept = new Map<string, string>();
  const studio = worktreeComputer({ projects: [project("app", [])] });
  const before = phoneWith({ studio }, kept);
  await settle();
  studio.subscribed();
  await settle();
  const model = before.section("studio")?.model;
  await before.pass(KEEP_MS);
  await before.fleet.dispose();

  const after = phoneWith({}, kept);
  after.see({ read: "loading", machines: [machine("studio", { phase: null, listed: false })] });
  expect(after.section("studio")).toMatchObject({ state: "away", model });
  expect(after.fleet.state().reading).not.toBe("first");
  after.see({ read: "done", machines: [] });
  expect(kept.size).toBe(0);
});

describe("one state for the whole screen", () => {
  test("it reads until every computer answered", async () => {
    const [studio, laptop] = [worktreeComputer({ projects: [project("app", [])] }), worktreeComputer({ projects: [project("site", [])] })];
    const phone = phoneWith({ studio, laptop });
    const seen: FleetState["reading"][] = [];
    phone.fleet.subscribe(() => void seen.push(phone.fleet.state().reading));
    await settle();
    studio.subscribed();
    await settle();
    expect(phone.fleet.state().reading).toBe("first");
    laptop.subscribed();
    await settle();
    expect(phone.fleet.state().reading).toBe("done");
    expect(new Set(seen)).toEqual(new Set(["first", "done"]));
  });

  test("a slow computer does not keep the others from showing for long", async () => {
    const [studio, laptop] = [worktreeComputer({ projects: [project("app", [])] }), worktreeComputer()];
    laptop.has.routes["GET /api/v1/workspace/sidebar"] = () => deferred<ResponseLike>().promise;
    const phone = await ready({ studio, laptop });
    await phone.pass(TOGETHER_MS);
    expect(phone.fleet.state().reading).toBe("some");
    expect(phone.rows("studio")).toHaveLength(1);
  });

  test("when nothing comes it says so after ten seconds", async () => {
    const studio = worktreeComputer();
    studio.has.routes["GET /api/v1/workspace/sidebar"] = () => deferred<ResponseLike>().promise;
    const phone = await ready({ studio });
    await phone.pass(SLOW_MS);
    expect(phone.fleet.state().reading).toBe("slow");
  });
});

test("a computer that drops out keeps its list and leaves the others alone", async () => {
  const computers = { studio: worktreeComputer({ projects: [project("app", ["login"])] }), laptop: worktreeComputer({ projects: [project("site", [])] }) };
  const phone = await ready(computers);
  const before = phone.section("laptop");
  phone.see({ machines: [machine("studio", { listed: false, phase: null, route: null }), ...phone.fleet.state().sections.filter(({ name }) => name === "laptop").map((one) => one.machine)] });
  expect(phone.section("studio")?.state).toBe("away");
  expect(phone.rows("studio").map(({ label }) => label)).toEqual(["main", "login"]);
  expect(phone.section("laptop")).toBe(before);
  // It comes back over a new connection.
  computers.studio = worktreeComputer({ projects: [project("app", ["login", "search"])] });
  phone.see({ machines: [machine("studio"), machine("laptop")] });
  await settle();
  computers.studio.subscribed();
  await settle();
  expect(phone.section("studio")?.state).toBe("ok");
  expect(phone.rows("studio").map(({ label }) => label)).toEqual(["main", "login", "search"]);
});

test("the sessions are read again while the list is on the screen, and not in the background", async () => {
  const studio = worktreeComputer();
  const phone = await ready({ studio });
  await phone.pass(1_000);
  const before = studio.count("/api/v1/sessions");
  const stop = phone.fleet.watch();
  await settle();
  expect(studio.count("/api/v1/sessions")).toBe(before + 1);
  await phone.pass(WATCH_MS);
  expect(studio.count("/api/v1/sessions")).toBe(before + 2);
  phone.app.show(false);
  await phone.pass(WATCH_MS);
  expect(studio.count("/api/v1/sessions")).toBe(before + 2);
  stop();
  phone.app.show(true);
  await settle();
  const after = studio.count("/api/v1/sessions");
  await phone.pass(WATCH_MS);
  expect(studio.count("/api/v1/sessions")).toBe(after);
});

test("a project on several computers is listed once per computer that has it", async () => {
  const shared = project("app", [worktree("daemon:laptop:app", "remote")], { members: [{ workspaceId: "app", kind: "local", machineId: null }, { workspaceId: "daemon:laptop:app", kind: "paired", machineId: "laptop" }] });
  const phone = await ready({ studio: worktreeComputer({ projects: [shared] }), laptop: worktreeComputer({ projects: [project("app", ["remote"])] }) });
  expect(phone.rows("studio").map(({ label }) => label)).toEqual(["main"]);
  expect(phone.rows("laptop").map(({ label }) => label)).toEqual(["main", "remote"]);
});

describe("pinning and putting away", () => {
  const stored = (effectiveState: string, revision: number) => () => answer({ row: { effectiveState, revision } });

  async function studioWith(route: () => ResponseLike | Promise<ResponseLike>) {
    const studio = worktreeComputer({ projects: [project("app", ["login", "search"])], routes: { [`POST ${LANE}`]: route } });
    return { studio, phone: await ready({ studio }) };
  }

  test("the list changes at once and the computer hears of it after the time to undo", async () => {
    const { studio, phone } = await studioWith(stored("pinned", 2));
    phone.act("studio", "login", "pin");
    expect(phone.lane("studio", "login")).toBe("pinned");
    expect(phone.fleet.state().notice).toMatchObject({ label: "login", action: "pin" });
    await phone.pass(4_999);
    expect(studio.count(LANE, "POST")).toBe(0);
    await phone.pass(1);
    expect(studio.asked.find(({ path }) => path === LANE)?.body).toEqual({ worktreeKey: "w:app/login", workspaceId: "app", path: worktree("app", "login").path, action: "pin", pinned: true, expectedRevision: 1 });
    expect(phone.fleet.state().notice).toBeNull();
    expect(phone.lane("studio", "login")).toBe("pinned");
  });

  test("an undone change never reaches the computer", async () => {
    const { studio, phone } = await studioWith(stored("archived", 2));
    phone.act("studio", "login", "archive");
    phone.fleet.lanes.undo(phone.fleet.state().notice?.key ?? "");
    expect(phone.lane("studio", "login")).toBe("active");
    await phone.pass(60_000);
    expect(studio.count(LANE, "POST")).toBe(0);
  });

  test("leaving the app sends what waits, once", async () => {
    const { studio, phone } = await studioWith(stored("settled", 2));
    phone.act("studio", "login", "settle");
    phone.app.show(false);
    phone.app.show(true);
    await settle();
    await phone.pass(10_000);
    expect(studio.count(LANE, "POST")).toBe(1);
  });

  test("a second change of a row waits for the first and builds on what was stored", async () => {
    const first = deferred<ResponseLike>();
    const answers = [first.promise, Promise.resolve(answer({ row: { effectiveState: "archived", revision: 9 } }))];
    const { studio, phone } = await studioWith(() => answers.shift() ?? refusal("TOO_MANY"));
    phone.act("studio", "login", "pin");
    phone.act("studio", "login", "archive");
    await phone.pass(5_000);
    expect(studio.count(LANE, "POST")).toBe(1);
    first.resolve(answer({ row: { effectiveState: "pinned", revision: 8 } }));
    await settle();
    expect(studio.asked.filter(({ path }) => path === LANE).map(({ body }) => (body as { expectedRevision: number }).expectedRevision)).toEqual([1, 8]);
    expect(phone.lane("studio", "login")).toBe("archived");
  });

  test("a refused change goes back to what the computer has and says so", async () => {
    const { phone } = await studioWith(() => refusal("STALE_REVISION"));
    phone.act("studio", "login", "archive");
    await phone.pass(5_000);
    expect(phone.lane("studio", "login")).toBe("active");
    expect(phone.refused).toEqual(["login"]);
    expect(phone.lane("studio", "search")).toBe("active");
  });
});
