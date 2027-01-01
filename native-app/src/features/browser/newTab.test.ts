import { settle } from "../../connection/testing/fakes";
import { type Asked, fakeHost } from "../testing/fakes";
import { hostRequest, listenToEvents } from "./host";
import { createNewTab, type NewTabPhase } from "./newTab";

const SESSIONS = "POST /api/v1/browser/sessions";
const INSTALL = "POST /api/v1/browser/engine/install";
const STATUS = "GET /api/v1/browser/engine";
const TAB = { browserId: "headless-1", url: "https://example.com" };
const refused = (code: string, status = 409) => ({ status, json: { error: { code, message: "raw text" } } });
const progress = (receivedBytes: number) => ({ type: "browserEngineInstallProgress", payload: { receivedBytes, totalBytes: 100 } });
const finished = (payload: object) => ({ type: "browserEngineInstallFinished", payload });

function setUp(routes: Parameters<typeof fakeHost>[0]) {
  const host = fakeHost(routes);
  const phases: NewTabPhase[] = [];
  const opened = jest.fn();
  const tab = createNewTab(hostRequest(host.send), (phase) => phases.push(phase), opened);
  return { host, tab, opened, now: () => phases.at(-1) };
}
/** Refuses the first tab for want of an engine and opens the next. */
function missingEngine() {
  let asked = 0;
  return () => ((asked += 1) === 1 ? refused("BROWSER_ENGINE_NOT_INSTALLED") : { json: TAB });
}

beforeEach(() => jest.useFakeTimers({ doNotFake: ["setImmediate"] }));
afterEach(() => jest.useRealTimers());

test("an address without a scheme opens as a secure page", async () => {
  const { host, tab, opened } = setUp({ [SESSIONS]: () => ({ json: TAB }) });
  tab.open(" example.com ");
  await settle();
  expect(host.asked.map(({ body }: Asked) => body)).toEqual([{ url: "https://example.com" }]);
  expect(opened).toHaveBeenCalledWith(TAB);
});

test("a refusal is explained without the computer's own words", async () => {
  const { tab, now } = setUp({ [SESSIONS]: () => refused("BROWSER_FORBIDDEN", 403) });
  tab.open("example.com");
  await settle();
  expect(now()).toEqual({ kind: "form", error: expect.stringContaining("view-only") });
});

test("a missing engine is installed on request, and the page that was asked for opens by itself", async () => {
  const { tab, now, opened } = setUp({ [SESSIONS]: missingEngine(), [INSTALL]: () => ({ json: { installed: false, started: true } }) });
  tab.open("example.com");
  await settle();
  expect(now()).toEqual({ kind: "needsInstall" });
  tab.install();
  await settle();
  tab.onEvent(progress(40));
  expect(now()).toEqual({ kind: "installing", received: 40, total: 100, joined: false });
  tab.onEvent(finished({ ok: true }));
  await settle();
  expect(opened).toHaveBeenCalledWith(TAB);
});

test("joining an install that runs already is said", async () => {
  const { tab, now } = setUp({ [INSTALL]: () => ({ json: { installed: false, started: false } }) });
  tab.install();
  await settle();
  expect(now()).toMatchObject({ kind: "installing", joined: true });
  tab.stop();
});

test("an install whose end was never announced is found by asking", async () => {
  let installing = true;
  const { tab, now, opened } = setUp({
    [SESSIONS]: missingEngine(),
    [INSTALL]: () => ({ json: { installed: false, started: true } }),
    [STATUS]: () => ({ json: installing ? { ready: false, installing } : { ready: true, installing } }),
  });
  tab.open("example.com");
  await settle();
  tab.install();
  await settle();
  await jest.advanceTimersByTimeAsync(3_000);
  await settle();
  expect(now()?.kind).toBe("installing");
  installing = false;
  await jest.advanceTimersByTimeAsync(3_000);
  await settle();
  await settle();
  expect(opened).toHaveBeenCalledWith(TAB);
});

test("a failed install names the reason and can be left", async () => {
  const { tab, now } = setUp({ [INSTALL]: () => ({ json: { installed: false, started: true } }) });
  tab.install();
  await settle();
  tab.onEvent(finished({ ok: false, code: "X", message: "ENOSPC", details: { reason: "diskFull" } }));
  expect(now()).toMatchObject({ kind: "installFailed", message: expect.stringContaining("disk space"), detail: "ENOSPC" });
  tab.reset();
  expect(now()).toEqual({ kind: "form", error: null });
});

test("the event socket opens again after it ended, with growing waits, until it is stopped", async () => {
  const host = fakeHost({});
  const events: unknown[] = [];
  const stop = listenToEvents(host.connection, (event) => events.push(event));
  await settle();
  host.sockets[0]!.say({ type: "a" });
  expect(events).toEqual([{ type: "a" }]);
  host.sockets[0]!.end();
  await jest.advanceTimersByTimeAsync(1_000);
  expect(host.sockets).toHaveLength(2);
  host.sockets[1]!.end();
  await jest.advanceTimersByTimeAsync(1_000);
  expect(host.sockets).toHaveLength(2);
  await jest.advanceTimersByTimeAsync(1_000);
  expect(host.sockets).toHaveLength(3);
  stop();
  await jest.advanceTimersByTimeAsync(60_000);
  expect(host.sockets).toHaveLength(3);
});
