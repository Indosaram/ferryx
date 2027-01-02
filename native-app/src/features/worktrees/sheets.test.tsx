import { CommonActions } from "@react-navigation/native";
import { act, fireEvent, screen } from "@testing-library/react-native";
import { Alert } from "react-native";

import { strings } from "../../strings";
import { computer, openPhone, openRow, SIGNED_IN } from "../testing/phone";
import { SLOW_MS } from "./fleet";
import { agent, studioPhone } from "./screenTesting";
import type { SessionTarget } from "./target";
import { answer, project, refusal, session, worktreeComputer } from "./testing";

beforeEach(() => void jest.spyOn(console, "warn").mockImplementation(() => undefined));
afterEach(() => jest.restoreAllMocks());

const WORKTREES = "/api/v1/workspace/worktrees";

describe("a new worktree", () => {
  const say = strings.worktrees.create;
  const openSheet = async (options: Parameters<typeof worktreeComputer>[0]) => {
    const world = await studioPhone(options);
    await world.phone.header(strings.home.newWorktree);
    await screen.findByTestId("worktree-name");
    return world;
  };

  it("shows the name it will get, is created once and opens its terminal", async () => {
    const { phone, studio } = await openSheet({ routes: {
      [`POST ${WORKTREES}`]: () => {
        studio.has.projects = [project("app", ["login", "fix-search"])];
        return answer({}, 201);
      },
      "POST /api/v1/sessions": () => {
        studio.has.sessions = [session("new", "app", "fix-search")];
        return answer(studio.has.sessions[0], 201);
      },
    } });
    await fireEvent.changeText(screen.getByTestId("worktree-name"), "Fix Search");
    screen.getByText(say.preview("fix-search"));
    await act(async () => {
      void fireEvent.press(screen.getByTestId("create-worktree"));
      void fireEvent.press(screen.getByTestId("create-worktree"));
    });
    await phone.settled();
    await screen.findByTestId("session");
    expect(studio.count(WORKTREES, "POST")).toBe(1);
  });

  it("keeps the sheet and the name when the computer refuses", async () => {
    const { phone } = await openSheet({ routes: { [`POST ${WORKTREES}`]: () => refusal("EXISTS", 409) } });
    await fireEvent.changeText(screen.getByTestId("worktree-name"), "login");
    await fireEvent.press(screen.getByTestId("create-worktree"));
    await phone.settled();
    screen.getByText(say.exists("login"));
    expect(screen.getByTestId("worktree-name").props.value).toBe("login");
  });

  it("is not made through a computer that only reaches the project over SSH", async () => {
    const remote = project("ssh:1", [], { label: "far", primaryWorkspaceId: "ssh:1" });
    const { phone } = await studioPhone({ projects: [remote] });
    await phone.choose("project-menu:far", strings.worktrees.project.add);
    await screen.findByText(say.sshElsewhere("studio"));
    expect(screen.queryByTestId("create-worktree")).toBeNull();
  });

  it("says which names cannot be used", async () => {
    await openSheet({});
    await fireEvent.changeText(screen.getByTestId("worktree-name"), "한글");
    screen.getByText(say.help);
    expect(screen.getByTestId("create-worktree")).toBeDisabled();
  });
});

describe("deleting a worktree", () => {
  const say = strings.worktrees.remove;
  const STATUS = `GET ${WORKTREES}/status?workspaceId=app&wsId=app&slug=login`;
  const open = async (status: object, more: Parameters<typeof worktreeComputer>[0] = {}, capabilities: string[] = []) => {
    const world = await studioPhone({ ...more, routes: { [STATUS]: () => answer(status), ...more.routes } });
    world.studio.has.capabilities = [...world.studio.has.capabilities, ...capabilities];
    return world;
  };

  it("is blocked by open terminals", async () => {
    const { phone } = await open({ dirtyCount: 0, liveSessionIds: ["s1"] });
    await phone.choose("worktree:login", strings.worktrees.menu.remove);
    await screen.findByText(`${say.terminals(1)} ${say.terminalsBlock}`);
    expect(screen.getByTestId("confirm-delete")).toBeDisabled();
  });

  it("deletes, closes the sheet and says so", async () => {
    const { phone, studio } = await open({ dirtyCount: 0, liveSessionIds: [], revision: 2 }, { routes: { [`DELETE ${WORKTREES}`]: () => {
      studio.has.projects = [project("app", [])];
      return answer({});
    } } });
    await phone.choose("worktree:login", strings.worktrees.menu.remove);
    await fireEvent.press(await screen.findByTestId("confirm-delete"));
    await phone.settled();
    screen.getByText(say.deleted("login"));
    expect(screen.queryByTestId("delete-worktree")).toBeNull();
    expect(screen.queryByTestId("worktree:login")).toBeNull();
  });

  it("archives uncommitted work after a second question, and brings it back", async () => {
    const RESTORE = `${WORKTREES}/restore`;
    const { phone, studio } = await studioPhone({ capabilities: ["worktreeRetireV1"], routes: {
      [STATUS]: () => answer({ dirtyCount: 2, liveSessionIds: [], revision: 2, branchDeletion: { merged: false } }),
      [`DELETE ${WORKTREES}`]: () => {
        studio.has.projects = [project("app", [])];
        return answer({ receipt: { id: "k1" } });
      },
      [`POST ${RESTORE}`]: () => {
        studio.has.projects = [project("app", ["login"])];
        return answer({});
      },
    } });
    await phone.choose("worktree:login", strings.worktrees.menu.remove);
    await screen.findByText(`${say.dirty(2)} ${say.dirtyKept}`);
    await fireEvent.press(screen.getByTestId("confirm-delete"));
    expect(studio.count(WORKTREES, "DELETE")).toBe(0);
    screen.getByText(say.confirmDetail);
    await fireEvent.press(screen.getByTestId("confirm-delete"));
    await phone.settled();
    expect(screen.queryByTestId("worktree:login")).toBeNull();
    await fireEvent.press(screen.getByTestId("notice-action"));
    await phone.settled();
    screen.getByText(say.restored("login"));
    screen.getByTestId("worktree:login");
  });

  it("says that the computer could not look, and what the supervisor still does", async () => {
    let status = () => refusal("INTERNAL", 500);
    const { phone } = await studioPhone({ routes: { [STATUS]: () => status() } });
    await phone.choose("worktree:login", strings.worktrees.menu.remove);
    await screen.findByText(say.unchecked);
    await act(async () => phone.navigation.goBack());
    status = () => answer({ dirtyCount: 0, liveSessionIds: [], supervisorWork: true });
    await phone.choose("worktree:login", strings.worktrees.menu.remove);
    await screen.findByText(say.supervisor);
    expect(screen.getByTestId("confirm-delete")).toBeDisabled();
  });

  it("is not offered for the project folder itself", async () => {
    const { phone } = await studioPhone();
    await expect(phone.choose("worktree:main", strings.worktrees.menu.remove)).rejects.toThrow("does not offer");
  });
});

describe("the sessions of a worktree", () => {
  const sessions = [agent("one"), agent("two"), session("sh", "app", "login")];

  it("are switched in place, and one that is closed leads back", async () => {
    const { phone, studio } = await studioPhone({ sessions, routes: { "DELETE /api/v1/sessions/two": () => {
      studio.has.sessions = [sessions[0]!, sessions[2]!];
      return answer({});
    } } });
    await openRow("session:one");
    await screen.findByTestId("session-bar");
    screen.getByText(strings.sessions.position(1, 3));
    await fireEvent.press(screen.getByLabelText(strings.sessions.next));
    screen.getByText(strings.sessions.position(2, 3));
    jest.spyOn(Alert, "alert").mockImplementation((_title, _message, buttons) => buttons?.find(({ style }) => style === "destructive")?.onPress?.());
    await fireEvent.press(screen.getByTestId("session-switcher"));
    expect(await screen.findByTestId("open:two")).toBeSelected();
    expect(screen.getByTestId("open:one")).not.toBeSelected();
    await phone.choose("open:two", strings.sessions.close);
    expect(studio.count("/api/v1/sessions/two", "DELETE")).toBe(1);
    expect(screen.queryByTestId("open:two")).toBeNull();
  });

  it("start a chat with the agent that was chosen last", async () => {
    const { phone, studio } = await studioPhone({ sessions, routes: { "POST /api/v1/sessions": () => {
      studio.has.sessions = [...sessions, agent("three")];
      return answer(agent("three"), 201);
    } } });
    await openRow("terminals:login");
    await screen.findByTestId("new-chat");
    await phone.choose("choose-agent", "Codex");
    await screen.findByTestId("session");
    expect(studio.asked.find(({ method }) => method === "POST")?.body).toMatchObject({ startup: { agentType: "codex" } });
    expect(phone.data.preference("preferredHarness")).toBe("codex");
  });

  it("are followed to the session that took the place of one", async () => {
    const { phone, studio } = await studioPhone({ sessions });
    await openRow("session:one");
    await screen.findByTestId("session");
    studio.has.sessions = [agent("nine", { continuity: { state: "restored", owned: true, recoveredFrom: "one" } }), sessions[1]!];
    await act(async () => studio.subscribed("restart"));
    await phone.settled();
    screen.getByTestId("restored");
    expect(phone.navigation.getCurrentRoute()?.params).toMatchObject({ sessionId: "nine" });
  });

  it("say that one has ended, and never open another in its place", async () => {
    const { phone, studio } = await studioPhone({ sessions });
    await openRow("session:one");
    await screen.findByTestId("session");
    studio.has.sessions = [sessions[1]!];
    await act(async () => studio.subscribed("restart"));
    await phone.settled();
    screen.getByText(strings.sessions.gone);
  });

  it("say after a while that the computer does not answer, with a way back", async () => {
    const silent = { "GET /api/v1/sessions": () => new Promise<never>(() => {}) };
    const studio = worktreeComputer({ projects: [project("app", ["login"])], routes: silent });
    const phone = await openPhone({ stored: SIGNED_IN, computers: [computer("studio")], open: async () => studio.connection });
    const target: SessionTarget = { machine: "account:studio", workspaceId: "app", worktreeSlug: "login", worktree: null, sessionId: "later", daemonEpoch: null, title: "Later" };
    await act(async () => phone.navigation.dispatch(CommonActions.navigate("Session", target)));
    await phone.settled();
    expect(screen.getAllByLabelText(strings.sessions.opening)).toHaveLength(1);
    await phone.pass(SLOW_MS);
    screen.getByText(strings.sessions.slow);
    await fireEvent.press(screen.getByText(strings.sessions.back));
    expect(phone.navigation.getCurrentRoute()?.name).toBe("Home");
  });
});
