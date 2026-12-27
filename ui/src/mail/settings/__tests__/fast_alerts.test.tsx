import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { beforeAll, describe, expect, it, vi } from "vitest";

import i18n from "../../app/i18n";
import en from "../../app/i18n/locales/en.json";
import ko from "../../app/i18n/locales/ko.json";
import type { AccountAlert, AlertOverview, MailAlertsApi } from "../../mailAlerts";
import { FastAlertsOffer } from "../fast_alerts_offer";
import { MailAlertsPane } from "../mail_alerts";

const pane = { key: "mail-alerts", navTitle: "Alerts", title: "New mail alerts" };

type Fast = NonNullable<AccountAlert["fast"]>;

const fast = (over: Partial<Fast> = {}): Fast => ({
  on: false,
  unavailable: null,
  slow: true,
  server: "imap.naver.com",
  consentVersion: 1,
  ...over,
});

const account = (over: Partial<AccountAlert> = {}): AccountAlert => ({
  accountId: "a",
  email: "kim@naver.com",
  provider: "imap",
  mode: "all",
  preview: "sender_subject",
  state: "bestEffort",
  reason: "periodic",
  lastChecked: null,
  computer: null,
  removalPending: false,
  fast: fast(),
  ...over,
});

function mount(shown: AccountAlert, platform: AlertOverview["platform"] = "android") {
  const setFast = vi.fn<MailAlertsApi["setFast"]>(async () => ({ problem: null, revokedHandle: null }));
  const api = {
    overview: vi.fn(async () => ({ permission: true, platform, filtering: false, accounts: [shown] })),
    delivery: vi.fn(async () => ({ bestEffort: false, accountIds: [], lateAccountIds: [] })),
    attention: vi.fn(async () => []),
    setFast,
  } as unknown as MailAlertsApi;
  render(<MailAlertsPane pane={pane} api={api} />);
  return setFast;
}

const toggle = () => screen.findByRole("switch", { name: "Fast alerts" });

describe("fast alerts", () => {
  beforeAll(() => i18n.changeLanguage("en"));

  it("turns on only after the consent screen is agreed to", async () => {
    const setFast = mount(account());
    fireEvent.click(await toggle());
    expect(screen.getByTestId("mail-alerts-fast-consent")).toHaveTextContent("app password");
    expect(screen.getByTestId("mail-alerts-fast-consent")).toHaveTextContent("Naver");
    fireEvent.click(screen.getByRole("button", { name: "Cancel" }));
    expect(screen.queryByTestId("mail-alerts-fast-consent")).toBeNull();
    expect(setFast).not.toHaveBeenCalled();

    fireEvent.click(await toggle());
    fireEvent.click(screen.getByRole("button", { name: "Agree and turn on" }));
    await waitFor(() => expect(setFast).toHaveBeenCalledWith("a", true, 1));
  });

  it("turns off without asking and shows a pending deletion", async () => {
    const setFast = mount(account({ state: "fast", reason: null, removalPending: true, fast: fast({ on: true }) }));
    fireEvent.click(await toggle());
    await waitFor(() => expect(setFast).toHaveBeenCalledWith("a", false, undefined));
    expect(screen.getByText(en.mailAlerts.removalPending)).toBeInTheDocument();
  });

  it.each([
    "fastPending",
    "loginRejected",
    "providerRefused",
    "providerUnconfirmed",
    "serverRefused",
    "watchDisabled",
    "watchUnreachable",
    "watchMissing",
    "downgraded",
  ] as const)("replaces the fast label with the reason (%s)", async (reason) => {
    mount(account({ reason, fast: fast({ on: true }) }));
    expect(await screen.findByTestId("mail-alerts-state")).toHaveTextContent("Best effort");
    expect(screen.getByTestId("mail-alerts-reason").textContent).toBe(en.mailAlerts.reason[reason]);
  });

  it("says why a build without a watcher key cannot offer it", async () => {
    mount(account({ fast: fast({ unavailable: "MAIL_WATCH_KEY_MISSING" }) }));
    expect(await toggle()).toBeDisabled();
    expect(screen.getByTestId("mail-alerts-fast-unavailable")).toHaveTextContent(
      en.mailAlerts.problem.MAIL_WATCH_KEY_MISSING,
    );
  });

  it("explains on iPhone that people only cannot filter", async () => {
    mount(account({ mode: "people", fast: fast({ on: true }) }), "ios");
    expect(await screen.findByTestId("mail-alerts-ios-people-fast")).toBeInTheDocument();
  });

  it("is offered after an account is added and shows a refused provider's reason", async () => {
    const api = {
      overview: vi.fn(async () => ({ permission: true, platform: "android", filtering: false, accounts: [account()] })),
      setFast: vi.fn(async () => ({ problem: "PROVIDER_UNCONFIRMED", revokedHandle: null })),
    } as unknown as MailAlertsApi;
    render(<FastAlertsOffer api={api} accountId="a" />);
    fireEvent.click(await toggle());
    fireEvent.click(screen.getByRole("button", { name: "Agree and turn on" }));
    expect(await screen.findByRole("alert")).toHaveTextContent(en.mailAlerts.problem.PROVIDER_UNCONFIRMED);
  });

  it("states minutes, never instant, in both languages", () => {
    expect(ko.mailAlerts.fast.quick).toBe("보통 1~2분");
    expect(ko.mailAlerts.fast.slow).toBe("보통 5분 안팎");
    expect(JSON.stringify(ko.mailAlerts.fast)).not.toMatch(/즉시|실시간/);
    expect(JSON.stringify(en.mailAlerts.fast)).not.toMatch(/instant|real[- ]?time/i);
  });
});
