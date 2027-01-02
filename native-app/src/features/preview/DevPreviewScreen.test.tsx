import { act, fireEvent, render, screen, waitFor } from "@testing-library/react-native";
import { Alert, BackHandler, Linking } from "react-native";

import { App, fakeHost, goTo, MAC } from "../testing/fakes";
import { webViews } from "../testing/webview";

const SITE = { siteId: "site-1", port: 4200, url: "http://127.0.0.1:4200/__ferryx_preview/enter#t=abcdefghijklmnop" };
const mockCore = { startPreview: jest.fn(async () => SITE), stopPreview: jest.fn(async () => true), supplyPreviewTicket: jest.fn(async () => undefined) };
jest.mock("../../../modules/ferryx-core/src", () => ({ bindings: mockCore }));
const MACHINE = { machineId: "m", attachPublicKey: "k", enrollmentEpoch: 1 };

beforeEach(() => {
  jest.clearAllMocks();
  webViews.length = 0;
  jest.spyOn(globalThis, "fetch").mockImplementation(async (url) => new Response(JSON.stringify(String(url).endsWith("/machines") ? [MACHINE] : { sessionId: "s" })));
});

async function open(ticket: { status?: number; json?: unknown } = { json: { ticket: "t" } }, live = true) {
  const host = fakeHost({ "POST /api/v1/socket-ticket": () => ticket });
  await render(<App live={live ? host.connection : null} screen="DevPreview" params={{ computer: MAC, port: 3000 }} />);
  return host;
}

test("the dev server shows in a frame that has no way to the app, and stops when it is left", async () => {
  await open();
  expect(screen.getByTestId("preview-port")).toHaveDisplayValue("3000");
  await fireEvent.press(screen.getByTestId("preview-start"));
  expect(await screen.findByTestId("preview-frame")).toBeOnTheScreen();
  const { props } = webViews[0]!;
  expect(props.source).toEqual({ uri: SITE.url });
  expect(props.onMessage).toBeUndefined();
  expect(props.injectedJavaScript).toBeUndefined();
  await act(async () => goTo.goBack());
  await waitFor(() => expect(mockCore.stopPreview).toHaveBeenCalledWith("site-1"));
});

test("only the site itself loads in the frame; a link elsewhere asks first", async () => {
  const alert = jest.spyOn(Alert, "alert").mockImplementation(() => {});
  const openUrl = jest.spyOn(Linking, "openURL").mockResolvedValue(undefined);
  await open();
  await fireEvent.press(screen.getByTestId("preview-start"));
  await screen.findByTestId("preview-frame");
  const allowed = (url: string, isTopFrame = true) => webViews[0]!.props.onShouldStartLoadWithRequest!({ url, isTopFrame } as never);
  expect(allowed("http://127.0.0.1:4200/page")).toBe(true);
  // The same address in front of another host is another host.
  expect(allowed("http://127.0.0.1.evil.test:4200/")).toBe(false);
  expect(allowed("http://127.0.0.1:4100/other-proxy")).toBe(false);
  expect(allowed("https://example.com/", false)).toBe(false);
  expect(alert).toHaveBeenCalledTimes(1);
  alert.mock.calls[0]![2]![0]!.onPress!();
  expect(allowed("https://example.com/")).toBe(false);
  expect(openUrl).not.toHaveBeenCalled();
  alert.mock.calls[1]![2]![1]!.onPress!();
  expect(openUrl).toHaveBeenCalledWith("https://example.com/");
});

test("a port that cannot be one does not start", async () => {
  await open();
  await fireEvent.changeText(screen.getByTestId("preview-port"), "70000");
  await fireEvent.press(screen.getByTestId("preview-start"));
  expect(mockCore.startPreview).not.toHaveBeenCalled();
  expect(screen.getByText("Enter a number from 1 to 65535.")).toBeOnTheScreen();
});

test("a view-only phone reads why there is no preview", async () => {
  await open({ status: 403 });
  await fireEvent.press(screen.getByTestId("preview-start"));
  expect(await screen.findByText(/This phone is view-only/)).toBeOnTheScreen();
});

test("without a connection there is nothing to start", async () => {
  await open(undefined, false);
  expect(screen.getByTestId("preview-no-machine")).toBeOnTheScreen();
  await fireEvent.press(screen.getByTestId("preview-start"));
  await fireEvent(screen.getByTestId("preview-port"), "submitEditing");
  expect(screen.queryByTestId("preview-cancel")).toBeNull();
  expect(mockCore.startPreview).not.toHaveBeenCalled();
});

test("a rejected external link logs a warning and resets the prompt", async () => {
  const alert = jest.spyOn(Alert, "alert").mockImplementation(() => {});
  jest.spyOn(Linking, "openURL").mockRejectedValueOnce(new Error("no app"));
  const warn = jest.spyOn(console, "warn").mockImplementation(() => {});
  await open();
  await fireEvent.press(screen.getByTestId("preview-start"));
  await screen.findByTestId("preview-frame");
  const allowed = (url: string) => webViews[0]!.props.onShouldStartLoadWithRequest!({ url, isTopFrame: true } as never);
  expect(allowed("https://example.com/")).toBe(false);
  alert.mock.calls[0]![2]![1]!.onPress!();
  await waitFor(() => expect(warn).toHaveBeenCalledWith("no app opens this link", expect.any(Error)));
  expect(allowed("https://example.com/")).toBe(false);
  expect(alert).toHaveBeenCalledTimes(2);
  warn.mockRestore();
});

test("Stop ends the preview and its proxy", async () => {
  await open();
  await fireEvent.press(screen.getByTestId("preview-start"));
  await screen.findByTestId("preview-frame");
  await fireEvent.press(screen.getByTestId("preview-stop"));
  await waitFor(() => expect(mockCore.stopPreview).toHaveBeenCalledWith("site-1"));
  expect(screen.queryByTestId("preview-frame")).toBeNull();
});

test("the system's back leaves a running preview and ends it", async () => {
  const back = jest.spyOn(BackHandler, "addEventListener");
  await open();
  await fireEvent.press(screen.getByTestId("preview-start"));
  await screen.findByTestId("preview-frame");
  // Nothing on this screen holds the gesture back, so the navigator pops it.
  expect(back.mock.calls.map(([, handler]) => (handler as () => boolean | null | undefined)()).some((handled) => handled === true)).toBe(true);
  await waitFor(() => expect(goTo.getCurrentRoute()?.name).toBe("Home"));
  await waitFor(() => expect(mockCore.stopPreview).toHaveBeenCalledWith("site-1"));
});
