import { act, renderHook, waitFor } from "@testing-library/react-native";

import { FakeBrowser } from "./testing/fakeBrowser";
import { useBrowserControl, useBrowserStream } from "./useBrowserControl";

const AT = { u: 0.5, v: 0.5 };
const WAY = { deltaX: 0, deltaY: 40 };

test("what a fling still sends after Release does not take control back, a new finger does", async () => {
  const browser = new FakeBrowser();
  const live = { openSocket: async () => browser.socket };
  const { result } = await renderHook(() => {
    const { state } = useBrowserStream(live, "headless-1");
    return useBrowserControl(state, "headless-1");
  });
  await act(async () => browser.hello());
  await waitFor(() => expect(browser.sent("browserSubscribe")).toHaveLength(1));
  await act(async () => browser.frame(1));
  const scroll = () => act(async () => result.current.scroll(AT, WAY));
  await act(async () => result.current.scrollStart());
  await scroll();
  await waitFor(() => expect(result.current.driverState).toBe("driving"));
  await act(async () => result.current.release());
  await scroll();
  await scroll();
  await act(async () => result.current.scrollStart());
  await scroll();
  // Commands keep their order, so whatever the fling had asked for would have arrived by now too.
  const way = () => browser.commandsSent().reduce((sum, { deltaY }) => sum + Number(deltaY), 0);
  await waitFor(() => expect(way()).toBeGreaterThanOrEqual(2 * WAY.deltaY));
  expect(way()).toBe(2 * WAY.deltaY);
  expect(browser.sent("browserDriverClaim")).toHaveLength(2);
});
