import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { AccountLoginPage } from "./AccountLoginPage";
import * as accountSessionModule from "./accountSession";

describe("AccountLoginPage", () => {
  const relayUrl = "https://relay.example.com";

  beforeEach(() => {
    vi.restoreAllMocks();
  });

  afterEach(() => {
    // React Testing Library auto-cleanup is not enabled in this suite, so every
    // test must unmount explicitly; otherwise renders leak into the next test
    // and duplicate data-testid lookups.
    cleanup();
    vi.useRealTimers();
  });

  describe("magic link auto sign-in polling", () => {
    beforeEach(() => {
      vi.useFakeTimers();
    });

    afterEach(() => {
      cleanup();
      vi.useRealTimers();
    });

    it("CASE C: auto signs in when magic link is approved and stops polling", async () => {
      const loginHandle = "c".repeat(64);
      const resolveSpy = vi
        .spyOn(accountSessionModule, "resolveAccountOrigin")
        .mockResolvedValue(relayUrl);
      const requestSpy = vi
        .spyOn(accountSessionModule, "requestLogin")
        .mockResolvedValue({ loginHandle });
      const pollSpy = vi
        .spyOn(accountSessionModule, "pollLogin")
        .mockResolvedValueOnce({ status: "pending" })
        .mockResolvedValueOnce({
          status: "approved",
          token: "tok-remote-1",
          email: "user@example.com",
        });
      const storeSpy = vi
        .spyOn(accountSessionModule, "storeAccountSessionToken")
        .mockImplementation(() => {});
      const onLoginSuccess = vi.fn();

      render(
        <AccountLoginPage
          relayUrl={relayUrl}
          onLoginSuccess={onLoginSuccess}
        />
      );

      fireEvent.change(screen.getByTestId("account-email-input"), {
        target: { value: "user@example.com" },
      });
      await act(async () => {
        fireEvent.click(screen.getByTestId("request-magic-link-btn"));
      });

      expect(resolveSpy).toHaveBeenCalledWith(relayUrl);
      expect(requestSpy).toHaveBeenCalledWith(relayUrl, "user@example.com");

      await act(async () => {
        await vi.advanceTimersByTimeAsync(2000);
      });
      expect(pollSpy).toHaveBeenCalledTimes(1);
      expect(pollSpy).toHaveBeenCalledWith(relayUrl, loginHandle);
      expect(storeSpy).not.toHaveBeenCalled();
      expect(onLoginSuccess).not.toHaveBeenCalled();

      await act(async () => {
        await vi.advanceTimersByTimeAsync(2000);
      });
      expect(pollSpy).toHaveBeenCalledTimes(2);
      expect(storeSpy).toHaveBeenCalledWith("tok-remote-1", relayUrl, undefined);
      expect(onLoginSuccess).toHaveBeenCalledWith("tok-remote-1", "user@example.com");

      await act(async () => {
        await vi.advanceTimersByTimeAsync(10000);
      });
      expect(pollSpy).toHaveBeenCalledTimes(2);
    });

    it("CASE C: stops polling and displays expiry error when TTL expires", async () => {
      const loginHandle = "e".repeat(64);
      vi.spyOn(accountSessionModule, "resolveAccountOrigin").mockResolvedValue(relayUrl);
      vi.spyOn(accountSessionModule, "requestLogin").mockResolvedValue({ loginHandle });
      const pollSpy = vi
        .spyOn(accountSessionModule, "pollLogin")
        .mockResolvedValue({ status: "pending" });
      const storeSpy = vi
        .spyOn(accountSessionModule, "storeAccountSessionToken")
        .mockImplementation(() => {});
      const onLoginSuccess = vi.fn();

      render(
        <AccountLoginPage
          relayUrl={relayUrl}
          onLoginSuccess={onLoginSuccess}
        />
      );

      fireEvent.change(screen.getByTestId("account-email-input"), {
        target: { value: "user-expire@example.com" },
      });
      await act(async () => {
        fireEvent.click(screen.getByTestId("request-magic-link-btn"));
      });

      await act(async () => {
        await vi.advanceTimersByTimeAsync(10 * 60 * 1000);
      });

      const errorBanner = screen.getByTestId("account-login-error");
      expect(errorBanner).not.toBeNull();
      expect(errorBanner.textContent).toContain("This sign-in link expired. Send a new one.");

      const pollCallsBefore = pollSpy.mock.calls.length;
      await act(async () => {
        await vi.advanceTimersByTimeAsync(10000);
      });
      expect(pollSpy).toHaveBeenCalledTimes(pollCallsBefore);
      expect(storeSpy).not.toHaveBeenCalled();
      expect(onLoginSuccess).not.toHaveBeenCalled();
    });

    it.each([
      { condition: "the link expires", elapsed: 10 * 60 * 1000, terminal: false },
      { condition: "polling fails terminally", elapsed: 2000, terminal: true },
    ])("requests a fresh link when $condition", async ({ elapsed, terminal }) => {
      // Given: a pending sign-in link.
      vi.spyOn(accountSessionModule, "resolveAccountOrigin").mockResolvedValue(relayUrl);
      const requestSpy = vi.spyOn(accountSessionModule, "requestLogin").mockResolvedValue({ loginHandle: "r".repeat(64) });
      const pollSpy = vi.spyOn(accountSessionModule, "pollLogin").mockResolvedValue({ status: "pending" });
      if (terminal) {
        pollSpy.mockRejectedValueOnce(new accountSessionModule.AccountSessionError("LOGIN_HANDLE_INVALID", "invalid", 400));
      }
      render(<AccountLoginPage relayUrl={relayUrl} onLoginSuccess={vi.fn()} />);
      fireEvent.change(screen.getByTestId("account-email-input"), { target: { value: "retry@example.com" } });
      await act(async () => { fireEvent.click(screen.getByTestId("request-magic-link-btn")); });
      await act(async () => { await vi.advanceTimersByTimeAsync(elapsed); });
      const resend = screen.getByTestId("resend-magic-link-btn");
      expect(resend).toBeEnabled();

      // When: the user resends the ended sign-in request.
      await act(async () => { fireEvent.click(resend); });

      // Then: another link is requested for the same account and cooldown restarts.
      expect(requestSpy).toHaveBeenCalledTimes(2);
      expect(requestSpy).toHaveBeenLastCalledWith(relayUrl, "retry@example.com");
      expect(resend).toBeDisabled();
    });

    it("CASE D: cleans up polling interval on unmount without leaking timer", async () => {
      const loginHandle = "f".repeat(64);
      vi.spyOn(accountSessionModule, "resolveAccountOrigin").mockResolvedValue(relayUrl);
      vi.spyOn(accountSessionModule, "requestLogin").mockResolvedValue({ loginHandle });
      const pollSpy = vi
        .spyOn(accountSessionModule, "pollLogin")
        .mockResolvedValue({ status: "pending" });
      const onLoginSuccess = vi.fn();

      const { unmount } = render(
        <AccountLoginPage
          relayUrl={relayUrl}
          onLoginSuccess={onLoginSuccess}
        />
      );

      fireEvent.change(screen.getByTestId("account-email-input"), {
        target: { value: "user-unmount@example.com" },
      });
      await act(async () => {
        fireEvent.click(screen.getByTestId("request-magic-link-btn"));
      });

      await act(async () => {
        await vi.advanceTimersByTimeAsync(2000);
      });
      expect(pollSpy).toHaveBeenCalledTimes(1);

      act(() => {
        unmount();
      });

      await act(async () => {
        await vi.advanceTimersByTimeAsync(10000);
      });
      expect(pollSpy).toHaveBeenCalledTimes(1);
    });

    it("keeps account-code-input absent by default after requestLogin resolves pending and polling still logs in", async () => {
      const loginHandle = "a".repeat(64);
      vi.spyOn(accountSessionModule, "resolveAccountOrigin").mockResolvedValue(relayUrl);
      vi.spyOn(accountSessionModule, "requestLogin").mockResolvedValue({ loginHandle });
      const pollSpy = vi
        .spyOn(accountSessionModule, "pollLogin")
        .mockResolvedValueOnce({ status: "pending" })
        .mockResolvedValueOnce({
          status: "approved",
          token: "tok-magic-auto",
          email: "magic-user@example.com",
        });
      const storeSpy = vi
        .spyOn(accountSessionModule, "storeAccountSessionToken")
        .mockImplementation(() => {});
      const onLoginSuccess = vi.fn();

      render(
        <AccountLoginPage
          relayUrl={relayUrl}
          onLoginSuccess={onLoginSuccess}
        />
      );

      fireEvent.change(screen.getByTestId("account-email-input"), {
        target: { value: "magic-user@example.com" },
      });
      await act(async () => {
        fireEvent.click(screen.getByTestId("request-magic-link-btn"));
      });

      // Default state: account-code-input must be absent (not misleadingly required by default)
      expect(screen.queryByTestId("account-code-input")).toBeNull();

      // Polling continues in background and automatically signs in
      await act(async () => {
        await vi.advanceTimersByTimeAsync(2000);
      });
      expect(pollSpy).toHaveBeenCalledTimes(1);
      expect(onLoginSuccess).not.toHaveBeenCalled();

      await act(async () => {
        await vi.advanceTimersByTimeAsync(2000);
      });
      expect(pollSpy).toHaveBeenCalledTimes(2);
      expect(storeSpy).toHaveBeenCalledWith("tok-magic-auto", relayUrl, undefined);
      expect(onLoginSuccess).toHaveBeenCalledWith("tok-magic-auto", "magic-user@example.com");
    });
  });
  describe("user-facing copy", () => {
    it("never shows a raw network message when the link request fails", async () => {
      vi.spyOn(accountSessionModule, "resolveAccountOrigin").mockResolvedValue(relayUrl);
      vi.spyOn(accountSessionModule, "requestLogin").mockRejectedValue(new TypeError("Failed to fetch"));
      render(<AccountLoginPage relayUrl={relayUrl} onLoginSuccess={vi.fn()} />);

      fireEvent.change(screen.getByTestId("account-email-input"), { target: { value: "a@b.c" } });
      await act(async () => {
        fireEvent.click(screen.getByTestId("request-magic-link-btn"));
      });

      const banner = await screen.findByTestId("account-login-error");
      expect(banner.querySelector("span")?.textContent).toContain("Couldn't reach Ferryx");
      expect(banner.querySelector("span")?.textContent).not.toContain("Failed to fetch");
      const details = banner.querySelector("details");
      expect(details).not.toBeNull();
      expect(details?.open).toBe(false);
      expect(screen.getByTestId("error-detail").textContent).toContain("Failed to fetch");
    });

    it("maps a used sign-in link by its code instead of showing the code", async () => {
      vi.useFakeTimers();
      vi.spyOn(accountSessionModule, "resolveAccountOrigin").mockResolvedValue(relayUrl);
      vi.spyOn(accountSessionModule, "requestLogin").mockResolvedValue({ loginHandle: "h".repeat(64) });
      vi.spyOn(accountSessionModule, "pollLogin").mockRejectedValue(
        new accountSessionModule.AccountSessionError("LOGIN_CODE_USED", "LOGIN_CODE_USED", 400),
      );
      render(<AccountLoginPage relayUrl={relayUrl} onLoginSuccess={vi.fn()} />);

      fireEvent.change(screen.getByTestId("account-email-input"), { target: { value: "a@b.c" } });
      await act(async () => {
        fireEvent.click(screen.getByTestId("request-magic-link-btn"));
      });
      await act(async () => {
        await vi.advanceTimersByTimeAsync(2000);
      });

      const banner = screen.getByTestId("account-login-error");
      expect(banner.querySelector("span")?.textContent).toContain("already used");
      expect(banner.querySelector("span")?.textContent).not.toContain("LOGIN_CODE_USED");
      const details = banner.querySelector("details");
      expect(details).not.toBeNull();
      expect(details?.open).toBe(false);
      expect(screen.getByTestId("error-detail").textContent).toContain("LOGIN_CODE_USED");
    });

    it("enables resending the link when the 30-second cooldown ends", async () => {
      // Given: a newly requested sign-in link.
      vi.useFakeTimers();
      vi.spyOn(accountSessionModule, "resolveAccountOrigin").mockResolvedValue(relayUrl);
      const requestSpy = vi.spyOn(accountSessionModule, "requestLogin").mockResolvedValue({ loginHandle: "h".repeat(64) });
      vi.spyOn(accountSessionModule, "pollLogin").mockResolvedValue({ status: "pending" });
      render(<AccountLoginPage relayUrl={relayUrl} onLoginSuccess={vi.fn()} />);

      fireEvent.change(screen.getByTestId("account-email-input"), { target: { value: "a@b.c" } });
      await act(async () => {
        fireEvent.click(screen.getByTestId("request-magic-link-btn"));
      });
      const resend = screen.getByTestId("resend-magic-link-btn");
      expect(resend).toBeDisabled();

      // When: the cooldown approaches its boundary, then ends.
      await act(async () => { await vi.advanceTimersByTimeAsync(29_000); });
      expect(resend).toBeDisabled();
      await act(async () => { await vi.advanceTimersByTimeAsync(1000); });

      // Then: resending is enabled only after all 30 seconds.
      expect(resend).toBeEnabled();
      await act(async () => {
        fireEvent.click(resend);
      });
      expect(requestSpy).toHaveBeenCalledTimes(2);
    });
  });
});
