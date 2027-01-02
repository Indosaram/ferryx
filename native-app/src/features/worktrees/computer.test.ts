import { createLink } from "../../connection/link";
import { deferred, fakeAccess, fakeApp, fakeNetwork, manualClock, settle } from "../../connection/testing/fakes";
import type { LiveConnection, ResponseLike } from "../../connection/types";
import { createComputer, FIRST_READ_MS } from "./computer";
import { answer, project, refusal, session, sidebar, worktree, worktreeComputer } from "./testing";

const SIDEBAR = "/api/v1/workspace/sidebar";

beforeEach(() => void jest.spyOn(console, "warn").mockImplementation(() => undefined));
afterEach(() => jest.restoreAllMocks());

async function connect(studio: ReturnType<typeof worktreeComputer>, open: () => Promise<LiveConnection> = async () => studio.connection) {
  const [clock, network, app] = [manualClock(), fakeNetwork(), fakeApp()];
  const ports = { clock, network: network.port, app: app.port, random: () => 0 };
  const link = createLink(open, false, { ...ports, access: fakeAccess().port, warn: () => undefined });
  link.want();
  const computer = createComputer("studio", link, ports);
  await settle();
  return {
    computer, clock, app, link,
    labels: () => computer.state().model?.projects.flatMap(({ worktrees }) => worktrees.map(({ label }) => label)),
    async pass(ms: number) {
      clock.advance(ms);
      await settle();
    },
  };
}

test("the list is read once, when the event stream is there", async () => {
  const studio = worktreeComputer({ projects: [project("app", ["login"])], sessions: [session("s1", "app", "login", { agentType: "claude" })] });
  const { computer, labels } = await connect(studio);
  expect(studio.count(SIDEBAR)).toBe(0);
  studio.subscribed();
  await settle();
  expect(labels()).toEqual(["main", "login"]);
  expect(computer.state().sessions?.entries.map(({ sessionId }) => sessionId)).toEqual(["s1"]);
  expect(studio.count(SIDEBAR)).toBe(1);
  expect(studio.count("/api/v1/sessions")).toBe(0);
});

test("without an event stream the list still shows", async () => {
  const studio = worktreeComputer({ projects: [project("app", [])], sessions: [session("s1", "app", null)] });
  studio.refuseSockets(new Error("no sockets"));
  const { computer, labels, pass } = await connect(studio);
  await pass(FIRST_READ_MS);
  expect(labels()).toEqual(["main"]);
  expect(computer.state().sessions?.entries).toHaveLength(1);
});

test("a failed read keeps the list and is tried again by itself", async () => {
  const studio = worktreeComputer({ projects: [project("app", ["login"])] });
  const { computer, labels, pass } = await connect(studio);
  studio.subscribed();
  await settle();
  studio.has.routes[`GET ${SIDEBAR}`] = () => refusal("INTERNAL", 500);
  studio.say({ type: "sidebarChanged" });
  await settle();
  expect(computer.state().failure).toBe("HTTP_ERROR");
  expect(labels()).toEqual(["main", "login"]);
  delete studio.has.routes[`GET ${SIDEBAR}`];
  studio.has.projects = [project("app", ["login", "search"])];
  await pass(2_000);
  expect(computer.state().failure).toBeNull();
  expect(labels()).toEqual(["main", "login", "search"]);
});

test("changes that come during a read are read once more, not each", async () => {
  const studio = worktreeComputer();
  const slow = deferred<ResponseLike>();
  studio.has.routes[`GET ${SIDEBAR}`] = () => slow.promise;
  const { labels } = await connect(studio);
  studio.subscribed();
  await settle();
  for (let change = 0; change < 5; change += 1) studio.say({ type: "sidebarChanged" });
  studio.has.routes[`GET ${SIDEBAR}`] = () => answer(sidebar([project("app", ["new"])]));
  slow.resolve(answer(sidebar([project("app", ["old"])])));
  await settle();
  expect(studio.count(SIDEBAR)).toBe(2);
  expect(labels()).toEqual(["main", "new"]);
});

test("the answer of a connection that ended is not shown", async () => {
  const [first, second] = [worktreeComputer(), worktreeComputer({ projects: [project("app", ["now"])] })];
  const late = deferred<ResponseLike>();
  first.has.routes[`GET ${SIDEBAR}`] = () => late.promise;
  const connections = [first.connection, second.connection];
  const { labels, pass } = await connect(first, async () => connections.shift() ?? Promise.reject(new Error("no more")));
  first.subscribed();
  await settle();
  first.drop();
  await settle();
  await pass(60_000);
  late.resolve(answer(sidebar([project("app", ["before"])])));
  await settle();
  await pass(FIRST_READ_MS);
  expect(labels()).toEqual(["main", "now"]);
});

describe("the order that the computer saved", () => {
  const lanes = (revision: number, slugs: readonly string[]) => ({
    type: "panel.lanes",
    model: {
      revision,
      sections: [{
        workspaceId: "app",
        rows: slugs.map((slug, position) => ({
          worktreeKey: `w:app/${slug}`, workspaceId: "app", worktreePath: worktree("app", slug).path, state: "active", effectiveState: "active",
          pinnedTabs: [], snoozedUntil: null, position, revision, updatedAt: "2027-01-01T00:00:00Z",
        })),
      }],
    },
  });

  async function listed() {
    const studio = worktreeComputer({ projects: [project("app", ["a", "b", "c", "new"], { worktrees: ["a", "b", "c", "new"].map((slug) => worktree("app", slug)) })] });
    const phone = await connect(studio);
    studio.subscribed();
    await settle();
    return { studio, ...phone };
  }

  test("moves the worktrees at once; the ones it does not name stay behind in their order", async () => {
    const { studio, labels } = await listed();
    studio.say(lanes(5, ["c", "a"]));
    expect(labels()).toEqual(["c", "a", "b", "new"]);
  });

  test("an older order that arrives late changes nothing", async () => {
    const { studio, labels } = await listed();
    studio.say(lanes(5, ["c", "b", "a", "new"]));
    studio.say(lanes(4, ["a", "b", "c", "new"]));
    expect(labels()).toEqual(["c", "b", "a", "new"]);
  });
});

test("an agent's state is known from the workspace and then from each event", async () => {
  const studio = worktreeComputer({ projects: [project("app", ["login"])], sessions: [session("s1", "app", "login", { agentType: "claude" })] });
  studio.has.attention = [{ backendSessionId: "s1", workspaceId: "app", state: "waiting" }];
  const { computer } = await connect(studio);
  const doing = () => computer.state().sessions?.entries[0]?.activityState;
  studio.subscribed();
  await settle();
  expect(doing()).toBe("waiting");
  studio.say({ type: "agent_state", target: { sessionId: "s1", daemonEpoch: "7" }, state: "working", agent: "claude" });
  expect(doing()).toBe("working");
});

test("an event about a session that is not listed yet counts once it is", async () => {
  const studio = worktreeComputer({ projects: [project("app", ["login"])] });
  const { computer } = await connect(studio);
  studio.subscribed();
  await settle();
  studio.say({ type: "agent_state", target: { sessionId: "s2", daemonEpoch: "7" }, state: "waiting", agent: "claude" });
  studio.has.sessions = [session("s2", "app", "login", { agentType: "claude" })];
  studio.subscribed("registration");
  expect(computer.state().sessions?.entries[0]?.activityState).toBe("waiting");
});

test("refresh reads sessions once", async () => {
  const studio = worktreeComputer({ projects: [project("app", ["login"])], sessions: [session("s1", "app", "login")] });
  const { computer } = await connect(studio);
  studio.subscribed();
  await settle();
  expect(studio.count("/api/v1/sessions")).toBe(0);
  await computer.refresh();
  expect(studio.count("/api/v1/sessions")).toBe(1);
});

test("late sessions, agents, and capabilities from an ended connection do not overwrite a newer one", async () => {
  const first = worktreeComputer({ projects: [project("app", ["login"])], sessions: [session("s1", "app", "login", { agentType: "claude" })] });
  const second = worktreeComputer({
    projects: [project("app", ["login"])],
    sessions: [session("s2", "app", "login", { agentType: "claude" })],
    routes: { "GET /api/v1/capabilities": () => answer({ capabilities: ["newCap"] }) },
  });
  const lateCapabilities = deferred<ResponseLike>();
  const lateSessions = deferred<ResponseLike>();
  const lateState = deferred<ResponseLike>();
  first.has.routes["GET /api/v1/capabilities"] = () => lateCapabilities.promise;
  first.has.routes["GET /api/v1/sessions"] = () => lateSessions.promise;
  first.has.routes["GET /api/v1/workspace/state"] = () => lateState.promise;
  const connections = [first.connection, second.connection];
  const { computer, pass } = await connect(first, async () => connections.shift() ?? Promise.reject(new Error("no more")));
  await pass(FIRST_READ_MS);
  first.drop();
  await settle();
  await pass(60_000);
  second.subscribed();
  await settle();
  expect(computer.state().capabilities).toEqual(["newCap"]);
  expect(computer.state().sessions?.entries.map(({ sessionId }) => sessionId)).toEqual(["s2"]);
  expect(computer.state().sessions?.entries[0]?.activityState).not.toBe("waiting");
  lateCapabilities.resolve(answer({ capabilities: ["oldCap"] }));
  lateState.resolve(answer({ sessionAttention: [{ backendSessionId: "s2", workspaceId: "app", state: "waiting" }] }));
  lateSessions.resolve(answer({ completeness: "partial", sessions: [session("s1", "app", "login", { agentType: "claude" })] }));
  await settle();
  expect(computer.state().capabilities).toEqual(["newCap"]);
  expect(computer.state().sessions?.entries.map(({ sessionId }) => sessionId)).toEqual(["s2"]);
  expect(computer.state().sessions?.entries[0]?.activityState).not.toBe("waiting");
});
