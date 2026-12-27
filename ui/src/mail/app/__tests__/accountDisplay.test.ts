import { beforeEach, describe, expect, it, vi } from "vitest";

const settings = new Map<string, string>();
vi.mock("../api", () => ({
  getAppSetting: vi.fn(async (key: string) => settings.get(key) ?? null),
  setAppSetting: vi.fn(async (key: string, value: string) => {
    settings.set(key, value);
  }),
}));

import * as api from "../api";
import { getMailTransport, setMailTransport } from "../../shellTransport";
import {
  ACCOUNT_PALETTE,
  displayFor,
  loadAccountDisplay,
  orderAccounts,
  resetAccountDisplayForTests,
  setAccountAiAccess,
  setAccountAlias,
  setAccountColor,
  setAccountOrder,
} from "../account_display";

describe("account display", () => {
  beforeEach(() => {
    settings.clear();
    resetAccountDisplayForTests();
    vi.mocked(api.setAppSetting).mockClear();
  });

  it("gives unset accounts palette colours by position", () => {
    expect(displayFor("b", ["a", "b"]).color).toBe(ACCOUNT_PALETTE[1]);
    expect(displayFor("a", ["a", "b"]).alias).toBeUndefined();
  });

  it("stores colour, alias and order and reads them back", async () => {
    await setAccountColor("a", "#ef4444");
    await setAccountAlias("a", "  work  ");
    await setAccountOrder(["b", "a"]);
    resetAccountDisplayForTests();
    await loadAccountDisplay();
    expect(displayFor("a", ["a", "b"])).toEqual({ color: "#ef4444", alias: "work" });
    expect(orderAccounts(["a", "b", "c"])).toEqual(["b", "a", "c"]);
    // An unset colour follows the owner's order, not the connection order.
    expect(displayFor("b", ["a", "b"]).color).toBe(ACCOUNT_PALETTE[0]);
  });

  it("clears an alias set to blank", async () => {
    await setAccountAlias("a", "home");
    await setAccountAlias("a", " ");
    expect(displayFor("a", ["a"]).alias).toBeUndefined();
  });

  it("rolls back a change the backend refused", async () => {
    vi.mocked(api.setAppSetting).mockRejectedValueOnce(new Error("store locked"));
    await expect(setAccountColor("a", "#10b981")).rejects.toThrow("store locked");
    expect(displayFor("a", ["a"]).color).toBe(ACCOUNT_PALETTE[0]);
  });

  it("stores the accounts kept from the assistant under the key the backend reads", async () => {
    await setAccountAiAccess("a", false);
    await setAccountAiAccess("b", false);
    await setAccountAiAccess("a", true);
    expect(JSON.parse(settings.get("mail.ai_excluded_accounts") ?? "null")).toEqual(["b"]);
    expect(settings.has("mail.account_display")).toBe(false);
    resetAccountDisplayForTests();
    await loadAccountDisplay();
    await setAccountColor("a", "#10b981");
    expect(JSON.parse(settings.get("mail.ai_excluded_accounts") ?? "null")).toEqual(["b"]);
  });

  it("ignores a late answer from a source that is no longer shown", async () => {
    let answer!: (raw: string | null) => void;
    const slow = new Promise<string | null>((resolve) => {
      answer = resolve;
    });
    vi.mocked(api.getAppSetting).mockReturnValueOnce(slow).mockReturnValueOnce(slow);
    setMailTransport({ ...getMailTransport() });
    const late = loadAccountDisplay();
    setMailTransport(null);
    settings.set("mail.account_display", JSON.stringify({ order: [], accounts: { a: { color: "#10b981" } } }));
    await loadAccountDisplay();

    answer(JSON.stringify({ order: [], accounts: { a: { color: "#ef4444" } } }));
    await late;

    expect(displayFor("a", ["a"]).color).toBe("#10b981");
  });

  it("ignores a stored value that is not JSON", async () => {
    settings.set("mail.account_display", "{not json");
    await loadAccountDisplay();
    expect(orderAccounts(["a"])).toEqual(["a"]);
  });
});
