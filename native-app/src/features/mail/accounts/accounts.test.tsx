import { act, fireEvent, screen } from "@testing-library/react-native";
import { Alert, type AlertButton } from "react-native";

import { deferred } from "../../../connection/testing/fakes";
import { strings } from "../../../strings";
import { computer, openComputer, openPhone, SIGNED_IN } from "../../testing/phone";
import { MailError } from "../data";
import { listWords } from "../lists/words";
import { account, fakePhoneMail } from "../data/testing";
import type { Account } from "../data/wire";

const say = strings.mail;
const EMPTY = { status: { configured: false, opened: false } };
const press = (testID: string) => fireEvent.press(screen.getByTestId(testID));
const type = (testID: string, text: string) => fireEvent.changeText(screen.getByTestId(testID), text);

/** Mail opened from the sign-in screen of a phone without a Ferryx account. */
async function openMail(mail: ReturnType<typeof fakePhoneMail>, stored: Record<string, string> = { "ferryx.mail.onboardingCompleted": "true" }) {
  const phone = await openPhone({ mail: mail.phone, stored });
  await press("phone-mail");
  await phone.settled();
  return phone;
}

test("the first account works without a Ferryx account: preset servers, a test, then mail", async () => {
  const accounts: ReturnType<typeof account>[] = [];
  const mail = fakePhoneMail({
    ListAccounts: () => accounts,
    TestConnection: () => ({ ok: true }),
    AddAccount: ({ email }) => {
      mail.status.configured = true;
      accounts.push(account("n1", { email }));
      return accounts[0]!;
    },
    SyncFolders: () => [],
  }, EMPTY);
  const phone = await openMail(mail);
  expect(screen.getByTestId("mail-setup")).toBeTruthy();
  // Looking at the setup makes no store.
  expect(mail.called("ListAccounts")).toEqual([]);
  await press("provider-yahoo");
  await type("mail-email", "me@yahoo.com");
  await fireEvent(screen.getByTestId("mail-email"), "blur");
  await type("mail-password", "app-password");
  await press("mail-test");
  await phone.settled();
  expect(screen.getByText(say.credentials.tested)).toBeTruthy();
  await press("mail-add");
  await phone.settled();
  const request = { email: "me@yahoo.com", display_name: "Me", auth_type: "password", username: "me@yahoo.com", password: "app-password", imap_host: "imap.mail.yahoo.com", imap_port: 993, imap_encryption: "Tls", smtp_host: "smtp.mail.yahoo.com", smtp_port: 587, smtp_encryption: "StartTls" };
  expect([mail.called("TestConnection"), mail.called("AddAccount")]).toEqual([[[request]], [[request]]]);
  await press("translate-later");
  await press("mail-done");
  await act(() => mail.send({ kind: "accountsChanged", accountId: "n1" }));
  await phone.settled();
  expect(screen.getByTestId("mailbox")).toBeTruthy();
  expect(phone.data.preference("mailTranslation")?.provider).toBe("skip");
});

test("the introduction waits until the setup of the first account is over", async () => {
  const accounts: ReturnType<typeof account>[] = [];
  const mail = fakePhoneMail({ ListAccounts: () => accounts, AddAccount: () => (accounts.push(account("n")), accounts[0]!) }, EMPTY);
  const phone = await openMail(mail, {});
  await press("provider-yahoo");
  await type("mail-email", "me@yahoo.com");
  await fireEvent(screen.getByTestId("mail-email"), "blur");
  await type("mail-password", "x");
  mail.status.configured = true;
  await press("mail-add");
  await act(() => mail.send({ kind: "accountsChanged", accountId: "n" }));
  await phone.settled();
  expect(screen.getByTestId("mail-translation")).toBeTruthy();
  expect(screen.queryByTestId("mail-tour")).toBeNull();
  await press("translate-later");
  await press("mail-done");
  await phone.settled();
  expect(screen.getByTestId("mail-tour")).toBeTruthy();
});

test("who leaves while the account is being added is not taken anywhere", async () => {
  const added = deferred<ReturnType<typeof account>>();
  const mail = fakePhoneMail({ AddAccount: () => added.promise }, EMPTY);
  const phone = await openMail(mail);
  await press("provider-yahoo");
  await type("mail-email", "me@yahoo.com");
  await fireEvent(screen.getByTestId("mail-email"), "blur");
  await type("mail-password", "x");
  await press("mail-add");
  await act(async () => phone.back());
  await act(async () => added.resolve(account("n")));
  await phone.settled();
  expect(screen.queryByTestId("mail-translation")).toBeNull();
  expect(screen.getByTestId("mail-setup")).toBeTruthy();
});

test("servers that were looked up are used only after the person confirmed them", async () => {
  const search = deferred<never>();
  const mail = fakePhoneMail({ DiscoverMailSettings: () => search.promise, AddAccount: () => account("n") }, EMPTY);
  const phone = await openMail(mail);
  await press("provider-other");
  await type("mail-email", "me@corp.example");
  await type("mail-password", "secret");
  await fireEvent(screen.getByTestId("mail-email"), "blur");
  await press("mail-add");
  expect(mail.called("AddAccount")).toEqual([]);
  await act(async () => search.resolve({ status: "found", username: "corp\\me", redirected_to: "host.example", imap_host: "in.host.example", imap_port: 993, imap_encryption: "Tls", smtp_host: "out.host.example", smtp_port: 465, smtp_encryption: "Tls" } as never));
  await phone.settled();
  expect(screen.getByText(say.credentials.redirected("host.example"))).toBeTruthy();
  await press("mail-add");
  expect(mail.called("AddAccount")).toEqual([]);
  await press("use-servers");
  await press("mail-add");
  await phone.settled();
  expect(mail.called("AddAccount")[0]![0]).toMatchObject({ imap_host: "in.host.example", smtp_port: 465, username: "corp\\me" });
});

test("servers found for an address that was changed meanwhile are not used", async () => {
  const search = deferred<never>();
  const mail = fakePhoneMail({ DiscoverMailSettings: () => search.promise }, EMPTY);
  const phone = await openMail(mail);
  await press("provider-other");
  await type("mail-email", "me@old.example");
  await fireEvent(screen.getByTestId("mail-email"), "blur");
  await type("mail-email", "me@new.example");
  await act(async () => search.resolve({ status: "found", username: "old", redirected_to: null, imap_host: "in.old.example", imap_port: 993, imap_encryption: "Tls", smtp_host: "out.old.example", smtp_port: 465, smtp_encryption: "Tls" } as never));
  await phone.settled();
  expect(screen.queryByTestId("use-servers")).toBeNull();
  await fireEvent(screen.getByTestId("mail-email"), "blur");
  expect(mail.called("DiscoverMailSettings")).toEqual([["me@old.example"], ["me@new.example"]]);
});

test("the certificate of a server on the device is confirmed first, and again when it changes", async () => {
  let refusal: MailError | null = new MailError("MAIL_FAILED", "MAIL_CERTIFICATE_CHANGED: another certificate");
  const mail = fakePhoneMail({ ProbeServerCertificate: () => ({ fingerprint: "ab:cd" }), TestConnection: () => (refusal ? Promise.reject(refusal) : { ok: true }) }, EMPTY);
  const phone = await openMail(mail);
  await press("provider-other");
  await type("mail-email", "me@corp.example");
  await type("mail-password", "secret");
  await type("imap-host", "127.0.0.1");
  await type("smtp-host", "localhost");
  await press("mail-test");
  expect(mail.called("TestConnection")).toEqual([]);
  const confirm = async () => {
    await press("show-certificate");
    await phone.settled();
    expect(screen.getByText("ab:cd")).toBeTruthy();
    await press("confirm-certificate");
    await press("mail-test");
    await phone.settled();
  };
  await confirm();
  expect(mail.called("TestConnection")[0]![0]).toMatchObject({ tls_pin_sha256: "ab:cd" });
  expect(screen.getByText(say.credentials.certificateChanged)).toBeTruthy();
  refusal = null;
  await confirm();
  expect(screen.getByText(say.credentials.tested)).toBeTruthy();
});

test("a failure says what it means and keeps the engine's words behind Details", async () => {
  const mail = fakePhoneMail({ AddAccount: () => Promise.reject(new MailError("MAIL_RATE_LIMITED", "429 slow down")) }, EMPTY);
  const phone = await openMail(mail);
  await press("provider-yahoo");
  await press("mail-add");
  expect(screen.getByText(say.credentials.badEmail)).toBeTruthy();
  await type("mail-email", "me@yahoo.com");
  await fireEvent(screen.getByTestId("mail-email"), "blur");
  await type("mail-password", "x");
  await press("mail-add");
  await phone.settled();
  expect(screen.getByText(`${say.credentials.addFailed} ${say.errors.busy}`)).toBeTruthy();
  expect(screen.queryByText("MAIL_RATE_LIMITED: 429 slow down")).toBeNull();
  await fireEvent.press(screen.getByText(say.details));
  expect(screen.getByText(/^MAIL_RATE_LIMITED/).props.children).toBe("MAIL_RATE_LIMITED: 429 slow down");
});

test("Google signs in outside the app; a cancel is no error, a denial says so, and the new account is found", async () => {
  const answers = [deferred<void>(), deferred<void>(), deferred<void>()];
  const accounts = [account("old")];
  const mail = fakePhoneMail({ ListAccounts: () => accounts }, { signIn: () => answers[mail.signIns.length - 1]!.promise });
  const phone = await openMail(mail);
  await phone.headerMenu(listWords.more, say.addAccount);
  await press("provider-gmail");
  await press("sign-in-start");
  await phone.settled();
  await press("sign-in-cancel");
  await phone.settled();
  expect([mail.done.cancels, screen.queryByText(say.oauth.OAUTH_CANCELLED!)]).toEqual([1, null]);
  await press("sign-in-start");
  await act(async () => answers[1]!.reject(new MailError("OAUTH_DENIED", "denied")));
  await phone.settled();
  expect(screen.getByText(say.oauth.OAUTH_DENIED!)).toBeTruthy();
  await press("sign-in-start");
  await phone.settled();
  accounts.push(account("new"));
  await act(async () => answers[2]!.resolve());
  await phone.settled();
  expect(screen.getByTestId("mail-translation")).toBeTruthy();
});

test("a sign-in that was ended before the browser opened does not open it", async () => {
  const known = deferred<ReturnType<typeof account>[]>();
  const mail = fakePhoneMail({}, EMPTY);
  const phone = await openMail(mail);
  await press("provider-gmail");
  mail.answers.ListAccounts = () => known.promise;
  await press("sign-in-start");
  await press("sign-in-cancel");
  await act(async () => known.resolve([]));
  await phone.settled();
  expect(mail.signIns).toEqual([]);
  expect(screen.getByTestId("sign-in-start")).toBeTruthy();
});

test("a mailbox whose organization turned off IMAP is offered Microsoft Graph", async () => {
  const outlook = { ...full("o"), auth_type: "oauth2_outlook" } as Account;
  const mail = fakePhoneMail({ ListAccounts: () => [account("o")], GetAccount: () => outlook, ProbeMicrosoftAccess: () => ({ account_id: "o", imap: "disabled", smtp: "enabled", switch_offered: true }) as never });
  const phone = await openMail(mail);
  await phone.headerMenu(listWords.more, listWords.accounts);
  await phone.settled();
  await press("mail-account-o");
  await phone.settled();
  expect(screen.getByText(say.graph.imap)).toBeTruthy();
  expect(mail.signIns).toEqual([]);
  await press("graph-accept");
  await phone.settled();
  expect(mail.signIns).toEqual([["outlook_graph", "o"]]);
  expect(screen.getByText(say.graph.done)).toBeTruthy();
});

const full = (id: string): Account => ({
  ...account(id), auth_type: "password", username: `${id}@example.com`, protocol: "imap",
  imap_host: "imap.example.com", imap_port: 993, imap_encryption: "Tls", smtp_host: "smtp.example.com", smtp_port: 587, smtp_encryption: "StartTls",
}) as Account;

test("an account is changed by what was changed, and another server asks for the password", async () => {
  const mail = fakePhoneMail({
    ListAccounts: () => [account("a")],
    GetAccount: () => full("a"),
    UpdateAccount: ({ password }) => (password ? full("a") : Promise.reject(new MailError("MAIL_CREDENTIALS_REQUIRED", "password"))),
  });
  const phone = await openMail(mail);
  await phone.headerMenu(listWords.more, listWords.accounts);
  await phone.settled();
  await press("mail-account-a");
  await phone.settled();
  await type("imap-port", "70000");
  await press("account-save");
  expect(screen.getByText(say.credentials.badPort)).toBeTruthy();
  await type("imap-port", "143");
  await press("account-save");
  await phone.settled();
  expect(screen.getByText(say.account.passwordNeeded)).toBeTruthy();
  await type("account-password", "again");
  await press("account-save");
  await phone.settled();
  expect(mail.called("UpdateAccount")).toEqual([[{ id: "a", imap_port: 143 }], [{ id: "a", imap_port: 143, password: "again" }]]);
  expect(screen.getByTestId("mail-accounts")).toBeTruthy();
});

test("the name of a provider's account is saved although it has no servers to check", async () => {
  const graph = { ...full("o"), auth_type: "oauth2_outlook", protocol: "graph", imap_host: "", imap_port: 0, smtp_host: "", smtp_port: 0 } as Account;
  const mail = fakePhoneMail({ ListAccounts: () => [account("o")], GetAccount: () => graph, UpdateAccount: () => graph });
  const phone = await openMail(mail);
  await phone.headerMenu(listWords.more, listWords.accounts);
  await phone.settled();
  await press("mail-account-o");
  await phone.settled();
  await type("account-name", "Work");
  await press("account-save");
  await phone.settled();
  expect(mail.called("UpdateAccount")).toEqual([[{ id: "o", display_name: "Work" }]]);
});

test("an account is removed only after the question", async () => {
  const mail = fakePhoneMail({ ListAccounts: () => [account("a")], GetAccount: () => full("a") });
  const alert = jest.spyOn(Alert, "alert");
  const phone = await openMail(mail);
  await phone.headerMenu(listWords.more, listWords.accounts);
  await phone.settled();
  await press("mail-account-a");
  await phone.settled();
  await press("account-remove");
  expect(mail.called("DeleteAccount")).toEqual([]);
  const [title, , buttons] = alert.mock.calls.at(-1)! as [string, string, AlertButton[]];
  expect(title).toBe(say.account.removeTitle("a@example.com"));
  await act(async () => buttons[1]!.onPress!());
  await phone.settled();
  expect(mail.called("DeleteAccount")).toEqual([["a"]]);
});

test("Exchange: the password goes only to addresses the person agreed to, one redirect at a time", async () => {
  const answers = [{ status: "redirect", url: "https://other.example/ews", email: null }, { status: "found", url: "https://mail.corp.example/ews" }] as const;
  const mail = fakePhoneMail({
    DiscoverExchange: () => answers[mail.called("DiscoverExchange").length - 1]!,
    TestConnection: () => ({ ok: mail.called("TestConnection").length > 1 }),
    AddAccount: () => account("e"),
  }, EMPTY);
  const phone = await openMail(mail);
  await press("provider-exchange");
  await type("exchange-email", "me@corp.example");
  await type("exchange-password", "secret");
  await press("exchange-find");
  expect(screen.getByText("autodiscover.corp.example")).toBeTruthy();
  expect(mail.called("DiscoverExchange")).toEqual([]);
  await press("exchange-confirm");
  await phone.settled();
  expect(screen.getByText("https://other.example/ews")).toBeTruthy();
  await press("exchange-confirm");
  await phone.settled();
  expect(mail.called("DiscoverExchange")[1]).toEqual([{ email: "me@corp.example", username: "me@corp.example", password: "secret", url: "https://other.example/ews", redirects: 1 }]);
  await press("exchange-add");
  await phone.settled();
  expect([screen.queryByText(say.credentials.testFailed), mail.called("AddAccount")]).toEqual([expect.anything(), []]);
  await press("exchange-add");
  await phone.settled();
  expect(mail.called("AddAccount")[0]![0]).toMatchObject({ protocol: "ews", imap_host: "https://mail.corp.example/ews", smtp_port: 443 });
});

test("mail that cannot be read is deleted by the second press and not before", async () => {
  const gone = new MailError("MAIL_STORE_KEY", "gone", { needsReset: true });
  const mail = fakePhoneMail({ ListAccounts: () => Promise.reject(gone) });
  const phone = await openMail(mail);
  await press("mail-reset-start");
  expect(mail.done.resets).toBe(0);
  await press("mail-reset-cancel");
  await press("mail-reset-start");
  mail.done.resetFails = new MailError("MAIL_FAILED", "busy");
  await press("mail-reset-confirm");
  await phone.settled();
  expect([mail.done.resets, screen.getByText(say.reset.failed)]).toEqual([0, expect.anything()]);
  mail.done.resetFails = null;
  await press("mail-reset-confirm");
  await phone.settled();
  expect(mail.done.resets).toBe(1);
  expect(screen.getByTestId("mail-setup")).toBeTruthy();
});

test("an account whose sign-in expired says so and is repaired with one press", async () => {
  const mail = fakePhoneMail({ ListAccounts: () => [account("a")], GetAccount: () => ({ ...full("a"), auth_type: "oauth2_gmail" }) as Account });
  const phone = await openMail(mail);
  await act(() => mail.send({ kind: "authRequired", accountId: "a", provider: "gmail", reason: "invalid_grant" }));
  await fireEvent.press(screen.getAllByText(say.auth.reconnect)[0]!);
  await phone.settled();
  expect(mail.signIns).toEqual([["gmail", "a"]]);
  await act(() => mail.send({ kind: "authRefreshSucceeded", accountId: "a" }));
  expect(screen.queryByText(say.auth.reconnect)).toBeNull();
});

test("the introduction is shown once, and the previous app's mark counts", async () => {
  const mail = fakePhoneMail({ ListAccounts: () => [account("a")] });
  const phone = await openMail(mail, {});
  expect(screen.getByTestId("mail-tour")).toBeTruthy();
  await press("tour-next");
  await press("tour-back");
  await press("tour-skip");
  await phone.settled();
  expect(phone.kept.get("ferryx.mail.onboardingCompleted")).toBe("true");
});

test("another computer's mail replaces this phone's, over its own connection", async () => {
  const mail = fakePhoneMail({ ListAccounts: () => [account("a")] });
  const attic = openComputer({
    "/api/v1/mail/call": () => {
      const { method } = attic.asked.at(-1)?.body as { method: string };
      return { status: 200, headers: {}, body: new TextEncoder().encode(JSON.stringify({ ok: true, value: method === "ListAccounts" ? [account("theirs")] : [] })) };
    },
    "/api/v1/mail/status": () => ({ status: 200, headers: {}, body: new TextEncoder().encode('{"configured":false}') }),
  });
  const phone = await openPhone({ mail: mail.phone, stored: { ...SIGNED_IN, "ferryx.mail.onboardingCompleted": "true" }, computers: [computer("attic")], open: async () => attic.connection });
  await act(async () => phone.navigate("Mail"));
  await phone.settled();
  await phone.headerMenu(listWords.more, listWords.accounts);
  expect(screen.getByText("a@example.com")).toBeTruthy();
  await act(async () => phone.back());
  await phone.headerMenu(listWords.more, "attic");
  await phone.headerMenu(listWords.more, listWords.accounts);
  expect(screen.getByText("theirs@example.com")).toBeTruthy();
  expect(screen.queryByText("a@example.com")).toBeNull();
  await act(async () => phone.back());
  await phone.headerMenu(listWords.more, say.addAccount);
  await press("provider-gmail");
  expect(screen.getByText(say.oauthStep.onComputer("Gmail", "attic"))).toBeTruthy();
});

// The system menu as a plain view, so that its entries can be read.
jest.mock("@expo/ui/community/menu", () => ({ MenuView: jest.requireActual("react-native").View }));

const menuLabels = (testID: string): string[] => {
  let node: ReturnType<typeof screen.getByTestId> | null = screen.getByTestId(testID);
  while (node && !Array.isArray(node.props.actions)) node = node.parent;
  return ((node?.props.actions ?? []) as readonly { title: string }[]).map((action) => action.title);
};

test("POP3 accounts do not offer None as incoming encryption", async () => {
  const pop3 = { ...full("p"), protocol: "pop3", imap_port: 995 } as Account;
  const mail = fakePhoneMail({ ListAccounts: () => [account("p")], GetAccount: () => pop3 });
  const phone = await openMail(mail);
  await phone.headerMenu(listWords.more, listWords.accounts);
  await phone.settled();
  await press("mail-account-p");
  await phone.settled();
  expect(menuLabels("imap-encryption")).toEqual([say.credentials.encryptions.Tls, say.credentials.encryptions.StartTls]);
  expect(menuLabels("smtp-encryption")).toContain(say.credentials.encryptions.None);
  await act(async () => phone.back());
  await phone.headerMenu(listWords.more, say.addAccount);
  await press("provider-other");
  expect(menuLabels("imap-encryption")).toContain(say.credentials.encryptions.None);
  await press("protocol-pop3");
  expect(menuLabels("imap-encryption")).toEqual([say.credentials.encryptions.Tls, say.credentials.encryptions.StartTls]);
  expect(menuLabels("smtp-encryption")).toContain(say.credentials.encryptions.None);
});

test("an Exchange account shows one server field and saves it to both hosts", async () => {
  const ews = {
    ...full("e"),
    protocol: "ews",
    imap_host: "https://mail.corp.example/ews",
    imap_port: 443,
    imap_encryption: "Tls",
    smtp_host: "https://mail.corp.example/ews",
    smtp_port: 443,
    smtp_encryption: "Tls",
  } as Account;
  const mail = fakePhoneMail({ ListAccounts: () => [account("e")], GetAccount: () => ews, UpdateAccount: () => ews });
  const phone = await openMail(mail);
  await phone.headerMenu(listWords.more, listWords.accounts);
  await phone.settled();
  await press("mail-account-e");
  await phone.settled();
  expect(screen.getByTestId("account-server").props.value).toBe("https://mail.corp.example/ews");
  expect(screen.queryByTestId("imap-host")).toBeNull();
  expect(screen.queryByTestId("smtp-host")).toBeNull();
  await type("account-server", "https://mail2.corp.example/ews");
  await press("account-save");
  await phone.settled();
  expect(mail.called("UpdateAccount")).toEqual([[{ id: "e", imap_host: "https://mail2.corp.example/ews", smtp_host: "https://mail2.corp.example/ews" }]]);
});
