import { settle } from "../../connection/testing/fakes";
import { openStream, type StreamState } from "./browserStream";
import { FakeBrowser } from "./testing/fakeBrowser";

async function open() {
  const browser = new FakeBrowser();
  const states: StreamState[] = [];
  const paths: string[] = [];
  const openSocket = async (path: string) => {
    paths.push(path);
    return browser.socket;
  };
  const stream = openStream({ openSocket }, "headless-1", (state) => states.push(state));
  await settle();
  const now = () => states.at(-1)!;
  return { browser, stream, now, paths };
}
async function streaming() {
  const t = await open();
  t.browser.hello();
  await settle();
  return t;
}

test("the newest frame is acknowledged once it is drawn, and not before", async () => {
  const { browser, stream, now, paths } = await streaming();
  expect(paths).toEqual(["/api/v1/browser/headless-1"]);
  expect(now()).toMatchObject({ status: "streaming", subscriptionId: "sub" });
  browser.frame(1);
  const first = now().frame!;
  expect(first.seq).toBe(1);
  expect(browser.sent("browserFrameAck")).toEqual([]);
  stream.shown(first);
  expect(browser.sent("browserFrameAck")).toMatchObject([{ streamId: 7, seq: 1 }]);
  stream.stop();
});

test("frames of another stream, and frames that come too late, are not shown", async () => {
  const { browser, stream, now } = await streaming();
  browser.frame(5);
  browser.frame(4);
  browser.frame(6, { streamId: 8 });
  expect(now().frame?.seq).toBe(5);
  stream.stop();
});

test("a page that is hidden on the computer pauses the view with its reason", async () => {
  const { browser, stream, now } = await streaming();
  browser.state({ paused: true, pauseReason: "hidden" });
  expect(now()).toMatchObject({ status: "paused", page: { pauseReason: "hidden" } });
  browser.state();
  expect(now().status).toBe("streaming");
  stream.stop();
});

test("frames stop while the app is hidden and go on after", async () => {
  const { browser, stream, now } = await streaming();
  stream.setVisible(false);
  browser.frame(1);
  expect(now().frame).toBeNull();
  stream.setVisible(true);
  browser.frame(2);
  expect(now().frame?.seq).toBe(2);
  expect(browser.got.map(({ type }) => type)).toEqual(expect.arrayContaining(["browserPause", "browserResume"]));
  stream.stop();
});

test("a lost socket ends the view, and leaving it ends the socket without a word", async () => {
  const lost = await streaming();
  lost.browser.socket.end();
  expect(lost.now()).toMatchObject({ status: "closed", client: null });

  const left = await streaming();
  left.stream.stop();
  await settle();
  expect(left.browser.socket.readyState).toBe(3);
  expect(left.now().status).toBe("streaming");
});

describe("deadlines", () => {
  beforeEach(() => jest.useFakeTimers({ doNotFake: ["setImmediate"] }));
  afterEach(() => jest.useRealTimers());

  test("a computer that never says hello ends the view after ten seconds", async () => {
    const { now } = await open();
    await jest.advanceTimersByTimeAsync(9_900);
    expect(now().status).toBe("opening");
    await jest.advanceTimersByTimeAsync(200);
    expect(now().status).toBe("closed");
  });

  test("a picture that is never drawn ends the view, a drawn one does not", async () => {
    const { browser, stream, now } = await streaming();
    browser.frame(1);
    stream.shown(now().frame!);
    await jest.advanceTimersByTimeAsync(11_000);
    expect(now().status).toBe("streaming");
    browser.frame(2);
    await jest.advanceTimersByTimeAsync(11_000);
    expect(now().status).toBe("closed");
  });

  test("heartbeats pause while the app is hidden and resume when it returns", async () => {
    const { browser, stream } = await streaming();
    stream.setVisible(false);
    await jest.advanceTimersByTimeAsync(11_000);
    expect(browser.sent("browserHeartbeat")).toHaveLength(0);
    stream.setVisible(true);
    await jest.advanceTimersByTimeAsync(5_000);
    expect(browser.sent("browserHeartbeat")).toHaveLength(1);
    stream.stop();
  });
});
