import { act, fireEvent, screen } from "@testing-library/react-native";
import { Alert } from "react-native";

import { strings } from "../../strings";
import { computer, openPhone, PAIRED, refused, RELAY, SIGNED_IN } from "../testing/phone";
import { POLL_MS, RESEND_MS } from "./signIn";

const say = strings.account;
const press = (testID: string) => fireEvent.press(screen.getByTestId(testID));

beforeEach(() => void jest.spyOn(Alert, "alert").mockImplementation(() => undefined));
afterEach(() => jest.restoreAllMocks());

async function waiting() {
  const phone = await openPhone();
  await fireEvent.changeText(screen.getByTestId("email"), "me@example.com");
  await press("send-link");
  await phone.settled();
  return phone;
}

test("no link is asked for without an address", async () => {
  const phone = await openPhone();
  for (const empty of ["", "   "]) {
    await fireEvent.changeText(screen.getByTestId("email"), empty);
    expect(screen.getByTestId("send-link")).toBeDisabled();
    await fireEvent(screen.getByTestId("email"), "submitEditing");
  }
  expect(phone.service.requestLogin).not.toHaveBeenCalled();
});

test("while the link is on its way the button is busy, and a second press sends nothing", async () => {
  const phone = await openPhone({ service: { requestLogin: jest.fn(() => new Promise<string>(() => {})) } });
  await fireEvent.changeText(screen.getByTestId("email"), "me@example.com");
  await press("send-link");
  expect(screen.getByTestId("send-link")).toBeBusy();
  await press("send-link");
  expect(phone.service.requestLogin).toHaveBeenCalledTimes(1);
  expect(phone.service.requestLogin).toHaveBeenCalledWith(RELAY, "me@example.com");
});

test("the link's ten minutes run down on the screen", async () => {
  const phone = await waiting();
  expect(screen.getByTestId("link-expiry")).toHaveTextContent(say.signIn.expiresIn("10:00"));
  await phone.pass(61_000);
  expect(screen.getByTestId("link-expiry")).toHaveTextContent(say.signIn.expiresIn("8:59"));
});

test("a new link can be sent after thirty seconds", async () => {
  const phone = await waiting();
  await phone.pass(RESEND_MS - 1_000);
  expect(screen.getByTestId("resend")).toBeDisabled();
  expect(screen.getByText(say.signIn.resendIn(1))).toBeTruthy();
  await phone.pass(1_000);
  await press("resend");
  await phone.settled();
  expect(phone.service.requestLogin).toHaveBeenCalledTimes(2);
  expect(screen.getByText(say.signIn.resendIn(30))).toBeTruthy();
});

test("another address goes back to the field, and the old link signs nobody in", async () => {
  const phone = await waiting();
  await press("other-email");
  await phone.settled();
  expect(screen.getByTestId("email").props.value).toBe("me@example.com");
  jest.mocked(phone.service.pollLogin).mockResolvedValue({ status: "approved", token: "account-2", accountId: "me", email: null });
  await phone.pass(5 * POLL_MS);
  expect(phone.data.session()).toBeNull();
});

test("the account button of the computers opens the account", async () => {
  const phone = await openPhone({ stored: SIGNED_IN });
  await phone.header(say.open);
  expect(screen.getByTestId("account")).toBeTruthy();
});

test("the account names the email it is signed in with", async () => {
  const phone = await openPhone({ stored: SIGNED_IN });
  await phone.header(say.open);
  expect(screen.getByTestId("account-email")).toHaveTextContent(/me@example\.com/);
});

test("the theme is chosen in a sheet of its own", async () => {
  const phone = await openPhone({ stored: SIGNED_IN });
  await phone.header(say.open);
  await press("open-theme");
  await press("theme-dark");
  await phone.settled();
  expect(screen.getByTestId("theme-dark")).toBeChecked();
});

test("cancelling the deletion deletes nothing", async () => {
  const phone = await openPhone({ stored: SIGNED_IN });
  await phone.header(say.open);
  await press("open-delete");
  await fireEvent.changeText(screen.getByTestId("confirm-email"), "me@example.com");
  await press("cancel-delete");
  expect(screen.queryByTestId("confirm-email")).toBeNull();
  expect(phone.service.deleteAccount).not.toHaveBeenCalled();
  expect(phone.data.session()).not.toBeNull();
});

test("the deletion cannot be confirmed before an email is typed", async () => {
  const phone = await openPhone({ stored: SIGNED_IN });
  await phone.header(say.open);
  await press("open-delete");
  expect(screen.getByTestId("confirm-delete")).toBeDisabled();
  await fireEvent.changeText(screen.getByTestId("confirm-email"), "me@example.com");
  expect(screen.getByTestId("confirm-delete")).toBeEnabled();
});

test("a session that another part of the app stored or ended changes the first screen", async () => {
  const phone = await openPhone({ computers: [computer("studio")] });
  await act(async () => phone.data.signIn({ origin: RELAY, token: "account-3", accountId: "me", email: "me@example.com" }));
  await phone.settled();
  expect(phone.navigation.getCurrentRoute()?.name).toBe("Home");
  await act(async () => phone.data.sessionEnded({ token: "account-3" }));
  await phone.settled();
  expect(screen.getByTestId("sign-in")).toBeTruthy();
});

test("a phone with paired computers can start without an account", async () => {
  await openPhone({ stored: PAIRED });
  expect(screen.getByText(say.signIn.pairedDetail(1))).toBeTruthy();
  expect(screen.getByTestId("send-link")).toBeTruthy();
});

test("the dates of the plan are said only when the service named them", async () => {
  const limited = (details: object) => openPhone({ stored: SIGNED_IN, service: { computers: jest.fn(async () => Promise.reject(refused("REMOTE_SUSPENDED", 403, { plan: "free", ...details }))) } });
  await limited({ status: "stopped", stoppedAt: 1_798_000_000 });
  expect(screen.getByText(/Remote access stopped Dec 2\d, 2026/)).toBeTruthy();
  expect(screen.queryByText(/Grace period/)).toBeNull();
});
