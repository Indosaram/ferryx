import { SecureError } from "../../modules/ferryx-secure";
import type { LiveConnection } from "../connection/types";
import { fakeApp, manualClock, settle } from "../connection/testing/fakes";
import { createApprovals, createApproverKey, POLL_MS } from "./approvals";
import { HTTP, ID, listing, NEED, wire } from "./testing";

const APPROVER = { id: "phone-key", publicKey: "public" };
const json = (body: unknown, status = 200) => ({ status, headers: {}, body: new TextEncoder().encode(JSON.stringify(body)) });
const CHOICE = { ttlSeconds: 900, maxUses: 1, interpreterApproved: false };

function setup({ stored = APPROVER as typeof APPROVER | null, phoneLabel = "My\nphone" } = {}) {
  const [clock, app] = [manualClock(), fakeApp()];
  const store = { approver: stored };
  const data = {
    preference: () => store.approver,
    setPreference: async (_: string, value: unknown) => void (store.approver = value as typeof APPROVER | null),
  } as unknown as Parameters<typeof createApproverKey>[0];
  const secure = {
    createApprover: jest.fn(async () => APPROVER),
    signApproval: jest.fn(async ({ interpreterApproved = false }: { interpreterApproved?: boolean }) => ({
      approvalId: ID, requestDigest: "d", interpreterApproved, signerDeviceId: APPROVER.id, signature: "s",
    })),
  };
  const asked: { path: string; body: unknown }[] = [];
  const answers = { list: () => Promise.resolve(json(listing([wire(HTTP)], [APPROVER.id]))), answer: () => json({ ok: true }), approver: () => json({ code: "ab12-cd34" }) };
  const connection = {
    async fetch(path: string, init?: { body?: unknown }) {
      asked.push({ path, body: init?.body === undefined ? undefined : JSON.parse(init.body as string) });
      return path.endsWith("/answer") ? answers.answer() : path.endsWith("/approver") ? answers.approver() : answers.list();
    },
  } as unknown as LiveConnection;
  const now = { connection: connection as LiveConnection | null };
  const key = createApproverKey(data, secure);
  const approvals = createApprovals({ connection: () => now.connection, key, hostLabel: () => "Studio", phoneLabel, clock, app: app.port });
  const reads = () => asked.filter(({ path }) => path === "/api/v1/vault/approvals").length;
  return { clock, app, store, secure, asked, answers, now, key, approvals, reads, connection };
}
const waiting = (approvals: ReturnType<typeof createApprovals>) => approvals.listing()?.approvals.map(({ id }) => id);

test("requests are read every four seconds, and only while the app is on screen", async () => {
  const { approvals, clock, app, reads } = setup();
  const stop = approvals.watch(POLL_MS);
  await settle();
  expect([reads(), waiting(approvals)]).toEqual([1, [ID]]);
  clock.advance(POLL_MS);
  await settle();
  expect(reads()).toBe(2);
  app.show(false);
  clock.advance(POLL_MS * 5);
  await settle();
  expect(reads()).toBe(2);
  app.show(true);
  await settle();
  expect(reads()).toBe(3);
  stop();
  clock.advance(POLL_MS * 5);
  expect(reads()).toBe(3);
});

test("approving signs the exact text the computer sent and sends the signature", async () => {
  const { approvals, secure, asked } = setup();
  await approvals.read();
  await approvals.approve({ id: ID, text: wire(HTTP) }, { ttlSeconds: 3600, maxUses: 5, interpreterApproved: true });
  expect(secure.signApproval).toHaveBeenCalledWith({ approval: wire(HTTP), hostLabel: "Studio", ttlSeconds: 3600, interpreterApproved: true, grant: { ttlSeconds: 3600, maxUses: 5 } });
  expect(asked[1]).toEqual({ path: "/api/v1/vault/approvals/answer", body: { approvalId: ID, attestation: { approvalId: ID, requestDigest: "d", interpreterApproved: true, signerDeviceId: APPROVER.id, signature: "s" } } });
  expect(waiting(approvals)).toEqual([]);
});

test("refuses to sign when the computer swaps the request under the same id", async () => {
  const { approvals, secure, answers } = setup();
  await approvals.read();
  const shown = approvals.listing()!.approvals[0]!;
  answers.list = async () => json(listing([wire({ kind: "list_items" })], [APPROVER.id]));
  await approvals.read();
  await expect(approvals.approve(shown, CHOICE)).rejects.toMatchObject({ code: "APPROVAL_NOT_FOUND" });
  expect(secure.signApproval).not.toHaveBeenCalled();
});

test("an answered request does not come back from a list that was read before the answer", async () => {
  const { approvals, answers } = setup();
  await approvals.read();
  let late = (_: ReturnType<typeof json>) => {};
  answers.list = () => new Promise((resolve) => (late = resolve));
  const reading = approvals.read();
  await approvals.deny({ id: ID });
  late(json(listing([wire(HTTP), wire({ kind: "list_items" }, { id: "other" })], [APPROVER.id])));
  await reading;
  expect(waiting(approvals)).toEqual(["other"]);
});

test("denying needs no signature", async () => {
  const { approvals, secure, asked } = setup();
  await approvals.read();
  await approvals.deny({ id: ID });
  expect(secure.signApproval).not.toHaveBeenCalled();
  expect(asked[1]).toEqual({ path: "/api/v1/vault/approvals/answer", body: { approvalId: ID } });
});

test("a needed secret is signed as the same text that is sent", async () => {
  const { approvals, secure, asked, answers } = setup();
  answers.list = async () => json(listing([wire(NEED)], [APPROVER.id]));
  await approvals.read();
  await approvals.fulfill({ id: ID, text: wire(NEED) }, { itemId: "i-2" });
  const item = '{"item_id":"i-2"}';
  expect(secure.signApproval).toHaveBeenCalledWith({ approval: wire(NEED), hostLabel: "Studio", item });
  expect(asked[1]?.body).toMatchObject({ approvalId: ID, item, attestation: { signature: "s" } });
});

test("cancelling the biometric prompt sends nothing and keeps the key and the request", async () => {
  const { approvals, secure, asked, store } = setup();
  await approvals.read();
  secure.signApproval.mockRejectedValueOnce(new SecureError("USER_CANCELLED"));
  await expect(approvals.approve({ id: ID, text: wire(HTTP) }, CHOICE)).rejects.toMatchObject({ code: "USER_CANCELLED" });
  expect(asked).toHaveLength(1);
  expect([store.approver, waiting(approvals)]).toEqual([APPROVER, [ID]]);
});

test("after the phone's biometrics changed nothing is sent, and the next setup makes a new key", async () => {
  const { approvals, secure, asked, store } = setup();
  await approvals.read();
  secure.signApproval.mockRejectedValueOnce(new SecureError("SECRET_NOT_FOUND"));
  await expect(approvals.approve({ id: ID, text: wire(HTTP) }, CHOICE)).rejects.toMatchObject({ code: "SECRET_NOT_FOUND" });
  expect([asked.length, store.approver]).toEqual([1, null]);
  secure.createApprover.mockResolvedValueOnce({ id: "new", publicKey: "new-public" });
  expect(await approvals.requestSetup()).toBe("ab12-cd34");
  expect(store.approver).toEqual({ id: "new", publicKey: "new-public" });
});

test("the key of the previous app is offered as it is", async () => {
  const { approvals, secure, asked } = setup();
  await approvals.requestSetup();
  expect(secure.createApprover).not.toHaveBeenCalled();
  expect(asked[0]).toEqual({ path: "/api/v1/vault/approver", body: { ...APPROVER, label: "Myphone" } });
});

test("two computers that ask for the key at once get the same one", async () => {
  const { key, secure } = setup({ stored: null });
  const [a, b] = await Promise.all([key.ensure(), key.ensure()]);
  expect(a).toBe(b);
  expect(secure.createApprover).toHaveBeenCalledTimes(1);
});

test("a phone without biometrics gets no key", async () => {
  const { approvals, secure, asked, store } = setup({ stored: null });
  secure.createApprover.mockRejectedValueOnce(new SecureError("BIOMETRIC_UNAVAILABLE"));
  await expect(approvals.requestSetup()).rejects.toMatchObject({ code: "BIOMETRIC_UNAVAILABLE" });
  expect([asked.length, store.approver]).toEqual([0, null]);
});

test("a refused answer keeps the request and says why", async () => {
  const { approvals, answers } = setup();
  await approvals.read();
  answers.answer = () => json({ error: { code: "APPROVER_NOT_FOUND", message: "x" } }, 409);
  await expect(approvals.approve({ id: ID, text: wire(HTTP) }, CHOICE)).rejects.toMatchObject({ code: "APPROVER_NOT_FOUND", status: 409 });
  expect(waiting(approvals)).toEqual([ID]);
});

test("a computer without a vault for this phone is asked once per connection; one that is busy is asked again", async () => {
  const { approvals, answers, reads, now, connection } = setup();
  answers.list = async () => json({ error: { code: "BROKER_UNAVAILABLE" } }, 503);
  await approvals.read();
  await approvals.read();
  expect(reads()).toBe(2);
  answers.list = async () => json({}, 404);
  await approvals.read();
  await approvals.read();
  expect(reads()).toBe(3);
  now.connection = { ...connection };
  await approvals.read();
  expect(reads()).toBe(4);
});

test("nothing is signed for a request that is gone or without a connection", async () => {
  const { approvals, secure, now } = setup();
  await expect(approvals.approve({ id: ID, text: wire(HTTP) }, CHOICE)).rejects.toMatchObject({ code: "APPROVAL_NOT_FOUND" });
  expect(secure.signApproval).not.toHaveBeenCalled();
  now.connection = null;
  await expect(approvals.deny({ id: ID })).rejects.toMatchObject({ code: "MACHINE_OFFLINE" });
});
