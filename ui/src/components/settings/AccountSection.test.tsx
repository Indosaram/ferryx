import "@testing-library/jest-dom/vitest";
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { AccountSection, AUTO_PAIR_KEY } from "./AccountSection";
import { DEFAULT_RELAY_ORIGIN } from "../../lib/pairedHostInventory";
import * as accountSessionModule from "../../remote/accountSession";
import { loadDraft, saveDraft, type SupervisorDraftTarget } from "../../remote/chat/composer/draftStorage";

const { invokeMock } = vi.hoisted(() => ({
  invokeMock: vi.fn(),
}));

vi.mock("@tauri-apps/api/core", () => ({
  isTauri: () => true,
  invoke: (...args: unknown[]) => invokeMock(...args),
}));

describe("AccountSection", () => {
  const originalFetch = globalThis.fetch;
  const customOrigin = "https://relay.custom.dev";

  beforeEach(() => {
    localStorage.clear();
    sessionStorage.clear();
    vi.restoreAllMocks();
    invokeMock.mockReset();
    invokeMock.mockImplementation(async (command: string) => {
      if (command === "cmd_account_enrollment_status") {
        return { enrolled: true, accountOrigin: DEFAULT_RELAY_ORIGIN, enrolledAt: 1 };
      }
      return undefined;
    });
  });

  afterEach(() => {
    cleanup();
    globalThis.fetch = originalFetch;
    localStorage.clear();
    sessionStorage.clear();
    vi.restoreAllMocks();
  });

  it("shows the sign-in form with email input when signed out and never renders a QR button", () => {
    render(<AccountSection />);

    expect(screen.getByRole("region", { name: "Account" })).toBeInTheDocument();
    expect(screen.getByLabelText(/Email Address/i)).toBeInTheDocument();
    expect(screen.getByRole("button", { name: /Send Magic Link/i })).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: /generate qr|regenerate/i })).toBeNull();
  });

  it("calls logoutAccountSession with issuer origin and token on Sign Out and clears credentials", async () => {
    accountSessionModule.storeAccountSessionToken("test-session-tok", customOrigin);

    let logoutOrigin = "";
    let logoutToken = "";
    const logoutSpy = vi.spyOn(accountSessionModule, "logoutAccountSession").mockImplementation(async (origin, tok) => {
      logoutOrigin = origin;
      logoutToken = tok;
    });
    const onAccountSessionChange = vi.fn();
    const draft: SupervisorDraftTarget = { hostId: "mac-a", supervisorId: "default", threadId: "" };
    saveDraft(localStorage, draft, { text: "private words", attachments: [] });

    await act(async () => {
      render(
        <AccountSection
          accountOrigin={customOrigin}
          accountSessionToken="test-session-tok"
          onAccountSessionChange={onAccountSessionChange}
        />,
      );
    });
    expect(loadDraft(localStorage, draft).text).toBe("private words");

    const signOutBtn = screen.getByRole("button", { name: "Sign Out" });
    await act(async () => {
      fireEvent.click(signOutBtn);
    });

    expect(logoutSpy).toHaveBeenCalledTimes(1);
    expect(logoutOrigin).toBe(customOrigin);
    expect(logoutToken).toBe("test-session-tok");
    expect(accountSessionModule.getStoredAccountSessionToken(customOrigin)).toBeNull();
    expect(loadDraft(localStorage, draft).text).toBe("");
    expect(invokeMock).toHaveBeenCalledWith("paired_host_adopt_account_session", {
      accountOrigin: customOrigin,
      sessionToken: null,
      forgetAccountHosts: true,
    });
    expect(onAccountSessionChange).toHaveBeenLastCalledWith(null, customOrigin);
    expect(screen.queryByTestId("account-session-expired-notice")).toBeNull();
  });

  it("drops an expired session reported by the daemon and alerts the user instead of showing Account Active", async () => {
    accountSessionModule.storeAccountSessionToken("expired-session-tok", customOrigin);
    invokeMock.mockImplementation(async (command: string, payload?: Record<string, unknown>) => {
      if (command === "cmd_account_enrollment_status") {
        return { enrolled: true, accountOrigin: customOrigin, enrolledAt: 1 };
      }
      if (command === "paired_host_adopt_account_session" && payload?.sessionToken) {
        return {
          paired: [],
          alreadyUsable: [],
          skipped: [],
          blocked: "UNAUTHORIZED",
          forgotten: [],
        };
      }
      return {
        paired: [],
        alreadyUsable: [],
        skipped: [],
        blocked: "NOT_SIGNED_IN",
        forgotten: [],
      };
    });

    await act(async () => {
      render(
        <AccountSection
          accountOrigin={customOrigin}
          accountSessionToken="expired-session-tok"
        />,
      );
    });

    expect(screen.queryByText("Account Active")).toBeNull();
    expect(screen.getByTestId("account-session-expired-notice")).toHaveAttribute("role", "alert");
    expect(screen.getByTestId("account-session-expired-notice")).toHaveTextContent(/session expired/i);
    expect(accountSessionModule.getStoredAccountSessionToken(customOrigin)).toBeNull();
    expect(invokeMock).toHaveBeenCalledWith("paired_host_adopt_account_session", {
      accountOrigin: customOrigin,
      sessionToken: null,
    });
  });

  it("switches account authority without sending the previous session token to the new server", async () => {
    const calls: Array<{ url: string; authorization: string | undefined }> = [];
    vi.stubGlobal("fetch", vi.fn(async (url: string, init?: RequestInit) => {
      calls.push({ url, authorization: new Headers(init?.headers).get("Authorization") ?? undefined });
      return new Response(JSON.stringify([]), { status: 200, headers: { "Content-Type": "application/json" } });
    }));

    const view = render(<AccountSection accountSessionToken="old-account-token" />);
    const field = screen.getByRole("textbox", { name: "Account server URL" });
    fireEvent.change(field, { target: { value: "https://account.selfhost.example" } });
    fireEvent.click(screen.getByRole("button", { name: "Use account server" }));

    expect(screen.getByRole("textbox", { name: "Account server URL" })).toHaveValue("https://account.selfhost.example");
    expect(calls.filter(({ url }) => url.startsWith("https://account.selfhost.example"))).toEqual([]);
    expect(calls).toContainEqual({
      url: `${DEFAULT_RELAY_ORIGIN}/api/account/v1/logout`,
      authorization: "Bearer old-account-token",
    });
    expect(screen.queryByText("Account Active")).toBeNull();
    expect(invokeMock).toHaveBeenCalledWith("paired_host_adopt_account_session", {
      accountOrigin: DEFAULT_RELAY_ORIGIN,
      sessionToken: null,
      forgetAccountHosts: true,
    });

    view.unmount();
    render(<AccountSection />);
    expect(screen.getByRole("textbox", { name: "Account server URL" })).toHaveValue("https://account.selfhost.example");
    expect(screen.queryByText("Account Active")).toBeNull();
  });

  it("persists the automatic pairing switch and navigates to Plan and Remote", async () => {
    const onOpenPlan = vi.fn();
    const onOpenRemote = vi.fn();

    await act(async () => {
      render(
        <AccountSection
          accountOrigin={DEFAULT_RELAY_ORIGIN}
          accountSessionToken="tok"
          onOpenPlan={onOpenPlan}
          onOpenRemote={onOpenRemote}
        />,
      );
    });

    const autoPair = screen.getByRole("switch", { name: "Pair account machines automatically" });
    expect(autoPair).toBeChecked();
    fireEvent.click(autoPair);
    expect(autoPair).not.toBeChecked();
    expect(localStorage.getItem(AUTO_PAIR_KEY)).toBe("off");

    fireEvent.click(autoPair);
    expect(autoPair).toBeChecked();
    expect(localStorage.getItem(AUTO_PAIR_KEY)).toBeNull();

    fireEvent.click(screen.getByRole("button", { name: "Manage plan" }));
    expect(onOpenPlan).toHaveBeenCalledTimes(1);

    fireEvent.click(screen.getByRole("button", { name: /Open Remote/i }));
    expect(onOpenRemote).toHaveBeenCalledTimes(1);
  });
});
