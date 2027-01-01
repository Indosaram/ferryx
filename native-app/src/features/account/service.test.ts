import { manualClock, SESSION } from "../../connection/testing/fakes";
import { createAccountService } from "./service";

function setup(status: number, body: unknown) {
  const fetch = jest.fn(async (_url: string, _init?: RequestInit) => new Response(JSON.stringify(body), { status }));
  const service = createAccountService({ fetch, clock: manualClock() });
  const sent = () => {
    const [url, init] = fetch.mock.calls[0]!;
    return { url, method: init?.method, auth: (init?.headers as Record<string, string>)?.Authorization, body: init?.body ? JSON.parse(String(init.body)) : undefined };
  };
  return { service, sent };
}

test("asks for a link and about it without a credential", async () => {
  const asked = setup(202, { loginHandle: "handle-1" });
  expect(await asked.service.requestLogin(SESSION.origin, "me@example.com")).toBe("handle-1");
  expect(asked.sent()).toEqual({ url: "https://relay.test/api/account/v1/login/request", method: "POST", auth: undefined, body: { email: "me@example.com" } });
  const polled = setup(200, { status: "approved", token: "t", accountId: "me", email: "me@example.com" });
  expect(await polled.service.pollLogin(SESSION.origin, "handle-1")).toEqual({ status: "approved", token: "t", accountId: "me", email: "me@example.com" });
});

test("an approval without a session is no sign-in", async () => {
  const { service } = setup(200, { status: "approved" });
  await expect(service.pollLogin(SESSION.origin, "handle-1")).rejects.toMatchObject({ code: "INVALID_RESPONSE" });
});

test("deletes the account only when the service says so", async () => {
  const done = setup(200, { deleted: true });
  await done.service.deleteAccount(SESSION, "me@example.com");
  expect(done.sent()).toEqual({ url: "https://relay.test/api/account/v1/account/delete", method: "POST", auth: "Bearer account-1", body: { confirmEmail: "me@example.com" } });
  await expect(setup(200, {}).service.deleteAccount(SESSION, "me@example.com")).rejects.toMatchObject({ code: "INVALID_RESPONSE" });
  await expect(setup(409, { code: "SUBSCRIPTION_ACTIVE", message: "secret" }).service.deleteAccount(SESSION, "x")).rejects.toMatchObject({ code: "SUBSCRIPTION_ACTIVE", status: 409 });
});

test("the list names the computers", async () => {
  const row = { machineId: "m1", machineRecordId: "r1", enrollmentEpoch: 2, displayName: "Studio", platform: "macos", online: false, lastSeenAt: 1_798_000_000 };
  expect(await setup(200, [row]).service.computers(SESSION)).toEqual([
    { machineId: "m1", machineRecordId: "r1", enrollmentEpoch: "2", relayOrigin: undefined, online: false, name: "Studio", platform: "macos", lastSeenAt: 1_798_000_000 },
  ]);
});

test("a computer that asks to join is found, approved and refused with its code", async () => {
  const found = { requestId: "q/1", machineId: "m2", expiresAt: 1_798_000_000, displayName: "Box", platform: "linux", requesterIp: "192.0.2.4" };
  const looked = setup(200, found);
  const request = await looked.service.findRequest(SESSION, "ABCD-EFGH");
  expect(request).toEqual({ requestId: "q/1", machineId: "m2", expiresAt: 1_798_000_000, name: "Box", platform: "linux", address: "192.0.2.4" });
  for (const verb of ["approve", "deny"] as const) {
    const decided = setup(200, {});
    await decided.service[verb](SESSION, request, "ABCD-EFGH");
    expect(decided.sent()).toMatchObject({ url: `https://relay.test/api/account/v1/machine-requests/q%2F1/${verb}`, auth: "Bearer account-1", body: { userCode: "ABCD-EFGH" } });
  }
});
