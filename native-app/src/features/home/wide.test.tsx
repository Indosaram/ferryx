import { act, screen } from "@testing-library/react-native";

import { strings } from "../../strings";
import { computer, layOut, openPhone, openRow, SIGNED_IN } from "../testing/phone";
import { project, session, worktreeComputer } from "../worktrees/testing";

jest.mock("react-native/Libraries/Utilities/useWindowDimensions", () => {
  const { useSyncExternalStore } = jest.requireActual<typeof import("react")>("react");
  const listeners = new Set<() => void>();
  const current: { size: object } = { size: { width: 1024, height: 768, scale: 2, fontScale: 1 } };
  return {
    __esModule: true,
    default: () => useSyncExternalStore((listener: () => void) => (listeners.add(listener), () => void listeners.delete(listener)), () => current.size),
    resize: (size: object) => {
      current.size = size;
      for (const listener of [...listeners]) listener();
    },
  };
});
const WIDE = { width: 1024, height: 768, scale: 2, fontScale: 1 };
const { resize } = jest.requireMock<{ resize(size: object): void }>("react-native/Libraries/Utilities/useWindowDimensions");

it("says in the header how many sessions wait, and leads to them", async () => {
  const studio = worktreeComputer({ projects: [project("app", ["login"])], sessions: [session("one", "app", "login", { agentType: "claude", title: "one" })] });
  studio.has.attention = [{ backendSessionId: "one", state: "waiting" }];
  const phone = await openPhone({ stored: SIGNED_IN, computers: [computer("studio")], open: async () => studio.connection });
  await act(async () => studio.subscribed());
  await phone.settled();
  await phone.headerMenu(strings.home.needYou(1), "login: one");
  await screen.findByTestId("session");
});

it("keeps the list beside the session in a wide window, and gives the session its own screen in a narrow one", async () => {
  const studio = worktreeComputer({ projects: [project("app", ["login"])], sessions: [session("one", "app", "login", { agentType: "claude", title: "one" })] });
  const phone = await openPhone({ stored: SIGNED_IN, computers: [computer("studio")], open: async () => studio.connection });
  await act(async () => studio.subscribed());
  await phone.settled();
  await layOut("home");
  screen.getByText(strings.sessions.choose);
  await openRow("session:one");
  await screen.findByTestId("session");
  expect(phone.navigation.getCurrentRoute()?.name).toBe("Home");
  screen.getByTestId("home");

  await act(async () => resize({ ...WIDE, width: 390, height: 844 }));
  expect(phone.navigation.getCurrentRoute()).toMatchObject({ name: "Session", params: { sessionId: "one" } });

  await act(async () => resize(WIDE));
  expect(phone.navigation.getCurrentRoute()).toMatchObject({ name: "Home", params: { session: { sessionId: "one" } } });
  await screen.findByTestId("session");
});
