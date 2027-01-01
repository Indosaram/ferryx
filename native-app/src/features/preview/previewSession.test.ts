import { ConnectionError } from "../../connection/faults";
import { deferred, settle } from "../../connection/testing/fakes";
import { fakeHost } from "../testing/fakes";
import { openSite, type PreviewCore } from "./previewSession";

const TICKET = "POST /api/v1/socket-ticket";
const SITE = { siteId: "site-1", port: 4200, url: "http://127.0.0.1:4200/__ferryx_preview/enter#t=abcdefghijklmnop" };
const ROUTE = { machineId: "m", sessionId: "s", enrollmentEpoch: "1", pinnedMachineAttachPublicKey: "k", relayOrigin: "https://relay.test", directWsUrl: undefined };

function setUp({ start = async () => SITE, ticket = () => ({ json: { ticket: `t${(minted += 1)}` } }), route = async () => ROUTE }: { start?: PreviewCore["startPreview"]; ticket?: () => { status?: number; json?: unknown }; route?: () => Promise<typeof ROUTE> } = {}) {
  const host = fakeHost({ [TICKET]: ticket });
  const core = { startPreview: jest.fn(start), stopPreview: jest.fn(async () => true), supplyPreviewTicket: jest.fn(async () => undefined) };
  return { host, core, site: openSite({ send: host.send, proxyRoute: route }, core, 5173) };
}
let minted = 0;
beforeEach(() => void (minted = 0));

test("a site starts on the computer's loopback with a ticket for that only", async () => {
  const { host, core, site } = setUp();
  expect(await site.started).toEqual({ siteId: "site-1", url: SITE.url, origin: "http://127.0.0.1:4200" });
  expect(host.asked[0]?.body).toEqual({ target: "/api/v1/tunnel/tcp/preview" });
  expect(core.startPreview).toHaveBeenCalledWith({ ...ROUTE, targetHost: "127.0.0.1", targetPort: 5173, previewSocketTicket: "t1" }, expect.anything());
  site.stop();
  expect(core.stopPreview).toHaveBeenCalledWith("site-1");
});

test("the proxy gets a fresh ticket when it asks, and none after the end", async () => {
  const { core, site } = setUp();
  await site.started;
  const events = core.startPreview.mock.calls[0]![1];
  events.ticketNeeded("site-1");
  await settle();
  expect(core.supplyPreviewTicket).toHaveBeenCalledWith("site-1", "t2");
  site.stop();
  events.ticketNeeded("site-1");
  await settle();
  expect(core.supplyPreviewTicket).toHaveBeenCalledTimes(1);
});

test("a site that is left while it starts is stopped as soon as it has started", async () => {
  const starting = deferred<typeof SITE>();
  const { core, site } = setUp({ start: () => starting.promise });
  await settle();
  site.stop();
  expect(core.stopPreview).not.toHaveBeenCalled();
  starting.resolve(SITE);
  await expect(site.started).rejects.toThrow();
  expect(core.stopPreview).toHaveBeenCalledWith("site-1");
});

test.each(["https://127.0.0.1:4200/x", "http://evil.test:4200/__ferryx_preview/enter#t=abcdefghijklmnop", "http://127.0.0.1:4201/__ferryx_preview/enter#t=abcdefghijklmnop"])("an address that is not the proxy's is never shown: %s", async (url) => {
  const { core, site } = setUp({ start: async () => ({ ...SITE, url }) });
  await expect(site.started).rejects.toMatchObject({ code: "FAILED" });
  expect(core.stopPreview).toHaveBeenCalledWith("site-1");
});

test("a view-only phone is told so, and no proxy starts", async () => {
  const { core, site } = setUp({ ticket: () => ({ status: 403 }) });
  await expect(site.started).rejects.toMatchObject({ code: "VIEW_ONLY" });
  expect(core.startPreview).not.toHaveBeenCalled();
});

test.each([
  [{ tag: "Upstream", inner: [{ tag: "MachineKeyChanged" }] }, "MACHINE_KEY_CHANGED"],
  [{ tag: "BindFailed" }, "BIND_FAILED"],
  [new Error("x"), "FAILED"],
])("an error of the core keeps its meaning", async (error, code) => {
  const { site } = setUp({ start: () => Promise.reject(error) });
  await expect(site.started).rejects.toMatchObject({ code });
});

test("a computer without a route for the proxy is not called unreachable", async () => {
  const { site } = setUp({ route: () => Promise.reject(new ConnectionError("MEDIA_ROUTE_UNAVAILABLE", "x")) });
  await expect(site.started).rejects.toMatchObject({ code: "NO_ROUTE" });
});
