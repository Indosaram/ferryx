import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeAll, describe, expect, it, vi } from "vitest";

import { ConfirmProvider } from "../../app/components/ui/ConfirmDialog";
import i18n from "../../app/i18n";
import en from "../../app/i18n/locales/en.json";
import ko from "../../app/i18n/locales/ko.json";
import { ACCOUNT_SESSION_CHANGED_EVENT } from "../../../remote/accountSession";
import { watchAccountSession, type MailSyncState } from "../../mailSync";
import { setMailTransport, type MailTransport } from "../../shellTransport";
import { MailSyncPane } from "../mail_sync";

const pane = { key: "mail-sync", navTitle: "Sync", title: "Sync between devices" };

/** A device whose engine answers each method with the next state or a refusal code. */
function device(initial: MailSyncState, refusals: Record<string, string> = {}, after: MailSyncState = "on") {
  let state = initial;
  const call = vi.fn<MailTransport["call"]>(async (method) => {
    const code = refusals[method];
    if (code) return { ok: false, resultJson: code, error: { code, message: code, details: {} } };
    if (method === "MailSyncCreate" || method === "MailSyncJoin") state = after;
    const value =
      method === "MailSyncRecovery"
        ? { code: "FXM1-TEST", qrSvg: "<svg/>" }
        : { state, lastSyncedAt: 0, error: null };
    return { ok: true, resultJson: JSON.stringify(value) };
  });
  setMailTransport({ kind: "tauri", call, subscribe: () => () => {}, status: async () => ({ configured: true, opened: true }) });
  return call;
}

const show = () =>
  render(
    <ConfirmProvider>
      <MailSyncPane pane={pane} />
    </ConfirmProvider>,
  );

describe("mail decision sync settings", () => {
  beforeAll(async () => {
    await i18n.changeLanguage("en");
  });
  afterEach(() => setMailTransport(null));

  it("creates the key on the first device and shows the recovery code with its QR", async () => {
    const call = device("notSetUp");
    show();
    fireEvent.click(await screen.findByRole("button", { name: en.mailSettings.sync.create }));
    fireEvent.click(await screen.findByRole("button", { name: en.mailSettings.sync.showCode }));
    expect(await screen.findByText("FXM1-TEST")).toBeTruthy();
    expect(screen.getByAltText(en.mailSettings.sync.qrAlt).getAttribute("src")).toContain("data:image/svg+xml");
    expect(call).toHaveBeenCalledWith("MailSyncCreate", []);
  });

  it("keeps a device waiting for the code when the code is wrong", async () => {
    device("needsKey", { MailSyncJoin: "MAIL_SYNC_WRONG_KEY" });
    show();
    fireEvent.change(await screen.findByLabelText(en.mailSettings.sync.enterCode), { target: { value: "FXM1-NO" } });
    fireEvent.click(screen.getByRole("button", { name: en.mailSettings.sync.join }));
    await waitFor(() => expect(screen.getByRole("alert").textContent).toBe(en.mailSettings.sync.errors.MAIL_SYNC_WRONG_KEY));
    expect(screen.getByText(en.mailSettings.sync.state.needsKey)).toBeTruthy();
  });

  it("tells the engine about the account session with no mail screen open", async () => {
    const call = device("signedOut");
    const transport: MailTransport = { kind: "tauri", call, subscribe: () => () => {}, status: async () => ({ configured: true, opened: true }) };
    const stop = watchAccountSession(transport);
    // Signed out: empty strings, so a session handed over earlier is dropped.
    await waitFor(() => expect(call).toHaveBeenCalledWith("MailSyncConfigure", ["", ""]));
    window.dispatchEvent(new CustomEvent(ACCOUNT_SESSION_CHANGED_EVENT));
    await waitFor(() => expect(call).toHaveBeenCalledTimes(2));
    stop();
    window.dispatchEvent(new CustomEvent(ACCOUNT_SESSION_CHANGED_EVENT));
    expect(call).toHaveBeenCalledTimes(2);
  });

  it("has every string in both languages", () => {
    const keys = (value: object, prefix = ""): string[] =>
      Object.entries(value).flatMap(([key, child]) =>
        typeof child === "string" ? [prefix + key] : keys(child as object, `${prefix}${key}.`),
      );
    expect(keys(ko.mailSettings.sync)).toEqual(keys(en.mailSettings.sync));
  });
});
