// What surrounds a chat comes from the home and account screens. Here it is used from an open chat.
import { act, fireEvent, screen } from "@testing-library/react-native";

import { strings } from "../../../strings";
import { openPhone, refused, SIGNED_IN } from "../../testing/phone";
import { answer } from "../../worktrees/testing";
import { chatPhone } from "../testing/chatPhone";

// The chat of plan todo 15 is not part of this: its place is taken by the message box alone.
jest.mock("../../worktrees/sessionContent", () => ({ ...jest.requireActual("../../worktrees/sessionContent"), contentOf: () => jest.requireActual("../testing/chatPhone").TestChat }));
jest.mock("expo-crypto", () => ({
  ...jest.requireActual("expo-crypto"),
  randomUUID: jest.requireActual("node:crypto").randomUUID,
  digest: async (_algorithm: string, bytes: Uint8Array) => new Uint8Array(jest.requireActual("node:crypto").createHash("sha256").update(bytes).digest()).buffer,
}));

beforeEach(() => void jest.spyOn(console, "warn").mockImplementation(() => undefined));
afterEach(() => jest.restoreAllMocks());

it("another session of the worktree opens from the chat, by its neighbour or from the list", async () => {
  const { phone, press } = await chatPhone();
  const shownSession = () => (phone.navigation.getCurrentRoute()?.params as { sessionId?: string }).sessionId;
  screen.getByText(strings.sessions.position(1, 2));
  await fireEvent.press(screen.getByLabelText(strings.sessions.next));
  await phone.settled();
  expect(shownSession()).toBe("two");
  await press("session-switcher");
  expect(phone.navigation.getCurrentRoute()?.name).toBe("Sessions");
  await fireEvent.press(screen.getByTestId("open:one"));
  await phone.settled();
  expect(shownSession()).toBe("one");
});

it("a chat or a terminal starts from the list of sessions", async () => {
  const { phone, studio, press } = await chatPhone();
  studio.has.routes["POST /api/v1/sessions"] = () => answer({ sessionId: "three", daemonEpoch: "7" });
  await press("session-switcher");
  await press("new-terminal");
  await phone.settled();
  expect(studio.count("/api/v1/sessions", "POST")).toBe(1);
  expect(phone.navigation.getCurrentRoute()).toMatchObject({ name: "Session", params: { sessionId: "three" } });
});

it("the chat shows that its agent waits, and when the computer is away", async () => {
  const { phone, studio } = await chatPhone({ attention: [{ backendSessionId: "one", state: "waiting", agentType: "claude" }] });
  screen.getByText(strings.sessions.status.waiting);
  jest.useFakeTimers();
  try {
    await act(async () => phone.network.change(false));
    await act(async () => studio.drop());
    await act(async () => jest.advanceTimersByTime(3_000));
    screen.getByText(strings.connection.phoneOffline("studio"));
  } finally {
    jest.useRealTimers();
  }
});

it("an account over its limit sees what it can do about it", async () => {
  await openPhone({ stored: SIGNED_IN, service: { computers: jest.fn(async () => Promise.reject(refused("REMOTE_SUSPENDED", 402, { plan: "free", status: "stopped" }))) } });
  screen.getByTestId("plan-limit");
  expect(screen.queryByTestId("home")).toBeNull();
});
