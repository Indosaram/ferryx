import { fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { beforeAll, describe, expect, it, vi } from "vitest";

import i18n from "../../app/i18n";
import en from "../../app/i18n/locales/en.json";
import ko from "../../app/i18n/locales/ko.json";
import { AlertComputerContext } from "../../alertComputer";
import type { AccountAlert, AlertOverview, MailAlertsApi } from "../../mailAlerts";
import { MailAlertsPane } from "../mail_alerts";

const pane = { key: "mail-alerts", navTitle: "Alerts", title: "New mail alerts" };

const account = (over: Partial<AccountAlert> = {}): AccountAlert => ({
  accountId: "a",
  email: "kim@example.com",
  provider: "outlook",
  mode: "all",
  preview: "sender_subject",
  state: "immediate",
  reason: null,
  lastChecked: null,
  computer: null,
  removalPending: false,
  ...over,
});

function fakeApi(...overviews: AlertOverview[]) {
  let shown = 0;
  return {
    overview: vi.fn(async () => overviews[Math.min(shown++, overviews.length - 1)]),
    delivery: vi.fn<MailAlertsApi["delivery"]>(async () => ({ bestEffort: false, accountIds: [], lateAccountIds: [] })),
    attention: vi.fn<MailAlertsApi["attention"]>(async () => []),
    set: vi.fn<MailAlertsApi["set"]>(async () => ({ problem: null, revokedHandle: null })),
    requestPermission: vi.fn(async () => {}),
    openSettings: vi.fn(async () => {}),
    graphConsent: vi.fn(async () => {}),
    googleIdToken: vi.fn(async () => "id-token"),
    hostSelect: vi.fn<MailAlertsApi["hostSelect"]>(async () => ({
      accountEmail: "kim@example.com",
      phoneAccountId: "a",
      mailboxHandle: "h",
      relayUrl: "https://relay.example",
      capability: "secret",
    })),
    hostRemove: vi.fn(async () => {}),
    setComputer: vi.fn(async () => {}),
    setFast: vi.fn<MailAlertsApi["setFast"]>(async () => ({ problem: null, revokedHandle: null })),
  };
}

const overview = (accounts: AccountAlert[], over: Partial<AlertOverview> = {}): AlertOverview => ({
  permission: true,
  platform: "android",
  filtering: false,
  accounts,
  ...over,
});

const watcher = () => ({ watch: vi.fn(async (): Promise<string | null> => null), unwatch: vi.fn(async () => {}) });

function mount(api: MailAlertsApi, computer: ReturnType<typeof watcher> | null = null) {
  return render(
    <AlertComputerContext.Provider value={computer ? { key: "paired:m", label: "Studio", watcher: computer } : null}>
      <MailAlertsPane pane={pane} api={api} />
    </AlertComputerContext.Provider>,
  );
}

const select = (name: string) => screen.getByRole("combobox", { name });

describe("mail alert settings", () => {
  beforeAll(() => i18n.changeLanguage("en"));

  it.each([
    ["off", null, "Alerts off"],
    ["immediate", null, "Signalled on arrival"],
    ["computer", null, "Watched by Studio"],
    ["bestEffort", "periodic", "Best effort: may be late or missing"],
    ["bestEffort", "notSetUp", "Best effort: may be late or missing"],
    ["bestEffort", "needsSignIn", "Best effort: may be late or missing"],
    ["bestEffort", "unconfigured", "Best effort: may be late or missing"],
    ["bestEffort", "notRegistered", "Best effort: may be late or missing"],
    ["bestEffort", "otherDevice", "Best effort: may be late or missing"],
    ["bestEffort", "downgraded", "Best effort: may be late or missing"],
    ["bestEffort", "gmailDelayed", "Best effort: may be late or missing"],
    ["bestEffort", "computerLost", "Best effort: may be late or missing"],
    ["bestEffort", "computerPending", "Best effort: may be late or missing"],
    ["unavailable", "permission", "Unavailable"],
    ["unavailable", "alertsSwitchedOff", "Unavailable"],
  ] as const)("shows %s (%s)", async (state, reason, label) => {
    mount(fakeApi(overview([account({ state, reason, computer: { key: "paired:m", label: "Studio", handle: null } })])));
    expect(await screen.findByTestId("mail-alerts-state")).toHaveTextContent(label);
    if (reason) expect(screen.getByTestId("mail-alerts-reason").textContent).not.toContain("mailAlerts.");
  });

  it("names the accounts Android made best effort and the ones waiting for the user", async () => {
    const api = fakeApi(overview([account(), account({ accountId: "b", email: "lee@example.com" })]));
    api.delivery.mockResolvedValue({ bestEffort: true, accountIds: ["a"], lateAccountIds: [] });
    api.attention.mockResolvedValue(["b"]);
    mount(api);
    const late = await screen.findByTestId("mail-alerts-downgraded");
    expect(late).toHaveTextContent("kim@example.com");
    expect(late).not.toHaveTextContent("lee@example.com");
    expect(screen.getByTestId("mail-alerts-attention")).toHaveTextContent("lee@example.com");
  });

  it("names the system action when notifications are denied, and only then", async () => {
    const api = fakeApi(
      overview([account({ state: "unavailable", reason: "permission" })], { permission: false, platform: "ios" }),
      overview([account()]),
    );
    mount(api);
    const card = await screen.findByTestId("mail-alerts-permission");
    expect(card).toHaveTextContent("Ferryx > Notifications");
    fireEvent.click(within(card).getByRole("button", { name: "Open notification settings" }));
    expect(api.openSettings).toHaveBeenCalledWith("notifications");
    await waitFor(() => expect(screen.queryByTestId("mail-alerts-permission")).toBeNull());
    expect(api.requestPermission).not.toHaveBeenCalled();
  });

  it("saves off and tells the connected computer to stop", async () => {
    const computer = watcher();
    const api = fakeApi(
      overview([account({ provider: "imap", state: "computer", computer: { key: "paired:m", label: "Studio", handle: "h" } })]),
      overview([account({ provider: "imap", mode: "off", state: "off" })]),
    );
    api.set.mockResolvedValue({ problem: null, revokedHandle: "h" });
    mount(api, computer);
    await screen.findByTestId("mail-alerts-state");
    fireEvent.change(select("Alerts"), { target: { value: "off" } });
    await waitFor(() => expect(screen.getByTestId("mail-alerts-state")).toHaveTextContent("Alerts off"));
    expect(api.set).toHaveBeenCalledWith("a", "off", "sender_subject", "New mail", undefined);
    expect(computer.unwatch).toHaveBeenCalledWith("h");
  });

  it("chooses the computer again when alerts are turned back on", async () => {
    const computer = watcher();
    const api = fakeApi(
      overview([account({ provider: "imap", mode: "off", state: "off", computer: { key: "paired:m", label: "Studio", handle: null } })]),
    );
    mount(api, computer);
    await screen.findByTestId("mail-alerts-state");
    fireEvent.change(select("Alerts"), { target: { value: "all" } });
    await waitFor(() => expect(api.setComputer).toHaveBeenCalledWith("a", { key: "paired:m", label: "Studio" }));
    expect(computer.watch).toHaveBeenCalledOnce();
  });

  it("takes the selection back when the computer refuses, and says why", async () => {
    const computer = watcher();
    computer.watch.mockResolvedValue("MAIL_ACCOUNT_NOT_READY");
    const api = fakeApi(overview([account({ provider: "imap", state: "bestEffort", reason: "periodic" })]));
    mount(api, computer);
    fireEvent.click(await screen.findByRole("button", { name: "Watch from Studio" }));
    expect(await screen.findByRole("alert")).toHaveTextContent("Add this account on Studio first.");
    expect(api.hostRemove).toHaveBeenCalledWith("a");
    expect(api.setComputer).not.toHaveBeenCalled();
  });

  it("signs in for what the provider asks and saves again", async () => {
    const api = fakeApi(overview([account({ state: "bestEffort", reason: "notSetUp" })]));
    api.set.mockResolvedValueOnce({ problem: "MAIL_ALERTS_REAUTH_REQUIRED", revokedHandle: null });
    mount(api);
    fireEvent.click(await screen.findByRole("button", { name: "Set up alerts on arrival" }));
    await waitFor(() => expect(api.set).toHaveBeenCalledTimes(2));
    expect(api.graphConsent).toHaveBeenCalledWith("a");
  });

  it("sends the Google ID token a Gmail watch needs", async () => {
    const api = fakeApi(overview([account({ provider: "gmail", state: "bestEffort", reason: "notSetUp" })]));
    api.set.mockResolvedValueOnce({ problem: "MAIL_WATCH_GOOGLE_SIGN_IN", revokedHandle: null });
    mount(api);
    fireEvent.click(await screen.findByRole("button", { name: "Set up alerts on arrival" }));
    await waitFor(() => expect(api.set).toHaveBeenLastCalledWith("a", "all", "sender_subject", "New mail", "id-token"));
  });

  it("shows a chosen computer as pending while it is not connected", async () => {
    const api = fakeApi(overview([account({ computer: { key: "paired:m", label: "Studio", handle: null } })]));
    mount(api);
    expect(await screen.findByTestId("mail-alerts-pending")).toHaveTextContent("Connect Studio to restore its watch.");
    expect(api.hostSelect).not.toHaveBeenCalled();
  });

  it("restores the watch once when the chosen computer is connected, without opening a sign-in", async () => {
    const computer = watcher();
    const api = fakeApi(overview([account({ provider: "gmail", computer: { key: "paired:m", label: "Studio", handle: null } })]));
    api.hostSelect.mockRejectedValue({ code: "MAIL_WATCH_GOOGLE_SIGN_IN", message: "sign in" });
    mount(api, computer);
    await waitFor(() => expect(api.overview).toHaveBeenCalledTimes(2));
    expect(api.hostSelect).toHaveBeenCalledOnce();
    expect(api.googleIdToken).not.toHaveBeenCalled();
    expect(screen.queryByRole("alert")).toBeNull();
  });

  it.each([
    [true, "are not shown"],
    [false, "silent “new mail” alert without sender"],
  ])("says what iPhone does with people only (filtering %s)", async (filtering, copy) => {
    mount(fakeApi(overview([account({ mode: "people" })], { platform: "ios", filtering })));
    expect(await screen.findByTestId("mail-alerts-ios-people")).toHaveTextContent(copy);
  });

  it("has the same alert strings in every locale", () => {
    const keys = (value: object, prefix = ""): string[] =>
      Object.entries(value).flatMap(([key, inner]) =>
        typeof inner === "string" ? [prefix + key] : keys(inner as object, `${prefix}${key}.`),
      );
    expect(keys(ko.mailAlerts)).toEqual(keys(en.mailAlerts));
  });
});
