import { act, renderHook, waitFor } from "@testing-library/react-native";
import { AppState, type AppStateStatus } from "react-native";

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

test("a stream that closed while hidden reopens on return even before a render", async () => {
  let onAppState: ((next: AppStateStatus) => void) | undefined;
  const listen = jest.spyOn(AppState, "addEventListener").mockImplementation((_type, listener) => {
    onAppState = listener;
    return { remove: jest.fn() };
  });
  try {
    const sockets: FakeBrowser[] = [];
    const live = {
      openSocket: async () => {
        const next = new FakeBrowser();
        sockets.push(next);
        return next.socket;
      },
    };
    await renderHook(() => useBrowserStream(live, "headless-1"));
    await waitFor(() => expect(sockets).toHaveLength(1));
    await act(async () => sockets[0]!.hello());
    await waitFor(() => expect(sockets[0]!.sent("browserSubscribe")).toHaveLength(1));
    await act(async () => {
      onAppState?.("background");
      sockets[0]!.socket.end();
      onAppState?.("active");
    });
    await waitFor(() => expect(sockets).toHaveLength(2));
  } finally {
    listen.mockRestore();
  }
});

test("a socket that closes right after returning from background reopens once", async () => {
  let onAppState: ((next: AppStateStatus) => void) | undefined;
  const listen = jest.spyOn(AppState, "addEventListener").mockImplementation((_type, listener) => {
    onAppState = listener;
    return { remove: jest.fn() };
  });
  try {
    const sockets: FakeBrowser[] = [];
    const live = {
      openSocket: async () => {
        const next = new FakeBrowser();
        sockets.push(next);
        return next.socket;
      },
    };
    const { result } = await renderHook(() => useBrowserStream(live, "headless-1"));
    await waitFor(() => expect(sockets).toHaveLength(1));
    await act(async () => sockets[0]!.hello());
    await waitFor(() => expect(sockets[0]!.sent("browserSubscribe")).toHaveLength(1));
    await act(async () => onAppState?.("background"));
    await act(async () => onAppState?.("active"));
    await act(async () => sockets[0]!.socket.end());
    await waitFor(() => expect(sockets).toHaveLength(2));
    await act(async () => sockets[1]!.hello());
    await waitFor(() => expect(sockets[1]!.sent("browserSubscribe")).toHaveLength(1));
    await act(async () => sockets[1]!.socket.end());
    await waitFor(() => expect(result.current.state.status).toBe("closed"));
    expect(sockets).toHaveLength(2);
  } finally {
    listen.mockRestore();
  }
});
