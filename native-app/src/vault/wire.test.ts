import { draftFromForm, formFromNeed, isComplete, type ItemForm } from "./form";
import { EXEC, HTTP, listing, NEED, SHELL, wire } from "./testing";
import { approvalOf, itemText, listingOf } from "./wire";
import { requesterOf } from "./words";

// The code of the desktop app that reads and writes the same messages.
jest.mock("@tauri-apps/api/core", () => ({}), { virtual: true });
jest.mock("@tauri-apps/api/event", () => ({}), { virtual: true });
jest.mock("../../../ui/src/lib/tauri", () => ({}));
jest.mock("../../../ui/src/lib/userFacingError", () => ({}));
jest.mock("../../../ui/src/components/ui/input", () => ({}));
type Desktop = {
  toApproval(wire: unknown): { id: string; principal: string; kind: object };
  toWireDraft(draft: unknown): object;
  describeRequester(principal: string, machines: Record<string, string>): string;
};
const desktop = jest.requireActual("../../../ui/src/lib/vault") as Desktop;
const fields = jest.requireActual("../../../ui/src/components/settings/vault/VaultItemFields") as {
  draftFromForm(form: unknown): object;
  isVaultItemComplete(form: unknown): boolean;
};

test.each([
  ["a new agent", wire({ kind: "register_agent", name: "claude" })],
  ["the list of items", wire({ kind: "list_items" })],
  ["an HTTP header", wire(HTTP)],
  ["a program", wire(EXEC)],
  ["a shell that the computer found out", wire(EXEC, SHELL)],
  ["a saved login", wire({ ...HTTP, purpose: { kind: "browser_fill", origin: "https://a.example" } })],
  ["an SSH password", wire({ ...HTTP, purpose: { kind: "ssh_askpass", host: "box" } })],
  ["a needed secret", wire(NEED)],
])("a request for %s reads as on the desktop", (_, text) => {
  const { id, principal, kind } = desktop.toApproval(JSON.parse(text));
  expect(approvalOf(text)).toEqual({ id, principal, kind });
});

test("an agent cannot hide that its program is a shell", () => {
  expect(approvalOf(wire(EXEC, SHELL))?.kind).toMatchObject({ purpose: { interpreter: true, argv: ["-c", "{script}"] } });
});

test("a request that cannot be described is not offered, and the others are", () => {
  const body = { ...listing([wire({ kind: "export_all" }), "{", wire({ ...HTTP, purpose: { kind: "anything" } }), wire({ ...NEED, item_kind: "passport" }), wire(HTTP)]) };
  const read = listingOf(body);
  expect(read?.approvals.map(({ kind }) => kind.kind)).toEqual(["lease"]);
  expect([...read!.texts.values()]).toEqual([wire(HTTP)]);
  expect(listingOf({ error: "x" })).toBeNull();
});

test("who asks reads as on the desktop", () => {
  const machines = { "m-1": "attic" };
  for (const [principal, here] of [
    ["machine:m-1/ferryx:claude", "An agent on attic"],
    ["machine:m-1/ferryx-supervisor:x", "The supervisor on attic"],
    ["claude-code", "claude-code"],
  ] as const) {
    expect(requesterOf(principal, machines)).toBe(here);
    expect(desktop.describeRequester(principal, machines)).toBe(here);
  }
  expect(requesterOf("machine:other/curl", machines)).toBe("curl on a paired computer");
});

const need = approvalOf(wire(NEED))!.kind;
if (need.kind !== "need") throw new Error("not a need");
const suggested = formFromNeed(need);
test.each<[string, Partial<ItemForm>]>([
  ["nothing yet", {}],
  ["a value", { secret: " s ", title: " Stripe " }],
  ["a login with tags", { kind: "login", username: "me", origin: "https://a.example", tags: "a, b,", secret: "s", hosts: "", header: "", prefix: "" }],
  ["a 1Password item", { source: "onepassword", reference: " op://a/b " }],
  ["a Bitwarden field", { source: "bitwarden", reference: "id", referenceField: "notes" }],
  ["hosts without a header", { secret: "s", hosts: "a.example  b.example", header: "" }],
])("a form with %s gives the vault what the desktop's gives", (_, typed) => {
  const form = { ...suggested, ...typed };
  expect(JSON.parse(itemText({ item: draftFromForm(form) }))).toEqual(JSON.parse(JSON.stringify({ item: desktop.toWireDraft(fields.draftFromForm(form)) })));
  expect(isComplete(form)).toBe(fields.isVaultItemComplete(form));
});

test("an item that is there already is named by its id", () => {
  expect(itemText({ itemId: "i-2" })).toBe('{"item_id":"i-2"}');
});
