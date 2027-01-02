import { act, fireEvent, screen, waitFor } from "@testing-library/react-native";
import { State } from "react-native-gesture-handler";
import { fireGestureHandler, getByGestureTestId } from "react-native-gesture-handler/jest-utils";

import { goTo } from "../testing/fakes";
import { DESKTOP_TAB, live, open, TAB, tap } from "./testing/browserApp";
import { FakeBrowser } from "./testing/fakeBrowser";

const PHONE = { width: 390, height: 844, scale: 3, fontScale: 1 };
const mockWindow = { ...PHONE };
jest.mock("react-native/Libraries/Utilities/useWindowDimensions", () => ({ __esModule: true, default: () => ({ ...mockWindow }) }));

const STATUS = (id: string) => `GET /api/v1/browser/${id}/handoff-status`;
const HELP = { requestId: "r", browserId: DESKTOP_TAB.browserId, status: "pending", reason: "Sign in, please" };

test("the title of the page is said to screen readers and follows the page", async () => {
  const { browser } = await live();
  await act(async () => browser.state({ title: "Next", url: TAB.url }));
  expect(screen.getByTestId("page-surface").props.accessibilityLabel).toContain("Next");
});

test("Fit page shows the whole page again", async () => {
  await live();
  expect(screen.queryByTestId("fit-page")).toBeNull();
  await act(async () =>
    fireGestureHandler(getByGestureTestId("page-pinch"), [
      { state: State.BEGAN, scale: 1, focalX: 200, focalY: 400 },
      { state: State.ACTIVE, scale: 1, focalX: 200, focalY: 400 },
      { scale: 2, focalX: 200, focalY: 400 },
      { state: State.END, scale: 2, focalX: 200, focalY: 400 },
    ]),
  );
  await fireEvent.press(await screen.findByTestId("fit-page"));
  await waitFor(() => expect(screen.queryByTestId("fit-page")).toBeNull());
});

test("a refused command is explained with its code until it is dismissed", async () => {
  const { browser } = await live();
  browser.refuseCommand = { code: "BROWSER_FORBIDDEN" };
  await tap(100, 325);
  expect(await screen.findByTestId("refused")).toBeOnTheScreen();
  expect(screen.getByText("BROWSER_FORBIDDEN")).toBeOnTheScreen();
  await fireEvent.press(screen.getByText("Dismiss"));
  expect(screen.queryByTestId("refused")).toBeNull();
});

test("the field for text opens and closes with its button", async () => {
  await live();
  await fireEvent.press(screen.getByTestId("type-toggle"));
  expect(screen.getByTestId("type-text")).toBeOnTheScreen();
  await fireEvent.press(screen.getByTestId("type-toggle"));
  expect(screen.queryByTestId("type-text")).toBeNull();
});

test("the bar says who drives the page", async () => {
  const browser = new FakeBrowser();
  await live(browser);
  expect(screen.getByText("Watching")).toBeOnTheScreen();
  await fireEvent.press(screen.getByTestId("take-control"));
  expect(await screen.findByText("You have control")).toBeOnTheScreen();
  browser.refuseClaim = { code: "BROWSER_DRIVER_BUSY" };
  await fireEvent.press(screen.getByText("Release"));
  await tap(100, 325);
  expect(await screen.findByText("Someone else has control")).toBeOnTheScreen();
});

test("Take control claims the page without touching it", async () => {
  const { browser } = await live();
  await fireEvent.press(screen.getByTestId("take-control"));
  await screen.findByText("You have control");
  expect(browser.sent("browserDriverClaim")).toHaveLength(1);
  expect(browser.commandsSent()).toEqual([]);
});

test("with tapping switched off a finger on the page clicks nothing", async () => {
  const { browser } = await live();
  await fireEvent.press(screen.getByTestId("tools-toggle"));
  await fireEvent.press(screen.getByLabelText(/^Tap to click/));
  await tap(100, 325);
  expect(browser.sent("browserDriverClaim")).toEqual([]);
  expect(browser.commandsSent()).toEqual([]);
});

test("the notice that someone else has control can be put away", async () => {
  const browser = new FakeBrowser();
  browser.refuseClaim = { code: "BROWSER_DRIVER_BUSY" };
  await live(browser);
  await tap(100, 325);
  await fireEvent.press(await screen.findByTestId("keep-watching"));
  expect(screen.queryByTestId("control-notice")).toBeNull();
});

test("Check again lists the tabs of the computer once more", async () => {
  const host = await open(new FakeBrowser(), []);
  const before = (await screen.findByTestId("browser-check-again")) && host.of("/api/v1/browser/sessions").length;
  await fireEvent.press(screen.getByTestId("browser-check-again"));
  await waitFor(() => expect(host.of("/api/v1/browser/sessions")).toHaveLength(before + 1));
});

test("the browser without a tab can be left", async () => {
  await open(new FakeBrowser(), []);
  await fireEvent.press(await screen.findByTestId("browser-leave"));
  await waitFor(() => expect(goTo.getCurrentRoute()?.name).toBe("Home"));
});

test("Open tab in a request for help shows the tab it is about", async () => {
  await open(new FakeBrowser(), [TAB, DESKTOP_TAB], { [STATUS(DESKTOP_TAB.browserId)]: () => ({ json: HELP }) });
  await fireEvent.press(await screen.findByTestId("handoff-open"));
  await waitFor(() => expect(screen.queryByTestId("handoff-open")).toBeNull());
  expect(screen.getByTestId("page-address")).toHaveDisplayValue(DESKTOP_TAB.url!);
});

test("leaving the browser goes back to where it was opened and ends the view", async () => {
  const { browser } = await live();
  const end = jest.spyOn(browser.socket, "close");
  await act(async () => goTo.goBack());
  expect(goTo.getCurrentRoute()?.name).toBe("Home");
  expect(end).toHaveBeenCalled();
});

describe.each([
  ["with large text", { fontScale: 2 }],
  ["on a phone on its side", { width: 800, height: 360 }],
])("%s", (_when, change) => {
  beforeEach(() => void Object.assign(mockWindow, change));
  afterEach(() => void Object.assign(mockWindow, PHONE));

  test.each([
    ["handoff-done", "complete"],
    ["handoff-cancel", "cancel"],
  ])("a request for help is one row whose sheet has %s", async (button, outcome) => {
    const host = await open(new FakeBrowser(), [TAB, DESKTOP_TAB], {
      [STATUS(DESKTOP_TAB.browserId)]: () => ({ json: HELP }),
      [`POST /api/v1/browser/${DESKTOP_TAB.browserId}/done-handoff`]: () => ({ json: { ...HELP, status: "completed" } }),
    });
    await fireEvent.press(await screen.findByTestId("handoff-more"));
    expect(await screen.findByText("Sign in, please")).toBeOnTheScreen();
    await fireEvent.press(screen.getByTestId(button));
    await waitFor(() => expect(host.asked.at(-1)?.body).toMatchObject({ outcome }));
    expect(goTo.getCurrentRoute()?.name).toBe("Browser");
    await waitFor(() => expect(screen.queryByTestId("handoff-more")).toBeNull());
  });

  test("the sheet opens the tab of the request", async () => {
    await open(new FakeBrowser(), [TAB, DESKTOP_TAB], { [STATUS(DESKTOP_TAB.browserId)]: () => ({ json: HELP }) });
    await fireEvent.press(await screen.findByTestId("handoff-more"));
    await fireEvent.press(await screen.findByTestId("handoff-open"));
    await waitFor(() => expect(screen.getByTestId("page-address")).toHaveDisplayValue(DESKTOP_TAB.url!));
  });
});
