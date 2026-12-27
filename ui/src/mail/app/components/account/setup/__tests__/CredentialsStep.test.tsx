import { act, render, screen, fireEvent, waitFor } from "@testing-library/react";
import { describe, it, expect, vi } from "vitest";
import { TestProviders } from "../../../../test/mocks";
import * as api from "../../../../api";
import { CredentialsStep } from '../CredentialsStep';
import {
  getSmartDefaults,
  PROVIDER_SETUP_GUIDES,
  PROVIDERS,
} from '../../../../../common/mail/mail_onboarding_config';
import { MailOnboardingCredentialsStep } from '../../../../../common/mail/mail_onboarding_credentials_step';
import { useMailOnboardingController } from '../../../../../common/mail/mail_onboarding_controller';
import { MAIL_APP_ONBOARDING_CONFIG, type MailOnboardingApi } from '../../../../../common/mail/mail_onboarding_api';

const platform = vi.hoisted(() => ({ phone: false }));
vi.mock("../../../../utils/platform", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../../../../utils/platform")>()),
  isMobile: () => platform.phone,
}));

function SharedSurface({ api: transport }: { api: MailOnboardingApi }) {
  const model = useMailOnboardingController({ api: transport, accounts: [], onAccountsChange: () => {}, config: MAIL_APP_ONBOARDING_CONFIG });
  if (model.step === 'provider') {
    return (
      <>
        {(['daum', 'proton'] as const).map((id) => (
          <button key={id} onClick={() => { void model.providerActions.onSelectProvider(id); }}>{id}</button>
        ))}
      </>
    );
  }
  return <MailOnboardingCredentialsStep state={model.credentialsState} actions={model.credentialsActions} copy={model.copy} />;
}

const FINGERPRINT = "AB:CD:EF";
const FOUND = {
  status: "found" as const, source: "autoconfig",
  imap_host: "mail.hoster.example", imap_port: 993, imap_encryption: "Tls" as const,
  smtp_host: "send.hoster.example", smtp_port: 465, smtp_encryption: "Tls" as const,
  username: null, redirected_to: null,
};

function typeAddressAndPassword(address: string) {
  const email = screen.getByLabelText("Email address");
  fireEvent.change(email, { target: { value: address } });
  fireEvent.blur(email);
  fireEvent.change(screen.getByLabelText("Password"), { target: { value: "secret" } });
}

function sharedApi(): MailOnboardingApi {
  const ok = { ok: true, resultJson: '[]' };
  return {
    listAccounts: async () => ok, addAccount: vi.fn(async () => ok), testConnection: async () => ok,
    discoverMailSettings: vi.fn(async () => ({ ok: true, resultJson: JSON.stringify(FOUND) })),
    probeServerCertificate: vi.fn(async () => ({ ok: true, resultJson: JSON.stringify({ fingerprint: FINGERPRINT }) })),
    deleteAccount: async () => ok, beginOAuth: async () => ({ ok: true, state: 'state', errorJson: '' }),
    cancelOAuth: async () => true, subscribeAccountsChanged: () => () => {}, onComplete: () => {},
  };
}

describe("CredentialsStep", () => {
  it("renders credentials form", () => {
    render(
      <CredentialsStep providerHint="yahoo" onSuccess={vi.fn()} onBack={vi.fn()} />,
      { wrapper: TestProviders }
    );
    expect(screen.getByText("Enter your credentials")).toBeInTheDocument();
    expect(screen.getByText("Email address")).toBeInTheDocument();
    expect(screen.getByText("Password")).toBeInTheDocument();
  });

  it("shows advanced settings expanded for other provider", () => {
    render(
      <CredentialsStep providerHint="other" onSuccess={vi.fn()} onBack={vi.fn()} />,
      { wrapper: TestProviders }
    );
    expect(screen.getByText("IMAP (Incoming)")).toBeInTheDocument();
  });

  it("hides advanced settings by default for known provider", () => {
    render(
      <CredentialsStep providerHint="yahoo" onSuccess={vi.fn()} onBack={vi.fn()} />,
      { wrapper: TestProviders }
    );
    expect(screen.queryByText("IMAP (Incoming)")).not.toBeInTheDocument();
  });

  it("toggles advanced settings", () => {
    render(
      <CredentialsStep providerHint="yahoo" onSuccess={vi.fn()} onBack={vi.fn()} />,
      { wrapper: TestProviders }
    );
    fireEvent.click(screen.getByText("Advanced server settings"));
    expect(screen.getByText("IMAP (Incoming)")).toBeInTheDocument();
  });

  it("renders back button", () => {
    render(
      <CredentialsStep providerHint="yahoo" onSuccess={vi.fn()} onBack={vi.fn()} />,
      { wrapper: TestProviders }
    );
    expect(screen.getByText("Back")).toBeInTheDocument();
  });

  it("calls onBack when back button clicked", () => {
    const onBack = vi.fn();
    render(
      <CredentialsStep providerHint="yahoo" onSuccess={vi.fn()} onBack={onBack} />,
      { wrapper: TestProviders }
    );
    fireEvent.click(screen.getByText("Back"));
    expect(onBack).toHaveBeenCalled();
  });

  it("reports the port range instead of testing with an invalid port", () => {
    const testConnection = vi.spyOn(api, "testConnection").mockResolvedValue(true);
    const { container } = render(
      <CredentialsStep providerHint="other" onSuccess={vi.fn()} onBack={vi.fn()} />,
      { wrapper: TestProviders }
    );
    const textInputs = container.querySelectorAll<HTMLInputElement>('input:not([type="number"])');
    fireEvent.change(textInputs[0], { target: { value: "me@example.com" } });
    fireEvent.change(container.querySelector('input[type="password"]')!, { target: { value: "secret" } });
    const hosts = screen.getAllByPlaceholderText(/imap|smtp/i);
    fireEvent.change(hosts[0], { target: { value: "imap.example.com" } });
    fireEvent.change(hosts[1], { target: { value: "smtp.example.com" } });
    fireEvent.change(container.querySelectorAll('input[type="number"]')[0], { target: { value: "70000" } });

    fireEvent.click(screen.getByText("Test Connection"));

    expect(screen.getByText("Port numbers must be between 1 and 65535")).toBeInTheDocument();
    expect(testConnection).not.toHaveBeenCalled();
    testConnection.mockRestore();
  });

  it("provides Daum and Kakao presets with direct TLS and app-password guides", () => {
    expect(getSmartDefaults("user@daum.net")).toEqual({
      imapHost: "imap.daum.net",
      imapPort: 993,
      imapEncryption: "Tls",
      smtpHost: "smtp.daum.net",
      smtpPort: 465,
      smtpEncryption: "Tls",
    });
    expect(getSmartDefaults("user@hanmail.net")).toEqual(getSmartDefaults("user@daum.net"));
    expect(getSmartDefaults("user@kakao.com")).toEqual({
      imapHost: "imap.kakao.com",
      imapPort: 993,
      imapEncryption: "Tls",
      smtpHost: "smtp.kakao.com",
      smtpPort: 465,
      smtpEncryption: "Tls",
    });
    expect(PROVIDERS.some((p) => p.id === "daum")).toBe(true);
    expect(PROVIDERS.some((p) => p.id === "kakao")).toBe(true);

    render(
      <CredentialsStep providerHint="daum" onSuccess={vi.fn()} onBack={vi.fn()} />,
      { wrapper: TestProviders }
    );
    expect(screen.getByText("Daum Mail Setup")).toBeInTheDocument();
  });

  it("defaults username to email and sends edited username in CreateAccountRequest", async () => {
    const createAccount = vi.spyOn(api, "createAccount").mockResolvedValue({
      id: "acc-1",
      email: "me@example.com",
      display_name: "Me",
      auth_type: "password",
      imap_host: "imap.example.com",
      imap_port: 993,
      imap_encryption: "Tls",
      smtp_host: "smtp.example.com",
      smtp_port: 587,
      smtp_encryption: "StartTls",
      username: "custom-login",
      created_at: "",
      updated_at: "",
    });
    const syncFolders = vi.spyOn(api, "syncFolders").mockResolvedValue([]);

    render(
      <CredentialsStep providerHint="other" onSuccess={vi.fn()} onBack={vi.fn()} />,
      { wrapper: TestProviders }
    );

    const emailInput = screen.getByLabelText("Email address") as HTMLInputElement;
    const usernameInput = screen.getByLabelText("Username") as HTMLInputElement;
    fireEvent.change(emailInput, { target: { value: "me@example.com" } });
    expect(usernameInput.value).toBe("me@example.com");

    fireEvent.change(usernameInput, { target: { value: "custom-login" } });
    fireEvent.change(screen.getByLabelText("Password"), { target: { value: "secret" } });
    const hosts = screen.getAllByPlaceholderText(/imap|smtp/i);
    fireEvent.change(hosts[0], { target: { value: "imap.example.com" } });
    fireEvent.change(hosts[1], { target: { value: "smtp.example.com" } });

    fireEvent.click(screen.getByText("Add Account"));

    await waitFor(() => {
      expect(createAccount).toHaveBeenCalledWith(
        expect.objectContaining({
          email: "me@example.com",
          username: "custom-login",
        })
      );
    });

    createAccount.mockRestore();
    syncFolders.mockRestore();
  });

  it("keeps every preset that existed before the table was unified", () => {
    const starttls587 = (imapHost: string, smtpHost: string) => ({
      imapHost, imapPort: 993, imapEncryption: "Tls", smtpHost, smtpPort: 587, smtpEncryption: "StartTls",
    });
    const expected: Record<string, ReturnType<typeof starttls587>> = {
      "gmail.com": starttls587("imap.gmail.com", "smtp.gmail.com"),
      "outlook.com": starttls587("outlook.office365.com", "smtp.office365.com"),
      "hotmail.com": starttls587("outlook.office365.com", "smtp.office365.com"),
      "yahoo.com": starttls587("imap.mail.yahoo.com", "smtp.mail.yahoo.com"),
      "icloud.com": starttls587("imap.mail.me.com", "smtp.mail.me.com"),
      "me.com": starttls587("imap.mail.me.com", "smtp.mail.me.com"),
      "fastmail.com": starttls587("imap.fastmail.com", "smtp.fastmail.com"),
      "zoho.com": starttls587("imap.zoho.com", "smtp.zoho.com"),
      "aol.com": starttls587("imap.aol.com", "smtp.aol.com"),
      "gmx.com": starttls587("imap.gmx.com", "mail.gmx.com"),
      "yandex.com": starttls587("imap.yandex.com", "smtp.yandex.com"),
      "yandex.ru": starttls587("imap.yandex.com", "smtp.yandex.com"),
      "naver.com": starttls587("imap.naver.com", "smtp.naver.com"),
      "company.example": starttls587("imap.company.example", "smtp.company.example"),
    };
    for (const [domain, config] of Object.entries(expected)) {
      expect(getSmartDefaults(`user@${domain}`)).toEqual(config);
    }
    expect(PROVIDERS.map((p) => p.id)).toEqual(expect.arrayContaining(
      ["gmail", "outlook", "yahoo", "icloud", "fastmail", "zoho", "aol", "gmx", "yandex", "naver", "other"],
    ));
    expect(PROVIDER_SETUP_GUIDES.naver?.steps).toHaveLength(5);
    expect(PROVIDER_SETUP_GUIDES.yahoo?.steps).toHaveLength(3);
    expect(PROVIDER_SETUP_GUIDES.icloud?.steps).toHaveLength(3);
  });

  it("uses the same table and keeps an edited username on the shared surface", async () => {
    const transport = sharedApi();
    render(<SharedSurface api={transport} />, { wrapper: TestProviders });
    fireEvent.click(screen.getByText("daum"));
    await screen.findByText("Daum Mail Setup");

    const email = screen.getByLabelText("Email address");
    const username = screen.getByLabelText("Username") as HTMLInputElement;
    fireEvent.change(email, { target: { value: "me@daum.net" } });
    expect(username.value).toBe("me@daum.net");
    fireEvent.change(username, { target: { value: "custom-login" } });
    fireEvent.change(email, { target: { value: "other@daum.net" } });
    fireEvent.blur(email);
    expect(username.value).toBe("custom-login");
    fireEvent.change(screen.getByLabelText("Password"), { target: { value: "secret" } });
    fireEvent.click(screen.getByText("Add Account"));

    await waitFor(() => expect(transport.addAccount).toHaveBeenCalled());
    expect(JSON.parse(vi.mocked(transport.addAccount).mock.calls[0]![0])).toMatchObject({
      email: "other@daum.net",
      username: "custom-login",
      imap_host: "imap.daum.net",
      smtp_host: "smtp.daum.net",
      smtp_port: 465,
      smtp_encryption: "Tls",
    });
  });

  it("shows Proton Bridge instructions and Bridge servers on desktop", () => {
    render(
      <CredentialsStep providerHint="proton" onSuccess={vi.fn()} onBack={vi.fn()} />,
      { wrapper: TestProviders }
    );
    expect(screen.getByText("Proton Mail Bridge Setup")).toBeInTheDocument();
    expect(screen.queryByText(/not supported directly on phones/i)).not.toBeInTheDocument();
    expect(getSmartDefaults("me@custom.example", "proton")).toMatchObject({ imapHost: "127.0.0.1", imapPort: 1143, smtpPort: 1025 });
  });

  it.each(["app", "shared"] as const)("explains Proton is unsupported on phones on the %s surface", async (surface) => {
    platform.phone = true;
    try {
      render(
        surface === "app"
          ? <CredentialsStep providerHint="proton" onSuccess={vi.fn()} onBack={vi.fn()} />
          : <SharedSurface api={sharedApi()} />,
        { wrapper: TestProviders }
      );
      if (surface === "shared") fireEvent.click(screen.getByText("proton"));
      expect(await screen.findByText(/not supported directly on phones/i)).toBeInTheDocument();
      expect(screen.queryByText("Proton Mail Bridge Setup")).not.toBeInTheDocument();
      fireEvent.change(screen.getByLabelText("Email address"), { target: { value: "me@proton.me" } });
      fireEvent.blur(screen.getByLabelText("Email address"));
      fireEvent.change(screen.getByLabelText("Password"), { target: { value: "secret" } });
      expect(screen.getByRole("button", { name: "Add Account" })).toBeDisabled();
      expect(screen.getByRole("button", { name: "Test Connection" })).toBeDisabled();
    } finally {
      platform.phone = false;
    }
  });

  it.each(["app", "shared"] as const)("sends no password before discovered servers are confirmed on the %s surface", async (surface) => {
    const transport = sharedApi();
    const testConnection = vi.spyOn(api, "testConnection").mockResolvedValue(true);
    const createAccount = vi.spyOn(api, "createAccount");
    const discover = vi.spyOn(api, "discoverMailSettings").mockResolvedValue(FOUND);
    render(
      surface === "app"
        ? <CredentialsStep providerHint="other" onSuccess={vi.fn()} onBack={vi.fn()} />
        : <SharedSurface api={transport} />,
      { wrapper: TestProviders }
    );
    if (surface === "shared") fireEvent.click(screen.getByText("daum"));
    typeAddressAndPassword("me@company.example");

    expect(await screen.findByText(/mail\.hoster\.example:993/)).toBeInTheDocument();
    fireEvent.click(screen.getByText("Test Connection"));
    fireEvent.click(screen.getByText("Add Account"));
    expect(testConnection).not.toHaveBeenCalled();
    expect(createAccount).not.toHaveBeenCalled();
    expect(transport.addAccount).not.toHaveBeenCalled();

    fireEvent.click(screen.getByText("Use these servers"));
    expect(screen.getByText("Add Account").closest("button")).toBeEnabled();
    testConnection.mockRestore();
    createAccount.mockRestore();
    discover.mockRestore();
  });

  it("keeps a username typed while discovery was still searching", async () => {
    let finish!: (value: Awaited<ReturnType<typeof api.discoverMailSettings>>) => void;
    const discover = vi.spyOn(api, "discoverMailSettings").mockImplementation(
      () => new Promise((resolve) => { finish = resolve; })
    );
    render(<CredentialsStep providerHint={null} onSuccess={vi.fn()} onBack={vi.fn()} />, { wrapper: TestProviders });
    typeAddressAndPassword("me@company.example");
    fireEvent.change(screen.getByLabelText("Username"), { target: { value: "typed-login" } });
    await act(async () => { finish({ ...FOUND, username: "discovered-login" }); });

    expect(screen.getByText(/mail\.hoster\.example:993/)).toBeInTheDocument();
    expect(screen.getByLabelText("Username")).toHaveValue("typed-login");
    discover.mockRestore();
  });

  it("opens manual entry when discovery refuses a redirect", async () => {
    const discover = vi.spyOn(api, "discoverMailSettings").mockResolvedValue({ status: "manual", refused: true });
    render(<CredentialsStep providerHint={null} onSuccess={vi.fn()} onBack={vi.fn()} />, { wrapper: TestProviders });
    typeAddressAndPassword("me@hostile.example");

    expect(await screen.findByText(/unsafe redirect/i)).toBeInTheDocument();
    expect(screen.getByText("IMAP (Incoming)")).toBeInTheDocument();
    discover.mockRestore();
  });

  it("pins the confirmed Bridge certificate and asks again when it changes", async () => {
    const transport = sharedApi();
    vi.mocked(transport.addAccount).mockResolvedValue({ ok: false, resultJson: "Network error: MAIL_CERTIFICATE_CHANGED" });
    render(<SharedSurface api={transport} />, { wrapper: TestProviders });
    fireEvent.click(screen.getByText("proton"));
    typeAddressAndPassword("me@proton.me");
    const add = () => screen.getByText("Add Account").closest("button")!;
    expect(add()).toBeDisabled();

    fireEvent.click(screen.getByText("Show certificate"));
    expect(await screen.findByText(`SHA-256 ${FINGERPRINT}`)).toBeInTheDocument();
    expect(add()).toBeDisabled();
    fireEvent.click(screen.getByText("Trust this certificate"));
    fireEvent.click(add());

    expect(await screen.findByText(/certificate changed/i)).toBeInTheDocument();
    expect(JSON.parse(vi.mocked(transport.addAccount).mock.calls[0]![0]).tls_pin_sha256).toBe(FINGERPRINT);
    expect(add()).toBeDisabled();
  });

  it("never offers a pin for a server on another machine", () => {
    render(<CredentialsStep providerHint="yahoo" onSuccess={vi.fn()} onBack={vi.fn()} />, { wrapper: TestProviders });
    typeAddressAndPassword("me@yahoo.com");
    expect(screen.queryByText("Show certificate")).not.toBeInTheDocument();
    expect(screen.getByText("Add Account").closest("button")).toBeEnabled();
  });
});
