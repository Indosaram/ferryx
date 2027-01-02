import { act, fireEvent, screen } from "@testing-library/react-native";
import { Alert, Linking, Platform } from "react-native";

import { strings } from "../../strings";
import { computer, DRAFT, openPhone, PAIRED, refused, RELAY, SIGNED_IN } from "../testing/phone";
import { PRICING_URL } from "./PlanLimitNotice";
import { POLL_MS } from "./signIn";

const say = strings.account;
const press = (testID: string) => fireEvent.press(screen.getByTestId(testID));
const approved = { status: "approved", token: "account-2", accountId: "me", email: "me@example.com" } as const;

async function ask(email = "me@example.com") {
  await fireEvent.changeText(screen.getByTestId("email"), email);
  await press("send-link");
}

/** Presses the destructive answer of the last question. */
async function confirm() {
  const buttons = jest.mocked(Alert.alert).mock.lastCall?.[2] ?? [];
  await act(async () => buttons.find(({ style }) => style === "destructive")?.onPress?.());
}

beforeEach(() => void jest.spyOn(Alert, "alert").mockImplementation(() => undefined));
afterEach(() => jest.restoreAllMocks());

test("the first screen of a phone without an account is the sign-in; the emailed link leads to the computers", async () => {
  const phone = await openPhone({ computers: [computer("studio")] });
  expect(screen.getByTestId("sign-in")).toBeTruthy();
  await ask();
  await phone.settled();
  expect(screen.getByTestId("check-email")).toBeTruthy();
  expect(screen.getByText(say.signIn.waiting("me@example.com"))).toBeTruthy();
  jest.mocked(phone.service.pollLogin).mockResolvedValue(approved);
  await phone.pass(POLL_MS);
  expect(screen.queryByTestId("check-email")).toBeNull();
  expect(phone.navigation.getCurrentRoute()?.name).toBe("Home");
  expect(phone.data.session()).toMatchObject({ token: "account-2", origin: RELAY });
  expect(phone.data.accountEmail()).toBe("me@example.com");
});

test("an app that the system ended opens where the person left it, and the confirmed link signs in", async () => {
  const before = await openPhone();
  await ask();
  await before.settled();
  await screen.unmount();
  const phone = await openPhone({ stored: Object.fromEntries(before.kept), service: { pollLogin: jest.fn(async () => ({ status: "pending" }) as const) } });
  expect(screen.getByTestId("check-email")).toBeTruthy();
  jest.mocked(phone.service.pollLogin).mockResolvedValue(approved);
  await phone.pass(POLL_MS);
  expect(phone.navigation.getCurrentRoute()?.name).toBe("Home");
  expect([...phone.kept.values()].join()).not.toContain("handle-1");
});

test("a typing mistake is said at the field, and typing again takes it away", async () => {
  const phone = await openPhone({ service: { requestLogin: jest.fn(async () => Promise.reject(refused("BAD_REQUEST", 400))) } });
  await ask("me@");
  await phone.settled();
  expect(screen.getByText(say.signIn.errors.badEmail)).toBeTruthy();
  await fireEvent.changeText(screen.getByTestId("email"), "me@example.com");
  expect(screen.queryByText(say.signIn.errors.badEmail)).toBeNull();
});

test("a link that ran out is replaced from the same screen", async () => {
  const phone = await openPhone();
  await ask();
  await phone.settled();
  jest.mocked(phone.service.pollLogin).mockRejectedValue(refused("LOGIN_CODE_EXPIRED", 401));
  await phone.pass(POLL_MS);
  expect(screen.getByText(say.signIn.errors.expired)).toBeTruthy();
  await press("resend");
  await phone.settled();
  expect(phone.service.requestLogin).toHaveBeenCalledTimes(2);
  expect(screen.queryByText(say.signIn.errors.expired)).toBeNull();
});

test("without an account the paired computers stay within reach", async () => {
  const phone = await openPhone({ stored: PAIRED });
  await press("paired-computers");
  expect(phone.navigation.getCurrentRoute()?.name).toBe("Home");
});

test("a session the service revoked asks for one sign-in and keeps drafts and paired computers", async () => {
  const phone = await openPhone({
    stored: { ...SIGNED_IN, ...PAIRED, ...DRAFT },
    service: { computers: jest.fn(async () => Promise.reject(refused("UNAUTHORIZED", 401))), entitlement: jest.fn(async () => Promise.reject(refused("UNAUTHORIZED", 401))) },
  });
  expect(screen.getAllByTestId("sign-in")).toHaveLength(1);
  expect(screen.getAllByText(strings.connection.signedOut)).toHaveLength(1);
  expect(phone.navigation.getCurrentRoute()?.name).not.toBe("Home");
  await phone.pass(120_000);
  expect(screen.getAllByTestId("sign-in")).toHaveLength(1);
  expect(Alert.alert).not.toHaveBeenCalled();
  expect(phone.data.hosts()).toHaveLength(1);
  expect(phone.kept.get("ferryx.chatDraft.a")).toBe(DRAFT["ferryx.chatDraft.a"]);
});

test("signing out is asked first, tells the service and shows the sign-in", async () => {
  const phone = await openPhone({ stored: { ...SIGNED_IN, ...DRAFT } });
  await phone.header(say.open);
  expect(screen.getByText("me@example.com")).toBeTruthy();
  await press("sign-out");
  expect(phone.data.session()).not.toBeNull();
  await confirm();
  await phone.settled();
  expect(phone.service.logout).toHaveBeenCalledWith(expect.objectContaining({ token: "account-1" }));
  expect(phone.data.session()).toBeNull();
  expect(phone.kept.has("ferryx.chatDraft.a")).toBe(false);
  expect(screen.getByTestId("sign-in")).toBeTruthy();
  expect(screen.queryByText(strings.connection.signedOut)).toBeNull();
});

test("a sign-out that this phone could not store says so", async () => {
  const phone = await openPhone({ stored: SIGNED_IN });
  await phone.header(say.open);
  await press("sign-out");
  jest.spyOn(phone.data, "signOut").mockRejectedValue(new Error("no space"));
  await confirm();
  await phone.settled();
  expect(jest.mocked(Alert.alert).mock.lastCall?.[0]).toBe(say.signOutFailed);
  expect(screen.getByTestId("account")).toBeTruthy();
});

describe("deleting the account", () => {
  async function open(service = {}) {
    const phone = await openPhone({ stored: SIGNED_IN, service });
    await phone.header(say.open);
    await press("open-delete");
    return phone;
  }

  test("needs the email, then ends at the sign-in", async () => {
    const phone = await open();
    await press("confirm-delete");
    expect(phone.service.deleteAccount).not.toHaveBeenCalled();
    await fireEvent.changeText(screen.getByTestId("confirm-email"), " me@example.com ");
    await press("confirm-delete");
    await phone.settled();
    expect(phone.service.deleteAccount).toHaveBeenCalledWith(expect.objectContaining({ token: "account-1" }), "me@example.com");
    expect(phone.data.session()).toBeNull();
    expect(screen.getByTestId("sign-in")).toBeTruthy();
  });

  test.each([
    [refused("CONFIRMATION_MISMATCH", 400), say.remove.errors.mismatch],
    [refused("SUBSCRIPTION_ACTIVE", 409), say.remove.errors.subscription],
    [refused("UNAUTHORIZED", 401), say.remove.errors.expired],
    [new TypeError("Network request failed"), say.remove.errors.unreachable],
  ])("%s keeps the account and says why", async (failure, words) => {
    const phone = await open({ deleteAccount: jest.fn(async () => Promise.reject(failure)) });
    await fireEvent.changeText(screen.getByTestId("confirm-email"), "me@example.com");
    await press("confirm-delete");
    await phone.settled();
    expect(screen.getByText(words)).toBeTruthy();
    expect(phone.data.session()).not.toBeNull();
  });

  test("cannot be dismissed while deletion is in flight", async () => {
    let fail = (_error: unknown) => {};
    const phone = await open({
      deleteAccount: jest.fn(() => new Promise<void>((_resolve, reject) => { fail = reject; })),
    });
    await fireEvent.changeText(screen.getByTestId("confirm-email"), "me@example.com");
    await press("confirm-delete");
    await act(async () => phone.navigation.goBack());
    expect(phone.navigation.getCurrentRoute()?.name).toBe("DeleteAccount");
    fail(refused("SUBSCRIPTION_ACTIVE", 409));
    await phone.settled();
    expect(screen.getByText(say.remove.errors.subscription)).toBeTruthy();
    await act(async () => phone.navigation.goBack());
    expect(phone.navigation.getCurrentRoute()?.name).toBe("Account");
  });
});

test("after the deletion a failure on this phone is called that, and only that part is tried again", async () => {
  const phone = await openPhone({ stored: SIGNED_IN });
  await phone.header(say.open);
  await press("open-delete");
  await fireEvent.changeText(screen.getByTestId("confirm-email"), "me@example.com");
  jest.spyOn(phone.data, "signOut").mockRejectedValueOnce(new Error("no space"));
  await press("confirm-delete");
  await phone.settled();
  expect(screen.getByText(say.remove.errors.notRemovedHere)).toBeTruthy();
  expect(screen.queryByText(say.remove.errors.unreachable)).toBeNull();
  await press("confirm-delete");
  await phone.settled();
  expect(phone.service.deleteAccount).toHaveBeenCalledTimes(1);
  expect(phone.data.session()).toBeNull();
  expect(screen.getByTestId("sign-in")).toBeTruthy();
});

describe("the plan limit", () => {
  const platform = Platform.OS;
  afterEach(() => void (Platform.OS = platform));
  const limited = () => jest.fn(async () => Promise.reject(refused("REMOTE_SUSPENDED", 402, { plan: "free", status: "stopped", stoppedAt: 1_798_000_000 })));

  test("iOS says what happened and sells nothing", async () => {
    Platform.OS = "ios";
    const phone = await openPhone({ stored: SIGNED_IN, service: { computers: limited() } });
    expect(screen.getByTestId("plan-limit")).toBeTruthy();
    expect(screen.queryByTestId("pricing")).toBeNull();
    expect(screen.queryByText(say.plan.soon)).toBeNull();
    jest.mocked(phone.service.computers).mockResolvedValue([computer("studio")]);
    await press("plan-retry");
    await phone.settled();
    expect(phone.navigation.getCurrentRoute()?.name).toBe("Home");
  });

  test("Android opens the prices in the browser", async () => {
    Platform.OS = "android";
    const opened = jest.spyOn(Linking, "openURL").mockResolvedValue(undefined);
    await openPhone({ stored: SIGNED_IN, service: { computers: limited() } });
    await press("pricing");
    expect(opened).toHaveBeenCalledWith(PRICING_URL);
  });
});
