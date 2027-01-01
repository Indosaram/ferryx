import { ConnectionError } from "../../connection/faults";
import { fakeApp, manualClock, settle } from "../../connection/testing/fakes";
import { strings } from "../../strings";
import { refused } from "../testing/phone";
import type { LoginAnswer } from "./service";
import { createSignIn, LINK_LIFE_MS, POLL_MS } from "./signIn";

const say = strings.account.signIn.errors;

function setup() {
  const clock = manualClock();
  const app = fakeApp();
  const requestLogin = jest.fn(async (_origin: string, _email: string) => "handle-1");
  const pollLogin = jest.fn(async (_origin: string, _handle: string): Promise<LoginAnswer> => ({ status: "pending" }));
  const signedIn = jest.fn(async () => undefined);
  const signIn = createSignIn({ service: { requestLogin, pollLogin }, clock, app: app.port, origin: () => "https://relay.test", signedIn });
  const pass = async (ms: number) => {
    clock.advance(ms);
    await settle();
  };
  return { signIn, app, requestLogin, pollLogin, signedIn, pass };
}

test("a confirmed link signs in by itself, once", async () => {
  const t = setup();
  expect(await t.signIn.send(" me@example.com ")).toBe(true);
  expect(t.requestLogin).toHaveBeenCalledWith("https://relay.test", "me@example.com");
  await t.pass(POLL_MS);
  expect(t.signedIn).not.toHaveBeenCalled();
  t.pollLogin.mockResolvedValue({ status: "approved", token: "account-1", accountId: "me", email: null });
  await t.pass(POLL_MS);
  await t.pass(60_000);
  expect(t.signedIn.mock.calls).toEqual([[{ origin: "https://relay.test", token: "account-1", accountId: "me", email: "me@example.com" }]]);
  expect(t.pollLogin).toHaveBeenCalledTimes(2);
  expect(t.signIn.state().step).toBe("email");
});

test("coming back from the browser asks at once", async () => {
  const t = setup();
  await t.signIn.send("me@example.com");
  t.app.show(false);
  await settle();
  expect(t.pollLogin).not.toHaveBeenCalled();
  t.app.show(true);
  await settle();
  expect(t.pollLogin).toHaveBeenCalledTimes(1);
});

test("one question at a time, however long the service takes", async () => {
  const t = setup();
  t.pollLogin.mockReturnValue(new Promise(() => {}));
  await t.signIn.send("me@example.com");
  await t.pass(5 * POLL_MS);
  expect(t.pollLogin).toHaveBeenCalledTimes(1);
});

test("trouble is said after three failures in a row, and the phone goes on asking", async () => {
  const t = setup();
  await t.signIn.send("me@example.com");
  t.pollLogin.mockRejectedValue(new TypeError("Network request failed"));
  await t.pass(POLL_MS);
  await t.pass(POLL_MS);
  expect(t.signIn.state().trouble).toBe(false);
  await t.pass(POLL_MS);
  expect(t.signIn.state()).toMatchObject({ trouble: true, error: null });
  t.pollLogin.mockResolvedValue({ status: "pending" });
  await t.pass(POLL_MS);
  expect(t.signIn.state().trouble).toBe(false);
});

test.each([
  ["LOGIN_CODE_EXPIRED", 401, say.expired],
  ["LOGIN_CODE_USED", 401, say.used],
  ["LOGIN_HANDLE_INVALID", 401, say.invalid],
  ["LOGIN_POLL_FAILED", 404, say.usedOrExpired],
])("%s ends the waiting and says why", async (code, status, error) => {
  const t = setup();
  await t.signIn.send("me@example.com");
  t.pollLogin.mockRejectedValue(refused(code, status));
  await t.pass(POLL_MS);
  await t.pass(10 * POLL_MS);
  expect(t.pollLogin).toHaveBeenCalledTimes(1);
  expect(t.signIn.state()).toMatchObject({ step: "waiting", sentAt: null, error });
});

test("a link is over after ten minutes without an answer", async () => {
  const t = setup();
  await t.signIn.send("me@example.com");
  await t.pass(LINK_LIFE_MS - POLL_MS);
  expect(t.signIn.state().error).toBeNull();
  await t.pass(POLL_MS);
  expect(t.signIn.state()).toMatchObject({ sentAt: null, error: say.expired });
  const asked = t.pollLogin.mock.calls.length;
  await t.pass(60_000);
  expect(t.pollLogin).toHaveBeenCalledTimes(asked);
});

test.each([
  [refused("LOGIN_RATE_LIMITED", 429), say.tooMany],
  [refused("BAD_REQUEST", 400), say.badEmail],
  [refused("MAIL_FAILED", 503), say.mailFailed],
  [refused("LOGIN_REQUEST_FAILED", 500), say.sendFailed],
  [new ConnectionError("INVALID_RESPONSE", "login request: the answer is malformed"), say.sendFailed],
  [new TypeError("Network request failed"), say.unreachable],
])("a link that was not sent: %s", async (failure, error) => {
  const t = setup();
  t.requestLogin.mockRejectedValue(failure);
  expect(await t.signIn.send("me@example.com")).toBe(false);
  expect(t.signIn.state()).toMatchObject({ step: "email", sending: false, error });
});

test("another address makes the first link stale, even while it is on its way", async () => {
  const t = setup();
  let first!: (handle: string) => void;
  t.requestLogin.mockReturnValueOnce(new Promise((resolve) => void (first = resolve)));
  const sending = t.signIn.send("me@example.com");
  t.signIn.cancel();
  first("handle-1");
  expect(await sending).toBe(false);
  await t.pass(10 * POLL_MS);
  expect(t.pollLogin).not.toHaveBeenCalled();
});

test("a session that cannot be stored is not lost silently", async () => {
  const t = setup();
  t.signedIn.mockRejectedValue(new Error("disk full"));
  t.pollLogin.mockResolvedValue({ status: "approved", token: "account-1", accountId: "me", email: null });
  await t.signIn.send("me@example.com");
  await t.pass(POLL_MS);
  expect(t.signIn.state()).toMatchObject({ step: "waiting", sentAt: null, error: say.notSaved });
});
