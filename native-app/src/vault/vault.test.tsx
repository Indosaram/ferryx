import { act, fireEvent, screen } from "@testing-library/react-native";
import { Alert } from "react-native";

import { SecureError } from "../../modules/ferryx-secure";
import { answer, computer, openComputer, openPhone, SIGNED_IN } from "../features/testing/phone";
import { strings } from "../strings";
import type { Secure } from "./approvals";
import { POLL_MS } from "./approvals";
import { EXEC, HTTP, ID, listing, NEED, SHELL, wire } from "./testing";
import { VaultProvider } from "./VaultProvider";

const mockStore = { names: ["GITHUB_TOKEN"], save: jest.fn(async () => undefined), remove: jest.fn(async () => undefined) };
jest.mock("../../modules/ferryx-secure", () => ({
  ...jest.requireActual("../../modules/ferryx-secure"),
  secretNames: async () => [...mockStore.names],
  saveSecret: (...given: []) => mockStore.save(...given),
  deleteSecret: (...given: []) => mockStore.remove(...given),
}));

const say = strings.vault;
const APPROVER = { id: "phone-key", publicKey: "public" };
const ACCEPTED = { ...SIGNED_IN, "ferryx.vaultApprover": JSON.stringify(APPROVER) };
const press = (testID: string) => fireEvent.press(screen.getByTestId(testID));
/** Picks an entry of the system menu that `testID` opens. */
const pick = (testID: string, label: string) =>
  fireEvent(screen.getByTestId(testID), "pressAction", { nativeEvent: { event: label } });

beforeEach(() => {
  jest.spyOn(Alert, "alert").mockImplementation(() => undefined);
  mockStore.names = ["GITHUB_TOKEN"];
  mockStore.save.mockClear();
  mockStore.remove.mockClear();
});
afterEach(() => jest.restoreAllMocks());
/** Presses the destructive answer of the last question. */
async function confirm() {
  const buttons = jest.mocked(Alert.alert).mock.lastCall?.[2] ?? [];
  await act(async () => buttons.find(({ style }) => style === "destructive")?.onPress?.());
}

async function open({ requests = [wire(HTTP)], approvers = [APPROVER.id], stored = ACCEPTED as Record<string, string> } = {}) {
  const list = { requests, approvers };
  const studio = openComputer({
    "/api/v1/vault/approvals": () => answer(listing(list.requests, list.approvers)),
    "/api/v1/vault/approvals/answer": () => answer({ ok: true }),
    "/api/v1/vault/approver": () => answer({ code: "ab12-cd34" }),
  });
  const secure = {
    createApprover: jest.fn(async () => APPROVER),
    signApproval: jest.fn(async (_: Parameters<Secure["signApproval"]>[0]) => ({ approvalId: ID, requestDigest: "d", interpreterApproved: false, signerDeviceId: APPROVER.id, signature: "s" })),
  };
  const phone = await openPhone({ stored, computers: [computer("studio")], open: async () => studio.connection, around: (screens) => <VaultProvider secure={secure}>{screens}</VaultProvider> });
  await phone.settled();
  const answers = () => studio.asked.filter(({ path }) => path.endsWith("/answer")).map(({ body }) => body);
  return { phone, studio, secure, list, answers };
}

test("a request lies over the app, says who wants what, and is approved with biometrics", async () => {
  const { phone, secure, answers } = await open();
  expect(screen.getByTestId("vault-approval").props.role).toBe("alertdialog");
  expect(screen.getByText("An agent on attic requests Stripe live")).toBeTruthy();
  for (const text of [say.computer("studio"), say.purpose.http("Authorization"), say.reason("deploy"), "api.stripe.com", "machine:m-1/ferryx:claude"]) expect(screen.getByText(text)).toBeTruthy();
  // The screen below is still there.
  expect(screen.getByTestId("machines")).toBeTruthy();
  await press("vault-approve");
  await phone.settled();
  expect(secure.signApproval).toHaveBeenCalledWith(expect.objectContaining({ approval: wire(HTTP), hostLabel: "studio", ttlSeconds: 900, interpreterApproved: false, grant: undefined }));
  expect(answers()).toMatchObject([{ approvalId: ID, attestation: { signature: "s" } }]);
  expect(screen.queryByTestId("vault-approval")).toBeNull();
});

test("the number of uses and the duration are chosen on the card", async () => {
  const { phone, secure } = await open();
  await pick("vault-uses", say.usesUpTo(20));
  await pick("vault-duration", say.durations[3600]);
  await press("vault-approve");
  await phone.settled();
  expect(secure.signApproval.mock.lastCall?.[0]).toMatchObject({ ttlSeconds: 3600, grant: { ttlSeconds: 3600, maxUses: 20 } });
});

test("a shell is only approved after its own switch", async () => {
  const { phone, secure } = await open({ requests: [wire(EXEC, SHELL)] });
  expect(screen.getByText(say.interpreter)).toBeTruthy();
  expect(screen.getByText("-c {script}")).toBeTruthy();
  await press("vault-approve");
  expect(secure.signApproval).not.toHaveBeenCalled();
  await press("vault-interpreter");
  await press("vault-approve");
  await phone.settled();
  expect(secure.signApproval.mock.lastCall?.[0]).toMatchObject({ interpreterApproved: true });
});

test("rejecting sends no signature", async () => {
  const { phone, secure, answers } = await open();
  await press("vault-reject");
  await phone.settled();
  expect(answers()).toEqual([{ approvalId: ID }]);
  expect(secure.signApproval).not.toHaveBeenCalled();
});

test("a cancelled prompt leaves the request unanswered", async () => {
  const { phone, secure, answers } = await open();
  secure.signApproval.mockRejectedValueOnce(new SecureError("USER_CANCELLED"));
  await press("vault-approve");
  await phone.settled();
  expect(screen.getByText(say.errors.USER_CANCELLED)).toBeTruthy();
  expect(answers()).toEqual([]);
  expect(screen.getByTestId("vault-approve")).toBeTruthy();
});

test("a phone that is not accepted can only reject and ask to be accepted", async () => {
  const { phone, studio, list } = await open({ stored: SIGNED_IN, approvers: [] });
  expect(screen.queryByTestId("vault-approve")).toBeNull();
  expect(screen.queryByTestId("vault-duration")).toBeNull();
  expect(screen.getByTestId("vault-reject")).toBeTruthy();
  await press("vault-setup-ask");
  await phone.settled();
  expect(screen.getByText(say.setup.accept("studio", "ab12-cd34"))).toBeTruthy();
  expect(studio.asked.at(-1)).toMatchObject({ path: "/api/v1/vault/approver", body: APPROVER });
  expect(JSON.parse(phone.kept.get("ferryx.vaultApprover")!)).toEqual(APPROVER);
  list.approvers = [APPROVER.id];
  await phone.pass(POLL_MS);
  expect(screen.getByTestId("vault-approve")).toBeTruthy();
});

test("when the phone lost its key the setup is asked again", async () => {
  const { phone, secure, answers } = await open();
  secure.signApproval.mockRejectedValueOnce(new SecureError("SECRET_NOT_FOUND"));
  await press("vault-approve");
  await phone.settled();
  expect(screen.getByTestId("vault-setup-ask")).toBeTruthy();
  expect(screen.getByText(say.errors.SECRET_NOT_FOUND)).toBeTruthy();
  expect(answers()).toEqual([]);
  expect(phone.kept.has("ferryx.vaultApprover")).toBe(false);
});

test("the next request starts from the safe answers, and a small card opens again", async () => {
  const { phone } = await open({ requests: [wire(EXEC, SHELL), wire(EXEC, { ...SHELL, id: "second" })] });
  expect(screen.getByText(say.waiting(1))).toBeTruthy();
  await press("vault-approval-minimize");
  expect(screen.queryByTestId("vault-approval")).toBeNull();
  await press("vault-approval-small");
  await press("vault-interpreter");
  await press("vault-reject");
  await phone.settled();
  expect(screen.getByTestId("vault-approval")).toBeTruthy();
  expect(screen.getByTestId("vault-interpreter").props.accessibilityState).toMatchObject({ checked: false });
});

test("a request that was answered elsewhere goes away", async () => {
  const { phone, list } = await open();
  list.requests = [];
  await phone.pass(POLL_MS);
  expect(screen.queryByTestId("vault-approval")).toBeNull();
});

test("a needed secret is entered as a new item, and the value is gone from the form afterwards", async () => {
  const { phone, secure, answers } = await open({ requests: [wire(NEED)] });
  await press("vault-answer");
  await phone.settled();
  expect(screen.queryByTestId("vault-approval")).toBeNull();
  expect(screen.getByTestId("vault-need-title").props.value).toBe("Stripe");
  expect(screen.getByTestId("vault-need-value").props.secureTextEntry).toBe(true);
  await fireEvent.changeText(screen.getByTestId("vault-need-value"), "sk_live");
  secure.signApproval.mockRejectedValueOnce(new SecureError("USER_CANCELLED"));
  await press("vault-need-save");
  await phone.settled();
  expect(screen.getByTestId("vault-need-value").props.value).toBe("");
  expect(answers()).toEqual([]);
  await fireEvent.changeText(screen.getByTestId("vault-need-value"), "sk_live");
  await press("vault-need-save");
  await phone.settled();
  const item = JSON.stringify({ item: { kind: "api_key", title: "Stripe", secret: "sk_live", settings: { "kfx.http.hosts": "api.stripe.com", "kfx.http.header": "Authorization", "kfx.http.prefix": "Bearer " } } });
  expect(answers()).toMatchObject([{ approvalId: ID, item }]);
  expect(secure.signApproval.mock.lastCall?.[0]).toMatchObject({ item });
  expect(screen.queryByTestId("vault-need")).toBeNull();
});

test("a needed secret can be an item that is there already", async () => {
  const { phone, answers } = await open({ requests: [wire(NEED)] });
  await press("vault-answer");
  await phone.settled();
  await pick("vault-need-existing", say.need.existing("GitHub"));
  await press("vault-need-save");
  await phone.settled();
  expect(answers()).toMatchObject([{ approvalId: ID, item: '{"item_id":"i-2"}' }]);
});

test("a newly arriving request ahead in the queue does not replace the card under the finger", async () => {
  const { phone, secure, list } = await open({ requests: [wire(HTTP)] });
  expect(screen.getByText("An agent on attic requests Stripe live")).toBeTruthy();
  list.requests = [wire(EXEC, { ...SHELL, id: "earlier" }), wire(HTTP)];
  await phone.pass(POLL_MS);
  expect(screen.getByText("An agent on attic requests Stripe live")).toBeTruthy();
  expect(screen.getByText(say.waiting(1))).toBeTruthy();
  await press("vault-approve");
  await phone.settled();
  expect(secure.signApproval).toHaveBeenCalledWith(expect.objectContaining({ approval: wire(HTTP) }));
  expect(screen.getByText(say.interpreter)).toBeTruthy();
});

test("rapid taps on approve and reject only trigger one biometric prompt", async () => {
  const { phone, secure, answers } = await open();
  let finish = (_: Awaited<ReturnType<Secure["signApproval"]>>) => {};
  secure.signApproval.mockImplementationOnce(() => new Promise((resolve) => (finish = resolve)));
  await press("vault-approve");
  await press("vault-approve");
  await press("vault-reject");
  expect(secure.signApproval).toHaveBeenCalledTimes(1);
  expect(answers()).toEqual([]);
  finish({ approvalId: ID, requestDigest: "d", interpreterApproved: false, signerDeviceId: APPROVER.id, signature: "s" });
  await phone.settled();
  expect(answers()).toHaveLength(1);
});

test("rapid taps on the need sheet submit only once", async () => {
  const { phone, secure } = await open({ requests: [wire(NEED)] });
  await press("vault-answer");
  await phone.settled();
  await pick("vault-need-existing", say.need.existing("GitHub"));
  let finish = (_: Awaited<ReturnType<Secure["signApproval"]>>) => {};
  secure.signApproval.mockImplementationOnce(() => new Promise((resolve) => (finish = resolve)));
  await press("vault-need-save");
  await press("vault-need-save");
  expect(secure.signApproval).toHaveBeenCalledTimes(1);
  finish({ approvalId: ID, requestDigest: "d", interpreterApproved: false, signerDeviceId: APPROVER.id, signature: "s" });
  await phone.settled();
});

test("switching from a new secret to an existing item clears the typed secret", async () => {
  const { phone } = await open({ requests: [wire(NEED)] });
  await press("vault-answer");
  await phone.settled();
  await fireEvent.changeText(screen.getByTestId("vault-need-value"), "sk_live");
  await pick("vault-need-existing", say.need.existing("GitHub"));
  await pick("vault-need-existing", say.need.newItem);
  expect(screen.getByTestId("vault-need-value").props.value).toBe("");
});

test("need sheet refuses to sign if the server swapped the payload under the same id", async () => {
  const { phone, secure, list } = await open({ requests: [wire(NEED)] });
  await press("vault-answer");
  await phone.settled();
  list.requests = [wire({ ...NEED, title: "Swapped" })];
  await phone.pass(POLL_MS);
  await pick("vault-need-existing", say.need.existing("GitHub"));
  await press("vault-need-save");
  await phone.settled();
  expect(secure.signApproval).not.toHaveBeenCalled();
});

test("approving list_items does not sign an unshown duration", async () => {
  const { phone, secure } = await open({ requests: [wire({ kind: "list_items" })] });
  await press("vault-approve");
  await phone.settled();
  expect(secure.signApproval.mock.lastCall?.[0]).not.toHaveProperty("ttlSeconds");
});

describe("the saved secrets", () => {
  async function secrets() {
    const phone = await openPhone({ stored: SIGNED_IN });
    await phone.header(strings.account.title);
    await press("open-secrets");
    await phone.settled();
    return phone;
  }
  const type = async (name: string, value: string) => {
    await fireEvent.changeText(screen.getByTestId("secret-name"), name);
    await fireEvent.changeText(screen.getByTestId("secret-value"), value);
    await press("secret-save");
  };

  test("are listed by name, and one is added and then wiped from the form", async () => {
    await secrets();
    expect(screen.getByText("GITHUB_TOKEN")).toBeTruthy();
    mockStore.names.push("NPM");
    await type(" NPM ", "value");
    expect(mockStore.save).toHaveBeenCalledWith("NPM", "value");
    expect(screen.getByText("NPM")).toBeTruthy();
    expect([screen.getByTestId("secret-name").props.value, screen.getByTestId("secret-value").props.value]).toEqual(["", ""]);
  });

  test("need a plain name, and say what went wrong", async () => {
    await secrets();
    await type("bad name", "value");
    expect(screen.getByText(say.secrets.errors.INVALID_SECRET_NAME)).toBeTruthy();
    expect(mockStore.save).not.toHaveBeenCalled();
    mockStore.save.mockRejectedValueOnce(new SecureError("BIOMETRIC_UNAVAILABLE"));
    await type("NPM", "value");
    expect(screen.getByText(say.secrets.errors.BIOMETRIC_UNAVAILABLE)).toBeTruthy();
  });

  test("are replaced and deleted only after a question", async () => {
    await secrets();
    await type("GITHUB_TOKEN", "new");
    expect(mockStore.save).not.toHaveBeenCalled();
    await confirm();
    expect(mockStore.save).toHaveBeenCalledWith("GITHUB_TOKEN", "new");
    await press("secret-delete-GITHUB_TOKEN");
    expect(mockStore.remove).not.toHaveBeenCalled();
    mockStore.names = [];
    await confirm();
    expect(mockStore.remove).toHaveBeenCalledWith("GITHUB_TOKEN");
    expect(screen.getByText(say.secrets.empty)).toBeTruthy();
  });
});
