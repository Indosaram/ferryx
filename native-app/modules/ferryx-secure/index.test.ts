import { createApprover, deleteSecret, saveSecret, secretNames, shareSecret, signApproval } from ".";

class Refusal extends Error {
  constructor(readonly tag: string) {
    super(tag);
  }
}
const mockBindings = {
  vaultApproverCreate: jest.fn(async () => ({ id: "a", publicKey: "b" })),
  vaultApproverSign: jest.fn(),
  secretListNames: jest.fn(async () => ["TOKEN"]),
  secretSave: jest.fn(async () => undefined),
  secretDelete: jest.fn(async () => undefined),
  secretApproveAndSeal: jest.fn(async () => ({ version: 1 })),
  Decision: { create: (given: object) => given },
  BiometricError: { instanceOf: (error: unknown) => error instanceof Refusal },
};
jest.mock("../ferryx-core/src", () => ({ get bindings() { return mockBindings; } }));
afterEach(() => jest.clearAllMocks());

const SIGNED = { approvalId: "1", requestDigest: "d", interpreterApproved: true, signerDeviceId: "a", signature: "s" };

test("an answer is signed with what was chosen and leaves in the computer's own field names", async () => {
  mockBindings.vaultApproverSign.mockResolvedValueOnce({ ...SIGNED, ttl: 900n, grant: { ttlSeconds: 900n, maxUses: 5 }, itemDigest: undefined });
  const signed = await signApproval({ approval: "{}", hostLabel: "Studio", interpreterApproved: true, ttlSeconds: 900, grant: { ttlSeconds: 900, maxUses: 5 } });
  expect(mockBindings.vaultApproverSign.mock.lastCall[0]).toEqual({ approval: "{}", hostLabel: "Studio", interpreterApproved: true, ttl: 900n, grant: { ttlSeconds: 900n, maxUses: 5 } });
  expect(JSON.parse(JSON.stringify(signed))).toEqual({ ...SIGNED, ttl: 900, grant: { ttl_seconds: 900, max_uses: 5 } });
});

test("what was not chosen is left out of the answer", async () => {
  mockBindings.vaultApproverSign.mockResolvedValueOnce({ ...SIGNED, interpreterApproved: false, ttl: undefined, grant: undefined, itemDigest: "i" });
  const signed = await signApproval({ approval: "{}", hostLabel: "Studio", item: "{}" });
  expect(mockBindings.vaultApproverSign.mock.lastCall[0]).toMatchObject({ interpreterApproved: false, ttl: undefined, grant: undefined, item: "{}" });
  expect(signed).toEqual({ ...SIGNED, interpreterApproved: false, itemDigest: "i" });
});

test.each([
  ["Unavailable", "BIOMETRIC_UNAVAILABLE"],
  ["UserCancelled", "USER_CANCELLED"],
  ["BiometryLocked", "BIOMETRY_LOCKED"],
  ["NotFound", "SECRET_NOT_FOUND"],
  ["InvalidApproval", "INVALID_APPROVAL"],
  ["LowOrderPoint", "LOW_ORDER_POINT"],
  ["StoreFailed", "SECRET_STORE_FAILED"],
])("the refusal %s has the code %s", async (tag, code) => {
  mockBindings.vaultApproverSign.mockRejectedValueOnce(new Refusal(tag));
  await expect(signApproval({ approval: "{}", hostLabel: "Studio" })).rejects.toMatchObject({ code });
});

test("an unknown failure says nothing of its own text, which could carry what was given", async () => {
  mockBindings.secretSave.mockRejectedValueOnce(new Error("could not store hunter2"));
  const failure = await saveSecret("TOKEN", "hunter2").catch((error: unknown) => error);
  expect(failure).toMatchObject({ code: "SECRET_STORE_FAILED", message: "SECRET_STORE_FAILED" });
});

test("secrets are named, saved, shared sealed and deleted", async () => {
  expect(await createApprover()).toEqual({ id: "a", publicKey: "b" });
  expect(await secretNames()).toEqual(["TOKEN"]);
  await saveSecret("TOKEN", "value");
  const request = { itemId: "1", secretName: "TOKEN", recipientEphemeralPubkeyB64: "r", pinnedMachineAttachPubkeyB64: "p", hostLabel: "Studio" };
  expect(await shareSecret(request)).toEqual({ version: 1 });
  await deleteSecret("TOKEN");
  expect([mockBindings.secretSave.mock.lastCall, mockBindings.secretApproveAndSeal.mock.lastCall, mockBindings.secretDelete.mock.lastCall]).toEqual([["TOKEN", "value"], [request], ["TOKEN"]]);
});
