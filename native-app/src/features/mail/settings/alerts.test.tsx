import { screen } from "@testing-library/react-native";

import type { AccountAlert, MailAlertsApi } from "../../../../../ui/src/mail/mailAlerts";
import { openSettings } from "./testing";
import { alertWords as say, fill } from "./words/alerts";

const alert = (more: Partial<AccountAlert> = {}): AccountAlert => ({
  accountId: "a", email: "a@example.com", provider: "imap", mode: "all", preview: "sender_subject", state: "bestEffort", reason: null, lastChecked: null,
  computer: null, removalPending: false, fast: { on: false, unavailable: null, slow: false, server: "imap.example.com", consentVersion: 3 }, ...more,
});

async function open(now: { account: AccountAlert; permission?: boolean }, api: Partial<MailAlertsApi> = {}) {
  return openSettings("MailAlerts", {}, {
    alerts: { overview: async () => ({ permission: now.permission ?? true, platform: "android", filtering: false, accounts: [now.account] }), ...api },
  });
}

test("fast alerts store the password only after the person agreed to it", async () => {
  const now = { account: alert() };
  const setFast = jest.fn(async (_id: string, on: boolean) => {
    now.account = alert({ fast: { ...now.account.fast!, on } });
    return { problem: null, revokedHandle: null };
  });
  const app = await open(now, { setFast });
  await app.press("fast-alerts-a");
  expect(screen.getByText(say.fast.consent.stored)).toBeTruthy();
  expect(setFast).not.toHaveBeenCalled();
  await app.press("fast-alerts-agree");
  expect(setFast.mock.calls).toEqual([["a", true, 3]]);
  await app.press("fast-alerts-a");
  expect(setFast).toHaveBeenLastCalledWith("a", false, undefined);
});

test("Outlook asks for its own consent and then tries again", async () => {
  const answers = ["MAIL_ALERTS_REAUTH_REQUIRED", null];
  const set = jest.fn(async () => ({ problem: answers.shift() ?? null, revokedHandle: null }));
  const graphConsent = jest.fn(async () => undefined);
  const app = await open({ account: alert({ provider: "outlook", mode: "off", state: "off", fast: null }) }, { set, graphConsent });
  await app.choose("alerts-mode-a", say.mode.all);
  expect(graphConsent.mock.calls).toEqual([["a"]]);
  expect(set).toHaveBeenCalledTimes(2);
  expect(screen.queryByText(new RegExp("MAIL_ALERTS"))).toBeNull();
});

test("alerts that the system blocks say so and offer the way out", async () => {
  const now = { account: alert(), permission: false };
  const app = await open(now, { requestPermission: async () => void (now.permission = true) });
  await app.press("alerts-allow");
  expect(screen.queryByTestId("alerts-permission")).toBeNull();
  expect(screen.getByText(new RegExp(fill(say.neverChecked, {})))).toBeTruthy();
});
