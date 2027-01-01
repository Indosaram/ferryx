import { act, fireEvent, render, screen, waitFor } from "@testing-library/react-native";
import { State } from "react-native-gesture-handler";
import { fireGestureHandler, getByGestureTestId } from "react-native-gesture-handler/jest-utils";
import { useKeyboardState } from "react-native-keyboard-controller";

import { App, fakeHost, MAC, pressHeader } from "../testing/fakes";
import type { Tab } from "./reference";
import { FakeBrowser } from "./testing/fakeBrowser";

const LIST = "GET /api/v1/browser/sessions";
const CAPABILITIES = "GET /api/v1/capabilities";
const TAB: Tab = { browserId: "headless-1", title: "Example", url: "https://example.com/" };
const DESKTOP_TAB: Tab = { browserId: "tab-2", title: "Docs", url: "https://docs.test/" };

async function open(browser: FakeBrowser | null, tabs: Tab[] = [TAB], more: Parameters<typeof fakeHost>[0] = {}) {
  const host = fakeHost({
    [LIST]: () => ({ json: tabs }),
    [CAPABILITIES]: () => ({ json: { capabilities: ["browserHeadlessV1", "browserHandoffV1"] } }),
    ...more,
  });
  const plain = host.connection.openSocket;
  host.connection.openSocket = (path) => (browser && path.startsWith("/api/v1/browser/") ? Promise.resolve(browser.socket) : plain(path));
  await render(<App live={host.connection} screen="Browser" params={{ computer: MAC, place: { workspaceId: "w", worktreeSlug: "a b" } }} />);
  return host;
}

/** A tab whose first frame is drawn. The page fills the surface's width and has free room above and below. */
async function live(browser = new FakeBrowser(), tabs?: Tab[], more?: Parameters<typeof fakeHost>[0]) {
  const host = await open(browser, tabs, more);
  await screen.findByTestId("page-surface");
  await fireEvent(screen.getByTestId("page-surface"), "layout", { nativeEvent: { layout: { x: 0, y: 0, width: 400, height: 800 } } });
  await act(async () => browser.hello());
  await waitFor(() => expect(browser.sent("browserSubscribe")).toHaveLength(1));
  await act(async () => browser.frame(1));
  return { host, browser };
}
const tap = (x: number, y: number) =>
  act(async () => fireGestureHandler(getByGestureTestId("page-tap"), [{ state: State.BEGAN, x, y }, { state: State.ACTIVE, x, y }, { state: State.END, x, y }]));

test("the tabs of the worktree are listed, and the picture is acknowledged when it is drawn", async () => {
  const { host, browser } = await live(undefined, [TAB, DESKTOP_TAB]);
  expect(host.of("/api/v1/browser/sessions")[0]?.path).toBe("/api/v1/browser/sessions?workspaceId=w&worktreeSlug=a%20b");
  expect(screen.getByTestId("tab-tab-2")).toBeOnTheScreen();
  expect(browser.sent("browserFrameAck")).toEqual([]);
  await fireEvent(screen.getByTestId("page-picture-1"), "load");
  expect(browser.sent("browserFrameAck")).toHaveLength(1);
});

test("a tap takes control by itself and clicks where the finger is", async () => {
  const { browser } = await live();
  await tap(100, 325);
  await waitFor(() => expect(browser.commandsSent()).toMatchObject([{ command: "click", u: 0.25, v: 0.25, sequenceNumber: 1 }]));
  expect(browser.sent("browserDriverClaim")).toHaveLength(1);
  expect(screen.getByTestId("release")).toBeOnTheScreen();
});

test("a tap beside the page clicks nothing and says why", async () => {
  const { browser } = await live();
  await tap(100, 20);
  expect(screen.getByText("That tap was outside the page.")).toBeOnTheScreen();
  expect(browser.commandsSent()).toEqual([]);
  await fireEvent.press(screen.getByText("Dismiss"));
  expect(screen.queryByText("That tap was outside the page.")).toBeNull();
});

test("a drag scrolls the page the way the finger moves it", async () => {
  const { browser } = await live();
  await act(async () =>
    fireGestureHandler(getByGestureTestId("page-drag"), [
      { state: State.BEGAN, x: 200, y: 400, translationX: 0, translationY: 0 },
      { state: State.ACTIVE, x: 200, y: 400, translationX: 0, translationY: 0 },
      { x: 200, y: 350, translationX: 0, translationY: -50 },
      { state: State.END, x: 200, y: 350, translationX: 0, translationY: -50, velocityX: 0, velocityY: 0 },
    ]),
  );
  await waitFor(() => expect(browser.commandsSent()[0]?.command).toBe("scroll"));
  const way = browser.commandsSent().reduce((sum, { deltaY }) => sum + Number(deltaY), 0);
  expect(way).toBeCloseTo(100);
});

test("text goes to the page whole, and an empty line sends Enter", async () => {
  const { browser } = await live();
  await fireEvent.press(screen.getByTestId("type-toggle"));
  await fireEvent.changeText(screen.getByTestId("type-text"), "안녕");
  await fireEvent.press(screen.getByTestId("type-send"));
  await waitFor(() => expect(browser.commandsSent()).toMatchObject([{ command: "insertText", text: "안녕" }]));
  await fireEvent.press(screen.getByTestId("type-send"));
  await waitFor(() => expect(browser.commandsSent()).toMatchObject([{}, { command: "keypress", key: "Enter" }]));
});

test("an older browser that takes no direct text gets it as a filled field", async () => {
  const { browser } = await live(new FakeBrowser(["click", "fill"]));
  await fireEvent.press(screen.getByTestId("type-toggle"));
  await fireEvent.changeText(screen.getByTestId("type-text"), "hello");
  await fireEvent.press(screen.getByTestId("type-send"));
  await waitFor(() => expect(browser.commandsSent()).toMatchObject([{ command: "fill" }]));
  expect(JSON.stringify(browser.commandsSent())).toContain("hello");
});

test("keys that would reach the computer's browser window are refused here", async () => {
  const { browser } = await live();
  await fireEvent.press(screen.getByTestId("tools-toggle"));
  await fireEvent.changeText(screen.getByTestId("custom-key"), "Cmd + Q");
  await fireEvent.press(screen.getByTestId("send-key"));
  expect(screen.getByText("That key can't be sent to the page.")).toBeOnTheScreen();
  expect(browser.got.filter(({ type }) => type === "browserCommand" || type === "browserDriverClaim")).toEqual([]);
});

test("control that someone else has is taken only on purpose", async () => {
  const browser = new FakeBrowser();
  browser.refuseClaim = { code: "BROWSER_DRIVER_BUSY" };
  await live(browser);
  await tap(100, 325);
  expect(await screen.findByTestId("control-notice")).toBeOnTheScreen();
  await tap(100, 325);
  expect(browser.sent("browserDriverClaim")).toHaveLength(1);
  browser.refuseClaim = null;
  await fireEvent.press(screen.getByTestId("take-anyway"));
  expect(browser.sent("browserDriverClaim")).toHaveLength(2);
  expect(await screen.findByTestId("release")).toBeOnTheScreen();
  expect(browser.commandsSent()).toEqual([]);
});

test("the address bar goes to a secure page, and the page's own address shows in it", async () => {
  const { browser } = await live();
  await act(async () => browser.state({ url: "https://example.com/next", title: "Next" }));
  expect(screen.getByTestId("page-address")).toHaveDisplayValue("https://example.com/next");
  await fireEvent(screen.getByTestId("page-address"), "focus");
  await fireEvent.changeText(screen.getByTestId("page-address"), "ferryx.dev");
  await fireEvent(screen.getByTestId("page-address"), "submitEditing");
  await waitFor(() => expect(browser.commandsSent()).toMatchObject([{ command: "navigate", url: "https://ferryx.dev" }]));
});

test("a page hidden on the computer can be brought forward there", async () => {
  const { browser } = await live();
  await act(async () => browser.state({ paused: true, pauseReason: "hidden" }));
  await fireEvent.press(screen.getByTestId("show-on-computer"));
  await waitFor(() => expect(browser.commandsSent()).toMatchObject([{ command: "show" }]));
});

test("a lost picture can be opened again", async () => {
  const { browser } = await live();
  await act(async () => browser.socket.end());
  expect(screen.getByText("The view of the page ended.")).toBeOnTheScreen();
  const before = browser.got.length;
  browser.socket.readyState = 1;
  await fireEvent.press(screen.getByText("Reconnect"));
  await act(async () => browser.hello());
  await waitFor(() => expect(browser.got.length).toBeGreaterThan(before));
});

test("with no tab open, an address opens one and shows it", async () => {
  const browser = new FakeBrowser();
  const host = await open(browser, [], { "POST /api/v1/browser/sessions": () => ({ json: TAB }) });
  await fireEvent.changeText(await screen.findByTestId("new-tab-address"), "example.com");
  await fireEvent.press(screen.getByTestId("new-tab-open"));
  expect(await screen.findByTestId("page-surface")).toBeOnTheScreen();
  expect(host.asked.find(({ method }) => method === "POST")?.body).toEqual({ url: "https://example.com" });
});

test("an agent's request for help is shown, also one from before, and is answered", async () => {
  const pending = { requestId: "r", browserId: "headless-1", status: "pending", reason: "Sign in, please" };
  const host = await open(new FakeBrowser(), [TAB], {
    "GET /api/v1/browser/headless-1/handoff-status": () => ({ json: pending }),
    "POST /api/v1/browser/headless-1/done-handoff": () => ({ json: { ...pending, status: "completed" } }),
  });
  expect(await screen.findByText("Sign in, please")).toBeOnTheScreen();
  await fireEvent.press(screen.getByTestId("handoff-done"));
  await waitFor(() => expect(screen.queryByText("Sign in, please")).toBeNull());
  expect(host.asked.at(-1)?.body).toMatchObject({ outcome: "complete" });
  await act(async () => host.socket("/api/v1/events")!.say({ type: "browserHandoffChanged", payload: { ...pending, requestId: "r2", reason: "Once more" } }));
  expect(screen.getByText("Once more")).toBeOnTheScreen();
});

test("back, forward and reload are done on the computer, under this phone's control", async () => {
  const { browser } = await live();
  for (const [label, command] of [["Back", "back"], ["Forward", "forward"], ["Reload", "reload"]] as const) {
    await fireEvent.press(screen.getAllByLabelText(label).at(-1)!);
    await waitFor(() => expect(browser.commandsSent().at(-1)?.command).toBe(command));
  }
  expect(browser.sent("browserDriverClaim")).toHaveLength(1);
});

test("control is given back with Release, and the next touch takes it again", async () => {
  const { browser } = await live();
  await tap(100, 325);
  await fireEvent.press(await screen.findByTestId("release"));
  await waitFor(() => expect(browser.sent("browserDriverRelease")).toHaveLength(1));
  await waitFor(() => expect(screen.queryByTestId("release")).toBeNull());
  await tap(100, 325);
  await waitFor(() => expect(browser.sent("browserDriverClaim")).toHaveLength(2));
});

test.each([["Tab"], ["Escape"], ["ArrowDown"], ["Backspace"]])("the key %s goes to the page", async (key) => {
  const { browser } = await live();
  await fireEvent.press(screen.getByTestId("type-toggle"));
  await fireEvent.press(screen.getByTestId(`key-${key}`));
  await waitFor(() => expect(browser.commandsSent()).toMatchObject([{ command: "keypress", key }]));
});

test("a request for help is turned down with Cancel", async () => {
  const pending = { requestId: "r", browserId: "headless-1", status: "pending", reason: "Sign in, please" };
  const host = await open(new FakeBrowser(), [TAB], {
    "GET /api/v1/browser/headless-1/handoff-status": () => ({ json: pending }),
    "POST /api/v1/browser/headless-1/done-handoff": () => ({ json: { ...pending, status: "cancelled" } }),
  });
  await fireEvent.press(await screen.findByTestId("handoff-cancel"));
  await waitFor(() => expect(screen.queryByText("Sign in, please")).toBeNull());
  expect(host.asked.at(-1)?.body).toMatchObject({ outcome: "cancel" });
});

test("the keyboard leaves no room for a request for help, which shows once it is gone", async () => {
  const keyboard = jest.mocked(useKeyboardState);
  const hidden = keyboard.getMockImplementation();
  const event = { height: 300, duration: 0, timestamp: 0, target: 0, type: "default", appearance: "light", isVisible: true } as const;
  keyboard.mockImplementation((select) => (select ? select(event) : event));
  const pending = { requestId: "r", browserId: "headless-1", status: "pending", reason: "Sign in, please" };
  const host = await open(new FakeBrowser(), [TAB], { "GET /api/v1/browser/headless-1/handoff-status": () => ({ json: pending }) });
  await screen.findByTestId("page-address");
  await waitFor(() => expect(host.of("/api/v1/browser/headless-1/handoff-status")).not.toHaveLength(0));
  expect(screen.queryByText("Sign in, please")).toBeNull();
  keyboard.mockImplementation(hidden);
  await act(async () => host.socket("/api/v1/events")!.say({ type: "browserHandoffChanged", payload: { ...pending, requestId: "r2" } }));
  expect(screen.getByText("Sign in, please")).toBeOnTheScreen();
});

test("a computer that can open no tab says so instead of offering a form", async () => {
  await open(null, [], { "POST /api/v1/browser/sessions": () => ({ status: 409, json: { error: { code: "BROWSER_ENGINE_OFFSCREEN_UNSUPPORTED", message: "x" } } }) });
  await fireEvent.changeText(await screen.findByTestId("new-tab-address"), "example.com");
  await fireEvent.press(screen.getByTestId("new-tab-open"));
  expect(await screen.findByText("This computer can't open tabs from a phone")).toBeOnTheScreen();
  expect(screen.queryByTestId("new-tab-address")).toBeNull();
});

test("a tab of the phone closes from the menu, and the form for a new one comes back", async () => {
  const tabs = [TAB];
  const { host } = await live(undefined, tabs, {
    "DELETE /api/v1/browser/sessions/headless-1": () => {
      tabs.length = 0;
      return { json: {} };
    },
  });
  await pressHeader("Close tab");
  expect(await screen.findByTestId("new-tab-address")).toBeOnTheScreen();
  expect(host.asked.some(({ method }) => method === "DELETE")).toBe(true);
});
