import { act, fireEvent, screen } from "@testing-library/react-native";
import { Alert, Platform } from "react-native";

import { RETRY_BASE_MS } from "../../connection/machine";
import { strings } from "../../strings";
import { answer, computer, DRAFT, layOut, openComputer, openPhone, openPhoneAtComputers, openRow, PAIRED, pressInList, refused, SIGNED_IN } from "../testing/phone";
import { statusOf } from "./describe";
import { createMachineTools } from "./tools";

const say = strings.machines;
const press = (testID: string) => fireEvent.press(screen.getByTestId(testID));
const online = () => openComputer().connection;
type Phone = Awaited<ReturnType<typeof openPhone>>;
/** Presses the destructive answer of the last question. Fails when nothing was asked. */
async function confirm() {
  const answer = jest.mocked(Alert.alert).mock.lastCall?.[2]?.find(({ style }) => style === "destructive");
  await act(async () => answer!.onPress!());
}
beforeEach(() => void jest.spyOn(Alert, "alert").mockImplementation(() => undefined));
afterEach(() => jest.restoreAllMocks());

test("a computer that stopped for a reason is retried on its own when asked, the others stay", async () => {
  let broken = true;
  const phone = await openPhoneAtComputers({
    stored: SIGNED_IN,
    computers: [computer("studio"), computer("laptop")],
    open: async (target) => (broken && target.name === "studio" ? Promise.reject(refused("DIRECT_ROUTE_UNAVAILABLE")) : online()),
  });
  await layOut("machines");
  expect(screen.getByText(say.status.failed)).toBeTruthy();
  expect(screen.getByText(say.status.online)).toBeTruthy();
  const before = phone.opened.length;
  broken = false;
  await pressInList(screen.getByText(say.retry));
  await phone.settled();
  expect(phone.opened.slice(before).map(({ name }) => name)).toEqual(["studio"]);
  expect(screen.queryByText(say.status.failed)).toBeNull();
});

test("a computer that could not be reached is tried again without being asked", async () => {
  let broken = true;
  const phone = await openPhoneAtComputers({
    stored: SIGNED_IN,
    computers: [computer("studio"), computer("laptop")],
    open: async (target) => (broken && target.name === "studio" ? Promise.reject(refused("TRANSPORT_ERROR")) : online()),
  });
  await layOut("machines");
  expect(screen.getByText(say.status.failed)).toBeTruthy();
  const before = phone.opened.length;
  broken = false;
  await phone.pass(RETRY_BASE_MS);
  expect(phone.opened.slice(before).map(({ name }) => name)).toEqual(["studio"]);
  expect(screen.queryByText(say.status.failed)).toBeNull();
  expect(screen.getAllByText(say.status.online)).toHaveLength(2);
});

test("when every computer is offline the list says so and keeps them", async () => {
  const phone = await openPhoneAtComputers({ stored: SIGNED_IN, computers: [computer("studio", { online: false })] });
  await layOut("machines");
  expect(screen.getByTestId("all-offline")).toBeTruthy();
  expect(screen.getByText("studio")).toBeTruthy();
  expect(screen.queryByText(say.none)).toBeNull();
  expect(phone.opened).toEqual([]);
});

test("a phone without a network does not blame the computers", async () => {
  const phone = await openPhoneAtComputers({ stored: SIGNED_IN, computers: [computer("studio", { online: false })] });
  await layOut("machines");
  await act(async () => phone.network.change(false));
  expect(screen.getByTestId("all-offline")).toHaveTextContent(say.phoneOffline);
  await act(async () => phone.network.change(true));
  await phone.settled();
  expect(screen.getByTestId("all-offline")).toHaveTextContent(say.allOffline);
});

test("a start without a network shows the computers that were listed last, and signing out removes them", async () => {
  const first = await openPhoneAtComputers({ stored: SIGNED_IN, computers: [computer("studio")] });
  const stored = Object.fromEntries(first.kept);
  await screen.unmount();
  const phone = await openPhoneAtComputers({ stored, service: { computers: jest.fn(async () => new Promise<never>(() => {})) } });
  await layOut("machines");
  expect(screen.getByText("studio")).toBeTruthy();
  await act(() => phone.data.signOut());
  expect([...phone.kept.keys()].filter((key) => key.startsWith("ferryx.native.seen."))).toEqual([]);
});

test("a computer that was offline is tried when the service does not say who is there", async () => {
  const first = await openPhoneAtComputers({ stored: SIGNED_IN, computers: [computer("studio", { online: false })] });
  const stored = Object.fromEntries(first.kept);
  await screen.unmount();
  const phone = await openPhoneAtComputers({ stored, service: { computers: jest.fn(async () => Promise.reject(new TypeError("Network request failed"))) } });
  await phone.settled();
  expect(phone.opened.map(({ name }) => name)).toEqual(["studio"]);
});

test("a start without a network says that the phone is offline", async () => {
  const phone = await openPhoneAtComputers({ stored: SIGNED_IN, service: { computers: jest.fn(async () => Promise.reject(new TypeError("Network request failed"))) } });
  expect(screen.getByText(say.failed)).toBeTruthy();
  await act(async () => phone.network.change(false));
  expect(screen.getByText(say.phoneOffline)).toBeTruthy();
  expect(screen.queryByText(say.failed)).toBeNull();
});

test.each([
  ["the computer", (phone: Phone) => phone.settled()],
  ["its resources", async (phone: Phone) => {
    await press("open-tools");
    await phone.settled();
  }],
])("%s on an offline computer say so without a spinner, and recover by themselves", async (_screen, go) => {
  let there = false;
  const phone = await openPhoneAtComputers({
    stored: SIGNED_IN,
    computers: [computer("studio")],
    open: async () => (there ? online() : Promise.reject(refused("MACHINE_OFFLINE"))),
  });
  await layOut("machines");
  await openRow("machine-account:studio");
  await go(phone);
  const offline = strings.connection.computerOffline("studio");
  for (const ms of [0, 2_500, 60_000]) {
    await phone.pass(ms);
    expect(screen.getByText(offline)).toBeTruthy();
    expect(screen.queryByLabelText(strings.connection.reconnecting("studio"))).toBeNull();
  }
  const before = phone.opened.length;
  await fireEvent.press(screen.getByText(strings.connection.tryAgain));
  await phone.settled();
  expect(phone.opened.length).toBe(before + 1);
  expect(screen.getByText(offline)).toBeTruthy();
  there = true;
  await phone.pass(30_000);
  expect(screen.queryByText(offline)).toBeNull();
});

test("a row names the route and how long its computer takes to answer", async () => {
  const studio = openComputer();
  const phone = await openPhoneAtComputers({ stored: SIGNED_IN, computers: [computer("studio")], open: async () => studio.connection });
  await layOut("machines");
  expect(screen.getByText(new RegExp(`^${strings.connection.route.relay} · 0 ms`))).toBeTruthy();
  await act(async () => studio.changeRoute("webrtc"));
  await phone.settled();
  expect(screen.getByText(new RegExp(`^${strings.connection.route.webrtc}`))).toBeTruthy();
});

test("without an account and without pairings the list says how to get computers", async () => {
  const phone = await openPhone({ stored: PAIRED });
  await press("paired-computers");
  await phone.header(strings.home.computers);
  await act(async () => phone.data.forgetHost("https://relay.ferryx.dev/host/attic"));
  await phone.settled();
  await layOut("machines");
  expect(screen.getByText(say.nonePaired)).toBeTruthy();
});

test("opening a paired computer makes it the last used one", async () => {
  const phone = await openPhone({ stored: PAIRED });
  await press("paired-computers");
  await phone.header(strings.home.computers);
  await layOut("machines");
  await openRow("machine-paired:https://relay.ferryx.dev/host/attic");
  await phone.settled();
  expect(screen.getByTestId("machine")).toBeTruthy();
  expect(phone.data.hosts()[0]?.active).toBe(true);
});

test("a computer of the account is opened without a code", async () => {
  const phone = await openPhoneAtComputers({ stored: SIGNED_IN, computers: [computer("studio")] });
  expect(phone.opened).toEqual([{ kind: "account", machineId: "studio", name: "studio" }]);
  await layOut("machines");
  expect(screen.getByText(say.status.online)).toBeTruthy();
  expect(Alert.alert).not.toHaveBeenCalled();
});

test("a slow first list leads to the connection details", async () => {
  const phone = await openPhoneAtComputers({ stored: SIGNED_IN, service: { computers: jest.fn(() => new Promise<never>(() => {})) } });
  await phone.pass(10_000);
  await fireEvent.press(screen.getByText(say.details));
  expect(screen.getByTestId("connection-details")).toBeTruthy();
});

test("after an update the same screen checks again and goes on", async () => {
  let old = true;
  const phone = await openPhoneAtComputers({ stored: SIGNED_IN, computers: [computer("studio")], open: async () => (old ? Promise.reject(refused("UPDATE_REQUIRED")) : online()) });
  await layOut("machines");
  await openRow("machine-account:studio");
  await phone.settled();
  old = false;
  await fireEvent.press(screen.getByText(say.update.check));
  await phone.settled();
  expect(screen.queryByText(say.update.title)).toBeNull();
  expect(screen.getByTestId("machine")).toBeTruthy();
});

test("a pairing that the computer refuses is replaced through the sign-in, and drafts stay", async () => {
  const phone = await openPhone({ stored: { ...PAIRED, ...DRAFT }, open: async () => Promise.reject(refused("REPAIR_REQUIRED")) });
  await press("paired-computers");
  await phone.header(strings.home.computers);
  await layOut("machines");
  expect(screen.getByText(say.status.unpaired)).toBeTruthy();
  await openRow("machine-paired:https://relay.ferryx.dev/host/attic");
  await phone.settled();
  await fireEvent.press(screen.getByText(strings.connection.signInAgain));
  expect(phone.data.hosts()).toHaveLength(1);
  await confirm();
  await phone.settled();
  expect(screen.getByTestId("sign-in")).toBeTruthy();
  expect(phone.data.hosts()).toHaveLength(0);
  expect(phone.kept.has("ferryx.chatDraft.a")).toBe(true);
});

test("the plan limit closes the connections, and says what is used and until when", async () => {
  Platform.OS = "ios";
  const studio = openComputer();
  const phone = await openPhoneAtComputers({ stored: { ...SIGNED_IN, ...DRAFT }, computers: [computer("studio")], open: async () => studio.connection });
  expect(studio.connection).toMatchObject({ closes: 0 });
  jest.mocked(phone.service.entitlement).mockResolvedValue({ plan: "free", status: "stopped", limit: 1, used: 3, graceEndsAt: 1_798_000_000 });
  jest.mocked(phone.service.computers).mockRejectedValue(refused("REMOTE_SUSPENDED", 402, { plan: "free", status: "stopped", graceEndsAt: 1_798_000_000 }));
  await phone.pass(30_000);
  expect(screen.getByTestId("plan-limit")).toBeTruthy();
  expect(screen.getByText(new RegExp(strings.account.plan.usage(3, 1)))).toBeTruthy();
  expect(screen.getByText(/Grace period end/)).toBeTruthy();
  expect(studio.connection).toMatchObject({ closes: 1 });
  await press("plan-sign-out");
  await phone.settled();
  expect(jest.mocked(Alert.alert).mock.lastCall?.slice(0, 2)).toEqual([strings.account.signOutQuestion, strings.account.signOutDetail]);
  expect(phone.kept.has("ferryx.chatDraft.a")).toBe(true);
  await confirm();
  await phone.settled();
  expect(screen.getByTestId("sign-in")).toBeTruthy();
  expect(phone.kept.has("ferryx.chatDraft.a")).toBe(false);
});

test("a computer whose key is unknown is not called unpaired", () => {
  const of = (code: "MACHINE_KEY_CHANGED" | "REPAIR_REQUIRED") =>
    statusOf({ target: { kind: "account", machineId: "m", name: "M" }, listed: true, phase: { name: "stopped", fault: { code, retry: "person" } } as never }).label;
  expect([of("MACHINE_KEY_CHANGED"), of("REPAIR_REQUIRED")]).toEqual([say.status.unknown, say.status.unpaired]);
});

test("triage goes to the computer that is chosen at that moment, and can be undone", async () => {
  const path = "/api/v1/agent-control/team/triage";
  const session = { sessionId: "s1", triage: { episode: "e1", triageRevision: 4 } };
  const [first, second] = [openComputer(), openComputer({ [path]: () => answer({ session }) })];
  let chosen = first.connection;
  const tools = createMachineTools(() => chosen);
  chosen = second.connection;
  expect(await tools.triage({ sessionId: "s1", state: "done" })).toEqual({ sessionId: "s1", expectedEpisode: "e1", expectedRevision: 4 });
  expect(await tools.triage({ sessionId: "s1", state: "open" })).toBeNull();
  expect(first.asked).toEqual([]);
  expect(second.asked[0]).toEqual({ path, body: { sessionId: "s1", state: "done" } });
});
