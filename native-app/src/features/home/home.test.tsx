import { act, fireEvent, screen, waitFor } from "@testing-library/react-native";
import { Alert, Linking } from "react-native";

import { strings } from "../../strings";
import { computer, layOut, openPhone, openRow, PAIRED, type PhoneOptions, SIGNED_IN } from "../testing/phone";
import { SLOW_MS, TOGETHER_MS } from "../worktrees/fleet";
import { answer, project, refusal, session, worktree, worktreeComputer } from "../worktrees/testing";

jest.mock("expo-clipboard", () => ({ setStringAsync: jest.fn(async () => true) }));
const clipboard = jest.requireMock<{ setStringAsync: jest.Mock }>("expo-clipboard");

type Studio = ReturnType<typeof worktreeComputer>;
const say = strings.home;

beforeEach(() => void jest.spyOn(console, "warn").mockImplementation(() => undefined));
afterEach(() => jest.restoreAllMocks());

/** A signed-in phone whose computers are all connected and listed. */
async function home(computers: Record<string, Studio>, options: PhoneOptions = {}) {
  const phone = await openPhone({
    stored: SIGNED_IN,
    computers: Object.keys(computers).map((name) => computer(name)),
    open: async (target) => computers[target.kind === "account" ? target.machineId : ""]?.connection ?? Promise.reject(new Error("unknown")),
    ...options,
  });
  await act(async () => {
    for (const studio of Object.values(computers)) studio.subscribed();
  });
  await phone.settled();
  await layOut("home");
  return phone;
}
const studioWith = (...args: Parameters<typeof worktreeComputer>) => worktreeComputer(...args);
const busy = (id: string, slug: string) => session(id, "app", slug, { agentType: "claude", title: id });

describe("while the computers answer", () => {
  it("shows one spinner for all of them, then everything together", async () => {
    const never = () => new Promise<never>(() => {});
    const slow = { "GET /api/v1/workspace/sidebar": never };
    const phone = await openPhone({ stored: SIGNED_IN, computers: [computer("a"), computer("b"), computer("c")], open: async () => worktreeComputer({ routes: slow }).connection });
    expect(screen.getAllByLabelText(say.loading)).toHaveLength(1);
    await phone.pass(SLOW_MS);
    expect(screen.getAllByLabelText(say.loading)).toHaveLength(1);
    screen.getByText(say.slow);
    screen.getByText(say.details);
  });

  it("does not wait long for a slow one, and keeps one spinner below the list", async () => {
    const quick = studioWith({ projects: [project("app", ["login"])] });
    const slow = worktreeComputer({ routes: { "GET /api/v1/workspace/sidebar": () => new Promise<never>(() => {}) } });
    const phone = await openPhone({ stored: SIGNED_IN, computers: [computer("quick"), computer("slow")], open: async (target) => (target.kind === "account" && target.machineId === "quick" ? quick : slow).connection });
    await act(async () => quick.subscribed());
    await phone.settled();
    expect(screen.queryByTestId("home")).toBeNull();
    await phone.pass(TOGETHER_MS);
    await layOut("home");
    screen.getByTestId("worktree:login");
    expect(screen.getAllByLabelText(say.loading)).toHaveLength(1);
  });
});

describe("the list", () => {
  it("shows agents with their state, and the pull request of a worktree", async () => {
    const pullRequest = { repo: "me/app", prNumber: 12, state: "open", url: "https://github.com/me/app/pull/12" } as const;
    const open = jest.spyOn(Linking, "openURL").mockResolvedValue();
    const studio = studioWith({ projects: [project("app", [worktree("app", "login", { pullRequest })])], sessions: [busy("asks", "login"), session("sh", "app", "login")] });
    studio.has.attention = [{ sessionId: "asks", state: "waiting" }];
    await home({ studio });
    screen.getByTestId("session:asks");
    await openRow("pull-request:12");
    expect(open).toHaveBeenCalledWith(pullRequest.url);
    await openRow("terminals:login");
    await screen.findByTestId("open:sh");
  });

  it("finds a worktree, also one that was put away, and says when nothing is found", async () => {
    const phone = await home({ studio: studioWith({ projects: [project("app", ["login", worktree("app", "old", { lifecycle: "archived" })])] }) });
    expect(screen.queryByTestId("worktree:old")).toBeNull();
    await phone.search("old");
    screen.getByTestId("worktree:old");
    expect(screen.queryByTestId("worktree:login")).toBeNull();
    await phone.search("nothing");
    screen.getByText(say.noneFound);
    await phone.search("");
    screen.getByTestId("worktree:login");
  });

  it("keeps the filter, the order and closed projects for the next start", async () => {
    const computers = { studio: studioWith({ projects: [project("app", ["login"])] }), laptop: studioWith({ projects: [project("site", ["blog"])] }) };
    const phone = await home(computers);
    await openRow("project:app");
    expect(screen.queryByTestId("worktree:login")).toBeNull();
    await phone.header(say.filter);
    await fireEvent.press(await screen.findByTestId("computer:laptop"));
    await fireEvent.press(screen.getByTestId("order:name"));
    await phone.settled();
    expect(JSON.parse(phone.kept.get("ferryx.native.homeView.v1") ?? "")).toMatchObject({ order: "name", show: "current", collapsed: ["account:studio/group-app"], computer: "account:laptop" });
    await screen.unmount();
    await home({ studio: studioWith({ projects: [project("app", ["login"])] }), laptop: studioWith({ projects: [project("site", ["blog"])] }) }, { stored: Object.fromEntries(phone.kept) });
    screen.getByTestId("worktree:blog");
    expect(screen.queryByTestId("project:app")).toBeNull();
  });

  it("says that a computer has no projects yet", async () => {
    await home({ studio: studioWith() });
    screen.getByText(say.none);
  });

  it("is never blank below the line of the computers that are offline", async () => {
    const studio = studioWith();
    await home({ studio }, { computers: [computer("studio"), computer("laptop", { online: false })] });
    screen.getByText(say.offline(1));
    screen.getByText(say.none);
    screen.getByText(say.noneDetail);
  });

  it("says so when no computer is online", async () => {
    await openPhone({ stored: SIGNED_IN, computers: [computer("laptop", { online: false })] });
    await layOut("home");
    screen.getByText(say.allOffline);
  });

  it("does not claim that there are no projects when the computers could not be loaded", async () => {
    const phone = await openPhone({ stored: SIGNED_IN, service: { computers: jest.fn(async () => { throw new Error("no answer"); }) } });
    await phone.settled();
    screen.getByText(strings.machines.failed);
    expect(screen.queryByText(say.none)).toBeNull();
    await act(async () => phone.network.change(false));
    screen.getByText(say.phoneOffline);
  });

  it("does not blame the computers while the phone itself has no network", async () => {
    const phone = await openPhone({ stored: SIGNED_IN, computers: [computer("laptop", { online: false })] });
    await layOut("home");
    await act(async () => phone.network.change(false));
    screen.getByText(say.phoneOffline);
    screen.getByText(say.unreached(1));
    expect(screen.queryByText(say.offline(1))).toBeNull();
    jest.mocked(phone.service.computers).mockRejectedValue(new Error("no network"));
    await act(async () => phone.network.change(true));
    await phone.settled();
    screen.getByText(strings.machines.failed);
    await act(async () => phone.network.change(false));
    expect(screen.queryByText(strings.machines.failed)).toBeNull();
  });

  it("offers the way to a computer when there is none", async () => {
    await openPhone({ stored: SIGNED_IN });
    screen.getByText(strings.machines.none);
  });
});

describe("what can be done with a worktree", () => {
  const LANE = "/api/v1/workspace/worktrees/lane";

  it("is pinned at once, can be undone, and is written when the time to undo is over", async () => {
    const studio = studioWith({ projects: [project("app", ["login"])], routes: { [`POST ${LANE}`]: () => answer({ row: { effectiveState: "pinned", revision: 2 } }) } });
    const phone = await home({ studio });
    await phone.choose("worktree:login", strings.worktrees.menu.pin);
    screen.getByText(say.putAwayOf(say.putAway.pin, "login"));
    await fireEvent.press(screen.getByTestId("notice-action"));
    await phone.pass(10_000);
    expect(studio.count(LANE, "POST")).toBe(0);
    await phone.choose("worktree:login", strings.worktrees.menu.archive);
    expect(screen.queryByTestId("worktree:login")).toBeNull();
    await phone.pass(10_000);
    expect(studio.count(LANE, "POST")).toBe(1);
  });

  it("copies the branch without its prefix", async () => {
    const phone = await home({ studio: studioWith({ projects: [project("app", [worktree("app", "login", { branch: "refs/heads/me/login" })])] }) });
    await phone.choose("worktree:login", strings.worktrees.menu.copyBranch);
    expect(clipboard.setStringAsync).toHaveBeenCalledWith("me/login");
  });

  it("opens with a new terminal, once, or says why not", async () => {
    let refuse = true;
    const studio = studioWith({ projects: [project("app", ["login"])], routes: { "POST /api/v1/sessions": () => (refuse ? refusal("NO", 409) : answer(session("new", "app", "login"), 201)) } });
    const phone = await home({ studio });
    await openRow("worktree:login");
    await phone.settled();
    screen.getByText(strings.sessions.startFailed.other);
    refuse = false;
    await openRow("worktree:login");
    await phone.settled();
    await screen.findByTestId("session");
    expect(studio.count("/api/v1/sessions", "POST")).toBe(2);
  });
});

describe("a project", () => {
  const menu = strings.worktrees.project;

  it("offers a chat in its folder, its path and a new worktree", async () => {
    const studio = studioWith({ projects: [project("app", [])], routes: { "POST /api/v1/sessions": () => answer(session("new", "app", null, { agentType: "omo" }), 201) } });
    const phone = await home({ studio });
    await phone.choose("project-menu:app", menu.copyPath);
    expect(clipboard.setStringAsync).toHaveBeenLastCalledWith("/code/app");
    await phone.choose("project-menu:app", menu.add);
    await screen.findByTestId("worktree-name");
    await act(async () => phone.navigation.goBack());
    await phone.choose("project-menu:app", menu.chat);
    await phone.settled();
    expect(studio.asked.find(({ method }) => method === "POST")?.body).toMatchObject({ workspaceId: "app", startup: { agentType: "omo" } });
  });
});

describe("when something fails", () => {
  it("marks a worktree that its computer no longer lists, and does not open it", async () => {
    const studio = studioWith({ projects: [project("app", [worktree("app", "login", { stale: true })])] });
    const phone = await home({ studio });
    screen.getByText(new RegExp(`^${strings.worktrees.outOfDate}`));
    await openRow("worktree:login");
    await phone.settled();
    screen.getByText(strings.worktrees.outOfDateDetail);
    expect(studio.count("/api/v1/sessions", "POST")).toBe(0);
  });

  it("keeps the last list of a computer that drops out, locked, while the others stay usable", async () => {
    const [studio, laptop] = [studioWith({ projects: [project("app", ["login"])] }), studioWith({ projects: [project("site", ["blog"])], sessions: [session("b", "site", "blog")] })];
    const phone = await home({ studio, laptop });
    studio.has.routes["GET /api/v1/workspace/sidebar"] = () => refusal("BROKEN", 500);
    studio.has.routes["GET /api/v1/workspace/projects"] = () => refusal("BROKEN", 500);
    await act(async () => studio.say({ type: "sidebarChanged" }));
    await phone.settled();
    screen.getByTestId("stale:studio");
    screen.getByTestId("worktree:login");
    delete studio.has.routes["GET /api/v1/workspace/sidebar"];
    await phone.pass(2_000);
    await waitFor(() => expect(screen.queryByTestId("stale:studio")).toBeNull());
    await openRow("worktree:blog");
    await screen.findByTestId("session");
  });

  it("removes a project only after a question", async () => {
    const ask = jest.spyOn(Alert, "alert").mockImplementation(() => undefined);
    const studio = studioWith({ projects: [project("app", [])] });
    const phone = await home({ studio });
    await phone.choose("project-menu:app", strings.worktrees.project.remove);
    expect(ask).toHaveBeenCalledTimes(1);
    expect(studio.asked.some(({ method }) => method === "DELETE")).toBe(false);
  });
});

describe("the session that was open last", () => {
  const lastSession = { machineId: "studio", workspaceId: "app", worktreeSlug: "login", sessionId: "s1", revision: 1 };

  it("is offered and opens", async () => {
    await home({ studio: studioWith({ projects: [project("app", ["login"])], sessions: [busy("s1", "login")] }) }, { lastSession });
    await openRow("resume");
    await screen.findByTestId("session");
  });

  it("says that its computer is offline, and is not offered once it ended", async () => {
    const studio = studioWith({ projects: [project("app", ["login"])] });
    await home({ studio }, { lastSession });
    expect(screen.queryByTestId("resume")).toBeNull();
    await screen.unmount();
    await home({ studio: studioWith({ projects: [project("app", ["login"])] }) }, { lastSession: { ...lastSession, machineId: "laptop" }, computers: [computer("studio"), computer("laptop", { online: false })] });
    screen.getByText(strings.lastSession["machine-offline"]);
  });

  it("is not blamed on its computer while the phone itself has no network", async () => {
    const phone = await openPhone({ stored: SIGNED_IN, computers: [computer("studio", { online: false })], lastSession });
    await layOut("home");
    screen.getByTestId("resume");
    await act(async () => phone.network.change(false));
    expect(screen.queryByTestId("resume")).toBeNull();
  });
});

it("is also the home of computers that were paired without an account", async () => {
  const attic = studioWith({ projects: [project("app", ["login"])] });
  const phone = await openPhone({ stored: PAIRED, open: async () => attic.connection });
  await fireEvent.press(screen.getByTestId("paired-computers"));
  await act(async () => attic.subscribed());
  await phone.settled();
  await layOut("home");
  screen.getByTestId("worktree:login");
});
