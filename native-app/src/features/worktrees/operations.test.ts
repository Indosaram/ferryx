import { createLink } from "../../connection/link";
import { fakeAccess, fakeApp, fakeNetwork, manualClock, settle } from "../../connection/testing/fakes";
import { strings } from "../../strings";
import { createComputer } from "./computer";
import { asksTwice, blockerOf, type Choice, type DeleteTarget, deleteWorktree, readPreview } from "./deletion";
import { createReadMarks } from "./readMarks";
import { closeSession, resetAgents, restoreSession, startSession } from "./sessionActions";
import { answer, project, refusal, session, worktree, worktreeComputer } from "./testing";
import { createWorktree, removeProject, slugFrom } from "./worktreeActions";

beforeEach(() => void jest.spyOn(console, "warn").mockImplementation(() => undefined));
afterEach(() => jest.restoreAllMocks());

const SESSIONS = "/api/v1/sessions";
const WORKTREES = "/api/v1/workspace/worktrees";
const login = worktree("app", "login");

async function connected(options: Parameters<typeof worktreeComputer>[0] = {}) {
  const studio = worktreeComputer({ projects: [project("app", ["login"])], ...options });
  const ports = { clock: manualClock(), network: fakeNetwork().port, app: fakeApp().port, random: () => 0 };
  const link = createLink(async () => studio.connection, false, { ...ports, access: fakeAccess().port, warn: () => undefined });
  link.want();
  const computer = createComputer("studio", link, ports);
  await settle();
  studio.subscribed();
  await settle();
  const sent = (method: string, path: string) => studio.asked.filter((one) => one.method === method && one.path === path).map(({ body }) => body);
  return { studio, computer, sent };
}

describe("starting a session", () => {
  it("starts a chat in the worktree and lists it at once", async () => {
    const { computer, sent } = await connected({ routes: { [`POST ${SESSIONS}`]: () => answer({ target: { sessionId: "new", daemonEpoch: 7 }, ...session("new", "app", "login", { agentType: "claude" }) }, 201) } });
    const result = await startSession({ computer, name: "Studio", node: login, agent: "claude" });
    expect(result).toEqual({ ok: true, value: { sessionId: "new", daemonEpoch: "7" } });
    expect(sent("POST", SESSIONS)[0]).toMatchObject({ workspaceId: "app", startup: { kind: "agentLaunch", agentType: "claude" } });
    expect(computer.state().sessions?.entries.map(({ sessionId }) => sessionId)).toEqual(["new"]);
  });

  const say = strings.sessions.startFailed;
  it.each([
    ["an agent that is not installed", refusal("AGENT_NOT_INSTALLED", 422), "claude", say.notInstalled("claude", "Studio")],
    ["an agent that it cannot start", refusal("AGENT_LAUNCH_UNSUPPORTED", 422), "claude", say.launchUnsupported("claude")],
    ["an unknown outcome of a chat", refusal("OPERATION_OUTCOME_UNKNOWN", 409), "claude", say.chatUnknown],
    ["a broken answer to a terminal", refusal("INTERNAL", 500), null, say.terminalUnknown],
    ["any other refusal", refusal("NO", 409), null, say.other],
  ])("says what %s means, and asks only once", async (_name, refused, agent, message) => {
    const { computer, sent } = await connected({ routes: { [`POST ${SESSIONS}`]: () => refused } });
    expect(await startSession({ computer, name: "Studio", node: login, agent })).toEqual({ ok: false, message });
    expect(sent("POST", SESSIONS)).toHaveLength(1);
  });

  it("does not ask a computer for what it cannot do", async () => {
    const { studio, computer, sent } = await connected();
    const foreign = worktree("app", null, { root: false, path: "/other" });
    expect(await startSession({ computer, name: "Studio", node: worktree("ssh:1", "a"), agent: null })).toEqual({ ok: false, message: say.ssh("Studio") });
    studio.has.capabilities = [];
    const old = await connected({ projects: [] });
    jest.spyOn(old.computer, "state").mockReturnValue({ ...old.computer.state(), capabilities: [] });
    expect(await startSession({ computer: old.computer, name: "Studio", node: login, agent: "claude" })).toEqual({ ok: false, message: say.updateForChat("Studio") });
    expect(await startSession({ computer: old.computer, name: "Studio", node: foreign, agent: null })).toEqual({ ok: false, message: say.externalUnsupported("Studio") });
    expect([...sent("POST", SESSIONS), ...old.sent("POST", SESSIONS)]).toEqual([]);
  });
});

describe("a running session", () => {
  const running = [session("s1", "app", "login", { agentType: "claude" }), session("s2", "app", "login")];

  it("is closed by the daemon's own operation, with its epoch, and leaves the list", async () => {
    const { studio, computer, sent } = await connected({ sessions: running, routes: { [`DELETE ${SESSIONS}/s1`]: () => {
      studio.has.sessions = [running[1]!];
      return answer({});
    } } });
    expect(await closeSession(computer, "Studio", { sessionId: "s1", daemonEpoch: "7" })).toEqual({ ok: true, value: null });
    expect(sent("DELETE", `${SESSIONS}/s1`)[0]).toMatchObject({ daemonEpoch: "7", requestId: expect.any(String) });
    expect(computer.state().sessions?.entries.map(({ sessionId }) => sessionId)).toEqual(["s2"]);
  });

  it("stays listed when the computer refuses to close it, and counts as closed when it is gone already", async () => {
    const { computer, studio } = await connected({ sessions: running, routes: { [`DELETE ${SESSIONS}/s1`]: () => refusal("SESSION_BUSY") } });
    expect(await closeSession(computer, "Studio", { sessionId: "s1", daemonEpoch: "7" })).toEqual({ ok: false, message: strings.sessions.closeFailed.other });
    expect(computer.state().sessions?.entries).toHaveLength(2);
    studio.has.routes[`DELETE ${SESSIONS}/s2`] = () => refusal("SESSION_NOT_FOUND", 404);
    expect((await closeSession(computer, "Studio", { sessionId: "s2", daemonEpoch: "7" })).ok).toBe(true);
  });

  it("is brought back under its new name, or the reason is given", async () => {
    const { computer, studio } = await connected({ sessions: running, routes: { [`POST ${SESSIONS}/s1/restore`]: () => answer({ sessionId: "s9" }) } });
    expect(await restoreSession(computer, "Studio", { sessionId: "s1", daemonEpoch: "7" })).toMatchObject({ ok: true, value: { sessionId: "s9" } });
    studio.has.routes[`POST ${SESSIONS}/s1/restore`] = () => refusal("AGENT_SESSION_CONFLICT");
    expect(await restoreSession(computer, "Studio", { sessionId: "s1", daemonEpoch: "7" })).toEqual({ ok: false, message: strings.sessions.restoreFailed.conflict });
  });

  it("says how many agents kept their state", async () => {
    const reset = (id: string) => `POST /api/v1/workspace/sessions/${id}/agent-state/reset`;
    const { computer } = await connected({ sessions: running, routes: { [reset("s1")]: () => answer({}) } });
    expect(await resetAgents(computer, computer.state().sessions!.entries)).toEqual({ ok: false, message: strings.sessions.resetFailed(1, 2) });
  });
});

describe("a new worktree", () => {
  const wanted = { name: "Studio", workspaceId: "app", slug: "search", requestId: "r1" };

  it.each([["  Fix the Login! ", "fix-the-login"], ["a__b--c", "a-b-c"], ["한글", ""], ["-x-", "x"]])("turns %j into %j", (typed, slug) => expect(slugFrom(typed)).toBe(slug));

  it("is created once and is listed when the answer is there", async () => {
    const { studio, computer, sent } = await connected({ routes: { [`POST ${WORKTREES}`]: () => {
      studio.has.projects = [project("app", ["login", "search"])];
      return answer({}, 201);
    } } });
    expect(await createWorktree({ computer, ...wanted })).toEqual({ ok: true, value: null });
    expect(sent("POST", WORKTREES)).toEqual([{ requestId: "r1", workspaceId: "app", worktree: { wsId: "app", slug: "search" } }]);
    expect(computer.state().model?.projects[0]?.worktrees.map(({ label }) => label)).toEqual(["main", "login", "search"]);
  });

  it.each([["a name that exists", 409, strings.worktrees.create.exists("search")], ["another refusal", 400, strings.worktrees.create.failed]])("says so for %s", async (_name, status, message) => {
    const { computer } = await connected({ routes: { [`POST ${WORKTREES}`]: () => refusal("NO", status) } });
    expect(await createWorktree({ computer, ...wanted })).toEqual({ ok: false, message });
  });

  it("does not claim that it failed when no answer came", async () => {
    const { computer } = await connected({ routes: { [`POST ${WORKTREES}`]: () => Promise.reject(new Error("reset")) } });
    expect(await createWorktree({ computer, ...wanted })).toEqual({ ok: false, message: strings.worktrees.create.unreachable("Studio") });
  });
});

it("removes a project against the revision that it read", async () => {
  const projects = "/api/v1/workspace/projects";
  const { computer, sent, studio } = await connected({ routes: { [`GET ${projects}`]: () => answer({ revision: 4 }), [`DELETE ${projects}/app`]: () => answer({}) } });
  expect((await removeProject(computer, "Studio", "app")).ok).toBe(true);
  expect(sent("DELETE", `${projects}/app`)[0]).toMatchObject({ expectedRevision: 4 });
  studio.has.routes[`DELETE ${projects}/app`] = () => refusal("PROJECT_BUSY");
  expect(await removeProject(computer, "Studio", "app")).toEqual({ ok: false, message: strings.worktrees.project.busy });
});

describe("deleting a worktree", () => {
  const target: DeleteTarget = { workspaceId: "app", wsId: "app", slug: "login", label: "login" };
  const status = `GET ${WORKTREES}/status?workspaceId=app&wsId=app&slug=login`;
  const choice: Choice = { deleteBranch: false, confirmed: false, retires: false, sshPanes: false };
  const clean = { revision: 3, dirty: 0, open: [], supervisorWork: false, branchMerged: true };

  it("sends what the person saw, and keeps the receipt", async () => {
    const { computer, sent } = await connected({ routes: {
      [status]: () => answer({ revision: 3, dirtyCount: 2, liveSessionIds: [], branchDeletion: { merged: false } }),
      [`DELETE ${WORKTREES}`]: () => answer({ receipt: { id: "k1" } }),
    } });
    const preview = await readPreview(computer, target);
    expect(preview).toEqual({ ...clean, dirty: 2, branchMerged: false });
    const result = await deleteWorktree(computer, "Studio", target, preview, { ...choice, retires: true, confirmed: true, deleteBranch: true });
    expect(result).toEqual({ kind: "deleted", note: null, receipt: "k1" });
    expect(sent("DELETE", WORKTREES)[0]).toMatchObject({ expectedRevision: 3, destructive: true, receipt: true, deleteBranch: true, worktree: { wsId: "app", slug: "login" } });
  });

  it("is stopped by what would be lost", () => {
    const ssh = { ...target, workspaceId: "ssh:1" };
    expect(blockerOf(target, { ...clean, open: ["s1"] }, true)).toBe("terminals");
    expect(blockerOf(target, { ...clean, dirty: 1 }, false)).toBe("changes");
    expect(blockerOf(target, { ...clean, dirty: 1 }, true)).toBeNull();
    expect(blockerOf(target, { ...clean, supervisorWork: true }, true)).toBe("supervisor");
    expect(blockerOf(ssh, { ...clean, open: ["s1"], dirty: 1 }, false)).toBeNull();
    expect(blockerOf(ssh, null, false)).toBe("unchecked");
    expect(asksTwice(ssh, { ...clean, dirty: 1 }, choice)).toBe(true);
    expect(asksTwice(target, { ...clean, branchMerged: false }, { ...choice, retires: true, deleteBranch: true })).toBe(true);
    expect(asksTwice(target, clean, { ...choice, retires: true, deleteBranch: true })).toBe(false);
  });

  const say = strings.worktrees.remove;
  it.each([
    ["DIRTY_WORKTREE", true, { kind: "confirm" }],
    ["DIRTY_WORKTREE", false, { kind: "refused", message: say.refused.DIRTY_WORKTREE }],
    ["WORKTREE_LOCKED", true, { kind: "refused", message: say.refused.WORKTREE_LOCKED }],
    ["WORKTREE_REMOVED_PRUNE_FAILED", true, { kind: "deleted", note: say.partial.WORKTREE_REMOVED_PRUNE_FAILED, receipt: null }],
    ["toString", true, { kind: "refused", message: say.failed }],
  ])("understands %s (archives: %s)", async (code, retires, expected) => {
    const { computer } = await connected({ routes: { [`DELETE ${WORKTREES}`]: () => refusal(code) } });
    expect(await deleteWorktree(computer, "Studio", target, clean, { ...choice, retires })).toEqual(expected);
  });
});

describe("a result that is looked at", () => {
  const viewed = { workspaceId: "app", worktreeSlug: "login", worktreePath: login.path, sessionId: "s1" };
  const VIEW = "/api/v1/workspace/view";
  const mark = (leafId: string, readAt?: number) => ({ leafId, episodeId: `e-${leafId}`, state: "unread", createdAt: 1, ...(readAt === undefined ? {} : { readAt }) });
  const view = (revision: number, marks: object[]) => ({ schemaVersion: 1, workspaceId: "app", revision, marks, collapsedGroupIds: [], worktreeOrder: [], updatedAt: 1 });
  const layout = { layout: { tabs: [{ paneTree: { type: "split", first: { type: "leaf", leafId: "l1", backendSessionId: "s1" }, second: { type: "leaf", leafId: "l2", backendSessionId: "s2" } } }] } };

  function withView(layoutAnswer: () => ReturnType<typeof answer>, onWrite: (body: unknown) => ReturnType<typeof answer>) {
    const studio = worktreeComputer();
    const fetchOwn = studio.connection.fetch;
    studio.has.routes[`GET ${VIEW}?workspaceId=app`] = () => answer({ view: view(3, [mark("l1"), mark("l2")]) });
    studio.has.routes[`PUT ${VIEW}`] = onWrite;
    Object.assign(studio.connection, {
      fetch: async (path: string, init?: object) => (path.startsWith("/api/v1/workspace/layout") ? layoutAnswer() : fetchOwn(path, init)),
    });
    const frames = new Set<(frame: string) => void>();
    const requests = { ask: studio.connection.fetch, call: async () => ({}) };
    const stop = createReadMarks({ requests, onFrame: (listener) => (frames.add(listener), () => void frames.delete(listener)) }, viewed);
    const writes = () => studio.asked.filter(({ method }) => method === "PUT").map(({ body }) => body);
    return { stop, writes, say: (event: object) => frames.forEach((listener) => listener(JSON.stringify(event))) };
  }

  it("is marked as read in its own pane only, once", async () => {
    const phone = withView(() => answer(layout), () => answer({ view: view(4, [mark("l1", 2), mark("l2")]) }));
    await settle();
    phone.say({ type: "inventoryInvalidated", workspaceId: "app" });
    await settle();
    expect(phone.writes()).toEqual([{ workspaceId: "app", baseRevision: 3, read: [{ leafId: "l1", episodeId: "e-l1" }] }]);
  });

  it("writes nothing when the layout could not be read, and looks again at the next event", async () => {
    let works = false;
    const phone = withView(() => (works ? answer(layout) : refusal("BROKEN", 500)), () => answer({ view: view(4, []) }));
    await settle();
    expect(phone.writes()).toEqual([]);
    works = true;
    phone.say({ type: "sidebarChanged" });
    await settle();
    expect(phone.writes()).toHaveLength(1);
  });

  it("follows the newer view of the computer instead of overwriting it", async () => {
    let first = true;
    const phone = withView(() => answer(layout), () => {
      const conflict = first;
      first = false;
      return conflict ? answer({ conflict: true, view: view(9, [mark("l1")]) }, 409) : answer({ view: view(10, []) });
    });
    await settle();
    expect(phone.writes().map((body) => (body as { baseRevision: number }).baseRevision)).toEqual([3, 9]);
  });

  it("stops with the screen", async () => {
    const phone = withView(() => answer(layout), () => answer({ view: view(4, []) }));
    phone.stop();
    await settle();
    expect(phone.writes()).toEqual([]);
  });
});
