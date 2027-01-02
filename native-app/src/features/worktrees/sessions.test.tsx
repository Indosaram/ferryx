import { act, fireEvent, screen } from "@testing-library/react-native";
import { State } from "react-native-gesture-handler";
import { fireGestureHandler, getByGestureTestId } from "react-native-gesture-handler/jest-utils";

import { strings } from "../../strings";
import { agent, studioPhone } from "./screenTesting";
import { answer, refusal, session } from "./testing";

beforeEach(() => void jest.spyOn(console, "warn").mockImplementation(() => undefined));
afterEach(() => jest.restoreAllMocks());

const say = strings.sessions;

async function swipe(side: "left" | "right") {
  await act(async () => fireGestureHandler(getByGestureTestId(`swipe-${side}`), [{ state: State.BEGAN }, { state: State.ACTIVE }, { state: State.END }]));
}

it("a swipe over the bar goes to the neighbours and stops at the ends", async () => {
  await studioPhone({ sessions: [agent("one"), agent("two")], open: "session:one" });
  await swipe("right");
  screen.getByText(say.position(1, 2));
  await swipe("left");
  screen.getByText(say.position(2, 2));
  await swipe("left");
  screen.getByText(say.position(2, 2));
});

it("an interrupted session is started again, or the reason why not is given", async () => {
  let able = false;
  const interrupted = agent("one", { continuity: { state: "interrupted", owned: true } });
  const { phone, studio } = await studioPhone({
    sessions: [interrupted],
    routes: { "POST /api/v1/sessions/one/restore": () => {
      if (!able) return refusal("PANE_NOT_RESTORABLE", 409);
      studio.has.sessions = [agent("one", { continuity: { state: "restored", owned: true } })];
      return answer({ sessionId: "one" });
    } },
    open: "session:one",
  });
  screen.getByText(say.interrupted);
  await fireEvent.press(screen.getByText(say.restore));
  await phone.settled();
  screen.getByText(say.restoreFailed.notRestorable);
  able = true;
  await fireEvent.press(screen.getByText(say.restore));
  await phone.settled();
  screen.getByTestId("restored");
});

it("an agent that is stuck is told to forget its state", async () => {
  const RESET = "/api/v1/workspace/sessions/one/agent-state/reset";
  const { phone, studio } = await studioPhone({ sessions: [agent("one")], routes: { [`POST ${RESET}`]: () => answer({}) } });
  await phone.choose("session:one", strings.worktrees.menu.reset);
  screen.getByText(say.resetDone);
  expect(studio.count(RESET, "POST")).toBe(1);
});

it("the header of a session closes it and goes back", async () => {
  const { phone, studio } = await studioPhone({
    sessions: [session("sh", "app", "login")],
    routes: { "DELETE /api/v1/sessions/sh": () => {
      studio.has.sessions = [];
      return answer({});
    } },
    open: "worktree:login",
    confirm: true,
  });
  await phone.headerMenu(strings.worktrees.actions, say.close);
  expect(phone.navigation.getCurrentRoute()?.name).toBe("Home");
  expect(studio.count("/api/v1/sessions/sh", "DELETE")).toBe(1);
});
