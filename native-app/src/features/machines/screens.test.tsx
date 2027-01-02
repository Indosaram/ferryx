import { act, fireEvent, screen, waitFor } from "@testing-library/react-native";
import * as Camera from "expo-camera";
import { Alert, Linking, Platform } from "react-native";

import { prepareScanner, scanCode } from "../../../modules/ferryx-scanner";
import { strings } from "../../strings";
import { answer, computer, layOut, openComputer, openPhone, openPhoneAtComputers, openRow, PAIRED, refused, RELAY, SIGNED_IN } from "../testing/phone";

jest.mock("../../../modules/ferryx-scanner", () => ({ prepareScanner: jest.fn(async () => undefined), scanCode: jest.fn() }));
jest.mock("expo-camera", () => ({ CameraView: jest.requireActual("react-native").View, useCameraPermissions: jest.fn() }));

const say = strings.machines;
const press = (testID: string) => fireEvent.press(screen.getByTestId(testID));
const request = { requestId: "q1", machineId: "box", expiresAt: 1_798_000_000, name: "Box", platform: "linux", address: "192.0.2.4" };
const camera = (permission: object, ask = jest.fn()) => {
  jest.mocked(Camera.useCameraPermissions).mockReturnValue([permission, ask, jest.fn()] as never);
  return ask;
};

beforeEach(() => void jest.spyOn(Alert, "alert").mockImplementation(() => undefined));
afterEach(() => jest.restoreAllMocks());

test("the list shows each computer with its state and what its agents do", async () => {
  await openPhoneAtComputers({
    stored: { ...SIGNED_IN, ...PAIRED },
    computers: [computer("studio"), computer("laptop", { online: false })],
    open: async (target) =>
      openComputer(
        target.name === "studio"
          ? {
              "/api/v1/sessions": () => answer({ sessions: [{ running: true, agentType: "claude", target: { sessionId: "s1" } }, { running: true, agentType: "codex", target: { sessionId: "s2" } }] }),
              "/api/v1/workspace/state": () => answer({ sessionAttention: [{ backendSessionId: "s2", state: "waiting" }] }),
            }
          : {},
      ).connection,
  });
  await layOut("machines");
  expect(screen.getByText("studio")).toBeTruthy();
  expect(screen.getByText("Attic")).toBeTruthy();
  expect(screen.getByText(say.status.offline)).toBeTruthy();
  expect(screen.getByText(new RegExp("1 waiting for you"))).toBeTruthy();
});

test("one spinner for the first load, and its own words when it takes long", async () => {
  const phone = await openPhoneAtComputers({ stored: SIGNED_IN, service: { computers: jest.fn(() => new Promise<never>(() => {})) } });
  expect(screen.getAllByLabelText(say.loading)).toHaveLength(1);
  await phone.pass(10_000);
  expect(screen.getByText(say.slow)).toBeTruthy();
});

test("an account without computers says how to add one; a list that failed can be asked for again", async () => {
  const computers = jest.fn(async () => Promise.reject(new TypeError("Network request failed")));
  const phone = await openPhoneAtComputers({ stored: SIGNED_IN, service: { computers } });
  await layOut("machines");
  expect(screen.getByText(say.failed)).toBeTruthy();
  expect(screen.queryByText(say.none)).toBeNull();
  jest.mocked(phone.service.computers).mockResolvedValue([]);
  await fireEvent.press(screen.getByText(say.retry));
  await phone.settled();
  expect(screen.getByText(say.none)).toBeTruthy();
});

test("a computer that is added by its code is approved only after the question", async () => {
  const findRequest = jest.fn(async () => request);
  const phone = await openPhoneAtComputers({ stored: SIGNED_IN, computers: [computer("studio")], service: { findRequest } });
  await phone.header(say.add);
  await fireEvent.changeText(screen.getByTestId("join-code"), "abc");
  await press("find-computer");
  expect(screen.getByText(say.addComputer.errors.code)).toBeTruthy();
  expect(findRequest).not.toHaveBeenCalled();
  await fireEvent.changeText(screen.getByTestId("join-code"), "abcd efgh");
  await press("find-computer");
  await phone.settled();
  expect(findRequest).toHaveBeenCalledWith(expect.anything(), "ABCD-EFGH");
  expect(phone.service.approve).not.toHaveBeenCalled();
  expect(screen.getByText("192.0.2.4")).toBeTruthy();
  await press("approve");
  await phone.settled();
  expect(phone.service.approve).toHaveBeenCalledWith(expect.anything(), request, "ABCD-EFGH");
  await layOut("machines");
  expect(screen.getByTestId("joining")).toBeTruthy();
  // The service lists it before it is connected: one row, still waiting, and no word of computers being offline.
  jest.mocked(phone.service.computers).mockResolvedValue([computer("box", { name: "Box", online: false })]);
  await phone.pass(5_000);
  expect(screen.queryByTestId("joining")).toBeNull();
  expect(screen.getAllByText("Box")).toHaveLength(1);
  expect(screen.getByText(say.joining)).toBeTruthy();
  expect(screen.queryByTestId("all-offline")).toBeNull();
  jest.mocked(phone.service.computers).mockResolvedValue([computer("studio"), computer("box", { name: "Box" })]);
  await phone.pass(30_000);
  expect(screen.queryByTestId("joining")).toBeNull();
  expect(screen.getByText("Box")).toBeTruthy();
  expect(screen.queryByText(say.joining)).toBeNull();
});

test("a request that is not mine is refused", async () => {
  const phone = await openPhoneAtComputers({ stored: SIGNED_IN, service: { findRequest: jest.fn(async () => request) } });
  await phone.header(say.add);
  await fireEvent.changeText(screen.getByTestId("join-code"), "ABCD-EFGH");
  await press("find-computer");
  await phone.settled();
  await press("deny");
  await phone.settled();
  expect(phone.service.deny).toHaveBeenCalledTimes(1);
  expect(phone.service.approve).not.toHaveBeenCalled();
});

test("the camera reads the code of this service once and ignores another", async () => {
  camera({ granted: true, canAskAgain: true });
  const findRequest = jest.fn(async () => request);
  const phone = await openPhoneAtComputers({ stored: SIGNED_IN, service: { findRequest } });
  await phone.header(say.add);
  await press("open-scanner");
  await fireEvent(screen.getByTestId("camera"), "barcodeScanned", { data: "https://evil.test/approve?code=ABCD-EFGH" });
  expect(screen.getByText(say.addComputer.errors.otherServer)).toBeTruthy();
  const view = screen.getByTestId("camera");
  await act(async () => {
    for (let frame = 0; frame < 3; frame += 1) view.props.onBarcodeScanned({ data: `${RELAY}/approve?code=ABCD-EFGH` });
  });
  await phone.settled();
  expect(findRequest).toHaveBeenCalledTimes(1);
  expect(screen.getByTestId("approve")).toBeTruthy();
});

test("Android reads the code with the scanner of the system, which asks for no permission", async () => {
  const findRequest = jest.fn(async () => request);
  const phone = await openPhoneAtComputers({ stored: SIGNED_IN, service: { findRequest } });
  await phone.header(say.add);
  jest.replaceProperty(Platform, "OS", "android");
  const scan = jest.mocked(scanCode);
  // Play services may have to fetch the scanner first: the button says that it works on it, and the code can be typed.
  let ready = () => {};
  jest.mocked(prepareScanner).mockReturnValueOnce(new Promise((resolve) => { ready = resolve; }));
  scan.mockResolvedValueOnce(null);
  await press("open-scanner");
  expect(screen.getByTestId("open-scanner")).toBeBusy();
  expect(screen.getByTestId("join-code")).toBeEnabled();
  expect(scan).not.toHaveBeenCalled();
  ready();
  await phone.settled();
  expect(scan).toHaveBeenCalledTimes(1);
  expect(screen.getByTestId("open-scanner")).not.toBeBusy();
  expect(findRequest).not.toHaveBeenCalled();
  scan.mockResolvedValueOnce("https://evil.test/approve?code=ABCD-EFGH");
  await press("open-scanner");
  await phone.settled();
  expect(screen.getByText(say.addComputer.errors.otherServer)).toBeTruthy();
  const warn = jest.spyOn(console, "warn").mockImplementation(() => {});
  scan.mockRejectedValueOnce(new Error("no Play services"));
  await press("open-scanner");
  await phone.settled();
  expect(screen.getByText(say.scanner.unavailable)).toBeTruthy();
  expect(warn).toHaveBeenCalledWith("The scanner did not open", "no Play services");
  warn.mockRestore();
  scan.mockResolvedValueOnce(`${RELAY}/approve?code=ABCD-EFGH`);
  await press("open-scanner");
  await phone.settled();
  expect(findRequest).toHaveBeenCalledTimes(1);
  expect(screen.getByTestId("approve")).toBeTruthy();
});

test.each<[string, (phone: Awaited<ReturnType<typeof openPhone>>) => unknown]>([
  ["typed the code", async () => {
    await fireEvent.changeText(screen.getByTestId("join-code"), "ABCD-EFGH");
    await press("find-computer");
  }],
  ["left the app", (phone) => act(async () => phone.app.show(false))],
])("the scanner does not open over a person who has %s meanwhile", async (_what, leave) => {
  const phone = await openPhoneAtComputers({ stored: SIGNED_IN, service: { findRequest: jest.fn(async () => request) } });
  await phone.header(say.add);
  jest.replaceProperty(Platform, "OS", "android");
  jest.mocked(scanCode).mockClear();
  let ready = () => {};
  jest.mocked(prepareScanner).mockReturnValueOnce(new Promise((resolve) => { ready = resolve; }));
  await press("open-scanner");
  await leave(phone);
  await phone.settled();
  ready();
  await phone.settled();
  expect(scanCode).not.toHaveBeenCalled();
  expect(screen.getByTestId("open-scanner", { includeHiddenElements: true })).not.toBeBusy();
});

test("the scanner opens by itself when Play services finish downloading it", async () => {
  const phone = await openPhoneAtComputers({ stored: SIGNED_IN });
  await phone.header(say.add);
  jest.replaceProperty(Platform, "OS", "android");
  const scan = jest.mocked(scanCode);
  scan.mockClear();
  scan.mockRejectedValueOnce(Object.assign(new Error("still downloading"), { code: "SCANNER_DOWNLOADING" })).mockResolvedValueOnce(null);
  await press("open-scanner");
  await waitFor(() => expect(scan).toHaveBeenCalledTimes(2), { timeout: 4_000 });
  await phone.settled();
  expect(screen.queryByText(say.scanner.unavailable)).toBeNull();
});

test("a second tap does not start preparing the scanner twice", async () => {
  const phone = await openPhoneAtComputers({ stored: SIGNED_IN });
  await phone.header(say.add);
  jest.replaceProperty(Platform, "OS", "android");
  const prepare = jest.mocked(prepareScanner);
  const scan = jest.mocked(scanCode);
  prepare.mockClear();
  scan.mockClear();
  let ready = () => {};
  prepare.mockReturnValueOnce(new Promise((resolve) => { ready = resolve; }));
  scan.mockResolvedValueOnce(null);
  const button = screen.getByTestId("open-scanner");
  await act(async () => {
    fireEvent.press(button);
    fireEvent.press(button);
  });
  await press("open-scanner");
  expect(prepare).toHaveBeenCalledTimes(1);
  ready();
  await phone.settled();
  expect(scan).toHaveBeenCalledTimes(1);
});

test("a scanner that fails after leaving the app does not report an error", async () => {
  const warn = jest.spyOn(console, "warn").mockImplementation(() => {});
  const phone = await openPhoneAtComputers({ stored: SIGNED_IN });
  await phone.header(say.add);
  jest.replaceProperty(Platform, "OS", "android");
  const prepare = jest.mocked(prepareScanner);
  let fail: (error: Error) => void = () => {};
  prepare.mockReturnValueOnce(new Promise((_resolve, reject) => { fail = reject; }));
  await press("open-scanner");
  await act(async () => phone.app.show(false));
  fail(new Error("Play services did not install it in time"));
  await phone.settled();
  expect(warn).not.toHaveBeenCalled();
  expect(screen.queryByText(say.scanner.unavailable)).toBeNull();
  expect(screen.getByTestId("open-scanner")).not.toBeBusy();
  warn.mockRestore();
});

test("without the camera the code can still be typed", async () => {
  const ask = camera({ granted: false, canAskAgain: false });
  const phone = await openPhoneAtComputers({ stored: SIGNED_IN });
  await phone.header(say.add);
  await press("open-scanner");
  expect(ask).not.toHaveBeenCalled();
  expect(screen.getByText(say.scanner.blocked)).toBeTruthy();
  await press("type-instead");
  expect(screen.getByTestId("join-code")).toBeTruthy();
});

test("an open computer leads to its resources and agent accounts", async () => {
  let enabled = true;
  let accept = true;
  const studio = openComputer({
    "/api/v1/resources": () => answer({ cpuCount: 8, cpuUtilization: 0.25, memoryTotalBytes: 32 * 1024 ** 3, memoryUsedBytes: 8 * 1024 ** 3, uptimeSeconds: 90_000 }),
    "/api/v1/agent-accounts": () => answer({ profiles: [{ id: "a1", provider: "claude", label: "Work", enabled }] }),
    "/api/v1/agent-accounts/toggle": () => (accept ? answer({ ok: (enabled = !enabled) }) : answer({ code: "FAILED" }, 500)),
  });
  const phone = await openPhoneAtComputers({ stored: SIGNED_IN, computers: [computer("studio")], open: async () => studio.connection });
  await layOut("machines");
  await openRow("machine-account:studio");
  await phone.settled();
  await press("open-tools");
  await phone.settled();
  expect(screen.getByText("25%")).toBeTruthy();
  expect(screen.getByText(say.resources.of("8.0 GB", "32 GB"))).toBeTruthy();
  expect(screen.getByText("1 d 1 h")).toBeTruthy();
  await press("account-a1");
  await phone.settled();
  expect(studio.asked.find(({ path }) => path.endsWith("toggle"))?.body).toEqual({ accountId: "a1", enabled: false });
  accept = false;
  await press("account-a1");
  await phone.settled();
  expect(screen.getByText(say.resources.toggleFailed("Work"))).toBeTruthy();
  expect(screen.getByTestId("account-a1")).not.toBeChecked();
});

test("a computer that reports nothing says so instead of numbers", async () => {
  const phone = await openPhoneAtComputers({ stored: SIGNED_IN, computers: [computer("studio")] });
  await layOut("machines");
  await openRow("machine-account:studio");
  await phone.settled();
  await press("open-tools");
  await phone.settled();
  expect(screen.getByText(say.resources.unsupported)).toBeTruthy();
});

test("versions that do not fit together ask for an update", async () => {
  const phone = await openPhoneAtComputers({ stored: SIGNED_IN, computers: [computer("studio")], open: async () => Promise.reject(refused("UPDATE_REQUIRED")) });
  await layOut("machines");
  await openRow("machine-account:studio");
  await phone.settled();
  expect(screen.getByText(say.update.title)).toBeTruthy();
});

test("the details name the network, the service and the computer", async () => {
  const phone = await openPhoneAtComputers({ stored: SIGNED_IN, computers: [computer("studio")] });
  await layOut("machines");
  await openRow("machine-account:studio");
  await phone.settled();
  await press("open-details");
  expect(screen.getByText("relay.ferryx.dev")).toBeTruthy();
  await press("direct-path");
  const [target] = phone.opened;
  expect(phone.engine.preferences(target!).directPath).toBe(false);
  await act(async () => phone.network.change(false));
  expect(screen.getByText(say.connection.noNetwork)).toBeTruthy();
});

test("a pairing is forgotten after the question, with the key of its computer", async () => {
  const phone = await openPhone({ stored: PAIRED });
  await press("paired-computers");
  await phone.header(strings.home.computers);
  await layOut("machines");
  expect(screen.getByText("Attic")).toBeTruthy();
  await fireEvent(screen.getByTestId(/^machine-paired:/), "pressAction", { nativeEvent: { event: say.remove } });
  expect(phone.data.hosts()).toHaveLength(1);
  const buttons = jest.mocked(Alert.alert).mock.lastCall?.[2] ?? [];
  await act(async () => buttons.find(({ style }) => style === "destructive")?.onPress?.());
  await phone.settled();
  expect(phone.data.hosts()).toHaveLength(0);
  expect(phone.engine).toMatchObject({ forgotten: ["attic"] });
});

test("checking a plan limit while offline keeps the notice and does not reopen cached computers", async () => {
  const phone = await openPhoneAtComputers({ stored: SIGNED_IN, computers: [computer("studio")] });
  await layOut("machines");
  jest.mocked(phone.service.computers).mockRejectedValueOnce(refused("PLAN_LIMIT", 402));
  jest.mocked(phone.service.entitlement).mockRejectedValueOnce(new TypeError("Network request failed"));
  await phone.pass(30_000);
  expect(screen.getByTestId("plan-limit")).toBeTruthy();
  const openedBefore = phone.opened.length;
  jest.mocked(phone.service.entitlement).mockRejectedValueOnce(new TypeError("Network request failed"));
  jest.mocked(phone.service.computers).mockRejectedValueOnce(new TypeError("Network request failed"));
  await press("plan-retry");
  await phone.settled();
  expect(screen.getByTestId("plan-limit")).toBeTruthy();
  expect(phone.opened.length).toBe(openedBefore);
});

test("retrying a slow first load returns to the slow notice if it hangs again", async () => {
  const phone = await openPhoneAtComputers({ stored: SIGNED_IN, service: { computers: jest.fn(() => new Promise<never>(() => {})) } });
  await phone.pass(10_000);
  expect(screen.getByText(say.slow)).toBeTruthy();
  await fireEvent.press(screen.getByText(say.retry));
  expect(screen.queryByText(say.slow)).toBeNull();
  await phone.pass(10_000);
  expect(screen.getByText(say.slow)).toBeTruthy();
});

test("leaving AddComputer while looking up a code does not open ApproveComputer later", async () => {
  let resolveRequest: (value: typeof request) => void = () => {};
  const findRequest = jest.fn(() => new Promise<typeof request>((resolve) => { resolveRequest = resolve; }));
  const phone = await openPhoneAtComputers({ stored: SIGNED_IN, service: { findRequest } });
  await phone.header(say.add);
  await fireEvent.changeText(screen.getByTestId("join-code"), "ABCD-EFGH");
  await press("find-computer");
  await act(async () => phone.navigation.goBack());
  resolveRequest(request);
  await phone.settled();
  expect(phone.navigation.getCurrentRoute()).toMatchObject({ name: "Machines" });
});

test("double-tapping Continue on AddComputer only looks up the code once", async () => {
  let resolveRequest: (value: typeof request) => void = () => {};
  const findRequest = jest.fn(() => new Promise<typeof request>((resolve) => { resolveRequest = resolve; }));
  const phone = await openPhoneAtComputers({ stored: SIGNED_IN, service: { findRequest } });
  await phone.header(say.add);
  await fireEvent.changeText(screen.getByTestId("join-code"), "ABCD-EFGH");
  const button = screen.getByTestId("find-computer");
  await act(async () => {
    await Promise.all([fireEvent.press(button), fireEvent.press(button)]);
  });
  expect(findRequest).toHaveBeenCalledTimes(1);
  resolveRequest(request);
  await phone.settled();
});

test("leaving SignIn while sending a link does not hijack navigation to CheckEmail", async () => {
  let resolveLogin: (handle: string) => void = () => {};
  const requestLogin = jest.fn(() => new Promise<string>((resolve) => { resolveLogin = resolve; }));
  const phone = await openPhone({ stored: PAIRED, service: { requestLogin } });
  await fireEvent.changeText(screen.getByTestId("email"), "me@example.com");
  await press("send-link");
  await press("paired-computers");
  expect(phone.navigation.getCurrentRoute()).toMatchObject({ name: "Home" });
  resolveLogin("handle-1");
  await phone.settled();
  expect(phone.navigation.getCurrentRoute()).toMatchObject({ name: "Home" });
});

test("dismissing ApproveComputer while approving does not pop AddComputer afterward", async () => {
  let resolveApprove: () => void = () => {};
  const approve = jest.fn(() => new Promise<void>((resolve) => { resolveApprove = resolve; }));
  const phone = await openPhoneAtComputers({ stored: SIGNED_IN, service: { findRequest: jest.fn(async () => request), approve } });
  await phone.header(say.add);
  await fireEvent.changeText(screen.getByTestId("join-code"), "ABCD-EFGH");
  await press("find-computer");
  await phone.settled();
  await press("approve");
  await act(async () => phone.navigation.goBack());
  expect(phone.navigation.getCurrentRoute()).toMatchObject({ name: "AddComputer" });
  resolveApprove();
  await phone.settled();
  expect(phone.navigation.getCurrentRoute()).toMatchObject({ name: "AddComputer" });
});

test("an empty Android scan result reports an invalid QR code instead of silent cancel", async () => {
  const phone = await openPhoneAtComputers({ stored: SIGNED_IN });
  await phone.header(say.add);
  jest.replaceProperty(Platform, "OS", "android");
  jest.mocked(scanCode).mockResolvedValueOnce("");
  await press("open-scanner");
  await phone.settled();
  expect(screen.getByText(say.addComputer.errors.notFerryx)).toBeTruthy();
});

test("rapidly tapping two agent account switches sends only one toggle request", async () => {
  let finishToggle: () => void = () => {};
  const studio = openComputer({
    "/api/v1/resources": () => answer({}),
    "/api/v1/agent-accounts": () =>
      answer({
        profiles: [
          { id: "a1", provider: "claude", label: "Work", enabled: true },
          { id: "a2", provider: "codex", label: "Home", enabled: true },
        ],
      }),
    "/api/v1/agent-accounts/toggle": () => new Promise((resolve) => { finishToggle = () => resolve(answer({ ok: true })); }),
  });
  const phone = await openPhoneAtComputers({ stored: SIGNED_IN, computers: [computer("studio")], open: async () => studio.connection });
  await layOut("machines");
  await openRow("machine-account:studio");
  await phone.settled();
  await press("open-tools");
  await phone.settled();
  const first = screen.getByTestId("account-a1");
  const second = screen.getByTestId("account-a2");
  await act(async () => {
    await Promise.all([fireEvent.press(first), fireEvent.press(second)]);
  });
  expect(studio.asked.filter(({ path }) => path.endsWith("toggle"))).toHaveLength(1);
  finishToggle();
  await phone.settled();
});

test("failing to open pricing does not leave an unhandled rejection", async () => {
  const openURL = jest.spyOn(Linking, "openURL").mockRejectedValueOnce(new Error("no browser"));
  const phone = await openPhoneAtComputers({ stored: SIGNED_IN, service: { computers: jest.fn(async () => { throw refused("PLAN_LIMIT", 402); }) } });
  jest.replaceProperty(Platform, "OS", "android");
  await phone.settled();
  await press("pricing");
  await phone.settled();
  expect(openURL).toHaveBeenCalledTimes(1);
});

test("failing to open system settings does not leave an unhandled rejection", async () => {
  camera({ granted: false, canAskAgain: false });
  const openSettings = jest.spyOn(Linking, "openSettings").mockRejectedValueOnce(new Error("no settings"));
  const phone = await openPhoneAtComputers({ stored: SIGNED_IN });
  await phone.header(say.add);
  await press("open-scanner");
  await fireEvent.press(screen.getByText(say.scanner.settings));
  await phone.settled();
  expect(openSettings).toHaveBeenCalledTimes(1);
});

test("approving a computer from empty Home returns to Home instead of pushing Machines", async () => {
  const phone = await openPhone({
    stored: SIGNED_IN,
    computers: [],
    service: { findRequest: jest.fn(async () => request) },
  });
  await fireEvent.press(screen.getByText(say.add));
  await fireEvent.changeText(screen.getByTestId("join-code"), "ABCD-EFGH");
  await press("find-computer");
  await phone.settled();
  await press("approve");
  await phone.settled();
  expect(phone.navigation.getCurrentRoute()).toMatchObject({ name: "Home" });
  expect(phone.navigation.getRootState()?.routes.map(({ name }) => name)).toEqual(["Home"]);
});
