import { act, fireEvent, render, screen, waitFor } from "@testing-library/react-native";
import { Dimensions } from "react-native";
import { State } from "react-native-gesture-handler";
import { fireGestureHandler, getByGestureTestId } from "react-native-gesture-handler/jest-utils";

import { App, fakeHost, MAC } from "../../testing/fakes";
import type { Tab } from "../reference";
import { FakeBrowser } from "./fakeBrowser";

// Jest's screen has text at twice the size; that layout has tests of its own.
Dimensions.set({ window: { ...Dimensions.get("window"), fontScale: 1 } });

const LIST = "GET /api/v1/browser/sessions";
const CAPABILITIES = "GET /api/v1/capabilities";
export const TAB: Tab = { browserId: "headless-1", title: "Example", url: "https://example.com/" };
export const DESKTOP_TAB: Tab = { browserId: "tab-2", title: "Docs", url: "https://docs.test/" };

export async function open(browser: FakeBrowser | null, tabs: Tab[] = [TAB], more: Parameters<typeof fakeHost>[0] = {}) {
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
export async function live(browser = new FakeBrowser(), tabs?: Tab[], more?: Parameters<typeof fakeHost>[0]) {
  const host = await open(browser, tabs, more);
  await screen.findByTestId("page-surface");
  await fireEvent(screen.getByTestId("page-surface"), "layout", { nativeEvent: { layout: { x: 0, y: 0, width: 400, height: 800 } } });
  await act(async () => browser.hello());
  await waitFor(() => expect(browser.sent("browserSubscribe")).toHaveLength(1));
  await act(async () => browser.frame(1));
  return { host, browser };
}
export const tap = (x: number, y: number) =>
  act(async () => fireGestureHandler(getByGestureTestId("page-tap"), [{ state: State.BEGAN, x, y }, { state: State.ACTIVE, x, y }, { state: State.END, x, y }]));
