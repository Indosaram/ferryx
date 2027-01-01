import { beforeEach, describe, expect, it, vi } from "vitest";
import { claimAccountDrafts, removeAccountDrafts } from "./accountDrafts";

const TEXTS = {
  "ferryx.chatDraft.%5B%22host%22%5D": '{"text":"draft","attachments":[]}',
  "ferryx.supervisorPane.servedBy.bot": "host",
  "ferryx.supervisorPane.outbox.bot": '[{"id":"1"}]',
  "ferryx.chat.composerStash:v1": "[]",
  "ferryx.referenceChat.queue:host|s": '{"version":1,"messages":[]}',
  "ferryx.referenceChat.followUp:host|s": "[]",
  "ferryx.referenceChat.draft:host|s": "text",
};
const SETTING = { "ferryx.settings.general": "{}" };
const stored = () => Object.fromEntries(Object.keys(localStorage)
  .filter((key) => key !== "ferryx.chatDrafts.account").map((key) => [key, localStorage.getItem(key)]));

describe("unsent texts and the account they belong to", () => {
  beforeEach(() => {
    localStorage.clear();
    for (const [key, value] of Object.entries({ ...TEXTS, ...SETTING })) localStorage.setItem(key, value);
  });

  it("keeps texts written without an account, and gives them to the first one that signs in", () => {
    claimAccountDrafts(localStorage, "account-a");
    claimAccountDrafts(localStorage, "account-a");
    expect(stored()).toEqual({ ...TEXTS, ...SETTING });
    expect(JSON.stringify(localStorage)).not.toContain("account-a");
  });

  it("removes the texts of another account", () => {
    claimAccountDrafts(localStorage, "account-a");
    claimAccountDrafts(localStorage, "account-b");
    expect(stored()).toEqual(SETTING);
  });

  it("removes everything on a sign-out, and the next account keeps what it writes", () => {
    claimAccountDrafts(localStorage, "account-a");
    removeAccountDrafts(localStorage);
    expect(Object.keys(localStorage)).toEqual(Object.keys(SETTING));
    claimAccountDrafts(localStorage, "account-b");
    localStorage.setItem("ferryx.chat.composerStash:v1", "[1]");
    claimAccountDrafts(localStorage, "account-b");
    expect(stored()).toEqual({ ...SETTING, "ferryx.chat.composerStash:v1": "[1]" });
  });

  it("starts when there is no room for the owner", () => {
    const warn = vi.spyOn(console, "warn").mockImplementation(() => undefined);
    const set = vi.spyOn(Storage.prototype, "setItem").mockImplementation(() => {
      throw new DOMException("full", "QuotaExceededError");
    });
    expect(() => claimAccountDrafts(localStorage, "account-a")).not.toThrow();
    set.mockRestore();
    warn.mockRestore();
    expect(stored()).toEqual({ ...TEXTS, ...SETTING });
  });
});
