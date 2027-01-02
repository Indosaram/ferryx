import {
  type AccountDisplayPort,
  type AccountDisplaySettings,
  accountNeedsAttention,
  createMailAccountsController,
  EMPTY_ACCOUNT_DISPLAY,
  guessSmtpHost,
  type MailAccountsEventsPort,
  type MailAccountsTransport,
  type MailServerTrustPort,
  type MailSettingsErrorClassifier,
  moveAccountId,
  normalizeAlias,
  orderAccounts,
  parseMailAccounts,
  parseOAuthStartResponse,
  shouldCommitAliasOnKey,
  validateImapForm,
  validatePort,
} from "../mailAccounts";
import {
  createDeferred,
  createFakeClock,
  createFakeConnectivity,
  flushMicrotasks,
} from "./testDoubles";

function makeClassifier(): MailSettingsErrorClassifier {
  return {
    classifyLoadFailure: (err, fallback, unavailable) =>
      err?.code === "UNAVAILABLE"
        ? { status: "unavailable", messageKey: unavailable }
        : { status: "error", messageKey: fallback },
    localizedOAuthError: (code) => (code === "OAUTH_DISABLED" ? "oauth.disabled" : null),
    failureKey: (_err, fallback) => fallback,
  };
}

function makeHarness(overrides?: Partial<MailAccountsTransport>) {
  const clock = createFakeClock();
  const connectivity = createFakeConnectivity(true);

  let accountsChangedListener: (() => void) | null = null;
  let oauthCompletedListener: ((e: { state: string; ok: boolean }) => void) | null = null;

  const transport: jest.Mocked<MailAccountsTransport> = {
    mailListAccounts: jest.fn().mockResolvedValue({
      ok: true,
      resultJson: JSON.stringify([
        { id: "a1", email: "one@example.com", display_name: "One", provider: "gmail", status: "connected" },
        { id: "a2", email: "two@example.com", display_name: "Two", provider: "imap", status: "auth_required" },
      ]),
    }),
    mailBeginOAuth: jest.fn().mockResolvedValue({
      ok: true,
      resultJson: JSON.stringify({ state: "st-1", auth_url: "https://accounts.example.com/auth" }),
    }),
    mailOAuthCancel: jest.fn().mockResolvedValue(undefined),
    mailProbeServerCertificate: jest.fn().mockResolvedValue({ ok: true, resultJson: "{}" }),
    mailTestConnection: jest.fn().mockResolvedValue({ ok: true, resultJson: "{}" }),
    mailAddAccount: jest.fn().mockResolvedValue({ ok: true }),
    mailDeleteAccount: jest.fn().mockResolvedValue({ ok: true }),
    mailReconnectAccount: jest.fn().mockResolvedValue({ ok: true }),
    mailCheckOAuthState: jest.fn().mockResolvedValue({ status: "pending" }),
    ...overrides,
  };

  let storedDisplay: AccountDisplaySettings = { ...EMPTY_ACCOUNT_DISPLAY };
  const display: jest.Mocked<AccountDisplayPort> = {
    loadAccountDisplay: jest.fn().mockImplementation(() => Promise.resolve(storedDisplay)),
    setAccountColor: jest.fn().mockImplementation(async (id, color) => {
      storedDisplay = { ...storedDisplay, colors: { ...storedDisplay.colors, [id]: color } };
    }),
    setAccountAlias: jest.fn().mockResolvedValue(undefined),
    setAccountAiAccess: jest.fn().mockResolvedValue(undefined),
    setAccountOrder: jest.fn().mockResolvedValue(undefined),
  };

  const trust: MailServerTrustPort = {
    blocked: false,
    pin: null,
    reset: jest.fn(),
    noteFailure: jest.fn().mockReturnValue(false),
  };

  const browser = { openAuthUrl: jest.fn().mockResolvedValue(undefined) };
  const confirm = { confirm: jest.fn().mockResolvedValue(true) };
  const events: MailAccountsEventsPort = {
    onMailAccountsChanged: (fn) => {
      accountsChangedListener = fn;
      return () => {
        accountsChangedListener = null;
      };
    },
    onOAuthCompleted: (fn) => {
      oauthCompletedListener = fn;
      return () => {
        oauthCompletedListener = null;
      };
    },
  };

  const controller = createMailAccountsController({
    transport,
    display,
    trust,
    browser,
    confirm,
    classifier: makeClassifier(),
    events,
    clock,
    connectivity,
    timeoutMs: 1_000,
  });

  return {
    clock,
    connectivity,
    transport,
    display,
    trust,
    browser,
    confirm,
    controller,
    emitAccountsChanged: () => accountsChangedListener?.(),
    emitOAuthCompleted: (state: string, ok: boolean) => oauthCompletedListener?.({ state, ok }),
  };
}

describe("mailAccounts pure helpers", () => {
  test("parseMailAccounts skips malformed items instead of failing all (Defect #11)", () => {
    const raw = JSON.stringify([
      { id: "a1", email: "a@example.com", status: "ok" },
      { id: 123, email: "bad@example.com" },
      { id: "a2", email: "" },
      { id: "a3", email: "c@example.com", display_name: "C", provider: "imap" },
    ]);
    const res = parseMailAccounts(raw);
    expect(res).toEqual({
      ok: true,
      skippedCount: 2,
      accounts: [
        { id: "a1", email: "a@example.com", displayName: "", provider: "", status: "ok" },
        { id: "a3", email: "c@example.com", displayName: "C", provider: "imap", status: "" },
      ],
    });
    expect(parseMailAccounts("not-json")).toEqual({
      ok: false,
      errorKey: "mailSettings.accounts.invalidData",
    });
  });

  test("parseOAuthStartResponse enforces https auth_url or non-empty state", () => {
    expect(parseOAuthStartResponse(JSON.stringify({ auth_url: "http://insecure.test" }))).toEqual({
      ok: false,
      errorKey: "mailSettings.accounts.invalidAuthLink",
    });
    expect(parseOAuthStartResponse(JSON.stringify({}))).toEqual({
      ok: false,
      errorKey: "mailSettings.accounts.invalidAuthLink",
    });
    expect(parseOAuthStartResponse(JSON.stringify({ state: "s1" }))).toEqual({
      ok: true,
      state: "s1",
      authUrl: null,
    });
  });

  test("IMAP/POP3 validation, port bounds, SMTP host guess, IME guard, ordering", () => {
    expect(validatePort("993")).toBe(993);
    expect(validatePort("0")).toBeNull();
    expect(validatePort("65536")).toBeNull();
    expect(guessSmtpHost("imap.mail.com")).toBe("smtp.mail.com");
    expect(guessSmtpHost("pop3.mail.com")).toBe("smtp.mail.com");

    // Defect #1: Korean IME composition Enter must not blur/commit.
    expect(shouldCommitAliasOnKey("Enter", true)).toBe(false);
    expect(shouldCommitAliasOnKey("Enter", false)).toBe(true);
    expect(normalizeAlias("  " + "a".repeat(30))).toHaveLength(24);

    expect(accountNeedsAttention({ status: "connected" })).toBe(false);
    expect(accountNeedsAttention({ status: "ok" })).toBe(false);
    expect(accountNeedsAttention({ status: "" })).toBe(false);
    expect(accountNeedsAttention({ status: "expired" })).toBe(true);

    const invalidPort = validateImapForm({
      email: "u@example.com",
      password: " pw ", // untrimmed password is valid
      protocol: "imap",
      deleteAfterDownload: false,
      imapHost: "imap.example.com",
      imapPort: "99999",
      imapEncryption: "Tls",
      smtpHost: "",
      smtpPort: "587",
      smtpEncryption: "StartTls",
      showAdvanced: false,
    });
    expect(invalidPort).toEqual({
      ok: false,
      errorKey: "account.portRange",
      expandAdvanced: true,
    });

    const ordered = orderAccounts(
      [
        { id: "a", email: "a@x", displayName: "", provider: "", status: "" },
        { id: "b", email: "b@x", displayName: "", provider: "", status: "" },
        { id: "c", email: "c@x", displayName: "", provider: "", status: "" },
      ],
      ["c", "missing", "a"],
    );
    expect(ordered.map((x) => x.id)).toEqual(["c", "a", "b"]);
    expect(moveAccountId(["c", "a", "b"], 0, -1)).toBeNull();
    expect(moveAccountId(["c", "a", "b"], 0, 1)).toEqual(["a", "c", "b"]);
  });
});

describe("mailAccountsController", () => {
  test("ignores stale out-of-order loadAccounts responses and coalesces foreground refreshes (Defect #6)", async () => {
    const first = createDeferred<{ ok: boolean; resultJson: string }>();
    const second = createDeferred<{ ok: boolean; resultJson: string }>();
    const h = makeHarness();
    h.transport.mailListAccounts
      .mockReturnValueOnce(first.promise)
      .mockReturnValueOnce(second.promise);

    const p1 = h.controller.loadAccounts();
    const p2 = h.controller.loadAccounts();

    second.resolve({
      ok: true,
      resultJson: JSON.stringify([{ id: "new", email: "new@example.com" }]),
    });
    await p2;

    first.resolve({
      ok: true,
      resultJson: JSON.stringify([{ id: "old", email: "old@example.com" }]),
    });
    await p1;

    expect(h.controller.getState().accounts.map((a) => a.id)).toEqual(["new"]);

    // Coalesce rapid visibilitychange + focus
    h.transport.mailListAccounts.mockClear();
    h.controller.onForeground();
    h.controller.onForeground();
    h.clock.advance(250);
    await flushMicrotasks();
    expect(h.transport.mailListAccounts).toHaveBeenCalledTimes(1);

    h.controller.dispose();
  });

  test("clears stale accounts on reload failure (Defect #12) and handles timeouts", async () => {
    const h = makeHarness();
    await h.controller.loadAccounts();
    expect(h.controller.getState().accounts).toHaveLength(2);

    const never = createDeferred<{ ok: boolean; resultJson: string }>();
    h.transport.mailListAccounts.mockReturnValueOnce(never.promise);

    const reload = h.controller.loadAccounts();
    h.clock.advance(1_000);
    await reload;

    expect(h.controller.getState().loadState.status).toBe("unavailable");
    expect(h.controller.getState().accounts).toEqual([]);

    h.controller.dispose();
  });

  test("OAuth correlates completion by state (Defect #2) and cancel never traps on failure (Defect #3)", async () => {
    const h = makeHarness();
    await h.controller.startOAuth("gmail");
    expect(h.controller.getState().view).toBe("oauth");
    expect(h.browser.openAuthUrl).toHaveBeenCalledWith("https://accounts.example.com/auth");

    // Wrong state does not close OAuth view
    h.emitOAuthCompleted("wrong-state", true);
    await flushMicrotasks();
    expect(h.controller.getState().view).toBe("oauth");

    // Matching state completes OAuth even for re-auth of an existing account
    h.emitOAuthCompleted("st-1", true);
    await flushMicrotasks();
    expect(h.controller.getState().view).toBe("list");
    expect(h.controller.getState().feedback).toEqual({
      kind: "success",
      messageKey: "mailSettings.accounts.connected",
    });

    // Cancel failure still exits OAuth view
    await h.controller.startOAuth("outlook");
    h.transport.mailOAuthCancel.mockRejectedValueOnce(new Error("boom"));
    await h.controller.cancelOAuth();
    expect(h.controller.getState().view).toBe("list");

    h.controller.dispose();
  });

  test("guards double-tap on removeAccount before confirm resolves (Defect #4)", async () => {
    const h = makeHarness();
    await h.controller.loadAccounts();
    const confirmGate = createDeferred<boolean>();
    h.confirm.confirm.mockReturnValueOnce(confirmGate.promise);

    const account = h.controller.getState().accounts[0]!;
    const p1 = h.controller.removeAccount(account);
    const p2 = h.controller.removeAccount(account);

    expect(h.confirm.confirm).toHaveBeenCalledTimes(1);
    confirmGate.resolve(true);
    await Promise.all([p1, p2]);
    expect(h.transport.mailDeleteAccount).toHaveBeenCalledTimes(1);

    h.controller.dispose();
  });

  test("resets IMAP form completely on Back (Defect #13) and queues offline display updates", async () => {
    const h = makeHarness();
    await h.controller.loadAccounts();

    h.controller.openImap();
    h.controller.dispatch({
      type: "IMAP_PATCH_FORM",
      patch: { email: "me@example.com", imapHost: "imap.example.com" },
    });
    h.controller.backFromImap();
    expect(h.controller.getState().imapForm.email).toBe("");
    expect(h.controller.getState().imapForm.imapHost).toBe("");

    // Offline display update queues and replays on reconnect
    h.connectivity.setOnline(false);
    await h.controller.setAccountColor("a1", "#ff0000");
    expect(h.controller.getState().offlineQueueSize).toBe(1);
    expect(h.display.setAccountColor).not.toHaveBeenCalled();

    h.connectivity.setOnline(true);
    await flushMicrotasks();
    expect(h.display.setAccountColor).toHaveBeenCalledWith("a1", "#ff0000", expect.any(String));
    expect(h.controller.getState().offlineQueueSize).toBe(0);

    h.controller.dispose();
  });
});
